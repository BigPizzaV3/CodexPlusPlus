//! 网关模式命令：Agent 接入开关、网关自己的共享供应商与路由组、Key 健康状态。
//!
//! 共享供应商、路由组只存在 `gateway.json`。能共享的 Codex 直连供应商默认就在共享供应商里，
//! 只存引用、连接资料读取时现取（见 `codex_plus_core::gateway::codex_link`）；
//! Claude / Grok 等其它来源只在「导入」时被读取并复制一份。

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use codex_plus_core::gateway::activity::{self, ActivitySnapshot};
use codex_plus_core::gateway::agents::editor::{self, ConfigSnapshot, ConfigView};
use codex_plus_core::gateway::apply::{
    self, ApplyContext, GroupInput, GroupSettingsInput, ProviderInput,
};
use codex_plus_core::gateway::key_pool::{self, PoolSnapshot};
use codex_plus_core::gateway::meta_sync;
use codex_plus_core::gateway::model_sync;
use codex_plus_core::gateway::native_models;
use codex_plus_core::gateway::usage::{local_day, sessions::SessionUsage, shift_day, usage_range};
use codex_plus_core::gateway::store::{
    group_owner, AgentBinding, GatewayGroup, GatewayOutboundProxySettings, GatewayProxyProfile,
    GatewaySettings, GatewayStore, KeyRotationMode, MultiAgentRouting, new_client_token,
};
use codex_plus_core::settings::{BackendSettings, RelayProfile, RelayProtocol, SettingsStore};
use codex_plus_core::tools::ToolId;
use codex_plus_core::tools::claude::{self, ClaudeContext, GATEWAY_PROVIDER_ID};

use crate::commands::{CommandResult, failed, ok, sync_resident_helper};

/// 供应商在界面上的样子：不含 Key 原文。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayPoolEntry {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub protocol: RelayProtocol,
    pub official: bool,
    pub models: Vec<String>,
    pub default_model: String,
    /// 非对话、内部专用模型，不参与原生 ID 选择。只传例外，避免重复传整份目录。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub non_native_models: Vec<String>,
    pub key_count: usize,
    /// 已保存的 Key（打码，#2782）：只有标识和头尾几位，Key 原文不传给界面。订阅账号等不用 Key 的为空。
    pub keys: Vec<apply::ProviderKeyView>,
    pub enabled: bool,
    /// 预设 key 或导入来源，界面判断「已添加」用。
    pub source: String,
    pub price: Option<codex_plus_core::gateway::store::ProviderPrice>,
    /// 按模型的价格（上游模型名 → 价格）。
    pub model_prices:
        std::collections::BTreeMap<String, codex_plus_core::gateway::store::ProviderPrice>,
    /// 能画图的模型（不进聊天模型列表）：ChatGPT 账号是内置的一项，其余按名字挑。
    pub image_models: Vec<String>,
    /// 按模型的模型资料（思考等级等），格式同直连模式的「模型配置」JSON。
    pub model_metadata: String,
    /// 按模型的上下文窗口（上游模型名 → token）。
    pub model_windows: std::collections::BTreeMap<String, u64>,
    /// 没单独写窗口的模型用的窗口。
    pub context_window: Option<u64>,
    /// 按模型的最大输出 tokens（上游模型名 → token）。
    pub model_max_output_tokens: std::collections::BTreeMap<String, u64>,
    /// 没单独写最大输出的模型用的最大输出 tokens。
    pub max_output_tokens: Option<u64>,
    /// 自动压缩阈值（窗口的百分比，按模型 + 默认值，#3100）；没设时为空。
    pub auto_compact: codex_plus_core::gateway::store::ProviderAutoCompact,
    /// 登录得到的账号：`chatgpt` / `copilot` / `grok`；普通供应商为空。
    pub account: String,
    /// 直连「使用」可能先断开本地服务，写入时仍要核对点击时的主账号。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_revision: Option<String>,
    /// 订阅账号的套餐（如「ChatGPT Pro」「Copilot Pro+」）；普通供应商为空。
    pub plan: String,
    pub subscription_until_ms: Option<u64>,
    /// 这个 ChatGPT 账号正借给 Codex 登录（Codex 以官方身份接入网关）。
    pub lent_to_codex: bool,
    /// ChatGPT 账号手上的额度重置卡；只有订阅账号有，未查过时为 None。
    pub reset_credits: Option<codex_plus_core::gateway::reset_credits::ResetCreditsView>,
    /// 网关供应商单独走的 HTTP 代理（空串表示不单独走代理）。
    pub proxy: String,
    /// 叠加档案接线后的地址，仅用于展示和识别运行时配置。
    pub effective_proxy: String,
    /// 总览接线到的代理档案 id；`direct` 为明确直连，空串为未接管。
    pub proxy_profile_id: String,
    /// 主动限速：每个 Key 每分钟最多请求数；None 表示不限。
    pub key_rpm: Option<u32>,
    /// 主动限速：每个 Key 同时进行的最多请求数；None 表示不限。
    pub key_concurrency: Option<u32>,
    /// 转发前移除托管生图工具（#228）。
    pub strip_image_generation_tool: bool,
    /// 转发前移除 Responses 图片 `detail`（#2870）。
    pub strip_responses_image_detail: bool,
    /// 转发前移除 Responses 顶层 `include` 里的 `output.encrypted_content`。
    pub strip_responses_output_encrypted_content: bool,
    /// 大图压缩：超过阈值的 base64 图片缩放转 JPEG。
    pub image_compress: codex_plus_core::settings::ImageCompression,
    /// 上游 Zstd 请求体压缩（#3578）。
    pub zstd_request_compression: bool,
    /// 供应商专属压缩模型（#3575）。
    pub compaction_model: String,
    /// 不向该上游发送 `tool_search` 托管工具（#2868）。
    pub disable_tool_search: bool,
    pub local_compaction_prompt_at_end: bool,
    /// 供应商级 Multi-Agent 子代理协议默认（"" 自动 / "v1" / "v2"）（#3486）。
    pub multi_agent: String,
    /// 上次检查时上游有、列表里没有的模型（界面提示新模型）。
    pub upstream_new: Vec<String>,
    /// 上次检查时列表里有、上游已经没有的模型。
    pub upstream_gone: Vec<String>,
    /// 订阅账号的额度（ChatGPT 5 小时 / 每周、Copilot 本月高级请求）；查不到或普通供应商为空。
    pub quota: Option<codex_plus_core::gateway::quota::ProviderQuota>,
    /// 有额度可查（订阅账号，或 OpenCode Go、Command Code 等 API Key 套餐，#3084）：
    /// 界面据此在首次查询返回前就显示额度一行和刷新按钮。
    pub quota_api: bool,
    pub subscription_policy:
        Option<codex_plus_core::gateway::store::SubscriptionPolicy>,
    pub subscription_block_reason: Option<String>,
    /// 有余额接口的厂商（DeepSeek、Kimi 等，#2793）：卡片用「用量」页同一份余额，不当中转站识别。
    pub balance_api: bool,
    pub balance_revision: String,
    /// new-api 访问令牌（打码，#2793）；没配置为空。令牌原文不传给界面。
    pub newapi_access: Option<apply::NewApiAccessView>,
    /// 自定义请求头（#3075）：敏感头只给打码后的样子；订阅账号、官方登录等不开放编辑的为空。
    pub responses_files: bool,
    pub responses_files_default: bool,
    pub custom_headers: Vec<codex_plus_core::gateway::provider_headers::ProviderHeaderView>,
    /// 归哪个 Agent 的页面：`codex`（引用 Codex 直连供应商的）、`claude`（从 Claude 页添加或导入的），
    /// 在「本地服务」页添加的为空。两边供应商页的「显示其他 Agent 的供应商」按它筛。
    pub owner: Option<&'static str>,
    /// 引用的 Codex 直连供应商 id：地址、Key、模型这些要在 Codex「连接与供应商」里改，这里只读。
    pub linked_codex_relay: Option<String>,
    /// 这家的全部 Key / 登录账号（打码），各自的设置和额度。
    pub credentials: Vec<codex_plus_core::gateway::credentials::CredentialView>,
    /// 标出计费探测所用的当前 Key，列表只展示对应的打码值。
    pub active_key_id: String,
    /// 这家实际用的分法；`rotation_set` 为 false 时是跟着全局的 Key 策略。
    pub rotation: codex_plus_core::gateway::store::CredentialRotation,
    pub rotation_set: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayAgentView {
    pub agent: String,
    pub name: String,
    /// 本机装的 CLI 版本（后台探测，探测完成前为空）。
    pub version: Option<String>,
    /// 开启网关时改写的配置文件，界面上展示给用户。
    pub config_path: String,
    /// 通用 Agent：在 Agent 里怎么切模型、接入后要不要重启等提示。
    pub hint: String,
    pub enabled: bool,
    /// 绑定记录可能已关闭，但原生配置仍由网关管理；直连前仍须确认还原。
    pub requires_disconnect_preview: bool,
    pub base_url: String,
    pub default_model: String,
    /// 当前默认选择在实际路由快照中的状态。
    pub default_selection_status: Option<&'static str>,
    /// 网关默认模型的成员与可编辑共享供应商不一致时，界面只显示模型 ID。
    pub default_model_differs: bool,
    pub models: Vec<String>,
    /// 开着网关、但配置已被别的工具改掉（请求不再经过 Codex++）。
    pub drift: Option<codex_plus_core::gateway::drift::Drift>,
    /// 配置证据与真实网关流量合并后的诊断。
    pub diagnostics: Option<codex_plus_core::gateway::diagnostics::AgentDiagnostics>,
    /// Agent 自带的模型（用它自己的登录或 Key 直连厂商，不经 Codex++）；没有时为 None。
    pub own_models: Option<codex_plus_core::gateway::own_models::OwnModels>,
    /// Claude Code 没接入、正直连共享供应商里的一家时，那一家的 id（Claude 页「直连」标「使用中」）。
    pub direct_pool_provider: Option<String>,
}

/// 路由页上一个 Agent 的路由组（#2972）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentGroupsView {
    pub agent: String,
    pub name: String,
    /// 已接入本地服务（路由页上排在前面）。
    pub connected: bool,
    /// 单独配置过路由组；否则沿用共用的那份（第一次改时复制过来）。
    pub customized: bool,
    pub groups: Vec<GatewayGroup>,
    /// 接收到的组 id → 源 Agent，专属组和旧版共用组没有此项。
    pub shared_from: std::collections::BTreeMap<String, String>,
    /// 组成员（和图像输入模型）→ 对这个 Agent 用不了的原因（「未接入该 Agent」「供应商已关闭」等）。
    /// 成员留在组里，只是不参与调用；供应商恢复后自动可用。
    pub unavailable: std::collections::BTreeMap<String, String>,
}

/// 界面上的自动组：组本身 + 是否隐藏 + 有没有改过设置 + 是否存有自定义成员顺序。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoGroupView {
    #[serde(flatten)]
    pub group: GatewayGroup,
    pub hidden: bool,
    pub customized: bool,
    pub order_customized: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewaySourceEntry {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeAuthAccount {
    pub id: String,
    pub account_revision: String,
    pub name: String,
    pub email: String,
    pub workspace_id: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeAuthState {
    pub managed: bool,
    pub selection: Option<codex_plus_core::settings::NativeAuthSelection>,
    pub actual_account_ref: Option<String>,
    pub actual_label: String,
    pub accounts: Vec<NativeAuthAccount>,
    pub drift: Option<String>,
    /// 当前连接不能应用所选身份时，提示先处理连接而非反复重启。
    pub restart_blocked_reason: Option<String>,
    /// 只回传能否原地修复，不把登录文件或令牌传给前端。
    pub metadata_repair_available: bool,
    /// 在用户按下「应用」时核验桌面登录仍然相同。
    pub current_login_revision: Option<String>,
    /// 选的是「本地账号」（API Key 解锁 ChatGPT 入口）。
    pub local_login: bool,
    /// 「本地账号」现在不能用的原因（官方登录供应商等），下拉里置灰并显示。
    pub local_login_blocked_reason: Option<String>,
    /// 选了「本地账号」但没开自动接管：从 Dock 直接打开的 Codex 没有本地后端，要提醒从 Codex++ 启动。
    pub local_login_launch_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayProxyProfileView {
    pub id: String,
    pub name: String,
    pub url: String,
    pub no_proxy: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayPayload {
    /// 绑定与选项；共享供应商单独放在 `pool`（不带 Key），这里的 `providers` 总是空的。
    pub gateway: GatewaySettings,
    pub port: u16,
    pub helper_running: bool,
    pub codex_proxy_pending: bool,
    /// Codex 旧版供应商配置总开关；网关接入 Codex 时也受此保护。
    pub relay_profiles_enabled: bool,
    pub pool: Vec<GatewayPoolEntry>,
    pub proxy_profiles: Vec<GatewayProxyProfileView>,
    pub show_proxy_middleware: bool,
    pub outbound_proxy: GatewayOutboundProxySettings,
    /// 共用的那份路由组（还没单独配置的 Agent 沿用它）。
    pub groups: Vec<GatewayGroup>,
    /// 各 Agent 自己的路由组（#2972）：已接入的在前。
    pub agent_groups: Vec<AgentGroupsView>,
    /// 自动组：池里多家都有的模型各一个（含已隐藏的）。
    pub auto_groups: Vec<AutoGroupView>,
    pub agents: Vec<GatewayAgentView>,
    pub health: PoolSnapshot,
    /// 路由动态：各 Agent 最近一次请求怎么走的、计数、正在回答的上游。
    pub activity: ActivitySnapshot,
    /// 各（供应商, 模型）最近的平均首包耗时，「路由」页、共享供应商「按模型」和「速度优先」用。
    pub speeds: Vec<codex_plus_core::gateway::speed::SpeedView>,
    /// 能共享的直连模式供应商（都以引用的方式自动在共享供应商里）。
    pub codex_providers: Vec<GatewayPoolEntry>,
    /// 能在网关里登录的私有接口订阅（Cursor、Kiro 等）。
    pub subscriptions: Vec<codex_plus_core::gateway::subscriptions::SubscriptionView>,
    pub claude_providers: Vec<GatewaySourceEntry>,
    /// CC Switch 里的 Claude / Claude Desktop 供应商（Anthropic 或 OpenAI Chat 格式），可以复制进网关。
    pub cc_switch_claude: Vec<GatewaySourceEntry>,
    /// ClaudeMom 的上游，可以复制进网关。
    pub claude_mom_profiles: Vec<GatewaySourceEntry>,
    /// Magpie 的供应商（三种协议都收），可以复制进网关。
    pub magpie_providers: Vec<GatewaySourceEntry>,
    pub grok_profiles: Vec<GatewaySourceEntry>,
    /// OpenCode 自己保存的 OpenCode Go / Zen Key（不含 Key 本身）。
    pub opencode_keys: Vec<GatewaySourceEntry>,
    /// 直连模式的聚合供应商：可以搬进网关（成员进池 + 同名模型组）。
    pub codex_aggregates: Vec<apply::AggregateSource>,
    /// 直连模式的官方登录账号：不能复制，要在网关里单独登录（名字已打码）。
    pub codex_official: Vec<GatewaySourceEntry>,
    /// 「生图模型」能选的：ChatGPT 订阅账号和各家的生图模型。
    pub image_options: Vec<codex_plus_core::gateway::images::ImageOption>,
    /// 生图选「自动」时先用的那一项。
    pub image_auto: Option<codex_plus_core::gateway::images::ImageOption>,
    /// Codex WebSocket 连接的实际配置与就绪状态。
    pub codex_websocket_status: codex_plus_core::gateway::diagnostics::CodexWebsocketStatus,
}

const GATEWAY_AGENTS: &[ToolId] = &[ToolId::Codex, ToolId::Claude, ToolId::Grok];

const INSTALLED_GENERIC_AGENTS_TTL: std::time::Duration = std::time::Duration::from_secs(30);

type InstalledAgents = Option<(std::time::Instant, Vec<&'static str>)>;
static INSTALLED_AGENTS: Mutex<InstalledAgents> = Mutex::new(None);

/// 接入页和工具管理共用一次安装探测。手动刷新后不能让先前的扫描覆盖新结果。
pub(crate) fn cached_installed_generic_agents() -> Vec<&'static str> {
    let mut cache = INSTALLED_AGENTS.lock().unwrap_or_else(|err| err.into_inner());
    if let Some((captured_at, ids)) = cache.as_ref()
        && captured_at.elapsed() < INSTALLED_GENERIC_AGENTS_TTL
    {
        return ids.clone();
    }
    let env = codex_plus_core::gateway::agents::AgentEnv::current();
    let ids: Vec<&'static str> = codex_plus_core::gateway::agents::all()
        .iter()
        .filter(|spec| codex_plus_core::gateway::agents::installed(spec, &env))
        .map(|spec| spec.id)
        .chain(
            ["codex", "claude", "grok", "cursor", "windsurf"]
                .into_iter()
                .filter(|id| env.has_binary(id)),
        )
        .collect();
    *cache = Some((std::time::Instant::now(), ids.clone()));
    ids
}

/// 界面上列出的 Agent：三个内置的，加上本机装了（或已经接入过）的通用 Agent。
fn listed_agents(gateway: &GatewaySettings) -> Vec<ToolId> {
    let installed_ids = cached_installed_generic_agents();
    let mut agents = GATEWAY_AGENTS.to_vec();
    for spec in codex_plus_core::gateway::agents::all() {
        let connected = gateway
            .bindings
            .get(spec.id)
            .is_some_and(|binding| binding.enabled);
        if connected || installed_ids.contains(&spec.id) {
            agents.push(ToolId::Unknown(spec.id.to_string()));
        }
    }
    agents
}

fn port() -> u16 {
    codex_plus_core::resident_helper::resident_helper_port()
        .unwrap_or_else(codex_plus_core::protocol_proxy::protocol_proxy_port)
}

pub(crate) fn context() -> ApplyContext {
    ApplyContext::default_paths(port())
}

fn parse_agent(agent: &str) -> anyhow::Result<ToolId> {
    let agent = ToolId::parse(agent);
    if !GATEWAY_AGENTS.contains(&agent) && !codex_plus_core::gateway::agents::is_generic(&agent) {
        anyhow::bail!("{} 不支持本地服务模式", agent.as_str());
    }
    Ok(agent)
}

fn pool_entry(
    relay: &RelayProfile,
    enabled: bool,
    source: &str,
    price: Option<codex_plus_core::gateway::store::ProviderPrice>,
    model_prices: std::collections::BTreeMap<
        String,
        codex_plus_core::gateway::store::ProviderPrice,
    >,
    upstream: (Vec<String>, Vec<String>),
) -> GatewayPoolEntry {
    let models = codex_plus_core::gateway::route::relay_models(relay);
    let account = account_kind(relay);
    GatewayPoolEntry {
        id: relay.id.clone(),
        name: relay.name.clone(),
        base_url: relay.base_url.trim().to_string(),
        protocol: relay.protocol,
        official: codex_plus_core::official_login::member_uses_official_login_transport(relay),
        default_model: codex_plus_core::relay_config::relay_profile_model(relay).trim().to_string(),
        non_native_models: models.iter().filter(|model| !native_models::is_candidate(model)).cloned().collect(),
        models,
        key_count: key_pool::expand_keys(relay).len(),
        keys: Vec::new(),
        enabled,
        source: source.to_string(),
        price,
        model_prices,
        model_windows: Default::default(),
        context_window: None,
        model_max_output_tokens: Default::default(),
        max_output_tokens: (relay.anthropic_max_tokens > 0).then_some(relay.anthropic_max_tokens),
        auto_compact: Default::default(),
        model_metadata: relay.model_metadata.clone(),
        image_models: codex_plus_core::gateway::images::provider_image_models(relay),
        account_revision: if account == "chatgpt" {
            codex_plus_core::native_auth::saved_account_revision(&relay.auth_contents)
        } else {
            None
        },
        account,
        plan: codex_plus_core::gateway::accounts::account_plan(relay),
        subscription_until_ms: codex_plus_core::gateway::accounts::subscription_until_ms(relay),
        lent_to_codex: codex_plus_core::official_login::is_lent_to_codex(relay),
        reset_credits: codex_plus_core::gateway::reset_credits::cached(&relay.id),
        proxy: String::new(),
        effective_proxy: relay.gateway_proxy.clone().unwrap_or_default(),
        proxy_profile_id: String::new(),
        key_rpm: None,
        key_concurrency: None,
        strip_image_generation_tool: relay.strip_image_generation_tool,
        strip_responses_image_detail: relay.strip_responses_image_detail,
        strip_responses_output_encrypted_content: relay.strip_responses_output_encrypted_content,
        image_compress: relay.image_compress,
        zstd_request_compression: relay.zstd_request_compression,
        compaction_model: relay.compaction_model.clone(),
        disable_tool_search: relay.disable_tool_search,
        local_compaction_prompt_at_end: relay.local_compaction_prompt_at_end,
        multi_agent: relay.multi_agent.clone(),
        upstream_new: upstream.0,
        upstream_gone: upstream.1,
        quota: codex_plus_core::gateway::quota::quota_for_relay(relay),
        quota_api: codex_plus_core::gateway::quota::supports(relay),
        subscription_policy: None,
        subscription_block_reason: None,
        balance_api: codex_plus_core::gateway::balance::has_balance_api(relay),
        balance_revision: String::new(),
        newapi_access: None,
        responses_files: false,
        responses_files_default: false,
        custom_headers: codex_plus_core::gateway::provider_headers::view(relay),
        owner: None,
        linked_codex_relay: None,
        credentials: Vec::new(),
        active_key_id: relay.active_api_key_id.clone(),
        rotation: Default::default(),
        rotation_set: false,
    }
}

fn account_kind(relay: &RelayProfile) -> String {
    if codex_plus_core::official_login::member_uses_official_login_transport(relay) {
        return "chatgpt".to_string();
    }
    serde_json::from_str::<serde_json::Value>(&relay.auth_contents)
        .ok()
        .and_then(|value| {
            value
                .get(codex_plus_core::gateway::accounts::ACCOUNT_KIND_FIELD)
                .and_then(|kind| kind.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

fn default_model_view(
    gateway: &GatewaySettings,
    runtime: &GatewaySettings,
    binding: &AgentBinding,
) -> (String, Option<&'static str>, bool) {
    use codex_plus_core::gateway::route::model_entry_members;

    let model = apply::resolved_default_model(runtime, binding);
    let (selected, _) = codex_plus_core::model_suffix::parse_model_suffix(binding.model.trim());
    let status = binding.selection_for(&selected).map(|_| {
        if !model.eq_ignore_ascii_case(&selected) {
            "fallback"
        } else if model_entry_members(runtime, binding, &selected).is_empty() {
            "invalid"
        } else {
            "available"
        }
    });
    let differs = if !model.is_empty() {
        let actual = model_entry_members(runtime, binding, &model);
        let local = model_entry_members(gateway, binding, &model);
        actual.len() != local.len() || actual.iter().zip(&local).any(|((actual, actual_model), (local, local_model))| {
            actual.id != local.id
                || actual.name != local.name
                || actual_model != local_model
                || runtime.provider(&actual.id).map(|provider| &provider.source)
                    != gateway.provider(&local.id).map(|provider| &provider.source)
        })
    } else {
        false
    };
    (model, status, differs)
}

/// 界面上显示的自动组列表，附带是否隐藏、是否修改过设置以及是否存有自定义成员顺序。
fn auto_group_views(gateway: &GatewaySettings) -> Vec<AutoGroupView> {
    codex_plus_core::gateway::route::auto_groups(gateway)
        .into_iter()
        .map(|group| {
            let key = group.name.to_ascii_lowercase();
            let saved = gateway.auto_groups.get(&key);
            AutoGroupView {
                hidden: saved.is_some_and(|settings| settings.hidden),
                customized: saved.is_some(),
                order_customized: saved.is_some_and(|settings| !settings.member_order.is_empty()),
                group,
            }
        })
        .collect()
}

/// 路由页的 Agent 列表：已接入的在前，其余保持「Agent 接入」里的顺序；Claude Desktop 完整功能模式
/// 的内部绑定不单列（它和 Claude Desktop 共用一份路由组）。成员的可用性按带拓展供应商的运行视图算。
fn agent_group_views(
    gateway: &GatewaySettings,
    runtime: &GatewaySettings,
    visible_agents: &[ToolId],
) -> Vec<AgentGroupsView> {
    // 即便通用客户端暂时卸载，也要能在路由页找到源组、取消对它的共享。
    let mut agents = visible_agents.to_vec();
    for (owner, groups) in &gateway.agent_groups {
        for group in groups.iter().filter(|group| !group.shared_with.is_empty()) {
            for id in std::iter::once(owner).chain(&group.shared_with) {
                if let Ok(agent) = parse_agent(id) && !agents.contains(&agent) {
                    agents.push(agent);
                }
            }
        }
    }
    let mut views: Vec<AgentGroupsView> = agents
        .iter()
        .filter(|agent| codex_plus_core::gateway::store::group_owner(agent.as_str()) == agent.as_str())
        .map(|agent| {
            let scoped = runtime.for_agent(agent);
            let binding = scoped.binding(agent).cloned().unwrap_or_default();
            let groups = gateway.groups_for(agent.as_str()).into_owned();
            let shared_from = gateway.incoming_groups(agent.as_str())
                .filter(|(_, group)| groups.contains(group))
                .map(|(source, group)| (group.id.clone(), source.to_string()))
                .collect();
            let mut unavailable = std::collections::BTreeMap::new();
            for group in &groups {
                let models = group
                    .members
                    .iter()
                    .map(|member| member.model.as_str())
                    .chain(std::iter::once(group.image_input_model.as_str()));
                for model in models {
                    if let Some(reason) =
                        codex_plus_core::gateway::route::member_unavailable_reason(&scoped, &binding, model)
                    {
                        unavailable.insert(model.trim().to_string(), reason.to_string());
                    }
                }
            }
            AgentGroupsView {
                agent: agent.as_str().to_string(),
                name: codex_plus_core::tools::tool_display_name(agent).to_string(),
                connected: gateway.binding(agent).is_some_and(|binding| binding.enabled),
                customized: gateway.has_own_groups(agent.as_str()),
                groups,
                shared_from,
                unavailable,
            }
        })
        .collect();
    // 稳定排序：已接入的在前，其余次序不变。
    views.sort_by_key(|view| !view.connected);
    views
}

fn build_payload(settings: &BackendSettings, gateway: GatewaySettings) -> GatewayPayload {
    let port = port();
    let runtime_gateway = gateway.clone().with_extension_providers();
    let pool = gateway
        .providers
        .iter()
        .map(|provider| GatewayPoolEntry {
            responses_files: provider.extra.get("responsesFiles").and_then(serde_json::Value::as_bool) == Some(true),
            responses_files_default: provider.extra.contains_key("responsesFilesDefault"),
            keys: apply::provider_keys(&provider.relay),
            balance_revision: codex_plus_core::gateway::balance::balance_revision(provider),
            newapi_access: apply::provider_newapi_access(provider),
            subscription_policy: provider.subscription_policy.clone(),
            subscription_block_reason: codex_plus_core::gateway::quota::dispatch_decision(&gateway, &provider.relay).err().map(|blocked| blocked.message),
            model_windows: provider.model_windows.clone(),
            context_window: provider.context_window,
            model_max_output_tokens: provider.model_max_output_tokens.clone(),
            max_output_tokens: provider.max_output_tokens.or_else(|| {
                (provider.relay.anthropic_max_tokens > 0)
                    .then_some(provider.relay.anthropic_max_tokens)
            }),
            auto_compact: provider.auto_compact.clone(),
            proxy: provider.proxy.clone(),
            effective_proxy: gateway.effective_proxy_for_provider(provider).unwrap_or_default(),
            proxy_profile_id: provider.proxy_profile_id.clone(),
            key_rpm: provider.key_rpm,
            key_concurrency: provider.key_concurrency,
            owner: codex_plus_core::gateway::codex_link::owner_of(provider),
            linked_codex_relay: provider.linked_codex_relay.clone(),
            credentials: codex_plus_core::gateway::credentials::views(provider),
            rotation: codex_plus_core::gateway::credentials::rotation(provider, &gateway),
            rotation_set: provider.credentials.rotation.is_some(),
            ..pool_entry(
                &provider.relay,
                provider.enabled,
                &provider.source,
                provider.price.clone(),
                provider.model_prices.clone(),
                (
                    provider.upstream_new.clone(),
                    provider.upstream_gone.clone(),
                ),
            )
        })
        .collect();
    let codex_aggregates = apply::codex_aggregates(settings, &gateway);
    let codex_official = apply::codex_official_accounts(settings)
        .into_iter()
        .map(|relay| GatewaySourceEntry {
            id: relay.id.clone(),
            name: codex_plus_core::gateway::accounts::mask_account_name(&relay.name),
        })
        .collect();
    let codex_providers = apply::codex_importable(settings)
        .into_iter()
        .map(|relay| {
            pool_entry(
                relay,
                true,
                "",
                None,
                Default::default(),
                Default::default(),
            )
        })
        .collect();
    let drift_ctx = ApplyContext::default_paths(port);
    let resident = codex_plus_core::resident_helper::resident_helper_port();
    let helper_running = resident.is_some();
    let codex_proxy_pending = codex_plus_core::launcher::required_fixed_helper_port(settings)
        .is_some_and(|required| resident != Some(required));
    let activity = activity::snapshot();
    let visible_agents = listed_agents(&gateway);
    let agents = visible_agents
        .iter()
        .map(|agent| {
            let binding = gateway.binding(agent);
            let enabled = binding.is_some_and(|binding| binding.enabled);
            let (default_model, default_selection_status, default_model_differs) = binding
                .map(|binding| default_model_view(&gateway.for_agent(agent), &runtime_gateway.for_agent(agent), binding))
                .unwrap_or_default();
            GatewayAgentView {
                agent: agent.as_str().to_string(),
                name: codex_plus_core::tools::tool_display_name(agent).to_string(),
                version: agent_version(agent),
                config_path: agent_config_path(agent),
                hint: codex_plus_core::gateway::agents::spec(agent.as_str())
                    .map(|spec| spec.hint.to_string())
                    .unwrap_or_default(),
                enabled,
                requires_disconnect_preview: enabled
                    || match agent {
                        ToolId::Codex => settings.active_relay_id == apply::CODEX_GATEWAY_RELAY_ID,
                        ToolId::Claude => claude::current_provider_id(&drift_ctx.claude)
                            .is_ok_and(|id| id == GATEWAY_PROVIDER_ID),
                        _ => false,
                    },
                base_url: apply::gateway_base_url(port, agent),
                default_model,
                default_selection_status,
                default_model_differs,
                // 与默认模型、独立 Claude 窗口和 /models 使用同一次运行时供应商合并。
                models: codex_plus_core::gateway::server::exposed_models(&runtime_gateway, agent),
                drift: binding
                    .filter(|binding| binding.enabled)
                    .and_then(|_| codex_plus_core::gateway::drift::check(&drift_ctx, agent))
                    .map(|mut found| {
                        found.endpoint =
                            codex_plus_core::gateway::diagnostics::safe_endpoint(&found.endpoint)
                                .unwrap_or_default();
                        found
                    }),
                diagnostics: Some(codex_plus_core::gateway::diagnostics::inspect(
                    &drift_ctx,
                    agent,
                    &runtime_gateway,
                    helper_running,
                    &activity,
                )),
                own_models: codex_plus_core::gateway::own_models::own_models(
                    &drift_ctx, agent, binding,
                ),
                direct_pool_provider: (*agent == ToolId::Claude && !enabled)
                    .then(|| codex_plus_core::gateway::claude_direct::current_pool_provider(&drift_ctx))
                    .flatten(),
            }
        })
        .collect();
    let claude_providers = claude::load(&ClaudeContext::default_paths())
        .map(|payload| {
            payload
                .providers
                .into_iter()
                .filter(|provider| provider.id != GATEWAY_PROVIDER_ID)
                .map(|provider| GatewaySourceEntry {
                    id: provider.id,
                    name: provider.name,
                })
                .collect()
        })
        .unwrap_or_default();
    let grok_profiles = settings
        .tools
        .get(&ToolId::Grok)
        .map(|config| {
            config
                .relay_profiles
                .iter()
                .map(|profile| GatewaySourceEntry {
                    id: profile.id.clone(),
                    name: profile.name.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    let groups = gateway.groups.clone();
    let agent_groups = agent_group_views(&gateway, &runtime_gateway, &visible_agents);
    let auto_groups = auto_group_views(&gateway);
    // 生图选项和 Codex WebSocket 状态都要在清掉供应商之前算。
    let image_options = codex_plus_core::gateway::images::options(&gateway);
    let image_auto = codex_plus_core::gateway::images::auto_choice(&gateway);
    let codex_connected = gateway
        .binding(&ToolId::Codex)
        .is_some_and(|binding| binding.enabled);
    let codex_websocket_status = codex_plus_core::gateway::diagnostics::codex_websocket_status(
        &drift_ctx.codex_home,
        settings,
        &gateway,
        codex_connected,
    );
    let mut gateway = gateway;
    gateway.providers.clear();
    // 身份摘要只在后端比较，模型选择器复用已脱敏的凭据列表。
    for binding in gateway.bindings.values_mut() {
        for choice in binding.native_model_defaults.values_mut() {
            choice.account_fingerprint.clear();
        }
    }
    let proxy_profiles = gateway
        .proxy_profiles
        .iter()
        .map(|profile| GatewayProxyProfileView {
            id: profile.id.clone(),
            name: profile.name.clone(),
            url: profile.url.clone(),
            no_proxy: profile.no_proxy.clone(),
        })
        .collect();
    let show_proxy_middleware = gateway.show_proxy_middleware;
    let outbound_proxy = gateway.outbound_proxy.clone();
    GatewayPayload {
        image_options,
        image_auto,
        codex_websocket_status,
        gateway,
        port,
        helper_running,
        codex_proxy_pending,
        relay_profiles_enabled: settings.relay_profiles_enabled,
        pool,
        proxy_profiles,
        show_proxy_middleware,
        outbound_proxy,
        groups,
        agent_groups,
        auto_groups,
        agents,
        health: key_pool::snapshot(std::time::Instant::now()),
        activity,
        speeds: codex_plus_core::gateway::speed::snapshot(),
        codex_providers,
        subscriptions: codex_plus_core::gateway::subscriptions::views(),
        claude_providers,
        cc_switch_claude: source_entries(codex_plus_core::claude_provider_sources::cc_switch_entries()),
        claude_mom_profiles: source_entries(codex_plus_core::claude_provider_sources::claude_mom_entries()),
        magpie_providers: source_entries(codex_plus_core::magpie_import::entries()),
        grok_profiles,
        opencode_keys: codex_plus_core::gateway::opencode::load_stored_keys()
            .into_iter()
            .map(|(key, _)| GatewaySourceEntry {
                id: key.id,
                name: key.name,
            })
            .collect(),
        codex_aggregates,
        codex_official,
    }
}

fn saved_native_accounts(
    gateway: &GatewaySettings,
    live: &str,
    selected_ref: Option<&str>,
) -> (Vec<NativeAuthAccount>, Option<String>, Option<String>) {
    let mut accounts: Vec<NativeAuthAccount> = Vec::new();
    let mut scopes = HashMap::<String, (usize, u8)>::new();
    let mut matching = HashMap::new();
    for provider in &gateway.providers {
        let relay = &provider.relay;
        let extra = relay.accounts.iter().filter(|entry| !entry.id.is_empty() && !entry.id.contains('~'));
        let entries = std::iter::once((relay.id.clone(), &relay.name, &relay.auth_contents)).chain(extra.filter_map(|entry| {
            let id = format!("{}~{}", relay.id, entry.id);
            // 若旧数据中存在同名供应商，拒绝产生歧义选项。
            gateway.provider(&id).is_none().then_some((id, &entry.name, &entry.auth_contents))
        }));
        for (id, name, auth) in entries {
            if !codex_plus_core::native_auth::can_select_native_login(auth) { continue; }
            let Some(account_revision) = codex_plus_core::native_auth::saved_account_revision(auth) else {
                continue;
            };
            let priority = if selected_ref == Some(id.as_str()) { 3 }
                else if provider.source != "native:external" { 2 } else { 1 };
            if !live.trim().is_empty() && codex_plus_core::native_auth::same_account(live, auth) {
                matching.insert(id.clone(), priority);
            }
            let item = NativeAuthAccount {
                id,
                account_revision,
                name: name.clone(),
                email: String::new(),
                workspace_id: codex_plus_core::official_login::chatgpt_account_id_from_auth_contents(auth),
                source: provider.source.clone(),
            };
            // 同一账号保留当前选择，其次是正式账号、最新备份。实际登录标签也必须指向去重后的那一行。
            if let Some(scope) = codex_plus_core::native_auth::account_scope(auth) {
                if let Some((slot, old)) = scopes.get_mut(&scope) {
                    if priority >= *old { accounts[*slot] = item; *old = priority; }
                    continue;
                }
                scopes.insert(scope, (accounts.len(), priority));
            }
            accounts.push(item);
        }
    }
    let current = accounts.iter().filter_map(|item| matching.get(&item.id).map(|priority| (*priority, item)))
        .max_by_key(|(priority, _)| *priority).map(|(_, item)| (item.id.clone(), item.name.clone()));
    let (id, name) = current.unzip();
    (accounts, id, name)
}

/// 权限被拒时说明是哪个文件、怎么查，只报「拒绝访问」用户无从下手（#4029）。
fn native_auth_read_hint(kind: std::io::ErrorKind) -> &'static str {
    if kind == std::io::ErrorKind::PermissionDenied {
        "：当前系统账户没有读取权限。请检查这个文件和所在文件夹的权限与所有者，不要用管理员身份运行 Codex 或 Codex++"
    } else {
        ""
    }
}

fn native_auth_state() -> anyhow::Result<NativeAuthState> {
    let settings = SettingsStore::default().load().context("读取 Codex++ 设置失败")?;
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    let auth_path = home.join("auth.json");
    let live = match std::fs::read_to_string(&auth_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            let hint = native_auth_read_hint(error.kind());
            return Err(error).with_context(|| format!("无法读取 {}{hint}", auth_path.display()));
        }
    };
    let gateway = GatewayStore::default().load().context("读取本地服务配置失败")?;
    let has_native_login = codex_plus_core::official_login::official_login_from_auth_contents(&live).is_some();
    let (accounts, actual_account_ref, name) = saved_native_accounts(
        &gateway, &live, codex_plus_core::native_auth::selection_account_ref(&settings),
    );
    let live_local = serde_json::from_str::<serde_json::Value>(&live)
        .ok()
        .and_then(|auth| auth.get("tokens").cloned())
        .is_some_and(|tokens| codex_plus_core::chatgpt_compat::is_local_login_tokens(&tokens))
        || codex_plus_core::codex_login_proxy::active_for(&home);
    let actual_label = name.unwrap_or_else(|| {
        if has_native_login { "ChatGPT".into() } else if live_local { "纯 API（已解锁更多入口）".into() } else { String::new() }
    });
    let mut drift = match settings.native_auth_selection.as_ref() {
        Some(codex_plus_core::settings::NativeAuthSelection::None) if has_native_login => {
            Some("当前 auth 仍有登录凭据".to_string())
        }
        Some(codex_plus_core::settings::NativeAuthSelection::Account { account_ref })
            if actual_account_ref.as_deref() != Some(account_ref.as_str()) =>
        {
            Some("当前 auth 与显式选择不一致".to_string())
        }
        _ => None,
    };
    let managed = settings.active_relay_id == apply::CODEX_GATEWAY_RELAY_ID;
    let config = std::fs::read_to_string(home.join("config.toml")).unwrap_or_default();
    let live_official = if managed {
        codex_plus_core::relay_config::relay_session_provider_from_config(&config)
            == codex_plus_core::settings::RelaySessionProvider::Openai
    } else {
        codex_plus_core::native_auth::config_accepts_openai_login(&config)
    };
    let blocked_reason = {
        let binding_enabled = gateway.binding(&ToolId::Codex).is_some_and(|binding| binding.enabled);
        let taken_over = codex_plus_core::gateway::drift::check(&context(), &ToolId::Codex).is_some();
        let wants_account = matches!(
            settings.native_auth_selection.as_ref(),
            Some(codex_plus_core::settings::NativeAuthSelection::Account { .. })
        );
        native_auth_restart_blocker_for_state(
            settings.chatgpt_compat_enabled,
            settings.native_auth_selection.is_some(),
            managed,
            binding_enabled,
            taken_over,
            wants_account && codex_plus_core::wsl_network::codex_runs_in_wsl(&home),
            wants_account,
            live_official,
        )
    };
    if drift.is_none() && blocked_reason.is_none()
        && settings.active_relay_id == apply::CODEX_GATEWAY_RELAY_ID
        && let Some(selection) = settings.native_auth_selection.as_ref()
    {
        let expected = matches!(selection, codex_plus_core::settings::NativeAuthSelection::Account { .. });
        let saved_official = settings.active_relay_session_provider()
            == codex_plus_core::settings::RelaySessionProvider::Openai;
        if expected != live_official || expected != saved_official {
            drift = Some("当前连接尚未切换到所选登录身份，请重新应用".to_string());
        }
    }
    let local_login = settings.chatgpt_compat_enabled;
    let local_login_blocked_reason = codex_plus_core::chatgpt_compat_apply::local_login_blocker(
        &home,
        codex_on_gateway(&settings, &gateway),
    )?
    .map(str::to_string);
    let local_login_launch_hint = (local_login && !settings.codex_app_auto_takeover)
        .then(|| LOCAL_LOGIN_LAUNCH_HINT.to_string());
    let metadata_repair_available = drift.is_none() && blocked_reason.is_none()
        && codex_plus_core::native_auth::can_repair_chatgpt_metadata(&settings, &live, actual_account_ref.as_deref());
    let current_login_revision = if has_native_login && actual_account_ref.is_none() && !local_login {
        codex_plus_core::native_auth::current_login_revision(&live)
    } else {
        None
    };
    Ok(NativeAuthState {
        current_login_revision,
        metadata_repair_available,
        managed: settings.native_auth_selection.is_some(),
        selection: settings.native_auth_selection,
        actual_account_ref,
        actual_label,
        accounts,
        drift,
        restart_blocked_reason: blocked_reason.map(str::to_string),
        local_login,
        local_login_blocked_reason,
        local_login_launch_hint,
    })
}

const LOCAL_LOGIN_LAUNCH_HINT: &str =
    "「解锁更多入口」要从 Codex++ 启动 Codex 才生效；想直接打开 Codex 也生效，请先在首页打开「自动接管官方 App」";

fn codex_on_gateway(
    settings: &codex_plus_core::settings::BackendSettings,
    gateway: &GatewaySettings,
) -> bool {
    settings.active_relay_id == apply::CODEX_GATEWAY_RELAY_ID
        && gateway.binding(&ToolId::Codex).is_some_and(|binding| binding.enabled)
}

#[allow(clippy::too_many_arguments)]
fn native_auth_restart_blocker_for_state(
    local_login: bool,
    has_selection: bool,
    managed: bool,
    binding_enabled: bool,
    taken_over: bool,
    wsl_account: bool,
    wants_account: bool,
    live_official: bool,
) -> Option<&'static str> {
    if !local_login && !has_selection {
        return None;
    }
    if local_login {
        // 开启「解锁更多入口」时仍保留本地服务连接本身的阻塞，豁免与真实账号有关的两类检查（避免误拦直连自定义供应商）。
        if managed && !binding_enabled {
            Some("Codex 本地服务连接未启用；登录选择已保存，接入后再应用")
        } else if managed && taken_over {
            Some("Codex 配置已由其他工具接管；请先恢复本地服务连接")
        } else {
            None
        }
    } else {
        native_auth_restart_blocker(
            managed,
            binding_enabled,
            taken_over,
            wsl_account,
            wants_account,
            live_official,
        )
    }
}

fn native_auth_restart_blocker(
    managed: bool,
    binding_enabled: bool,
    taken_over: bool,
    wsl_account: bool,
    wants_account: bool,
    live_official: bool,
) -> Option<&'static str> {
    if managed && !binding_enabled {
        Some("Codex 本地服务连接未启用；登录选择已保存，接入后再应用")
    } else if managed && taken_over {
        Some("Codex 配置已由其他工具接管；请先恢复本地服务连接")
    } else if wsl_account {
        Some("WSL 连接不使用官方登录身份；当前选择无法在此连接生效")
    } else if wants_account != live_official && !managed {
        Some("当前直连配置不支持所选登录状态；请先调整连接身份")
    } else {
        None
    }
}

/// 仅管理器主窗口可操作。本机授权独立于网关配置和可导入的设置。
#[tauri::command]
pub fn gateway_request_policy_mode(
    window: tauri::WebviewWindow,
    enabled: Option<bool>,
    confirmed: Option<bool>,
) -> Result<bool, String> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return Err("请在管理器主窗口设置网关拓展开发者模式".to_string());
    }
    if let Some(enabled) = enabled {
        codex_plus_core::extension_gateway::set_request_policy_mode(enabled, confirmed == Some(true))
            .map_err(|error| error.to_string())?;
    }
    codex_plus_core::extension_gateway::request_policy_mode().map_err(|error| error.to_string())
}

#[tauri::command]
pub fn get_native_auth_state() -> CommandResult<NativeAuthState> {
    match native_auth_state() {
        Ok(state) => ok("", state),
        Err(error) => failed(&format!("读取原生登录状态失败：{error:#}"), NativeAuthState {
            managed: false,
            selection: None,
            actual_account_ref: None,
            actual_label: String::new(),
            accounts: Vec::new(),
            drift: Some(format!("{error:#}")),
            restart_blocked_reason: None,
            metadata_repair_available: false,
            current_login_revision: None,
            local_login: false,
            local_login_blocked_reason: None,
            local_login_launch_hint: None,
        }),
    }
}

#[tauri::command]
pub async fn repair_codex_login_metadata(
    window: tauri::WebviewWindow, account_ref: String,
) -> Result<(), String> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return Err("请在管理器主窗口修复登录标记".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || {
        codex_plus_core::native_auth::repair_selected_chatgpt_metadata(&account_ref)
            .map_err(|error| error.to_string())
    }).await.map_err(|error| error.to_string())?
}

#[tauri::command]
pub fn set_native_auth_account(account_ref: Option<String>) -> CommandResult<NativeAuthState> {
    let kind = if account_ref.is_some() { "account" } else { "none" };
    set_codex_login_identity(kind.to_string(), account_ref, None)
}

/// 「Codex 登录身份」：`account` / `current`（ChatGPT 账号）、`api`（切回纯 API，解锁开关照上次的来）、
/// `local`（打开「解锁更多入口」）、`none`（关掉解锁的纯 API）。原生登录选择和解锁开关在这里一起改，不再是两个开关：
/// 先还原假登录再写真账号，两边写 `auth.json` 不会互相覆盖。
#[tauri::command]
pub fn set_codex_login_identity(
    kind: String,
    account_ref: Option<String>,
    account_revision: Option<String>,
) -> CommandResult<NativeAuthState> {
    let result = (|| -> anyhow::Result<NativeAuthState> {
        let home = codex_plus_core::relay_config::default_codex_home_dir();
        let mut local = kind == "local";
        let account_ref = match kind.as_str() {
            "account" => {
                let account_ref = account_ref.context("没有选 ChatGPT 账号")?;
                let gateway = GatewayStore::default().load()?;
                let credential = gateway
                    .credential(&account_ref)
                    .context("所选 ChatGPT 账号不存在")?;
                if !codex_plus_core::native_auth::can_select_native_login(&credential.auth_contents) {
                    anyhow::bail!("所选 ChatGPT 账号凭据不完整，请重新登录后再选择");
                }
                if let Some(expected) = account_revision.as_deref() {
                    codex_plus_core::native_auth::check_saved_account_revision(&credential.auth_contents, expected)?;
                }
                Some(account_ref)
            }
            "local" => {
                let settings = SettingsStore::default().load()?;
                let gateway = GatewayStore::default().load()?;
                if let Some(reason) = codex_plus_core::chatgpt_compat_apply::local_login_blocker(
                    &home,
                    codex_on_gateway(&settings, &gateway),
                )? {
                    anyhow::bail!(reason);
                }
                None
            }
            "current" => Some(account_ref.context("请刷新当前桌面登录")?),
            "none" => None,
            "api" => {
                let settings = SettingsStore::default().load()?;
                let gateway = GatewayStore::default().load()?;
                // 上次开着但现在的供应商用不了：先按关着处理，不挡住切换。
                local = (settings.chatgpt_compat_restore || settings.chatgpt_compat_enabled)
                    && codex_plus_core::chatgpt_compat_apply::local_login_blocker(
                        &home,
                        codex_on_gateway(&settings, &gateway),
                    )?
                    .is_none();
                None
            }
            other => anyhow::bail!("未知的登录身份：{other}"),
        };
        if kind == "current" {
            codex_plus_core::native_auth::select_current_native_login(
                account_ref.as_deref().context("请刷新当前桌面登录")?,
            )?;
        } else {
            let store = SettingsStore::default();
            // 用户在纯 API 下亲手开关过，就以这次为准；切账号、或想恢复却用不了时才继续记着。
            let explicit = matches!(kind.as_str(), "local" | "none") || local;
            codex_plus_core::chatgpt_compat_apply::with_released_login(&home, || {
                apply_chatgpt_compat_and_native_selection(&store, local, explicit, || {
                    if let Some((reference, expected)) = account_ref.as_deref().zip(account_revision.as_deref()) {
                        return codex_plus_core::native_auth::select_saved_native_login(reference, expected);
                    }
                    codex_plus_core::native_auth::set_native_auth_selection(account_ref.as_deref())
                })
            })?;
        }
        notify_settings_changed();
        // 复用网关已有的官方会话身份转换，不能只写 auth 而继续留下 requires_openai_auth=false。
        if apply::sync_codex_identity_after_selection(&context()).is_err() {
            anyhow::bail!("登录选择已保存，但连接身份同步失败，请重新应用；尚未重启 Codex");
        }
        // 兼容服务随下次启动 Codex 起来。上面已经还原过文件，这里不会遇到「等 Codex 退出再迁移」。
        if local {
            codex_plus_core::chatgpt_compat_apply::reconcile(&home, true, false)?;
        }
        notify_settings_changed();
        native_auth_state()
    })();
    match result {
        Ok(state) => ok("登录身份已保存。", state),
        Err(error) => failed(&format!("保存登录身份失败：{error}"),
            native_auth_state().unwrap_or(NativeAuthState {
                managed: false,
                selection: None,
                actual_account_ref: None,
                actual_label: String::new(),
                accounts: Vec::new(),
                drift: Some(error.to_string()),
                restart_blocked_reason: None,
                metadata_repair_available: false,
                current_login_revision: None,
                local_login: false,
                local_login_blocked_reason: None,
                local_login_launch_hint: None,
            })),
    }
}

fn apply_chatgpt_compat_and_native_selection(
    store: &SettingsStore,
    local: bool,
    explicit: bool,
    apply_selection: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut settings = store.load()?;
    let previous = (settings.chatgpt_compat_enabled, settings.chatgpt_compat_restore);
    let next = (local, !explicit && (previous.0 || previous.1));
    let changed = previous != next;
    if changed {
        (settings.chatgpt_compat_enabled, settings.chatgpt_compat_restore) = next;
        store.save(&settings)?;
    }
    if let Err(error) = apply_selection() {
        if changed {
            let mut current = store.load().context("恢复原登录设置时读取失败")?;
            anyhow::ensure!(
                (current.chatgpt_compat_enabled, current.chatgpt_compat_restore) == next
                    && current.native_auth_selection == settings.native_auth_selection,
                "登录设置已被其他操作更新，已保留新设置，请刷新后重试"
            );
            (current.chatgpt_compat_enabled, current.chatgpt_compat_restore) = previous;
            store.save(&current).context("恢复原登录设置失败")?;
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod native_auth_restart_tests {
    use super::{
        apply_chatgpt_compat_and_native_selection, native_auth_restart_blocker,
        native_auth_restart_blocker_for_state,
    };

    #[test]
    fn saved_native_accounts_include_secondary_logins_without_exposing_credentials() {
        use codex_plus_core::gateway::store::{GatewayProvider, GatewaySettings};
        use codex_plus_core::settings::{RelayProfile, RelayAccount};
        let auth = |id: &str| serde_json::json!({"tokens":{
            "account_id": id, "access_token":"fixture-secret", "refresh_token":"test-refresh",
        }}).to_string();
        let relay = RelayProfile {
            id: "pool".into(), name: "First".into(), auth_contents: auth("first"),
            accounts: vec![
                RelayAccount { id:"second".into(), name:"Second".into(), auth_contents: auth("second") },
                RelayAccount { id:"fake".into(), name:"Virtual".into(), auth_contents: auth("acc-local") },
                RelayAccount { id:"bad".into(), name:"Broken".into(), auth_contents: "{}".into() },
                RelayAccount { id:"partial".into(), name:"Legacy".into(),
                    auth_contents: r#"{"tokens":{"account_id":"legacy","access_token":"access"}}"#.into() },
            ], ..Default::default()
        };
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(GatewayProvider::new(relay, "login:chatgpt"));
        let (accounts, selected, label) = super::saved_native_accounts(&gateway, &auth("second"), Some("pool~second"));
        assert_eq!(accounts.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["pool", "pool~second"]);
        let serialized = serde_json::to_value(&accounts).unwrap();
        for (index, id) in ["first", "second"].iter().enumerate() {
            let revision = codex_plus_core::native_auth::saved_account_revision(&auth(id)).unwrap();
            assert_eq!(serialized[index]["accountRevision"], revision);
        }
        assert_ne!(accounts[0].account_revision, accounts[1].account_revision);
        assert_eq!(selected.as_deref(), Some("pool~second"));
        assert_eq!(label.as_deref(), Some("Second"));
        assert!(!serde_json::to_string(&accounts).unwrap().contains("fixture-secret"));
    }

    #[test]
    fn unavailable_connection_never_promises_that_a_restart_will_apply_the_login() {
        assert!(native_auth_restart_blocker(true, false, false, false, true, false).is_some());
        assert!(native_auth_restart_blocker(true, true, true, false, true, false).is_some());
        assert!(native_auth_restart_blocker(true, true, false, true, true, false).is_some());
        assert!(native_auth_restart_blocker(false, false, false, false, true, false).is_some());
        assert!(native_auth_restart_blocker(false, false, false, false, false, true).is_some());
        assert_eq!(native_auth_restart_blocker(false, false, false, false, true, true), None);
        assert_eq!(native_auth_restart_blocker(false, false, false, false, false, false), None);
        assert_eq!(native_auth_restart_blocker(true, true, false, false, true, true), None);
    }

    #[test]
    fn set_codex_login_identity_rolls_back_chatgpt_compat_when_selection_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = codex_plus_core::settings::SettingsStore::new(dir.path().join("settings.json"));
        let mut initial = store.load().unwrap();
        initial.chatgpt_compat_enabled = false;
        store.save(&initial).unwrap();

        let err = apply_chatgpt_compat_and_native_selection(&store, true, true, || {
            anyhow::bail!("simulated native auth selection failure")
        });
        assert!(err.is_err());
        assert!(
            !store.load().unwrap().chatgpt_compat_enabled,
            "set_native_auth_selection 失败时应回滚 chatgpt_compat_enabled 原值"
        );

        // 反过来：原值为 true、切到 false 失败时也应恢复为 true。
        let mut enabled = store.load().unwrap();
        enabled.chatgpt_compat_enabled = true;
        store.save(&enabled).unwrap();
        let err = apply_chatgpt_compat_and_native_selection(&store, false, true, || {
            anyhow::bail!("simulated native auth selection failure")
        });
        assert!(err.is_err());
        assert!(
            store.load().unwrap().chatgpt_compat_enabled,
            "从 true 切到 false 失败时应恢复为 true"
        );
    }

    #[test]
    fn unlock_choice_survives_a_round_trip_through_a_chatgpt_account() {
        let dir = tempfile::tempdir().unwrap();
        let store = codex_plus_core::settings::SettingsStore::new(dir.path().join("settings.json"));
        let state = || {
            let settings = store.load().unwrap();
            (settings.chatgpt_compat_enabled, settings.chatgpt_compat_restore)
        };
        let apply = |local, explicit| {
            apply_chatgpt_compat_and_native_selection(&store, local, explicit, || Ok(())).unwrap()
        };
        apply(true, true);
        assert_eq!(state(), (true, false));
        // 切到 ChatGPT 账号、再换一个账号：都记得原来开着。
        apply(false, false);
        apply(false, false);
        assert_eq!(state(), (false, true));
        // 切换失败时两个值一起回滚。
        assert!(
            apply_chatgpt_compat_and_native_selection(&store, true, true, || anyhow::bail!("x")).is_err()
        );
        assert_eq!(state(), (false, true));
        // 切回纯 API 后恢复；用户自己关掉的不再恢复。
        apply(true, true);
        assert_eq!(state(), (true, false));
        apply(false, true);
        apply(false, false);
        assert_eq!(state(), (false, false));
    }

    #[test]
    fn local_login_keeps_connection_blockers_while_exempting_account_blockers() {
        // 本地服务连接未启用、配置被其他工具接管：即使 chatgpt_compat_enabled=true 也应保留阻塞。
        assert_eq!(
            native_auth_restart_blocker_for_state(true, true, true, false, false, false, false, false),
            Some("Codex 本地服务连接未启用；登录选择已保存，接入后再应用")
        );
        assert_eq!(
            native_auth_restart_blocker_for_state(true, false, true, false, false, false, false, false),
            Some("Codex 本地服务连接未启用；登录选择已保存，接入后再应用")
        );
        assert_eq!(
            native_auth_restart_blocker_for_state(true, true, true, true, true, false, false, false),
            Some("Codex 配置已由其他工具接管；请先恢复本地服务连接")
        );
        // 与账号有关的两类（WSL 官方登录、直连 wants_account != live_official）继续豁免，不误拦直连场景。
        assert_eq!(
            native_auth_restart_blocker_for_state(true, true, true, true, false, true, false, false),
            None
        );
        assert_eq!(
            native_auth_restart_blocker_for_state(true, true, false, false, false, false, false, true),
            None,
            "直连自定义供应商带 requires_openai_auth=true 时不应误拦"
        );
        assert_eq!(
            native_auth_restart_blocker_for_state(true, true, false, false, false, false, false, false),
            None
        );
    }
}

fn current_payload() -> Option<GatewayPayload> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    let gateway = GatewayStore::default().load().ok()?;
    Some(build_payload(&settings, gateway))
}

static APP: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

pub fn set_app_handle(app: tauri::AppHandle) {
    let _ = APP.set(app);
}

/// 设置改动事件：主窗口收到后重新读取设置。
pub const SETTINGS_CHANGED_EVENT: &str = "codex-plus-settings-changed";

/// Codex 接入网关会改直连模式的设置（加入 / 删除托管供应商、切换当前供应商），
/// Codex 设置页也会经桥接写设置：通知主窗口重新读取，免得它拿旧设置整份写回。
pub(crate) fn notify_settings_changed() {
    if let Some(app) = APP.get() {
        let _ = tauri::Emitter::emit(app, SETTINGS_CHANGED_EVENT, ());
    }
}

/// Codex 断开网关后若落到官方登录 / 内置 OpenAI 供应商，本地账号用不了：关掉「解锁更多入口」，返回要追加的提示。
fn codex_login_fallback_notice(agent: &str) -> &'static str {
    if agent != "codex" {
        return "";
    }
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    match codex_plus_core::chatgpt_compat_apply::fall_back_when_blocked(&home, &SettingsStore::default()) {
        Ok(true) => codex_plus_core::chatgpt_compat_apply::FELL_BACK_NOTICE,
        _ => "",
    }
}

fn respond<T>(
    success: &str,
    failure: &str,
    result: anyhow::Result<T>,
) -> CommandResult<Option<GatewayPayload>> {
    notify_settings_changed();
    match result {
        Ok(_) => ok(success, current_payload()),
        Err(error) => failed(&format!("{failure}：{error:#}"), current_payload()),
    }
}

/// 共享供应商或路由组变了：开着的 Agent 重写配置，让它的模型列表跟上。重写失败只记日志。
///
/// 走合并版：模型多时单轮较慢，一次保存又会连带好几处触发，重叠的请求直接并进
/// 正在跑的那一轮，不再各自占一个阻塞线程（#3599）。
fn refresh_agents<T>(result: anyhow::Result<T>) -> anyhow::Result<T> {
    notify_settings_changed();
    if result.is_ok()
        && let Err(error) = apply::refresh_enabled_coalesced(&context())
    {
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "gateway.refresh_agents_failed",
            serde_json::json!({ "message": format!("{error:#}") }),
        );
    }
    result
}

async fn run_provider_save(
    save: impl FnOnce() -> CommandResult<Option<GatewayPayload>> + Send + 'static,
) -> CommandResult<Option<GatewayPayload>> {
    match tauri::async_runtime::spawn_blocking(save).await {
        Ok(result) => result,
        Err(error) => failed(&format!("供应商保存任务异常结束：{error}"), None),
    }
}

#[cfg(test)]
mod provider_save_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn proxy_profile_commands_keep_the_independent_proxy_when_saving_prices() {
        use codex_plus_core::gateway::store::{GatewayProvider, ProviderPrice};
        const CHILD: &str = "CODEX_PLUS_TEST_PROXY_PROFILE_COMMANDS";
        if std::env::var_os(CHILD).is_none() {
            let temp = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "gateway_commands::provider_save_tests::proxy_profile_commands_keep_the_independent_proxy_when_saving_prices"])
                .env(CHILD, "1")
                .env("CODEX_HOME", temp.path().join("codex"))
                .env("CODEX_PLUS_STATE_DIR", temp.path().join("state"))
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let mut provider = GatewayProvider::new(RelayProfile {
            id: "priced".into(),
            base_url: "https://api.test/v1".into(),
            ..Default::default()
        }, "test");
        provider.proxy = "http://a.test:8080".into();
        GatewayStore::default().save(&GatewaySettings {
            providers: vec![provider],
            ..Default::default()
        }).unwrap();
        tauri::async_runtime::block_on(async {
            let profile = GatewayProxyProfile {
                id: "b".into(), name: "B".into(), url: "http://b.test:8080".into(),
                no_proxy: ".internal.test".into(),
            };
            let mut outbound = GatewayOutboundProxySettings::default();
            outbound.plugin_git.profile_id = "b".into();
            let saved = save_gateway_proxy_settings(None, Some(vec![profile]), Some(outbound)).await;
            let saved = serde_json::to_value(saved).unwrap();
            assert_eq!(saved["status"], "ok");
            assert_eq!(saved["outboundProxy"]["pluginGit"]["profileId"], "b");
            let wired = set_gateway_provider_proxy_profile("priced".into(), "b".into()).await;
            let wired = serde_json::to_value(wired).unwrap();
            assert_eq!(wired["pool"][0]["proxy"], "http://a.test:8080");
            assert_eq!(wired["pool"][0]["effectiveProxy"], "http://b.test:8080");
            let price = ProviderPrice { input: 5.0, currency: "USD".into(), ..Default::default() };
            let priced = save_gateway_provider_extras("priced".into(), Some(price), None, None).await;
            assert_eq!(serde_json::to_value(priced).unwrap()["status"], "ok");
            let restored = set_gateway_provider_proxy_profile("priced".into(), String::new()).await;
            let restored = serde_json::to_value(restored).unwrap();
            assert_eq!(restored["pool"][0]["price"]["input"], 5.0);
            assert_eq!(restored["pool"][0]["effectiveProxy"], "http://a.test:8080");
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slow_provider_save_leaves_runtime_responsive() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let mut save = std::pin::pin!(run_provider_save(move || {
            started_tx.send(()).unwrap();
            finish_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            ok("saved", None)
        }));

        tokio::select! {
            result = &mut save => panic!("Save completed before the runtime released it: {}", result.status),
            started = started_rx => started.unwrap(),
        }
        finish_tx.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), save).await.unwrap();
        assert_eq!(result.status, "ok");
        assert_eq!(result.message, "saved");
    }
}

/// Codex 直连供应商改了（保存设置后调用）：引用它们的共享供应商读取时就是现值，路由不用管；
/// 开着的 Agent 配置里写着模型列表，在后台重写一遍，不拖慢保存。
pub(crate) fn refresh_after_codex_profiles_changed() {
    std::thread::spawn(|| {
        if GatewayStore::default().load().is_ok_and(|gateway| gateway.any_enabled()) {
            let _ = refresh_agents(Ok(()));
        }
    });
}

fn refresh_group_agents<T>(result: anyhow::Result<T>) -> anyhow::Result<T> {
    let saved = result?;
    apply::refresh_enabled_coalesced_wait(&context())
        .context("模型组设置已保存，但 Agent 配置刷新失败")?;
    Ok(saved)
}

fn notify_codex_model_catalog_changed() {
    tauri::async_runtime::spawn(async {
        let instances = crate::commands::list_codex_multi_instances().await;
        if instances.status != "ok" {
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "gateway.catalog_notification_failed",
                serde_json::json!({ "message": instances.message }),
            );
            return;
        }
        for instance in instances.payload.instances.into_iter().filter(|instance| instance.running) {
            tauri::async_runtime::spawn(async move {
                let port = instance.debug_port;
                let notify = async {
                    for target in codex_plus_core::cdp::list_targets(port).await? {
                        if !matches!(codex_plus_core::cdp::extension_cdp_kind(&target), Some("main" | "quick-chat")) {
                            continue;
                        }
                        let Some(url) = target.web_socket_debugger_url.as_deref() else {
                            continue;
                        };
                        codex_plus_core::cdp::validate_cdp_websocket_url(url, port)?;
                        codex_plus_core::bridge::evaluate_script(
                            url,
                            "void window.__codexPlusModelCatalogRuntime?.refresh?.()",
                        ).await?;
                    }
                    anyhow::Ok(())
                };
                let result = tokio::time::timeout(Duration::from_secs(3), notify).await;
                if !matches!(result, Ok(Ok(()))) {
                    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                        "gateway.catalog_notification_failed",
                        serde_json::json!({ "debugPort": port, "message": format!("{result:?}") }),
                    );
                }
            });
        }
    });
}

/// 界面每隔几秒轮询一次：读设置、gateway.json、检查各 Agent 配置漂移都是文件 IO，
/// 放到阻塞线程池里做，不占主线程。返回格式不变。
#[tauri::command]
pub async fn load_gateway(
    window: tauri::WebviewWindow,
    rescan_agents: Option<bool>,
) -> CommandResult<Option<GatewayPayload>> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed("请从管理器主窗口操作。", None);
    }
    load_gateway_impl(rescan_agents).await
}

pub(crate) async fn load_gateway_impl(
    rescan_agents: Option<bool>,
) -> CommandResult<Option<GatewayPayload>> {
    match tauri::async_runtime::spawn_blocking(move || {
        if rescan_agents == Some(true) {
            *INSTALLED_AGENTS.lock().unwrap_or_else(|err| err.into_inner()) = None;
        }
        load_gateway_blocking()
    }).await {
        Ok(result) => result,
        Err(error) => failed(&format!("读取网关状态失败：{error}"), None),
    }
}

/// 托盘面板使用的网关快照。与主窗口共用构造逻辑，但清除每个 Agent 的本地访问令牌。
#[tauri::command]
pub async fn load_tray_gateway() -> CommandResult<Option<GatewayPayload>> {
    let mut result = load_gateway_impl(None).await;
    if let Some(payload) = result.payload.as_mut() {
        for binding in payload.gateway.bindings.values_mut() {
            binding.token.clear();
        }
    }
    result
}

/// #3625：仅恢复已配置的监听。不能借「启动」重写第一个 Agent 的配置或重置令牌。
#[tauri::command]
pub async fn start_configured_helper() -> CommandResult<Option<GatewayPayload>> {
    match tauri::async_runtime::spawn_blocking(|| {
        if sync_resident_helper().is_some() {
            ok("本地服务已启动。", current_payload())
        } else {
            failed("常驻代理暂未启动，请检查本地服务端口及占用情况。", current_payload())
        }
    }).await {
        Ok(result) => result,
        Err(error) => failed(&format!("启动本地服务失败：{error}"), None),
    }
}

fn load_gateway_blocking() -> CommandResult<Option<GatewayPayload>> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    match GatewayStore::default().load() {
        Ok(gateway) => ok("网关状态已加载。", Some(build_payload(&settings, gateway))),
        Err(error) => failed(&format!("读取网关状态失败：{error:#}"), None),
    }
}

#[derive(Clone)]
struct DisconnectPreviewGrant {
    agent: String,
    fingerprint: String,
    expires_at: Instant,
    /// 这份预览没法逐项列出改动，只能「完整切换并断开」（见 `DisconnectPreview::full_switch`）。
    full_switch: bool,
}

static DISCONNECT_PREVIEWS: OnceLock<Mutex<HashMap<String, DisconnectPreviewGrant>>> =
    OnceLock::new();

#[derive(Debug, Clone, Serialize)]
pub struct GatewayDisconnectPreviewPayload {
    pub preview: Option<codex_plus_core::gateway::disconnect_preview::DisconnectPreview>,
}

fn disconnect_previews() -> &'static Mutex<HashMap<String, DisconnectPreviewGrant>> {
    DISCONNECT_PREVIEWS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 取得断开预览。token 仅进程内有效，且五分钟后过期。
#[tauri::command]
pub async fn preview_gateway_disconnect(
    agent: String,
) -> CommandResult<GatewayDisconnectPreviewPayload> {
    match tauri::async_runtime::spawn_blocking(move || {
        preview_gateway_disconnect_blocking(&agent)
    })
    .await
    {
        Ok(result) => result,
        Err(_) => failed(
            "生成断开预览失败，请重新获取。",
            GatewayDisconnectPreviewPayload { preview: None },
        ),
    }
}

fn preview_gateway_disconnect_blocking(
    agent: &str,
) -> CommandResult<GatewayDisconnectPreviewPayload> {
    let result: anyhow::Result<_> = (|| {
        let agent = parse_agent(agent)?;
        let settings = SettingsStore::default().load()?;
        let mut preview = codex_plus_core::gateway::disconnect_preview::preview(
            &context(),
            &settings,
            &agent,
        )?;
        if preview.can_disconnect || preview.full_switch.is_some() {
            let token = new_client_token(&agent);
            preview.preview_token = token.clone();
            let mut grants = disconnect_previews()
                .lock()
                .map_err(|_| anyhow::anyhow!("断开预览状态不可用"))?;
            grants.retain(|_, grant| grant.expires_at > Instant::now());
            if grants.len() >= 128
                && let Some(oldest) = grants
                    .iter()
                    .min_by_key(|(_, grant)| grant.expires_at)
                    .map(|(token, _)| token.clone())
            {
                grants.remove(&oldest);
            }
            grants.insert(
                token,
                DisconnectPreviewGrant {
                    agent: agent.as_str().to_string(),
                    fingerprint: preview.fingerprint.clone(),
                    expires_at: Instant::now() + Duration::from_secs(300),
                    full_switch: !preview.can_disconnect,
                },
            );
        }
        Ok(preview)
    })();
    match result {
        Ok(preview) => ok(
            "断开预览已生成。",
            GatewayDisconnectPreviewPayload {
                preview: Some(preview),
            },
        ),
        Err(error) => failed(
            &format!("生成断开预览失败：{error:#}"),
            GatewayDisconnectPreviewPayload { preview: None },
        ),
    }
}

fn take_disconnect_preview(
    grants: &mut HashMap<String, DisconnectPreviewGrant>,
    agent: &ToolId,
    token: Option<&str>,
    now: Instant,
) -> anyhow::Result<DisconnectPreviewGrant> {
    let token = token
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .context("请先查看并确认最新的断开预览")?;
    let grant = grants
        .remove(token)
        .context("断开预览已失效，请重新获取")?;
    anyhow::ensure!(
        grant.agent == agent.as_str() && grant.expires_at > now,
        "断开预览已失效，请重新获取"
    );
    Ok(grant)
}

fn validate_disconnect_preview(
    agent: &ToolId,
    token: Option<&str>,
) -> anyhow::Result<(ApplyContext, BackendSettings)> {
    let grant = {
        let mut grants = disconnect_previews()
            .lock()
            .map_err(|_| anyhow::anyhow!("断开预览状态不可用"))?;
        take_disconnect_preview(&mut grants, agent, token, Instant::now())?
    };
    let settings = SettingsStore::default().load()?;
    let ctx = context();
    let current = codex_plus_core::gateway::disconnect_preview::preview(
        &ctx,
        &settings,
        agent,
    )?;
    anyhow::ensure!(
        !grant.full_switch && current.can_disconnect && current.fingerprint == grant.fingerprint,
        "配置在预览后发生变化，请重新获取预览"
    );
    // 还原复用同一份已校验设置和路径，避免校验后再次读取引入不同的恢复目标。
    Ok((ctx, settings))
}

/// 没法逐项预览时的断开（Codex 接入前没留下实时存档，或要切回的是聚合供应商）：用户在预览里确认过
/// 要完整切换到哪个直连供应商后调用。和普通断开走同一个 `disable_binding`（收回借出的登录、按直连模式
/// 的正常流程切换并先备份），只是不要求逐项预览；同样要拿预览发的 token，配置在预览后变过就拒绝。
#[tauri::command]
pub fn disable_gateway_binding_full_switch(
    agent: String,
    preview_token: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    let result = (|| {
        let agent = parse_agent(&agent)?;
        let grant = {
            let mut grants = disconnect_previews()
                .lock()
                .map_err(|_| anyhow::anyhow!("断开预览状态不可用"))?;
            take_disconnect_preview(&mut grants, &agent, preview_token.as_deref(), Instant::now())?
        };
        let settings = SettingsStore::default().load()?;
        let ctx = context();
        let current = codex_plus_core::gateway::disconnect_preview::preview(&ctx, &settings, &agent)?;
        anyhow::ensure!(
            grant.full_switch && current.full_switch.is_some() && current.fingerprint == grant.fingerprint,
            "配置在预览后发生变化，请重新获取预览"
        );
        apply::disable_binding(&ctx, &settings, &agent)
    })();
    let notice = if result.is_ok() { codex_login_fallback_notice(&agent) } else { "" };
    let name = codex_plus_core::tools::tool_display_name(&ToolId::parse(&agent));
    respond(
        &format!("{name} 已断开并切回直连，新开的会话生效。{notice}"),
        "断开失败",
        result,
    )
}

/// 开启或更新一个 Agent 的网关接入：改写它的配置指向网关，并确保常驻 helper 在跑。
#[tauri::command]
pub fn save_gateway_binding(
    agent: String,
    binding: AgentBinding,
    reconnect: Option<bool>,
) -> CommandResult<Option<GatewayPayload>> {
    let result = (|| {
        let agent = parse_agent(&agent)?;
        let ctx = context();
        let (saved, changed) = if agent == ToolId::Codex {
            apply::enable_binding_deferred(&ctx, &agent, binding)?
        } else {
            (apply::enable_binding(&ctx, &agent, binding)?, false)
        };
        if sync_resident_helper().is_none() {
            anyhow::bail!("网关绑定已写入，但本地网关没能启动，请查看诊断日志");
        }
        if agent == ToolId::Codex && (changed || reconnect.unwrap_or(false)) {
            codex_plus_core::gateway::connection_generation::publish(&ctx.codex_home)?;
        }
        Ok(saved)
    })();
    let name = codex_plus_core::tools::tool_display_name(&ToolId::parse(&agent));
    respond(
        &format!("{name} 已接入 Codex++ 本地服务，新开的会话生效。"),
        "接入网关失败",
        result,
    )
}

/// 断开一个 Agent，恢复它原来的直连设置。
#[tauri::command]
pub fn disable_gateway_binding(
    agent: String,
    preview_token: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    let result = (|| {
        let agent = parse_agent(&agent)?;
        let (ctx, settings) = validate_disconnect_preview(&agent, preview_token.as_deref())?;
        apply::disable_binding(&ctx, &settings, &agent)
    })();
    let notice = if result.is_ok() { codex_login_fallback_notice(&agent) } else { "" };
    let name = codex_plus_core::tools::tool_display_name(&ToolId::parse(&agent));
    respond(
        &format!("{name} 已断开并还原，新开的会话生效。{notice}"),
        "断开失败",
        result,
    )
}

/// 选 Agent 自带的模型：接入着就断开并还原，再把模型写进 Agent 自己的配置（直连，不经 Codex++）。
#[tauri::command]
pub fn use_gateway_own_model(
    agent: String,
    model: String,
    preview_token: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    let result = (|| {
        let agent = parse_agent(&agent)?;
        let settings = SettingsStore::default().load()?;
        let connected = GatewayStore::default()
            .load()?
            .binding(&agent)
            .is_some_and(|binding| binding.enabled);
        let managed = match agent {
            ToolId::Codex => settings.active_relay_id == apply::CODEX_GATEWAY_RELAY_ID,
            ToolId::Claude => claude::current_provider_id(&ClaudeContext::default_paths())?
                == GATEWAY_PROVIDER_ID,
            _ => false,
        };
        let (ctx, settings) = if connected || managed || preview_token.is_some() {
            validate_disconnect_preview(&agent, preview_token.as_deref())?
        } else {
            (context(), settings)
        };
        codex_plus_core::gateway::own_models::use_own_model(&ctx, &settings, &agent, &model)
    })();
    let notice = if result.is_ok() { codex_login_fallback_notice(&agent) } else { "" };
    let name = codex_plus_core::tools::tool_display_name(&ToolId::parse(&agent));
    respond(
        &format!("{name} 已改用自带的 {}，直连、不经 Codex++，新开的会话生效。{notice}", model.trim()),
        "切换失败",
        result,
    )
}

/// Claude 页的「直连」：Claude Code 直接连共享供应商里的一家（Anthropic 协议、用 Key 的），不经 Codex++。
/// 接入着时和「断开并还原」一样要先拿断开预览的 token。
#[tauri::command]
pub fn use_claude_code_pool_provider(
    id: String,
    model: Option<String>,
    preview_token: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    let result = (|| {
        let agent = ToolId::Claude;
        let settings = SettingsStore::default().load()?;
        let connected = GatewayStore::default()
            .load()?
            .binding(&agent)
            .is_some_and(|binding| binding.enabled);
        let managed = claude::current_provider_id(&ClaudeContext::default_paths())? == GATEWAY_PROVIDER_ID;
        let (ctx, settings) = if connected || managed || preview_token.is_some() {
            validate_disconnect_preview(&agent, preview_token.as_deref())?
        } else {
            (context(), settings)
        };
        codex_plus_core::gateway::claude_direct::use_pool_provider(&ctx, &settings, &id, model.as_deref())
    })();
    respond(
        "Claude Code 已改为直连这家供应商，不经 Codex++，新开的会话生效。",
        "切换失败",
        result,
    )
}

/// 给 Agent 换一个新的本地 token（旧 token 立即失效）；开着的绑定同步重写配置。
#[tauri::command]
pub fn rotate_gateway_token(agent: String) -> CommandResult<Option<GatewayPayload>> {
    let result = (|| {
        let agent = parse_agent(&agent)?;
        let ctx = context();
        let (saved, changed) = apply::rotate_binding_token(&ctx, &agent)?;
        if agent == ToolId::Codex && changed {
            if sync_resident_helper().is_none() {
                anyhow::bail!("网关 token 已更换，但本地网关没能启动，请查看诊断日志");
            }
            codex_plus_core::gateway::connection_generation::publish(&ctx.codex_home)?;
        }
        Ok(saved)
    })();
    respond("已更换网关 token。", "更换网关 token 失败", result)
}

#[tauri::command]
pub fn reset_gateway_model_selections(agent: String) -> CommandResult<Option<GatewayPayload>> {
    let result = parse_agent(&agent)
        .and_then(|agent| apply::reset_model_selections(&GatewayStore::default(), &agent));
    respond("已清除历史模型选择。", "清除历史模型选择失败", refresh_agents(result))
}

/// 网关全局选项：Key 轮换方式、认证失败自动停用 Key、退出时恢复直连。
#[tauri::command]
pub fn save_gateway_options(
    key_rotation: String,
    restore_on_exit: bool,
    disable_on_auth_error: Option<bool>,
) -> CommandResult<Option<GatewayPayload>> {
    let result = (|| {
        let (gateway, ()) = GatewayStore::default().update(|gateway| {
            gateway.key_policy.mode = match key_rotation.as_str() {
                "roundRobin" => KeyRotationMode::RoundRobin,
                _ => KeyRotationMode::Sticky,
            };
            if let Some(enabled) = disable_on_auth_error {
                gateway.key_policy.disable_on_auth_error = enabled;
            }
            gateway.restore_on_exit = restore_on_exit;
            Ok(())
        })?;
        if disable_on_auth_error == Some(false) {
            codex_plus_core::gateway::key_pool::clear_auth_disabled();
        }
        Ok(gateway)
    })();
    respond("网关选项已保存。", "保存网关选项失败", result)
}

/// 「子智能体使用自己请求的模型」开关：开着时子智能体请求按 Codex 实际请求的模型发送，
/// 不继承父回合的模型身份（#2987）。只影响之后的请求，不需要重写 Agent 配置。
#[tauri::command]
pub fn save_gateway_subagent_model_policy(
    follow_request: bool,
    prefer_parent_provider: Option<bool>,
) -> CommandResult<Option<GatewayPayload>> {
    let result = GatewayStore::default().update(|gateway| {
        gateway.subagent_model_follow_request = follow_request;
        if let Some(prefer) = prefer_parent_provider {
            gateway.subagent_prefer_parent_provider = prefer;
        }
        Ok(())
    });
    respond("子智能体模型策略已保存。", "保存子智能体模型策略失败", result)
}

#[tauri::command]
pub fn save_gateway_multi_agent_routing(
    routing: MultiAgentRouting,
) -> CommandResult<Option<GatewayPayload>> {
    let store = GatewayStore::default();
    let result = store.load().map(|gateway| gateway.multi_agent_routing).and_then(
        |previous| {
            store
                .update(|gateway| {
                    routing.validate_for_codex(gateway)?;
                    gateway.multi_agent_routing = routing.clone();
                    Ok(())
                })
                .and_then(|saved| {
                    let home = codex_plus_core::codex_home::default_codex_home_dir();
                    let state_dir = codex_plus_core::paths::default_app_state_dir();
                    if let Err(sync_error) =
                        codex_plus_core::gateway::sync_agent_role_configs(&home, &state_dir, &routing)
                    {
                        let rollback = store.update(|gateway| {
                            if gateway.multi_agent_routing != routing {
                                anyhow::bail!("角色路由已被另一项设置更改，无法自动回滚");
                            }
                            gateway.multi_agent_routing = previous.clone();
                            Ok(())
                        });
                        if let Err(rollback_error) = rollback {
                            return Err(sync_error.context(format!(
                                "角色文件同步失败，且 Gateway 回滚失败：{rollback_error:#}"
                            )));
                        }
                        let recovery = codex_plus_core::gateway::sync_agent_role_configs(
                            &home,
                            &state_dir,
                            &routing,
                        )
                        .and_then(|()| {
                            codex_plus_core::gateway::sync_agent_role_configs(
                                &home,
                                &state_dir,
                                &previous,
                            )
                        });
                        if let Err(recovery_error) = recovery {
                            return Err(sync_error.context(format!(
                                "Gateway 设置已回滚，但角色文件恢复失败：{recovery_error:#}"
                            )));
                        }
                        return Err(sync_error.context("Gateway 设置已回滚，角色文件没有应用"));
                    }
                    Ok(saved)
                })
        },
    );
    respond(
        "多智能体角色模型路由已保存。",
        "保存多智能体角色模型路由失败",
        result,
    )
}

#[tauri::command]
pub async fn save_gateway_native_model_default(
    model: String,
    provider_id: Option<String>,
    credential_id: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || {
        let ctx = context();
        let result = native_models::save_default(
            &ctx.gateway,
            &model,
            provider_id.as_deref(),
            credential_id.as_deref(),
        ).and_then(|_| {
            apply::refresh_enabled_coalesced_wait(&ctx)
                .context("原生模型设置已保存，但 Agent 配置刷新失败")?;
            notify_codex_model_catalog_changed();
            Ok(())
        });
        respond("原生模型设置已保存。", "更新原生模型设置失败", result)
    }).await
}

#[tauri::command]
pub async fn save_gateway_context_preset(preset: u64) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || {
        if !matches!(preset, 0 | 240000 | 500000 | 1100000) {
            return failed("无效的上下文档位", current_payload());
        }
        let result = GatewayStore::default().update(|gateway| {
            let extra = &mut gateway.bindings.entry("codex".to_string()).or_default().extra;
            if preset == 0 {
                extra.remove("officialContextPreset");
            } else {
                extra.insert("officialContextPreset".into(), serde_json::json!(preset));
            }
            Ok(())
        }).and_then(|_| apply::refresh_enabled_coalesced_wait(&context()));
        respond("上下文档位已保存，重启 Codex 后生效。", "保存或刷新目录失败", result)
    }).await
}

/// Codex 自动模型在官方订阅之间按 5h 重置时间调度；仅影响之后的请求。
#[tauri::command]
pub fn save_gateway_subscription_reset_priority(
    enabled: bool,
) -> CommandResult<Option<GatewayPayload>> {
    let result = GatewayStore::default().set_subscription_reset_priority(enabled);
    respond("订阅排序已保存。", "保存订阅排序失败", result)
}

/// 「多家自动切换」开关：多家都有的模型额外列一份按顺序自动切换的入口。改完重写开着的 Agent 配置。
#[tauri::command]
pub fn save_gateway_auto_models(enabled: bool) -> CommandResult<Option<GatewayPayload>> {
    let result = GatewayStore::default().update(|gateway| {
        gateway.auto_models = enabled;
        Ok(())
    });
    respond(
        "网关选项已保存。",
        "保存网关选项失败",
        refresh_agents(result),
    )
}

/// 所有 Agent 共用同一套路由组。关闭时为尚未有独立配置的 Agent 复制当前共用组。
#[tauri::command]
pub fn save_gateway_unified_routing(enabled: bool) -> CommandResult<Option<GatewayPayload>> {
    let result = GatewayStore::default().update(|gateway| {
        if gateway.unified_routing == enabled {
            return Ok(());
        }
        if !enabled {
            let shared = gateway.groups.clone();
            let agents: Vec<String> = gateway
                .bindings
                .keys()
                .map(|agent| group_owner(agent).to_string())
                .collect();
            for agent in agents {
                gateway.agent_groups.entry(agent).or_insert_with(|| shared.clone());
            }
        }
        gateway.unified_routing = enabled;
        Ok(())
    });
    respond("统一路由设置已保存。", "保存统一路由设置失败", refresh_agents(result))
}

/// [`scan_gateway_local_logins`] 的结果。要包一层：[`CommandResult`] 把 payload 用 `serde(flatten)`
/// 摊平，直接放 `Vec` 序列化会失败，界面只会收到一个报错。
#[derive(Debug, Default, Serialize)]
pub struct LocalLoginsPayload {
    pub logins: Vec<codex_plus_core::gateway::subscriptions::LocalLogin>,
}

/// 「发现本机已登录的订阅账号」开关。关着时不读各家官方客户端的登录文件。
#[tauri::command]
pub fn save_gateway_local_login_discovery(enabled: bool) -> CommandResult<Option<GatewayPayload>> {
    let result = GatewayStore::default().update(|gateway| {
        gateway.local_login_discovery = enabled;
        Ok(())
    });
    respond("网关选项已保存。", "保存网关选项失败", result)
}

/// 「Codex 用 WebSocket 连接」开关（默认关）：保存后立即刷新已接入的 Agent 配置（保留用户显式 `false`）。
#[tauri::command]
pub fn save_gateway_responses_websocket(enabled: bool) -> CommandResult<Option<GatewayPayload>> {
    let result = GatewayStore::default()
        .update(|gateway| {
            gateway.responses_websocket = enabled;
            Ok(())
        })
        .and_then(|saved| {
            if let Err(error) = apply::refresh_enabled_coalesced_wait(&context()) {
                let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                    "gateway.refresh_agents_failed",
                    serde_json::json!({ "message": format!("{error:#}") }),
                );
            }
            Ok(saved)
        });
    respond("网关选项已保存。", "保存网关选项失败", result)
}

/// 一键把 `supports_websockets = true` 写入已接入网关的 Codex 托管 `[model_providers.custom]` 配置。
#[tauri::command]
pub fn sync_codex_websocket_config() -> CommandResult<Option<GatewayPayload>> {
    let result = apply::force_enable_codex_websocket(&context());
    respond(
        "已同步 Codex WebSocket 配置，重启或新建 Codex 会话后生效。",
        "同步 Codex WebSocket 配置失败",
        result,
    )
}

#[tauri::command]
pub fn save_gateway_redaction(
    redaction: codex_plus_core::gateway::redaction::RedactionSettings,
) -> CommandResult<Option<GatewayPayload>> {
    let result = GatewayStore::default().update(|gateway| {
        redaction.validate()?;
        gateway.redaction = redaction;
        Ok(())
    });
    respond("脱敏设置已保存。", "保存脱敏设置失败", result)
}

/// 本机已登录、还没进池的订阅账号（供应商页提示导入）。开关关着时不扫描，返回空。
/// 单独一条命令、不放进 [`GatewayPayload`]：读 sqlite / 登录文件不便宜，payload 每次改动都会重建。
#[tauri::command]
pub async fn scan_gateway_local_logins() -> CommandResult<LocalLoginsPayload> {
    let result = tauri::async_runtime::spawn_blocking(|| {
        let gateway = GatewayStore::default().load()?;
        if !gateway.local_login_discovery {
            return Ok(Vec::new());
        }
        let pool: Vec<RelayProfile> = gateway
            .providers
            .into_iter()
            .map(|provider| provider.relay)
            .collect();
        anyhow::Ok(codex_plus_core::gateway::subscriptions::pending_local_logins(&pool))
    })
    .await;
    match result {
        Ok(Ok(logins)) => ok("", LocalLoginsPayload { logins }),
        Ok(Err(error)) => failed(
            &format!("扫描本机登录失败：{error:#}"),
            LocalLoginsPayload::default(),
        ),
        Err(error) => failed(
            &format!("扫描本机登录失败：{error}"),
            LocalLoginsPayload::default(),
        ),
    }
}

/// 「模型名后带供应商」：多家都有的模型在 Codex 的模型列表和输入框里名字后面带不带「（供应商）」。
#[tauri::command]
pub fn save_gateway_model_suffix(enabled: bool) -> CommandResult<Option<GatewayPayload>> {
    let result = GatewayStore::default().update(|gateway| {
        gateway.model_suffix = enabled;
        Ok(())
    });
    respond(
        "网关选项已保存。",
        "保存网关选项失败",
        refresh_agents(result),
    )
}

/// 「本地网关端口」一行的数据（#3082）。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayPortPayload {
    /// 下次启动使用的端口。
    pub configured_port: u16,
    pub default_port: u16,
    /// 环境变量 `CODEX_PLUS_PROTOCOL_PROXY_PORT` 指定的端口；有值时界面禁用输入。
    pub env_port: Option<u16>,
    /// 本进程常驻本地服务正在监听的端口；没在跑时为空。
    pub running_port: Option<u16>,
    /// 改过端口、还没重启 Codex++：正在监听的端口和下次启动的端口不一样。
    pub restart_required: bool,
}

fn gateway_port_payload() -> GatewayPortPayload {
    let state = codex_plus_core::protocol_proxy::protocol_proxy_port_state();
    let running_port = codex_plus_core::resident_helper::resident_helper_port();
    GatewayPortPayload {
        configured_port: state.configured,
        default_port: state.default_port,
        env_port: state.env_override,
        running_port,
        restart_required: running_port.is_some_and(|port| port != state.configured),
    }
}

#[tauri::command]
pub fn load_gateway_port() -> CommandResult<GatewayPortPayload> {
    ok("", gateway_port_payload())
}

/// 改本地网关端口：只写持久化端口文件，不动正在监听的服务。
///
/// 不当场切换：Codex、Claude 等 Agent 的配置里写着旧端口，正在跑的会话也连着旧端口，
/// 运行中换端口会让它们一起断。重启 Codex++ 后常驻服务按新端口监听，
/// 启动流程（`start_from_saved_state` → `reapply_if_port_changed`）会把走网关的 Agent 改到新端口。
#[tauri::command]
pub async fn save_gateway_port(port: u32) -> CommandResult<GatewayPortPayload> {
    let result = tauri::async_runtime::spawn_blocking(move || {
        let running = codex_plus_core::resident_helper::resident_helper_port();
        codex_plus_core::protocol_proxy::set_custom_protocol_proxy_port(port, running)
    })
    .await;
    match result {
        Ok(Ok(true)) => ok(
            "本地网关端口已保存。完全退出 Codex++（含托盘）后重新打开生效；走网关的 Agent 会在启动时改到新端口，没跟上的在「智能体」页重新接入一次。",
            gateway_port_payload(),
        ),
        Ok(Ok(false)) => ok("端口没有变化。", gateway_port_payload()),
        Ok(Err(error)) => failed(&format!("{error:#}"), gateway_port_payload()),
        Err(error) => failed(
            &format!("保存本地网关端口失败：{error}"),
            gateway_port_payload(),
        ),
    }
}

/// 某个 Agent 的生图模型：空串是自动，`off` 是关闭，其余是 `<供应商 id>/<模型>`。
#[tauri::command]
pub fn save_gateway_image_model(
    agent: String,
    model: String,
) -> CommandResult<Option<GatewayPayload>> {
    let result = parse_agent(&agent).and_then(|agent| {
        GatewayStore::default().update(|gateway| {
            let model = model.trim();
            if model.is_empty() {
                gateway.image_models.remove(agent.as_str());
            } else {
                gateway
                    .image_models
                    .insert(agent.as_str().to_string(), model.to_string());
            }
            Ok(())
        })?;
        if agent == ToolId::Codex {
            apply::refresh_enabled_coalesced_wait(&context())
                .context("生图模型已保存，但应用 Codex 配置失败")?;
        }
        Ok(())
    });
    respond("生图模型已保存。", "保存生图模型失败", result)
}

/// 某个 Agent 的生图结果只给链接时，要不要下载下来补成图片数据（默认要）。
#[tauri::command]
pub fn save_gateway_image_inline(
    agent: String,
    enabled: bool,
) -> CommandResult<Option<GatewayPayload>> {
    let result = parse_agent(&agent).and_then(|agent| {
        GatewayStore::default().update(|gateway| {
            gateway.image_keep_urls.retain(|id| id != agent.as_str());
            if !enabled {
                gateway.image_keep_urls.push(agent.as_str().to_string());
            }
            Ok(())
        })
    });
    respond("生图选项已保存。", "保存生图选项失败", result)
}

/// 模型下拉里列不列这个 Agent 自带的模型（直连，不经 Codex++）。
#[tauri::command]
pub fn save_gateway_own_models_shown(
    agent: String,
    shown: bool,
) -> CommandResult<Option<GatewayPayload>> {
    let result = parse_agent(&agent).and_then(|agent| {
        codex_plus_core::gateway::own_models::set_shown(&GatewayStore::default(), &agent, shown)
    });
    respond("自带模型的显示设置已保存。", "保存自带模型的显示设置失败", result)
}

/// 供应商各模型内置的思考等级（编辑思考等级时当作没改过的显示值）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderReasoningPayload {
    pub models: Vec<apply::ModelReasoningView>,
}

#[tauri::command]
pub fn gateway_provider_reasoning(id: String) -> CommandResult<Option<ProviderReasoningPayload>> {
    let result = GatewayStore::default()
        .load()
        .and_then(|gateway| apply::provider_reasoning(&gateway, &id));
    match result {
        Ok(models) => ok(
            "已读取思考等级。",
            Some(ProviderReasoningPayload { models }),
        ),
        Err(error) => failed(&format!("读取思考等级失败：{error:#}"), None),
    }
}

/// 保存供应商按模型的思考等级（模型资料 JSON）；写进 Agent 的模型目录，存完重写 Agent 配置。
#[tauri::command]
pub async fn save_gateway_provider_metadata(
    id: String,
    model_metadata: String,
    original: Option<String>,
    synced: Option<Vec<meta_sync::ReasoningPick>>,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || {
        respond(
            "思考等级已保存。",
            "保存思考等级失败",
            refresh_agents(apply::save_provider_metadata_edit(
                &GatewayStore::default(),
                &id,
                &model_metadata,
                original.as_deref(),
                synced.as_deref().unwrap_or_default(),
            )),
        )
    })
    .await
}

/// 自动组卡片上的设置（模式、会话固定、隐藏成员、手动选中的成员、隐藏整个自动组）。和默认一样时记录会被删掉。
#[derive(Deserialize)]
pub struct AutoGroupInput {
    #[serde(flatten)]
    settings: codex_plus_core::gateway::store::AutoGroupSettings,
    #[serde(default)]
    hidden: Option<bool>,
}

#[tauri::command]
pub fn save_gateway_auto_group(
    model: String,
    settings: AutoGroupInput,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "自动组已保存。",
        "自动组更新未完全完成",
        refresh_group_agents(apply::save_auto_group_with_hidden(
            &GatewayStore::default(),
            &model,
            settings.settings,
            settings.hidden,
        )),
    )
}

#[tauri::command]
pub fn save_gateway_auto_group_settings(
    model: String,
    settings: apply::AutoGroupSettingsInput,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "自动组已保存。",
        "自动组更新未完全完成",
        refresh_group_agents(apply::save_auto_group_settings(
            &GatewayStore::default(),
            &model,
            &settings,
        )),
    )
}

#[tauri::command]
pub fn reorder_gateway_auto_group_members(
    model: String,
    models: Vec<String>,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "成员顺序已保存。",
        "保存成员顺序失败",
        refresh_agents(apply::reorder_auto_group_members(
            &GatewayStore::default(),
            &model,
            &models,
        )),
    )
}

#[tauri::command]
pub fn sync_gateway_auto_groups_to_provider_order() -> CommandResult<Option<GatewayPayload>> {
    respond(
        "自动组顺序已按共享供应商同步。",
        "同步自动组顺序失败",
        refresh_agents(apply::sync_auto_groups_to_provider_order(
            &GatewayStore::default(),
        )),
    )
}

#[tauri::command]
pub fn set_gateway_auto_group_enabled(
    model: String,
    enabled: bool,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "自动组已保存。",
        "自动组更新未完全完成",
        refresh_group_agents(apply::set_auto_group_enabled(
            &GatewayStore::default(),
            &model,
            enabled,
        )),
    )
}

/// 保存模型收藏（管理器模型下拉里的星标）。写给 Codex 的模型目录会标出收藏，所以也要重写开着的 Agent 配置。
#[tauri::command]
pub fn save_gateway_favorites(models: Vec<String>) -> CommandResult<Option<GatewayPayload>> {
    let mut list: Vec<String> = Vec::new();
    for model in models
        .iter()
        .map(|model| model.trim())
        .filter(|model| !model.is_empty())
    {
        if !list.iter().any(|known| known == model) {
            list.push(model.to_string());
        }
    }
    let result = GatewayStore::default().update(|gateway| {
        gateway.favorite_models = list;
        Ok(())
    });
    respond("收藏已保存。", "保存收藏失败", refresh_agents(result))
}

/// 用内置预设或手填的地址、Key 新建网关供应商。`owner` 是从哪个 Agent 的页面加的（Claude 页传 `claude`，
/// 其它页面不传），两边供应商页的「显示其他 Agent 的供应商」按它筛。
#[tauri::command]
pub async fn create_gateway_provider(
    input: ProviderInput,
    source: String,
    skip_agents: Option<Vec<String>>,
    owner: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || create_gateway_provider_blocking(input, source, skip_agents, owner))
        .await
}

fn create_gateway_provider_blocking(
    input: ProviderInput,
    source: String,
    skip_agents: Option<Vec<String>>,
    owner: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    let name = input.name.trim().to_string();
    respond(
        &format!("已添加「{name}」，接入的 Agent 现在能用它的模型了。"),
        "添加供应商失败",
        refresh_added(apply::create_provider_owned(
            &GatewayStore::default(),
            &input,
            &source,
            owner.as_deref(),
            skip_agents.as_deref(),
        )),
    )
}

/// 编辑网关供应商；Key 留空表示不改。
#[tauri::command]
pub async fn update_gateway_provider(
    id: String,
    input: ProviderInput,
    original: Option<ProviderInput>,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || update_gateway_provider_blocking(id, input, original)).await
}

fn update_gateway_provider_blocking(
    id: String,
    input: ProviderInput,
    original: Option<ProviderInput>,
) -> CommandResult<Option<GatewayPayload>> {
    let result = refresh_agents(apply::update_provider_checked(
        &GatewayStore::default(),
        &id,
        &input,
        original.as_ref(),
    ));
    // 表单里可能改了模型列表：新模型按公开价格表补价格。
    if result.is_ok() {
        autofill_prices(Some(id));
        refresh_quotas();
    }
    respond("供应商已保存。", "保存供应商失败", result)
}

/// 给网关供应商再加一个 Key（#2782，在共享供应商的详情里操作）。
#[tauri::command]
pub fn add_gateway_provider_key(id: String, key: String) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "Key 已添加。",
        "添加 Key 失败",
        refresh_agents(apply::add_provider_key(&GatewayStore::default(), &id, &key)),
    )
}

/// 把供应商的某个 Key 换成新值（按 Key 的标识找，#2782）。
#[tauri::command]
pub fn replace_gateway_provider_key(
    id: String,
    key_id: String,
    key: String,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "Key 已替换。",
        "替换 Key 失败",
        refresh_agents(apply::replace_provider_key(
            &GatewayStore::default(),
            &id,
            &key_id,
            &key,
        )),
    )
}

/// 从一家里移除一个登录账号（只剩一个时不能移除）。
#[tauri::command]
pub fn remove_gateway_provider_account(
    id: String,
    credential_id: String,
    revision: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "账号已移除。",
        "移除账号失败",
        refresh_agents(codex_plus_core::gateway::credentials::remove_account_if_current(
            &GatewayStore::default(),
            &id,
            &credential_id,
            revision.as_deref(),
        )),
    )
}

/// 管理器一次提交分配方式、拖动顺序和凭据设置，按打开弹窗时的凭据版本校验。
#[tauri::command]
pub fn save_gateway_credentials(
    id: String,
    changes: codex_plus_core::gateway::credentials::CredentialChanges,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "已保存。",
        "保存失败",
        codex_plus_core::gateway::credentials::save_credentials(&GatewayStore::default(), &id, changes),
    )
}

/// 设这家的多个 Key / 账号怎么分请求；`rotation` 为空表示跟全局的 Key 策略。
#[tauri::command]
pub fn set_gateway_provider_rotation(
    id: String,
    rotation: Option<codex_plus_core::gateway::store::CredentialRotation>,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "已保存。",
        "保存失败",
        codex_plus_core::gateway::credentials::set_rotation(&GatewayStore::default(), &id, rotation),
    )
}

/// 设这家各个 Key / 账号的先后（弹窗里拖动排序）。
#[tauri::command]
pub fn set_gateway_credential_order(
    id: String,
    ids: Vec<String>,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "已保存。",
        "保存失败",
        codex_plus_core::gateway::credentials::set_order(&GatewayStore::default(), &id, &ids),
    )
}

/// 设一个 Key / 账号的单独设置：停用、权重、只给哪些模型、额度上限。
#[tauri::command]
pub fn set_gateway_credential_settings(
    id: String,
    credential_id: String,
    settings: codex_plus_core::gateway::store::CredentialSettings,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "已保存。",
        "保存失败",
        codex_plus_core::gateway::credentials::set_credential_settings(
            &GatewayStore::default(),
            &id,
            &credential_id,
            settings,
        ),
    )
}

/// 删掉供应商的某个 Key（按 Key 的标识找，至少保留一个，#2782）。
#[tauri::command]
pub fn delete_gateway_provider_key(
    id: String,
    key_id: String,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "Key 已删除。",
        "删除 Key 失败",
        refresh_agents(apply::delete_provider_key(
            &GatewayStore::default(),
            &id,
            &key_id,
        )),
    )
}

/// 进行中的供应商测试：(序号, 中止函数)。同一时间只留一个，开始新的测试时中止上一个。
static PROBE_TASK: std::sync::Mutex<Option<(u64, Box<dyn FnOnce() + Send>)>> =
    std::sync::Mutex::new(None);
static PROBE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 测试被用户取消时的提示；界面按 status `cancelled` 识别。
const PROBE_CANCELLED: &str = "测试已取消。";

fn probe_slot() -> std::sync::MutexGuard<'static, Option<(u64, Box<dyn FnOnce() + Send>)>> {
    PROBE_TASK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 测试共享供应商里的一家供应商：发一条很短的请求（见 `gateway::probe`），不计入路由与统计。
/// `key_id` 给了就只用这个 Key（按标识选，完整 Key 不经过界面）；`model` 为空时用默认模型。
/// 在后台任务里跑、最多 60 秒，可用 [`cancel_gateway_provider_test`] 取消。
#[tauri::command]
pub async fn test_gateway_provider(
    id: String,
    model: Option<String>,
    key_id: Option<String>,
    account_id: Option<String>,
    audio: Option<bool>,
    recover_rate_limit: Option<bool>,
) -> CommandResult<Option<codex_plus_core::gateway::probe::ProbeResult>> {
    let handle = tauri::async_runtime::spawn(async move {
        let settings = SettingsStore::default().load().unwrap_or_default();
        let gateway = GatewayStore::default().load()?;
        use codex_plus_core::gateway::probe::{PROBE_TIMEOUT, ProbeOptions, probe_with_options};
        probe_with_options(
            &settings,
            &gateway,
            &id,
            model.as_deref().unwrap_or_default(),
            ProbeOptions {
                key_id: key_id.as_deref(),
                account_id: account_id.as_deref(),
                audio: audio.unwrap_or_default(),
                recover_rate_limit: recover_rate_limit.unwrap_or_default(),
            },
            PROBE_TIMEOUT,
        )
        .await
    });
    let seq = PROBE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let abort = handle.inner().abort_handle();
    if let Some((_, previous)) = probe_slot().replace((seq, Box::new(move || abort.abort()))) {
        previous();
    }
    let joined = handle.await;
    {
        let mut slot = probe_slot();
        if slot.as_ref().is_some_and(|(current, _)| *current == seq) {
            *slot = None;
        }
    }
    match joined {
        Ok(Ok(result)) => ok(
            if result.ok {
                "测试成功。"
            } else {
                "测试失败。"
            },
            Some(result),
        ),
        Ok(Err(error)) => failed(&format!("测试失败：{error:#}"), None),
        Err(tauri::Error::JoinError(error)) if error.is_cancelled() => CommandResult {
            status: "cancelled".to_string(),
            message: PROBE_CANCELLED.to_string(),
            payload: None,
        },
        Err(error) => failed(&format!("测试失败：测试任务异常退出：{error}"), None),
    }
}

/// 取消进行中的供应商测试（关掉测试弹窗、点「取消」时调用）。没有进行中的测试时什么也不做。
#[tauri::command]
pub fn cancel_gateway_provider_test() -> CommandResult<()> {
    let cancelled = probe_slot().take().map(|(_, abort)| abort()).is_some();
    ok(
        if cancelled {
            PROBE_CANCELLED
        } else {
            "没有进行中的测试。"
        },
        (),
    )
}

/// 进行中的推理档位验证：(序号, 中止函数)。同一时间只留一个，开始新的验证时中止上一个。
static REASONING_PROBE_TASK: std::sync::Mutex<Option<(u64, Box<dyn FnOnce() + Send>)>> =
    std::sync::Mutex::new(None);
static REASONING_PROBE_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// 验证被用户取消时的提示；界面按 status `cancelled` 识别。
const REASONING_PROBE_CANCELLED: &str = "验证已取消。";

fn reasoning_probe_slot() -> std::sync::MutexGuard<'static, Option<(u64, Box<dyn FnOnce() + Send>)>>
{
    REASONING_PROBE_TASK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 验证一个模型的推理档位：逐档发一条最小请求（见 `gateway::probe`），
/// 报出每档是「生效 / 接受但没思考 / 拒收」以及耗时和原因。
///
/// 只由用户在模型配置里手动触发；串行发送，遇到 401/403、连不上或超时会熔断剩余档位；
/// 不写任何配置——要用验证结果收敛档位，由界面在用户二次确认后走既有的模型覆盖字段。
/// 在后台任务里跑，可用 [`cancel_gateway_model_reasoning_probe`] 取消。
#[tauri::command]
pub async fn probe_gateway_model_reasoning_levels(
    id: String,
    model: String,
    levels: Vec<String>,
) -> CommandResult<Option<codex_plus_core::gateway::probe::ReasoningProbeReport>> {
    let handle = tauri::async_runtime::spawn(async move {
        let settings = SettingsStore::default().load().unwrap_or_default();
        let gateway = GatewayStore::default().load()?;
        codex_plus_core::gateway::probe::probe_reasoning_levels(
            &settings, &gateway, &id, &model, &levels, None,
        )
        .await
    });
    let seq = REASONING_PROBE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let abort = handle.inner().abort_handle();
    if let Some((_, previous)) = reasoning_probe_slot().replace((seq, Box::new(move || abort.abort())))
    {
        previous();
    }
    let joined = handle.await;
    {
        let mut slot = reasoning_probe_slot();
        if slot.as_ref().is_some_and(|(current, _)| *current == seq) {
            *slot = None;
        }
    }
    match joined {
        Ok(Ok(report)) => ok("验证完成。", Some(report)),
        Ok(Err(error)) => failed(&format!("验证失败：{error:#}"), None),
        Err(tauri::Error::JoinError(error)) if error.is_cancelled() => CommandResult {
            status: "cancelled".to_string(),
            message: REASONING_PROBE_CANCELLED.to_string(),
            payload: None,
        },
        Err(error) => failed(&format!("验证失败：验证任务异常退出：{error}"), None),
    }
}

/// 取消进行中的推理档位验证（关掉面板、点「取消」时调用）。没有进行中的验证时什么也不做。
#[tauri::command]
pub fn cancel_gateway_model_reasoning_probe() -> CommandResult<()> {
    let cancelled = reasoning_probe_slot()
        .take()
        .map(|(_, abort)| abort())
        .is_some();
    ok(
        if cancelled {
            REASONING_PROBE_CANCELLED
        } else {
            "没有进行中的验证。"
        },
        (),
    )
}

/// 只改供应商的价格与独立代理（在共享供应商的详情里编辑）。
#[tauri::command]
pub async fn save_gateway_provider_extras(
    id: String,
    price: Option<codex_plus_core::gateway::store::ProviderPrice>,
    model_prices: Option<
        std::collections::BTreeMap<String, codex_plus_core::gateway::store::ProviderPrice>,
    >,
    proxy: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || {
        respond(
            "已保存。",
            "保存失败",
            apply::update_provider_extras(&GatewayStore::default(), &id, price, model_prices, proxy.as_deref()),
        )
    })
    .await
}

/// 保存总览的代理中间件开关与命名代理档案。
#[tauri::command]
pub async fn save_gateway_proxy_settings(
    show: Option<bool>,
    profiles: Option<Vec<GatewayProxyProfile>>,
    outbound: Option<GatewayOutboundProxySettings>,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || {
        respond(
            "代理设置已保存。",
            "保存代理设置失败",
            apply::update_gateway_proxy_settings(&GatewayStore::default(), show, profiles, outbound),
        )
    })
    .await
}

/// 把一个共享供应商接到直连、某个代理档案，或取消接管。
#[tauri::command]
pub async fn set_gateway_provider_proxy_profile(
    id: String,
    profile_id: String,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || {
        respond(
            "代理接线已保存。",
            "保存代理接线失败",
            apply::set_gateway_provider_proxy_profile(
                &GatewayStore::default(),
                &id,
                &profile_id,
            ),
        )
    })
    .await
}

/// 保存 Dream Skin 社区、插件 Git 的独立代理接线，以及插件 Git 的 gh token 策略。
#[tauri::command]
pub async fn save_gateway_outbound_proxy_settings(
    settings: GatewayOutboundProxySettings,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || {
        respond(
            "高级代理设置已保存。",
            "保存高级代理设置失败",
            apply::save_gateway_outbound_proxy_settings(&GatewayStore::default(), settings),
        )
    })
    .await
}

/// 改供应商的主动限速（每个 Key 的 RPM / 并发上限，留空不限）。只影响网关选 Key，不用重写 Agent 配置。
#[tauri::command]
pub fn save_gateway_provider_limits(
    id: String,
    rpm: Option<u32>,
    concurrency: Option<u32>,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "限速已保存。",
        "保存限速失败",
        apply::set_provider_limits(&GatewayStore::default(), &id, rpm, concurrency),
    )
}

/// 改 new-api 供应商的访问令牌与用户 ID（#2793，在共享供应商的详情里编辑）。
/// `token` 留空沿用已保存的；`clear` 删掉令牌，之后不再查账户余额。令牌不写进返回的消息。
#[tauri::command]
pub fn save_gateway_provider_newapi_access(
    id: String,
    token: Option<String>,
    user_id: String,
    clear: bool,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        if clear {
            "访问令牌已清除。"
        } else {
            "访问令牌已保存。"
        },
        "保存访问令牌失败",
        apply::set_provider_newapi_access(
            &GatewayStore::default(),
            &id,
            token.as_deref(),
            &user_id,
            clear,
        ),
    )
}

/// 改供应商的上下文窗口（按模型的和其余模型用的默认值）、最大输出 tokens（可不传）
/// 与自动压缩阈值（#3100，可不传）；都写在 Agent 的模型资料里，存完重写 Agent 配置。
#[tauri::command]
pub async fn save_gateway_provider_windows(
    id: String,
    windows: std::collections::BTreeMap<String, u64>,
    fallback: Option<u64>,
    auto_compact: Option<codex_plus_core::gateway::store::ProviderAutoCompact>,
    max_output_tokens: Option<codex_plus_core::gateway::store::ProviderMaxOutputTokens>,
    original: Option<apply::ProviderWindowSnapshot>,
    synced: Option<Vec<meta_sync::WindowPick>>,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || {
        save_gateway_provider_windows_blocking(id, apply::ProviderWindowEdit {
            windows: Some(windows),
            fallback,
            auto_compact,
            max_output_tokens,
            original,
            synced: synced.unwrap_or_default(),
        })
    })
    .await
}

fn save_gateway_provider_windows_blocking(
    id: String,
    edit: apply::ProviderWindowEdit,
) -> CommandResult<Option<GatewayPayload>> {
    let store = GatewayStore::default();
    let result = apply::save_provider_window_edit(&store, &id, edit)
        .and_then(|saved| {
            apply::refresh_enabled_coalesced_wait(&context())
                .context("窗口已保存，但刷新 Agent 配置失败")?;
            notify_codex_model_catalog_changed();
            Ok(saved)
        });
    respond(
        "上下文窗口已保存。",
        "更新上下文窗口失败",
        result,
    )
}

/// 供应商详情里「从上游同步」的第一步（#2785）：拉上游模型，返回和现有列表的差异供用户勾选，
/// 不改任何数据。拉取失败或上游返回空列表时报错。
#[tauri::command]
pub async fn preview_gateway_provider_models_sync(
    id: String,
    key_id: Option<String>,
) -> CommandResult<Option<model_sync::ModelSyncPreview>> {
    match model_sync::preview_provider_models_with_key(&GatewayStore::default(), &id, key_id.as_deref()).await {
        Ok(preview) => ok(
            &format!(
                "上游有 {} 个模型：新增 {} 个，已下架 {} 个。",
                preview.upstream.len(),
                preview.added.len(),
                preview.removed.len()
            ),
            Some(preview),
        ),
        Err(error) => failed(&format!("获取模型列表失败：{error:#}"), None),
    }
}

/// 「从上游同步」的第二步：只删用户勾选移除的、只加勾选新增的；被删模型的价格、窗口、思考等级一并清掉。
#[tauri::command]
pub async fn apply_gateway_provider_models_sync(
    id: String,
    remove: Vec<String>,
    add: Vec<String>,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || {
        let result = model_sync::apply_upstream_sync(&GatewayStore::default(), &id, &remove, &add);
        let message = match &result {
            Ok((_, changes)) => sync_models_message(changes),
            Err(_) => String::new(),
        };
        let added = result
            .as_ref()
            .is_ok_and(|(_, changes)| !changes.added.is_empty());
        let result = refresh_agents(result);
        if added {
            autofill_prices(Some(id));
        }
        respond(&message, "从上游同步模型失败", result)
    })
    .await
}

/// 「从上游同步上下文窗口 / 思考等级」的第一步（#2807）：拉上游 `/models`，读每个模型的元数据，
/// 返回和现有设置的差异供用户勾选，不改任何数据。
#[tauri::command]
pub async fn preview_gateway_provider_meta_sync(
    id: String,
) -> CommandResult<Option<meta_sync::MetaSyncPreview>> {
    match meta_sync::preview_provider_meta(&GatewayStore::default(), &id).await {
        Ok(preview) => ok(
            &format!(
                "上游有 {} 个模型：上下文窗口有 {} 处不同，思考等级有 {} 处不同。",
                preview.upstream_models,
                preview.windows.len(),
                preview.reasoning.len()
            ),
            Some(preview),
        ),
        Err(error) => failed(&format!("读取上游模型资料失败：{error:#}"), None),
    }
}

/// 第二步：只写用户勾选的上下文窗口；窗口写在 Agent 的模型资料里，存完重写 Agent 配置。
#[tauri::command]
pub async fn apply_gateway_provider_windows_sync(
    id: String,
    picks: Vec<meta_sync::WindowPick>,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || {
        let result = meta_sync::apply_window_sync(&GatewayStore::default(), &id, &picks)
            .and_then(|saved| {
                apply::refresh_enabled_coalesced_wait(&context())
                    .context("窗口已同步，但刷新 Agent 配置失败")?;
                notify_codex_model_catalog_changed();
                Ok(saved)
            });
        let message = match &result {
            Ok((_, written)) => format!("已从上游同步 {written} 个模型的上下文窗口。"),
            Err(_) => String::new(),
        };
        respond(&message, "同步上下文窗口失败", result)
    })
    .await
}

/// 第二步：只写用户勾选的思考等级；写进模型资料，存完重写 Agent 配置。
#[tauri::command]
pub async fn apply_gateway_provider_reasoning_sync(
    id: String,
    picks: Vec<meta_sync::ReasoningPick>,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || {
        let result = refresh_agents(meta_sync::apply_reasoning_sync(
            &GatewayStore::default(),
            &id,
            &picks,
        ));
        let message = match &result {
            Ok((_, written)) => format!("已从上游同步 {written} 个模型的思考等级。"),
            Err(_) => String::new(),
        };
        respond(&message, "同步思考等级失败", result)
    })
    .await
}

/// 「从上游同步」的结果提示：新增、移除各几个（列出模型名），都没有就说列表没变。
fn sync_models_message(changes: &model_sync::ModelChanges) -> String {
    let mut parts = Vec::new();
    if !changes.added.is_empty() {
        parts.push(format!(
            "新增 {} 个：{}",
            changes.added.len(),
            changes.added.join("、")
        ));
    }
    if !changes.removed.is_empty() {
        parts.push(format!(
            "移除 {} 个：{}",
            changes.removed.len(),
            changes.removed.join("、")
        ));
    }
    if parts.is_empty() {
        "模型列表没有变化。".to_string()
    } else {
        format!("已同步模型：{}。", parts.join("；"))
    }
}

/// 保存手动编辑或刷新后的模型列表；新加的模型按公开价格表补价格。
#[tauri::command]
pub async fn save_gateway_provider_models(
    id: String,
    models: Vec<String>,
    default_model: Option<String>,
    edit: Option<model_sync::ModelEditContext>,
) -> CommandResult<Option<GatewayPayload>> {
    run_provider_save(move || {
        let result = refresh_agents(model_sync::save_provider_model_edit(
            &GatewayStore::default(),
            &id,
            &models,
            default_model.as_deref(),
            edit.as_ref(),
        ));
        if result.is_ok() {
            autofill_prices(Some(id));
        }
        respond("模型列表已保存。", "保存模型列表失败", result)
    })
    .await
}

/// 添加供应商之后：同 [`refresh_agents`]，并在后台按公开价格表给新模型填好价格。
fn refresh_added<T>(result: anyhow::Result<T>) -> anyhow::Result<T> {
    if result.is_ok() {
        autofill_prices(None);
        refresh_quotas();
    }
    refresh_agents(result)
}

/// 网页导入链接（`target=pool`）加进共享供应商之后：重写开着的 Agent 配置，
/// 并在后台从上游获取模型列表（导入链接不带模型），拿到后再补价格。
pub(crate) fn after_url_pool_import(id: String) {
    let _ = refresh_added(Ok(()));
    tauri::async_runtime::spawn(async move {
        let result = model_sync::fetch_provider_models(&GatewayStore::default(), &id).await;
        if refresh_agents(result).is_ok() {
            autofill_prices(Some(id));
        }
    });
}

/// 一键同步价格：按公开价格表更新这个供应商所有模型的价格并保存。
#[tauri::command]
pub async fn sync_gateway_provider_prices(id: String) -> CommandResult<Option<GatewayPayload>> {
    match model_sync::sync_public_prices(&GatewayStore::default(), &id).await {
        Ok((0, total)) => failed(
            &format!("公开价格表里没找到这 {total} 个模型，需要的话手动填写。"),
            current_payload(),
        ),
        Ok((found, total)) => ok(
            &format!("已按公开价格表更新 {found} / {total} 个模型的价格。"),
            current_payload(),
        ),
        Err(error) => failed(&format!("同步价格失败：{error:#}"), current_payload()),
    }
}

/// 后台按公开价格表给没填价的模型补价格（添加供应商、改模型列表后调用）。补完由界面的轮询读到。
fn autofill_prices(only: Option<String>) {
    tauri::async_runtime::spawn(async move {
        let _ = model_sync::fill_missing_prices(&GatewayStore::default(), only.as_deref()).await;
    });
}

/// 后台查一遍订阅账号的额度（刚登录的账号不用等下一轮）。
fn refresh_quotas() {
    tauri::async_runtime::spawn(async move {
        prefetch_quotas().await;
    });
}

async fn prefetch_quotas() {
    if let Ok(gateway) = GatewayStore::default().load() {
        codex_plus_core::gateway::quota::prefetch(&gateway).await;
    }
}

async fn prefetch_changed_quotas(before: &GatewaySettings) {
    if let Ok(mut gateway) = GatewayStore::default().load() {
        gateway.providers.retain(|provider| before.provider(&provider.relay.id)
            .is_none_or(|old| old.relay.auth_contents != provider.relay.auth_contents));
        // 只等待此次导入/重登录的账号；其它账号留给后台，不拖住登录响应。
        let _ = tokio::time::timeout(Duration::from_secs(8),
            codex_plus_core::gateway::quota::prefetch(&gateway)).await;
    }
}

/// 手动刷新一个账号的额度。
#[tauri::command]
pub async fn refresh_gateway_quota(id: String) -> CommandResult<Option<GatewayPayload>> {
    let relay = GatewayStore::default()
        .load()
        .ok()
        .and_then(|gateway| gateway.provider(&id).map(|provider| provider.relay.clone()));
    let Some(relay) = relay else {
        return failed(&format!("供应商不存在：{id}"), current_payload());
    };
    // 一家登录了多个账号：其余账号一并查（各查各的，失败不影响第一个账号的结果）。
    for view in relay.credential_views().iter().skip(1) {
        let _ = codex_plus_core::gateway::quota::refresh(view).await;
    }
    let first = relay.account_view("").unwrap_or_else(|| relay.clone());
    match codex_plus_core::gateway::quota::refresh(&first).await {
        Ok(Some(_)) => ok("额度已刷新。", current_payload()),
        Ok(None) => failed("这个供应商没有可查的额度。", current_payload()),
        Err(error) => failed(&format!("查询额度失败：{error:#}"), current_payload()),
    }
}

static GATEWAY_WATCH_TASKS: Mutex<Vec<tauri::async_runtime::JoinHandle<()>>> =
    Mutex::new(Vec::new());

/// 后台任务：启动时补一次价格，之后每小时看一眼，超过一天没检查的供应商重新拉上游模型；
/// 上游声明的思考档位变了就重写开着的 Agent 的模型目录。另外每 10 分钟查一遍订阅账号的额度。
pub fn start_model_watch() {
    stop_model_watch();
    let model_task = tauri::async_runtime::spawn(model_sync::watch(GatewayStore::default(), || {
        std::thread::spawn(|| {
            if GatewayStore::default().load().is_ok_and(|gateway| gateway.any_enabled()) {
                let _ = refresh_agents(Ok(()));
            }
        });
    }));
    let quota_task = tauri::async_runtime::spawn(codex_plus_core::gateway::quota::watch(
        GatewayStore::default(),
    ));
    let mut tasks = GATEWAY_WATCH_TASKS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    tasks.push(model_task);
    tasks.push(quota_task);
}

/// 进程退出时中止模型与额度后台轮询任务。
pub fn stop_model_watch() {
    let mut tasks = GATEWAY_WATCH_TASKS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    for handle in tasks.drain(..) {
        handle.abort();
    }
}

/// 按 id 取共享供应商里的中转配置。
fn pool_relay(id: &str) -> Option<codex_plus_core::settings::RelayProfile> {
    GatewayStore::default()
        .load()
        .ok()
        .and_then(|gateway| gateway.provider(id).map(|provider| provider.relay.clone()))
}

/// 刷新 ChatGPT 账号手上的额度重置卡。60 秒内查过就用缓存，避免展开详情时反复打上游。
#[tauri::command]
pub async fn refresh_gateway_reset_credits(id: String) -> CommandResult<Option<GatewayPayload>> {
    let Some(relay) = pool_relay(&id) else {
        return failed(&format!("供应商不存在：{id}"), current_payload());
    };
    match codex_plus_core::gateway::reset_credits::refresh_if_stale(&relay, 60_000).await {
        Ok(Some(view)) => {
            let message = match view.usable_count() {
                Some(usable) => format!("重置卡已刷新：可用 {usable} 张。"),
                None => "重置卡已刷新：可用张数未知。".to_string(),
            };
            ok(&message, current_payload())
        }
        Ok(None) => ok("重置卡已刷新。", current_payload()),
        Err(error) => failed(&format!("查询重置卡失败：{error:#}"), current_payload()),
    }
}

/// 使用重置卡的结果：在网关数据之外带上 `resetOutcome`，界面据此决定是否结束未确认操作。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetConsumePayload {
    /// `reset` / `alreadyRedeemed` / `noCredit` / `nothingToReset` / `rejected` / `unknown`；
    /// 没发出请求或结果未知（网络、5xx、认证失败）时为空。
    reset_outcome: Option<&'static str>,
    #[serde(flatten)]
    payload: Option<GatewayPayload>,
}

fn reset_consume_result(
    succeeded: bool,
    message: &str,
    outcome: Option<codex_plus_core::gateway::reset_credits::ConsumeOutcome>,
) -> CommandResult<ResetConsumePayload> {
    let payload = ResetConsumePayload {
        reset_outcome: outcome.map(|outcome| outcome.as_str()),
        payload: current_payload(),
    };
    if succeeded {
        ok(message, payload)
    } else {
        failed(message, payload)
    }
}

/// 用掉一张额度重置卡。
///
/// `requestId` 由界面持久保存；核心另按官方账号保存未确认操作，跨窗口也复用同一标识。
#[tauri::command]
pub async fn consume_gateway_reset_card(
    id: String,
    request_id: String,
) -> CommandResult<ResetConsumePayload> {
    use codex_plus_core::gateway::reset_credits::{self, ConsumeOutcome};
    let Some(relay) = pool_relay(&id) else {
        return reset_consume_result(false, &format!("供应商不存在：{id}"), None);
    };
    let outcome = match reset_credits::consume(&relay, &request_id).await {
        Ok(outcome) => outcome,
        Err(error) => {
            return reset_consume_result(false, &format!("使用重置卡失败：{error:#}"), None);
        }
    };
    match outcome {
        ConsumeOutcome::Reset | ConsumeOutcome::AlreadyRedeemed => {
            let (quota, cards) = tokio::join!(
                codex_plus_core::gateway::quota::refresh_after_reset(&relay),
                reset_credits::refresh_if_stale(&relay, 0),
            );
            let quota_fresh = matches!(quota, Ok(Some(_)));
            let cards_fresh = matches!(cards, Ok(Some(_)));
            let message = match (outcome == ConsumeOutcome::Reset, quota_fresh && cards_fresh) {
                (true, true) => "已使用一张重置卡，额度已重置。额度与卡片读数已刷新。",
                (true, false) => {
                    "已使用一张重置卡，额度已重置。部分读数尚未刷新，请稍后手动刷新；无需再次使用。"
                }
                (false, true) => "这次重置此前已经生效，没有重复扣卡。额度与卡片读数已刷新。",
                (false, false) => {
                    "这次重置此前已经生效，没有重复扣卡。部分读数尚未刷新，请稍后手动刷新；无需再次使用。"
                }
            };
            reset_consume_result(true, message, Some(outcome))
        }
        // 没扣卡的确定结果：顺手刷新卡片，让界面上的张数与服务端一致。
        ConsumeOutcome::NoCredit | ConsumeOutcome::NothingToReset => {
            let _ = reset_credits::refresh_if_stale(&relay, 0).await;
            let message = if outcome == ConsumeOutcome::NoCredit {
                "账号没有可用的重置卡，本次没有扣卡。"
            } else {
                "当前额度无需重置，本次没有扣卡。"
            };
            reset_consume_result(false, message, Some(outcome))
        }
        ConsumeOutcome::Rejected(status) => reset_consume_result(
            false,
            &format!("服务端拒绝了这次重置（HTTP {status}），没有扣卡，可以重新发起。"),
            Some(outcome),
        ),
        ConsumeOutcome::Unknown => reset_consume_result(
            false,
            "重置结果未确认：请保留同一请求标识，先刷新额度再决定是否重试。",
            Some(outcome),
        ),
    }
}

/// 放弃该账号上次未确认的重置操作（界面已让用户确认）。之后再使用会发起新的请求，
/// 若上次其实已生效，可能再扣一张。
#[tauri::command]
pub async fn abandon_gateway_reset_operation(id: String) -> CommandResult<Option<GatewayPayload>> {
    let Some(relay) = pool_relay(&id) else {
        return failed(&format!("供应商不存在：{id}"), current_payload());
    };
    match codex_plus_core::gateway::reset_credits::abandon_pending(&relay).await {
        Ok(true) => ok(
            "已放弃上次未确认的重置操作，下次使用会发起新的请求。",
            current_payload(),
        ),
        Ok(false) => ok("没有未确认的重置操作。", current_payload()),
        Err(error) => failed(&format!("放弃重置操作失败：{error:#}"), current_payload()),
    }
}

/// 删除网关供应商（直连模式的数据不受影响）。
#[tauri::command]
pub fn delete_gateway_provider(id: String) -> CommandResult<Option<GatewayPayload>> {
    // ChatGPT API 账号：删除时顺带让 OpenAI 吊销它的 refresh token（失败不影响删除）。
    if let Some(relay) = GatewayStore::default()
        .load()
        .ok()
        .and_then(|gateway| gateway.provider(&id).map(|provider| provider.relay.clone()))
        .filter(|relay| {
            codex_plus_core::gateway::accounts::relay_account_kind(relay).as_deref()
                == Some("chatgpt-api")
        })
    {
        tauri::async_runtime::spawn(async move {
            let _ = codex_plus_core::gateway::accounts::chatgpt_api_revoke(&relay).await;
        });
    }
    // 正借给 Codex 登录的账号：先从 Codex 收回，免得 Codex 留着一个网关已经不管的登录。
    let store = GatewayStore::default();
    if store.load().ok().and_then(|gateway| {
        gateway
            .provider(&id)
            .map(|provider| codex_plus_core::official_login::is_lent_to_codex(&provider.relay))
    }) == Some(true)
    {
        let _ = apply::return_lent_login(
            &store,
            &codex_plus_core::relay_config::default_codex_home_dir(),
        );
    }
    respond(
        "已删除。",
        "删除供应商失败",
        refresh_agents(apply::delete_provider(&GatewayStore::default(), &id)),
    )
}

/// 开启文件上传只对单 Key 的 Responses API 供应商生效。原生无路由头上传需要单独确认唯一目标。
#[tauri::command]
pub fn set_gateway_responses_files(
    id: String, enabled: bool, default_upload: Option<bool>,
) -> CommandResult<Option<GatewayPayload>> {
    let result = GatewayStore::default().update(|gateway| {
        let provider = gateway.providers.iter_mut().find(|p| p.relay.id == id)
            .context("供应商不存在")?;
        if enabled {
            let relay = &provider.relay;
            if relay.protocol != RelayProtocol::Responses || relay.api_key.trim().is_empty()
                || relay.api_keys.len() > 1 || relay.no_auth || !relay.custom_headers.is_empty()
                || codex_plus_core::gateway::accounts::relay_account_kind(relay).is_some()
            {
                anyhow::bail!("文件上传仅支持无自定义请求头的单 Key Responses 供应商");
            }
            provider.extra.insert("responsesFiles".into(), serde_json::Value::Bool(true));
        } else {
            provider.extra.remove("responsesFiles");
            provider.extra.remove("responsesFilesDefault");
        }
        if enabled && let Some(selected) = default_upload {
            codex_plus_core::gateway::set_default_upload_provider(gateway, &id, selected)?;
        }
        Ok(())
    });
    respond("文件上传设置已保存。", "保存文件上传设置失败", result)
}

/// 打开或关掉池里的某个供应商。
#[tauri::command]
pub fn set_gateway_provider_enabled(
    id: String,
    enabled: bool,
) -> CommandResult<Option<GatewayPayload>> {
    let result = refresh_agents(apply::set_provider_enabled(
        &GatewayStore::default(), &id, enabled,
    ));
    if enabled && result.is_ok() {
        refresh_quotas();
    }
    respond(
        if enabled {
            "已打开，接入的 Agent 能用它的模型了。"
        } else {
            "已关闭，它不再参与调度。"
        },
        "切换供应商失败",
        result,
    )
}

/// 给哪几个 Agent 用某个共享供应商（Claude 的「供应商」页一次管 Claude Desktop 和 Claude Code）。
/// 只改排除名单，不接入也不断开；接入着的 Agent 重写配置，让模型列表跟上。
#[tauri::command]
pub fn set_gateway_pool_member(
    agents: Vec<String>,
    id: String,
    used: bool,
) -> CommandResult<Option<GatewayPayload>> {
    let result = agents
        .iter()
        .map(|agent| parse_agent(agent))
        .collect::<anyhow::Result<Vec<_>>>()
        .and_then(|agents| apply::set_pool_member(&GatewayStore::default(), &agents, &id, used));
    respond(
        if used { "已打开，新开的会话就能用它的模型。" } else { "已关闭，不再用它的模型。" },
        "保存供应商开关失败",
        refresh_agents(result),
    )
}

/// 调整共享供应商顺序。
#[tauri::command]
pub fn reorder_gateway_providers(ids: Vec<String>) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "已调整顺序。",
        "调整顺序失败",
        refresh_agents(apply::reorder_providers(&GatewayStore::default(), &ids)),
    )
}

/// 把 OpenCode 里保存的 OpenCode Go / Zen Key 加进网关池，模型取目录里网关能用的。
async fn import_opencode(id: &str, skip_agents: Option<&[String]>, owner: Option<&str>) -> anyhow::Result<String> {
    use codex_plus_core::gateway::opencode;
    let (entry, key) = opencode::load_stored_keys()
        .into_iter()
        .find(|(entry, _)| entry.id == id)
        .ok_or_else(|| anyhow::anyhow!("OpenCode 里没有 {id} 的 Key"))?;
    let base_url = opencode::base_url_of(&entry.id)
        .ok_or_else(|| anyhow::anyhow!("不认识的 OpenCode 网关：{id}"))?;
    let models = match opencode::plan_of(base_url) {
        Some(plan) => opencode::catalog_models(plan).await.unwrap_or_default(),
        None => Vec::new(),
    };
    let input = ProviderInput {
        name: entry.name.clone(),
        base_url: base_url.to_string(),
        protocol: codex_plus_core::settings::RelayProtocol::ChatCompletions,
        keys: vec![key],
        model: models.first().cloned().unwrap_or_default(),
        model_list: models.join("\n"),
        price: None,
        model_prices: None,
        proxy: None,
        strip_image_generation_tool: None,
        subscription_policy: None,
        strip_responses_image_detail: None,
        strip_responses_output_encrypted_content: None,
        image_compress: None,
        zstd_request_compression: None,
        compaction_model: None,
        disable_tool_search: None,
        local_compaction_prompt_at_end: None,
        multi_agent: None,
        max_output_tokens: None,
        custom_headers: None,
    };
    apply::create_provider_owned(
        &GatewayStore::default(),
        &input,
        &format!("opencode:{id}"),
        owner,
        skip_agents,
    )?;
    Ok(if models.is_empty() {
        format!(
            "已添加「{}」。没读到模型目录，请在供应商里获取模型。",
            entry.name
        )
    } else {
        format!("已添加「{}」，{} 个模型。", entry.name, models.len())
    })
}

/// 批量导入里的一项：`source` 是 `codex` / `claude` / `grok` / `opencode` / `aggregate`。
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ImportItem {
    pub source: String,
    pub id: String,
}

/// 从直连模式（和 OpenCode）一次导入多个供应商。已在池里的跳过；聚合供应商搬成「成员的引用 + 同名模型组」。
/// Codex 直连供应商不用导：能共享的都以引用的方式自动在共享供应商里，传进来的算「已在池里」。
/// 每项单独成败，结果汇总成一句话，没法照搬的地方附在后面。`owner` 同 [`create_gateway_provider`]。
#[tauri::command]
pub async fn import_gateway_providers(
    items: Vec<ImportItem>,
    skip_agents: Option<Vec<String>>,
    owner: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    let before = GatewayStore::default().load().unwrap_or_default();
    let skip = skip_agents.as_deref();
    let mut added = 0usize;
    let mut skipped = 0usize;
    let mut groups: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    // Magpie 的供应商文件里没有模型列表：进池之后在后台从上游获取。
    let mut fetch_models: Vec<String> = Vec::new();
    // Magpie 的两种导入方式（当作一个上游 / 复制它的供应商）一次只能选一种：两种都勾了就一条 Magpie 的都不导。
    let magpie_conflict = codex_plus_core::magpie_import::ensure_one_way(
        items
            .iter()
            .filter(|item| item.source == "magpie")
            .map(|item| item.id.as_str()),
    )
    .err();
    if let Some(error) = &magpie_conflict {
        failures.push(format!("{error:#}"));
    }
    for item in &items {
        if magpie_conflict.is_some() && item.source == "magpie" {
            continue;
        }
        let already = GatewayStore::default().load().is_ok_and(|gateway| {
            gateway
                .providers
                .iter()
                .any(|provider| provider.source == format!("{}:{}", item.source, item.id))
                || (item.source == "codex"
                    && apply::imported_codex_provider(&gateway, &item.id).is_some())
        });
        if already {
            skipped += 1;
            continue;
        }
        let result: anyhow::Result<()> = match item.source.as_str() {
            "opencode" => import_opencode(&item.id, skip, owner.as_deref()).await.map(|_| added += 1),
            "aggregate" => (|| {
                let settings = SettingsStore::default().load()?;
                let outcome = apply::import_codex_aggregate(
                    &GatewayStore::default(),
                    &settings,
                    &item.id,
                    skip,
                )?;
                // 部分成员失败时 outcome 照样带着已导入的数目，失败原因在 notes 里。
                added += outcome.added;
                notes.extend(outcome.notes);
                if let Some(id) = outcome.group {
                    let name = GatewayStore::default()
                        .load()
                        .ok()
                        .and_then(|gateway| gateway.groups_for(ToolId::Codex.as_str()).iter().find(|group| group.id == id).map(|group| group.name.clone()))
                        .unwrap_or(id);
                    groups.push(name);
                }
                Ok(())
            })(),
            source => import_from_direct(source, &item.id, skip, owner.as_deref()).map(|id| {
                added += 1;
                if source == "magpie" {
                    fetch_models.push(id);
                }
            }),
        };
        if let Err(error) = result {
            failures.push(format!("{error:#}"));
        }
    }
    let _ = refresh_added(Ok(()));
    for id in fetch_models {
        tauri::async_runtime::spawn(async move {
            let result = model_sync::fetch_provider_models(&GatewayStore::default(), &id).await;
            if refresh_agents(result).is_ok() {
                autofill_prices(Some(id));
            }
        });
    }
    prefetch_changed_quotas(&before).await;
    let mut message = format!("已导入 {added} 个供应商");
    if !groups.is_empty() {
        message.push_str(&format!("，建好模型组「{}」", groups.join("」「")));
    }
    if skipped > 0 {
        message.push_str(&format!("，{skipped} 个已在池里"));
    }
    message.push('。');
    for note in notes.iter().chain(failures.iter()) {
        message.push_str(&format!("\n· {note}"));
    }
    if added == 0 && groups.is_empty() && !failures.is_empty() {
        failed(&message, current_payload())
    } else {
        ok(&message, current_payload())
    }
}

fn source_entries(entries: Vec<codex_plus_core::claude_provider_sources::SourceEntry>) -> Vec<GatewaySourceEntry> {
    entries.into_iter().map(|entry| GatewaySourceEntry { id: entry.id, name: entry.name }).collect()
}

/// 从直连模式复制一项进池：`claude` / `grok`，以及 CC Switch、ClaudeMom 里的 Claude 供应商、Magpie 的供应商。
/// `codex` 不复制：能共享的已经以引用的方式在共享供应商里，返回它的 id；不能共享的说明原因。
fn import_from_direct(
    source: &str,
    id: &str,
    skip: Option<&[String]>,
    owner: Option<&str>,
) -> anyhow::Result<String> {
    if source == "codex" {
        let settings = SettingsStore::default().load()?;
        apply::ensure_codex_linkable(&settings, id)?;
        return apply::imported_codex_provider(&GatewayStore::default().load()?, id)
            .ok_or_else(|| anyhow::anyhow!("共享供应商里还没有它，稍后再试"));
    }
    let relay = match source {
        "ccswitch" => codex_plus_core::claude_provider_sources::cc_switch_relay(id)?,
        "claudemom" => codex_plus_core::claude_provider_sources::claude_mom_relay(id)?,
        "magpie" => codex_plus_core::magpie_import::relay(id)?,
        "claude" => {
            let provider = claude::load(&ClaudeContext::default_paths())?
                .providers
                .into_iter()
                .find(|provider| provider.id == id)
                .ok_or_else(|| anyhow::anyhow!("Claude 供应商不存在：{id}"))?;
            apply::copy_claude_provider(&provider)?
        }
        "grok" => apply::copy_grok_profile(&SettingsStore::default().load()?, id)?,
        other => anyhow::bail!("不认识的导入来源：{other}"),
    };
    let (_, id) = apply::add_provider_owned(
        &GatewayStore::default(),
        relay,
        &format!("{source}:{id}"),
        owner,
        skip,
    )?;
    Ok(id)
}

/// 新建或编辑网关路由组。
#[tauri::command]
pub fn save_gateway_group(
    group: GroupInput,
    agent: Option<String>,
    original: Option<GatewayGroup>,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "模型组已保存。",
        "模型组更新未完全完成",
        refresh_group_agents(apply::save_group_for_checked(
            &GatewayStore::default(), agent.as_deref(), &group, original.as_ref(),
        )),
    )
}

#[tauri::command]
pub fn save_gateway_group_settings(
    settings: GroupSettingsInput,
    agent: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "模型组已保存。",
        "模型组更新未完全完成",
        refresh_group_agents(apply::save_group_settings_for(
            &GatewayStore::default(),
            agent.as_deref(),
            &settings,
        )),
    )
}

#[tauri::command]
pub fn reorder_gateway_group_members(
    id: String,
    models: Vec<String>,
    agent: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "成员顺序已保存。",
        "保存成员顺序失败",
        refresh_agents(apply::reorder_group_members_for(
            &GatewayStore::default(),
            agent.as_deref(),
            &id,
            &models,
        )),
    )
}

#[tauri::command]
pub fn set_gateway_group_enabled(
    id: String,
    enabled: bool,
    agent: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "模型组已保存。",
        "模型组更新未完全完成",
        refresh_group_agents(apply::set_group_enabled_for(
            &GatewayStore::default(),
            agent.as_deref(),
            &id,
            enabled,
        )),
    )
}

/// 删除网关路由组。
#[tauri::command]
pub fn delete_gateway_group(id: String, agent: Option<String>) -> CommandResult<Option<GatewayPayload>> {
    respond(
        "模型组已删除。",
        "删除模型组失败",
        refresh_agents(apply::delete_group_for(&GatewayStore::default(), agent.as_deref(), &id)),
    )
}

/// 返回模板编辑页的设置快照；有草稿时先校验语法，并在内存中清理旧调优值副本。
#[tauri::command(async)]
pub fn read_relay_common_config(draft: Option<String>) -> Result<BackendSettings, String> {
    let draft = draft
        .map(|draft| {
            draft.parse::<toml_edit::DocumentMut>().map_err(|error| {
                codex_plus_core::gateway::restore::toml_syntax_error("config.toml", &draft, error.span())
                    .to_string()
            })
        })
        .transpose()?;
    let mut settings = SettingsStore::default()
        .load()
        .map_err(|error| format!("{error:#}"))?;
    if let Some(draft) = draft {
        codex_plus_core::session_tuning::forget_changed_template_copies(&mut settings, &draft);
    }
    Ok(settings)
}

/// 读取 Agent 配置编辑器的初始视图，不接入网关。
#[tauri::command]
pub fn read_agent_config(agent: String) -> Result<ConfigView, String> {
    editor::config(&context(), &agent, None).map_err(|error| format!("{error:#}"))
}

/// 保存用户偏好；来源或可编辑内容与快照不一致时拒绝保存。
#[tauri::command]
pub fn save_agent_config(
    agent: String,
    original: ConfigSnapshot,
    contents: String,
) -> Result<ConfigView, String> {
    editor::config(&context(), &agent, Some((&original, &contents)))
        .map_err(|error| format!("{error:#}"))
}

/// 在访达 / 资源管理器里显示网关改动的 Agent 配置文件。
#[tauri::command]
pub fn reveal_gateway_agent_config(agent: String) -> CommandResult<Option<GatewayPayload>> {
    let result = (|| {
        let agent = parse_agent(&agent)?;
        let env = codex_plus_core::gateway::agents::AgentEnv::current();
        let path = match codex_plus_core::gateway::agents::spec(agent.as_str()) {
            Some(spec) => (spec.config_path)(&env),
            None => env.expand(&agent_config_path(&agent)),
        };
        if !path.exists() {
            anyhow::bail!("{} 还不存在", path.display());
        }
        #[cfg(target_os = "macos")]
        let status = std::process::Command::new("open")
            .arg("-R")
            .arg(&path)
            .status()?;
        // 展开的路径可能含正斜杠，资源管理器需要 Windows 分隔符。
        #[cfg(target_os = "windows")]
        let status = std::process::Command::new("explorer")
            .arg("/select,")
            .arg(path.components().collect::<std::path::PathBuf>())
            .status()?;
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let status = std::process::Command::new("xdg-open")
            .arg(path.parent().unwrap_or(&path))
            .status()?;
        let _ = status;
        GatewayStore::default().load()
    })();
    respond("已在文件管理器中显示。", "打开失败", result)
}

fn agent_config_path(agent: &ToolId) -> String {
    match agent {
        // Codex 的配置目录跟着 CODEX_HOME 走；以前漏了它，详情里「改动了」后面是空的，「查看」也打不开。
        ToolId::Codex => codex_plus_core::gateway::agents::AgentEnv::current().display(
            &codex_plus_core::relay_config::default_codex_home_dir().join("config.toml"),
        ),
        ToolId::Claude => codex_plus_core::gateway::agents::AgentEnv::current()
            .display(&codex_plus_core::tools::default_claude_home_dir().join("settings.json")),
        ToolId::Grok => codex_plus_core::gateway::agents::AgentEnv::current()
            .display(&codex_plus_core::grok_config::default_grok_home_dir().join("config.toml")),
        other => match codex_plus_core::gateway::agents::spec(other.as_str()) {
            Some(spec) => {
                let env = codex_plus_core::gateway::agents::AgentEnv::current();
                env.display(&(spec.config_path)(&env))
            }
            None => String::new(),
        },
    }
}

/// Agent CLI 版本：第一次读取时在后台线程探测并缓存，探测完成前返回 None。
fn agent_version(agent: &ToolId) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, Once, OnceLock};
    static VERSIONS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    static PROBE: Once = Once::new();
    let versions = VERSIONS.get_or_init(Mutex::default);
    PROBE.call_once(|| {
        std::thread::spawn(|| {
            let env = codex_plus_core::gateway::agents::AgentEnv::current();
            let generic = codex_plus_core::gateway::agents::all()
                .iter()
                .filter(|spec| !spec.binary.is_empty() && env.has_binary(spec.binary))
                .map(|spec| (spec.id, spec.binary));
            for (agent, binary) in [("claude", "claude"), ("grok", "grok")].into_iter().chain(generic) {
                if let Some(version) = probe_cli_version(binary) {
                    let mut guard = VERSIONS
                        .get_or_init(Mutex::default)
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.insert(agent.to_string(), version);
                }
            }
        });
    });
    versions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(agent.as_str())
        .cloned()
}

/// 在 PATH 和常见安装目录里找 CLI，跑 `--version`（最多等 4 秒），取第一个形如 1.2.3 的片段。
fn probe_cli_version(binary: &str) -> Option<String> {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    let mut dirs_to_try: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    for extra in [
        ".local/bin",
        ".claude/local",
        ".grok/bin",
        ".npm-global/bin",
        ".bun/bin",
        ".volta/bin",
    ] {
        dirs_to_try.push(home.join(extra));
    }
    dirs_to_try.push("/opt/homebrew/bin".into());
    dirs_to_try.push("/usr/local/bin".into());
    let path = dirs_to_try
        .into_iter()
        .map(|dir| dir.join(binary))
        .find(|candidate| candidate.is_file())?;
    let mut command = std::process::Command::new(path);
    command
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    // CLI 是控制台程序：Windows 上不加 CREATE_NO_WINDOW，打开 Agent 页时会闪黑色终端（#2778）。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(codex_plus_core::windows_create_no_window());
    }
    let mut child = command.spawn().ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    parse_version(&String::from_utf8_lossy(&output.stdout))
}

fn parse_version(text: &str) -> Option<String> {
    text.split(|ch: char| ch.is_whitespace() || ch == '(' || ch == ')' || ch == ',')
        .map(|token| token.trim_start_matches('v'))
        .find(|token| {
            token.split('.').count() >= 2
                && token.split('.').all(|part| {
                    !part.is_empty()
                        && part
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
                })
                && token.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        })
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::parse_version;

    #[test]
    fn session_usage_ranges_include_both_local_dates() {
        use serde_json::json;
        for (range, from, to) in [
            ("today", Some("2024-03-01"), "2024-03-01"),
            ("yesterday", Some("2024-02-29"), "2024-02-29"),
            ("7d", Some("2024-02-24"), "2024-03-01"),
            ("30d", Some("2024-02-01"), "2024-03-01"),
            ("all", None, "2024-03-01"),
        ] {
            assert_eq!(
                super::session_usage_query("2024-03-01", range),
                json!({
                    "from":from, "to":to, "includeFingerprints":false, "includeSessionMetadata":false
                })
            );
        }
    }

    #[test]
    fn session_usage_reads_isolated_rollouts_after_consent() {
        use serde_json::{Value, json};
        use std::fs;

        const CHILD: &str = "CODEX_PLUS_TEST_SESSION_USAGE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let temp = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "gateway_commands::tests::session_usage_reads_isolated_rollouts_after_consent",
                ])
                .env(CHILD, "1")
                .env("CODEX_HOME", temp.path().join("codex"))
                .env("CODEX_PLUS_STATE_DIR", temp.path().join("state"))
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let read = || -> Value {
            let response =
                tauri::async_runtime::block_on(super::load_codex_session_usage("all".into()));
            let value = serde_json::to_value(response).unwrap();
            assert_eq!(value["status"], "ok");
            value
        };
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        let settings = codex_plus_core::paths::default_settings_path();
        let index = settings.with_file_name("usage-history");
        assert_eq!(read()["enabled"], false);
        assert!(!index.exists());
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::write(&settings, r#"{"usageHistoryEnabled":true}"#).unwrap();
        assert_eq!(read()["enabled"], false);
        assert!(!index.exists());
        let session = "00000000-0000-4000-8000-000000003969";
        let at = format!("{}T12:00:00Z", super::shift_day(&super::usage_today(), -2));
        let usage = json!({"input_tokens":100,"cached_input_tokens":20,"output_tokens":10});
        let lines = [
            json!({"type":"session_meta","timestamp":at,"payload":{"id":session,"model_provider":"custom","source":"cli"}}),
            json!({"type":"turn_context","timestamp":at,"payload":{"turn_id":"fixture","model":"fixture-model"}}),
            json!({"type":"event_msg","timestamp":at,"payload":{"type":"token_count","info":{"total_token_usage":usage,"last_token_usage":usage}}}),
        ];
        fs::write(
            home.join("sessions")
                .join(format!("rollout-{session}.jsonl")),
            lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )
        .unwrap();
        fs::write(
            &settings,
            r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true}"#,
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut result = read();
        while result["processing"] == true && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
            result = read();
        }
        assert_eq!(result["processing"], false);
        assert_eq!(result["totals"]["inputTokens"], 100);
        assert_eq!(result["totals"]["cachedTokens"], 20);
        assert_eq!(result["totals"]["outputTokens"], 10);
        assert_eq!(result["totals"]["recordCount"], 1);
        assert_eq!(result["rows"][0]["model"], "fixture-model");
        assert!(!result.to_string().contains(session));
        assert!(!settings.with_file_name("gateway-usage.json").exists());
        fs::write(&settings, "{}").unwrap();
        assert_eq!(read()["enabled"], false);
        codex_plus_data::usage_history::clear_history(&home);
    }

    #[test]
    fn auto_group_views_report_order_customized_independently_from_other_settings() {
        use codex_plus_core::gateway::store::GatewaySettings;
        use serde_json::json;

        let gateway: GatewaySettings = serde_json::from_value(json!({
            "providers": [
                { "relay": { "id": "a", "name": "A", "modelList": "m1\nm2\nm3" } },
                { "relay": { "id": "b", "name": "B", "modelList": "m1\nm2\nm3" } }
            ],
            "autoGroups": {
                "m1": { "memberOrder": ["b", "a"] },
                "m2": { "mode": "rotate" }
            }
        }))
        .unwrap();
        let views = super::auto_group_views(&gateway);
        let by_name = |name: &str| {
            let view = views.iter().find(|v| v.group.name == name).unwrap();
            serde_json::to_value(view).unwrap()
        };
        let m1 = by_name("m1");
        assert_eq!(m1["customized"], true);
        assert_eq!(m1["orderCustomized"], true);

        let m2 = by_name("m2");
        assert_eq!(m2["customized"], true);
        assert_eq!(m2["orderCustomized"], false);

        let m3 = by_name("m3");
        assert_eq!(m3["customized"], false);
        assert_eq!(m3["orderCustomized"], false);
    }

    #[test]
    fn shared_group_view_reports_the_source_and_recipient_specific_exclusions() {
        use codex_plus_core::gateway::store::GatewaySettings;
        use codex_plus_core::tools::ToolId;
        use serde_json::json;

        let gateway: GatewaySettings = serde_json::from_value(json!({
            "providers": [{ "relay": { "id": "a", "name": "A", "modelList": "m" } }],
            "bindings": { "claude": { "poolExclude": ["a"] } },
            "agentGroups": { "codex": [{
                "id": "team", "name": "Team", "sharedWith": ["claude"],
                "members": [{ "model": "a/m" }], "imageInputModel": "a/*"
            }] }
        })).unwrap();
        let views = super::agent_group_views(&gateway, &gateway, &[ToolId::Claude, ToolId::Grok]);
        let claude = views.iter().find(|view| view.agent == "claude").unwrap();
        assert!(!claude.customized);
        assert_eq!(claude.shared_from["team"], "codex");
        assert_eq!(claude.unavailable["a/m"], "未接入该 Agent");
        assert_eq!(claude.unavailable["a/*"], "未接入该 Agent");
        assert!(views.iter().find(|view| view.agent == "grok").unwrap().groups.is_empty());
        let source = views.iter().find(|view| view.agent == "codex").unwrap();
        assert!(source.shared_from.is_empty());
        assert!(source.unavailable.is_empty());
    }

    #[test]
    fn default_model_view_uses_the_extension_routing_snapshot() {
        use codex_plus_core::gateway::store::{AgentBinding, GatewaySettings};
        use codex_plus_core::user_scripts::UserScriptManager;
        use serde_json::json;

        let gateway: GatewaySettings = serde_json::from_value(json!({
            "providers": [{
                "source": "preset:a",
                "relay": { "id": "a", "name": "A", "model": "m", "modelList": "m" }
            }]
        })).unwrap();
        let binding: AgentBinding = serde_json::from_value(json!({
            "model": "a/m[1M]",
            "defaultModelSelection": { "providerId": "a", "upstreamModel": "m", "providerSource": "preset:a" }
        })).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let package = temp.path().join("user/swap");
        std::fs::create_dir_all(&package).unwrap();
        let manifest = package.join("codexpp.json");
        let manager = UserScriptManager::new(
            temp.path().join("builtin"),
            temp.path().join("user"),
            temp.path().join("user_scripts.json"),
        );
        std::fs::write(&manifest, json!({
            "id": "swap", "name": "swap",
            "providers": [{ "id": "a", "baseUrl": "http://127.0.0.1:9000/v1", "models": ["m"], "override": false }]
        }).to_string()).unwrap();
        let unchanged = gateway.clone().with_extension_providers_from(&manager);
        assert_eq!(super::default_model_view(&gateway, &unchanged, &binding), ("a/m".into(), Some("available"), false));

        std::fs::write(&manifest, json!({
            "id": "swap", "name": "swap",
            "providers": [{ "id": "a", "baseUrl": "http://127.0.0.1:9000/v1", "models": ["m"], "override": true }]
        }).to_string()).unwrap();
        let mut disabled = gateway.clone();
        disabled.providers[0].enabled = false;
        assert_eq!(super::default_model_view(&disabled, &disabled, &binding), ("".into(), Some("fallback"), false));
        let overridden = disabled.clone().with_extension_providers_from(&manager);
        assert_eq!(overridden.provider("a").unwrap().source, "extension:swap");
        assert_eq!(super::default_model_view(&disabled, &overridden, &binding), ("m".into(), Some("fallback"), true));

        std::fs::write(&manifest, json!({
            "id": "swap", "name": "swap",
            "providers": [{ "id": "b", "baseUrl": "http://127.0.0.1:9000/v1", "models": ["a/m"] }]
        }).to_string()).unwrap();
        let collision = gateway.clone().with_extension_providers_from(&manager);
        assert_eq!(super::default_model_view(&gateway, &collision, &binding), ("m".into(), Some("fallback"), false));

        std::fs::write(&manifest, json!({
            "id": "swap", "name": "swap",
            "providers": [{ "id": "b", "baseUrl": "http://127.0.0.1:9000/v1", "models": ["fallback"] }]
        }).to_string()).unwrap();
        let added = disabled.clone().with_extension_providers_from(&manager);
        let mut runtime = added.clone();
        let agent = codex_plus_core::tools::ToolId::Unknown("vscode".into());
        runtime.bindings.insert(agent.as_str().into(), AgentBinding {
            enabled: true,
            ..Default::default()
        });
        assert!(codex_plus_core::gateway::server::exposed_models(&runtime, &agent)
            .iter().any(|model| model == "fallback"));
        assert_eq!(super::default_model_view(&disabled, &added, &binding), ("fallback".into(), Some("fallback"), true));

        let empty: AgentBinding = serde_json::from_value(json!({ "model": "" })).unwrap();
        assert_eq!(super::default_model_view(&disabled, &added, &empty), ("fallback".into(), None, true));
        assert_eq!(super::default_model_view(&disabled, &disabled, &empty), ("".into(), None, false));

        std::fs::write(&manifest, json!({
            "id": "swap", "name": "swap",
            "providers": [{ "id": "a", "baseUrl": "http://127.0.0.1:9000/v1", "models": ["m2"], "override": true }]
        }).to_string()).unwrap();
        let different_model = gateway.clone().with_extension_providers_from(&manager);
        assert_eq!(super::default_model_view(&gateway, &different_model, &empty), ("m2".into(), None, true));

        std::fs::write(&manifest, json!({
            "id": "swap", "name": "swap",
            "providers": [{ "id": "a", "baseUrl": "http://127.0.0.1:9000/v1", "models": ["m"], "override": true }]
        }).to_string()).unwrap();
        let mut with_group = gateway.clone();
        with_group.groups = serde_json::from_value(json!([{
            "id": "disabled", "name": "Disabled", "disabled": true, "members": []
        }])).unwrap();
        let inactive: AgentBinding = serde_json::from_value(json!({ "model": "group/disabled" })).unwrap();
        let overridden = with_group.clone().with_extension_providers_from(&manager);
        assert_eq!(super::default_model_view(&with_group, &overridden, &inactive), ("m".into(), None, true));
        assert_eq!(super::default_model_view(&with_group, &with_group, &inactive), ("m".into(), None, false));
    }

    #[test]
    fn agent_config_paths_follow_the_write_directories() {
        use codex_plus_core::gateway::agents::AgentEnv;
        use codex_plus_core::tools::ToolId;

        const CHILD: &str = "CODEX_PLUS_TEST_AGENT_CONFIG_PATHS";
        if let Some(mode) = std::env::var_os(CHILD) {
            let env = AgentEnv::current();
            let claude = env.expand(&super::agent_config_path(&ToolId::Claude));
            let grok = env.expand(&super::agent_config_path(&ToolId::Grok));
            assert!(
                claude == codex_plus_core::tools::default_claude_home_dir().join("settings.json")
            );
            assert!(
                grok == codex_plus_core::grok_config::default_grok_home_dir().join("config.toml")
            );
            if mode == "custom" {
                assert!(
                    claude
                        == std::path::PathBuf::from(std::env::var_os("CLAUDE_CONFIG_DIR").unwrap())
                            .join("settings.json")
                );
                assert!(
                    grok == std::path::PathBuf::from(std::env::var_os("GROK_HOME").unwrap())
                        .join("config.toml")
                );
            }
            println!("agent config paths checked");
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        for mode in ["default", "custom"] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "gateway_commands::tests::agent_config_paths_follow_the_write_directories",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .env_remove("CLAUDE_CONFIG_DIR")
                .env_remove("GROK_HOME");
            if mode == "custom" {
                child
                    .env("CLAUDE_CONFIG_DIR", temp.path().join("claude config"))
                    .env("GROK_HOME", temp.path().join("grok config"));
            }
            let output = child.output().unwrap();
            assert!(output.status.success());
            assert!(String::from_utf8_lossy(&output.stdout).contains("agent config paths checked"));
        }
    }

    #[test]
    fn auto_group_input_separates_optional_hidden_from_other_settings() {
        use codex_plus_core::gateway::store::GroupMode;
        use serde_json::json;

        let input: super::AutoGroupInput = serde_json::from_value(json!({
            "mode": "manual",
            "hidden": true,
            "hideMembers": true,
            "pick": "provider/model",
            "futureField": 3
        }))
        .unwrap();
        assert_eq!(input.hidden, Some(true));
        assert_eq!(input.settings.mode, GroupMode::Manual);
        assert!(input.settings.hide_members);
        assert_eq!(input.settings.pick, "provider/model");
        assert_eq!(input.settings.extra["futureField"], 3);
        assert!(!input.settings.extra.contains_key("hidden"));

        let input: super::AutoGroupInput = serde_json::from_value(json!({})).unwrap();
        assert_eq!(input.hidden, None);
    }

    #[test]
    fn cli_version_is_the_first_dotted_number() {
        assert_eq!(
            parse_version("2.1.310 (Claude Code)\n").as_deref(),
            Some("2.1.310")
        );
        assert_eq!(
            parse_version("grok v0.4.2-beta").as_deref(),
            Some("0.4.2-beta")
        );
        assert_eq!(parse_version("no version here"), None);
    }

    #[test]
    fn local_logins_result_serializes_for_the_ui() {
        // CommandResult 把 payload flatten 进去：payload 不是结构体时序列化会失败，界面收不到列表。
        let login = codex_plus_core::gateway::subscriptions::LocalLogin {
            id: "kiro".into(),
            name: "Kiro".into(),
            account: String::new(),
        };
        let result = crate::commands::ok(
            "",
            super::LocalLoginsPayload {
                logins: vec![login],
            },
        );
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["status"], "ok");
        assert_eq!(value["logins"][0]["id"], "kiro");
    }

    #[test]
    fn subscription_login_start_result_keeps_message_and_state_separate() {
        use codex_plus_core::gateway::subscriptions::LoginStart;

        let result = crate::commands::ok(
            "已读取本机登录。",
            super::SubscriptionLoginStartPayload {
                start: Some(LoginStart {
                    message: "开始登录。".into(),
                    state: serde_json::json!({ "nonce": "test" }),
                    ..LoginStart::default()
                }),
            },
        );
        let text = serde_json::to_string(&result).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(text.matches("\"message\":").count(), 2);
        assert_eq!(value["status"], "ok");
        assert_eq!(value["message"], "已读取本机登录。");
        assert_eq!(value["start"]["message"], "开始登录。");
        assert_eq!(value["start"]["state"]["nonce"], "test");
        assert!(value.get("state").is_none());
        assert!(value.get("payload").is_none());

        let failed = crate::commands::failed(
            "登录失败：测试错误",
            super::SubscriptionLoginStartPayload { start: None },
        );
        let value = serde_json::to_value(failed).unwrap();
        assert_eq!(value["status"], "failed");
        assert_eq!(value["message"], "登录失败：测试错误");
        assert!(value["start"].is_null());
    }
}

/// 用量汇总。`range`：`today` / `yesterday` / `7d` / `30d` / `all`。
/// 用量页、托盘和 Agent 概览都会轮询：读用量文件放到阻塞线程池里，不卡界面线程。
#[tauri::command]
pub async fn load_gateway_usage(
    range: String,
) -> CommandResult<Option<codex_plus_core::gateway::usage::UsageSummary>> {
    tauri::async_runtime::spawn_blocking(move || load_gateway_usage_blocking(&range))
        .await
        .unwrap_or_else(|error| failed(&format!("读取用量失败：{error}"), None))
}

fn usage_today() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or_default();
    local_day(now)
}

fn session_usage_query(today: &str, range: &str) -> serde_json::Value {
    let (end, days) = usage_range(today, range);
    let start = days.map(|n| shift_day(&end, 1 - i64::from(n)));
    serde_json::json!({
        "from": start, "to": end,
        "includeFingerprints": false, "includeSessionMetadata": false,
    })
}

/// 独立读取本机 Codex 会话，包括直连。仅返回日期、角色、模型和计量汇总。
#[tauri::command]
pub async fn load_codex_session_usage(range: String) -> CommandResult<Option<SessionUsage>> {
    match tauri::async_runtime::spawn_blocking(move || load_codex_session_usage_blocking(&range))
        .await
    {
        Ok(Ok(summary)) => ok("", Some(summary)),
        _ => failed("本机用量历史暂不可用。", None),
    }
}

fn load_codex_session_usage_blocking(range: &str) -> anyhow::Result<SessionUsage> {
    if !SettingsStore::default().usage_history_enabled()? {
        return Ok(SessionUsage::default());
    }
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    let query = session_usage_query(&usage_today(), range);
    let history = codex_plus_data::usage_history::query_history(&home, &query);
    // 价格读取失败时仍可查看 token。只使用本机缓存的公开价格，不触发预热下载。
    let gateway = GatewayStore::default().load();
    let catalog = gateway.as_ref().ok().and_then(|_| usage_public_catalog());
    SessionUsage::from_history(history, &gateway.unwrap_or_default(), catalog.as_deref())
}

/// 公开价格表内存缓存：只缓存成功读到的表（绝不缓存 `None`），轮询路径反复命中时不再每次
/// 同步读盘反序列化数 MB JSON；预热完成后由预热方直接写入缓存，下一次轮询立即可用。
fn public_catalog_cache(
) -> &'static std::sync::Mutex<Option<std::sync::Arc<codex_plus_core::model_pricing::PriceCatalog>>> {
    static CACHE: std::sync::Mutex<Option<std::sync::Arc<codex_plus_core::model_pricing::PriceCatalog>>> =
        std::sync::Mutex::new(None);
    &CACHE
}

fn usage_public_catalog() -> Option<std::sync::Arc<codex_plus_core::model_pricing::PriceCatalog>> {
    if let Ok(guard) = public_catalog_cache().lock() {
        if let Some(catalog) = guard.as_ref() {
            return Some(catalog.clone());
        }
    }
    // 内存缓存缺失：读一次本地缓存文件并写入内存缓存（只读盘不联网）。
    let catalog = codex_plus_core::model_pricing::cached_catalog().map(std::sync::Arc::new);
    if let Some(catalog) = catalog.as_ref() {
        if let Ok(mut guard) = public_catalog_cache().lock() {
            *guard = Some(catalog.clone());
        }
    }
    catalog
}

/// 缓存缺失时后台拉一次价格表：成功后直接写入内存缓存，本次不带兜底费用，下次轮询就有了。
/// 冷却期内不重复触发，避免断网时每次轮询都拉起一次最长 60 秒的下载。
fn warm_public_catalog() {
    static WARMING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static LAST_WARM: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    const COOLDOWN: std::time::Duration = std::time::Duration::from_secs(300);
    if let Ok(mut last) = LAST_WARM.lock() {
        if last.is_some_and(|at| at.elapsed() < COOLDOWN) {
            return;
        }
        *last = Some(std::time::Instant::now());
    }
    if WARMING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        if let Ok((catalog, _)) = codex_plus_core::model_pricing::load_catalog(false).await {
            if let Ok(mut guard) = public_catalog_cache().lock() {
                *guard = Some(std::sync::Arc::new(catalog));
            }
        }
        WARMING.store(false, std::sync::atomic::Ordering::SeqCst);
    });
}

fn load_gateway_usage_blocking(
    range: &str,
) -> CommandResult<Option<codex_plus_core::gateway::usage::UsageSummary>> {
    use codex_plus_core::gateway::usage::UsageStore;
    let gateway = GatewayStore::default().load().unwrap_or_default();
    let store = UsageStore::default();
    // 公开价格表（models.dev）兜底（#3464）：单次读用量文件，窗口内真的遇到「已删除且无价格存档」
    // 的供应商行才读价格表缓存（阻塞线程、只读盘不联网）；缓存缺失时只后台预热一次（带冷却），
    // 绝不在轮询路径等待网络。
    let (end_day, days) = usage_range(&usage_today(), range);
    let result = store.summary_with_fallback(&end_day, days, &gateway, || {
        match usage_public_catalog() {
            Some(catalog) => Some(catalog),
            None => {
                warm_public_catalog();
                None
            }
        }
    });
    match result {
        Ok(summary) => ok("用量已加载。", Some(summary)),
        Err(error) => failed(&format!("读取用量失败：{error:#}"), None),
    }
}

/// 清空用量统计（请求日志不受影响）。
#[tauri::command]
pub async fn clear_gateway_usage() -> CommandResult<Option<GatewayPayload>> {
    // 清空要等所有进程已入队的用量落盘，不能在窗口线程等待。
    tauri::async_runtime::spawn_blocking(|| {
        respond(
            "用量统计已清空。",
            "清空用量失败",
            codex_plus_core::gateway::usage::UsageStore::default().clear(),
        )
    })
    .await
    .unwrap_or_else(|error| failed(&format!("清空用量失败：{error}"), None))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayBalances {
    pub balances: Vec<codex_plus_core::gateway::balance::ProviderBalance>,
}

/// 识别网关供应商是哪种中转站（sub2api / new-api），并取回倍率和余额。Key 只在后端，前端按 id 调。
#[tauri::command]
pub async fn probe_gateway_provider_billing(
    id: String,
) -> CommandResult<codex_plus_core::relay_billing::RelayBillingProbe> {
    let provider = GatewayStore::default().load().ok().and_then(|gateway| {
        gateway
            .provider(&id)
            .map(|provider| (provider.relay.clone(), provider.newapi_access.clone()))
    });
    let Some((relay, newapi_access)) = provider else {
        return failed(
            &format!("供应商不存在：{id}"),
            codex_plus_core::relay_billing::RelayBillingProbe::unrecognized(
                codex_plus_core::relay_billing::RelayBillingOutcome::NotRelay,
                String::new(),
            ),
        );
    };
    // 识别成 new-api 且配置了访问令牌时，顺带查账户余额（#2793）。
    let probe = codex_plus_core::relay_billing::probe_relay_billing_with_access(
        &relay,
        newapi_access.as_ref(),
    )
    .await;
    let message = match &probe.platform {
        Some(platform) => format!("已识别为 {platform}。"),
        None if probe.outcome
            == codex_plus_core::relay_billing::RelayBillingOutcome::Unavailable =>
        {
            "暂时获取不到倍率和余额。".to_string()
        }
        None => "不是已知的中转站。".to_string(),
    };
    ok(&message, probe)
}

/// 查池里有余额接口的供应商的余额（联网，每家最多 10 秒）。
#[tauri::command]
pub async fn load_gateway_balances() -> CommandResult<GatewayBalances> {
    load_gateway_balances_from(GatewayStore::default()).await
}

async fn load_gateway_balances_from(store: GatewayStore) -> CommandResult<GatewayBalances> {
    let Ok(Ok(gateway)) = tauri::async_runtime::spawn_blocking(move || store.load()).await else {
        return failed("读取本地服务配置失败", GatewayBalances { balances: Vec::new() });
    };
    let balances = codex_plus_core::gateway::balance::fetch_balances(&gateway).await;
    ok("余额已刷新。", GatewayBalances { balances })
}

#[cfg(test)]
#[tokio::test]
async fn unreadable_gateway_does_not_report_empty_balances_as_success() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.json");
    std::fs::write(&path, "{").unwrap();
    let result = load_gateway_balances_from(GatewayStore::at(&path)).await;
    assert_eq!(result.status, "failed");
    assert!(result.payload.balances.is_empty());
    std::fs::write(&path, "{}").unwrap();
    let recovered = load_gateway_balances_from(GatewayStore::at(path)).await;
    assert_eq!(recovered.status, "ok");
    assert!(recovered.payload.balances.is_empty());
}

/// Claude Code（含 Claude Desktop）/ Grok / OpenCode 的本地会话。Codex 走 `list_local_sessions`。
#[tauri::command]
pub async fn list_agent_sessions(
    agent: String,
    query: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
) -> CommandResult<codex_plus_core::gateway::sessions::AgentSessionPage> {
    use codex_plus_core::gateway::sessions;
    let query = query.unwrap_or_default();
    let offset = offset.unwrap_or_default();
    let limit = limit.unwrap_or(300).clamp(1, 300);
    let result = tauri::async_runtime::spawn_blocking(move || match agent.as_str() {
        "claude" => Ok(sessions::claude_session_page(
            &ClaudeContext::default_paths().claude_home,
            &sessions::claude_desktop_data_dirs(),
            &query,
            offset,
            limit,
        )),
        "grok" => sessions::grok_session_page(
            &codex_plus_core::grok_config::default_grok_home_dir(),
            &query,
            offset,
            limit,
        ),
        "opencode" => sessions::opencode_session_page(
            &sessions::opencode_db_path(&codex_plus_core::gateway::agents::AgentEnv::current()),
            &query,
            offset,
            limit,
        ),
        _ => anyhow::bail!("不支持的会话来源"),
    })
    .await;
    match result {
        Ok(Ok(page)) => ok("会话已加载。", page),
        Ok(Err(error)) => failed(&format!("会话读取失败：{error}"), Default::default()),
        Err(error) => failed(&format!("会话读取失败：{error}"), Default::default()),
    }
}

/// 删掉的会话移到了哪里。CommandResult 会把 payload 摊平，只能是结构体，不能是字符串。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletedSession {
    pub trash_path: Option<String>,
}

/// 删除 Claude Code（含 Claude Desktop 里的）/ Grok 的一个本地会话：移进废纸篓，可以找回。Codex 的会话走 `delete_local_session`。
#[tauri::command]
pub async fn delete_agent_session(agent: String, id: String) -> CommandResult<DeletedSession> {
    // 移动文件、检查 Desktop 进程都是阻塞操作，放到后台线程。
    tauri::async_runtime::spawn_blocking(move || delete_agent_session_blocking(agent, id))
        .await
        .unwrap_or_else(|error| {
            failed(&format!("删除失败：{error}"), DeletedSession::default())
        })
}

fn delete_agent_session_blocking(agent: String, id: String) -> CommandResult<DeletedSession> {
    use codex_plus_core::gateway::sessions;
    let trash = sessions::default_trash_dir();
    let desktop = agent == "claude" && id.starts_with("local_");
    let result = match agent.as_str() {
        // Desktop 运行时内存里还有这个会话，删了记录也可能被它写回来，所以要求先退出。
        "claude" if desktop => {
            if codex_plus_core::computer_use::claude_desktop_running() {
                Err(anyhow::anyhow!(
                    "Claude Desktop 正在运行。请在 Desktop 里删除这个会话，或退出 Desktop 后再删"
                ))
            } else {
                sessions::delete_claude_desktop_session(
                    &ClaudeContext::default_paths().claude_home,
                    &sessions::claude_desktop_data_dirs(),
                    &id,
                    &trash,
                )
            }
        }
        "claude" => sessions::delete_claude_session(
            &ClaudeContext::default_paths().claude_home,
            &id,
            &trash,
        ),
        "grok" => sessions::delete_grok_session(
            &codex_plus_core::grok_config::default_grok_home_dir(),
            &id,
            &trash,
        ),
        other => Err(anyhow::anyhow!("{other} 的会话不在这里删除")),
    };
    match result {
        Ok(path) => ok(
            if desktop {
                "已从 Claude Desktop 删除，会话记录和对话文件移到了废纸篓。"
            } else {
                "会话已移到废纸篓，需要时可以从废纸篓找回。"
            },
            DeletedSession {
                trash_path: Some(path.display().to_string()),
            },
        ),
        Err(error) => failed(&format!("删除失败：{error:#}"), DeletedSession::default()),
    }
}

/// 在终端里继续一个会话（执行 Agent 自己的恢复命令）。
#[tauri::command]
pub fn resume_agent_session(
    agent: String,
    id: String,
    cwd: String,
) -> CommandResult<Option<GatewayPayload>> {
    let result = (|| {
        use codex_plus_core::gateway::sessions;
        let command = sessions::resume_command(&agent, &id)?;
        let scratch = codex_plus_core::paths::default_app_state_dir().join("tmp");
        sessions::open_in_terminal(&cwd, &command, &scratch)
    })();
    match result {
        Ok(()) => ok("已在终端里打开。", None),
        Err(error) => failed(&format!("打开失败：{error:#}"), None),
    }
}

/// 最近一次打开的登录页地址：登录提示条上「复制登录链接」读它，方便用无痕窗口或别的浏览器打开（#2823）。
static LAST_LOGIN_URL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// 清掉记住的登录地址：每次开始新登录时调用，避免提示条复制到上一次登录的旧链接。
/// finish 阶段不能清——订阅 / Copilot 的登录网址是 start 阶段打开的，等待期间还要能复制。
fn clear_login_url() {
    if let Ok(mut slot) = LAST_LOGIN_URL.lock() {
        *slot = None;
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginUrlPayload {
    pub url: Option<String>,
}

/// 当前登录要打开的地址（没有进行中的浏览器登录时为空）。
#[tauri::command]
pub fn gateway_login_url() -> CommandResult<LoginUrlPayload> {
    let url = LAST_LOGIN_URL.lock().map(|slot| slot.clone()).unwrap_or_default();
    ok(if url.is_some() { "ok" } else { "没有进行中的浏览器登录。" }, LoginUrlPayload { url })
}

/// 用系统默认浏览器打开登录页。
/// Windows 不能用 `cmd /c start`：授权地址里的 `&` 会被 cmd 当成命令分隔符，参数全丢。
fn open_in_browser(url: &str) {
    if let Ok(mut slot) = LAST_LOGIN_URL.lock() {
        *slot = Some(url.to_string());
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    if let Err(error) = codex_plus_core::windows_open_url(url) {
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "gateway.login_browser_failed",
            serde_json::json!({ "error": format!("{error:#}") }),
        );
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

/// 进行中的订阅登录（ChatGPT / ChatGPT API / SuperGrok 的浏览器回调、Copilot 的设备码轮询）。
/// 同一时间只留一个：登录跑在单独的任务里，取消或开始新的登录时 abort 掉它，
/// 回调端口随监听器一起释放、轮询随任务停止。存的是（序号，中止函数）。
type LoginAbort = (u64, Box<dyn Fn() + Send>);
static LOGIN_TASK: std::sync::Mutex<Option<LoginAbort>> = std::sync::Mutex::new(None);
static LOGIN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 登录被用户取消时的提示；界面按 status `cancelled` 识别，不弹失败提示。
const LOGIN_CANCELLED: &str = "登录已取消。";

fn login_slot() -> std::sync::MutexGuard<'static, Option<LoginAbort>> {
    LOGIN_TASK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 登录的结局：完成（成功或失败）或被取消。
enum LoginOutcome<T> {
    Done(anyhow::Result<T>),
    Cancelled,
}

/// 把一次登录放进可取消的任务里跑完。开始前先中止上一次还没结束的登录。
async fn cancellable_login<T, F>(login: F) -> LoginOutcome<T>
where
    T: Send + 'static,
    F: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
{
    // 先中止上一次、等它放掉回调端口，再开始新的：不然新登录绑端口时旧的监听可能还没释放。
    let previous = login_slot().take();
    if let Some((_, abort_previous)) = previous {
        abort_previous();
        let _ = tauri::async_runtime::spawn_blocking(|| {
            std::thread::sleep(std::time::Duration::from_millis(200))
        })
        .await;
    }
    let handle = tauri::async_runtime::spawn(login);
    let id = LOGIN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    {
        let abort = handle.inner().abort_handle();
        let mut slot = login_slot();
        if let Some((_, previous)) = slot.take() {
            previous();
        }
        *slot = Some((id, Box::new(move || abort.abort())));
    }
    let joined = handle.await;
    {
        let mut slot = login_slot();
        if slot.as_ref().is_some_and(|(current, _)| *current == id) {
            *slot = None;
        }
    }
    match joined {
        Ok(result) => LoginOutcome::Done(result),
        Err(tauri::Error::JoinError(error)) if error.is_cancelled() => LoginOutcome::Cancelled,
        Err(error) => LoginOutcome::Done(Err(anyhow::anyhow!("登录任务异常退出：{error}"))),
    }
}

/// 登录命令统一的返回：成功刷新价格 / 额度 / Agent，取消时返回 `cancelled`。
async fn login_response(outcome: LoginOutcome<String>, before: &GatewaySettings) -> CommandResult<Option<GatewayPayload>> {
    match outcome {
        LoginOutcome::Cancelled => CommandResult {
            status: "cancelled".to_string(),
            message: LOGIN_CANCELLED.to_string(),
            payload: current_payload(),
        },
        LoginOutcome::Done(result) => match refresh_added(result) {
            Ok(message) => {
                prefetch_changed_quotas(before).await;
                ok(&message, current_payload())
            },
            Err(error) => failed(&format!("登录失败：{error:#}"), current_payload()),
        },
    }
}

/// 取消进行中的订阅登录（关掉验证码弹窗、点「取消登录」时调用）。没有进行中的登录时什么也不做。
#[tauri::command]
pub fn cancel_gateway_login() -> CommandResult<()> {
    let cancelled = login_slot().take().map(|(_, abort)| abort()).is_some();
    if let Ok(mut slot) = LAST_LOGIN_URL.lock() {
        *slot = None;
    }
    ok(
        if cancelled {
            LOGIN_CANCELLED
        } else {
            "没有进行中的登录。"
        },
        (),
    )
}

#[cfg(test)]
mod login_tests {
    use super::{
        LAST_LOGIN_URL, LoginOutcome, cancel_gateway_login, cancellable_login, clear_login_url,
        login_slot,
    };

    /// 等后台登录任务登记好中止函数。
    fn wait_registered() {
        for _ in 0..200 {
            if login_slot().is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("登录任务没有登记");
    }

    #[test]
    fn login_can_be_cancelled_and_a_new_login_aborts_the_previous_one() {
        tauri::async_runtime::block_on(async {
            // 取消：一直等不到回调的登录被中止，返回 Cancelled，登记位清空。
            let waiting = tauri::async_runtime::spawn(cancellable_login(std::future::pending::<
                anyhow::Result<String>,
            >()));
            wait_registered();
            assert_eq!(cancel_gateway_login().status, "ok");
            assert!(matches!(waiting.await.unwrap(), LoginOutcome::Cancelled));
            assert!(login_slot().is_none());

            // 开始新的登录时中止上一次；新的照常完成。
            let first = tauri::async_runtime::spawn(cancellable_login(std::future::pending::<
                anyhow::Result<String>,
            >()));
            wait_registered();
            let second = cancellable_login(async { Ok("done".to_string()) }).await;
            assert!(matches!(second, LoginOutcome::Done(Ok(ref message)) if message == "done"));
            assert!(matches!(first.await.unwrap(), LoginOutcome::Cancelled));
            assert!(login_slot().is_none());
        });
    }

    #[test]
    fn clear_login_url_drops_the_remembered_address() {
        if let Ok(mut slot) = LAST_LOGIN_URL.lock() {
            *slot = Some("https://example.test/login".to_string());
        }
        clear_login_url();
        assert!(LAST_LOGIN_URL.lock().unwrap().is_none());
    }
}

/// 在网关里登录 ChatGPT 订阅：浏览器登录后加进网关的共享供应商。同一个账号再登录只更新 token。
/// 与 Codex 自己的登录是两次独立的登录，互不影响。
#[tauri::command]
pub async fn login_gateway_chatgpt(
    skip_agents: Option<Vec<String>>,
    provider_id: Option<String>,
    relogin: Option<bool>,
) -> CommandResult<Option<GatewayPayload>> {
    let before = GatewayStore::default().load().unwrap_or_default();
    use codex_plus_core::gateway::accounts;
    clear_login_url();
    let outcome = cancellable_login(async move {
        let account = accounts::chatgpt_login(open_in_browser).await?;
        let store = GatewayStore::default();
        if relogin == Some(true) {
            return codex_plus_core::gateway::credentials::relogin(
                &store, provider_id.as_deref().unwrap_or_default(), &accounts::chatgpt_relay(&account, &[]),
            );
        }
        // 在一家里点「添加账号」：账号加进这一家，不新建。
        if let Some(provider_id) = provider_id.filter(|id| !id.trim().is_empty()) {
            let relay = accounts::chatgpt_relay(&account, &[]);
            return codex_plus_core::gateway::credentials::add_account(&store, &provider_id, &relay);
        }
        // 同一个人的同一个账号已经登录过：只换 token。工作区成员共用账号 id，还要比用户；
        // 带锁读改写，只动这一个供应商。
        let (_, updated) = store.update(|gateway| {
            Ok(gateway
                .providers
                .iter_mut()
                .find(|provider| accounts::refreshes_chatgpt_login(provider, &account.auth_contents))
                .map(|provider| {
                    provider.relay.auth_contents = account.auth_contents.clone();
                    provider.relay.name.clone()
                }))
        })?;
        if let Some(name) = updated {
            return Ok(format!("已更新「{name}」的登录。"));
        }
        let mut relay = accounts::chatgpt_relay(&account, &[]);
        let models = codex_plus_core::model_catalog::fetch_relay_profile_model_ids(&relay)
            .await
            .map(|(models, _)| models)
            .unwrap_or_default();
        relay = accounts::chatgpt_relay(&account, &models);
        let name = relay.name.clone();
        apply::add_provider(&store, relay, "login:chatgpt", skip_agents.as_deref())?;
        Ok(if models.is_empty() {
            format!("已添加「{name}」。没读到模型列表，请在供应商里编辑补上。")
        } else {
            format!("已添加「{name}」，{} 个模型。", models.len())
        })
    })
    .await;
    login_response(outcome, &before).await
}

/// 通过直接粘贴 `auth.json` 内容把 ChatGPT 订阅账号导入到供应商池（#2757、#1478）。
#[tauri::command]
pub async fn import_gateway_chatgpt_auth_json(
    auth_json: String,
    skip_agents: Option<Vec<String>>,
    provider_id: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    let before = GatewayStore::default().load().unwrap_or_default();
    use codex_plus_core::gateway::accounts;
    let outcome: anyhow::Result<String> = async move {
        let account = accounts::account_from_auth_json(&auth_json)?;
        let store = GatewayStore::default();
        if let Some(provider_id) = provider_id.filter(|id| !id.trim().is_empty()) {
            let relay = accounts::chatgpt_relay(&account, &[]);
            return codex_plus_core::gateway::credentials::add_account(&store, &provider_id, &relay);
        }
        let (_, updated) = store.update(|gateway| {
            Ok(gateway
                .providers
                .iter_mut()
                .find(|provider| accounts::refreshes_chatgpt_login(provider, &account.auth_contents))
                .map(|provider| {
                    provider.relay.auth_contents = account.auth_contents.clone();
                    provider.relay.name.clone()
                }))
        })?;
        if let Some(name) = updated {
            return Ok(format!("已更新「{name}」的登录。"));
        }
        let mut relay = accounts::chatgpt_relay(&account, &[]);
        let models = codex_plus_core::model_catalog::fetch_relay_profile_model_ids(&relay)
            .await
            .map(|(models, _)| models)
            .unwrap_or_default();
        relay = accounts::chatgpt_relay(&account, &models);
        let name = relay.name.clone();
        apply::add_provider(&store, relay, "import:auth_json", skip_agents.as_deref())?;
        Ok(if models.is_empty() {
            format!("已导入「{name}」。没读到模型列表，请在供应商里编辑补上。")
        } else {
            format!("已导入「{name}」，{} 个模型。", models.len())
        })
    }
    .await;
    login_response(LoginOutcome::Done(outcome), &before).await
}

/// 将共享供应商池中的 Responses / Chat 供应商复制为独立的 Codex 直连配置（#3377）。
/// 复制后的直连配置标记 `direct_only = true`，不回流进共享池，两边独立编辑与删除。
#[tauri::command]
pub async fn copy_gateway_provider_to_direct(
    id: String,
) -> CommandResult<Option<serde_json::Value>> {
    use codex_plus_core::settings::{RelayMode, RelayProtocol};
    let result: anyhow::Result<serde_json::Value> = (|| {
        let gateway = GatewayStore::default().load()?;
        let provider = gateway
            .providers
            .iter()
            .find(|item| item.relay.id == id)
            .ok_or_else(|| anyhow::anyhow!("找不到共享供应商 {id}"))?;
        if provider.linked_codex_relay.is_some() {
            anyhow::bail!("该供应商已在直连列表中");
        }
        if codex_plus_core::gateway::accounts::relay_account_kind(&provider.relay).is_some() {
            anyhow::bail!("订阅账号请直接在直连列表使用，无需复制");
        }
        if !matches!(
            provider.relay.protocol,
            RelayProtocol::Responses | RelayProtocol::ChatCompletions
        ) {
            anyhow::bail!("当前协议仅支持在聚合模式使用");
        }
        let settings_store = SettingsStore::default();
        let mut settings = settings_store.load()?;
        let base_id = format!("direct-{}", provider.relay.id);
        let mut next_id = base_id.clone();
        let mut suffix = 2usize;
        while settings.relay_profiles.iter().any(|item| item.id == next_id) {
            next_id = format!("{base_id}-{suffix}");
            suffix += 1;
        }
        let mut direct = provider.relay.clone();
        direct.id = next_id.clone();
        direct.relay_mode = RelayMode::PureApi;
        direct.direct_only = true;
        direct.accounts.clear();
        direct.account_id.clear();
        let name = direct.name.clone();
        settings.relay_profiles.push(direct);
        settings_store.save(&settings)?;
        Ok(serde_json::json!({
            "profileId": next_id,
            "name": name,
        }))
    })();
    match result {
        Ok(payload) => {
            let name = payload["name"].as_str().unwrap_or("");
            CommandResult {
                status: "ok".to_string(),
                message: format!("已将「{name}」复制到直连列表（与共享供应商互相独立）。"),
                payload: Some(payload),
            }
        }
        Err(error) => CommandResult {
            status: "failed".to_string(),
            message: error.to_string(),
            payload: None,
        },
    }
}

/// 账号类供应商（Copilot / SuperGrok）加进网关池；同一个账号（按 `identity_field`）已存在时只换凭据。
fn add_account_provider(
    relay: codex_plus_core::settings::RelayProfile,
    kind: &str,
    identity_field: &str,
    skip_agents: Option<&[String]>,
    provider_id: Option<&str>,
    relogin: Option<bool>,
) -> anyhow::Result<String> {
    use codex_plus_core::gateway::accounts::ACCOUNT_KIND_FIELD;
    if relogin == Some(true) {
        return codex_plus_core::gateway::credentials::relogin(
            &GatewayStore::default(), provider_id.unwrap_or_default(), &relay,
        );
    }
    // 在一家里点「添加账号」：账号加进这一家，不新建。
    if let Some(provider_id) = provider_id.filter(|id| !id.trim().is_empty()) {
        return codex_plus_core::gateway::credentials::add_account(
            &GatewayStore::default(),
            provider_id,
            &relay,
        );
    }
    let identity = |contents: &str| {
        serde_json::from_str::<serde_json::Value>(contents)
            .ok()
            .filter(|value| {
                value.get(ACCOUNT_KIND_FIELD).and_then(|kind| kind.as_str()) == Some(kind)
            })
            .and_then(|value| {
                value
                    .get(identity_field)
                    .and_then(|field| field.as_str())
                    .map(str::to_string)
            })
            .filter(|value| !value.is_empty())
    };
    let store = GatewayStore::default();
    // 同一个账号已存在：带锁读改写，只换这一个供应商的凭据（和模型列表）。
    if let Some(id) = identity(&relay.auth_contents) {
        let (_, updated) = store.update(|gateway| {
            Ok(gateway
                .providers
                .iter_mut()
                .find(|provider| {
                    identity(&provider.relay.auth_contents).as_deref() == Some(id.as_str())
                })
                .map(|provider| {
                    provider.relay.auth_contents = relay.auth_contents.clone();
                    if !relay.model_list.trim().is_empty() {
                        provider.relay.model_list = relay.model_list.clone();
                    }
                    provider.relay.name.clone()
                }))
        })?;
        if let Some(name) = updated {
            return Ok(format!("已更新「{name}」的登录。"));
        }
    }
    let name = relay.name.clone();
    let count = relay
        .model_list
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    let plan = codex_plus_core::gateway::accounts::account_plan(&relay);
    apply::add_provider(&store, relay, &format!("login:{kind}"), skip_agents)?;
    if kind == "copilot" && count == 0 && plan == "Copilot Student" {
        return Ok(format!(
            "已添加「{name}」（Copilot Student），0 个可选模型：GitHub 限制该套餐仅使用 Copilot Fusion 自动路由，当前暂未适配手动选择独立模型。"
        ));
    }
    Ok(format!("已添加「{name}」，{count} 个模型。"))
}

/// Copilot 登录第一步：向 GitHub 要设备验证码，并在浏览器打开输入验证码的页面。
#[tauri::command]
pub async fn start_gateway_copilot_login()
-> CommandResult<Option<codex_plus_core::gateway::accounts::DeviceCode>> {
    clear_login_url();
    match codex_plus_core::gateway::accounts::copilot_device_code().await {
        Ok(code) => {
            open_in_browser(&code.verification_uri);
            ok("请在浏览器里输入验证码。", Some(code))
        }
        Err(error) => failed(&format!("登录失败：{error:#}"), None),
    }
}

/// Copilot 登录第二步：等用户在 GitHub 上授权，换 Copilot token，加进网关池。
#[tauri::command]
pub async fn finish_gateway_copilot_login(
    relogin: Option<bool>,
    code: codex_plus_core::gateway::accounts::DeviceCode,
    skip_agents: Option<Vec<String>>,
    provider_id: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    let before = GatewayStore::default().load().unwrap_or_default();
    let outcome = cancellable_login(async move {
        let relay = codex_plus_core::gateway::accounts::copilot_finish(&code).await?;
        add_account_provider(
            relay,
            "copilot",
            "login",
            skip_agents.as_deref(),
            provider_id.as_deref(),
            relogin,
        )
    })
    .await;
    login_response(outcome, &before).await
}

/// 在网关里登录 SuperGrok：浏览器登录后加进网关池。与 Grok CLI 自己的登录互不影响。
#[tauri::command]
pub async fn login_gateway_grok(
    relogin: Option<bool>,
    skip_agents: Option<Vec<String>>,
    provider_id: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    let before = GatewayStore::default().load().unwrap_or_default();
    use codex_plus_core::gateway::accounts;
    clear_login_url();
    let outcome = cancellable_login(async move {
        let tokens = accounts::grok_login(open_in_browser).await?;
        // 登录时还没有供应商（也就没有它的代理设置），走系统代理。
        let models = accounts::grok_models(&tokens.access_token, None).await;
        add_account_provider(
            accounts::grok_relay(&tokens, &models),
            "grok",
            "email",
            skip_agents.as_deref(),
            provider_id.as_deref(),
            relogin,
        )
    })
    .await;
    login_response(outcome, &before).await
}

/// 在网关里登录 ChatGPT API（OpenAI 的「用 ChatGPT 登录」）：套餐额度直接用在 api.openai.com 上，
/// Agent 的指令原样保留。与 ChatGPT（Codex 订阅）是两种独立的登录。
#[tauri::command]
pub async fn login_gateway_chatgpt_api(
    relogin: Option<bool>,
    skip_agents: Option<Vec<String>>,
    provider_id: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    let before = GatewayStore::default().load().unwrap_or_default();
    use codex_plus_core::gateway::accounts;
    clear_login_url();
    let outcome = cancellable_login(async move {
        let state_dir = codex_plus_core::paths::default_app_state_dir();
        let account = accounts::chatgpt_api_login(&state_dir, open_in_browser).await?;
        let models = accounts::chatgpt_api_models(
            &account.access_token,
            &codex_plus_core::codex_home::default_codex_home_dir(),
            None,
        )
        .await;
        add_account_provider(
            accounts::chatgpt_api_relay(&account, &models),
            "chatgpt-api",
            "subject",
            skip_agents.as_deref(),
            provider_id.as_deref(),
            relogin,
        )
    })
    .await;
    login_response(outcome, &before).await
}

/// 私有接口订阅（Cursor、Kiro 等）登录第一步：按选的方式开始登录。要打开的网址在这里打开，
/// 设备码、说明和完成登录要用的状态返回给界面，界面接着调 [`finish_gateway_subscription_login`]。
#[derive(Debug, Serialize)]
pub struct SubscriptionLoginStartPayload {
    pub start: Option<codex_plus_core::gateway::subscriptions::LoginStart>,
}

#[tauri::command]
pub async fn start_gateway_subscription_login(
    kind: String,
    method: codex_plus_core::gateway::subscriptions::LoginMethod,
    input: Option<String>,
) -> CommandResult<SubscriptionLoginStartPayload> {
    use codex_plus_core::gateway::subscriptions;
    let Some(item) = subscriptions::get(&kind) else {
        return failed(
            &format!("不认识的订阅 {kind}"),
            SubscriptionLoginStartPayload { start: None },
        );
    };
    // 导入本地凭据 / 粘贴凭据这类方式没有要打开的网址：先清掉上一次登录记住的地址，
    // 否则等待条上的「复制登录链接」会拿到旧链接。
    clear_login_url();
    let result = async {
        let http = codex_plus_core::http_client::proxied_client("")?;
        item.begin_login(&http, method, input.as_deref().unwrap_or_default())
            .await
    }
    .await;
    match result {
        Ok(start) => {
            if let Some(url) = &start.open_url {
                open_in_browser(url);
            }
            let message = if start.message.is_empty() {
                "请在浏览器里完成登录。".to_string()
            } else {
                start.message.clone()
            };
            ok(&message, SubscriptionLoginStartPayload { start: Some(start) })
        }
        Err(error) => failed(
            &format!("登录失败：{error:#}"),
            SubscriptionLoginStartPayload { start: None },
        ),
    }
}

/// 私有接口订阅登录第二步：等用户完成登录（或校验粘贴 / 导入的凭据），读模型，加进网关池。
/// 同一个账号已在池里时只换凭据。
#[tauri::command]
pub async fn finish_gateway_subscription_login(
    relogin: Option<bool>,
    kind: String,
    start: codex_plus_core::gateway::subscriptions::LoginStart,
    skip_agents: Option<Vec<String>>,
    provider_id: Option<String>,
) -> CommandResult<Option<GatewayPayload>> {
    let before = GatewayStore::default().load().unwrap_or_default();
    use codex_plus_core::gateway::subscriptions;
    let outcome = cancellable_login(async move {
        let item = subscriptions::get(&kind)
            .ok_or_else(|| anyhow::anyhow!("不认识的订阅 {kind}"))?;
        let http = codex_plus_core::http_client::proxied_client("")?;
        let done = item.finish_login(&http, &start).await?;
        let models = item
            .models(&http, &done.credentials)
            .await
            .unwrap_or_default();
        add_account_provider(
            subscriptions::relay_for(item, &done, &models),
            &format!("{}{}", subscriptions::KIND_PREFIX, item.id()),
            "account",
            skip_agents.as_deref(),
            provider_id.as_deref(),
            relogin,
        )
    })
    .await;
    login_response(outcome, &before).await
}

/// 清掉某个供应商的 Key 冷却与熔断状态。
#[tauri::command]
pub fn reset_gateway_key_health(relay_id: String) -> CommandResult<Option<GatewayPayload>> {
    key_pool::reset(&relay_id);
    ok("已重置该供应商的 Key 状态。", current_payload())
}

/// 清掉全部供应商的内存态 Key 状态（含手动临时停用、冷却、异常停用与熔断）。
#[tauri::command]
pub fn reset_all_gateway_key_health() -> CommandResult<Option<GatewayPayload>> {
    key_pool::reset_all();
    ok("已恢复全部 Key 状态。", current_payload())
}

/// 手动临时停用或重新启用供应商下的单个 API Key（仅存内存，重启后自动恢复）。
#[tauri::command]
pub fn set_gateway_key_temporarily_disabled(
    relay_id: String,
    key_id: String,
    disabled: bool,
) -> CommandResult<Option<GatewayPayload>> {
    if let Err(error) =
        GatewayStore::default().set_key_temporarily_disabled(&relay_id, &key_id, disabled)
    {
        return failed(&format!("{error:#}"), current_payload());
    }
    let message = if disabled {
        "已临时停用该 Key（重启后自动恢复）。"
    } else {
        "已重新启用该 Key。"
    };
    ok(message, current_payload())
}

/// 管理器启动（Tauri setup）时调用：[`start_from_saved_state`] 放到后台线程跑，不阻塞窗口出现。
///
/// Codex 在 WSL 里运行时，重写配置要先查 WSL 虚拟网卡（PowerShell，最多 8 秒）再等监听绑定
/// （最多 10 秒），开机自启时同步跑会让窗口晚出现十几秒（#2773 后续）。
pub fn start_from_saved_state_in_background() {
    let spawned = std::thread::Builder::new()
        .name("codex-plus-gateway-startup".to_string())
        .spawn(|| crate::commands::with_relay_switch_lock(start_from_saved_state_inner));
    if let Err(error) = spawned {
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "gateway.startup_thread_failed",
            serde_json::json!({ "message": error.to_string() }),
        );
        // 起不了线程时退回同步执行：宁可启动慢，也不能让走网关的 Agent 没有 helper。
        crate::commands::with_relay_switch_lock(start_from_saved_state_inner);
    }
}

/// 在调用方已经持有 live 配置锁时执行启动恢复。
pub(crate) fn start_from_saved_state_without_lock() {
    start_from_saved_state_inner();
}

fn start_from_saved_state_inner() {
    // Codex 在 WSL 里运行时（仅 Windows）定期核对网关的 WSL 网卡地址：WSL 往往比 Codex++ 晚启动（#2773）。
    codex_plus_core::wsl_network::start_codex_gateway_wsl_watch();
    // 「工作位置：WSL」配置同步（#3235，仅 Windows、默认关闭）：开着时把 Windows 侧配置的变化带到 WSL 侧。
    codex_plus_core::wsl_sync::start_codex_wsl_sync_watch();
    // 局域网共享（#4011）：上次开着就恢复监听，默认关闭时什么都不做。
    codex_plus_core::gateway::lan_share::sync();
    let Ok(gateway) = GatewayStore::default().load() else {
        return;
    };
    if !gateway.any_enabled() {
        return;
    }
    let Some(port) = sync_resident_helper() else {
        return;
    };
    let ctx = ApplyContext::default_paths(port);
    // 启动默认不改写 Agent 配置：仅在上次退出/更新前实际还原过直连时接回，其余情况只在端口变化时更新。
    let result = if gateway.restored_at_exit {
        apply::reapply_enabled_after_restore(&ctx)
    } else {
        apply::reapply_if_port_changed(&ctx)
    }
    .and_then(|count| apply::sync_codex_identity(&ctx).map(|_| count));
    if let Err(error) = result {
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "gateway.startup_reapply_failed",
            serde_json::json!({ "message": format!("{error:#}") }),
        );
    }
}

/// 管理器退出时：用户要求的话（默认关）把走网关的 Agent 恢复成直连。
pub fn restore_for_exit() {
    let settings = SettingsStore::default().load().unwrap_or_default();
    if let Err(error) = apply::restore_all_for_exit(&context(), &settings, false) {
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "gateway.exit_restore_failed",
            serde_json::json!({ "message": format!("{error:#}") }),
        );
    }
}

/// 安装更新前：不管「退出时恢复直连」开没开，都把走网关的 Agent 恢复成直连。
/// 配置读取或还原失败会中止安装。安装器未能启动时，调用方用返回值撤销本次切换。
pub fn restore_for_update() -> anyhow::Result<apply::UpdateRestore> {
    let result = apply::restore_for_update(&context()).context("更新前恢复 Agent 直连失败");
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "gateway.update_restore",
        serde_json::json!({
            "ok": result.is_ok(),
            "message": result.as_ref().err().map(|error| format!("{error:#}")),
        }),
    );
    result
}

/// 卸载前（卸载器带 `--codex-plus-uninstall-cleanup` 调用）：同安装更新前，不管开关都把走网关的
/// Agent 恢复成直连。卸载后网关不在了，不还原的话 Codex / Claude Code / Grok 会一直连一个没人监听的
/// 本机地址。将读取和写入错误一并交给卸载入口决定是否继续。
pub fn restore_for_uninstall() -> anyhow::Result<()> {
    let result = restore_for_uninstall_in(&context());
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "uninstall.gateway_restore",
        serde_json::json!({
            "ok": result.is_ok(),
            "message": result.as_ref().err().map(|error| format!("{error:#}")),
        }),
    );
    result
}

fn restore_for_uninstall_in(ctx: &ApplyContext) -> anyhow::Result<()> {
    if !ctx.gateway.load().context("卸载前读取本地服务配置失败")?.any_enabled() {
        return Ok(());
    }
    let settings = ctx.settings.load().context("卸载前读取直连设置失败")?;
    apply::restore_all_for_exit(ctx, &settings, true)
}

#[test]
fn uninstall_restore_reports_broken_gateway_and_settings() {
    use codex_plus_core::gateway::restore::{FileStash, save_stash};

    let root = tempfile::tempdir().unwrap();
    let settings_path = root.path().join("settings.json");
    let ctx = ApplyContext {
        gateway: GatewayStore::at(root.path().join("gateway.json")),
        settings: SettingsStore::new(settings_path.clone()),
        grok_home: root.path().join("grok"),
        backup_root: root.path().join("backups"),
        ..ApplyContext::default_paths(57471)
    };
    restore_for_uninstall_in(&ctx).unwrap();
    let mut gateway = ctx.gateway.load().unwrap();
    gateway.bindings.entry("grok".to_string()).or_default().enabled = true;
    ctx.gateway.save(&gateway).unwrap();

    // 缺少接入前的配置时必须报告失败。补齐后，用户手动执行与包移除钩子可先后运行。
    let live = ctx.grok_home.join("config.toml");
    std::fs::create_dir_all(&ctx.grok_home).unwrap();
    std::fs::write(&live, "[model.demo]\nbase_url = \"http://127.0.0.1:57471/gw/grok/v1\"\n").unwrap();
    assert!(restore_for_uninstall_in(&ctx).unwrap_err().to_string().contains("grok"));
    let direct = "[model.demo]\nbase_url = \"https://api.example.test/v1\"\n";
    save_stash(
        &ctx.backup_root.join("grok-before-gateway.json"),
        &FileStash::new(Some(direct.to_string())),
    ).unwrap();
    for _ in 0..2 {
        restore_for_uninstall_in(&ctx).unwrap();
        assert_eq!(std::fs::read_to_string(&live).unwrap(), direct);
    }

    std::fs::write(settings_path, "{").unwrap();
    assert!(restore_for_uninstall_in(&ctx).is_err());
    std::fs::write(&ctx.gateway.path, "{").unwrap();
    let error = restore_for_uninstall_in(&ctx).unwrap_err();
    assert!(error.to_string().contains("本地服务配置"));
}

#[cfg(test)]
mod disconnect_preview_tests {
    use super::*;

    fn grant(expires_at: Instant) -> DisconnectPreviewGrant {
        DisconnectPreviewGrant {
            agent: "claude".to_string(),
            fingerprint: "state-fingerprint".to_string(),
            expires_at,
            full_switch: false,
        }
    }

    #[test]
    fn preview_grants_are_one_time_and_agent_scoped() {
        let now = Instant::now();
        let mut grants = HashMap::from([(
            "preview".to_string(),
            grant(now + Duration::from_secs(300)),
        )]);
        assert!(
            take_disconnect_preview(&mut grants, &ToolId::Codex, Some("preview"), now).is_err()
        );
        assert!(grants.is_empty());
        grants.insert("preview".to_string(), grant(now + Duration::from_secs(300)));
        assert_eq!(
            take_disconnect_preview(&mut grants, &ToolId::Claude, Some("preview"), now)
                .unwrap()
                .fingerprint,
            "state-fingerprint"
        );
        assert!(
            take_disconnect_preview(&mut grants, &ToolId::Claude, Some("preview"), now).is_err()
        );
    }

    #[test]
    fn expired_and_missing_previews_are_rejected() {
        let now = Instant::now();
        let mut grants = HashMap::from([("expired".to_string(), grant(now))]);
        assert!(
            take_disconnect_preview(&mut grants, &ToolId::Claude, Some("expired"), now).is_err()
        );
        assert!(take_disconnect_preview(&mut grants, &ToolId::Claude, None, now).is_err());
        assert!(take_disconnect_preview(&mut grants, &ToolId::Claude, Some(" "), now).is_err());
    }

    #[test]
    fn preview_payload_has_an_explicit_preview_field() {
        let result = ok(
            "preview",
            GatewayDisconnectPreviewPayload { preview: None },
        );
        let value = serde_json::to_value(result).unwrap();
        assert_eq!(value["status"], "ok");
        assert_eq!(value["preview"], serde_json::Value::Null);
        assert!(value.get("preview").is_some());
    }
}

/// Codex 页面「供应商」页的网关命令分发（core `provider_page::route_gateway` 已做白名单与脱敏）。
///
/// 参数名与前端 `invoke` 一致（camelCase）。直接调用上面的命令函数，所以生效（`refresh_agents`）、
/// 价格填充、额度预取、断开预览 token、`notify_settings_changed` 都与管理器自己的界面完全相同。
/// 调用方在阻塞线程里（bridge 路由用 `spawn_blocking`），异步命令用 `block_on` 等结果。
pub fn provider_page_gateway_call(command: &str, args: serde_json::Value) -> serde_json::Value {
    fn arg<T: serde::de::DeserializeOwned>(args: &serde_json::Value, key: &str) -> Result<T, String> {
        serde_json::from_value(args.get(key).cloned().unwrap_or(serde_json::Value::Null))
            .map_err(|error| format!("参数 {key} 不正确：{error}"))
    }
    fn to_value<T: Serialize>(result: CommandResult<T>) -> serde_json::Value {
        serde_json::to_value(result).unwrap_or_else(|error| {
            serde_json::json!({ "status": "failed", "message": format!("返回结果无法序列化：{error}") })
        })
    }
    let run = || -> Result<serde_json::Value, String> {
        Ok(match command {
            "load_gateway" => to_value(tauri::async_runtime::block_on(load_gateway_impl(None))),
            "probe_provider_row_billing" => {
                let id: String = arg(&args, "id")?;
                let direct: bool = arg(&args, "direct")?;
                let mut value = if direct {
                    let profile = SettingsStore::default().load().ok()
                        .and_then(|settings| settings.relay_profiles.into_iter().find(|profile| profile.id == id))
                        .ok_or_else(|| "供应商不存在".to_string())?;
                    to_value(tauri::async_runtime::block_on(crate::commands::probe_relay_billing(profile)))
                } else {
                    to_value(tauri::async_runtime::block_on(probe_gateway_provider_billing(id)))
                };
                if let Some(fields) = value.as_object_mut() {
                    fields.retain(|key, _| matches!(key.as_str(), "status" | "platform" | "rate" | "usage" | "outcome"));
                }
                value
            }
            "load_gateway_balances" => {
                let mut value = to_value(tauri::async_runtime::block_on(load_gateway_balances()));
                if let Some(balances) = value.get_mut("balances").and_then(serde_json::Value::as_array_mut) {
                    for balance in balances {
                        if let Some(fields) = balance.as_object_mut() {
                            fields.retain(|key, _| matches!(key.as_str(), "providerId" | "amount" | "currency" | "balanceRevision"));
                        }
                    }
                }
                value
            }
            "refresh_gateway_reset_credits" => {
                let value = to_value(tauri::async_runtime::block_on(
                    refresh_gateway_reset_credits(arg(&args, "id")?),
                ));
                serde_json::json!({ "status": value["status"] })
            }
            "create_gateway_provider" => to_value(create_gateway_provider_blocking(
                arg(&args, "input")?,
                arg::<Option<String>>(&args, "source")?.unwrap_or_else(|| "custom".to_string()),
                arg(&args, "skipAgents")?,
                arg(&args, "owner")?,
            )),
            "update_gateway_provider" => to_value(update_gateway_provider_blocking(
                arg(&args, "id")?, arg(&args, "input")?, arg(&args, "original")?,
            )),
            "save_gateway_provider_windows" => to_value(save_gateway_provider_windows_blocking(
                arg(&args, "id")?,
                apply::ProviderWindowEdit {
                    windows: Some(arg(&args, "windows")?),
                    fallback: arg(&args, "fallback")?,
                    auto_compact: arg(&args, "autoCompact")?,
                    max_output_tokens: arg(&args, "maxOutputTokens")?,
                    original: arg(&args, "original")?,
                    synced: arg::<Option<_>>(&args, "synced")?.unwrap_or_default(),
                },
            )),
            "delete_gateway_provider" => to_value(delete_gateway_provider(arg(&args, "id")?)),
            "set_gateway_provider_enabled" => {
                to_value(set_gateway_provider_enabled(arg(&args, "id")?, arg(&args, "enabled")?))
            }
            "reset_gateway_key_health" => {
                to_value(reset_gateway_key_health(arg(&args, "relayId")?))
            }
            "reset_all_gateway_key_health" => to_value(reset_all_gateway_key_health()),
            "set_gateway_key_temporarily_disabled" => to_value(set_gateway_key_temporarily_disabled(
                arg(&args, "relayId")?,
                arg(&args, "keyId")?,
                arg(&args, "disabled")?,
            )),
            "reorder_gateway_providers" => to_value(reorder_gateway_providers(arg(&args, "ids")?)),
            "add_gateway_provider_key" => to_value(add_gateway_provider_key(arg(&args, "id")?, arg(&args, "key")?)),
            "replace_gateway_provider_key" => to_value(replace_gateway_provider_key(
                arg(&args, "id")?,
                arg(&args, "keyId")?,
                arg(&args, "key")?,
            )),
            "delete_gateway_provider_key" => {
                to_value(delete_gateway_provider_key(arg(&args, "id")?, arg(&args, "keyId")?))
            }
            "set_gateway_provider_rotation" => to_value(set_gateway_provider_rotation(
                arg(&args, "id")?,
                arg(&args, "rotation")?,
            )),
            "set_gateway_credential_settings" => to_value(set_gateway_credential_settings(
                arg(&args, "id")?,
                arg(&args, "credentialId")?,
                arg(&args, "settings")?,
            )),
            "remove_gateway_provider_account" => to_value(remove_gateway_provider_account(
                arg(&args, "id")?,
                arg(&args, "credentialId")?,
                arg(&args, "revision")?,
            )),
            "login_gateway_chatgpt" => to_value(tauri::async_runtime::block_on(login_gateway_chatgpt(
                None,
                arg(&args, "providerId")?,
                arg(&args, "relogin")?,
            ))),
            "login_gateway_chatgpt_api" => to_value(tauri::async_runtime::block_on(
                login_gateway_chatgpt_api(arg(&args, "relogin")?, None, arg(&args, "providerId")?),
            )),
            "login_gateway_grok" => to_value(tauri::async_runtime::block_on(login_gateway_grok(
                arg(&args, "relogin")?,
                None,
                arg(&args, "providerId")?,
            ))),
            "cancel_gateway_login" => to_value(cancel_gateway_login()),
            "test_gateway_provider" => to_value(tauri::async_runtime::block_on(test_gateway_provider(
                arg(&args, "id")?,
                arg(&args, "model")?,
                arg(&args, "keyId")?,
                arg(&args, "accountId")?,
                arg(&args, "audio")?,
                None, // 远程与拓展调用仍为只读探测。
            ))),
            "cancel_gateway_provider_test" => to_value(cancel_gateway_provider_test()),
            "fetch_provider_models" => to_value(tauri::async_runtime::block_on(crate::provider_lookup_commands::fetch_provider_models(
                arg(&args, "baseUrl")?,
                arg(&args, "protocol")?,
                arg::<Option<String>>(&args, "apiKey")?.unwrap_or_default(),
                arg(&args, "providerId")?,
                None,
                arg(&args, "customHeaders")?,
            ))),
            "save_gateway_binding" => to_value(save_gateway_binding(
                arg(&args, "agent")?,
                arg(&args, "binding")?,
                arg(&args, "reconnect")?,
            )),
            "preview_gateway_disconnect" => to_value(tauri::async_runtime::block_on(preview_gateway_disconnect(arg(&args, "agent")?))),
            "disable_gateway_binding" => {
                to_value(disable_gateway_binding(arg(&args, "agent")?, arg(&args, "previewToken")?))
            }
            "disable_gateway_binding_full_switch" => to_value(disable_gateway_binding_full_switch(
                arg(&args, "agent")?,
                arg(&args, "previewToken")?,
            )),
            "set_gateway_pool_member" => to_value(set_gateway_pool_member(
                arg(&args, "agents")?,
                arg(&args, "id")?,
                arg(&args, "used")?,
            )),
            "get_native_auth_state" => to_value(get_native_auth_state()),
            "set_codex_login_identity" => to_value(set_codex_login_identity(
                arg(&args, "kind")?,
                arg(&args, "accountRef")?,
                arg(&args, "accountRevision")?,
            )),
            other => return Err(format!("不支持的网关命令 {other}")),
        })
    };
    run().unwrap_or_else(|message| serde_json::json!({ "status": "failed", "message": message }))
}

#[tauri::command]
pub async fn load_gateway_quota_history(
    id: String,
) -> Result<Vec<codex_plus_core::gateway::quota_history::QuotaObservation>, String> {
    let result = tauri::async_runtime::spawn_blocking(move || {
        let gateway = GatewayStore::default().load()?;
        let provider = gateway
            .provider(&id)
            .ok_or_else(|| anyhow::anyhow!("missing provider"))?;
        codex_plus_core::gateway::quota_history::for_relay(&provider.relay)
    })
    .await;
    match result {
        Ok(Ok(points)) => Ok(points),
        _ => Err("quota_history_unavailable".to_string()),
    }
}

#[tauri::command]
pub async fn load_gateway_quota_value(
    id: String,
) -> Result<codex_plus_core::gateway::quota_value::QuotaValueSummary, String> {
    let result = tauri::async_runtime::spawn_blocking(move || {
        let gateway = GatewayStore::default().load()?;
        let provider = gateway
            .provider(&id)
            .ok_or_else(|| anyhow::anyhow!("missing provider"))?;
        codex_plus_core::gateway::quota_value::compute_for_provider(provider)
    })
    .await;
    match result {
        Ok(Ok(summary)) => Ok(summary),
        _ => Err("quota_value_unavailable".to_string()),
    }
}
