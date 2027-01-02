use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use fs2::FileExt;
use sha2::{Digest, Sha256};
use serde::Deserialize;
use serde_json::{Map, Value};
use toml_edit::{DocumentMut, Item};

use crate::session_retention::{
    SessionRetentionPolicy, disable_enabled_policies_on_rule_change, remove_orphaned_rule_policies,
    session_source_rules_match_digest, validate_session_retention_policies,
};
use crate::session_sources::{SessionSourceRule, validate_session_source_rules};
use crate::tools::{ToolConfig, ToolId};

mod location;
pub(crate) use location::ensure_distinct_files;

type SettingsChangeListener = Box<dyn Fn() + Send + Sync>;

/// 管理器之外（Codex 设置页经桥接 `/settings/set`）写入设置后的通知钩子。
/// core 不依赖 Tauri：管理器启动时注册监听，再转成界面事件让主窗口重新读取。
/// 管理器自己的保存不走这里，免得刷新冲掉它尚未保存的编辑。
static EXTERNAL_SETTINGS_CHANGE_LISTENER: std::sync::Mutex<Option<SettingsChangeListener>> =
    std::sync::Mutex::new(None);

pub fn set_external_settings_change_listener(listener: impl Fn() + Send + Sync + 'static) {
    if let Ok(mut slot) = EXTERNAL_SETTINGS_CHANGE_LISTENER.lock() {
        *slot = Some(Box::new(listener));
    }
}

pub fn notify_external_settings_change() {
    if let Ok(slot) = EXTERNAL_SETTINGS_CHANGE_LISTENER.lock() {
        if let Some(listener) = slot.as_ref() {
            listener();
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

/// Claude Desktop 完整功能模式的设置：类型定义在 claude-local（与 ClaudeMom 共用），这里只是重新导出。
pub use claude_local::ClaudeLocalSettings;

/// 沿用 imageCompress 的布尔格式，只有智能历史压缩写入字符串。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ImageCompression {
    #[serde(rename = "history")]
    History,
    #[serde(untagged)]
    Standard(bool),
}

impl Default for ImageCompression {
    fn default() -> Self {
        Self::Standard(false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayProfile {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing)]
    pub model: String,
    #[serde(default = "default_relay_base_url", skip_serializing)]
    pub base_url: String,
    #[serde(rename = "upstreamBaseUrl", default)]
    pub upstream_base_url: String,
    #[serde(
        default,
        skip_serializing,
        deserialize_with = "deserialize_profile_api_key"
    )]
    pub api_key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub api_keys: Vec<RelayApiKey>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub active_api_key_id: String,
    #[serde(default)]
    pub protocol: RelayProtocol,
    #[serde(rename = "relayMode", default)]
    pub relay_mode: RelayMode,
    #[serde(rename = "officialMixApiKey", default)]
    pub official_mix_api_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inactive_mixed_api: Option<InactiveMixedApi>,
    /// 供应商引用的网关/账号凭证；留空时沿用供应商自己的 auth 快照。
    #[serde(rename = "officialAccountRef", default, skip_serializing_if = "String::is_empty")]
    pub official_account_ref: String,
    #[serde(rename = "noAuth", default)]
    pub no_auth: bool,
    #[serde(rename = "hideOfficialUsageAlert", default)]
    pub hide_official_usage_alert: bool,
    #[serde(rename = "testModel", default)]
    pub test_model: String,
    #[serde(rename = "configContents", default)]
    pub config_contents: String,
    #[serde(rename = "authContents", default)]
    pub auth_contents: String,
    #[serde(rename = "useCommonConfig", default = "default_true")]
    pub use_common_config: bool,
    #[serde(rename = "contextWindow", default)]
    pub context_window: String,
    #[serde(rename = "autoCompactLimit", default)]
    pub auto_compact_limit: String,
    #[serde(rename = "modelInsertMode", default)]
    pub model_insert_mode: RelayModelInsertMode,
    #[serde(rename = "modelList", default)]
    pub model_list: String,
    #[serde(
        rename = "modelWindows",
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "deserialize_json_text"
    )]
    pub model_windows: String,
    /// 每模型自动压缩百分比（JSON map: slug -> 百分比字符串，如 "90" 或 "90%"）。
    /// 为空时保持 Codex 原有的默认自动压缩行为，不向 catalog 写入覆盖值。
    #[serde(
        rename = "modelAutoCompact",
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "deserialize_json_text"
    )]
    pub model_auto_compact: String,
    /// 每模型元数据覆盖（JSON map: slug -> 字段覆盖）。
    #[serde(
        rename = "modelMetadata",
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "deserialize_json_text"
    )]
    pub model_metadata: String,
    #[serde(
        rename = "modelVlm",
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "deserialize_json_text"
    )]
    pub model_vlm: String,
    #[serde(
        rename = "vlmApiKey",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub vlm_api_key: String,
    #[serde(rename = "vlmModel", default)]
    pub vlm_model: String,
    #[serde(rename = "vlmBaseUrl", default)]
    pub vlm_base_url: String,
    /// 复用已配置供应商 ID 作为 VLM 上游（支持共享供应商与直连供应商，留空表示自定义连接）。
    #[serde(
        rename = "vlmProviderId",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub vlm_provider_id: String,
    /// VLM 辅助请求协议：`""` / `"auto"` / `"chatCompletions"` / `"anthropicMessages"` / `"responses"`。
    #[serde(
        rename = "vlmProtocol",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub vlm_protocol: String,
    /// VLM 图片编码方式：`""` / `"auto"` / `"dataUrl"` / `"base64"` / `"httpUrl"`。
    #[serde(
        rename = "vlmImageEncoding",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub vlm_image_encoding: String,
    /// 图片压缩策略，默认关闭。
    #[serde(rename = "imageCompress", default)]
    pub image_compress: ImageCompression,
    /// 上游 Zstd 请求体压缩开关（#3578）：开启后，发往上游的 HTTP JSON 请求体先用 Zstd（Level 3）无损压缩
    /// 并附带 `Content-Encoding: zstd`。默认关闭，为 false 时不写出以保持既有导出兼容。
    #[serde(
        rename = "zstdRequestCompression",
        default,
        skip_serializing_if = "is_false"
    )]
    pub zstd_request_compression: bool,
    /// 供应商专属压缩模型（#3575）：空串沿用本地服务全局压缩模型；`"self"` / `"off"` 表示强制跟随当前主模型；
    /// 填具体模型名（可带 `<供应商 id>/` 前缀）则优先用该模型承接本供应商的上下文压缩请求。
    #[serde(
        rename = "compactionModel",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub compaction_model: String,
    #[serde(
        rename = "userAgent",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub user_agent: String,
    #[serde(rename = "sub2apiEnabled", default)]
    pub sub2api_enabled: bool,
    #[serde(
        rename = "sub2apiMultiplier",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub sub2api_multiplier: String,
    #[serde(rename = "modelRoutes", default, skip_serializing_if = "Vec::is_empty")]
    pub model_routes: Vec<RelayModelRoute>,
    /// 自定义上游请求头（有序列表，保住用户写的顺序）。
    /// 传输头（Host / Content-Length 等）与跳头由协议层掌控，写入前会被校验拦下。
    #[serde(
        rename = "customHeaders",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub custom_headers: Vec<RelayHeaderKeyValue>,
    // 上游审查要求：导出 round-trip 不改变既有 provider；为 false 时不写出该字段。
    #[serde(
        rename = "standardOpenaiProtocol",
        default,
        skip_serializing_if = "is_false"
    )]
    pub standard_openai_protocol: bool,
    #[serde(
        rename = "webSearchHistoryCompat",
        default,
        skip_serializing_if = "is_false"
    )]
    pub web_search_history_compat: bool,
    #[serde(
        rename = "localCompactionPromptAtEnd",
        default,
        skip_serializing_if = "is_false"
    )]
    pub local_compaction_prompt_at_end: bool,
    /// 仅本次转发有效：v2 远程压缩不让上游签发原生加密压缩项，改由 Codex++ 合成明文摘要，
    /// 供另一家的主模型继续读（#3965）。不写入配置。
    #[serde(skip)]
    pub text_compaction: bool,
    /// 只保留用户指定外部目录中的 Lite 声明，不为未知模型猜测能力。
    #[serde(default, skip_serializing_if = "is_false")]
    pub trust_upstream_catalog_lite: bool,
    /// 明确选择严格 Responses 历史契约；默认不改写历史。
    #[serde(default, skip_serializing_if = "is_false")]
    pub strict_responses_reasoning: bool,
    /// 转发前从请求的 tools 里移除托管生图工具（`image_generation`）及指向它的 tool_choice。
    /// Codex App 会固定带上这个工具，不支持生图的第三方 Responses 上游会整条请求报 403（#228）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub strip_image_generation_tool: bool,
    /// 转发前移除 Responses `input_image.detail`。部分 Responses 上游不认这个
    /// OpenAI 扩展字段，只会返回泛化的 invalid_request（#2870）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub strip_responses_image_detail: bool,
    /// 转发前移除 Responses 顶层 `include` 里的 `output.encrypted_content`。
    /// 部分严格上游只接受 `reasoning.encrypted_content`，带上该项会整单 400。
    /// 默认关闭；Kimi 等已知上游仍由自动识别处理。
    #[serde(default, skip_serializing_if = "is_false")]
    pub strip_responses_output_encrypted_content: bool,
    /// 不向该上游发送 `tool_search` 托管工具：部分第三方 Responses 上游不认识
    /// 它，供应商测试能过但实际聊天整单 400（#2868 / #2871）。Kimi 官方自动处理。
    #[serde(default, skip_serializing_if = "is_false")]
    pub disable_tool_search: bool,
    /// 纯 API 下让 Codex 注册原生生图工具（`image_gen`），生图请求经本地代理发给本供应商的
    /// `/images/generations`、`/images/edits`（#1433）。默认关闭。
    #[serde(default, skip_serializing_if = "is_false")]
    pub pure_api_image_generation: bool,
    /// Codex「替我审批」固定请求 `codex-auto-review`，第三方上游通常不认识这个模型；
    /// 填写后协议代理把它改写成这里的模型（#1446）。留空则原样转发。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub auto_review_model: String,
    /// Multi-Agent 子代理协议版本（#2683）：`"v1"` / `"v2"` 为显式选择，空串为 Auto
    /// （沿用现有自动行为：Responses Lite 场景写 v2，其余沿用模板原值或不写）。
    /// 优先级：每模型 modelMetadata 的 multi_agent_version > 本字段 > Auto。
    /// 显式 v1 时会同步把 config.toml 的 `[features] multi_agent_v2` 压为 false，
    /// 防止闸门单向覆盖目录声明。聚合供应商不适用本字段（保持其钉 v1 的既有行为）。
    #[serde(rename = "multiAgent", default, skip_serializing_if = "String::is_empty")]
    pub multi_agent: String,
    /// Anthropic 上游的认证字段：`x-api-key`（默认，Anthropic 原生）或
    /// `authorization`（多数 Claude 系中转网关用 Bearer）。
    #[serde(
        rename = "anthropicAuthHeader",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub anthropic_auth_header: String,
    /// Anthropic 的 `max_tokens` 是必填项：Codex 请求没带上限时用这个值兜底。
    /// 一旦填了（非 0），它优先于请求自带的上限。
    #[serde(
        rename = "anthropicMaxTokens",
        default,
        skip_serializing_if = "is_zero_u64"
    )]
    pub anthropic_max_tokens: u64,
    /// 注入 Anthropic 提示缓存断点（`cache_control`），默认开启。
    #[serde(rename = "anthropicPromptCache", default = "default_true")]
    pub anthropic_prompt_cache: bool,
    /// 伪装 Claude Code 客户端：只在网关限制「仅 Claude Code 可用」时才需要。
    #[serde(
        rename = "anthropicImpersonateClaudeCode",
        default,
        skip_serializing_if = "is_false"
    )]
    pub anthropic_impersonate_claude_code: bool,
    /// 思考模式：空/`auto`（新代模型透传等级、旧代回落预算）、`adaptive`（强制透传）、
    /// `budget`（强制经典预算）、`off`（不发 thinking）。
    #[serde(
        rename = "anthropicThinkingMode",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub anthropic_thinking_mode: String,
    /// 网关供应商的独立代理（存在 gateway.json，载入时填上，不写进 settings.json）。
    /// 为 Some 时发请求只用它（空串＝不单独走代理），不按 id 去查直连模式的代理表：
    /// 网关与直连模式的供应商 id 各自独立，按 id 查会误用同名直连供应商的代理。
    #[serde(skip)]
    pub gateway_proxy: Option<String>,
    /// 网关供应商代理档案携带的运行时 NO_PROXY；不写入 settings.json。
    #[serde(skip)]
    pub gateway_proxy_no_proxy: Option<String>,
    /// 拓展和独立直连副本可能与共享供应商同名。凭据健康和限额按来源隔离，路由仍用原供应商 id。
    #[serde(skip)]
    pub gateway_key_scope: Option<String>,
    /// 同一家供应商登录的其余账号（网关轮着用它们的额度）。第一个账号仍是 `auth_contents` 本身，
    /// 只有一个账号时这里为空，和以前完全一样。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<RelayAccount>,
    /// 按模型覆盖上游协议（#3410）：同一供应商内混用 Chat Completions / Responses / Anthropic / Gemini，
    /// 键是上游模型名（不带 `[1M]` 窗口后缀，大小写不敏感）；未命中时回退供应商默认 `protocol`。
    #[serde(
        rename = "modelProtocols",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub model_protocols: BTreeMap<String, RelayProtocol>,
    /// 仅用于直连模式（不自动以引用同步进共享供应商池，避免与池中原条目重复或联动删除，#3377）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub direct_only: bool,
    /// 运行时标记：这份 relay 是 `accounts` 里哪个账号的视图（`auth_contents` 已换成它的）。
    /// 空串是第一个账号 / 供应商本身。只在内存里，不落盘。
    #[serde(skip)]
    pub account_id: String,
}

/// 供应商里的又一个登录账号，见 [`RelayProfile::accounts`]。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayAccount {
    pub id: String,
    /// 显示用的名字（套餐 · 邮箱 / 用户名），和单独登录时供应商的名字一样。
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub auth_contents: String,
}

/// 凭据引用里供应商 id 与账号 id 的分隔符：`<供应商 id>~<账号 id>`。也用在订阅的本地地址里，要 URL 安全。
pub const ACCOUNT_REF_SEPARATOR: char = '~';

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayApiKey {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub api_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayModelRoute {
    pub model: String,
    #[serde(rename = "targetRelayId")]
    pub target_relay_id: String,
    #[serde(
        rename = "targetModel",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub target_model: String,
}

/// 供应商自定义上游请求头。
///
/// 用有序 Vec 而不是 map：与 MCP 的 env / http_headers 一致，保住用户书写顺序，
/// 也让设置文件的 diff 稳定。
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayHeaderKeyValue {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AggregateRelayStrategy {
    #[default]
    Failover,
    ConversationRoundRobin,
    RequestRoundRobin,
    WeightedRoundRobin,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AggregateRelayMember {
    #[serde(rename = "relayId")]
    pub relay_id: String,
    #[serde(default = "default_aggregate_member_weight")]
    pub weight: u32,
}

/// 聚合供应商按模型名路由规则：model 匹配 pattern 时转发到指定成员
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AggregateRelayRoute {
    /// 模型匹配模式，如 "deepseek-*" / "gpt-*" / "*"；仅支持 * 通配符
    pub pattern: String,
    /// 目标聚合成员 relayId（必须是本聚合 members 之一）
    #[serde(rename = "relayId")]
    pub relay_id: String,
    /// 数字越大越优先，缺省 0；同 priority 按数组顺序（稳定优先）
    #[serde(default)]
    pub priority: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RelaySessionProvider {
    #[default]
    Custom,
    Openai,
}

impl RelaySessionProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Custom => "custom",
            Self::Openai => "openai",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AggregateRelayProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub session_provider: RelaySessionProvider,
    /// 将成员模型合并到 Codex 模型目录，并按模型 ID 固定绑定成员。
    #[serde(rename = "modelAggregationEnabled", default)]
    pub model_aggregation_enabled: bool,
    #[serde(default)]
    pub strategy: AggregateRelayStrategy,
    #[serde(default)]
    pub members: Vec<AggregateRelayMember>,
    #[serde(default)]
    pub routes: Vec<AggregateRelayRoute>,
    /// 默认供应商：解析不到成员的普通模型请求（旧会话/旧目录写下的模型名、
    /// 回合前自动压缩用的模型名等）交给该聚合成员按请求里的模型名转发。
    /// 空串表示未设置，此时保持原有的 400 报错行为。
    #[serde(default)]
    pub default_relay_id: String,
    /// 把默认成员的官方登录同步进 Codex（auth.json 的 `tokens` 段）。
    ///
    /// 聚合的请求都发往本地代理，默认切换只写一个代理 Key，于是 Codex 侧显示"未登录"，
    /// 官方成员的账号态与额度都不在 Codex 里体现。打开这个开关后，切换聚合时会把默认
    /// 成员的 ChatGPT 凭据一并写进 live auth.json（代理 Key 与其它字段保留），账号在
    /// Codex 里就是登录态。默认关：它会把某个账号的凭据写进 Codex 的凭据文件，
    /// 应当由用户显式选择。
    #[serde(rename = "syncDefaultMemberLogin", default)]
    pub sync_default_member_login: bool,
    /// 审批成员（#2703）：Codex「替我审批」固定请求 `codex-auto-review`，默认跟普通请求一样
    /// 交给默认成员 / 轮转选中的成员；默认成员是官方登录时就会消耗官方额度。
    /// 指定后，审批请求只发给这个成员，模型取它的「自动审批模型」（没填用它的默认模型）。
    /// 空串表示未设置，保持原有行为。
    #[serde(rename = "autoReviewRelayId", default, skip_serializing_if = "String::is_empty")]
    pub auto_review_relay_id: String,
    /// 记忆成员（#3539）：单独指定一个聚合成员处理 Codex 后台记忆提取与整合。
    /// 指定后由 Codex++ 写入 `[memories]` 的 `extract_model` / `consolidation_model`
    /// 并在本地代理中固定路由给该成员；不可用时直接报错，不静默回落给其他成员。
    #[serde(rename = "memoryRelayId", default, skip_serializing_if = "String::is_empty")]
    pub memory_relay_id: String,
    /// 记忆提取阶段（`[memories].extract_model`）在记忆成员上使用的上游模型；空串回落该成员默认模型。
    #[serde(rename = "memoryExtractModel", default, skip_serializing_if = "String::is_empty")]
    pub memory_extract_model: String,
    /// 记忆整合阶段（`[memories].consolidation_model`）在记忆成员上使用的上游模型；空串回落该成员默认模型。
    #[serde(rename = "memoryConsolidationModel", default, skip_serializing_if = "String::is_empty")]
    pub memory_consolidation_model: String,
    /// 命名成员（#3560）：单独指定一个聚合成员处理 Codex 的自动命名 / 重新命名请求。
    /// 只接管 Codex 自己发起的起名请求，普通对话照常路由；不可用时直接报错，不静默回落给其他成员。
    /// 空串表示未设置，保持原有行为。
    #[serde(rename = "titleRelayId", default, skip_serializing_if = "String::is_empty")]
    pub title_relay_id: String,
    /// 命名请求在命名成员上使用的上游模型；空串回落该成员默认模型。
    #[serde(rename = "titleModel", default, skip_serializing_if = "String::is_empty")]
    pub title_model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InactiveMixedApi {
    pub config_contents: String,
    pub upstream_base_url: String,
    #[serde(default)]
    pub model_routes: Vec<RelayModelRoute>,
}

impl Default for RelayProfile {
    fn default() -> Self {
        Self {
            id: "default".to_string(),
            name: "默认中转".to_string(),
            model: String::new(),
            base_url: default_relay_base_url(),
            upstream_base_url: String::new(),
            api_key: String::new(),
            api_keys: Vec::new(),
            active_api_key_id: String::new(),
            protocol: RelayProtocol::Responses,
            relay_mode: RelayMode::Official,
            official_mix_api_key: false,
            inactive_mixed_api: None,
            official_account_ref: String::new(),
            no_auth: false,
            hide_official_usage_alert: false,
            test_model: String::new(),
            config_contents: String::new(),
            auth_contents: String::new(),
            use_common_config: true,
            context_window: String::new(),
            auto_compact_limit: String::new(),
            model_insert_mode: RelayModelInsertMode::Patch,
            model_list: String::new(),
            model_windows: String::new(),
            model_auto_compact: String::new(),
            model_metadata: String::new(),
            model_vlm: String::new(),
            vlm_api_key: String::new(),
            vlm_model: String::new(),
            vlm_base_url: String::new(),
            vlm_provider_id: String::new(),
            vlm_protocol: String::new(),
            vlm_image_encoding: String::new(),
            image_compress: Default::default(),
            zstd_request_compression: false,
            compaction_model: String::new(),
            user_agent: String::new(),
            sub2api_enabled: false,
            sub2api_multiplier: String::new(),
            model_routes: Vec::new(),
            custom_headers: Vec::new(),
            standard_openai_protocol: false,
            web_search_history_compat: false,
            local_compaction_prompt_at_end: false,
            text_compaction: false,
            trust_upstream_catalog_lite: false,
            strict_responses_reasoning: false,
            strip_image_generation_tool: false,
            strip_responses_image_detail: false,
            strip_responses_output_encrypted_content: false,
            disable_tool_search: false,
            pure_api_image_generation: false,
            auto_review_model: String::new(),
            multi_agent: String::new(),
            anthropic_auth_header: String::new(),
            anthropic_max_tokens: 0,
            anthropic_prompt_cache: true,
            anthropic_impersonate_claude_code: false,
            anthropic_thinking_mode: String::new(),
            gateway_proxy: None,
            gateway_proxy_no_proxy: None,
            gateway_key_scope: None,
            accounts: Vec::new(),
            model_protocols: BTreeMap::new(),
            direct_only: false,
            account_id: String::new(),
        }
    }
}

/// GitHub Copilot 订阅下默认仅开放 `/responses` 端点的已知模型系列兜底规则（#3410、#3712）：
/// - GPT-6 及以上系列（`gpt-6`、`gpt-6-*`、`gpt-6.*`、`gpt-7*` 等）
/// - `grok-4.7` 及其变体（`grok-4.7-*`）
///
/// 实际优先使用同步自上游 `supported_endpoints` 或用户显式配置的 `model_protocols`。
pub(crate) fn is_copilot_responses_only_model(normalized: &str) -> bool {
    if let Some(rest) = normalized.strip_prefix("gpt-") {
        let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len > 0 {
            let tail = &rest[digits_len..];
            if (tail.is_empty() || tail.starts_with('.') || tail.starts_with('-'))
                && let Ok(major) = rest[..digits_len].parse::<u32>()
                && major >= 6
            {
                return true;
            }
        }
    }
    normalized == "grok-4.7" || normalized.starts_with("grok-4.7-")
}

impl RelayProfile {
    /// 按模型解析实际使用的上游协议（#3410、#3712）：
    /// 1. 优先命中 `model_protocols` 中的显式覆盖（含从 Copilot `supported_endpoints` 同步的结果，忽略 `[1M]` 等窗口后缀与大小写）；
    /// 2. 未显式配置时，Copilot 订阅下已知仅支持 `/responses` 的系列自动走 `RelayProtocol::Responses`；
    /// 3. 其余回退供应商级默认 `self.protocol`。
    pub fn protocol_for_model(&self, model: &str) -> RelayProtocol {
        let normalized = model
            .trim()
            .split('[')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !normalized.is_empty() {
            if let Some((_, proto)) = self.model_protocols.iter().find(|(key, _)| {
                key.trim()
                    .split('[')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case(&normalized)
            }) {
                return *proto;
            }
            // GitHub Copilot 订阅中 GPT-6+ 及 grok-4.7 系列仅开放 `/responses` 端点，走 `/chat/completions` 会报 unsupported_api_for_model。
            if crate::gateway::accounts::relay_account_kind(self).as_deref() == Some("copilot")
                && is_copilot_responses_only_model(&normalized)
            {
                return RelayProtocol::Responses;
            }
        }
        self.protocol
    }

    /// 凭据引用：供应商本身 / 第一个账号是 `id`，其余账号是 `id~账号 id`。
    pub fn credential_ref(&self) -> String {
        if self.account_id.is_empty() {
            self.id.clone()
        } else {
            format!("{}{ACCOUNT_REF_SEPARATOR}{}", self.id, self.account_id)
        }
    }

    /// 某个账号的视图：`auth_contents` 换成它的，`account_id` 标上。空 id 是供应商本身（第一个账号）。
    /// 视图里不带 `accounts`，免得被当成又一家多账号供应商展开。
    pub fn account_view(&self, account_id: &str) -> Option<RelayProfile> {
        let mut view = self.clone();
        view.accounts = Vec::new();
        if account_id.is_empty() {
            view.account_id = String::new();
            return Some(view);
        }
        let account = self.accounts.iter().find(|account| account.id == account_id)?;
        view.auth_contents = account.auth_contents.clone();
        view.account_id = account.id.clone();
        // 登录型账号的 token 在 `auth_contents` 里，`api_key` 在请求前由凭据现推，不能沿用第一个账号的。
        view.api_key = String::new();
        Some(view)
    }

    /// 全部账号的视图：第一个账号在前，其余按添加顺序。没有其余账号时只有自己。
    pub fn credential_views(&self) -> Vec<RelayProfile> {
        if !self.account_id.is_empty() || self.accounts.is_empty() {
            return vec![self.clone()];
        }
        std::iter::once(String::new())
            .chain(self.accounts.iter().map(|account| account.id.clone()))
            .filter_map(|id| self.account_view(&id))
            .collect()
    }

    /// 某个账号的登录凭据（空 id 是第一个账号）。
    pub fn account_auth(&self, account_id: &str) -> Option<&str> {
        if account_id.is_empty() {
            return Some(&self.auth_contents);
        }
        self.accounts
            .iter()
            .find(|account| account.id == account_id)
            .map(|account| account.auth_contents.as_str())
    }

    /// 改某个账号的登录凭据；找不到这个账号返回 false。
    pub fn set_account_auth(&mut self, account_id: &str, auth_contents: String) -> bool {
        if account_id.is_empty() {
            self.auth_contents = auth_contents;
            return true;
        }
        match self.accounts.iter_mut().find(|account| account.id == account_id) {
            Some(account) => {
                account.auth_contents = auth_contents;
                true
            }
            None => false,
        }
    }

    pub fn selected_api_key(&self) -> Option<&RelayApiKey> {
        self.api_keys.iter().find(|entry| entry.id == self.active_api_key_id)
            .or_else(|| self.api_keys.first())
    }

    pub fn uses_no_auth(&self) -> bool {
        self.relay_mode == RelayMode::PureApi && self.no_auth
    }

    /// 独立代理由本地转发层消费；纯官方 OAuth 不接管其网络请求。
    pub fn uses_independent_proxy(&self) -> bool {
        (self.relay_mode != RelayMode::Official || self.official_mix_api_key)
            && crate::relay_proxy::configured_proxy_for_profile(&self.id).is_some()
    }

    pub fn web_search_history_compat_enabled(&self) -> bool {
        self.web_search_history_compat
            && self.protocol == RelayProtocol::Responses
            && self.relay_mode != RelayMode::Aggregate
            && (self.relay_mode != RelayMode::Official || self.official_mix_api_key)
    }

    pub fn local_compaction_prompt_at_end_enabled(&self) -> bool {
        self.local_compaction_prompt_at_end
            && matches!(self.protocol, RelayProtocol::Responses | RelayProtocol::ChatCompletions)
            && self.relay_mode != RelayMode::Aggregate
            && (self.relay_mode != RelayMode::Official || self.official_mix_api_key)
    }

    /// 是否在转发前移除托管生图工具：只对经本地代理转发的第三方 Responses 上游生效。
    /// Chat / Anthropic 上游在协议转换时本来就不会带托管工具。
    pub fn strips_image_generation_tool(&self) -> bool {
        self.strip_image_generation_tool
            && self.protocol == RelayProtocol::Responses
            && self.relay_mode != RelayMode::Aggregate
            && (self.relay_mode != RelayMode::Official || self.official_mix_api_key)
    }

    /// 是否让纯 API 会话注册 Codex 原生生图工具；只对纯 API 供应商生效，且要走本地代理。
    pub fn enables_pure_api_image_generation(&self) -> bool {
        self.pure_api_image_generation && self.relay_mode == RelayMode::PureApi
    }

    /// 是否在转发前移除 Responses 图片 `detail` 字段；只对经本地代理转发的
    /// 第三方 Responses 上游生效。
    pub fn strips_responses_image_detail(&self) -> bool {
        self.strip_responses_image_detail
            && self.protocol == RelayProtocol::Responses
            && self.relay_mode != RelayMode::Aggregate
            && (self.relay_mode != RelayMode::Official || self.official_mix_api_key)
    }

    /// 是否在转发前移除 Responses 顶层 `include` 里的
    /// `output.encrypted_content`；只对经本地代理转发的第三方 Responses 上游生效。
    pub fn strips_responses_output_encrypted_content(&self) -> bool {
        self.strip_responses_output_encrypted_content
            && self.protocol == RelayProtocol::Responses
            && self.relay_mode != RelayMode::Aggregate
            && (self.relay_mode != RelayMode::Official || self.official_mix_api_key)
    }

    /// 已在网关内的官方请求可按成员压缩，纯官方直连不能因此改走本机代理。
    pub fn compression_requires_proxy(&self) -> bool {
        (self.relay_mode != RelayMode::Official || self.official_mix_api_key)
            && (self.compresses_large_images() || self.compresses_zstd_request_body())
    }

    /// 按实际转发的成员配置判断，聚合入口不重复处理。
    pub fn compresses_large_images(&self) -> bool {
        self.relay_mode != RelayMode::Aggregate && match self.image_compress {
            ImageCompression::Standard(enabled) => enabled,
            ImageCompression::History => self.protocol == RelayProtocol::Responses,
        }
    }

    /// 是否在转发给上游前以 Zstd（Level 3）无损压缩 HTTP JSON 请求体（#3578）；
    /// 默认关闭，官方登录和第三方上游按各自开关处理。
    pub fn compresses_zstd_request_body(&self) -> bool {
        self.zstd_request_compression && self.relay_mode != RelayMode::Aggregate
    }

    pub fn has_model_routes(&self) -> bool {
        self.model_routes
            .iter()
            .any(|route| !route.model.trim().is_empty() && !route.target_relay_id.trim().is_empty())
    }

    pub fn model_reasoning_parameters(&self, model: &str) -> &str {
        // 只接受明确已知策略，旧配置与无效值维持自动兼容。
        let Ok(entries) = serde_json::from_str::<BTreeMap<String, Value>>(&self.model_metadata) else {
            return "auto";
        };
        let Some(metadata) = crate::model_suffix::lookup_model_map(&entries, model) else {
            return "auto";
        };
        match metadata.get("codex_plus_reasoning_parameters").and_then(Value::as_str) {
            Some("omit") => "omit",
            Some("passthrough") => "passthrough",
            _ => "auto",
        }
    }

    /// 配置了「自动审批模型」时需要经本地协议代理改写 codex-auto-review（#1446），
    /// 否则 Responses 直连的供应商根本不经过代理，填了也不生效（#1021）。
    pub fn rewrites_auto_review_model(&self) -> bool {
        (self.relay_mode != RelayMode::Official || self.official_mix_api_key)
            && !self.auto_review_model.trim().is_empty()
    }

    pub fn request_compatibility_enabled(&self) -> bool {
        if self.relay_mode == RelayMode::Official && !self.official_mix_api_key {
            return false;
        }
        if self.protocol == RelayProtocol::Responses && self.strict_responses_reasoning {
            return true;
        }
        if !self.model_metadata.contains("codex_plus_reasoning_parameters") {
            return false;
        }
        serde_json::from_str::<Value>(&self.model_metadata).ok().is_some_and(|map| {
            map.as_object().is_some_and(|map| map.values().any(|entry| {
                matches!(entry.get("codex_plus_reasoning_parameters").and_then(Value::as_str),
                    Some("omit" | "passthrough"))
            }))
        })
    }

    /// 即使协议无需转换，这些请求改写也依赖本地转发。生成配置与启动代理共用同一判断。
    pub(crate) fn requires_local_forwarding(&self) -> bool {
        self.has_model_routes()
            || self.uses_no_auth()
            || self.uses_independent_proxy()
            || self.web_search_history_compat_enabled()
            || self.local_compaction_prompt_at_end_enabled()
            || self.request_compatibility_enabled()
            || self.rewrites_auto_review_model()
            || self.strips_image_generation_tool()
            || self.enables_pure_api_image_generation()
            || self.strips_responses_image_detail()
            || self.strips_responses_output_encrypted_content()
            || self.compression_requires_proxy()
            || (self.relay_mode != RelayMode::Aggregate
                && (self.relay_mode != RelayMode::Official || self.official_mix_api_key)
                && crate::vision::has_image_preprocessing(&self.model_vlm))
    }

    /// 上游协议是否需要本地协议代理转换（Codex 侧恒以 Responses 说话）。
    pub fn requires_protocol_proxy_conversion(&self) -> bool {
        matches!(
            self.protocol,
            RelayProtocol::ChatCompletions
                | RelayProtocol::AnthropicMessages
                | RelayProtocol::Gemini
        )
    }

    /// Anthropic 上游的认证字段，空值表示默认的 `x-api-key`。
    pub fn anthropic_auth_header(&self) -> &str {
        let value = self.anthropic_auth_header.trim();
        if value.is_empty() {
            crate::anthropic_bridge::ANTHROPIC_AUTH_HEADER_API_KEY
        } else {
            value
        }
    }

    /// Anthropic 的思考模式（空值按 `auto`）。
    pub fn anthropic_thinking_mode(&self) -> crate::anthropic_bridge::AnthropicThinkingMode {
        crate::anthropic_bridge::AnthropicThinkingMode::parse(&self.anthropic_thinking_mode)
    }

    /// Anthropic 的 `max_tokens` 兜底值（协议必填，Codex 未给上限时使用）。
    pub fn anthropic_max_tokens(&self) -> u64 {
        if self.anthropic_max_tokens == 0 {
            crate::anthropic_bridge::ANTHROPIC_DEFAULT_MAX_TOKENS
        } else {
            self.anthropic_max_tokens
        }
    }
}

/// 归一化 Anthropic 认证字段：只接受两种取值，其余（含空串）按默认 `x-api-key` 处理。
pub fn normalize_anthropic_auth_header(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "authorization" | "bearer" | "auth_token" | "anthropic_auth_token" => {
            crate::anthropic_bridge::ANTHROPIC_AUTH_HEADER_BEARER.to_string()
        }
        "x-api-key" | "x_api_key" | "api_key" | "anthropic_api_key" => {
            crate::anthropic_bridge::ANTHROPIC_AUTH_HEADER_API_KEY.to_string()
        }
        _ => String::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum RelayModelInsertMode {
    ModelCatalog,
    #[default]
    Patch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum RelayProtocol {
    #[default]
    Responses,
    ChatCompletions,
    /// Anthropic Messages（`/v1/messages`）：由本地协议代理转成 Responses 供 Codex 使用。
    AnthropicMessages,
    /// Google Gemini（`/v1beta/models/{model}:streamGenerateContent`）：由本地协议代理转成 Responses。
    Gemini,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum RelayMode {
    Official,
    #[default]
    MixedApi,
    PureApi,
    Aggregate,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamSkinColors {
    pub background: String,
    pub panel: String,
    pub panel_alt: String,
    pub accent: String,
    pub accent_alt: String,
    pub secondary: String,
    pub highlight: String,
    pub text: String,
    pub muted: String,
    pub line: String,
}

impl Default for DreamSkinColors {
    fn default() -> Self {
        Self {
            background: "#F7F4F5".to_string(),
            panel: "#FFFFFF".to_string(),
            panel_alt: "#FFF7F8".to_string(),
            accent: "#E25563".to_string(),
            accent_alt: "#F07A86".to_string(),
            secondary: "#F3A8AF".to_string(),
            highlight: "#C93D4C".to_string(),
            text: "#2B2224".to_string(),
            muted: "#8A7A7D".to_string(),
            line: "rgba(196, 120, 128, .22)".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamSkinThemeConfig {
    #[serde(default = "default_dream_skin_schema_version")]
    pub schema_version: u8,
    #[serde(default = "default_dream_skin_id")]
    pub id: String,
    #[serde(default = "default_dream_skin_name")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub style_preset: String,
    #[serde(default = "default_dream_skin_brand_subtitle")]
    pub brand_subtitle: String,
    #[serde(default = "default_dream_skin_tagline")]
    pub tagline: String,
    #[serde(default = "default_dream_skin_project_prefix")]
    pub project_prefix: String,
    #[serde(default = "default_dream_skin_project_label")]
    pub project_label: String,
    #[serde(default = "default_dream_skin_status_text")]
    pub status_text: String,
    #[serde(default = "default_dream_skin_quote")]
    pub quote: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colors: Option<DreamSkinColors>,
    #[serde(flatten)]
    pub extra_fields: Map<String, Value>,
}

impl Default for DreamSkinThemeConfig {
    fn default() -> Self {
        let mut extra_fields = Map::new();
        #[cfg(windows)]
        {
            extra_fields.insert("appearance".to_string(), Value::String("auto".to_string()));
            extra_fields.insert(
                "art".to_string(),
                serde_json::json!({
                    "focusX": 0.72,
                    "focusY": 0.45,
                    "safeArea": "left",
                    "taskMode": "ambient"
                }),
            );
        }
        #[cfg(not(windows))]
        {
            extra_fields.insert(
                "promoTitle".to_string(),
                Value::String("感谢 Passion8 赞助".to_string()),
            );
            extra_fields.insert(
                "promoSub".to_string(),
                Value::String("passion8.cc".to_string()),
            );
            extra_fields.insert(
                "promoUrl".to_string(),
                Value::String("https://passion8.cc/register?aff=TuPe".to_string()),
            );
        }
        Self {
            schema_version: default_dream_skin_schema_version(),
            id: default_dream_skin_id(),
            name: default_dream_skin_name(),
            style_preset: String::new(),
            brand_subtitle: default_dream_skin_brand_subtitle(),
            tagline: default_dream_skin_tagline(),
            project_prefix: default_dream_skin_project_prefix(),
            project_label: default_dream_skin_project_label(),
            status_text: default_dream_skin_status_text(),
            quote: default_dream_skin_quote(),
            colors: if cfg!(windows) {
                None
            } else {
                Some(DreamSkinColors::default())
            },
            extra_fields,
        }
    }
}

/// 独立的听写服务配置；不复用编码供应商的密钥。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DictationProvider {
    /// OpenAI 兼容的远程转写服务。
    #[default]
    Api,
    /// 本机 SenseVoiceSmall ONNX 模型。
    #[serde(rename = "sensevoice")]
    SenseVoice,
}

/// 「工作位置：WSL」配置同步（#3235）：把 Windows 侧 CODEX_HOME 的模型、供应商、插件与 hooks
/// 配置同步一份到 WSL 侧 CODEX_HOME。默认关闭，只在 Windows 上起作用，见 [`crate::wsl_sync`]。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CodexWslSyncSettings {
    pub enabled: bool,
    /// 目标发行版；空串表示 WSL 默认发行版。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub distro: String,
}

/// 独立的听写服务配置；不复用编码供应商的密钥。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DictationSettings {
    pub enabled: bool,
    pub provider: DictationProvider,
    pub base_url: String,
    pub api_key: String,
    pub api_key_env: String,
    pub model: String,
    pub language: String,
    pub timeout_seconds: u64,
}

impl Default for DictationSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: DictationProvider::Api,
            base_url: "https://api.groq.com/openai/v1".to_string(),
            api_key: String::new(),
            api_key_env: String::new(),
            model: "whisper-large-v3-turbo".to_string(),
            language: String::new(),
            timeout_seconds: 120,
        }
    }
}

impl DictationSettings {
    pub fn normalize(&mut self) {
        self.base_url = service_address(&self.base_url).to_string();
        // 兼容早期 SenseVoice 设置：旧版保存预设时可能只写入了
        // `local://sensevoice`，没有保存 provider 字段。加载时恢复 provider，
        // 否则离线标记会被语音服务按 HTTP(S) URL 校验并报错。
        if self.provider == DictationProvider::Api
            && self.base_url.eq_ignore_ascii_case("local://sensevoice")
        {
            self.provider = DictationProvider::SenseVoice;
        }
        self.api_key = self.api_key.trim().to_string();
        self.api_key_env = self.api_key_env.trim().to_string();
        self.model = self.model.trim().to_string();
        self.language = self.language.trim().to_string();
        self.timeout_seconds = self.timeout_seconds.clamp(1, 600);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum WebSearchProvider {
    #[default]
    Exa,
    Tavily,
}

/// 服务端 Web 搜索配置。默认关闭，不影响既有 Chat/Responses 行为。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WebSearchSettings {
    pub enabled: bool,
    pub provider: WebSearchProvider,
    pub exa_api_key: String,
    pub exa_api_key_env: String,
    pub tavily_api_key: String,
    pub tavily_api_key_env: String,
    pub result_limit: u8,
    /// 单次用户请求内允许执行的最大 web_search 轮数。
    pub max_rounds: u8,
    pub timeout_seconds: u64,
}

impl Default for WebSearchSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: WebSearchProvider::Exa,
            exa_api_key: String::new(),
            exa_api_key_env: "EXA_API_KEY".to_string(),
            tavily_api_key: String::new(),
            tavily_api_key_env: "TAVILY_API_KEY".to_string(),
            result_limit: 5,
            max_rounds: 3,
            timeout_seconds: 20,
        }
    }
}

impl WebSearchSettings {
    pub fn normalize(&mut self) {
        self.exa_api_key = self.exa_api_key.trim().to_string();
        self.exa_api_key_env = self.exa_api_key_env.trim().to_string();
        self.tavily_api_key = self.tavily_api_key.trim().to_string();
        self.tavily_api_key_env = self.tavily_api_key_env.trim().to_string();
        self.result_limit = self.result_limit.clamp(1, 20);
        self.max_rounds = self.max_rounds.clamp(1, 10);
        self.timeout_seconds = self.timeout_seconds.clamp(1, 60);
    }
}

/// Agent 桌宠目前支持的宿主；其余值保存时过滤掉。
pub const AGENT_PET_SUPPORTED_AGENTS: &[&str] = &["codex"];
/// 随启动器内嵌的桌宠音效组。设置里还认可下载音效组 id 和 `custom`，其余值回落到 `duck`。
pub const AGENT_PET_SOUND_SETS: &[&str] = &["duck", "fx1"];
pub const AGENT_PET_MIN_SIZE: u32 = 64;
pub const AGENT_PET_MAX_SIZE: u32 = 240;
const AGENT_PET_DEFAULT_SIZE: u32 = 112;
const AGENT_PET_DEFAULT_VOLUME: f64 = 0.6;
/// 桌宠类型：图库 / 自定义图片的简单桌宠（默认）。
pub const AGENT_PET_KIND_IMAGE: &str = "image";
/// 桌宠类型：完整的旧版「大肥鱼」（DeepSeek 鲸鱼）用量挂件，含余额、价格 / 用量统计、泡泡与音效。
pub const AGENT_PET_KIND_WHALE_WIDGET: &str = "whaleWidget";
/// 旧版「Codex 用量挂件」开关；已并入 `agentPet`（类型选大肥鱼），只在迁移时读取，保存时不再写出。
/// 余额相关的 `codexAppWhaleBalance*` 仍是大肥鱼的配置，照常保留。
const LEGACY_PET_WIDGET_KEY: &str = "codexAppWhaleWidgetEnabled";
const USAGE_DETAIL_CONSENT_KEY: &str = "usageExecutionDetailEnabled";
const LEGACY_PET_WIDGET_KEYS: [&str; 1] = [LEGACY_PET_WIDGET_KEY];

/// Agent 桌宠设置。反序列化是宽松的：任一字段类型不对只回落该字段默认值，
/// 不能因为桌宠配置写坏就让整份 settings.json 解析失败。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentPetSettings {
    pub enabled: bool,
    /// 桌宠类型：`image`（图库 / 自定义图片的简单桌宠）或 `whaleWidget`（完整的大肥鱼挂件）。
    /// 两者互斥，同一时间只显示一个。
    pub kind: String,
    /// 在哪些 Agent 里显示桌宠；目前只认 `codex`。
    pub agents: Vec<String>,
    /// 内置图库 id，或 `custom`（此时使用 `custom_image_url`）。
    pub image: String,
    /// 自定义图片地址，只接受 https://。
    pub custom_image_url: String,
    pub size: u32,
    pub sound_enabled: bool,
    /// 内嵌音效组、下载音效组 id，或 `custom`（此时使用下面两个导入文件）。
    pub sound_set: String,
    /// 导入的自定义按压音文件名（位于 `agent-pet-custom`），空表示没有。
    pub custom_sound_press: String,
    /// 导入的自定义松开音文件名，空表示没有。
    pub custom_sound_release: String,
    pub volume: f64,
}

impl Default for AgentPetSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            kind: AGENT_PET_KIND_IMAGE.to_string(),
            agents: vec!["codex".to_string()],
            image: crate::agent_pet::DEFAULT_IMAGE_ID.to_string(),
            custom_image_url: String::new(),
            size: AGENT_PET_DEFAULT_SIZE,
            sound_enabled: true,
            sound_set: "duck".to_string(),
            custom_sound_press: String::new(),
            custom_sound_release: String::new(),
            volume: AGENT_PET_DEFAULT_VOLUME,
        }
    }
}

impl<'de> serde::Deserialize<'de> for AgentPetSettings {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Ok(Self::from_json_lenient(&value))
    }
}

impl AgentPetSettings {
    /// 逐字段读取，缺失或类型不对的字段用默认值；结果已归一化。
    pub fn from_json_lenient(value: &Value) -> Self {
        let mut settings = Self::default();
        let Some(map) = value.as_object() else {
            return settings;
        };
        if let Some(value) = map.get("enabled").and_then(Value::as_bool) {
            settings.enabled = value;
        }
        if let Some(value) = map.get("kind").and_then(Value::as_str) {
            settings.kind = value.to_string();
        }
        if let Some(items) = map.get("agents").and_then(Value::as_array) {
            settings.agents = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
        }
        if let Some(value) = map.get("image").and_then(Value::as_str) {
            settings.image = value.to_string();
        }
        if let Some(value) = map.get("customImageUrl").and_then(Value::as_str) {
            settings.custom_image_url = value.to_string();
        }
        if let Some(value) = map.get("size").and_then(Value::as_f64) {
            settings.size = clamp_agent_pet_size(value);
        }
        if let Some(value) = map.get("soundEnabled").and_then(Value::as_bool) {
            settings.sound_enabled = value;
        }
        if let Some(value) = map.get("soundSet").and_then(Value::as_str) {
            settings.sound_set = value.to_string();
        }
        if let Some(value) = map.get("customSoundPress").and_then(Value::as_str) {
            settings.custom_sound_press = value.to_string();
        }
        if let Some(value) = map.get("customSoundRelease").and_then(Value::as_str) {
            settings.custom_sound_release = value.to_string();
        }
        if let Some(value) = map.get("volume").and_then(Value::as_f64) {
            settings.volume = value;
        }
        settings.normalize();
        settings
    }

    pub fn normalize(&mut self) {
        let mut agents: Vec<String> = Vec::new();
        for agent in &self.agents {
            let agent = agent.trim().to_ascii_lowercase();
            if AGENT_PET_SUPPORTED_AGENTS.contains(&agent.as_str()) && !agents.contains(&agent) {
                agents.push(agent);
            }
        }
        self.agents = agents;
        // 未知类型回落到简单桌宠，不能因为写坏的值意外加载完整挂件。
        self.kind = if self.kind.trim() == AGENT_PET_KIND_WHALE_WIDGET {
            AGENT_PET_KIND_WHALE_WIDGET.to_string()
        } else {
            AGENT_PET_KIND_IMAGE.to_string()
        };
        let image = self.image.trim();
        self.image = if image == crate::agent_pet::CUSTOM_IMAGE_ID
            || crate::agent_pet::is_builtin_image(image)
        {
            image.to_string()
        } else {
            crate::agent_pet::DEFAULT_IMAGE_ID.to_string()
        };
        self.custom_image_url = self.custom_image_url.trim().to_string();
        self.size = self.size.clamp(AGENT_PET_MIN_SIZE, AGENT_PET_MAX_SIZE);
        let sound_set = self.sound_set.trim();
        self.sound_set = if AGENT_PET_SOUND_SETS.contains(&sound_set)
            || sound_set == crate::agent_pet::CUSTOM_SOUND_ID
            || crate::agent_pet::is_download_sound(sound_set)
        {
            sound_set.to_string()
        } else {
            "duck".to_string()
        };
        for (value, slot) in [
            (&mut self.custom_sound_press, "press"),
            (&mut self.custom_sound_release, "release"),
        ] {
            let name = value.trim();
            *value = if crate::agent_pet::is_custom_sound_file(name, slot) {
                name.to_string()
            } else {
                String::new()
            };
        }
        self.volume = if self.volume.is_finite() {
            self.volume.clamp(0.0, 1.0)
        } else {
            AGENT_PET_DEFAULT_VOLUME
        };
    }

    /// 是否在指定 Agent 里显示桌宠（不区分类型）。
    pub fn enabled_for(&self, agent: &str) -> bool {
        self.enabled && self.agents.iter().any(|item| item == agent)
    }

    /// 选中的是不是大肥鱼（完整用量挂件）。
    pub fn is_whale_widget(&self) -> bool {
        self.kind == AGENT_PET_KIND_WHALE_WIDGET
    }

    /// Codex 里是否显示简单桌宠（图库 / 自定义图片）；选了大肥鱼时为 false。
    pub fn image_pet_active(&self) -> bool {
        self.enabled_for("codex") && !self.is_whale_widget()
    }

    /// Codex 里是否显示大肥鱼；与简单桌宠互斥。
    pub fn whale_widget_active(&self) -> bool {
        self.enabled_for("codex") && self.is_whale_widget()
    }

    /// 已开启并选中大肥鱼的设置（迁移与测试用）。
    pub fn whale_widget() -> Self {
        Self {
            enabled: true,
            kind: AGENT_PET_KIND_WHALE_WIDGET.to_string(),
            ..Self::default()
        }
    }
}

fn clamp_agent_pet_size(value: f64) -> u32 {
    if !value.is_finite() {
        return AGENT_PET_DEFAULT_SIZE;
    }
    value
        .round()
        .clamp(AGENT_PET_MIN_SIZE as f64, AGENT_PET_MAX_SIZE as f64) as u32
}

/// 旧版只有用量挂件开关：开着且还没有 `agentPet` 时，迁移成「桌宠已开启、类型为大肥鱼」，
/// 让还停在旧版的用户升级后看到的仍是原来的鲸鱼挂件。已经有 `agentPet` 的用户保持现状。
fn legacy_pet_widget_enabled(raw: &Map<String, Value>) -> bool {
    !raw.contains_key("agentPet")
        && raw.get(LEGACY_PET_WIDGET_KEY).and_then(Value::as_bool) == Some(true)
}

/// 把旧用量挂件开关迁移进原始设置对象，并删掉旧开关（余额配置保留）。
fn migrate_legacy_pet_widget(raw: &mut Map<String, Value>) {
    if legacy_pet_widget_enabled(raw) {
        let settings = AgentPetSettings::whale_widget();
        raw.insert(
            "agentPet".to_string(),
            serde_json::to_value(settings).unwrap_or_else(|_| Value::Object(Map::new())),
        );
    }
    for key in LEGACY_PET_WIDGET_KEYS {
        raw.remove(key);
    }
}

/// Claude Code 与本地 Cowork Bash 的两级执行时限；默认不改变原生行为。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ClaudeBashTimeoutSettings {
    /// 总开关；关闭时不覆盖 Claude 的任何默认值。
    pub enabled: bool,
    /// 是否覆盖未显式传 timeout 时使用的默认执行时限。
    pub default_enabled: bool,
    pub default_seconds: u64,
    /// 是否覆盖显式传 timeout 时允许的最大执行时限。
    pub max_enabled: bool,
    pub max_seconds: u64,
}

impl Default for ClaudeBashTimeoutSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            default_enabled: true,
            default_seconds: 120,
            max_enabled: true,
            max_seconds: 1800,
        }
    }
}

impl ClaudeBashTimeoutSettings {
    /// 毫秒值与 Cowork 外层 watchdog 的 60 秒余量需共同留在 i32 范围内。
    const MAX_SECONDS: u64 = 2_147_423;

    pub fn normalize(&mut self) {
        self.default_seconds = self.default_seconds.clamp(1, Self::MAX_SECONDS);
        self.max_seconds = self.max_seconds.clamp(1, Self::MAX_SECONDS);
    }

    /// 返回需要注入 Claude 进程的环境变量；关闭的子项不会写入。
    pub fn environment(&self) -> Vec<(&'static str, String)> {
        if !self.enabled {
            return Vec::new();
        }
        let mut values = Vec::with_capacity(2);
        if self.default_enabled {
            values.push((
                "BASH_DEFAULT_TIMEOUT_MS",
                self.default_seconds.saturating_mul(1000).to_string(),
            ));
        }
        if self.max_enabled {
            values.push((
                "BASH_MAX_TIMEOUT_MS",
                self.max_seconds.saturating_mul(1000).to_string(),
            ));
        }
        values
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum NativeAuthSelection {
    None,
    Account {
        #[serde(rename = "accountRef")]
        account_ref: String,
    },
}

/// Codex++ 自身发起网络请求时使用的全局代理模式。
///
/// 默认仍是跟随系统，保证升级后不改变原有网络行为。供应商自己的代理、
/// 「Codex 启动代理」不受这里影响。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NetworkProxyMode {
    #[default]
    System,
    Direct,
    Custom,
}

/// 公共 HTTP 客户端最终采用的全局代理。`no_proxy` 只保存用户配置原始项，
/// 回环地址由 HTTP 客户端在构建请求时统一补齐。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectiveNetworkProxy {
    System,
    Direct,
    Explicit { url: String, no_proxy: String },
}

impl From<&BackendSettings> for EffectiveNetworkProxy {
    fn from(settings: &BackendSettings) -> Self {
        match settings.network_proxy_mode {
            NetworkProxyMode::System => Self::System,
            NetworkProxyMode::Direct => Self::Direct,
            NetworkProxyMode::Custom => normalize_network_proxy_url(&settings.network_proxy_url)
                .map(|url| Self::Explicit {
                    url,
                    no_proxy: settings.network_proxy_no_proxy.clone(),
                })
                .unwrap_or(Self::System),
        }
    }
}

pub fn normalize_network_proxy_url(value: &str) -> anyhow::Result<String> {
    let value = value.trim();
    anyhow::ensure!(!value.is_empty(), "自定义代理地址不能为空");
    let endpoint = value.strip_suffix('/').unwrap_or(value);
    let url = reqwest::Url::parse(endpoint).context("代理地址不是有效的 URL")?;
    anyhow::ensure!(
        matches!(
            url.scheme(),
            "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
        ),
        "代理仅支持 http、https、socks4、socks4a、socks5 或 socks5h"
    );
    anyhow::ensure!(url.host_str().is_some(), "代理地址缺少主机名");
    anyhow::ensure!(
        url.path().is_empty() || url.path() == "/",
        "代理地址不能包含路径"
    );
    anyhow::ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "代理地址不能包含查询参数或片段"
    );
    reqwest::Proxy::all(endpoint).context("代理地址无效")?;
    Ok(endpoint.to_string())
}

pub fn normalize_network_proxy_no_proxy(value: &str) -> anyhow::Result<String> {
    let mut entries: Vec<String> = Vec::new();
    for raw in value.split(',') {
        let entry = raw.trim();
        if entry.is_empty() {
            continue;
        }
        anyhow::ensure!(
            entry.len() <= 512
                && !entry
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control()),
            "代理排除项格式无效；请用逗号分隔主机名、IP 或 CIDR，每项不能含空白"
        );
        if !entries
            .iter()
            .any(|seen| seen.eq_ignore_ascii_case(entry))
        {
            entries.push(entry.to_string());
        }
    }
    let normalized = entries.join(",");
    anyhow::ensure!(normalized.len() <= 4096, "代理排除列表过长");
    Ok(normalized)
}

pub fn validate_network_proxy_settings(settings: &BackendSettings) -> anyhow::Result<()> {
    normalize_network_proxy_no_proxy(&settings.network_proxy_no_proxy)?;
    if settings.network_proxy_mode == NetworkProxyMode::Custom {
        normalize_network_proxy_url(&settings.network_proxy_url)?;
    }
    Ok(())
}

pub fn configured_network_proxy() -> EffectiveNetworkProxy {
    EffectiveNetworkProxy::from(&SettingsStore::default().load().unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BackendSettings {
    /// 读取快照的版本，只用于条件保存，不写入 settings.json。
    #[serde(rename = "revision", default, skip_serializing_if = "String::is_empty")]
    pub settings_revision: String,
    #[serde(default)]
    pub dictation: DictationSettings,
    #[serde(rename = "webSearch", default)]
    pub web_search: WebSearchSettings,
    #[serde(rename = "codexAppPath", default)]
    pub codex_app_path: String,
    /// 自动接管官方 App：开启后用户自己双击启动官方 App 时由 Codex++ 接管并注入。
    #[serde(rename = "codexAppAutoTakeover", default)]
    pub codex_app_auto_takeover: bool,
    /// 已在运行的官方 App 没有调试端口时、「疑似有人在用」的策略：
    /// `defer`（默认：先不动，等空闲或用户手动触发）或 `immediate`（立即重启接管）。
    ///
    /// 显式写默认值而不是留空串：留空串虽然 `ActivePolicy::parse` 也按 `defer` 处理，
    /// 但读配置的人（以及前端默认值）会以为「没设置」，两边容易漂移。
    #[serde(
        rename = "codexAppAutoTakeoverWhenActive",
        default = "default_auto_takeover_when_active"
    )]
    pub codex_app_auto_takeover_when_active: String,
    #[serde(rename = "codexExtraArgs", default)]
    pub codex_extra_args: Vec<String>,
    #[serde(rename = "codexLaunchProxy", default)]
    pub codex_launch_proxy: String,
    #[serde(rename = "codexBrowserProxyEnabled", default)]
    pub codex_browser_proxy_enabled: bool,
    /// Codex++ 自身的外网请求使用的代理模式；默认跟随系统。
    #[serde(rename = "networkProxyMode", default)]
    pub network_proxy_mode: NetworkProxyMode,
    /// 自定义代理地址，支持 HTTP(S) 与 SOCKS。
    #[serde(
        rename = "networkProxyUrl",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub network_proxy_url: String,
    /// 不使用代理的主机/IP/CIDR，逗号分隔；回环地址始终直连。
    #[serde(
        rename = "networkProxyNoProxy",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub network_proxy_no_proxy: String,
    #[serde(rename = "providerSyncEnabled", default)]
    pub provider_sync_enabled: bool,
    /// 「启动前修复会话索引」：扫描 rollout 补 `thread_items` 投影，纯增量、不改 provider。
    /// 此前由 providerSyncEnabled 顺带门控（#2846）；默认开，历史「修复历史会话」用户不受影响。
    #[serde(
        rename = "sessionIndexRepairEnabled",
        default = "default_session_index_repair_enabled"
    )]
    pub session_index_repair_enabled: bool,
    #[serde(rename = "sessionSourceRules", default)]
    pub session_source_rules: Vec<SessionSourceRule>,
    #[serde(rename = "sessionRetentionPolicies", default)]
    pub session_retention_policies: Vec<SessionRetentionPolicy>,
    /// 切换供应商/默认模型后，下次启动前把仍停在旧默认模型的会话迁到新默认（#2081）。
    /// 默认关闭；用户手动改过模型的会话不受影响。
    #[serde(rename = "threadModelFollowSwitchEnabled", default)]
    pub thread_model_follow_switch_enabled: bool,
    /// 非官方登录（API Key / 网关 / 聚合）时保留本地项目（#2947 / #3018）。
    /// Codex 登录过 ChatGPT 后会建账号隔离容器，匿名身份的项目每次启动都被清空；
    /// 打开后启动前把容器挪走、项目留在顶层，切回官方登录时再放回。默认关闭。
    #[serde(rename = "keepProjectsWithoutAccount", default)]
    pub keep_projects_without_account: bool,
    /// 纯 API Key 下解锁 ChatGPT 登录专属入口（代码审查、图像、资料库等）：启动时在
    /// `https://localhost:8000` 起本地 ChatGPT 兼容服务，并改写 `~/.codex` 的配置和登录，
    /// 关闭时还原。默认关闭。
    #[serde(rename = "chatgptCompatEnabled", default)]
    pub chatgpt_compat_enabled: bool,
    /// 改用 ChatGPT 账号（或供应商用不了）时上面的开关会关掉；这里记着「原来是开的」，切回纯 API 时照样打开（#3904）。
    /// 用户在纯 API 下自己关掉就不再记。只由后端维护，普通设置表单改不了。
    #[serde(rename = "chatgptCompatRestore", default, skip_serializing_if = "std::ops::Not::not")]
    pub chatgpt_compat_restore: bool,
    /// 上面那个本地账号显示的名字、用户名、邮箱。留空用默认值（Local / local / local@codexplus.invalid）。
    #[serde(rename = "chatgptCompatName", default, skip_serializing_if = "String::is_empty")]
    pub chatgpt_compat_name: String,
    #[serde(rename = "chatgptCompatUsername", default, skip_serializing_if = "String::is_empty")]
    pub chatgpt_compat_username: String,
    #[serde(rename = "chatgptCompatEmail", default, skip_serializing_if = "String::is_empty")]
    pub chatgpt_compat_email: String,
    /// 模型请求等上游响应头的上限（秒，#3130 / #3637）：
    /// - `None`（未设置 / `null`）：沿用内置默认（流式 120s、非流式/压缩/图片 600s），保持多供应商故障转移行为；
    /// - `Some(0)`：关闭模型请求响应头等待超时（覆盖流式与非流式模型请求）；经本地协议代理或网关转发的模型请求，其建连阶段由 `upstreamConnectTimeoutSecs` 单独控制，默认 5s、设为 0 可关闭；
    /// - `Some(secs)`（正数）：按 `120..=86400` 夹取并同时作用于流式与非流式模型请求。
    #[serde(rename = "upstreamStreamHeaderTimeoutSecs", default)]
    pub upstream_stream_header_timeout_secs: Option<u64>,
    /// 经本地协议代理或网关转发的模型请求的上游 TCP/TLS 建连超时（秒）：0 表示不单独限制连接阶段，仍受响应头超时约束；不影响模型列表、余额等辅助请求。
    #[serde(
        rename = "upstreamConnectTimeoutSecs",
        default = "default_upstream_connect_timeout_secs"
    )]
    pub upstream_connect_timeout_secs: u64,
    /// 流式响应相邻数据块之间的最长等待（秒）。
    #[serde(
        rename = "upstreamStreamIdleTimeoutSecs",
        default = "default_upstream_stream_idle_timeout_secs"
    )]
    pub upstream_stream_idle_timeout_secs: u64,
    /// 当前 Codex 原生 auth 的显式选择；None 表示旧版本未设置，Some(None) 表示明确不登录。
    #[serde(rename = "nativeAuthSelection", default)]
    pub native_auth_selection: Option<NativeAuthSelection>,
    #[serde(rename = "providerSyncSavedProviders", default)]
    pub provider_sync_saved_providers: Vec<String>,
    #[serde(rename = "providerSyncManualProviders", default)]
    pub provider_sync_manual_providers: Vec<String>,
    #[serde(rename = "providerSyncLastSelectedProvider", default)]
    pub provider_sync_last_selected_provider: String,
    #[serde(rename = "ccsDbPath", default)]
    pub ccs_db_path: String,
    #[serde(rename = "ccsImportSources", default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ccs_import_sources: BTreeMap<String, crate::ccs_import::CcsImportOrigin>,
    #[serde(rename = "relayProfilesEnabled", default = "default_true")]
    pub relay_profiles_enabled: bool,
    #[serde(rename = "enhancementsEnabled", default = "default_true")]
    pub enhancements_enabled: bool,
    /// 管理器界面语言偏好（"zh" / "en" / "" 跟随宿主）；同步给 Codex 注入页使用。
    #[serde(rename = "uiLanguage", default, skip_serializing_if = "String::is_empty")]
    pub ui_language: String,
    /// 管理器启动时及运行期间自动检查 Codex++ 更新（#1272）。默认开；
    /// 关闭后只在用户手动点「检查更新」时联网检查。
    #[serde(rename = "updateAutoCheck", default = "default_true")]
    pub update_auto_check: bool,
    /// 检查到新版本时在后台把安装包下好，但不安装；用户点「安装」才安装。默认开。
    #[serde(rename = "updateAutoDownload", default = "default_true")]
    pub update_auto_download: bool,
    /// 用户在更新提示里选择「跳过此版本」的版本号（#1272）。只压制该版本及更低版本的自动提示，
    /// 出现更高版本时重新提示；手动检查不受影响。空串表示没有跳过。
    #[serde(rename = "updateSkippedVersion", default)]
    pub update_skipped_version: String,
    /// 更新通道（#3461）：空串或 `"stable"` 只接收正式稳定版；`"beta"` 同时接收预发布（Beta / RC）版本。
    #[serde(rename = "updateChannel", default, skip_serializing_if = "String::is_empty")]
    pub update_channel: String,
    /// 可选的安装包下载镜像源（#3567）：支持 `https://` 加速前缀或含 `{url}` 占位符模板；
    /// 仅用于下载安装包，哈希始终对照 GitHub 官方 `SHA256SUMS.txt` 校验。空串表示 GitHub 官方直连。
    #[serde(
        rename = "updateDownloadMirror",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub update_download_mirror: String,
    #[serde(rename = "codexAppStandaloneQuotaUnlock", default)]
    pub codex_app_standalone_quota_unlock: bool,
    /// 纯 API 供应商下启动前把详情模式写回 Codex 视图，避开 Work 视图要求 ChatGPT 账号（#2632）。
    #[serde(rename = "codexAppDisableWorkView", default)]
    pub codex_app_disable_work_view: bool,
    /// 启动 Codex 时透传 `CODEX_APP_SERVER_FORCE_CLI=1`，跳过云端 durable 会话连接，
    /// 避免纯 API / 未登录 ChatGPT 模式下打开 Codex 设置触发高频重连卡死（#3435）。
    #[serde(rename = "codexAppSkipCloudSession", default)]
    pub codex_app_skip_cloud_session: bool,
    #[serde(rename = "codexAppPluginMarketplaceUnlock", default = "default_true")]
    pub codex_app_plugin_marketplace_unlock: bool,
    #[serde(rename = "codexAppModelWhitelistUnlock", default = "default_true")]
    pub codex_app_model_whitelist_unlock: bool,
    #[serde(rename = "codexAppSessionDelete", default = "default_true")]
    pub codex_app_session_delete: bool,
    /// 快速删除（#48）：本地会话删除时跳过确认弹窗；远端会话仍强制确认。默认关。
    #[serde(rename = "codexAppSessionDeleteSkipConfirm", default)]
    pub codex_app_session_delete_skip_confirm: bool,
    #[serde(rename = "codexAppSideChatSave", default)]
    pub codex_app_side_chat_save: bool,
    #[serde(rename = "codexAppMarkdownExport", default = "default_true")]
    pub codex_app_markdown_export: bool,
    // 默认开启：纯展示层状态栏，不改变 Codex 的请求内容与本地数据，误开没有副作用。
    #[serde(rename = "codexAppUsageStatusLine", default = "default_true")]
    pub codex_app_usage_status_line: bool,
    /// 本机用量历史默认关闭，开启后也允许按需回读工具内容。
    #[serde(rename = "usageHistoryEnabled", default)]
    pub usage_history_enabled: bool,
    // 仅用于核对磁盘上的原文授权，不是第二个对外开关。
    #[serde(rename = "usageExecutionDetailEnabled", default, skip_serializing)]
    pub usage_execution_detail_consent: bool,
    #[serde(
        rename = "usageHistoryStorageMiB",
        default = "default_usage_history_storage_mib"
    )]
    pub usage_history_storage_mib: u32,
    #[serde(
        rename = "usageHistoryPreciseDays",
        default = "default_usage_history_precise_days"
    )]
    pub usage_history_precise_days: u64,
    // 默认开启：输入框上方的请求状态条（#2824），纯展示层；关掉后注入层停止轮询 /proxy-status。
    #[serde(rename = "codexAppProxyRequestStatus", default = "default_true")]
    pub codex_app_proxy_request_status: bool,
    /// 原版 Claude 的本地兼容服务，与增强副本的开关独立，默认不接管启动。
    #[serde(rename = "claudeDesktopLocal", default)]
    pub claude_desktop_local: ClaudeLocalSettings,
    /// Claude Desktop 自动接管（默认关闭）：启动模式是完整功能模式时，用户自己打开的官方 Claude
    /// 会被退出、再经本地服务重开。3p 模式和补丁副本不接管，见 `claude_auto_takeover`。
    #[serde(rename = "claudeAppAutoTakeover", default)]
    pub claude_app_auto_takeover: bool,
    // 默认开启：只在受管副本的页面里加一个语音入口，识别走 Codex++ 自己的听写服务，
    // 不改官方应用、不动输入框已有内容；关掉只是没有入口，已运行的副本需重启才生效。
    #[serde(rename = "claudeAppVoiceInput", default = "default_true")]
    pub claude_app_voice_input: bool,
    // 默认开启：受管副本注入中文词表并把外壳语言切到 zh-Hans。关掉后副本按原语言启动，
    // 与「准备副本」这件事互不影响——副本只是所有增强共同的前置条件。
    #[serde(rename = "claudeAppLocalization", default = "default_true")]
    pub claude_app_localization: bool,
    /// 默认关闭：只在受管 Claude 副本启动时加载声明适配 Claude Code 的拓展。
    #[serde(rename = "claudeAppExtensions", default)]
    pub claude_app_extensions: bool,
    // 默认关闭：Computer Use 需要改写副本的 app.asar 并关掉 Electron 的 asar 完整性校验，
    // 功能本身还受订阅与组织策略约束；误开没有收益，显式勾选才做。
    #[serde(rename = "claudeAppComputerUse", default)]
    pub claude_app_computer_use: bool,
    #[serde(rename = "claudeAppBashTimeout", default)]
    pub claude_app_bash_timeout: ClaudeBashTimeoutSettings,
    /// Claude 增强的生效方式：`full`（完整功能模式，本地服务注入）或 `copy`（补丁副本，启动时注入）。
    /// 没写过时按现状推断，见 `claude_localization::enhance_delivery`。
    #[serde(rename = "claudeEnhanceDelivery", default, skip_serializing_if = "Option::is_none")]
    pub claude_enhance_delivery: Option<String>,
    /// Codex++ Computer Use 的审批策略。
    ///
    /// - `auto`（默认）：代理就地放行，只留痕。适合信任调用方、只想少弹窗的场景。
    /// - `claude`：把 Codex 原生的 elicitation 表单透传给客户端，由 Claude 侧审批。
    ///
    /// 取字符串而不是 bool：以后可能要加「按应用记忆」之类的第三档，
    /// 用字符串能平滑扩，也不必再改一次 serde 形状。
    #[serde(
        rename = "computerUseApproval",
        default = "default_computer_use_approval"
    )]
    pub computer_use_approval: String,
    /// Computer Use 给客户端的操作方式：
    /// - `tools`：原生 CU 的 10 个离散工具（直通 `SkyComputerUseClient mcp`）；
    /// - `js`：`cua_repl` 的 `js` 工具，和 Codex 当前主要的 CU 路径一致。
    ///
    /// MCP 进程启动时读取，对之后新开的客户端会话生效。
    #[serde(rename = "computerUseMode", default = "default_computer_use_mode")]
    pub computer_use_mode: String,
    /// Computer Use 操作后台应用时，在屏幕右上角显示目标窗口的悬浮预览（同 Codex 的画中画）。
    #[serde(rename = "computerUsePip", default = "default_true")]
    pub computer_use_pip: bool,
    /// 目标 Computer Use 运行时包：
    /// - `codex`（默认）：ChatGPT.app / Codex.app 自带的 Computer Use（`cua_repl` / `SkyComputerUseClient`）；
    /// - `claude`：Claude Desktop 安装包（或独立提取目录）里的原生 Computer Use（`computer_use.node` + `claude-native-binding.node`）。
    ///
    /// MCP 进程启动时读取，对之后新开的客户端会话生效，无需重新接入客户端。
    #[serde(
        rename = "computerUsePackage",
        default = "default_computer_use_package"
    )]
    pub computer_use_package: String,
    /// 自定义 Claude Computer Use 包路径（`.app` 包路径，或已提取的 `.node` 所在目录）；为空时自动探测本机 Claude.app。
    #[serde(rename = "computerUseClaudePath", default)]
    pub computer_use_claude_path: String,
    /// Claude Desktop Computer Use 的默认运行模式（与官方 Claude Desktop 一致）：
    /// - `background`（默认）：后台应用级控制（`app_*` 工具，不抢焦点），需要全屏时模型可调 `request_full_control` 切换；
    /// - `full_control`：默认直接开放全屏控制，同时保留全部 `app_*` 后台工具，可调 `release_full_control` 切回后台。
    #[serde(
        rename = "computerUseClaudeMode",
        default = "default_computer_use_claude_mode"
    )]
    pub computer_use_claude_mode: String,
    #[serde(rename = "codexAppPasteFix", default)]
    pub codex_app_paste_fix: bool,
    /// 发送 /prompts:<名字> 参数 时按 CLI 规则展开 $1…$9、$ARGUMENTS、$名字（Codex 应用原生只把参数拼在正文后）。
    /// 只在带参数发送已有 prompt 时介入，默认开启。
    #[serde(rename = "codexAppPromptArgs", default = "default_true")]
    pub codex_app_prompt_args: bool,
    /// 输入框键入 `/` 时是否弹出 Skills 快捷条（#3634），默认开启。
    #[serde(rename = "codexAppSlashSkillsBar", default = "default_true")]
    pub codex_app_slash_skills_bar: bool,
    /// Codex 界面语言强制（旧版是「强制中文界面」布尔开关）：
    /// - `off`（默认）：不修改；
    /// - `system`：跟随系统语言（写入 localeOverride = null）；
    /// - `zh-CN`：简体中文；
    /// - `zh-TW`：繁体中文。
    /// 兼容旧版布尔值：`true` → `zh-CN`、`false` → `off`（deserializer 内完成，无需迁移）。
    #[serde(
        rename = "codexAppForceChineseLocale",
        default = "default_force_chinese_locale",
        deserialize_with = "deserialize_force_chinese_locale"
    )]
    pub codex_app_force_chinese_locale: String,
    #[serde(
        rename = "codexAppTypingEffect",
        default = "default_typing_effect",
        deserialize_with = "deserialize_typing_effect"
    )]
    pub codex_app_typing_effect: String,
    #[serde(rename = "codexAppThreadIdBadge", default)]
    pub codex_app_thread_id_badge: bool,
    #[serde(rename = "codexAppConversationView", default)]
    pub codex_app_conversation_view: bool,
    #[serde(rename = "codexAppThreadScrollRestore", default = "default_true")]
    pub codex_app_thread_scroll_restore: bool,
    #[serde(rename = "codexAppHistoryTurnRecovery", default)]
    pub codex_app_history_turn_recovery: bool,
    #[serde(rename = "codexAppNativeMenuPlacement", default = "default_true")]
    pub codex_app_native_menu_placement: bool,
    #[serde(rename = "codexAppNativeBrowserRequireIdentification", default)]
    pub codex_app_native_browser_require_identification: bool,
    #[serde(rename = "codexAppNativeFastUnlock", default)]
    pub codex_app_native_fast_unlock: bool,
    /// 原生输入预测（实验）：自定义 API 的本机对话使用 Codex 自带的灰字预测与 Tab 接受。默认关。
    #[serde(rename = "codexAppNativePredictions", default)]
    pub codex_app_native_predictions: bool,
    #[serde(rename = "codexAppPredictionManual", default)]
    pub codex_app_prediction_manual: bool,
    #[serde(rename = "codexAppPredictionCache", default)]
    pub codex_app_prediction_cache: bool,
    #[serde(rename = "codexAppPredictionCompact", default)]
    pub codex_app_prediction_compact: bool,
    /// 第三方模型回答完自动折叠过程（#2659）：本地代理给没带阶段标记的助手消息补 `phase`。默认关。
    #[serde(rename = "codexAppThirdPartyReasoningCollapse", default)]
    pub codex_app_third_party_reasoning_collapse: bool,
    /// 拿不到远程功能开关时补开「替我审批」（#2817）：国内网络下 Codex 的 Statsig 数据为空，
    /// 自动审批入口被隐藏；审批请求本身走当前供应商。默认关。
    #[serde(rename = "codexAppOfflineAutoReview", default)]
    pub codex_app_offline_auto_review: bool,
    #[serde(rename = "codexAppOfflinePersonalChat", default)]
    pub codex_app_offline_personal_chat: bool,
    /// Statsig 界面增强：强制几项远程开关（隐藏升级/额度推销、放宽网络与流式超时、补开记忆）。
    /// 只改本机界面与超时参数，服务端能力不变。默认关。
    #[serde(rename = "codexAppStatsigOverrides", default)]
    pub codex_app_statsig_overrides: bool,
    /// Statsig 开关逐项覆盖（Codex 页面 Feature Lab 里设置）：key 是开关 ID（纯数字），
    /// 值是 "on"（强制开）/ "off"（强制关）/ "native"（不覆盖，用远端原值）。
    /// 没列出的开关按 assets/statsig-gates.json 的默认处理；只在总开关打开时生效。
    #[serde(
        rename = "codexAppStatsigGateOverrides",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub codex_app_statsig_gate_overrides: BTreeMap<String, String>,
    /// Codex App 与 CLI 的本地代理响应信任上报用量，不改 usage；旧会话首次响应前仍可能使用原估算。默认关。
    #[serde(rename = "codexAppReportedUsageCompaction", default)]
    pub codex_app_reported_usage_compaction: bool,
    /// 管理器的启动引导出现过没有（空 = 没出现过）。页面本地存储会丢（例如管理员身份启动时 WebView 数据目录不同），
    /// 这里再留一个记号，启动时两处都看，向导不会每次都弹（#2902）。
    /// 字段原来记的是使用模式（"codex" / "enhance" / "all"，已取消），旧值照样算出现过；现在只写 "all"。
    #[serde(rename = "managerAgentFocus", default)]
    pub manager_agent_focus: String,
    /// 侧栏与首页中隐藏的 Agent（如 `"claude"`、`"claude-desktop"`、`"codex"`，对应 #3356）。
    /// 仅影响界面显示，不删除配置或停用本地服务；至少保留一个可见 Agent。
    #[serde(
        rename = "hiddenSidebarAgents",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub hidden_sidebar_agents: Vec<String>,
    #[serde(rename = "codexAppPetRealMouseLook", default)]
    pub codex_app_pet_real_mouse_look: bool,
    #[serde(rename = "codexAppActivityOverlayRight", default)]
    pub codex_app_activity_overlay_right: bool,
    #[serde(rename = "codexAppCapacityAutoRetry", default)]
    pub codex_app_capacity_auto_retry: bool,
    #[serde(rename = "codexAppQuotaAutoContinue", default)]
    pub codex_app_quota_auto_continue: bool,
    #[serde(rename = "codexAppTurnRewind", default)]
    pub codex_app_turn_rewind: bool,
    /// 大肥鱼（旧版鲸鱼挂件）的余额查询方式：`auto` / `custom` / `off`。
    #[serde(
        rename = "codexAppWhaleBalanceProtocol",
        default = "default_whale_balance_protocol"
    )]
    pub codex_app_whale_balance_protocol: String,
    #[serde(rename = "codexAppWhaleBalancePath", default)]
    pub codex_app_whale_balance_path: String,
    #[serde(rename = "codexAppWhaleBalanceField", default)]
    pub codex_app_whale_balance_field: String,
    #[serde(
        rename = "codexAppWhaleBalanceCurrency",
        default = "default_whale_balance_currency"
    )]
    pub codex_app_whale_balance_currency: String,
    #[serde(
        rename = "codexAppWhaleBalanceScale",
        default = "default_whale_balance_scale"
    )]
    pub codex_app_whale_balance_scale: f64,
    /// Agent 桌宠；旧的 `codexAppWhaleWidgetEnabled` 在读取时迁移到这里。
    #[serde(rename = "agentPet", default)]
    pub agent_pet: AgentPetSettings,
    #[serde(rename = "codexAppStepwiseEnabled", default)]
    pub codex_app_stepwise_enabled: bool,
    #[serde(
        rename = "codexAppStepwiseGenerationMode",
        default = "default_stepwise_generation_mode",
        deserialize_with = "deserialize_stepwise_generation_mode"
    )]
    pub codex_app_stepwise_generation_mode: String,
    #[serde(rename = "codexAppAnswerOutlineEnabled", default)]
    pub codex_app_answer_outline_enabled: bool,
    #[serde(rename = "codexAppStepwiseDirectSend", default)]
    pub codex_app_stepwise_direct_send: bool,
    #[serde(rename = "codexAppStepwiseBaseUrl", default)]
    pub codex_app_stepwise_base_url: String,
    #[serde(rename = "codexAppStepwiseApiKey", default)]
    pub codex_app_stepwise_api_key: String,
    #[serde(
        rename = "codexAppStepwiseApiKeyEnv",
        default = "default_stepwise_api_key_env",
        deserialize_with = "empty_as_default_stepwise_api_key_env"
    )]
    pub codex_app_stepwise_api_key_env: String,
    #[serde(
        rename = "codexAppStepwiseProtocol",
        default = "default_stepwise_protocol",
        deserialize_with = "deserialize_stepwise_protocol"
    )]
    pub codex_app_stepwise_protocol: String,
    #[serde(rename = "codexAppStepwiseModel", default)]
    pub codex_app_stepwise_model: String,
    #[serde(
        rename = "codexAppStepwiseMaxItems",
        default = "default_stepwise_max_items",
        deserialize_with = "deserialize_stepwise_max_items"
    )]
    pub codex_app_stepwise_max_items: u8,
    #[serde(
        rename = "codexAppStepwiseMaxInputChars",
        default = "default_stepwise_max_input_chars",
        deserialize_with = "deserialize_stepwise_max_input_chars"
    )]
    pub codex_app_stepwise_max_input_chars: u32,
    #[serde(
        rename = "codexAppStepwiseMaxOutputTokens",
        default = "default_stepwise_max_output_tokens",
        deserialize_with = "deserialize_stepwise_max_output_tokens"
    )]
    pub codex_app_stepwise_max_output_tokens: u32,
    #[serde(
        rename = "codexAppStepwiseTimeoutMs",
        default = "default_stepwise_timeout_ms",
        deserialize_with = "deserialize_stepwise_timeout_ms"
    )]
    pub codex_app_stepwise_timeout_ms: u64,
    #[serde(rename = "codexAppImageOverlayEnabled", default)]
    pub codex_app_image_overlay_enabled: bool,
    #[serde(rename = "codexAppImageOverlayPath", default)]
    pub codex_app_image_overlay_path: String,
    #[serde(
        rename = "codexAppImageOverlayOpacity",
        default = "default_image_overlay_opacity",
        deserialize_with = "deserialize_image_overlay_opacity"
    )]
    pub codex_app_image_overlay_opacity: u8,
    #[serde(
        rename = "codexAppImageOverlayFitMode",
        default = "default_image_overlay_fit_mode",
        deserialize_with = "deserialize_image_overlay_fit_mode"
    )]
    pub codex_app_image_overlay_fit_mode: String,
    /// None 兼容引入可选安装前的档案。显式卸载后，即使保留了自定义主题也不再加载运行时。
    #[serde(rename = "codexAppDreamSkinInstalled", default, skip_serializing_if = "Option::is_none")]
    pub codex_app_dream_skin_installed: Option<bool>,
    #[serde(rename = "codexAppDreamSkinEnabled", default)]
    pub codex_app_dream_skin_enabled: bool,
    #[serde(rename = "codexAppDreamSkinPaused", default)]
    pub codex_app_dream_skin_paused: bool,
    /// 用户删除或就地替换内置默认主题后隐藏它，可在皮肤页「恢复内置主题」找回（#3888）。
    #[serde(rename = "codexAppDreamSkinBuiltinHidden", default)]
    pub codex_app_dream_skin_builtin_hidden: bool,
    #[serde(
        rename = "codexAppDreamSkinTheme",
        default = "default_dream_skin_theme",
        deserialize_with = "deserialize_dream_skin_theme"
    )]
    pub codex_app_dream_skin_theme: String,
    #[serde(rename = "codexAppDreamSkinThemeConfig", default)]
    pub codex_app_dream_skin_theme_config: DreamSkinThemeConfig,
    #[serde(rename = "codexAppDreamSkinImagePath", default)]
    pub codex_app_dream_skin_image_path: String,
    /// 皮肤面板透出壁纸的百分比（0–100，#3233）。是用户偏好，不写进主题包：
    /// 注入时作为 `userTransparency` 并进交给上游渲染器的主题配置。
    /// None 表示跟随主题（主题配色自带透明度就用它，否则上游默认透出 30%）。
    #[serde(
        rename = "codexAppDreamSkinUserTransparency",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_dream_skin_user_transparency"
    )]
    pub codex_app_dream_skin_user_transparency: Option<u8>,
    /// 皮肤壁纸模糊半径（#3234）：0–24 px，None 或 0 表示不额外模糊。
    #[serde(
        rename = "codexAppDreamSkinWallpaperBlur",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_dream_skin_wallpaper_blur"
    )]
    pub codex_app_dream_skin_wallpaper_blur: Option<u8>,
    /// 皮肤壁纸缩放比例（#3234）：100–200%，None 或 100 表示原始尺寸。
    #[serde(
        rename = "codexAppDreamSkinWallpaperScale",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_dream_skin_wallpaper_scale"
    )]
    pub codex_app_dream_skin_wallpaper_scale: Option<u16>,
    /// 皮肤壁纸水平偏移（#3234）：0–100%，None 表示跟随主题焦点。
    #[serde(
        rename = "codexAppDreamSkinWallpaperOffsetX",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_dream_skin_user_transparency"
    )]
    pub codex_app_dream_skin_wallpaper_offset_x: Option<u8>,
    /// 皮肤壁纸垂直偏移（#3234）：0–100%，None 表示跟随主题焦点。
    #[serde(
        rename = "codexAppDreamSkinWallpaperOffsetY",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_dream_skin_user_transparency"
    )]
    pub codex_app_dream_skin_wallpaper_offset_y: Option<u8>,
    #[serde(rename = "codexGoalsEnabled", default)]
    pub codex_goals_enabled: bool,
    /// 「工作位置：WSL」配置同步，默认关闭（#3235）。
    #[serde(rename = "codexWslSync", default)]
    pub codex_wsl_sync: CodexWslSyncSettings,
    #[serde(rename = "weixinConnectEnabled", default)]
    pub weixin_connect_enabled: bool,
    #[serde(
        rename = "weixinConnectBaseUrl",
        default = "default_weixin_connect_base_url"
    )]
    pub weixin_connect_base_url: String,
    #[serde(rename = "weixinConnectToken", default)]
    pub weixin_connect_token: String,
    #[serde(rename = "weixinConnectAccountId", default)]
    pub weixin_connect_account_id: String,
    #[serde(rename = "weixinConnectAllowFrom", default)]
    pub weixin_connect_allow_from: String,
    #[serde(rename = "weixinConnectAllowOutboundAttachments", default)]
    pub weixin_connect_allow_outbound_attachments: bool,
    #[serde(rename = "weixinConnectOutboundScope", default)]
    pub weixin_connect_outbound_scope: crate::connect::outbound::OutboundScope,
    #[serde(rename = "weixinConnectRouteTag", default)]
    pub weixin_connect_route_tag: String,
    #[serde(rename = "weixinConnectWorkDir", default)]
    pub weixin_connect_work_dir: String,
    #[serde(rename = "weixinConnectModel", default)]
    pub weixin_connect_model: String,
    #[serde(rename = "weixinConnectReasoningEffort", default)]
    pub weixin_connect_reasoning_effort: String,
    #[serde(rename = "weixinConnectProjectId", default)]
    pub weixin_connect_project_id: String,
    #[serde(
        rename = "weixinConnectSandbox",
        default = "default_weixin_connect_sandbox"
    )]
    pub weixin_connect_sandbox: String,
    #[serde(rename = "weixinConnectCodexPath", default)]
    pub weixin_connect_codex_path: String,
    /// 扫码绑定的本人（微信 ilink_user_id）：只有本人能在微信里用加加、审批。
    #[serde(rename = "weixinConnectLinkedUserId", default)]
    pub weixin_connect_linked_user_id: String,
    /// 微信联系人没自己选过模式时用哪种：`jiajia`（加加，默认）或 `direct`（直连 Codex 会话）。
    #[serde(
        rename = "weixinConnectDefaultMode",
        default = "default_weixin_connect_mode"
    )]
    pub weixin_connect_default_mode: String,
    /// 加加的事件（等审批、出错、跑完）在没在对话时也推到微信。默认关。
    #[serde(rename = "weixinConnectPushToWeixin", default)]
    pub weixin_connect_push_to_weixin: bool,
    #[serde(rename = "relayBaseUrl", default = "default_relay_base_url")]
    pub relay_base_url: String,
    #[serde(rename = "relayApiKey", default)]
    pub relay_api_key: String,
    #[serde(rename = "relayProfiles", default = "default_relay_profiles")]
    pub relay_profiles: Vec<RelayProfile>,
    /// 本机配置只自动导入一次，删除或重命名后不再补回。
    #[serde(rename = "localConfigProviderImported", default)]
    pub local_config_provider_imported: bool,
    #[serde(rename = "relayCommonConfigContents", default)]
    pub relay_common_config_contents: String,
    #[serde(rename = "relayPreserveNonproviderSettings", default)]
    pub relay_preserve_nonprovider_settings: bool,
    #[serde(rename = "relayContextConfigContents", default)]
    pub relay_context_config_contents: String,
    #[serde(rename = "activeRelayId", default = "default_active_relay_id")]
    pub active_relay_id: String,
    #[serde(rename = "aggregateRelayProfiles", default)]
    pub aggregate_relay_profiles: Vec<AggregateRelayProfile>,
    #[serde(rename = "activeAggregateRelayId", default)]
    pub active_aggregate_relay_id: String,
    #[serde(rename = "relayTestModel", default = "default_relay_test_model")]
    pub relay_test_model: String,
    /// 「请求避震」（协议代理自动重试）：200 流内的过载/容量错误，以及用户在
    /// `protocolProxyAutoRetryStatusCodes` 里勾选的 HTTP 错误，先在本地代理内部
    /// 退避重试，不立刻把错误交给 Agent。只影响经过本地服务 / 本地协议代理的请求。
    ///
    /// 默认关闭（2.9.0 移除、#3336 恢复时定下）：关着时上游错误照旧交给 Codex 自己的
    /// `request_max_retries` / `stream_max_retries`。旧 settings.json 里显式存过的值照常读入、
    /// 保存时保留。只对当前这一个候选模型退避；网关模式下这个模型 / Key 已冷却、
    /// 上游明确额度耗尽或登录失效时不重试（#3229）。
    #[serde(rename = "protocolProxyAutoRetry", default)]
    pub protocol_proxy_auto_retry: bool,
    /// 最多自动重试次数（不含首次请求）。0 表示不限制次数，仍受累计退避等待上限约束。
    #[serde(
        rename = "protocolProxyAutoRetryMaxAttempts",
        default = "default_protocol_proxy_auto_retry_max_attempts"
    )]
    pub protocol_proxy_auto_retry_max_attempts: u32,
    /// 旧配置里 `protocolProxyAutoRetryMaxAttempts: 0` 曾表示不重试。
    /// 语义版本缺失时保留这个旧行为；新版本设置中的 0 表示不限次数。
    #[serde(
        rename = "protocolProxyAutoRetryAttemptsVersion",
        default
    )]
    pub protocol_proxy_auto_retry_attempts_version: u32,
    /// 首次重试退避基准；之后按 2 倍指数增长并加入 50%~100% 随机抖动，单次上限 30 秒。
    #[serde(
        rename = "protocolProxyAutoRetryIntervalSeconds",
        default = "default_protocol_proxy_auto_retry_interval_seconds"
    )]
    pub protocol_proxy_auto_retry_interval_seconds: u64,
    /// 单个请求自动重试的累计退避等待上限（秒），不含每次上游请求耗时。
    #[serde(
        rename = "protocolProxyAutoRetryTotalWaitSeconds",
        default = "default_protocol_proxy_auto_retry_total_wait_seconds"
    )]
    pub protocol_proxy_auto_retry_total_wait_seconds: u64,
    /// 上游直接返回这些 HTTP 状态码时由代理退避重发（Retry-After 优先），
    /// 与重试次数和累计退避等待上限共用。默认空列表：HTTP 错误一律直接交给 Codex，
    /// 需要的用户自行加入 429 等（issue #2653）。
    #[serde(
        rename = "protocolProxyAutoRetryStatusCodes",
        default = "default_protocol_proxy_auto_retry_status_codes",
        deserialize_with = "deserialize_protocol_proxy_auto_retry_status_codes"
    )]
    pub protocol_proxy_auto_retry_status_codes: Vec<u16>,
    /// 过载错误处理模式：
    /// - `streaming`（默认，流式；推理/工具调用参数先缓冲，首段可见输出后再等
    ///   `protocolProxyAutoRetryCommitDelayMs`，窗口内仍由代理重试）；
    /// - `streaming-legacy`（旧流式：遇到第一个输出事件立即提交，不再为工具
    ///   参数或首字窗口缓冲）；
    /// - `buffered`（整段缓冲后转发；任何时点的过载都由代理重试，但失去流式）。
    #[serde(
        rename = "protocolProxyAutoRetryMode",
        default = "default_protocol_proxy_auto_retry_mode"
    )]
    pub protocol_proxy_auto_retry_mode: String,
    /// 流式避震的「首字提交延迟」：出现第一段可见输出后，代理继续缓冲多少毫秒
    /// 再交给 Codex。窗口内遇到容量/过载错误仍可丢弃重试；0 表示一出现可见输出
    /// 就提交。推理与工具调用参数阶段本来就不向客户端提交，不占这个延迟，所以
    /// 工具调用可以整项缓冲到完成后再提交。注意 `streaming-legacy` 模式忽略该
    /// 字段，始终保持旧行为。
    #[serde(
        rename = "protocolProxyAutoRetryCommitDelayMs",
        default = "default_protocol_proxy_auto_retry_commit_delay_ms"
    )]
    pub protocol_proxy_auto_retry_commit_delay_ms: u64,
    /// 目录外模型名映射（#1183 / #1446 / #1457）：Codex 客户端的自动审查
    /// （codex-auto-review）与标题/摘要等后台任务固定使用 gpt-* 等内部模型名，
    /// 不经用户选模；第三方上游没有这些名字，原样转发只会得到
    /// 「No available channel / 模型不存在」类错误，还可能按失败重试持续消耗额度。
    /// 开启后，本地协议代理把「不在当前供应商公布模型集里的请求模型」改写为
    /// 该供应商的默认模型再转发；在公布集合里的模型（含用户显式配置的 gpt-*）
    /// 不受影响。官方登录（未混入 API）与聚合供应商不适用本映射。
    /// 供应商配置了自动审批模型（autoReviewModel）时，codex-auto-review 仍按其改写。
    /// 默认关闭（opt-in）：开启会改写用户手填但没写进 model_list 的模型，不能静默生效。
    #[serde(rename = "protocolProxyMapUnlistedModels", default)]
    pub protocol_proxy_map_unlisted_models: bool,
    /// 本地协议代理（helper）单次 HTTP 请求体上限，单位 MiB。
    ///
    /// 默认 128 MiB：1M 上下文窗口的长会话（带截图历史）实测请求体可到 ~50 MB，
    /// 旧的 32 MiB 硬上限会让长会话直接返回 413 并中断对话。范围 32~512 MiB；
    /// 环境变量 `CODEX_PLUS_MAX_HTTP_BODY_BYTES`（字节）仍可覆盖本设置。
    #[serde(
        rename = "helperMaxRequestBodyMib",
        default = "default_helper_max_request_body_mib"
    )]
    pub helper_max_request_body_mib: u32,
    /// 按工具分区的配置。`tools.codex` 是上面那批扁平字段的镜像（写盘时同步），
    /// 其它工具（Grok / 后续工具）只存在这里。见 `crate::tools`。
    #[serde(rename = "tools", default)]
    pub tools: BTreeMap<ToolId, ToolConfig>,
    /// UI 顶栏当前聚焦的工具。只影响管理器的展示，不影响 Codex 的启动配置。
    #[serde(rename = "activeTool", default)]
    pub active_tool: ToolId,
}

impl Default for BackendSettings {
    fn default() -> Self {
        Self {
            settings_revision: String::new(),
            dictation: DictationSettings::default(),
            web_search: WebSearchSettings::default(),
            codex_app_path: String::new(),
            codex_app_auto_takeover: false,
            codex_app_auto_takeover_when_active: default_auto_takeover_when_active(),
            codex_extra_args: Vec::new(),
            codex_launch_proxy: String::new(),
            codex_browser_proxy_enabled: false,
            network_proxy_mode: NetworkProxyMode::System,
            network_proxy_url: String::new(),
            network_proxy_no_proxy: String::new(),
            provider_sync_enabled: false,
            session_index_repair_enabled: default_session_index_repair_enabled(),
            session_source_rules: Vec::new(),
            session_retention_policies: Vec::new(),
            thread_model_follow_switch_enabled: false,
            keep_projects_without_account: false,
            chatgpt_compat_enabled: false,
            chatgpt_compat_restore: false,
            chatgpt_compat_name: String::new(),
            chatgpt_compat_username: String::new(),
            chatgpt_compat_email: String::new(),
            upstream_stream_header_timeout_secs: None,
            upstream_connect_timeout_secs: default_upstream_connect_timeout_secs(),
            upstream_stream_idle_timeout_secs: default_upstream_stream_idle_timeout_secs(),
            native_auth_selection: None,
            provider_sync_saved_providers: Vec::new(),
            provider_sync_manual_providers: Vec::new(),
            provider_sync_last_selected_provider: String::new(),
            ccs_db_path: String::new(),
            ccs_import_sources: BTreeMap::new(),
            relay_profiles_enabled: true,
            enhancements_enabled: true,
            ui_language: String::new(),
            update_auto_check: true,
            update_auto_download: true,
            update_skipped_version: String::new(),
            update_channel: String::new(),
            update_download_mirror: String::new(),
            codex_app_standalone_quota_unlock: false,
            codex_app_disable_work_view: false,
            codex_app_skip_cloud_session: false,
            codex_app_plugin_marketplace_unlock: true,
            codex_app_model_whitelist_unlock: true,
            codex_app_session_delete: true,
            codex_app_session_delete_skip_confirm: false,
            codex_app_side_chat_save: false,
            codex_app_markdown_export: true,
            codex_app_usage_status_line: true,
            usage_history_enabled: false,
            usage_execution_detail_consent: false,
            usage_history_storage_mib: default_usage_history_storage_mib(),
            usage_history_precise_days: default_usage_history_precise_days(),
            codex_app_proxy_request_status: true,
            claude_desktop_local: ClaudeLocalSettings::default(),
            claude_app_auto_takeover: false,
            claude_app_voice_input: true,
            claude_app_localization: true,
            claude_app_extensions: false,
            claude_app_computer_use: false,
            claude_app_bash_timeout: ClaudeBashTimeoutSettings::default(),
            claude_enhance_delivery: None,
            computer_use_approval: default_computer_use_approval(),
            computer_use_mode: default_computer_use_mode(),
            computer_use_pip: true,
            computer_use_package: default_computer_use_package(),
            computer_use_claude_path: String::new(),
            computer_use_claude_mode: default_computer_use_claude_mode(),
            codex_app_paste_fix: false,
            codex_app_prompt_args: true,
            codex_app_slash_skills_bar: true,
            codex_app_force_chinese_locale: default_force_chinese_locale(),
            codex_app_typing_effect: default_typing_effect(),
            codex_app_thread_id_badge: false,
            codex_app_conversation_view: false,
            codex_app_thread_scroll_restore: true,
            codex_app_history_turn_recovery: false,
            codex_app_native_menu_placement: true,
            codex_app_native_browser_require_identification: false,
            codex_app_native_fast_unlock: false,
            codex_app_native_predictions: false,
            codex_app_prediction_manual: false,
            codex_app_prediction_cache: false,
            codex_app_prediction_compact: false,
            codex_app_third_party_reasoning_collapse: false,
            codex_app_offline_auto_review: false,
            codex_app_offline_personal_chat: false,
            codex_app_statsig_overrides: false,
            codex_app_statsig_gate_overrides: BTreeMap::new(),
            codex_app_reported_usage_compaction: false,
            manager_agent_focus: String::new(),
            hidden_sidebar_agents: Vec::new(),
            codex_app_pet_real_mouse_look: false,
            codex_app_activity_overlay_right: false,
            codex_app_capacity_auto_retry: false,
            codex_app_quota_auto_continue: false,
            codex_app_turn_rewind: false,
            codex_app_whale_balance_protocol: default_whale_balance_protocol(),
            codex_app_whale_balance_path: String::new(),
            codex_app_whale_balance_field: String::new(),
            codex_app_whale_balance_currency: default_whale_balance_currency(),
            codex_app_whale_balance_scale: default_whale_balance_scale(),
            agent_pet: AgentPetSettings::default(),
            codex_app_stepwise_enabled: false,
            codex_app_stepwise_generation_mode: default_stepwise_generation_mode(),
            codex_app_answer_outline_enabled: false,
            codex_app_stepwise_direct_send: false,
            codex_app_stepwise_base_url: String::new(),
            codex_app_stepwise_api_key: String::new(),
            codex_app_stepwise_api_key_env: default_stepwise_api_key_env(),
            codex_app_stepwise_protocol: default_stepwise_protocol(),
            codex_app_stepwise_model: String::new(),
            codex_app_stepwise_max_items: default_stepwise_max_items(),
            codex_app_stepwise_max_input_chars: default_stepwise_max_input_chars(),
            codex_app_stepwise_max_output_tokens: default_stepwise_max_output_tokens(),
            codex_app_stepwise_timeout_ms: default_stepwise_timeout_ms(),
            codex_app_image_overlay_enabled: false,
            codex_app_image_overlay_path: String::new(),
            codex_app_image_overlay_opacity: default_image_overlay_opacity(),
            codex_app_image_overlay_fit_mode: default_image_overlay_fit_mode(),
            codex_app_dream_skin_installed: None,
            codex_app_dream_skin_enabled: false,
            codex_app_dream_skin_paused: false,
            codex_app_dream_skin_builtin_hidden: false,
            codex_app_dream_skin_theme: default_dream_skin_theme(),
            codex_app_dream_skin_theme_config: DreamSkinThemeConfig::default(),
            codex_app_dream_skin_image_path: String::new(),
            codex_app_dream_skin_user_transparency: None,
            codex_app_dream_skin_wallpaper_blur: None,
            codex_app_dream_skin_wallpaper_scale: None,
            codex_app_dream_skin_wallpaper_offset_x: None,
            codex_app_dream_skin_wallpaper_offset_y: None,
            codex_goals_enabled: false,
            codex_wsl_sync: CodexWslSyncSettings::default(),
            weixin_connect_enabled: false,
            weixin_connect_base_url: default_weixin_connect_base_url(),
            weixin_connect_token: String::new(),
            weixin_connect_account_id: String::new(),
            weixin_connect_allow_from: String::new(),
            weixin_connect_allow_outbound_attachments: false,
            weixin_connect_outbound_scope: Default::default(),
            weixin_connect_route_tag: String::new(),
            weixin_connect_work_dir: String::new(),
            weixin_connect_model: String::new(),
            weixin_connect_reasoning_effort: String::new(),
            weixin_connect_project_id: String::new(),
            weixin_connect_sandbox: default_weixin_connect_sandbox(),
            weixin_connect_codex_path: String::new(),
            weixin_connect_linked_user_id: String::new(),
            weixin_connect_default_mode: default_weixin_connect_mode(),
            weixin_connect_push_to_weixin: false,
            relay_base_url: default_relay_base_url(),
            relay_api_key: String::new(),
            relay_profiles: default_relay_profiles(),
            local_config_provider_imported: false,
            relay_common_config_contents: String::new(),
            relay_preserve_nonprovider_settings: false,
            relay_context_config_contents: String::new(),
            active_relay_id: default_active_relay_id(),
            aggregate_relay_profiles: Vec::new(),
            active_aggregate_relay_id: String::new(),
            relay_test_model: default_relay_test_model(),
            protocol_proxy_auto_retry: false,
            protocol_proxy_auto_retry_max_attempts:
                default_protocol_proxy_auto_retry_max_attempts(),
            protocol_proxy_auto_retry_attempts_version:
                PROTOCOL_PROXY_AUTO_RETRY_ATTEMPTS_VERSION,
            protocol_proxy_auto_retry_interval_seconds:
                default_protocol_proxy_auto_retry_interval_seconds(),
            protocol_proxy_auto_retry_total_wait_seconds:
                default_protocol_proxy_auto_retry_total_wait_seconds(),
            protocol_proxy_auto_retry_status_codes:
                default_protocol_proxy_auto_retry_status_codes(),
            protocol_proxy_auto_retry_mode: default_protocol_proxy_auto_retry_mode(),
            protocol_proxy_auto_retry_commit_delay_ms:
                default_protocol_proxy_auto_retry_commit_delay_ms(),
            protocol_proxy_map_unlisted_models: false,
            helper_max_request_body_mib: default_helper_max_request_body_mib(),
            tools: BTreeMap::new(),
            active_tool: ToolId::Codex,
        }
    }
}

impl BackendSettings {
    /// 新设备导入时也需要给归一化、授权字段和工具分片留出实际的落盘空间。
    pub fn validate_backup_size(&self) -> anyhow::Result<()> {
        let fresh = settings_to_object(&BackendSettings::default());
        SettingsStore::serialize_for_save(self, &fresh, &[]).map(drop)
    }

    pub fn dream_skin_installed(&self) -> bool {
        // 兼容已发布的增强开关和旧版换肤链接：显式启用本身也表示用户选择了皮肤。
        self.codex_app_dream_skin_enabled || self.codex_app_dream_skin_installed.unwrap_or_else(|| {
            self.codex_app_dream_skin_paused
                || !self.codex_app_dream_skin_image_path.trim().is_empty()
                || self.codex_app_dream_skin_theme != default_dream_skin_theme()
                || self.codex_app_dream_skin_theme_config != DreamSkinThemeConfig::default()
        })
    }

    pub fn native_model_modules_requested(&self) -> bool {
        self.enhancements_enabled && (self.codex_app_native_fast_unlock
            || self.codex_app_native_predictions)
    }

    /// 当前设置对应的本地代理请求体上限（字节），已夹取到 32~512 MiB。
    pub fn helper_max_request_body_bytes(&self) -> usize {
        clamp_helper_max_request_body_mib(self.helper_max_request_body_mib) as usize * 1024 * 1024
    }

    pub fn active_relay_profile(&self) -> RelayProfile {
        if self.active_relay_id == default_active_relay_id()
            && self.relay_profiles.len() == 1
            && self.relay_profiles[0] == RelayProfile::default()
            && (!self.relay_api_key.is_empty() || self.relay_base_url != default_relay_base_url())
        {
            return RelayProfile {
                id: default_active_relay_id(),
                name: "默认中转".to_string(),
                model: String::new(),
                base_url: if self.relay_base_url.is_empty() {
                    default_relay_base_url()
                } else {
                    self.relay_base_url.clone()
                },
                upstream_base_url: if self.relay_base_url.is_empty() {
                    default_relay_base_url()
                } else {
                    self.relay_base_url.clone()
                },
                api_key: self.relay_api_key.clone(),
                api_keys: Vec::new(),
                active_api_key_id: String::new(),
                protocol: RelayProtocol::Responses,
                relay_mode: RelayMode::MixedApi,
                official_mix_api_key: true,
                inactive_mixed_api: None,
                official_account_ref: String::new(),
                no_auth: false,
                hide_official_usage_alert: false,
                test_model: String::new(),
                config_contents: String::new(),
                auth_contents: String::new(),
                use_common_config: true,
                context_window: String::new(),
                auto_compact_limit: String::new(),
                model_insert_mode: RelayModelInsertMode::Patch,
                model_list: String::new(),
                model_windows: String::new(),
                model_auto_compact: String::new(),
                model_metadata: String::new(),
                model_vlm: String::new(),
                vlm_api_key: String::new(),
                vlm_model: String::new(),
                vlm_base_url: String::new(),
                vlm_provider_id: String::new(),
                vlm_protocol: String::new(),
                vlm_image_encoding: String::new(),
                image_compress: Default::default(),
            zstd_request_compression: false,
            compaction_model: String::new(),
                user_agent: String::new(),
                sub2api_enabled: false,
                sub2api_multiplier: String::new(),
                model_routes: Vec::new(),
                custom_headers: Vec::new(),
                standard_openai_protocol: false,
                web_search_history_compat: false,
                local_compaction_prompt_at_end: false,
                text_compaction: false,
                trust_upstream_catalog_lite: false,
                strict_responses_reasoning: false,
                strip_image_generation_tool: false,
                strip_responses_image_detail: false,
                strip_responses_output_encrypted_content: false,
                disable_tool_search: false,
                pure_api_image_generation: false,
                auto_review_model: String::new(),
                multi_agent: String::new(),
                anthropic_auth_header: String::new(),
                anthropic_max_tokens: 0,
                anthropic_prompt_cache: true,
                anthropic_impersonate_claude_code: false,
                anthropic_thinking_mode: String::new(),
                gateway_proxy: None,
                gateway_proxy_no_proxy: None,
                gateway_key_scope: None,
                accounts: Vec::new(),
                model_protocols: BTreeMap::new(),
                direct_only: false,
                account_id: String::new(),
            };
        }

        if let Some(profile) = self
            .relay_profiles
            .iter()
            .find(|profile| profile.id == self.active_relay_id)
        {
            return profile.clone();
        }

        RelayProfile {
            id: if self.active_relay_id.is_empty() {
                default_active_relay_id()
            } else {
                self.active_relay_id.clone()
            },
            name: "默认中转".to_string(),
            model: String::new(),
            base_url: if self.relay_base_url.is_empty() {
                default_relay_base_url()
            } else {
                self.relay_base_url.clone()
            },
            upstream_base_url: if self.relay_base_url.is_empty() {
                default_relay_base_url()
            } else {
                self.relay_base_url.clone()
            },
            api_key: self.relay_api_key.clone(),
            api_keys: Vec::new(),
            active_api_key_id: String::new(),
            protocol: RelayProtocol::Responses,
            relay_mode: RelayMode::Official,
            official_mix_api_key: false,
            inactive_mixed_api: None,
            official_account_ref: String::new(),
            no_auth: false,
            hide_official_usage_alert: false,
            test_model: String::new(),
            config_contents: String::new(),
            auth_contents: String::new(),
            use_common_config: true,
            context_window: String::new(),
            auto_compact_limit: String::new(),
            model_insert_mode: RelayModelInsertMode::Patch,
            model_list: String::new(),
            model_windows: String::new(),
            model_auto_compact: String::new(),
            model_metadata: String::new(),
            model_vlm: String::new(),
            vlm_api_key: String::new(),
            vlm_model: String::new(),
            vlm_base_url: String::new(),
            vlm_provider_id: String::new(),
            vlm_protocol: String::new(),
            vlm_image_encoding: String::new(),
            image_compress: Default::default(),
            zstd_request_compression: false,
            compaction_model: String::new(),
            user_agent: String::new(),
            sub2api_enabled: false,
            sub2api_multiplier: String::new(),
            model_routes: Vec::new(),
            custom_headers: Vec::new(),
            standard_openai_protocol: false,
            web_search_history_compat: false,
            local_compaction_prompt_at_end: false,
            text_compaction: false,
            trust_upstream_catalog_lite: false,
            strict_responses_reasoning: false,
            strip_image_generation_tool: false,
            strip_responses_image_detail: false,
            strip_responses_output_encrypted_content: false,
            disable_tool_search: false,
            pure_api_image_generation: false,
            auto_review_model: String::new(),
            multi_agent: String::new(),
            anthropic_auth_header: String::new(),
            anthropic_max_tokens: 0,
            anthropic_prompt_cache: true,
            anthropic_impersonate_claude_code: false,
            anthropic_thinking_mode: String::new(),
            gateway_proxy: None,
            gateway_proxy_no_proxy: None,
            gateway_key_scope: None,
            accounts: Vec::new(),
            model_protocols: BTreeMap::new(),
            direct_only: false,
            account_id: String::new(),
        }
    }

    pub fn active_aggregate_relay_profile(&self) -> Option<AggregateRelayProfile> {
        let active_relay = self
            .relay_profiles
            .iter()
            .find(|profile| profile.id == self.active_relay_id)?;
        if active_relay.relay_mode != RelayMode::Aggregate {
            return None;
        }

        let active_aggregate_id = if self.active_aggregate_relay_id.trim().is_empty() {
            active_relay.id.as_str()
        } else {
            self.active_aggregate_relay_id.trim()
        };

        if active_aggregate_id != active_relay.id {
            return None;
        }

        self.aggregate_relay_profiles
            .iter()
            .find(|profile| profile.id == active_aggregate_id)
            .cloned()
    }

    pub fn uses_managed_session_connection(&self) -> bool {
        self.relay_profiles_enabled && self.active_aggregate_relay_profile().is_some_and(|profile| {
            profile.session_provider == RelaySessionProvider::Custom && !profile.sync_default_member_login
        })
    }

    pub fn active_relay_session_provider(&self) -> RelaySessionProvider {
        if let Some(profile) = self.active_aggregate_relay_profile() {
            return profile.session_provider;
        }
        if self
            .active_relay_profile()
            .config_contents
            .parse::<DocumentMut>()
            .ok()
            .is_some_and(|doc| {
                doc.get("model_provider")
                    .and_then(Item::as_str)
                    .map(str::trim)
                    .is_some_and(|provider| provider == "openai")
            })
        {
            RelaySessionProvider::Openai
        } else {
            RelaySessionProvider::Custom
        }
    }

    pub fn active_relay_transport_uses_protocol_proxy(&self) -> bool {
        if self.active_aggregate_relay_profile().is_some() {
            return true;
        }
        let profile = self.active_relay_profile();
        profile.requires_protocol_proxy_conversion() || profile.requires_local_forwarding()
    }

    pub fn active_relay_uses_protocol_proxy(&self) -> bool {
        self.active_relay_transport_uses_protocol_proxy()
            || self.active_relay_session_provider() == RelaySessionProvider::Openai
    }
}

pub fn default_typing_effect() -> String {
    "off".to_string()
}

pub fn normalize_typing_effect(value: &str) -> String {
    match value {
        "off" | "rainbow" | "fireworks" | "stars" => value.to_string(),
        _ => default_typing_effect(),
    }
}

pub fn default_force_chinese_locale() -> String {
    "off".to_string()
}

pub fn normalize_force_chinese_locale(value: &str) -> String {
    valid_force_chinese_locale(value)
        .map(str::to_owned)
        .unwrap_or_else(default_force_chinese_locale)
}

fn valid_force_chinese_locale(value: &str) -> Option<&str> {
    matches!(value, "off" | "system" | "zh-CN" | "zh-TW").then_some(value)
}

fn parse_force_chinese_locale(value: &Value) -> Option<&str> {
    // 旧版设置文件和仍在运行的旧客户端都使用布尔值，true 表示强制简中。
    match value {
        Value::Bool(true) => Some("zh-CN"),
        Value::Bool(false) => Some("off"),
        _ => value.as_str().and_then(valid_force_chinese_locale),
    }
}

pub fn default_stepwise_api_key_env() -> String {
    "CODEX_STEPWISE_API_KEY".to_string()
}

pub fn default_stepwise_protocol() -> String {
    "chat_completions".to_string()
}

pub fn normalize_stepwise_protocol(value: &str) -> String {
    match value.trim() {
        "chat_completions" | "responses" | "anthropic_messages" | "auto" => {
            value.trim().to_string()
        }
        _ => default_stepwise_protocol(),
    }
}

pub fn default_stepwise_generation_mode() -> String {
    "auto".to_string()
}

pub fn normalize_stepwise_generation_mode(value: &str) -> String {
    match value.trim() {
        "manual" => "manual".to_string(),
        _ => default_stepwise_generation_mode(),
    }
}

pub fn default_stepwise_max_items() -> u8 {
    4
}

pub fn default_stepwise_max_input_chars() -> u32 {
    6000
}

pub fn default_stepwise_max_output_tokens() -> u32 {
    500
}

pub fn default_stepwise_timeout_ms() -> u64 {
    8000
}

fn default_image_overlay_opacity() -> u8 {
    35
}

fn clamp_image_overlay_opacity(value: u8) -> u8 {
    value.clamp(1, 100)
}

pub fn default_image_overlay_fit_mode() -> String {
    "fit".to_string()
}

fn normalize_image_overlay_fit_mode(value: &str) -> String {
    match value {
        "fill" | "fit" | "stretch" | "tile" | "center" => value.to_string(),
        _ => default_image_overlay_fit_mode(),
    }
}

pub fn default_dream_skin_theme() -> String {
    "pink".to_string()
}

fn default_dream_skin_schema_version() -> u8 {
    1
}

fn default_dream_skin_id() -> String {
    "dream-neutral".to_string()
}

fn default_dream_skin_name() -> String {
    "Dream Skin".to_string()
}

pub fn resolve_dream_skin_style_preset(id: &str, style_preset: &str) -> String {
    let style_preset = style_preset.trim();
    if !style_preset.is_empty() && style_preset != "dream-original" {
        return style_preset.to_string();
    }

    match id.trim() {
        "caishen-lite" => "caishen-lite",
        "caishen-max" => "caishen-max",
        "caishen-readable" => "caishen-readable",
        "export-night" => "export-night",
        "global-founder-bright" => "global-founder-bright",
        "mythic-guardian-noir" => "mythic-guardian-noir",
        "codex-snow-skin" => "codex-snow",
        "glass-vision" => "glass-vision",
        "preset-midnight-aurora" => "midnight-aurora",
        "preset-amber-dusk" => "amber-dusk",
        "preset-forest-mist" => "forest-mist",
        "preset-cyber-neon" => "cyber-neon",
        "preset-sakura-dawn" => "sakura-dawn",
        _ => "dream-original",
    }
    .to_string()
}

fn default_dream_skin_brand_subtitle() -> String {
    "CODEX DREAM SKIN".to_string()
}

#[cfg(windows)]
fn default_dream_skin_tagline() -> String {
    "把柔光与玫瑰带进今天的工作台。".to_string()
}

#[cfg(not(windows))]
fn default_dream_skin_tagline() -> String {
    "把喜欢的画面变成可交互的 Codex 工作台。".to_string()
}

fn default_dream_skin_project_prefix() -> String {
    "选择项目 · ".to_string()
}

fn default_dream_skin_project_label() -> String {
    "◉  选择项目".to_string()
}

#[cfg(windows)]
fn default_dream_skin_status_text() -> String {
    "DREAM SKIN ONLINE".to_string()
}

#[cfg(not(windows))]
fn default_dream_skin_status_text() -> String {
    "THEME ONLINE".to_string()
}

#[cfg(windows)]
fn default_dream_skin_quote() -> String {
    "MAKE SOMETHING WONDERFUL".to_string()
}

#[cfg(not(windows))]
fn default_dream_skin_quote() -> String {
    "Make something wonderful".to_string()
}

fn normalize_dream_skin_theme(value: &str) -> String {
    match value.trim() {
        "pink" | "luckyGod" | "redWhite" | "clearGlass" | "inspiration" | "purpleNight"
        | "miku" | "blackGold" => value.trim().to_string(),
        _ => default_dream_skin_theme(),
    }
}

pub fn clamp_stepwise_max_items(value: u8) -> u8 {
    value.min(6)
}

pub fn clamp_stepwise_max_input_chars(value: u32) -> u32 {
    value.clamp(1000, 24000)
}

pub fn clamp_stepwise_max_output_tokens(value: u32) -> u32 {
    value.clamp(100, 4000)
}

pub fn clamp_stepwise_timeout_ms(value: u64) -> u64 {
    value.clamp(1000, 60000)
}

pub fn default_true() -> bool {
    true
}

/// 「启动前修复会话索引」默认开：纯增量补投影，不修配置、不动 provider。
/// 只有用户显式关掉才停（issue #2846 把「修复历史会话」和「供应商同步」拆开后，
/// 关掉 provider sync 不该连索引修复也一起停）。
fn default_session_index_repair_enabled() -> bool {
    true
}

/// 「疑似有人在用」的默认策略：先不动，等空闲或用户手动触发。
pub fn default_auto_takeover_when_active() -> String {
    crate::auto_takeover::ActivePolicy::Defer.as_str().to_string()
}

/// Computer Use 审批默认放行：与既有行为一致，升级不改变已有用户的使用方式。
pub fn default_computer_use_approval() -> String {
    "auto".to_string()
}

/// Computer Use 默认用 JS（cua_repl）：与 Codex 当前主要的 CU 路径一致，
/// 自带完整使用说明与确认规则，并能用 paste 输入中文。离散工具需要用户主动切换。
fn default_whale_balance_protocol() -> String {
    "auto".to_string()
}

fn default_whale_balance_currency() -> String {
    "USD".to_string()
}

fn default_whale_balance_scale() -> f64 {
    1.0
}

pub fn default_computer_use_mode() -> String {
    "js".to_string()
}

/// Computer Use 默认使用 Codex（ChatGPT.app）运行时，保持既有用户行为不变。
pub fn default_computer_use_package() -> String {
    "codex".to_string()
}

/// Claude Desktop Computer Use 默认以「后台控制」启动，和官方 Claude Desktop 一致。
pub fn default_computer_use_claude_mode() -> String {
    "background".to_string()
}

pub fn default_relay_base_url() -> String {
    String::new()
}

fn default_weixin_connect_base_url() -> String {
    crate::connect::DEFAULT_WEIXIN_BASE_URL.to_string()
}

fn default_weixin_connect_sandbox() -> String {
    "read-only".to_string()
}

fn default_weixin_connect_mode() -> String {
    "jiajia".to_string()
}

pub fn default_active_relay_id() -> String {
    "default".to_string()
}

pub fn default_relay_test_model() -> String {
    "gpt-5.4-mini".to_string()
}

/// 协议代理默认最多自动重试 5 次：2+4+8+16+30 秒封顶，合计约 60 秒。
pub fn default_protocol_proxy_auto_retry_max_attempts() -> u32 {
    5
}

/// `protocolProxyAutoRetryMaxAttempts` 的当前语义版本。版本 0 / 缺失表示旧配置，
/// 当时 0 次重试代表禁用重试；版本 1 起 0 表示不限次数（累计等待仍受单独上限约束）。
pub const PROTOCOL_PROXY_AUTO_RETRY_ATTEMPTS_VERSION: u32 = 1;

pub fn clamp_protocol_proxy_auto_retry_max_attempts(value: u32) -> u32 {
    value.min(20)
}

pub fn default_protocol_proxy_auto_retry_interval_seconds() -> u64 {
    2
}

pub fn clamp_protocol_proxy_auto_retry_interval_seconds(value: u64) -> u64 {
    value.min(30)
}

pub const PROTOCOL_PROXY_AUTO_RETRY_TOTAL_WAIT_SECONDS_MAX: u64 = 3_600;

pub fn default_protocol_proxy_auto_retry_total_wait_seconds() -> u64 {
    120
}

pub fn clamp_protocol_proxy_auto_retry_total_wait_seconds(value: u64) -> u64 {
    value.clamp(1, PROTOCOL_PROXY_AUTO_RETRY_TOTAL_WAIT_SECONDS_MAX)
}

/// 默认不重试任何 HTTP 状态码：HTTP 错误重试曾按使用反馈整体下线（bd4e90d1），
/// 现在改为由用户按需选择，升级不改变既有行为。
pub fn default_protocol_proxy_auto_retry_status_codes() -> Vec<u16> {
    Vec::new()
}

/// 只保留 400~599 的错误码，去重排序，最多 20 个；成功码与非法值直接丢弃。
pub fn normalize_protocol_proxy_auto_retry_status_codes(values: &[u64]) -> Vec<u16> {
    let mut codes: Vec<u16> = values
        .iter()
        .filter(|code| (400..=599).contains(*code))
        .map(|code| *code as u16)
        .collect();
    codes.sort_unstable();
    codes.dedup();
    codes.truncate(20);
    codes
}

/// 手改的 settings.json 可能写进字符串、负数或超出 u16 的值；
/// 这里逐项容错，不能让一个坏值把整份设置读失败。
fn deserialize_protocol_proxy_auto_retry_status_codes<'de, D>(
    deserializer: D,
) -> Result<Vec<u16>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(Value::Array(items)) = Option::<Value>::deserialize(deserializer)? else {
        return Ok(default_protocol_proxy_auto_retry_status_codes());
    };
    Ok(normalize_protocol_proxy_auto_retry_status_codes(
        &status_code_values(&items),
    ))
}

fn status_code_values(items: &[Value]) -> Vec<u64> {
    items
        .iter()
        .filter_map(|item| {
            item.as_u64()
                .or_else(|| item.as_str().and_then(|text| text.trim().parse().ok()))
        })
        .collect()
}

pub fn default_protocol_proxy_auto_retry_mode() -> String {
    "streaming".to_string()
}

pub fn normalize_protocol_proxy_auto_retry_mode(value: &str) -> String {
    match value.trim() {
        "buffered" => "buffered".to_string(),
        // 旧版「流式」行为保留为独立选项，方便随时退回。
        "streaming-legacy" => "streaming-legacy".to_string(),
        _ => default_protocol_proxy_auto_retry_mode(),
    }
}

/// 流式避震默认在首段可见输出后再缓冲 1 秒：能覆盖「刚开始吐字上游就过载」
/// 这一大类，首字延迟仍控制在 1 秒内；短回复在 response.completed 到达时
/// 立即提交，不会白等满 1 秒。
pub fn default_protocol_proxy_auto_retry_commit_delay_ms() -> u64 {
    1000
}

pub fn clamp_protocol_proxy_auto_retry_commit_delay_ms(value: u64) -> u64 {
    value.min(10_000)
}

/// 本地协议代理请求体默认上限：128 MiB。
///
/// 依据：1M 上下文窗口的长会话（历史里带 Computer Use 截图）实测请求体约 33 MB
/// 且仍在增长，对应 1M tokens 约 50 MB；旧的 32 MiB 硬上限会在正常长会话里直接
/// 返回 413 并中断对话。128 MiB 给 1M 窗口留出约 2.5 倍余量。
pub const DEFAULT_HELPER_MAX_REQUEST_BODY_MIB: u32 = 128;
/// 请求体上限下限：低于 32 MiB 会误伤正常请求。
pub const MIN_HELPER_MAX_REQUEST_BODY_MIB: u32 = 32;
/// 请求体上限上限：helper 会整段缓冲请求体，再高内存开销不可控。
pub const MAX_HELPER_MAX_REQUEST_BODY_MIB: u32 = 512;

pub const USAGE_HISTORY_MAX_PRECISE_DAYS: u64 = 365;
pub const USAGE_HISTORY_MIN_STORAGE_MIB: u32 = 64;
pub const USAGE_HISTORY_MAX_STORAGE_MIB: u32 = 65_536;

pub const fn default_usage_history_precise_days() -> u64 {
    60
}

pub const fn default_usage_history_storage_mib() -> u32 {
    4096
}

pub fn default_helper_max_request_body_mib() -> u32 {
    DEFAULT_HELPER_MAX_REQUEST_BODY_MIB
}

pub fn clamp_helper_max_request_body_mib(value: u32) -> u32 {
    value.clamp(
        MIN_HELPER_MAX_REQUEST_BODY_MIB,
        MAX_HELPER_MAX_REQUEST_BODY_MIB,
    )
}

/// 模型请求响应头自定义超时的正数下限（秒，与流式默认 120s 一致，防止误填过小值打断长推理）。
pub const MIN_UPSTREAM_HEADER_TIMEOUT_SECS: u64 = 120;
/// 模型请求响应头自定义超时的正数上限（秒，24 小时，避免 `Instant + Duration` 溢出；需要无限等待请显式设为 0）。
pub const MAX_UPSTREAM_HEADER_TIMEOUT_SECS: u64 = 86_400;

/// 归一化模型请求响应头超时配置：`0` 保留表示关闭超时，正数按 `120..=86400` 秒夹取。
pub fn clamp_upstream_header_timeout_secs(secs: u64) -> u64 {
    if secs == 0 {
        0
    } else {
        secs.clamp(
            MIN_UPSTREAM_HEADER_TIMEOUT_SECS,
            MAX_UPSTREAM_HEADER_TIMEOUT_SECS,
        )
    }
}

pub fn default_upstream_connect_timeout_secs() -> u64 {
    5
}

pub fn clamp_upstream_connect_timeout_secs(secs: u64) -> u64 {
    secs.min(300)
}

fn upstream_connect_timeout_from_secs(secs: u64) -> Option<std::time::Duration> {
    let secs = clamp_upstream_connect_timeout_secs(secs);
    (secs > 0).then(|| std::time::Duration::from_secs(secs))
}

pub fn configured_upstream_connect_timeout() -> Option<std::time::Duration> {
    let secs = SettingsStore::default()
        .load()
        .unwrap_or_default()
        .upstream_connect_timeout_secs;
    upstream_connect_timeout_from_secs(secs)
}

pub fn default_upstream_stream_idle_timeout_secs() -> u64 {
    300
}

pub fn clamp_upstream_stream_idle_timeout_secs(secs: u64) -> u64 {
    secs.clamp(30, 3_600)
}

pub fn default_relay_profiles() -> Vec<RelayProfile> {
    vec![RelayProfile::default()]
}

/// 判断一份供应商列表是否退化成了「仅剩默认 profile」。
///
/// 这是 `load` 失败后退回默认设置、再被原样回写磁盘的典型形态。
/// `RelayProfile::default()` 的 id 固定为 `default`，用户手工创建的条目不会长这样。
pub fn is_default_single_profile(profiles: &[RelayProfile]) -> bool {
    profiles.len() == 1 && profiles[0] == RelayProfile::default()
}

pub fn default_aggregate_member_weight() -> u32 {
    1
}

pub fn empty_as_default_stepwise_api_key_env<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // 缺失字段兼容旧设置，显式空串表示地址切换后尚未重新授权环境变量。
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_else(default_stepwise_api_key_env))
}

fn deserialize_typing_effect<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value
        .as_str()
        .map(normalize_typing_effect)
        .unwrap_or_else(default_typing_effect))
}

fn deserialize_force_chinese_locale<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(parse_force_chinese_locale(&value)
        .map(str::to_owned)
        .unwrap_or_else(default_force_chinese_locale))
}

fn deserialize_stepwise_protocol<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?
        .map(|value| normalize_stepwise_protocol(&value))
        .unwrap_or_else(default_stepwise_protocol))
}

fn deserialize_stepwise_generation_mode<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?
        .map(|value| normalize_stepwise_generation_mode(&value))
        .unwrap_or_else(default_stepwise_generation_mode))
}

fn deserialize_image_overlay_opacity<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u8>::deserialize(deserializer)?
        .map(clamp_image_overlay_opacity)
        .unwrap_or_else(default_image_overlay_opacity))
}

fn deserialize_image_overlay_fit_mode<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?
        .map(|value| normalize_image_overlay_fit_mode(&value))
        .unwrap_or_else(default_image_overlay_fit_mode))
}

fn deserialize_dream_skin_theme<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?
        .map(|value| normalize_dream_skin_theme(&value))
        .unwrap_or_else(default_dream_skin_theme))
}

/// 皮肤「壁纸透出」偏好：数字取整并限制在 0–100；null 或不是数字都算跟随主题（None）。
pub fn normalize_dream_skin_user_transparency(value: &Value) -> Option<u8> {
    let number = value.as_f64().filter(|number| number.is_finite())?;
    Some(number.round().clamp(0.0, 100.0) as u8)
}

/// 皮肤壁纸模糊半径（#3234）：限制在 0–24 px。
pub fn normalize_dream_skin_wallpaper_blur(value: &Value) -> Option<u8> {
    let number = value.as_f64().filter(|number| number.is_finite())?;
    Some(number.round().clamp(0.0, 24.0) as u8)
}

/// 皮肤壁纸缩放比例（#3234）：限制在 100–200%。
pub fn normalize_dream_skin_wallpaper_scale(value: &Value) -> Option<u16> {
    let number = value.as_f64().filter(|number| number.is_finite())?;
    Some(number.round().clamp(100.0, 200.0) as u16)
}

/// 手改坏的值不能让整份设置读不出来：读不懂就当跟随主题。
fn deserialize_dream_skin_user_transparency<'de, D>(deserializer: D) -> Result<Option<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(normalize_dream_skin_user_transparency(&Value::deserialize(deserializer)?))
}

fn deserialize_dream_skin_wallpaper_blur<'de, D>(deserializer: D) -> Result<Option<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(normalize_dream_skin_wallpaper_blur(&Value::deserialize(deserializer)?))
}

fn deserialize_dream_skin_wallpaper_scale<'de, D>(deserializer: D) -> Result<Option<u16>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(normalize_dream_skin_wallpaper_scale(&Value::deserialize(deserializer)?))
}

fn deserialize_stepwise_max_items<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u8>::deserialize(deserializer)?
        .map(clamp_stepwise_max_items)
        .unwrap_or_else(default_stepwise_max_items))
}

fn deserialize_stepwise_max_input_chars<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u32>::deserialize(deserializer)?
        .map(clamp_stepwise_max_input_chars)
        .unwrap_or_else(default_stepwise_max_input_chars))
}

fn deserialize_stepwise_max_output_tokens<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u32>::deserialize(deserializer)?
        .map(clamp_stepwise_max_output_tokens)
        .unwrap_or_else(default_stepwise_max_output_tokens))
}

fn deserialize_stepwise_timeout_ms<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u64>::deserialize(deserializer)?
        .map(clamp_stepwise_timeout_ms)
        .unwrap_or_else(default_stepwise_timeout_ms))
}

// 兼容直接写入 JSON 对象的配置；保存时仍使用原有文本形态。
// 对象里直接写数字的（`{"model-a": 500000}`）转成文本形态里的字符串：窗口、压缩百分比这两张表
// 应用时只认字符串值，原样留着数字会在切换供应商时报「值必须是字符串」。
fn deserialize_json_text<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text,
        Some(Value::Object(mut map)) => {
            for value in map.values_mut() {
                if let Value::Number(number) = value {
                    *value = Value::String(number.to_string());
                }
            }
            Value::Object(map).to_string()
        }
        Some(other) => other.to_string(),
    })
}

fn deserialize_profile_api_key<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

pub fn normalize_codex_extra_args(args: &[String]) -> Vec<String> {
    args.iter()
        .map(|arg| arg.trim())
        .filter(|arg| !arg.is_empty())
        .map(ToString::to_string)
        .collect()
}

#[derive(Debug, Clone)]
pub struct SettingsStore {
    path: PathBuf,
    follows_default: bool,
}

pub fn normalize_provider_sync_provider_list(values: Vec<String>) -> Vec<String> {
    let mut providers = values
        .into_iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty() && !value.chars().any(char::is_control))
        .collect::<Vec<_>>();
    providers.sort();
    providers.dedup();
    providers
}

const RETENTION_POLICIES_KEY: &str = "sessionRetentionPolicies";
// 后端回执绑定完整的已启用策略，前端可见的规则摘要不能单独授权。
const RETENTION_APPROVAL_KEY: &str = "_sessionRetentionApproval";

fn retention_approval(policies: &[SessionRetentionPolicy]) -> Option<String> {
    let enabled: Vec<_> = policies.iter().filter(|policy| policy.enabled).collect();
    (!enabled.is_empty()).then(|| {
        let bytes = serde_json::to_vec(&enabled).expect("serialize approved retention scope");
        format!("{:x}", Sha256::digest(bytes))
    })
}

fn verify_retention_approval(settings: &mut BackendSettings, receipt: Option<&str>) {
    if receipt.is_none()
        || receipt != retention_approval(&settings.session_retention_policies).as_deref()
        || validate_session_retention_policies(
            &settings.session_retention_policies,
            &settings.session_source_rules,
        )
        .is_err()
    {
        for policy in &mut settings.session_retention_policies {
            policy.enabled = false;
            policy.approved_rules_digest = None;
        }
    }
}

fn committed_retention_settings(raw: &Map<String, Value>) -> anyhow::Result<BackendSettings> {
    let mut settings = serde_json::from_value(Value::Object(raw.clone()))?;
    verify_retention_approval(
        &mut settings,
        raw.get(RETENTION_APPROVAL_KEY).and_then(Value::as_str),
    );
    Ok(settings)
}

fn write_retention_fields(
    raw: &mut Map<String, Value>,
    policies: &[SessionRetentionPolicy],
) -> anyhow::Result<()> {
    raw.insert(RETENTION_POLICIES_KEY.into(), serde_json::to_value(policies)?);
    if let Some(approval) = retention_approval(policies) {
        raw.insert(RETENTION_APPROVAL_KEY.into(), Value::String(approval));
    } else {
        raw.remove(RETENTION_APPROVAL_KEY);
    }
    Ok(())
}

fn sync_retention_rules(
    policies: &mut Vec<SessionRetentionPolicy>,
    previous_rules: &[SessionSourceRule],
    next_rules: &[SessionSourceRule],
) -> anyhow::Result<Vec<String>> {
    let disabled = disable_enabled_policies_on_rule_change(policies, previous_rules, next_rules);
    if !disabled.is_empty() {
        remove_orphaned_rule_policies(policies, next_rules);
    }
    validate_session_retention_policies(policies, next_rules)?;
    Ok(disabled)
}

fn generic_retention_policies(
    raw: &Map<String, Value>,
    requested: &[SessionRetentionPolicy],
    next_rules: &[SessionSourceRule],
) -> anyhow::Result<Vec<SessionRetentionPolicy>> {
    let previous = committed_retention_settings(raw)?;
    let mut policies = previous.session_retention_policies;
    validate_session_retention_policies(requested, &previous.session_source_rules)?;
    for policy in requested {
        let committed = policies
            .iter_mut()
            .find(|old| old.group_key == policy.group_key);
        if let Some(committed) = committed {
            let mut disabled = committed.clone();
            disabled.enabled = false;
            disabled.approved_rules_digest = None;
            let mut requested = policy.clone();
            if !requested.enabled
                && requested.approved_rules_digest == committed.approved_rules_digest
            {
                requested.approved_rules_digest = None;
            }
            anyhow::ensure!(
                requested == *committed || requested == disabled,
                "retention_policy_authorization_required"
            );
            *committed = requested;
        } else {
            anyhow::bail!("retention_policy_authorization_required");
        }
    }
    sync_retention_rules(&mut policies, &previous.session_source_rules, next_rules)?;
    Ok(policies)
}

pub(crate) struct SettingsFileLock(File);

/// 用稳定的旁路锁覆盖整个读取、修改、原子替换过程。目标文件的 inode 会在提交时改变。
pub(crate) fn lock_json_file(path: &Path) -> anyhow::Result<SettingsFileLock> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    lock_exclusive_file(&path.with_extension("json.lock"))
}

fn open_lock_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

fn lock_exclusive_file(path: &Path) -> anyhow::Result<SettingsFileLock> {
    let file = open_lock_file(path)?;
    file.lock_exclusive().context("获取设置写锁失败")?;
    Ok(SettingsFileLock(file))
}

pub(crate) fn try_lock_exclusive_file(path: &Path) -> std::io::Result<Option<SettingsFileLock>> {
    let file = open_lock_file(path)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(SettingsFileLock(file))),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => Ok(None),
        Err(error) => Err(error),
    }
}

impl Drop for SettingsFileLock {
    fn drop(&mut self) {
        // 并发启动子进程可能继承句柄；事务结束时主动解锁，不能只等最后一个句柄关闭。
        let _ = FileExt::unlock(&self.0);
    }
}

/// 配置不应承载无界的转义膨胀或文件内容。超限时只报错，不覆盖原文件。
pub const MAX_SETTINGS_FILE_BYTES: usize = 16 * 1024 * 1024;

fn serialize_settings_bounded(value: &impl serde::Serialize) -> anyhow::Result<Vec<u8>> {
    struct BoundedWriter(Vec<u8>);
    impl Write for BoundedWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > MAX_SETTINGS_FILE_BYTES.saturating_sub(self.0.len()) {
                return Err(std::io::Error::other(
                    "settings 超过 16 MiB 上限，原文件未修改",
                ));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = BoundedWriter(Vec::new());
    serde_json::to_writer_pretty(&mut writer, value)?;
    Ok(writer.0)
}

impl Default for SettingsStore {
    fn default() -> Self {
        Self {
            path: crate::paths::default_settings_path(),
            follows_default: true,
        }
    }
}

/// 写锁内生成最终落盘字节，供必须先校验关联文件再对外发布设置的操作使用。
pub(crate) struct SettingsWrite<'a> {
    store: &'a SettingsStore,
    _lock: SettingsFileLock,
}

impl SettingsWrite<'_> {
    pub(crate) fn save_with_prepared_commit(
        &self,
        settings: &BackendSettings,
        prepare: impl FnOnce(&str) -> anyhow::Result<()>,
        publish: impl FnOnce(&str) -> anyhow::Result<()>,
    ) -> anyhow::Result<String> {
        let revision = self.store.check_revision(settings)?;
        let before = self.store.snapshot_raw_bytes()?;
        let bytes = self.store.prepare_save_bytes(settings)?;
        let committed = settings_revision(Some(&bytes));
        prepare(&committed)?;
        // 只有关联文件的发布回调可能让已替换的设置回滚。等待实时配置锁的普通切换
        // 仍可直接使用上一份设置，代理不需要在整个设置写事务期间停发请求。
        let _publishing = lock_exclusive_file(&self.store.path.with_extension("json.publish.lock"))?;
        anyhow::ensure!(
            self.store.revision()? == revision,
            "settings_revision_conflict：准备期间设置已被外部修改"
        );
        atomic_write_secret(&self.store.path, &bytes)?;
        if let Err(error) = publish(&committed) {
            if self.store.revision()? != committed {
                anyhow::bail!("关联产物发布失败：{error}；设置已被外部修改，未覆盖新数据");
            }
            match before {
                Some(bytes) => atomic_write_secret(&self.store.path, &bytes)?,
                None => { fs::remove_file(&self.store.path)?; },
            }
            return Err(error).context("关联产物发布失败，设置已恢复");
        }
        Ok(committed)
    }

    pub(crate) fn apply_then_save<T>(
        &self,
        settings: &BackendSettings,
        apply: impl FnOnce(&BackendSettings) -> anyhow::Result<T>,
        rollback: impl FnOnce(T) -> anyhow::Result<()>,
    ) -> anyhow::Result<(BackendSettings, T)> {
        let previous = self.store.check_revision(settings)?;
        let bytes = self.store.prepare_save_bytes(settings)?;
        let staged = self.store.parse_and_normalize(std::str::from_utf8(&bytes)?)?;
        let applied = apply(&staged)?;
        let commit = || -> anyhow::Result<()> {
            anyhow::ensure!(
                self.store.revision()? == previous,
                "settings_revision_conflict：发布期间设置已被外部修改"
            );
            atomic_write_secret(&self.store.path, &bytes)
        };
        if let Err(error) = commit() {
            if let Err(undo) = rollback(applied) {
                anyhow::bail!("发布设置失败：{error:#}；回滚关联文件失败：{undo:#}");
            }
            return Err(error).context("发布设置失败，已恢复关联文件");
        }
        Ok((staged, applied))
    }
}

thread_local! {
    /// 设置归一化的重入深度，见 [`SettingsStore::load`]。
    static SETTINGS_NORMALIZE_DEPTH: Cell<u32> = const { Cell::new(0) };
}

fn settings_normalize_depth() -> u32 {
    SETTINGS_NORMALIZE_DEPTH.with(Cell::get)
}

/// 归一化作用域：只要还在里面，嵌套的 `SettingsStore::load` 就只解析、不再归一化，
/// 从而打断 `load → normalize → complete_relay_profile_config → load` 的递归。
struct SettingsNormalizeGuard;

impl SettingsNormalizeGuard {
    fn enter() -> Self {
        SETTINGS_NORMALIZE_DEPTH.with(|depth| depth.set(depth.get().saturating_add(1)));
        Self
    }
}

impl Drop for SettingsNormalizeGuard {
    fn drop(&mut self) {
        SETTINGS_NORMALIZE_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

impl SettingsStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path, follows_default: false }
    }

    /// 与设置提交串行绑定，不能让启动时加载的旧授权跨过后续撤销。
    pub fn weixin_outbound_policy(
        &self,
        config: &crate::connect::WeixinConnectConfig,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> anyhow::Result<crate::connect::outbound::OutboundPolicy> {
        let _lock = self.write_lock()?;
        let (settings, outbound_revision) = self.load_outbound_settings()?;
        Ok(crate::connect::outbound::OutboundPolicy::bind_settings(
            self.clone(), config, &settings, &outbound_revision, stop,
        ))
    }

    /// 不读取可能回滚的事务中间值，也不阻塞正在发送附件的异步任务。
    pub(crate) fn try_load_committed(&self) -> anyhow::Result<Option<(BackendSettings, String)>> {
        let file = OpenOptions::new().read(true).write(true).open(self.path.with_extension("json.lock"))?;
        match FileExt::try_lock_shared(&file) {
            Ok(()) => {
                let _lock = SettingsFileLock(file);
                self.ensure_current_path()?;
                self.load_outbound_settings().map(Some)
            }
            Err(error) if error.kind() == fs2::lock_contended_error().kind() => Ok(None),
            Err(error) => Err(error).context("核验微信附件权限时获取设置读锁失败"),
        }
    }

    // 调用方持有同一个设置锁，授权值与 epoch 必须来自同一次已提交快照。
    fn load_outbound_settings(&self) -> anyhow::Result<(BackendSettings, String)> {
        let settings = self.load()?;
        let raw = self.load_raw_object()?;
        let revision = match raw.get("_weixinOutboundRevision") {
            Some(Value::String(revision)) => revision.clone(),
            None => String::new(),
            _ => anyhow::bail!("微信附件授权版本不是字符串"),
        };
        Ok((settings, revision))
    }

    pub(crate) fn write_lock(&self) -> anyhow::Result<SettingsWrite<'_>> {
        let lock = lock_json_file(&self.path)?;
        self.ensure_current_path()?;
        Ok(SettingsWrite { store: self, _lock: lock })
    }

    fn ensure_current_path(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.follows_default || self.path == crate::paths::default_settings_path(),
            "settings_revision_conflict：配置文件路径已更改，请重新加载设置"
        );
        Ok(())
    }

    /// 历史会话修复可能耗时较长。只将同步目标写到锁内读到的最新配置。
    pub fn save_provider_sync_selection(&self, provider: &str) -> anyhow::Result<()> {
        let provider = provider.trim();
        if provider.is_empty() {
            return Ok(());
        }
        anyhow::ensure!(!provider.chars().any(char::is_control), "同步目标无效");
        let _lock = self.write_lock()?;
        let mut raw = self.load_raw_object()?;
        let mut saved: Vec<String> = raw.remove("providerSyncSavedProviders")
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        saved.push(provider.to_owned());
        raw.insert("providerSyncSavedProviders".into(), serde_json::to_value(normalize_provider_sync_provider_list(saved))?);
        raw.insert("providerSyncLastSelectedProvider".into(), Value::String(provider.to_owned()));
        raw.remove("revision");
        let bytes = serialize_settings_bounded(&raw)?;
        atomic_write_secret(&self.path, &bytes)
    }

    pub fn revision(&self) -> anyhow::Result<String> {
        Ok(settings_revision(self.read_contents()?.as_deref().map(str::as_bytes)))
    }

    pub(crate) fn with_current_revision<T>(&self, expected: &str, operation: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        let _lock = self.write_lock()?;
        if self.revision()? != expected { anyhow::bail!("settings_revision_conflict：恢复前设置已更新"); }
        operation()
    }

    /// 读取同一已提交快照的版本和设置；回调不可再次获取设置锁。
    pub fn with_revision_lock<T>(
        &self,
        f: impl FnOnce(&str, &BackendSettings) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let _lock = self.write_lock()?;
        let contents = self.read_contents()?;
        let revision = settings_revision(contents.as_deref().map(str::as_bytes));
        let mut settings = match contents {
            Some(contents) => self.parse_contents(&contents)?,
            None => BackendSettings::default(),
        };
        settings.settings_revision.clone_from(&revision);
        f(&revision, &settings)
    }

    pub fn save_session_retention_policy(
        &self,
        mut policy: SessionRetentionPolicy,
        expected_revision: Option<&str>,
    ) -> anyhow::Result<(Vec<SessionRetentionPolicy>, String)> {
        anyhow::ensure!(
            !policy.enabled || expected_revision.is_some_and(|revision| !revision.is_empty()),
            "settings_revision_conflict：启用自动清理需要确认当前设置版本"
        );
        let settings = self.update_retention_settings(expected_revision, |settings| {
            policy.approved_rules_digest = policy
                .enabled
                .then(|| session_source_rules_match_digest(&settings.session_source_rules));
            if let Some(previous) = settings
                .session_retention_policies
                .iter_mut()
                .find(|previous| previous.group_key == policy.group_key)
            {
                *previous = policy;
            } else {
                settings.session_retention_policies.push(policy);
            }
            Ok(())
        })?;
        Ok((settings.session_retention_policies, settings.settings_revision))
    }

    pub fn save_session_source_rules_and_sync_retention(
        &self,
        rules: Vec<SessionSourceRule>,
        expected_revision: Option<&str>,
    ) -> anyhow::Result<(BackendSettings, Vec<String>)> {
        validate_session_source_rules(&rules)?;
        let mut disabled = Vec::new();
        let settings = self.update_retention_settings(expected_revision, |settings| {
            disabled = sync_retention_rules(
                &mut settings.session_retention_policies,
                &settings.session_source_rules,
                &rules,
            )?;
            settings.session_source_rules = rules;
            Ok(())
        })?;
        Ok((settings, disabled))
    }

    fn update_retention_settings(
        &self,
        expected_revision: Option<&str>,
        edit: impl FnOnce(&mut BackendSettings) -> anyhow::Result<()>,
    ) -> anyhow::Result<BackendSettings> {
        let _lock = self.write_lock()?;
        if let Some(expected) = expected_revision {
            anyhow::ensure!(self.revision()? == expected, "settings_revision_conflict");
        }
        let mut raw = self.load_raw_object()?;
        let mut settings = committed_retention_settings(&raw)?;
        // 来源和清理策略只写自己的字段；返回的配置仍按新版重试语义解释。
        migrate_protocol_proxy_auto_retry_attempts(&mut settings);
        let previous_rules = settings.session_source_rules.clone();
        edit(&mut settings)?;
        validate_session_source_rules(&settings.session_source_rules)?;
        validate_session_retention_policies(
            &settings.session_retention_policies,
            &settings.session_source_rules,
        )?;
        if previous_rules != settings.session_source_rules {
            raw.insert(
                "sessionSourceRules".into(),
                serde_json::to_value(&settings.session_source_rules)?,
            );
        }
        write_retention_fields(&mut raw, &settings.session_retention_policies)?;
        raw.remove("revision");
        let bytes = serialize_settings_bounded(&raw)?;
        atomic_write_secret(&self.path, &bytes)?;
        settings.settings_revision = settings_revision(Some(&bytes));
        Ok(settings)
    }

    fn parse_contents(&self, contents: &str) -> anyhow::Result<BackendSettings> {
        let mut settings: BackendSettings = serde_json::from_str(contents).with_context(|| {
            format!(
                "settings {} 解析失败，拒绝退回默认设置以免覆盖用户配置",
                self.path.display()
            )
        })?;
        migrate_protocol_proxy_auto_retry_attempts(&mut settings);
        if !settings.session_retention_policies.is_empty() {
            #[derive(Deserialize)]
            struct Receipt<'a> {
                #[serde(rename = "_sessionRetentionApproval")]
                approval: Option<&'a str>,
            }
            let receipt = serde_json::from_str::<Receipt<'_>>(contents)
                .ok()
                .and_then(|value| value.approval);
            verify_retention_approval(&mut settings, receipt);
        }
        settings.usage_history_enabled &= settings.usage_execution_detail_consent;
        Ok(settings)
    }

    /// 检查本机历史读取权限及其授权记录，不加载或归一化供应商配置。
    pub fn usage_history_enabled(&self) -> anyhow::Result<bool> {
        match self.read_contents()? {
            Some(contents) => Ok(self.parse_contents(&contents)?.usage_history_enabled),
            None => Ok(BackendSettings::default().usage_history_enabled),
        }
    }

    /// 读取设置。**嵌套调用只解析、不再归一化**。
    ///
    /// 归一化会走到 `complete_relay_profile_config`，它对聚合供应商会回头读全量设置
    /// （拿聚合的 `session_provider`），而它本身又是在 `normalize_settings_config_sections`
    /// 里被调用的——不挡就是 `load → 归一化 → load → …` 无限递归，主线程栈溢出、
    /// 应用启动即崩。触发条件：聚合供应商的 `configContents` 非空（切换供应商时
    /// `backfill_relay_profile_from_live` 会把 live 配置回填进聚合档案）。
    pub fn load(&self) -> anyhow::Result<BackendSettings> {
        self.parse_snapshot(self.read_contents()?)
    }

    pub(crate) async fn load_for_proxy(self) -> anyhow::Result<BackendSettings> {
        tokio::task::spawn_blocking(move || {
            let contents = self.published_contents(true)?;
            self.ensure_current_path()?;
            self.parse_snapshot(contents)
        })
        .await?
    }

    /// 网关持有自己的锁时不能反向等设置发布；直接代理入口可在阻塞线程上等。
    pub(crate) fn published_contents(&self, wait: bool) -> anyhow::Result<Option<String>> {
        let lock = self.path.with_extension("json.publish.lock");
        if !lock.try_exists()? {
            let contents = self.read_contents()?;
            // 兼容未创建过发布锁的只读目录。首次发布与读取并发时，在锁内重读。
            if !lock.try_exists()? {
                return Ok(contents);
            }
        }
        let file = File::open(lock)?;
        if wait {
            FileExt::lock_shared(&file)?;
        } else {
            FileExt::try_lock_shared(&file)?;
        }
        let _reading = SettingsFileLock(file);
        self.read_contents()
    }

    fn parse_snapshot(&self, contents: Option<String>) -> anyhow::Result<BackendSettings> {
        let contents = match contents {
            Some(contents) => contents,
            None => {
                let mut settings = BackendSettings::default();
                settings.sync_tool_shards();
                settings.settings_revision = settings_revision(None);
                return Ok(settings);
            }
        };

        self.parse_and_normalize(&contents)
    }

    pub(crate) fn parse_and_normalize(&self, contents: &str) -> anyhow::Result<BackendSettings> {
        let mut parsed = self.parse_contents(contents)?;
        parsed.settings_revision = settings_revision(Some(contents.as_bytes()));
        // 旧用量挂件开关迁移：只有文件里确实出现旧键时才多解析一遍。
        if contents.contains(LEGACY_PET_WIDGET_KEY) {
            if let Ok(Value::Object(raw)) = serde_json::from_str::<Value>(contents) {
                if legacy_pet_widget_enabled(&raw) {
                    parsed.agent_pet = AgentPetSettings::whale_widget();
                }
            }
        }
        if settings_normalize_depth() > 0 {
            // 外层已经在归一化了：这里再归一化就会递归回本函数。
            return Ok(parsed);
        }
        let _guard = SettingsNormalizeGuard::enter();
        Ok(normalize_settings_config_sections(parsed))
    }

    pub fn save(&self, settings: &BackendSettings) -> anyhow::Result<()> {
        self.save_versioned(settings).map(|_| ())
    }

    pub fn save_versioned(&self, settings: &BackendSettings) -> anyhow::Result<String> {
        self.save_with_commit(settings, |_| Ok(()))
    }

    /// 持有同一个跨进程锁发布关联产物；失败时仅恢复仍属于本提交的设置。
    pub fn save_with_commit(
        &self,
        settings: &BackendSettings,
        publish: impl FnOnce(&str) -> anyhow::Result<()>,
    ) -> anyhow::Result<String> {
        self.save_with_prepared_commit(settings, |_| Ok(()), publish)
    }

    fn check_revision(&self, settings: &BackendSettings) -> anyhow::Result<String> {
        let revision = self.revision()?;
        if settings.settings_revision != revision
            && !(settings.settings_revision.is_empty() && revision == "missing")
        {
            anyhow::bail!("settings_revision_conflict：设置已被其他操作更新，请重载后合并；原文件未修改");
        }
        Ok(revision)
    }

    pub(crate) fn save_with_prepared_commit(
        &self,
        settings: &BackendSettings,
        prepare: impl FnOnce(&str) -> anyhow::Result<()>,
        publish: impl FnOnce(&str) -> anyhow::Result<()>,
    ) -> anyhow::Result<String> {
        self.write_lock()?.save_with_prepared_commit(settings, prepare, publish)
    }

    /// 导入预览要一并计算本机保留字段。最终提交仍在写锁内重新校验。
    pub fn validate_save(&self, settings: &BackendSettings) -> anyhow::Result<()> {
        self.prepare_save_bytes(settings).map(drop)
    }

    fn prepare_save_bytes(&self, settings: &BackendSettings) -> anyhow::Result<Vec<u8>> {
        // `save()` 是整体覆盖写，manager 的 save_settings 走的就是这条路。
        // 历史事故：load 失败退回默认设置（只剩 1 条默认 profile），前端把它原样
        // 回写，用户的 N 条供应商配置被清空。这里在写盘前比一次条数。
        // 旧文件超限、不可读或 JSON 损坏时拒绝写入，不能把读取失败当成空配置。
        let raw = self.load_raw_object()?;
        validate_profile_updates(settings, &raw)?;
        validate_session_source_rules(&settings.session_source_rules)?;
        let policies = generic_retention_policies(
            &raw,
            &settings.session_retention_policies,
            &settings.session_source_rules,
        )?;
        let existing_profile_count = raw
            .get("relayProfiles")
            .and_then(Value::as_array)
            .map(|items| items.len())
            .unwrap_or(0);
        if settings.relay_profiles.is_empty() && existing_profile_count > 0 {
            anyhow::bail!(
                "拒绝写入 settings：磁盘上已有 {} 条供应商配置，本次保存的列表为空；为避免清空用户配置，已保持原文件不变",
                existing_profile_count
            );
        }
        if is_default_single_profile(&settings.relay_profiles) && existing_profile_count > 1 {
            anyhow::bail!(
                "拒绝写入 settings：磁盘上已有 {} 条供应商配置，本次保存退化为仅剩默认供应商；为避免覆盖用户配置，已保持原文件不变",
                existing_profile_count
            );
        }
        validate_network_proxy_settings(settings)?;
        Self::serialize_for_save(settings, &raw, &policies)
    }

    fn serialize_for_save(
        settings: &BackendSettings,
        raw: &Map<String, Value>,
        policies: &[SessionRetentionPolicy],
    ) -> anyhow::Result<Vec<u8>> {
        // 版本号只用于写锁下的比较，不占用文件预算。归一化前后都要计算转义后的大小。
        let mut settings = settings.clone();
        settings.settings_revision.clear();
        serialize_settings_bounded(&settings)?;
        let mut settings = normalize_settings_config_sections(settings);
        settings.codex_extra_args = normalize_codex_extra_args(&settings.codex_extra_args);
        settings.codex_launch_proxy = crate::proxy::codex_launch_proxy(&settings.codex_launch_proxy)?.to_owned();
        settings.network_proxy_url = if settings.network_proxy_mode == NetworkProxyMode::Custom {
            normalize_network_proxy_url(&settings.network_proxy_url)?
        } else {
            settings.network_proxy_url.trim().to_string()
        };
        settings.network_proxy_no_proxy =
            normalize_network_proxy_no_proxy(&settings.network_proxy_no_proxy)?;
        // 完整表单保存只保留已有授权，不能代替权限页上的明确开启。
        let requested = raw.get("usageHistoryEnabled") == Some(&Value::Bool(true));
        let consented = raw.get(USAGE_DETAIL_CONSENT_KEY) == Some(&Value::Bool(true));
        settings.usage_history_enabled &= requested && consented;
        let mut next = settings_to_object(&settings);
        // 旧配置待确认时，表单读到的是有效值 false，不是用户在权限页明确关闭。
        if requested && !consented {
            next.insert("usageHistoryEnabled".into(), Value::Bool(true));
        }
        next.insert(
            USAGE_DETAIL_CONSENT_KEY.into(),
            Value::Bool(settings.usage_history_enabled),
        );
        // 完整表单不能擦除新版本或拓展写入的未知字段；profile 以稳定 ID 对齐。
        preserve_unknown_settings_fields(&mut next, raw)?;
        rebind_service_credentials(raw, &mut next, None);
        write_retention_fields(&mut next, policies)?;
        next.remove("revision");
        update_weixin_outbound_revision(&mut next, raw);
        serialize_settings_bounded(&Value::Object(next))
    }

    /// 切换事务的原始字节快照，保留未识别字段；不得把读错伪装成缺失文件。
    pub(crate) fn snapshot_raw_bytes(&self) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(contents) = self.read_contents()? else {
            return Ok(None);
        };
        let bytes = contents.into_bytes();
        validate_settings_snapshot(&bytes)?;
        Ok(Some(bytes))
    }

    /// 仅供已捕获原始状态的内部事务回滚，不经过普通保存的供应商塌缩判断。
    /// None 只能来自事务开始时文件不存在的快照，删除本次新建的 settings 文件。
    pub(crate) fn restore_raw_snapshot(&self, snapshot: Option<&[u8]>, expected_revision: &str) -> anyhow::Result<()> {
        let _lock = self.write_lock()?;
        if self.revision()? != expected_revision {
            anyhow::bail!("settings_revision_conflict：回滚期间设置已有新变化，未覆盖新数据");
        }
        // 本操作写出的文件也受预算约束；超限的当前文件可能是外部新写入，不能覆盖。
        self.read_contents()?;
        match snapshot {
            Some(bytes) => {
                validate_settings_snapshot(bytes)?;
                atomic_write_secret(&self.path, bytes)
            }
            None => match fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error).context("恢复缺失 settings 文件状态失败"),
            },
        }
    }

    pub fn update(&self, payload: Value) -> anyhow::Result<BackendSettings> {
        let Value::Object(payload) = payload else {
            return self.load();
        };
        let _lock = self.write_lock()?;
        if let Some(expected) = payload.get("revision") {
            let expected = expected.as_str().ok_or_else(|| anyhow::anyhow!("revision 必须是字符串"))?;
            if expected != self.revision()? {
                anyhow::bail!("settings_revision_conflict：设置已被其他操作更新，补丁未应用");
            }
        }

        serialize_settings_bounded(&payload)?;
        let mut raw = self.load_raw_object()?;
        // 先迁移已落盘的旧语义，再合并本次显式用户改动：这样旧文件中
        // `enabled=true + attempts=0` 不会在升级后静默变成无限重试，
        // 同一次更新里用户主动再次打开时则按新语义生效。
        migrate_protocol_proxy_auto_retry_attempts_raw(&mut raw);
        raw.remove("protocolProxyAutoRetryTotalBudgetSeconds");
        let original_raw = raw.clone();
        let existing_profile_count = raw
            .get("relayProfiles")
            .and_then(Value::as_array)
            .map(|items| items.len())
            .unwrap_or(0);
        // 旧用量挂件开关迁移到 agentPet，并清掉旧挂件的全部键。
        migrate_legacy_pet_widget(&mut raw);
        // 已移除的增强项不再接受更新；顺便清理旧版本留下的开关。
        for key in [
            "launchMode",
            "codexAppFastStartup",
            "codexAppZedRemoteOpen",
            "zedRemoteOpenStrategy",
            "zedRemoteProjectRegistryEnabled",
            "zedRemoteSyncToZedSettings",
            "codexAppUpstreamWorktreeCreate",
            "codexAppNativeMenuLocalization",
            "codexAppServiceTierControls",
            "codexAppCustomLayoutEnabled",
            "codexAppSessionShare",
        ] {
            raw.remove(key);
        }
        check_service_credential_targets(&raw, &payload)?;
        merge_known_setting_fields(&mut raw, &payload);
        if let Some(value) = payload.get("codexLaunchProxy").and_then(Value::as_str) {
            let proxy = crate::proxy::codex_launch_proxy(value)?;
            raw.insert("codexLaunchProxy".into(), Value::String(proxy.to_owned()));
        }
        rebind_service_credentials(&original_raw, &mut raw, Some(&payload));
        if let Some(enabled) = payload.get("usageHistoryEnabled").and_then(Value::as_bool) {
            raw.insert(USAGE_DETAIL_CONSENT_KEY.into(), Value::Bool(enabled));
        }
        serialize_settings_bounded(&raw)?;
        let mut candidate: BackendSettings = serde_json::from_value(Value::Object(raw.clone()))?;
        validate_session_source_rules(&candidate.session_source_rules)?;
        anyhow::ensure!(
            !payload.contains_key(RETENTION_APPROVAL_KEY),
            "retention_policy_authorization_required"
        );
        let requested = payload
            .get(RETENTION_POLICIES_KEY)
            .map(|value| serde_json::from_value::<Vec<SessionRetentionPolicy>>(value.clone()))
            .transpose()?
            .unwrap_or_default();
        candidate.session_retention_policies =
            generic_retention_policies(&original_raw, &requested, &candidate.session_source_rules)?;
        // raw 已合入显式开关；只对返回值应用授权，不能用有效值覆盖待迁移的原始开关。
        candidate.usage_history_enabled &= candidate.usage_execution_detail_consent;
        raw.insert(
            USAGE_DETAIL_CONSENT_KEY.into(),
            Value::Bool(candidate.usage_history_enabled),
        );
        validate_profile_updates(&candidate, &self.load_raw_object()?)?;
        if candidate.relay_profiles.is_empty() && existing_profile_count > 0 {
            anyhow::bail!(
                "拒绝写入 settings：本次更新会把供应商列表从 {} 条清空为 0 条，已保持原文件不变",
                existing_profile_count
            );
        }
        let mut settings = normalize_settings_config_sections(candidate);
        settings.network_proxy_url = if settings.network_proxy_mode == NetworkProxyMode::Custom {
            normalize_network_proxy_url(&settings.network_proxy_url)?
        } else {
            settings.network_proxy_url.trim().to_string()
        };
        settings.network_proxy_no_proxy =
            normalize_network_proxy_no_proxy(&settings.network_proxy_no_proxy)?;
        validate_network_proxy_settings(&settings)?;
        raw.insert(
            "networkProxyMode".to_string(),
            serde_json::to_value(settings.network_proxy_mode)?,
        );
        raw.insert(
            "networkProxyUrl".to_string(),
            Value::String(settings.network_proxy_url.clone()),
        );
        raw.insert(
            "networkProxyNoProxy".to_string(),
            Value::String(settings.network_proxy_no_proxy.clone()),
        );
        // 保持 sparse patch 语义（不注入未修改的默认键，也不把派生 configContents 回写进顶层），
        // 同时清理顶层 relayProfiles 中 noAuth=true 残留的明文凭据，避免与 tools.codex 分叉。
        if let Some(profiles) = raw.get_mut("relayProfiles").and_then(Value::as_array_mut) {
            for item in profiles.iter_mut() {
                if let Some(obj) = item.as_object_mut() {
                    if obj.get("noAuth") == Some(&Value::Bool(true)) {
                        obj.remove("apiKey");
                        obj.insert("authContents".to_string(), Value::String(String::new()));
                    }
                }
            }
        }
        raw.insert(
            "relayCommonConfigContents".to_string(),
            Value::String(settings.relay_common_config_contents.clone()),
        );
        raw.insert(
            "relayContextConfigContents".to_string(),
            Value::String(settings.relay_context_config_contents.clone()),
        );
        // 归一化把扁平字段镜像进了 tools.codex，这里写回原始对象，
        // 否则 update 路径保存的分片会停留在迁移前的旧值。
        raw.insert(
            "tools".to_string(),
            serde_json::to_value(&settings.tools).unwrap_or_else(|_| Value::Object(Map::new())),
        );
        raw.insert(
            "agentPet".to_string(),
            serde_json::to_value(&settings.agent_pet)
                .unwrap_or_else(|_| Value::Object(Map::new())),
        );
        preserve_unknown_settings_fields(&mut raw, &original_raw)?;
        write_retention_fields(&mut raw, &settings.session_retention_policies)?;
        let new_profile_count = raw
            .get("relayProfiles")
            .and_then(Value::as_array)
            .map(|items| items.len())
            .unwrap_or(0);
        if new_profile_count == 0 && existing_profile_count > 0 {
            anyhow::bail!(
                "拒绝写入 settings：本次更新会把供应商列表从 {} 条清空为 0 条，已保持原文件不变",
                existing_profile_count
            );
        }
        raw.remove("revision");
        update_weixin_outbound_revision(&mut raw, &original_raw);
        let bytes = serialize_settings_bounded(&Value::Object(raw))?;
        atomic_write_secret(&self.path, &bytes)?;
        settings.settings_revision = settings_revision(Some(&bytes));
        Ok(settings)
    }

    fn load_raw_object(&self) -> anyhow::Result<Map<String, Value>> {
        let contents = match self.read_contents()? {
            Some(contents) => contents,
            None => {
                return Ok(settings_to_object(&BackendSettings::default()));
            }
        };

        match serde_json::from_str::<Value>(&contents) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(anyhow::anyhow!(
                "settings {} 顶层不是 JSON 对象，拒绝用默认值覆盖",
                self.path.display()
            )),
            Err(error) => Err(error).with_context(|| {
                format!(
                    "settings {} 解析失败，拒绝用默认值覆盖；请先修复该文件",
                    self.path.display()
                )
            }),
        }
    }

    fn read_contents(&self) -> anyhow::Result<Option<String>> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("failed to open settings"),
        };
        let reject_large_file = || {
            anyhow::anyhow!(
                "settings {} 超过 16 MiB 上限，拒绝读取或覆盖；请保留原文件并先修复",
                self.path.display()
            )
        };
        let length = file.metadata()?.len();
        if length > MAX_SETTINGS_FILE_BYTES as u64 {
            return Err(reject_large_file());
        }
        let mut bytes = Vec::with_capacity(length as usize);
        // metadata 检查后文件仍可能增长，实际读取也必须有上限。
        file.take(MAX_SETTINGS_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_SETTINGS_FILE_BYTES {
            return Err(reject_large_file());
        }
        let contents = String::from_utf8(bytes).context("settings 不是有效 UTF-8，原文件未修改")?;
        if contents.contains("\"settings\"")
            && let Ok(value) = serde_json::from_str::<Value>(&contents)
            && value.get("settings").is_some_and(Value::is_object)
            && (value.get("schema").is_some()
                || value.get("exportedAtMs").is_some()
                || value.as_object().is_some_and(|fields| fields.len() == 1))
            && value.get("relayProfiles").is_none()
        {
            anyhow::bail!("当前配置文件是导出的备份，请移至其他路径后通过“导入配置”恢复");
        }
        Ok(Some(contents))
    }
}

fn validate_settings_snapshot(bytes: &[u8]) -> anyhow::Result<()> {
    if bytes.len() > MAX_SETTINGS_FILE_BYTES {
        anyhow::bail!("settings 快照超过 16 MiB 上限，原文件未修改");
    }
    if !serde_json::from_slice::<Value>(bytes)
        .context("settings 快照不是有效 JSON，原文件未修改")?
        .is_object()
    {
        anyhow::bail!("settings 快照顶层不是 JSON 对象，原文件未修改");
    }
    Ok(())
}

fn update_weixin_outbound_revision(next: &mut Map<String, Value>, previous: &Map<String, Value>) {
    let changed = [
        "weixinConnectEnabled",
        "weixinConnectAllowOutboundAttachments",
        "weixinConnectOutboundScope",
        "weixinConnectAllowFrom",
        "weixinConnectWorkDir",
        "weixinConnectAccountId",
        "weixinConnectToken",
        "weixinConnectBaseUrl",
        "weixinConnectRouteTag",
    ].into_iter().any(|key| {
        let default = match key {
            "weixinConnectEnabled" | "weixinConnectAllowOutboundAttachments" => Value::Bool(false),
            "weixinConnectOutboundScope" => Value::String("workspace".into()),
            "weixinConnectBaseUrl" => Value::String(crate::connect::DEFAULT_WEIXIN_BASE_URL.to_string()),
            _ => Value::String(String::new()),
        };
        previous.get(key).unwrap_or(&default) != next.get(key).unwrap_or(&default)
    });
    // 只记录授权变更；快速关闭再开启也不能恢复旧 permit，无关保存不影响在途附件。
    next.remove("_settingsCommitId");
    next.remove("_weixinOutboundRevision");
    if changed {
        next.insert("_weixinOutboundRevision".to_string(), Value::String(uuid::Uuid::new_v4().to_string()));
    } else if let Some(revision) = previous.get("_weixinOutboundRevision") {
        next.insert("_weixinOutboundRevision".to_string(), revision.clone());
    }
}

pub(crate) fn service_address(value: &str) -> &str {
    value.trim().trim_end_matches('/')
}

fn dictation_service_identity<'a>(
    fields: Option<&'a Map<String, Value>>,
    default_url: &'a str,
) -> (bool, &'a str) {
    let field = |key: &str| fields?.get(key)?.as_str();
    let url = service_address(field("baseUrl").unwrap_or(default_url));
    let local =
        field("provider") == Some("sensevoice") || url.eq_ignore_ascii_case("local://sensevoice");
    (local, url)
}

// 密钥输入框可能在另一个窗口切换服务后才失焦。持有写锁时核对用户看到的地址。
fn check_service_credential_targets(
    current: &Map<String, Value>,
    patch: &Map<String, Value>,
) -> anyhow::Result<()> {
    if let Some(expected) = patch
        .get("dictation")
        .and_then(|p| p.get("expectedBaseUrl"))
    {
        let defaults = DictationSettings::default();
        let saved = current.get("dictation").and_then(Value::as_object);
        let (local, address) = dictation_service_identity(saved, &defaults.base_url);
        anyhow::ensure!(
            !local && expected.as_str().map(service_address) == Some(address),
            "语音服务地址已变更，请确认后重新填写密钥或环境变量"
        );
    }
    if let Some(expected) = patch.get("codexAppStepwiseExpectedBaseUrl") {
        let address = current
            .get("codexAppStepwiseBaseUrl")
            .and_then(Value::as_str)
            .unwrap_or("");
        anyhow::ensure!(
            expected.as_str().map(service_address) == Some(service_address(address)),
            "下一步建议服务地址已变更，请确认后重新填写密钥或环境变量"
        );
    }
    Ok(())
}

// 局部补丁须为新地址显式提供凭据。整体保存会回传所有字段，只有新值才算重新授权。
fn rebind_service_credentials(
    previous: &Map<String, Value>,
    next: &mut Map<String, Value>,
    patch: Option<&Map<String, Value>>,
) {
    fn reset_inherited(
        previous: &Map<String, Value>,
        next: &mut Map<String, Value>,
        patch: Option<&Map<String, Value>>,
        fields: [(&str, &str); 2],
    ) {
        for (key, default) in fields {
            let explicit = match patch {
                Some(patch) => patch.get(key).is_some_and(Value::is_string),
                None => {
                    next.get(key)
                        .and_then(Value::as_str)
                        .unwrap_or(default)
                        .trim()
                        != previous
                            .get(key)
                            .and_then(Value::as_str)
                            .unwrap_or(default)
                            .trim()
                }
            };
            if !explicit {
                next.insert(key.to_string(), Value::String(String::new()));
            }
        }
    }

    if let Some(dictation) = next.get_mut("dictation").and_then(Value::as_object_mut) {
        let defaults = DictationSettings::default();
        let empty = Map::new();
        let saved = previous
            .get("dictation")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        if dictation_service_identity(Some(saved), &defaults.base_url)
            != dictation_service_identity(Some(dictation), &defaults.base_url)
        {
            reset_inherited(
                saved,
                dictation,
                patch
                    .and_then(|p| p.get("dictation"))
                    .and_then(Value::as_object),
                [("apiKey", ""), ("apiKeyEnv", "")],
            );
        }
    }
    let key = "codexAppStepwiseBaseUrl";
    let previous_url = previous.get(key).and_then(Value::as_str).unwrap_or("");
    let next_url = next.get(key).and_then(Value::as_str).unwrap_or("");
    if service_address(previous_url) != service_address(next_url) {
        reset_inherited(
            previous,
            next,
            patch,
            [
                ("codexAppStepwiseApiKey", ""),
                ("codexAppStepwiseApiKeyEnv", &default_stepwise_api_key_env()),
            ],
        );
    }
}

fn merge_known_setting_fields(target: &mut Map<String, Value>, source: &Map<String, Value>) {
    if let Some(patch) = source.get("dictation").and_then(Value::as_object) {
        let mut dictation = target
            .get("dictation")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        merge_bool_setting(&mut dictation, patch, "enabled");
        for key in ["provider", "baseUrl", "apiKey", "apiKeyEnv", "model", "language"] {
            if let Some(value) = patch.get(key).and_then(Value::as_str) {
                dictation.insert(key.to_string(), Value::String(value.trim().to_string()));
            }
        }
        if let Some(value) = patch.get("timeoutSeconds").and_then(Value::as_u64) {
            dictation.insert(
                "timeoutSeconds".to_string(),
                Value::from(value.clamp(1, 600)),
            );
        }
        target.insert("dictation".to_string(), Value::Object(dictation));
    }
    if let Some(patch) = source.get("webSearch").and_then(Value::as_object) {
        let mut web_search = target
            .get("webSearch")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        merge_bool_setting(&mut web_search, patch, "enabled");
        if let Some(value @ ("exa" | "tavily")) = patch.get("provider").and_then(Value::as_str) {
            web_search.insert("provider".to_string(), Value::String(value.to_string()));
        }
        for key in [
            "exaApiKey",
            "exaApiKeyEnv",
            "tavilyApiKey",
            "tavilyApiKeyEnv",
        ] {
            if let Some(value) = patch.get(key).and_then(Value::as_str) {
                let value = value.trim();
                // 页面只收到已配置状态，不会回显密钥；空白或缺失表示保留已有的密钥。
                if matches!(key, "exaApiKey" | "tavilyApiKey") && value.is_empty() {
                    continue;
                }
                web_search.insert(key.to_string(), Value::String(value.to_string()));
            }
        }
        for key in ["resultLimit", "maxRounds", "timeoutSeconds"] {
            if let Some(value) = patch.get(key).and_then(Value::as_u64) {
                let (min, max) = match key {
                    "resultLimit" => (1, 20),
                    "maxRounds" => (1, 10),
                    _ => (1, 60),
                };
                web_search.insert(key.to_string(), Value::from(value.clamp(min, max)));
            }
        }
        let mut normalized: WebSearchSettings =
            serde_json::from_value(Value::Object(web_search)).unwrap_or_default();
        normalized.normalize();
        target.insert(
            "webSearch".to_string(),
            serde_json::to_value(normalized).unwrap_or_default(),
        );
    }
    merge_bool_setting(target, source, "claudeAppExtensions");
    merge_bool_setting(target, source, "claudeAppAutoTakeover");
    merge_bool_setting(target, source, "relayPreserveNonproviderSettings");
    target.remove("codexAppPluginAutoExpand");
    target.remove("computerUseGuardEnabled");
    if let Some(value) = source.get("codexAppPath").and_then(Value::as_str) {
        target.insert("codexAppPath".to_string(), Value::String(value.to_string()));
    }
    // 自动接管的开关与策略也走同一份 settings.json；漏掉这两行会让开关「保存了但没生效」。
    if let Some(value) = source.get("codexAppAutoTakeover").and_then(Value::as_bool) {
        target.insert(
            "codexAppAutoTakeover".to_string(),
            Value::Bool(value),
        );
    }
    if let Some(value) = source
        .get("codexAppAutoTakeoverWhenActive")
        .and_then(Value::as_str)
    {
        target.insert(
            "codexAppAutoTakeoverWhenActive".to_string(),
            Value::String(value.to_string()),
        );
    }
    if let Some(value) = source.get("codexExtraArgs").and_then(Value::as_array) {
        let args = value
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        target.insert(
            "codexExtraArgs".to_string(),
            Value::Array(
                normalize_codex_extra_args(&args)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ),
        );
    }
    if let Some(value) = source.get("providerSyncEnabled").and_then(Value::as_bool) {
        target.insert("providerSyncEnabled".to_string(), Value::Bool(value));
    }
    // issue #2846：新拆出的「启动前修复会话索引」也要进 /settings/set 白名单，
    // 否则从 Codex 设置页改这个开关会被静默丢弃。
    if let Some(value) = source
        .get("sessionIndexRepairEnabled")
        .and_then(Value::as_bool)
    {
        target.insert("sessionIndexRepairEnabled".to_string(), Value::Bool(value));
    }
    if let Some(value) = source.get("sessionSourceRules") {
        target.insert("sessionSourceRules".to_string(), value.clone());
    }
    if let Some(value) = source
        .get("threadModelFollowSwitchEnabled")
        .and_then(Value::as_bool)
    {
        target.insert("threadModelFollowSwitchEnabled".to_string(), Value::Bool(value));
    }
    if let Some(value) = source
        .get("keepProjectsWithoutAccount")
        .and_then(Value::as_bool)
    {
        target.insert("keepProjectsWithoutAccount".to_string(), Value::Bool(value));
    }
    if let Some(value) = source
        .get("chatgptCompatEnabled")
        .and_then(Value::as_bool)
    {
        target.insert("chatgptCompatEnabled".to_string(), Value::Bool(value));
    }
    for key in ["chatgptCompatName", "chatgptCompatUsername", "chatgptCompatEmail"] {
        if let Some(value) = source.get(key).and_then(Value::as_str) {
            target.insert(key.to_string(), Value::String(value.trim().to_string()));
        }
    }
    if let Some(value) = source.get("ccsDbPath").and_then(Value::as_str) {
        target.insert(
            "ccsDbPath".to_string(),
            Value::String(value.trim().to_string()),
        );
    }
    if let Some(value) = source.get("relayProfilesEnabled").and_then(Value::as_bool) {
        target.insert("relayProfilesEnabled".to_string(), Value::Bool(value));
    }
    // 协议代理自动重试：管理器整份保存也会经过 normalize，这里补上部分更新路径，
    // 保证任何走 /settings/set 的调用都不会被静默丢弃。
    // Codex++ 更新提醒偏好（#1272）：「跳过此版本」由管理器单独写入，必须在白名单里。
    merge_bool_setting(target, source, "updateAutoCheck");
    merge_bool_setting(target, source, "updateAutoDownload");
    if let Some(value) = source.get("updateSkippedVersion").and_then(Value::as_str) {
        target.insert(
            "updateSkippedVersion".to_string(),
            Value::String(value.trim().to_string()),
        );
    }
    if let Some(value) = source.get("updateChannel").and_then(Value::as_str) {
        let normalized = match value.trim().to_ascii_lowercase().as_str() {
            "beta" | "prerelease" => "beta",
            _ => "",
        };
        target.insert(
            "updateChannel".to_string(),
            Value::String(normalized.to_string()),
        );
    }
    if let Some(value) = source.get("updateDownloadMirror").and_then(Value::as_str) {
        target.insert(
            "updateDownloadMirror".to_string(),
            Value::String(value.trim().to_string()),
        );
    }
    merge_bool_setting(target, source, "protocolProxyAutoRetry");
    // 目录外模型映射开关同上：漏登记会让 /settings/set 补丁「保存了但没生效」。
    merge_bool_setting(target, source, "protocolProxyMapUnlistedModels");
    if let Some(value) = source
        .get("protocolProxyAutoRetryMaxAttempts")
        .and_then(Value::as_u64)
    {
        target.insert(
            "protocolProxyAutoRetryMaxAttempts".to_string(),
            Value::from(clamp_protocol_proxy_auto_retry_max_attempts(
                value as u32,
            )),
        );
    }
    if let Some(value) = source
        .get("protocolProxyAutoRetryIntervalSeconds")
        .and_then(Value::as_u64)
    {
        target.insert(
            "protocolProxyAutoRetryIntervalSeconds".to_string(),
            Value::from(clamp_protocol_proxy_auto_retry_interval_seconds(value)),
        );
    }
    if let Some(value) = source
        .get("protocolProxyAutoRetryTotalWaitSeconds")
        .and_then(Value::as_u64)
    {
        target.insert(
            "protocolProxyAutoRetryTotalWaitSeconds".to_string(),
            Value::from(clamp_protocol_proxy_auto_retry_total_wait_seconds(value)),
        );
    }
    if let Some(items) = source
        .get("protocolProxyAutoRetryStatusCodes")
        .and_then(Value::as_array)
    {
        target.insert(
            "protocolProxyAutoRetryStatusCodes".to_string(),
            serde_json::json!(normalize_protocol_proxy_auto_retry_status_codes(
                &status_code_values(items)
            )),
        );
    }
    if let Some(value) = source
        .get("protocolProxyAutoRetryMode")
        .and_then(Value::as_str)
    {
        target.insert(
            "protocolProxyAutoRetryMode".to_string(),
            Value::String(normalize_protocol_proxy_auto_retry_mode(value)),
        );
    }
    if let Some(value) = source
        .get("protocolProxyAutoRetryCommitDelayMs")
        .and_then(Value::as_u64)
    {
        target.insert(
            "protocolProxyAutoRetryCommitDelayMs".to_string(),
            Value::from(clamp_protocol_proxy_auto_retry_commit_delay_ms(value)),
        );
    }
    // 请求体上限也走同一份 settings.json；漏登记会让「保存了但没生效」。
    if let Some(value) = source.get("helperMaxRequestBodyMib").and_then(Value::as_u64) {
        let clamped = value.min(u64::from(MAX_HELPER_MAX_REQUEST_BODY_MIB)) as u32;
        target.insert(
            "helperMaxRequestBodyMib".to_string(),
            Value::from(clamp_helper_max_request_body_mib(clamped)),
        );
    }
    // 模型请求等上游响应头的上限（#3130 / #3260 / #3637）：null 表示沿用内置默认，
    // 0 表示关闭响应头超时，正数按 120~86400 夹取；负数或非数字值安全忽略。
    // 同样漏登记会让「保存了但没生效」。
    if let Some(value) = source.get("upstreamStreamHeaderTimeoutSecs") {
        if value.is_null() {
            target.insert(
                "upstreamStreamHeaderTimeoutSecs".to_string(),
                Value::Null,
            );
        } else if let Some(secs) = value.as_u64() {
            target.insert(
                "upstreamStreamHeaderTimeoutSecs".to_string(),
                Value::from(clamp_upstream_header_timeout_secs(secs)),
            );
        }
    }
    if let Some(value) = source.get("upstreamConnectTimeoutSecs").and_then(Value::as_u64) {
        target.insert(
            "upstreamConnectTimeoutSecs".to_string(),
            Value::from(clamp_upstream_connect_timeout_secs(value)),
        );
    }
    if let Some(value) = source
        .get("upstreamStreamIdleTimeoutSecs")
        .and_then(Value::as_u64)
    {
        target.insert(
            "upstreamStreamIdleTimeoutSecs".to_string(),
            Value::from(clamp_upstream_stream_idle_timeout_secs(value)),
        );
    }
    if let Some(value) = source.get("enhancementsEnabled").and_then(Value::as_bool) {
        target.insert("enhancementsEnabled".to_string(), Value::Bool(value));
    }
    merge_bool_setting(target, source, "codexAppStandaloneQuotaUnlock");
    merge_bool_setting(target, source, "codexAppDisableWorkView");
    merge_bool_setting(target, source, "codexAppSkipCloudSession");
    merge_bool_setting(target, source, "codexBrowserProxyEnabled");
    if let Some(value) = source.get("networkProxyMode").and_then(Value::as_str) {
        let mode = match value {
            "direct" => NetworkProxyMode::Direct,
            "custom" => NetworkProxyMode::Custom,
            _ => NetworkProxyMode::System,
        };
        target.insert(
            "networkProxyMode".to_string(),
            serde_json::to_value(mode).unwrap_or(Value::String("system".to_string())),
        );
    }
    for key in ["networkProxyUrl", "networkProxyNoProxy"] {
        if let Some(value) = source.get(key).and_then(Value::as_str) {
            target.insert(key.to_string(), Value::String(value.trim().to_string()));
        }
    }
    merge_bool_setting(target, source, "codexAppPluginMarketplaceUnlock");
    merge_bool_setting(target, source, "codexAppModelWhitelistUnlock");
    merge_bool_setting(target, source, "codexAppSessionDelete");
    merge_bool_setting(target, source, "codexAppSessionDeleteSkipConfirm");
    merge_bool_setting(target, source, "codexAppSideChatSave");
    merge_bool_setting(target, source, "codexAppMarkdownExport");
    merge_bool_setting(target, source, "codexAppUsageStatusLine");
    merge_bool_setting(target, source, "usageHistoryEnabled");
    if let Some(value) = source.get("usageHistoryStorageMiB").and_then(Value::as_u64)
        && (u64::from(USAGE_HISTORY_MIN_STORAGE_MIB)..=u64::from(USAGE_HISTORY_MAX_STORAGE_MIB))
            .contains(&value)
    {
        target.insert("usageHistoryStorageMiB".to_owned(), Value::from(value));
    }
    if let Some(value) = source.get("usageHistoryPreciseDays").and_then(Value::as_u64)
        && (1..=USAGE_HISTORY_MAX_PRECISE_DAYS).contains(&value)
    {
        target.insert("usageHistoryPreciseDays".to_owned(), Value::from(value));
    }
    merge_bool_setting(target, source, "codexAppProxyRequestStatus");
    merge_bool_setting(target, source, "codexAppPasteFix");
    merge_bool_setting(target, source, "codexAppPromptArgs");
    merge_bool_setting(target, source, "codexAppSlashSkillsBar");
    if let Some(value) = source
        .get("codexAppForceChineseLocale")
        .and_then(parse_force_chinese_locale)
    {
        target.insert(
            "codexAppForceChineseLocale".to_string(),
            Value::String(value.to_string()),
        );
    }
    if let Some(value @ ("" | "zh" | "zh-TW" | "en")) =
        source.get("uiLanguage").and_then(Value::as_str)
    {
        target.insert("uiLanguage".to_string(), Value::String(value.to_string()));
    }
    if let Some(value @ ("off" | "rainbow" | "fireworks" | "stars")) =
        source.get("codexAppTypingEffect").and_then(Value::as_str)
    {
        target.insert(
            "codexAppTypingEffect".to_string(),
            Value::String(value.to_string()),
        );
    }
    merge_bool_setting(target, source, "codexAppThreadIdBadge");
    merge_bool_setting(target, source, "codexAppConversationView");
    merge_bool_setting(target, source, "codexAppThreadScrollRestore");
    merge_bool_setting(target, source, "codexAppHistoryTurnRecovery");
    merge_bool_setting(target, source, "codexAppNativeMenuPlacement");
    merge_bool_setting(target, source, "codexAppNativeBrowserRequireIdentification");
    merge_bool_setting(target, source, "codexAppNativeFastUnlock");
    merge_bool_setting(target, source, "codexAppNativePredictions");
    merge_bool_setting(target, source, "codexAppPredictionManual");
    merge_bool_setting(target, source, "codexAppPredictionCache");
    merge_bool_setting(target, source, "codexAppPredictionCompact");
    merge_bool_setting(target, source, "codexAppThirdPartyReasoningCollapse");
    merge_bool_setting(target, source, "codexAppOfflineAutoReview");
    merge_bool_setting(target, source, "codexAppOfflinePersonalChat");
    merge_bool_setting(target, source, "codexAppStatsigOverrides");
    if let Some(map) = source
        .get("codexAppStatsigGateOverrides")
        .and_then(Value::as_object)
    {
        target.insert(
            "codexAppStatsigGateOverrides".to_string(),
            Value::Object(sanitize_statsig_gate_overrides(map)),
        );
    }
    merge_bool_setting(target, source, "codexAppReportedUsageCompaction");
    if let Some(value @ ("" | "codex" | "enhance" | "all")) =
        source.get("managerAgentFocus").and_then(Value::as_str)
    {
        target.insert("managerAgentFocus".to_string(), Value::String(value.to_string()));
    }
    if let Some(items) = source.get("hiddenSidebarAgents").and_then(Value::as_array) {
        let mut normalized: Vec<String> = Vec::new();
        for item in items {
            if let Some(agent @ ("codex" | "claude" | "claude-desktop")) = item.as_str() {
                if !normalized.iter().any(|existing| existing == agent) {
                    normalized.push(agent.to_string());
                }
            }
        }
        // 至少保留一个可见 Agent，避免侧栏 Agent 列表完全为空。
        if normalized.len() >= 3 {
            normalized.retain(|agent| agent != "codex");
        }
        target.insert(
            "hiddenSidebarAgents".to_string(),
            Value::Array(normalized.into_iter().map(Value::String).collect()),
        );
    }
    merge_bool_setting(target, source, "codexAppPetRealMouseLook");
    merge_bool_setting(target, source, "codexAppActivityOverlayRight");
    merge_bool_setting(target, source, "codexAppCapacityAutoRetry");
    merge_bool_setting(target, source, "codexAppQuotaAutoContinue");
    merge_bool_setting(target, source, "codexAppTurnRewind");
    if let Some(value @ ("auto" | "custom" | "off")) =
        source.get("codexAppWhaleBalanceProtocol").and_then(Value::as_str)
    {
        target.insert(
            "codexAppWhaleBalanceProtocol".to_string(),
            Value::String(value.to_string()),
        );
    }
    for key in [
        "codexAppWhaleBalancePath",
        "codexAppWhaleBalanceField",
        "codexAppWhaleBalanceCurrency",
    ] {
        if let Some(value) = source.get(key).and_then(Value::as_str) {
            target.insert(key.to_string(), Value::String(value.trim().to_string()));
        }
    }
    if let Some(value) = source
        .get("codexAppWhaleBalanceScale")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
    {
        target.insert("codexAppWhaleBalanceScale".to_string(), Value::from(value));
    }
    if let Some(patch) = source.get("agentPet").and_then(Value::as_object) {
        // 只合并补丁里出现的已知字段，再整体归一化写回。
        let mut merged = target
            .get("agentPet")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for key in [
            "enabled",
            "kind",
            "agents",
            "image",
            "customImageUrl",
            "size",
            "soundEnabled",
            "soundSet",
            "customSoundPress",
            "customSoundRelease",
            "volume",
        ] {
            if let Some(value) = patch.get(key) {
                merged.insert(key.to_string(), value.clone());
            }
        }
        let settings = AgentPetSettings::from_json_lenient(&Value::Object(merged));
        target.insert(
            "agentPet".to_string(),
            serde_json::to_value(settings).unwrap_or_else(|_| Value::Object(Map::new())),
        );
    }
    merge_bool_setting(target, source, "codexAppStepwiseEnabled");
    if let Some(value) = source
        .get("codexAppStepwiseGenerationMode")
        .and_then(Value::as_str)
    {
        target.insert(
            "codexAppStepwiseGenerationMode".to_string(),
            Value::String(normalize_stepwise_generation_mode(value)),
        );
    }
    merge_bool_setting(target, source, "codexAppAnswerOutlineEnabled");
    merge_bool_setting(target, source, "codexAppStepwiseDirectSend");
    if let Some(value) = source
        .get("codexAppStepwiseBaseUrl")
        .and_then(Value::as_str)
    {
        target.insert(
            "codexAppStepwiseBaseUrl".to_string(),
            Value::String(service_address(value).to_string()),
        );
    }
    if let Some(value) = source.get("codexAppStepwiseApiKey").and_then(Value::as_str) {
        target.insert(
            "codexAppStepwiseApiKey".to_string(),
            Value::String(value.trim().to_string()),
        );
    }
    if let Some(value) = source
        .get("codexAppStepwiseApiKeyEnv")
        .and_then(Value::as_str)
    {
        target.insert(
            "codexAppStepwiseApiKeyEnv".to_string(),
            Value::String(value.trim().to_string()),
        );
    }
    if let Some(value) = source
        .get("codexAppStepwiseProtocol")
        .and_then(Value::as_str)
    {
        target.insert(
            "codexAppStepwiseProtocol".to_string(),
            Value::String(normalize_stepwise_protocol(value)),
        );
    }
    if let Some(value) = source.get("codexAppStepwiseModel").and_then(Value::as_str) {
        target.insert(
            "codexAppStepwiseModel".to_string(),
            Value::String(value.trim().to_string()),
        );
    }
    if let Some(value) = source
        .get("codexAppStepwiseMaxItems")
        .and_then(Value::as_u64)
        .and_then(|value| u8::try_from(value).ok())
    {
        target.insert(
            "codexAppStepwiseMaxItems".to_string(),
            Value::Number(serde_json::Number::from(clamp_stepwise_max_items(value))),
        );
    }
    if let Some(value) = source
        .get("codexAppStepwiseMaxInputChars")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
    {
        target.insert(
            "codexAppStepwiseMaxInputChars".to_string(),
            Value::Number(serde_json::Number::from(clamp_stepwise_max_input_chars(
                value,
            ))),
        );
    }
    if let Some(value) = source
        .get("codexAppStepwiseMaxOutputTokens")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
    {
        target.insert(
            "codexAppStepwiseMaxOutputTokens".to_string(),
            Value::Number(serde_json::Number::from(clamp_stepwise_max_output_tokens(
                value,
            ))),
        );
    }
    if let Some(value) = source
        .get("codexAppStepwiseTimeoutMs")
        .and_then(Value::as_u64)
    {
        target.insert(
            "codexAppStepwiseTimeoutMs".to_string(),
            Value::Number(serde_json::Number::from(clamp_stepwise_timeout_ms(value))),
        );
    }
    merge_bool_setting(target, source, "codexAppImageOverlayEnabled");
    if let Some(value) = source
        .get("codexAppImageOverlayPath")
        .and_then(Value::as_str)
    {
        target.insert(
            "codexAppImageOverlayPath".to_string(),
            Value::String(value.to_string()),
        );
    }
    if let Some(value) = source
        .get("codexAppImageOverlayOpacity")
        .and_then(Value::as_u64)
        .and_then(|value| u8::try_from(value).ok())
    {
        target.insert(
            "codexAppImageOverlayOpacity".to_string(),
            Value::Number(serde_json::Number::from(clamp_image_overlay_opacity(value))),
        );
    }
    if let Some(value) = source
        .get("codexAppImageOverlayFitMode")
        .and_then(Value::as_str)
    {
        target.insert(
            "codexAppImageOverlayFitMode".to_string(),
            Value::String(normalize_image_overlay_fit_mode(value)),
        );
    }
    merge_bool_setting(target, source, "codexAppDreamSkinInstalled");
    merge_bool_setting(target, source, "codexAppDreamSkinEnabled");
    if source.get("codexAppDreamSkinEnabled") == Some(&Value::Bool(true)) {
        target.insert("codexAppDreamSkinInstalled".into(), Value::Bool(true));
    }
    merge_bool_setting(target, source, "codexAppDreamSkinPaused");
    merge_bool_setting(target, source, "codexAppDreamSkinBuiltinHidden");
    if let Some(value) = source.get("codexAppDreamSkinTheme").and_then(Value::as_str) {
        target.insert(
            "codexAppDreamSkinTheme".to_string(),
            Value::String(normalize_dream_skin_theme(value)),
        );
    }
    if let Some(value) = source.get("codexAppDreamSkinThemeConfig")
        && serde_json::from_value::<DreamSkinThemeConfig>(value.clone()).is_ok()
    {
        target.insert("codexAppDreamSkinThemeConfig".to_string(), value.clone());
    }
    if let Some(value) = source
        .get("codexAppDreamSkinImagePath")
        .and_then(Value::as_str)
    {
        target.insert(
            "codexAppDreamSkinImagePath".to_string(),
            Value::String(value.trim().to_string()),
        );
    }
    // null 清回「跟随主题」；数字按 0–100 归一；其它值不动原设置。
    match source.get("codexAppDreamSkinUserTransparency") {
        Some(Value::Null) => {
            target.remove("codexAppDreamSkinUserTransparency");
        }
        Some(value) => {
            if let Some(percent) = normalize_dream_skin_user_transparency(value) {
                target.insert(
                    "codexAppDreamSkinUserTransparency".to_string(),
                    Value::from(percent),
                );
            }
        }
        None => {}
    }
    if let Some(value) = source.get("codexGoalsEnabled").and_then(Value::as_bool) {
        target.insert("codexGoalsEnabled".to_string(), Value::Bool(value));
    }
    if let Some(patch) = source.get("codexWslSync").and_then(Value::as_object) {
        let mut wsl_sync = target
            .get("codexWslSync")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        merge_bool_setting(&mut wsl_sync, patch, "enabled");
        if let Some(distro) = patch.get("distro").and_then(Value::as_str) {
            let distro = distro.trim();
            if distro.is_empty() {
                wsl_sync.remove("distro");
            } else {
                wsl_sync.insert("distro".to_string(), Value::String(distro.to_string()));
            }
        }
        target.insert("codexWslSync".to_string(), Value::Object(wsl_sync));
    }
    merge_bool_setting(target, source, "weixinConnectEnabled");
    merge_bool_setting(target, source, "weixinConnectAllowOutboundAttachments");
    for key in [
        "weixinConnectOutboundScope",
        "weixinConnectBaseUrl",
        "weixinConnectToken",
        "weixinConnectAccountId",
        "weixinConnectAllowFrom",
        "weixinConnectRouteTag",
        "weixinConnectWorkDir",
        "weixinConnectModel",
        "weixinConnectReasoningEffort",
        "weixinConnectProjectId",
        "weixinConnectSandbox",
        "weixinConnectCodexPath",
    ] {
        if let Some(value) = source.get(key).and_then(Value::as_str) {
            target.insert(key.to_string(), Value::String(value.trim().to_string()));
        }
    }
    if let Some(value) = source.get("relayBaseUrl").and_then(Value::as_str) {
        target.insert("relayBaseUrl".to_string(), Value::String(value.to_string()));
    }
    if let Some(value) = source.get("relayApiKey").and_then(Value::as_str) {
        target.insert("relayApiKey".to_string(), Value::String(value.to_string()));
    }
    if let Some(value) = source.get("relayProfiles").and_then(Value::as_array) {
        // 逐个反序列化：单个坏条目只丢自己，不能把整份供应商列表清空。
        // 历史实现用 serde_json::from_value::<Vec<RelayProfile>>(...).unwrap_or_default()，
        // 任一 profile 字段不匹配就会让整个数组变空，随后被 update 写回磁盘。
        let mut profiles = Vec::with_capacity(value.len());
        let mut dropped = 0usize;
        for entry in value {
            match serde_json::from_value::<RelayProfile>(entry.clone()) {
                Ok(profile) => profiles.push(profile),
                Err(_) => dropped += 1,
            }
        }
        if dropped > 0 {
            eprintln!(
                "codex-plus settings: {dropped} 个供应商条目反序列化失败已跳过（共 {} 个）",
                value.len()
            );
        }
        // 新列表为空、或退化为仅剩默认 profile，而现有列表非空时，保留现有列表。
        // 空列表和「默认单条」都是 load 失败后默认设置被原样回写的形态。
        let existing_count = target
            .get("relayProfiles")
            .and_then(Value::as_array)
            .map(|existing| existing.len())
            .unwrap_or(0);
        let should_reject = (profiles.is_empty() && existing_count > 0)
            || (is_default_single_profile(&profiles) && existing_count > 1);
        if should_reject {
            eprintln!(
                "codex-plus settings: 新供应商列表退化为 {} 条，现有 {} 条，已拒绝覆盖",
                profiles.len(),
                existing_count
            );
        } else {
            preserve_official_mix_bearer_tokens(&mut profiles, target);
            target.insert(
                "relayProfiles".to_string(),
                serde_json::to_value(profiles).unwrap_or_else(|_| Value::Array(Vec::new())),
            );
        }
    }
    if let Some(value) = source
        .get("relayCommonConfigContents")
        .and_then(Value::as_str)
    {
        target.insert(
            "relayCommonConfigContents".to_string(),
            Value::String(value.to_string()),
        );
    }
    if let Some(value) = source
        .get("relayContextConfigContents")
        .and_then(Value::as_str)
    {
        target.insert(
            "relayContextConfigContents".to_string(),
            Value::String(value.to_string()),
        );
    }
    if let Some(value) = source.get("activeRelayId").and_then(Value::as_str) {
        target.insert(
            "activeRelayId".to_string(),
            Value::String(value.to_string()),
        );
    }
    if let Some(value) = source
        .get("aggregateRelayProfiles")
        .and_then(Value::as_array)
    {
        target.insert(
            "aggregateRelayProfiles".to_string(),
            Value::Array(value.clone()),
        );
    }
    if let Some(value) = source.get("activeAggregateRelayId").and_then(Value::as_str) {
        target.insert(
            "activeAggregateRelayId".to_string(),
            Value::String(value.to_string()),
        );
    }
    if let Some(value) = source.get("relayTestModel").and_then(Value::as_str) {
        target.insert(
            "relayTestModel".to_string(),
            Value::String(if value.trim().is_empty() {
                default_relay_test_model()
            } else {
                value.trim().to_string()
            }),
        );
    }
    if let Some(value) = source.get("activeTool").and_then(Value::as_str) {
        target.insert(
            "activeTool".to_string(),
            Value::String(ToolId::parse(value).as_str().to_string()),
        );
    }
}

/// Statsig 逐项覆盖的上限：清单本身只有十来项，记录页能手动加未知开关，留足余量即可。
const STATSIG_GATE_OVERRIDE_LIMIT: usize = 200;

/// 只保留「纯数字开关 ID → on/off/native」的条目。页面整份提交，非法条目直接丢弃，
/// 避免把任意 key 写进设置文件、再原样注入页面。
pub fn sanitize_statsig_gate_overrides(source: &Map<String, Value>) -> Map<String, Value> {
    source
        .iter()
        .filter_map(|(key, value)| {
            let id = key.trim();
            let valid_id = !id.is_empty() && id.len() <= 12 && id.bytes().all(|byte| byte.is_ascii_digit());
            let choice = value.as_str().map(str::trim)?;
            (valid_id && matches!(choice, "on" | "off" | "native"))
                .then(|| (id.to_string(), Value::String(choice.to_string())))
        })
        .take(STATSIG_GATE_OVERRIDE_LIMIT)
        .collect()
}

fn merge_bool_setting(target: &mut Map<String, Value>, source: &Map<String, Value>, key: &str) {
    if let Some(value) = source.get(key).and_then(Value::as_bool) {
        target.insert(key.to_string(), Value::Bool(value));
    }
}

fn preserve_official_mix_bearer_tokens(
    profiles: &mut [RelayProfile],
    previous: &Map<String, Value>,
) {
    let previous_tokens = previous
        .get("relayProfiles")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| serde_json::from_value::<RelayProfile>(value.clone()).ok())
        .filter_map(|profile| {
            if profile.relay_mode != RelayMode::Official || !profile.official_mix_api_key {
                return None;
            }
            let token = experimental_bearer_token_from_config_text(&profile.config_contents)?;
            Some((profile.id, token))
        })
        .collect::<HashMap<_, _>>();

    for profile in profiles {
        if profile.relay_mode != RelayMode::Official || !profile.official_mix_api_key {
            continue;
        }
        if experimental_bearer_token_from_config_text(&profile.config_contents).is_some() {
            continue;
        }
        let token = if profile.api_key.trim().is_empty() {
            previous_tokens.get(&profile.id).cloned()
        } else {
            Some(profile.api_key.trim().to_string())
        };
        let Some(token) = token else {
            continue;
        };
        profile.config_contents =
            set_or_replace_experimental_bearer_token(&profile.config_contents, &token);
    }
}

fn set_or_replace_experimental_bearer_token(contents: &str, token: &str) -> String {
    let mut doc = parse_toml_document(contents).unwrap_or_else(|_| DocumentMut::new());
    let session_provider_id =
        active_provider_id(&doc).unwrap_or_else(|| "codex-plus-relay".to_string());
    let transport_provider_id = if session_provider_id == "openai" {
        "custom"
    } else {
        session_provider_id.as_str()
    };
    doc["model_provider"] = toml_edit::value(session_provider_id.as_str());
    doc["model_providers"][transport_provider_id]["experimental_bearer_token"] =
        toml_edit::value(token.trim());
    ensure_text_newline(doc.to_string())
}

fn ensure_text_newline(mut value: String) -> String {
    if !value.is_empty() && !value.ends_with('\n') {
        value.push('\n');
    }
    value
}

fn experimental_bearer_token_from_config_text(contents: &str) -> Option<String> {
    let doc = parse_toml_document(contents).ok()?;
    let provider_id = active_provider_id(&doc)?;
    let token_from = |provider_id: &str| {
        doc.get("model_providers")
            .and_then(Item::as_table)
            .and_then(|providers| providers.get(provider_id))
            .and_then(Item::as_table)
            .and_then(|provider| provider.get("experimental_bearer_token"))
            .and_then(Item::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
    };
    token_from(&provider_id).or_else(|| {
        (provider_id == "openai")
            .then(|| token_from("custom"))
            .flatten()
    })
}

fn active_provider_id(doc: &DocumentMut) -> Option<String> {
    doc.get("model_provider")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .map(ToString::to_string)
}

fn parse_toml_document(contents: &str) -> anyhow::Result<DocumentMut> {
    let contents = contents.trim_start_matches('\u{feff}');
    if contents.trim().is_empty() {
        Ok(DocumentMut::new())
    } else {
        contents
            .parse::<DocumentMut>()
            .map_err(|error| anyhow::anyhow!("config.toml TOML 解析失败：{error}"))
    }
}

fn settings_to_object(settings: &BackendSettings) -> Map<String, Value> {
    match serde_json::to_value(settings).unwrap_or_else(|_| Value::Object(Map::new())) {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

pub(crate) fn settings_revision(bytes: Option<&[u8]>) -> String {
    bytes.map(|bytes| format!("sha256:{:x}", Sha256::digest(bytes)))
        .unwrap_or_else(|| "missing".to_string())
}

fn persisted_profile_matches(old: &RelayProfile, candidate: &RelayProfile) -> bool {
    if old == candidate {
        return true;
    }
    // `base_url` / `api_key` / `model` 标记了 `skip_serializing`，前端回传时可能带上派生值，
    // 只要最终落盘的持久字段与原存档完全一致，就视为未改动旧快照（#3930）。
    matches!(
        (serde_json::to_value(old), serde_json::to_value(candidate)),
        (Ok(left), Ok(right)) if left == right
    )
}

fn validate_profile_updates(settings: &BackendSettings, raw: &Map<String, Value>) -> anyhow::Result<()> {
    let previous: BackendSettings = serde_json::from_value(Value::Object(raw.clone()))?;
    for profile in &settings.relay_profiles {
        let mut normalized = profile.clone();
        if let Err(error) = crate::relay_config::normalize_relay_profile_for_storage(&mut normalized) {
            // 旧的不支持快照允许原样保留，不能阻断用户修改无关设置。
            if previous
                .relay_profiles
                .iter()
                .any(|old| old.id == profile.id && persisted_profile_matches(old, profile))
            {
                continue;
            }
            if profile.relay_mode == RelayMode::Official && !profile.official_mix_api_key
                && previous.relay_profiles.iter().any(|old| old.id == profile.id && old.auth_contents == profile.auth_contents)
            {
                let mut without_legacy_auth = profile.clone();
                without_legacy_auth.auth_contents.clear();
                crate::relay_config::normalize_relay_profile_for_storage(&mut without_legacy_auth)?;
                continue;
            }
            // issue #3375：外层 {error} 只会打印这一条上下文，内层「具体哪个字段不通过」的
            // 原因链会被吞掉，用户完全无从修起。这里把整条原因链（{:#}）直接拼进消息。
            return Err(anyhow::anyhow!(
                "供应商 {} 配置无效（原因：{error:#}），原存档未修改",
                profile.id
            ));
        }
    }
    Ok(())
}

/// [`RelayProfile`] 序列化出来的全部字段名（含 skip_serializing 的旧凭据/地址字段）。
/// 保存时不在这里的字段才算「更新版本写的未知字段」、照原样补回；网关的 gateway.json 也用它。
pub(crate) const RELAY_PROFILE_KNOWN_FIELDS: &[&str] = &[
    "id",
    "name",
    "model",
    "baseUrl",
    "upstreamBaseUrl",
    "apiKey",
    "apiKeys",
    "activeApiKeyId",
    "protocol",
    "relayMode",
    "officialMixApiKey",
    "inactiveMixedApi",
    "officialAccountRef",
    "noAuth",
    "hideOfficialUsageAlert",
    "testModel",
    "configContents",
    "authContents",
    "useCommonConfig",
    "contextWindow",
    "autoCompactLimit",
    "modelInsertMode",
    "modelList",
    "modelWindows",
    "modelAutoCompact",
    "modelMetadata",
    "modelVlm",
    "vlmApiKey",
    "vlmModel",
    "vlmBaseUrl",
    "vlmProviderId",
    "vlmProtocol",
    "vlmImageEncoding",
    "userAgent",
    "sub2apiEnabled",
    "sub2apiMultiplier",
    "modelRoutes",
    "customHeaders",
    "standardOpenaiProtocol",
    "webSearchHistoryCompat",
    "localCompactionPromptAtEnd",
    "trustUpstreamCatalogLite",
    "strictResponsesReasoning",
    "stripImageGenerationTool",
    "stripResponsesImageDetail",
    "stripResponsesOutputEncryptedContent",
    "imageCompress",
    "zstdRequestCompression",
    "compactionModel",
    "disableToolSearch",
    "pureApiImageGeneration",
    "autoReviewModel",
    "multiAgent",
    "anthropicAuthHeader",
    "anthropicMaxTokens",
    "anthropicPromptCache",
    "anthropicImpersonateClaudeCode",
    "anthropicThinkingMode",
    "accounts",
    "modelProtocols",
    "directOnly",
    "gatewayProxy",
    "accountId",
];

fn preserve_unknown_settings_fields(
    next: &mut Map<String, Value>,
    old: &Map<String, Value>,
) -> anyhow::Result<()> {
    const KNOWN: &[&str] = RELAY_PROFILE_KNOWN_FIELDS;
    fn mark_profiles(value: &mut Value) {
        match value {
            Value::Object(object) => {
                if let Some(profiles) = object
                    .get_mut("relayProfiles")
                    .and_then(Value::as_array_mut)
                {
                    for profile in profiles.iter_mut().filter_map(Value::as_object_mut) {
                        // skip_serializing 的旧凭据/地址也是已知字段，绝不能当扩展字段补回。
                        for key in KNOWN {
                            profile.entry((*key).to_string()).or_insert(Value::Null);
                        }
                    }
                }
                for child in object.values_mut() {
                    mark_profiles(child);
                }
            }
            Value::Array(values) => {
                for child in values {
                    mark_profiles(child);
                }
            }
            _ => {}
        }
    }
    fn identity(value: &Value) -> Option<String> {
        if let Some(id) = value.get("id").and_then(Value::as_str) {
            return Some(format!("id:{id}"));
        }
        let relay = value.get("relayId").and_then(Value::as_str)?;
        Some(format!(
            "relay:{relay}:{}",
            value.get("pattern").and_then(Value::as_str).unwrap_or("")
        ))
    }
    fn merge(target: &mut Value, old: &Value, known: &Value) {
        match (target, old, known) {
            (Value::Object(target), Value::Object(old), Value::Object(known)) => {
                for (key, original) in old {
                    if let Some(shape) = known.get(key) {
                        if let Some(value) = target.get_mut(key) {
                            merge(value, original, shape);
                        }
                    } else {
                        target
                            .entry(key.clone())
                            .or_insert_with(|| original.clone());
                    }
                }
            }
            (Value::Array(target), Value::Array(old), Value::Array(known)) => {
                for row in target {
                    let Some(id) = identity(row) else {
                        continue;
                    };
                    let matches: Vec<_> = old
                        .iter()
                        .enumerate()
                        .filter(|(_, old)| identity(old).as_ref() == Some(&id))
                        .collect();
                    if matches.len() != 1 {
                        continue;
                    }
                    let (index, original) = matches[0];
                    if let Some(shape) = known.get(index) {
                        merge(row, original, shape);
                    }
                }
            }
            _ => {}
        }
    }
    let previous: BackendSettings = serde_json::from_value(Value::Object(old.clone()))?;
    let mut known = serde_json::to_value(previous)?;
    known["ccsImportSources"] = known
        .get("ccsImportSources")
        .cloned()
        .unwrap_or(Value::Null);
    known["revision"] = Value::Null;
    for key in [
        "launchMode",
        "codexAppFastStartup",
        "codexAppZedRemoteOpen",
        "zedRemoteOpenStrategy",
        "zedRemoteProjectRegistryEnabled",
        "zedRemoteSyncToZedSettings",
        "codexAppUpstreamWorktreeCreate",
        "codexAppNativeMenuLocalization",
        "codexAppServiceTierControls",
        "codexAppCustomLayoutEnabled",
        "codexAppPluginAutoExpand",
        "codexAppSessionShare",
        "computerUseGuardEnabled",
        // 旧版曾暴露可配置累计等待预算；现在由代理固定封顶，保存时清理旧键。
        "protocolProxyAutoRetryTotalBudgetSeconds",
    ]
    .into_iter()
    .chain(LEGACY_PET_WIDGET_KEYS)
    {
        known[key] = Value::Null;
    }
    mark_profiles(&mut known);
    let mut target = Value::Object(std::mem::take(next));
    merge(&mut target, &Value::Object(old.clone()), &known);
    *next = target.as_object_mut().expect("settings object").clone();
    Ok(())
}
fn normalize_settings_config_sections(mut settings: BackendSettings) -> BackendSettings {
    migrate_protocol_proxy_auto_retry_attempts(&mut settings);
    settings.usage_history_storage_mib = settings.usage_history_storage_mib.clamp(
        USAGE_HISTORY_MIN_STORAGE_MIB,
        USAGE_HISTORY_MAX_STORAGE_MIB,
    );
    settings.usage_history_precise_days = settings
        .usage_history_precise_days
        .clamp(1, USAGE_HISTORY_MAX_PRECISE_DAYS);
    settings.dictation.normalize();
    settings.web_search.normalize();
    settings.claude_app_bash_timeout.normalize();
    settings.agent_pet.normalize();
    settings.codex_app_whale_balance_protocol =
        match settings.codex_app_whale_balance_protocol.trim() {
            "custom" => "custom",
            "off" => "off",
            _ => "auto",
        }
        .to_string();
    settings.codex_app_whale_balance_path = settings.codex_app_whale_balance_path.trim().to_string();
    settings.codex_app_whale_balance_field = settings.codex_app_whale_balance_field.trim().to_string();
    settings.codex_app_whale_balance_currency = settings
        .codex_app_whale_balance_currency
        .trim()
        .to_ascii_uppercase();
    if !settings.codex_app_whale_balance_scale.is_finite()
        || settings.codex_app_whale_balance_scale <= 0.0
    {
        settings.codex_app_whale_balance_scale = default_whale_balance_scale();
    }
    settings.codex_app_typing_effect = normalize_typing_effect(&settings.codex_app_typing_effect);
    settings.codex_app_force_chinese_locale =
        normalize_force_chinese_locale(&settings.codex_app_force_chinese_locale);
    settings.ccs_db_path = settings.ccs_db_path.trim().to_string();
    settings.ccs_import_sources.retain(|id, _| settings.relay_profiles.iter().any(|profile| &profile.id == id));
    let (common, extracted_context) =
        crate::relay_config::split_context_config_sections(&settings.relay_common_config_contents);
    let context = join_config_sections(&[
        settings.relay_context_config_contents.as_str(),
        extracted_context.as_str(),
    ]);
    settings.relay_common_config_contents = crate::relay_config::normalize_config_text(&common);
    settings.relay_context_config_contents = crate::relay_config::strip_legacy_skill_tables(
        &crate::relay_config::normalize_config_text(&context),
    );
    for profile in &mut settings.relay_profiles {
        if let Some(collapsed) =
            crate::relay_config::collapse_duplicate_worktree_preferences(&profile.config_contents)
        {
            profile.config_contents = collapsed;
        }
        let mut normalized = profile.clone();
        if crate::relay_config::normalize_relay_profile_for_storage(&mut normalized).is_ok() {
            *profile = normalized;
        }
    }
    settings.codex_app_image_overlay_opacity =
        clamp_image_overlay_opacity(settings.codex_app_image_overlay_opacity);
    settings.codex_app_image_overlay_fit_mode =
        normalize_image_overlay_fit_mode(&settings.codex_app_image_overlay_fit_mode);
    settings.codex_app_dream_skin_theme =
        normalize_dream_skin_theme(&settings.codex_app_dream_skin_theme);
    if settings.codex_app_dream_skin_theme_config == DreamSkinThemeConfig::default()
        && settings.codex_app_dream_skin_theme != default_dream_skin_theme()
    {
        settings.codex_app_dream_skin_theme_config.id = settings.codex_app_dream_skin_theme.clone();
    }
    settings.codex_app_dream_skin_image_path =
        settings.codex_app_dream_skin_image_path.trim().to_string();
    settings.codex_app_stepwise_base_url =
        service_address(&settings.codex_app_stepwise_base_url).to_string();
    settings.codex_app_stepwise_api_key = settings.codex_app_stepwise_api_key.trim().to_string();
    settings.codex_app_stepwise_api_key_env =
        settings.codex_app_stepwise_api_key_env.trim().to_string();
    settings.codex_app_stepwise_protocol =
        normalize_stepwise_protocol(&settings.codex_app_stepwise_protocol);
    settings.codex_app_stepwise_generation_mode =
        normalize_stepwise_generation_mode(&settings.codex_app_stepwise_generation_mode);
    settings.codex_app_stepwise_model = settings.codex_app_stepwise_model.trim().to_string();
    settings.weixin_connect_base_url = settings
        .weixin_connect_base_url
        .trim()
        .trim_end_matches('/')
        .to_string();
    if settings.weixin_connect_base_url.is_empty() {
        settings.weixin_connect_base_url = default_weixin_connect_base_url();
    }
    settings.weixin_connect_token = settings.weixin_connect_token.trim().to_string();
    settings.weixin_connect_account_id = settings.weixin_connect_account_id.trim().to_string();
    settings.weixin_connect_allow_from = settings.weixin_connect_allow_from.trim().to_string();
    settings.weixin_connect_route_tag = settings.weixin_connect_route_tag.trim().to_string();
    settings.weixin_connect_work_dir = settings.weixin_connect_work_dir.trim().to_string();
    settings.weixin_connect_model = settings.weixin_connect_model.trim().to_string();
    settings.weixin_connect_reasoning_effort =
        settings.weixin_connect_reasoning_effort.trim().to_string();
    settings.weixin_connect_project_id = settings.weixin_connect_project_id.trim().to_string();
    settings.weixin_connect_sandbox = match settings.weixin_connect_sandbox.trim() {
        "workspace-write" => "workspace-write",
        "danger-full-access" => "danger-full-access",
        _ => "read-only",
    }
    .to_string();
    settings.weixin_connect_codex_path = settings.weixin_connect_codex_path.trim().to_string();
    // #2028 存量迁移：系统保护目录（WindowsApps）里的 CLI 无法被第三方进程执行，
    // 早期版本点「使用桌面版内置 CLI」写入过这类路径；置空后启动时会自动
    // 选用桌面版维护的标准 CLI，用户无需手动清理。
    if crate::app_paths::is_windows_store_cli_path(&settings.weixin_connect_codex_path) {
        settings.weixin_connect_codex_path = String::new();
    }
    settings.weixin_connect_linked_user_id =
        settings.weixin_connect_linked_user_id.trim().to_string();
    // 只认两种模式，其它值（含旧版本没有这个字段）都按默认的加加。
    settings.weixin_connect_default_mode =
        crate::connect::jiajia_bridge::PeerMode::parse(&settings.weixin_connect_default_mode)
            .as_str()
            .to_string();
    settings.codex_app_stepwise_max_items =
        clamp_stepwise_max_items(settings.codex_app_stepwise_max_items);
    settings.codex_app_stepwise_max_input_chars =
        clamp_stepwise_max_input_chars(settings.codex_app_stepwise_max_input_chars);
    settings.codex_app_stepwise_max_output_tokens =
        clamp_stepwise_max_output_tokens(settings.codex_app_stepwise_max_output_tokens);
    settings.codex_app_stepwise_timeout_ms =
        clamp_stepwise_timeout_ms(settings.codex_app_stepwise_timeout_ms);
    settings.protocol_proxy_auto_retry_max_attempts =
        clamp_protocol_proxy_auto_retry_max_attempts(settings.protocol_proxy_auto_retry_max_attempts);
    settings.protocol_proxy_auto_retry_interval_seconds =
        clamp_protocol_proxy_auto_retry_interval_seconds(
            settings.protocol_proxy_auto_retry_interval_seconds,
        );
    settings.protocol_proxy_auto_retry_total_wait_seconds =
        clamp_protocol_proxy_auto_retry_total_wait_seconds(
            settings.protocol_proxy_auto_retry_total_wait_seconds,
        );
    settings.protocol_proxy_auto_retry_mode =
        normalize_protocol_proxy_auto_retry_mode(&settings.protocol_proxy_auto_retry_mode);
    settings.protocol_proxy_auto_retry_status_codes =
        normalize_protocol_proxy_auto_retry_status_codes(
            &settings
                .protocol_proxy_auto_retry_status_codes
                .iter()
                .map(|code| u64::from(*code))
                .collect::<Vec<_>>(),
        );
    settings.protocol_proxy_auto_retry_commit_delay_ms =
        clamp_protocol_proxy_auto_retry_commit_delay_ms(
            settings.protocol_proxy_auto_retry_commit_delay_ms,
        );
    settings.helper_max_request_body_mib =
        clamp_helper_max_request_body_mib(settings.helper_max_request_body_mib);
    // 模型请求响应头等待上限：None 表示沿用默认（流式 120s / 非流式与压缩 600s）；
    // 0 表示关闭响应头超时；正数夹取到 120~86400 秒（与运行时 resolve_configured_header_timeout 一致）。
    settings.upstream_stream_header_timeout_secs = settings
        .upstream_stream_header_timeout_secs
        .map(clamp_upstream_header_timeout_secs);
    settings.upstream_connect_timeout_secs =
        clamp_upstream_connect_timeout_secs(settings.upstream_connect_timeout_secs);
    settings.upstream_stream_idle_timeout_secs =
        clamp_upstream_stream_idle_timeout_secs(settings.upstream_stream_idle_timeout_secs);
    // 扁平字段始终是 Codex 的唯一事实来源，这里把它镜像进 tools.codex；
    // 其它工具的分片原样保留。放在函数末尾，所有 load / save / update 路径
    // 都会经过，两边不会漂移。
    settings.sync_tool_shards();
    settings
}

fn migrate_protocol_proxy_auto_retry_attempts(settings: &mut BackendSettings) {
    if settings.protocol_proxy_auto_retry_attempts_version
        >= PROTOCOL_PROXY_AUTO_RETRY_ATTEMPTS_VERSION
    {
        return;
    }
    // 旧版中 0 次重试等同于关闭；新版 0 才表示不限次数。
    if settings.protocol_proxy_auto_retry && settings.protocol_proxy_auto_retry_max_attempts == 0 {
        settings.protocol_proxy_auto_retry = false;
    }
    settings.protocol_proxy_auto_retry_attempts_version =
        PROTOCOL_PROXY_AUTO_RETRY_ATTEMPTS_VERSION;
}

fn migrate_protocol_proxy_auto_retry_attempts_raw(raw: &mut Map<String, Value>) {
    let version = raw
        .get("protocolProxyAutoRetryAttemptsVersion")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if version >= u64::from(PROTOCOL_PROXY_AUTO_RETRY_ATTEMPTS_VERSION) {
        return;
    }
    let retry_enabled = raw
        .get("protocolProxyAutoRetry")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let attempts = raw
        .get("protocolProxyAutoRetryMaxAttempts")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| u64::from(default_protocol_proxy_auto_retry_max_attempts()));
    if retry_enabled && attempts == 0 {
        raw.insert("protocolProxyAutoRetry".to_string(), Value::Bool(false));
    }
    raw.insert(
        "protocolProxyAutoRetryAttemptsVersion".to_string(),
        Value::from(PROTOCOL_PROXY_AUTO_RETRY_ATTEMPTS_VERSION),
    );
}

fn join_config_sections(sections: &[&str]) -> String {
    let joined = sections
        .iter()
        .map(|section| section.trim())
        .filter(|section| !section.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    normalize_text_config(joined)
}

fn normalize_text_config(contents: String) -> String {
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("{trimmed}\n")
    }
}

/// 逐级解析软链接（最多 16 层，防环），返回最终目标路径；不是软链接时返回 None。
pub(crate) fn resolve_symlink_target(path: &Path) -> Option<PathBuf> {
    let mut current = path.to_path_buf();
    let mut resolved = false;
    for _ in 0..16 {
        let Ok(metadata) = fs::symlink_metadata(&current) else { break };
        if !metadata.file_type().is_symlink() {
            break;
        }
        let Ok(target) = fs::read_link(&current) else { break };
        current = if target.is_absolute() {
            target
        } else {
            current.parent().map(|parent| parent.join(&target)).unwrap_or(target)
        };
        resolved = true;
    }
    resolved.then_some(current)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    atomic_write_with(path, |file| file.write_all(bytes))
}

/// 敏感文件原子写入：在 Unix 上创建临时文件时即强制 `0o600`，且替换前始终收紧为 `0o600`
/// （绝不继承原文件更宽的 `0o644` 权限）。
pub fn atomic_write_secret(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    atomic_write_stream_inner(path, |file| file.write_all(content), false, true)
}

/// 流式原子写入：内容由 `write_contents` 直接写进临时文件，调用方不必先把
/// 完整字节拼在内存里。大文件（如历史会话的 rollout JSONL）走这条路径。
pub fn atomic_write_with(
    path: &Path,
    write_contents: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> anyhow::Result<()> {
    atomic_write_stream(path, write_contents, false)
}

pub(crate) fn atomic_write_stream(
    path: &Path,
    write_contents: impl FnOnce(&mut File) -> std::io::Result<()>,
    preserve_windows_dacl: bool,
) -> anyhow::Result<()> {
    atomic_write_stream_inner(path, write_contents, preserve_windows_dacl, false)
}

fn atomic_write_stream_inner(
    path: &Path,
    write_contents: impl FnOnce(&mut File) -> std::io::Result<()>,
    _preserve_windows_dacl: bool,
    secret: bool,
) -> anyhow::Result<()> {
    // 目标是软链接时（常见于把 ~/.codex/config.toml 链到 dotfiles 仓库），
    // 原子替换要落在链接指向的真实文件上；直接 rename 会把链接本身换成普通文件，
    // 链接被悄悄断开，dotfiles 里的原文件不再更新。
    let resolved = resolve_symlink_target(path);
    let target = resolved.as_deref().unwrap_or(path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    // 保留原文件权限：临时文件默认权限不一定和它一致；敏感文件强制 0o600，绝不放宽。
    let existing_permissions = if secret {
        None
    } else {
        match fs::metadata(target) {
            Ok(metadata) => Some(metadata.permissions()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to read permissions for {}", target.display()));
            }
        }
    };
    let temp_path = temp_path_for(target);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // 新建或恢复已移走的配置没有可继承的权限，不能让 umask 决定它是否对其他用户可读。
        let mode = existing_permissions.as_ref().map_or(0o600, |p| p.mode() & 0o600);
        options.mode(mode);
    }
    // 创建失败时临时路径不属于本次写入，不能进入下方的失败清理。
    let mut temp_file = options.open(&temp_path)
        .with_context(|| format!("failed to create temp file {}", temp_path.display()))?;
    let write_result = (|| -> std::io::Result<()> {
        #[cfg(windows)]
        if _preserve_windows_dacl && let Err(error) = copy_file_dacl(target, &temp_path) {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;

            // 只有卷明确不支持持久 ACL 时，才允许不复制权限。
            const FILE_PERSISTENT_ACLS: u32 = 0x0000_0008;
            let mut flags = 0;
            let volume = unsafe {
                GetVolumeInformationByHandleW(
                    HANDLE(temp_file.as_raw_handle()),
                    None,
                    None,
                    None,
                    Some(&mut flags),
                    None,
                )
            };
            if volume.is_err() || flags & FILE_PERSISTENT_ACLS != 0 {
                return Err(error);
            }
        }
        #[cfg(unix)]
        if secret {
            use std::os::unix::fs::PermissionsExt;
            temp_file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        write_contents(&mut temp_file)?;
        temp_file.flush()?;
        #[cfg(unix)]
        if secret {
            use std::os::unix::fs::PermissionsExt;
            temp_file.set_permissions(fs::Permissions::from_mode(0o600))?;
        } else if let Some(permissions) = existing_permissions {
            temp_file.set_permissions(permissions)?;
        }
        #[cfg(not(unix))]
        if let Some(permissions) = existing_permissions {
            temp_file.set_permissions(permissions)?;
        }
        // rename 前必须落盘：只 flush 时内容可能还在页缓存里，断电或蓝屏后会留下
        // 已经替换成功、内容却全是 NUL 的 config.toml（#2450）。
        temp_file.sync_all()?;
        Ok(())
    })();
    drop(temp_file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(error)
            .with_context(|| format!("failed to write temp file {}", temp_path.display()));
    }
    if let Err(error) = replace_file(&temp_path, target) {
        let _ = fs::remove_file(&temp_path);
        return Err(error).with_context(|| {
            format!(
                "failed to replace {} with {}",
                target.display(),
                temp_path.display()
            )
        });
    }
    Ok(())
}

#[cfg(windows)]
fn copy_file_dacl(source: &Path, target: &Path) -> std::io::Result<()> {
    use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    // 固定版本的 claude-local 已为同一 windows 依赖启用 Win32_Security。
    use windows::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetFileSecurityW, GetSecurityDescriptorControl,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
        SetFileSecurityW, UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    use windows::core::HSTRING;

    let source = HSTRING::from(source);
    let target = HSTRING::from(target);
    let mut len = 0;
    // 先取安全描述符大小；用 DWORD 对齐的缓冲区接收自相对描述符。
    unsafe {
        if !GetFileSecurityW(
            &source,
            DACL_SECURITY_INFORMATION.0,
            PSECURITY_DESCRIPTOR::default(),
            0,
            &mut len,
        )
        .as_bool()
        {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER.0 as i32) {
                return Err(error);
            }
        }
        let mut storage = vec![0u32; (len as usize).div_ceil(std::mem::size_of::<u32>())];
        let descriptor = PSECURITY_DESCRIPTOR(storage.as_mut_ptr().cast());
        GetFileSecurityW(&source, DACL_SECURITY_INFORMATION.0, descriptor, len, &mut len)
            .ok()
            .map_err(std::io::Error::other)?;
        let (mut control, mut revision) = (0, 0);
        GetSecurityDescriptorControl(descriptor, &mut control, &mut revision)
            .map_err(std::io::Error::other)?;
        let inheritance = if control & SE_DACL_PROTECTED.0 != 0 {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        SetFileSecurityW(&target, DACL_SECURITY_INFORMATION | inheritance, descriptor)
            .ok()
            .map_err(std::io::Error::other)
    }
}

#[cfg(not(windows))]
fn replace_file(source: &Path, target: &Path) -> anyhow::Result<()> {
    fs::rename(source, target)?;
    Ok(())
}

#[cfg(windows)]
fn replace_file(source: &Path, target: &Path) -> anyhow::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    use windows::core::PCWSTR;

    let source = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let target = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    // Codex 客户端 / 杀毒软件可能短暂持有目标文件的读句柄，MoveFileExW 会以
    // ERROR_ACCESS_DENIED / ERROR_SHARING_VIOLATION 失败。一次失败就让整次
    // 供应商切换报错对用户表现为「无法切换和保存供应商」（#2601 / #2500 /
    // #2612）。短退避重试几次，仍失败再把错误上抛。
    let mut last_error = None;
    for attempt in 0..6 {
        match unsafe {
            MoveFileExW(
                PCWSTR(source.as_ptr()),
                PCWSTR(target.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
        std::thread::sleep(std::time::Duration::from_millis(50 * (attempt + 1)));
    }
    Err(last_error
        .map(anyhow::Error::from)
        .unwrap_or_else(|| anyhow::anyhow!("替换文件失败")))
}

fn temp_path_for(path: &Path) -> PathBuf {
    static NEXT_TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = NEXT_TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let mut temp_path = path.to_path_buf();
    let extension = path.extension().and_then(|value| value.to_str());
    temp_path.set_extension(match extension {
        Some(extension) => format!("{extension}.{pid}.{seq}.tmp"),
        None => format!("{pid}.{seq}.tmp"),
    });
    temp_path
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_and_upstream_timeout_settings_default_clamp_and_round_trip() {
        let defaults = BackendSettings::default();
        assert_eq!(defaults.protocol_proxy_auto_retry_max_attempts, 5);
        assert_eq!(defaults.protocol_proxy_auto_retry_total_wait_seconds, 120);
        assert_eq!(
            defaults.protocol_proxy_auto_retry_attempts_version,
            PROTOCOL_PROXY_AUTO_RETRY_ATTEMPTS_VERSION
        );
        assert_eq!(defaults.upstream_connect_timeout_secs, 5);
        assert_eq!(defaults.upstream_stream_idle_timeout_secs, 300);
        assert_eq!(upstream_connect_timeout_from_secs(0), None);
        assert_eq!(
            upstream_connect_timeout_from_secs(5),
            Some(std::time::Duration::from_secs(5))
        );
        assert_eq!(
            upstream_connect_timeout_from_secs(500),
            Some(std::time::Duration::from_secs(300))
        );

        let mut legacy = serde_json::to_value(&defaults).unwrap();
        for key in [
            "protocolProxyAutoRetryAttemptsVersion",
            "upstreamConnectTimeoutSecs",
            "upstreamStreamIdleTimeoutSecs",
        ] {
            legacy.as_object_mut().unwrap().remove(key);
        }
        let legacy: BackendSettings = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy.protocol_proxy_auto_retry_attempts_version, 0);
        assert_eq!(legacy.protocol_proxy_auto_retry_total_wait_seconds, 120);
        assert_eq!(legacy.upstream_connect_timeout_secs, 5);
        assert_eq!(legacy.upstream_stream_idle_timeout_secs, 300);

        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path().join("settings.json"));
        let updated = store
            .update(json!({
                "protocolProxyAutoRetryMaxAttempts": 0,
                "protocolProxyAutoRetryTotalWaitSeconds": 3600,
                "upstreamConnectTimeoutSecs": 0,
                "upstreamStreamIdleTimeoutSecs": 36_000,
            }))
            .unwrap();
        assert_eq!(updated.protocol_proxy_auto_retry_max_attempts, 0);
        assert_eq!(updated.protocol_proxy_auto_retry_total_wait_seconds, 3600);
        assert_eq!(
            updated.protocol_proxy_auto_retry_attempts_version,
            PROTOCOL_PROXY_AUTO_RETRY_ATTEMPTS_VERSION
        );
        assert_eq!(updated.upstream_connect_timeout_secs, 0);
        assert_eq!(updated.upstream_stream_idle_timeout_secs, 3_600);

        let updated = store
            .update(json!({
                "protocolProxyAutoRetryMaxAttempts": 99,
                "protocolProxyAutoRetryTotalWaitSeconds": 9999,
                "upstreamConnectTimeoutSecs": 500,
                "upstreamStreamIdleTimeoutSecs": 1,
            }))
            .unwrap();
        assert_eq!(updated.protocol_proxy_auto_retry_max_attempts, 20);
        assert_eq!(updated.protocol_proxy_auto_retry_total_wait_seconds, 3600);
        assert_eq!(updated.upstream_connect_timeout_secs, 300);
        assert_eq!(updated.upstream_stream_idle_timeout_secs, 30);
        let stored = fs::read_to_string(dir.path().join("settings.json")).unwrap();
        assert!(!stored.contains("protocolProxyAutoRetryTotalBudgetSeconds"));
    }

    #[test]
    fn legacy_zero_attempt_retry_migrates_off_but_new_zero_remains_unlimited() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = SettingsStore::new(path.clone());
        let mut old = serde_json::to_value(BackendSettings::default()).unwrap();
        let raw = old.as_object_mut().unwrap();
        raw.remove("protocolProxyAutoRetryAttemptsVersion");
        raw.insert("protocolProxyAutoRetry".into(), Value::Bool(true));
        raw.insert("protocolProxyAutoRetryMaxAttempts".into(), Value::from(0));
        raw.insert("protocolProxyAutoRetryTotalBudgetSeconds".into(), Value::from(0));
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();

        let loaded = store.load().unwrap();
        assert!(!loaded.protocol_proxy_auto_retry);
        assert_eq!(
            loaded.protocol_proxy_auto_retry_attempts_version,
            PROTOCOL_PROXY_AUTO_RETRY_ATTEMPTS_VERSION
        );
        // 仅保存会话规则不能顺带改写重试开关、版本或旧预算字段。
        let (returned, _) = store
            .save_session_source_rules_and_sync_retention(loaded.session_source_rules.clone(), None)
            .unwrap();
        assert!(!returned.protocol_proxy_auto_retry);
        let retained: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for key in [
            "protocolProxyAutoRetry",
            "protocolProxyAutoRetryMaxAttempts",
            "protocolProxyAutoRetryAttemptsVersion",
            "protocolProxyAutoRetryTotalBudgetSeconds",
        ] {
            assert_eq!(retained.get(key), old.get(key), "{key}");
        }
        // 普通部分更新会先把旧语义落盘，且清除已废弃的可配置预算键。
        let migrated = store.update(json!({ "providerSyncEnabled": false })).unwrap();
        assert!(!migrated.protocol_proxy_auto_retry);
        let stored: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            stored.get("protocolProxyAutoRetryAttemptsVersion"),
            Some(&Value::from(PROTOCOL_PROXY_AUTO_RETRY_ATTEMPTS_VERSION))
        );
        assert_eq!(stored.get("protocolProxyAutoRetry"), Some(&Value::Bool(false)));
        assert!(stored.get("protocolProxyAutoRetryTotalBudgetSeconds").is_none());

        // 整份表单保存走 prepare_save_bytes，也必须迁移旧语义并删除废弃预算键。
        let save_path = dir.path().join("save-settings.json");
        let save_store = SettingsStore::new(save_path.clone());
        let mut old_for_save = serde_json::to_value(BackendSettings::default()).unwrap();
        let raw = old_for_save.as_object_mut().unwrap();
        raw.remove("protocolProxyAutoRetryAttemptsVersion");
        raw.insert("protocolProxyAutoRetry".into(), Value::Bool(true));
        raw.insert("protocolProxyAutoRetryMaxAttempts".into(), Value::from(0));
        raw.insert("protocolProxyAutoRetryTotalBudgetSeconds".into(), Value::from(0));
        fs::write(&save_path, serde_json::to_vec(&old_for_save).unwrap()).unwrap();
        let loaded_for_save = save_store.load().unwrap();
        save_store.save(&loaded_for_save).unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&save_path).unwrap()).unwrap();
        assert_eq!(saved.get("protocolProxyAutoRetry"), Some(&Value::Bool(false)));
        assert_eq!(
            saved.get("protocolProxyAutoRetryAttemptsVersion"),
            Some(&Value::from(PROTOCOL_PROXY_AUTO_RETRY_ATTEMPTS_VERSION))
        );
        assert!(saved.get("protocolProxyAutoRetryTotalBudgetSeconds").is_none());

        // 用户明确重新开启并把次数设为 0 后，新语义允许不限次数。
        let explicitly_enabled = store
            .update(json!({
                "protocolProxyAutoRetry": true,
                "protocolProxyAutoRetryMaxAttempts": 0,
            }))
            .unwrap();
        assert!(explicitly_enabled.protocol_proxy_auto_retry);
        assert_eq!(explicitly_enabled.protocol_proxy_auto_retry_max_attempts, 0);
        assert_eq!(
            explicitly_enabled.protocol_proxy_auto_retry_attempts_version,
            PROTOCOL_PROXY_AUTO_RETRY_ATTEMPTS_VERSION
        );
    }

    #[test]
    fn usage_history_enabled_reads_current_settings_and_retains_validation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = SettingsStore::new(path.clone());
        assert!(!store.usage_history_enabled().unwrap());
        fs::write(
            &path,
            br#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true}"#,
        )
        .unwrap();
        assert!(store.usage_history_enabled().unwrap());
        fs::write(&path, br#"{"usageHistoryEnabled":false}"#).unwrap();
        assert!(!store.usage_history_enabled().unwrap());
        fs::write(&path, br#"{"usageHistoryEnabled":true,"relayProfiles":42}"#).unwrap();
        assert!(store.usage_history_enabled().is_err());
        assert!(store.load().is_err());
    }

    #[test]
    fn usage_history_metadata_only_requires_explicit_consent_after_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = SettingsStore::new(path.clone());

        for legacy in [
            json!({"usageHistoryEnabled": true, "otherSetting": 7}),
            json!({
                "usageHistoryEnabled": true,
                "usageExecutionDetailEnabled": false,
                "otherSetting": 7,
            }),
        ] {
            fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
            assert!(!store.usage_history_enabled().unwrap());
            let mut form = store.load().unwrap();
            assert!(!form.usage_history_enabled);
            form.usage_history_enabled = true;
            store.save(&form).unwrap();
            assert!(!store.usage_history_enabled().unwrap());
            assert!(!store.update(json!({"usageExecutionDetailEnabled": true})).unwrap().usage_history_enabled);
            assert_eq!(store.load_raw_object().unwrap()["otherSetting"], 7);
        }

        assert!(store.update(json!({"usageHistoryEnabled": true})).unwrap().usage_history_enabled);
        assert!(store.usage_history_enabled().unwrap());
        let granted = store.load().unwrap();
        assert!(granted.usage_history_enabled);
        assert!(serde_json::to_value(&granted).unwrap().get(USAGE_DETAIL_CONSENT_KEY).is_none());
        store.save(&granted).unwrap();
        assert!(store.usage_history_enabled().unwrap());
        store.update(json!({"usageHistoryEnabled": false})).unwrap();
        assert!(!store.usage_history_enabled().unwrap());
        assert_eq!(store.load_raw_object().unwrap()[USAGE_DETAIL_CONSENT_KEY], false);
    }

    #[test]
    fn usage_history_policy_round_trips_without_changing_the_grant() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, br#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true}"#).unwrap();
        let store = SettingsStore::new(path);
        let defaults = store.load().unwrap();
        assert_eq!(defaults.usage_history_storage_mib, 4096);
        assert_eq!(defaults.usage_history_precise_days, 60);

        store
            .update(json!({"usageHistoryStorageMiB": 3072, "usageHistoryPreciseDays": 90}))
            .unwrap();
        store
            .update(json!({"usageHistoryStorageMiB": 63, "usageHistoryPreciseDays": 366}))
            .unwrap();
        store.update(json!({"usageHistoryStorageMiB": 65_537})).unwrap();
        let saved = store.load().unwrap();
        assert_eq!(saved.usage_history_storage_mib, 3072);
        assert_eq!(saved.usage_history_precise_days, 90);
        assert!(saved.usage_history_enabled);
        for value in [USAGE_HISTORY_MIN_STORAGE_MIB, USAGE_HISTORY_MAX_STORAGE_MIB] {
            let updated = store.update(json!({"usageHistoryStorageMiB": value})).unwrap();
            assert_eq!(updated.usage_history_storage_mib, value);
        }
        let mut full = store.load().unwrap();
        full.usage_history_storage_mib = 1;
        store.save(&full).unwrap();
        assert_eq!(store.load().unwrap().usage_history_storage_mib, USAGE_HISTORY_MIN_STORAGE_MIB);
    }

    #[test]
    fn usage_history_precise_days_is_clamped_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, br#"{"usageHistoryEnabled":true}"#).unwrap();
        let store = SettingsStore::new(path);
        let mut full = store.load().unwrap();
        for (input, expected) in [
            (0, 1),
            (400, USAGE_HISTORY_MAX_PRECISE_DAYS),
            (60, 60),
            (1, 1),
            (USAGE_HISTORY_MAX_PRECISE_DAYS, USAGE_HISTORY_MAX_PRECISE_DAYS),
        ] {
            full.usage_history_precise_days = input;
            store.save(&full).unwrap();
            full = store.load().unwrap();
            assert_eq!(full.usage_history_precise_days, expected);
        }
    }

    #[test]
    fn settings_weixin_outbound_revision_ignores_defaults_and_unrelated_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, b"{}").unwrap();
        let store = SettingsStore::new(path);
        store.save(&store.load().unwrap()).unwrap();
        assert!(!store.load_raw_object().unwrap().contains_key("_weixinOutboundRevision"));
        store.update(json!({"weixinConnectModel": "next-turn-model", "_weixinOutboundRevision": "untrusted"})).unwrap();
        assert!(!store.load_raw_object().unwrap().contains_key("_weixinOutboundRevision"));
        store.update(json!({"weixinConnectEnabled": true})).unwrap();
        let revision = store.load_raw_object().unwrap()["_weixinOutboundRevision"].clone();
        store.update(json!({"weixinConnectEnabled": true, "_weixinOutboundRevision": "untrusted"})).unwrap();
        let mut settings = store.load().unwrap();
        settings.weixin_connect_model = "another-next-turn-model".into();
        store.save(&settings).unwrap();
        assert_eq!(store.load_raw_object().unwrap()["_weixinOutboundRevision"], revision);
        store.update(json!({"weixinConnectEnabled": false})).unwrap();
        assert_ne!(store.load_raw_object().unwrap()["_weixinOutboundRevision"], revision);
    }

    #[test]
    fn completed_schedule_unlocks_even_if_a_child_inherited_the_handle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".schedules.lock");
        let lease = try_lock_exclusive_file(&path).unwrap().unwrap();
        let inherited = lease.0.try_clone().unwrap();
        assert!(try_lock_exclusive_file(&path).unwrap().is_none());
        drop(lease);
        assert!(try_lock_exclusive_file(&path).unwrap().is_some());
        drop(inherited);
    }

    #[test]
    fn settings_committed_read_does_not_wait_for_a_cloned_write_lock_handle() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path().join("settings.json"));
        store.save(&store.load().unwrap()).unwrap();
        let lock = store.write_lock().unwrap();
        let inherited = lock._lock.0.try_clone().unwrap();
        assert!(store.try_load_committed().unwrap().is_none());
        drop(lock);
        assert!(
            store.try_load_committed().unwrap().is_some(),
            "a completed transaction kept its lock through a cloned handle"
        );
        drop(inherited);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_keeps_symlink_and_updates_its_target() {
        let temp = tempfile::tempdir().unwrap();
        let dotfiles = temp.path().join("dotfiles");
        std::fs::create_dir_all(&dotfiles).unwrap();
        let target = dotfiles.join("config.toml");
        std::fs::write(&target, "model = \"old\"\n").unwrap();
        let home = temp.path().join(".codex");
        std::fs::create_dir_all(&home).unwrap();
        let link = home.join("config.toml");
        std::os::unix::fs::symlink("../dotfiles/config.toml", &link).unwrap();

        atomic_write(&link, b"model = \"new\"\n").unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "软链接不能被替换成普通文件");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "model = \"new\"\n");
        let leftovers: Vec<_> = std::fs::read_dir(&home).unwrap().filter_map(Result::ok)
            .map(|entry| entry.file_name()).collect();
        assert_eq!(leftovers.len(), 1, "链接所在目录不应残留临时文件：{leftovers:?}");
    }

    #[cfg(windows)]
    #[test]
    fn atomic_write_aborts_before_staging_if_the_dacl_cannot_be_read() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("removed-request-log.jsonl");

        let result = atomic_write_stream(&target, |_| panic!("staged data without DACL"), true);

        assert!(result.is_err());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    /// 每次新建一个随机命名的空目录。不能用「进程号 + 计数器」命名：目录不会删除，
    /// 进程号复用后会撞上上次留下的 settings.json，保存时报 settings_revision_conflict。
    fn temp_dir() -> std::path::PathBuf {
        tempfile::Builder::new()
            .prefix("codex-plus-core-settings-test-")
            .tempdir()
            .unwrap()
            .keep()
    }

    #[test]
    fn claude_enhancement_switches_default_on_and_respect_explicit_off() {
        // 老用户的 settings.json 里没有这两个键：必须按默认开启读出来，否则升级后
        // 语音入口与中文界面会静默消失，用户会以为是坏了，而不是自己关掉的。
        let mut legacy = serde_json::to_value(BackendSettings::default()).unwrap();
        let legacy = legacy.as_object_mut().unwrap();
        legacy.remove("claudeAppVoiceInput");
        legacy.remove("claudeAppLocalization");
        let parsed: BackendSettings = serde_json::from_value(serde_json::Value::Object(legacy.clone())).unwrap();
        assert!(parsed.claude_app_voice_input, "缺少键时语音输入应按默认开启");
        assert!(parsed.claude_app_localization, "缺少键时界面汉化应按默认开启");

        let mut off = serde_json::to_value(BackendSettings::default()).unwrap();
        off["claudeAppVoiceInput"] = json!(false);
        off["claudeAppLocalization"] = json!(false);
        let parsed: BackendSettings = serde_json::from_value(off).unwrap();
        assert!(!parsed.claude_app_voice_input, "显式关闭必须被尊重");
        assert!(!parsed.claude_app_localization, "显式关闭必须被尊重");
    }

    #[test]
    fn claude_extensions_default_off_and_respect_explicit_choice() {
        assert!(!BackendSettings::default().claude_app_extensions);
        let mut value = serde_json::to_value(BackendSettings::default()).unwrap();
        value.as_object_mut().unwrap().remove("claudeAppExtensions");
        let legacy: BackendSettings = serde_json::from_value(value.clone()).unwrap();
        assert!(!legacy.claude_app_extensions, "旧配置不能自动加载 Claude 拓展");

        for enabled in [true, false] {
            value["claudeAppExtensions"] = json!(enabled);
            let parsed: BackendSettings = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(parsed.claude_app_extensions, enabled);
            assert_eq!(serde_json::to_value(parsed).unwrap()["claudeAppExtensions"], enabled);
        }
    }

    #[test]
    fn claude_extensions_partial_updates_persist_explicit_choice() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let store = SettingsStore::new(path.clone());
        assert!(!store.load().unwrap().claude_app_extensions);

        for enabled in [true, false] {
            let updated = store.update(json!({"claudeAppExtensions": enabled})).unwrap();
            assert_eq!(updated.claude_app_extensions, enabled);
            assert_eq!(store.load().unwrap().claude_app_extensions, enabled);
            let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(raw["claudeAppExtensions"], json!(enabled));
        }
    }

    #[test]
    fn claude_bash_timeout_defaults_off_and_normalizes_seconds() {
        let settings = BackendSettings::default();
        assert!(!settings.claude_app_bash_timeout.enabled);
        assert!(settings.claude_app_bash_timeout.default_enabled);
        assert_eq!(settings.claude_app_bash_timeout.default_seconds, 120);
        assert!(settings.claude_app_bash_timeout.max_enabled);
        assert_eq!(settings.claude_app_bash_timeout.max_seconds, 1800);

        let mut value = serde_json::to_value(settings).unwrap();
        value["claudeAppBashTimeout"] = json!({
            "enabled": true,
            "defaultEnabled": false,
            "defaultSeconds": 0,
            "maxEnabled": true,
            "maxSeconds": 99_999_999
        });
        let parsed = normalize_settings_config_sections(
            serde_json::from_value::<BackendSettings>(value).unwrap(),
        );
        assert!(parsed.claude_app_bash_timeout.enabled);
        assert!(!parsed.claude_app_bash_timeout.default_enabled);
        assert_eq!(parsed.claude_app_bash_timeout.default_seconds, 1);
        assert_eq!(
            parsed.claude_app_bash_timeout.max_seconds,
            ClaudeBashTimeoutSettings::MAX_SECONDS
        );
    }

    #[test]
    fn claude_bash_timeout_environment_only_contains_enabled_overrides() {
        let mut settings = ClaudeBashTimeoutSettings {
            enabled: true,
            default_enabled: false,
            default_seconds: 90,
            max_enabled: true,
            max_seconds: 1800,
        };
        assert_eq!(
            settings.environment(),
            vec![("BASH_MAX_TIMEOUT_MS", "1800000".to_string())]
        );
        settings.enabled = false;
        assert!(settings.environment().is_empty());
    }

    #[test]
    fn atomic_write_replaces_existing_file_and_removes_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, b"old").unwrap();
        let check = |expected: &[u8]| {
            assert_eq!(std::fs::read(&path).unwrap(), expected);
            let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap()
                .map(|entry| entry.unwrap().path()).collect();
            assert_eq!(entries, [path.clone()], "不应遗留临时文件");
        };

        let failed = atomic_write_with(&path, |file| {
            std::io::Write::write_all(file, b"partial")?;
            Err(std::io::Error::other("simulated write failure"))
        });
        assert!(failed.is_err());
        check(b"old");
        atomic_write(&path, b"new").unwrap();
        check(b"new");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_creates_private_files_and_secret_writes_tighten_existing_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        atomic_write_with(&path, |file| {
            assert_eq!(file.metadata()?.permissions().mode() & 0o077, 0);
            std::io::Write::write_all(file, b"{}")
        })
        .unwrap();
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(), 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        atomic_write(&path, b"{}").unwrap();
        assert_eq!(mode(), 0o640);
        atomic_write_secret(&path, b"{}").unwrap();
        assert_eq!(mode(), 0o600);
    }

    #[test]
    fn settings_default_matches_expected_behavior() {
        let settings = BackendSettings::default();
        assert!(!settings.provider_sync_enabled);
        assert!(settings.session_index_repair_enabled);
        assert!(settings.relay_profiles_enabled);
        assert!(settings.enhancements_enabled);
        assert!(settings.codex_app_plugin_marketplace_unlock);
        assert_eq!(settings.codex_app_force_chinese_locale, "off");
        assert!(!settings.codex_app_thread_id_badge);
        assert!(!settings.codex_goals_enabled);
        assert!(settings.codex_app_path.is_empty());
        assert!(settings.codex_extra_args.is_empty());
        assert_eq!(settings.relay_base_url, default_relay_base_url());
        assert!(settings.relay_api_key.is_empty());
        assert_eq!(settings.relay_profiles[0].relay_mode, RelayMode::Official);
        assert!(settings.relay_common_config_contents.is_empty());
        assert_eq!(settings.relay_test_model, default_relay_test_model());
        assert!(!settings.codex_app_stepwise_enabled);
        assert_eq!(settings.codex_app_stepwise_generation_mode, "auto");
        assert!(!settings.codex_app_answer_outline_enabled);
        assert!(!settings.codex_app_stepwise_direct_send);
        assert!(settings.codex_app_stepwise_base_url.is_empty());
        assert!(settings.codex_app_stepwise_api_key.is_empty());
        assert_eq!(
            settings.codex_app_stepwise_api_key_env,
            "CODEX_STEPWISE_API_KEY"
        );
        assert_eq!(settings.codex_app_stepwise_protocol, "chat_completions");
        assert!(settings.codex_app_stepwise_model.is_empty());
        assert_eq!(settings.codex_app_stepwise_max_items, 4);
        assert_eq!(settings.codex_app_stepwise_max_input_chars, 6000);
        assert_eq!(settings.codex_app_stepwise_max_output_tokens, 500);
        assert_eq!(settings.codex_app_stepwise_timeout_ms, 8000);
        assert!(!settings.weixin_connect_enabled);
        assert_eq!(
            settings.weixin_connect_base_url,
            crate::connect::DEFAULT_WEIXIN_BASE_URL
        );
        assert!(settings.weixin_connect_token.is_empty());
        assert!(settings.weixin_connect_reasoning_effort.is_empty());
        assert!(settings.weixin_connect_project_id.is_empty());
        assert_eq!(settings.weixin_connect_sandbox, "read-only");
    }

    #[test]
    fn web_search_settings_default_off_and_round_trip_per_provider() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        let mut settings = BackendSettings::default();
        assert_eq!(settings.web_search.max_rounds, 3);
        settings.web_search = WebSearchSettings {
            enabled: true,
            provider: WebSearchProvider::Tavily,
            exa_api_key: " exa-key ".to_string(),
            exa_api_key_env: "EXA_TEST_KEY".to_string(),
            tavily_api_key: "tavily-key".to_string(),
            tavily_api_key_env: "TAVILY_TEST_KEY".to_string(),
            result_limit: 99,
            max_rounds: 99,
            timeout_seconds: 0,
        };

        store.save(&settings).unwrap();
        let loaded = store.load().unwrap();

        assert!(loaded.web_search.enabled);
        assert_eq!(loaded.web_search.provider, WebSearchProvider::Tavily);
        assert_eq!(loaded.web_search.exa_api_key, "exa-key");
        assert_eq!(loaded.web_search.exa_api_key_env, "EXA_TEST_KEY");
        assert_eq!(loaded.web_search.tavily_api_key, "tavily-key");
        assert_eq!(loaded.web_search.tavily_api_key_env, "TAVILY_TEST_KEY");
        assert_eq!(loaded.web_search.result_limit, 20);
        assert_eq!(loaded.web_search.max_rounds, 10);
        assert_eq!(loaded.web_search.timeout_seconds, 1);
    }

    #[test]
    fn web_search_update_patch_merges_without_resetting_other_settings() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        let initial = BackendSettings::default();
        store.save(&initial).unwrap();

        let updated = store
            .update(json!({
                "webSearch": {
                    "enabled": true,
                    "provider": "tavily",
                    "tavilyApiKey": "tavily-key",
                    "resultLimit": 99,
                    "maxRounds": 99,
                    "timeoutSeconds": 61
                }
            }))
            .unwrap();
        let raw = store.load_raw_object().unwrap();
        assert_eq!(raw["webSearch"]["enabled"], json!(true));

        assert!(updated.web_search.enabled);
        assert_eq!(updated.web_search.provider, WebSearchProvider::Tavily);
        assert_eq!(updated.web_search.tavily_api_key, "tavily-key");
        assert_eq!(updated.web_search.tavily_api_key_env, "TAVILY_API_KEY");
        assert_eq!(updated.web_search.result_limit, 20);
        assert_eq!(updated.web_search.max_rounds, 10);
        assert_eq!(updated.web_search.timeout_seconds, 60);
        assert_eq!(updated.codex_app_path, initial.codex_app_path);
        assert_eq!(updated.relay_profiles, initial.relay_profiles);
    }

    #[test]
    fn web_search_update_preserves_stored_keys_when_fields_are_blank_or_missing() {
        const EXA_SENTINEL: &str = "SENTINEL_EXA_KEY_DO_NOT_LEAK";
        const TAVILY_SENTINEL: &str = "SENTINEL_TAVILY_KEY_DO_NOT_LEAK";

        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        let mut initial = BackendSettings::default();
        initial.web_search.exa_api_key = EXA_SENTINEL.to_string();
        initial.web_search.tavily_api_key = TAVILY_SENTINEL.to_string();
        store.save(&initial).unwrap();

        let updated = store
            .update(json!({
                "webSearch": {
                    "enabled": true,
                    "provider": "tavily",
                    "exaApiKey": "",
                    "tavilyApiKey": "   ",
                    "resultLimit": 7
                }
            }))
            .unwrap();
        assert_eq!(updated.web_search.exa_api_key, EXA_SENTINEL);
        assert_eq!(updated.web_search.tavily_api_key, TAVILY_SENTINEL);
        assert_eq!(updated.web_search.result_limit, 7);

        let updated = store
            .update(json!({
                "webSearch": {
                    "enabled": false,
                    "exaApiKeyConfigured": false,
                    "tavilyApiKeyConfigured": false
                }
            }))
            .unwrap();
        assert_eq!(updated.web_search.exa_api_key, EXA_SENTINEL);
        assert_eq!(updated.web_search.tavily_api_key, TAVILY_SENTINEL);
        assert!(!updated.web_search.enabled);
    }

    #[test]
    fn settings_deserialize_normalizes_stepwise_protocol_and_supports_legacy_missing_field() {
        let defaults: BackendSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults.codex_app_stepwise_protocol, "chat_completions");

        for protocol in [
            "chat_completions",
            "responses",
            "anthropic_messages",
            "auto",
        ] {
            let settings: BackendSettings = serde_json::from_value(json!({
                "codexAppStepwiseProtocol": format!(" {protocol} ")
            }))
            .unwrap();
            assert_eq!(settings.codex_app_stepwise_protocol, protocol);
        }

        let invalid: BackendSettings = serde_json::from_value(json!({
            "codexAppStepwiseProtocol": "unsupported"
        }))
        .unwrap();
        assert_eq!(invalid.codex_app_stepwise_protocol, "chat_completions");
    }

    #[test]
    fn settings_deserialize_defaults_stepwise_ui_settings() {
        let defaults: BackendSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults.codex_app_stepwise_generation_mode, "auto");
        assert!(!defaults.codex_app_answer_outline_enabled);

        let explicitly_enabled: BackendSettings = serde_json::from_value(json!({
            "codexAppAnswerOutlineEnabled": true
        }))
        .unwrap();
        assert!(explicitly_enabled.codex_app_answer_outline_enabled);
    }

    #[test]
    fn settings_deserialize_normalizes_stepwise_generation_mode() {
        let manual: BackendSettings = serde_json::from_value(json!({
            "codexAppStepwiseGenerationMode": " manual "
        }))
        .unwrap();
        assert_eq!(manual.codex_app_stepwise_generation_mode, "manual");

        let invalid: BackendSettings = serde_json::from_value(json!({
            "codexAppStepwiseGenerationMode": "unsupported"
        }))
        .unwrap();
        assert_eq!(invalid.codex_app_stepwise_generation_mode, "auto");
    }

    /// issue #2846：老 settings.json 没有 sessionIndexRepairEnabled 字段，
    /// 反序列化时必须补成 true（修复索引默认开），不能因为缺字段跟着 provider sync 一起被关。
    #[test]
    fn session_index_repair_enabled_defaults_on_missing_field() {
        let settings: BackendSettings =
            serde_json::from_str(r#"{"providerSyncEnabled":false}"#).unwrap();
        assert!(!settings.provider_sync_enabled);
        assert!(settings.session_index_repair_enabled);
        let settings: BackendSettings =
            serde_json::from_str(r#"{"providerSyncEnabled":true}"#).unwrap();
        assert!(settings.provider_sync_enabled);
        assert!(settings.session_index_repair_enabled);
        let settings: BackendSettings =
            serde_json::from_str(r#"{"sessionIndexRepairEnabled":false}"#).unwrap();
        assert!(!settings.session_index_repair_enabled);
    }

    #[test]
    fn settings_deserialize_ignores_removed_cli_wrapper_keys() {
        let settings: BackendSettings = serde_json::from_str(
            r#"{"codexAppPath":"C:\\Portable\\Codex\\app","providerSyncEnabled":true,"codexGoalsEnabled":true,"cliWrapperEnabled":true,"cliWrapperBaseUrl":"https://example.test","cliWrapperApiKey":"sk-test","cliWrapperApiKeyEnv":""}"#,
        )
        .unwrap();
        assert_eq!(settings.codex_app_path, r"C:\Portable\Codex\app");
        assert!(settings.provider_sync_enabled);
        assert!(settings.codex_goals_enabled);
        assert_eq!(settings.relay_base_url, default_relay_base_url());
        assert!(settings.codex_extra_args.is_empty());
        let saved = serde_json::to_value(&settings).unwrap();
        assert!(saved.get("cliWrapperEnabled").is_none());
        assert!(saved.get("cliWrapperBaseUrl").is_none());
        assert!(saved.get("cliWrapperApiKey").is_none());
        assert!(saved.get("cliWrapperApiKeyEnv").is_none());
    }

    #[test]
    fn settings_deserialize_keeps_plugin_marketplace_unlock_switch() {
        let settings: BackendSettings = serde_json::from_str(
            r#"{
                "codexAppPluginMarketplaceUnlock": true,
                "codexAppPluginAutoExpand": false
            }"#,
        )
        .unwrap();

        assert!(settings.codex_app_plugin_marketplace_unlock);
        let saved = serde_json::to_value(&settings).unwrap();
        assert!(saved.get("codexAppPluginAutoExpand").is_none());

        let legacy_settings: BackendSettings = serde_json::from_str(
            r#"{
                "codexAppForcePluginInstall": false
            }"#,
        )
        .unwrap();

        assert!(legacy_settings.codex_app_plugin_marketplace_unlock);
    }

    #[test]
    fn settings_deserialize_reads_codex_extra_args() {
        let settings: BackendSettings = serde_json::from_str(
            r#"{"codexExtraArgs":["--force_high_performance_gpu"," --ignored-trimmed-by-ui "]}"#,
        )
        .unwrap();

        assert_eq!(
            settings.codex_extra_args,
            vec![
                "--force_high_performance_gpu".to_string(),
                " --ignored-trimmed-by-ui ".to_string(),
            ]
        );
    }

    #[test]
    fn relay_profile_official_mix_api_key_defaults_to_false() {
        let profile: RelayProfile =
            serde_json::from_str(r#"{"id":"official","name":"官方","relayMode":"official"}"#)
                .unwrap();

        assert_eq!(profile.relay_mode, RelayMode::Official);
        assert!(!profile.official_mix_api_key);
        assert!(!profile.hide_official_usage_alert);
        assert!(profile.test_model.is_empty());
    }

    #[test]
    fn relay_profile_context_fields_default_to_empty() {
        let profile = RelayProfile::default();

        assert!(profile.use_common_config);
        assert!(profile.context_window.is_empty());
        assert!(profile.auto_compact_limit.is_empty());
        assert_eq!(profile.model_insert_mode, RelayModelInsertMode::Patch);
        assert!(profile.model_list.is_empty());
        assert!(profile.model_auto_compact.is_empty());
        assert!(profile.model_routes.is_empty());
        assert!(!profile.has_model_routes());
    }

    #[test]
    fn no_auth_relay_requires_protocol_proxy() {
        let settings = BackendSettings {
            relay_profiles: vec![RelayProfile {
                relay_mode: RelayMode::PureApi,
                no_auth: true,
                base_url: "https://relay.example.test/v1".to_string(),
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        };

        assert!(settings.active_relay_uses_protocol_proxy());
    }

    #[test]
    fn relay_profile_accepts_json_text_fields_written_as_maps() {
        let profile: RelayProfile = serde_json::from_value(serde_json::json!({
            "id": "relay",
            "name": "Relay",
            "modelWindows": { "model-a": 500000 },
            "modelAutoCompact": { "model-a": 80 },
            "modelMetadata": { "model-a": { "supports_search_tool": true } },
            "modelVlm": { "model-a": "strip" }
        }))
        .unwrap();

        let saved = serde_json::to_value(&profile).unwrap();
        // 数字值转成字符串：应用供应商时这两张表只认字符串值。
        assert_eq!(saved["modelWindows"], r#"{"model-a":"500000"}"#);
        assert_eq!(saved["modelAutoCompact"], r#"{"model-a":"80"}"#);
        assert_eq!(
            saved["modelMetadata"],
            r#"{"model-a":{"supports_search_tool":true}}"#
        );
        assert_eq!(saved["modelVlm"], r#"{"model-a":"strip"}"#);
    }

    #[test]
    fn relay_profile_model_auto_compact_is_opt_in_and_round_trips() {
        let profile = RelayProfile::default();
        let serialized = serde_json::to_value(&profile).unwrap();
        assert!(serialized.get("modelAutoCompact").is_none());

        let profile: RelayProfile = serde_json::from_value(serde_json::json!({
            "id": "relay",
            "name": "Relay",
            "modelAutoCompact": "{\"gpt-5.6-sol\":\"84.329412%\"}"
        }))
        .unwrap();
        assert_eq!(
            profile.model_auto_compact,
            r#"{"gpt-5.6-sol":"84.329412%"}"#
        );
    }

    #[test]
    fn relay_profile_model_metadata_is_opt_in_and_round_trips() {
        let profile = RelayProfile::default();
        let serialized = serde_json::to_value(&profile).unwrap();
        assert!(serialized.get("modelMetadata").is_none());

        let profile: RelayProfile = serde_json::from_value(serde_json::json!({
            "id": "relay",
            "name": "Relay",
            "modelMetadata": "{\"gpt-5.6-sol\":{\"supports_search_tool\":true}}"
        }))
        .unwrap();
        assert_eq!(
            profile.model_metadata,
            r#"{"gpt-5.6-sol":{"supports_search_tool":true}}"#
        );
    }

    #[test]
    fn relay_profile_model_routes_roundtrip_in_camel_case() {
        let profile: RelayProfile = serde_json::from_str(
            r#"{
                "id":"relay-a",
                "name":"供应商 A",
                "modelRoutes":[{
                    "model":"gpt-5.6-luna",
                    "targetRelayId":"relay-b",
                    "targetModel":"provider-luna"
                }]
            }"#,
        )
        .unwrap();

        assert!(profile.has_model_routes());
        assert_eq!(profile.model_routes[0].model, "gpt-5.6-luna");
        assert_eq!(profile.model_routes[0].target_relay_id, "relay-b");
        assert_eq!(profile.model_routes[0].target_model, "provider-luna");

        let saved = serde_json::to_value(profile).unwrap();
        assert_eq!(saved["modelRoutes"][0]["targetRelayId"], "relay-b");
        assert_eq!(saved["modelRoutes"][0]["targetModel"], "provider-luna");
    }

    #[test]
    fn relay_profile_disable_tool_search_roundtrips_in_camel_case() {
        // #2868：手动关闭 tool_search 的开关按 disableToolSearch 往返。
        let profile: RelayProfile =
            serde_json::from_str(r#"{"id":"relay-a","name":"A","disableToolSearch":true}"#).unwrap();
        assert!(profile.disable_tool_search);
        let saved = serde_json::to_value(&profile).unwrap();
        assert_eq!(saved["disableToolSearch"], true);
        // 默认 false 不序列化。
        let default: RelayProfile = serde_json::from_str(r#"{"id":"relay-a","name":"A"}"#).unwrap();
        assert!(!default.disable_tool_search);
        assert!(serde_json::to_value(&default).unwrap()["disableToolSearch"].is_null());
    }

    /// 旧版按供应商勾选上下文条目的 `contextSelection` / `contextSelectionInitialized`
    /// 已被上下文条目自身的 `enabled` 开关取代。历史 settings.json 里仍会带着这两个键，
    /// 反序列化必须容忍它们，否则老用户一升级配置就读不出来。
    #[test]
    fn relay_profile_context_fields_deserialize_from_camel_case() {
        let profile: RelayProfile = serde_json::from_str(
            r#"{
                "id":"relay-a",
                "name":"供应商 A",
                "contextSelection":{
                    "mcpServers":["context7"],
                    "skills":["writer"],
                    "plugins":["local"]
                },
                "contextSelectionInitialized":true,
                "useCommonConfig":false,
                "contextWindow":"200000",
                "autoCompactLimit":"160000",
                "modelInsertMode":"patch",
                "modelList":"qwen3-coder\ndeepseek-coder"
            }"#,
        )
        .unwrap();

        assert!(!profile.use_common_config);
        assert_eq!(profile.context_window, "200000");
        assert_eq!(profile.auto_compact_limit, "160000");
        assert_eq!(profile.model_insert_mode, RelayModelInsertMode::Patch);
        assert_eq!(profile.model_list, "qwen3-coder\ndeepseek-coder");
    }

    #[test]
    fn relay_profile_derived_fields_are_read_but_not_serialized() {
        let profile: RelayProfile = serde_json::from_str(
            r#"{
                "id":"relay-a",
                "name":"供应商 A",
                "model":"gpt-5.4",
                "baseUrl":"https://relay.example/v1",
                "apiKey":"sk-test",
                "configContents":"model = \"gpt-5.4\"\n",
                "authContents":"{\"OPENAI_API_KEY\":\"sk-test\"}"
            }"#,
        )
        .unwrap();

        assert_eq!(profile.model, "gpt-5.4");
        assert_eq!(profile.base_url, "https://relay.example/v1");
        assert_eq!(profile.api_key, "sk-test");

        let saved = serde_json::to_value(&profile).unwrap();
        assert!(saved.get("model").is_none());
        assert!(saved.get("baseUrl").is_none());
        assert!(saved.get("apiKey").is_none());
        assert_eq!(saved["configContents"], "model = \"gpt-5.4\"\n");
        assert_eq!(saved["authContents"], "{\"OPENAI_API_KEY\":\"sk-test\"}");
    }

    #[test]
    fn chat_protocol_profile_roundtrip_migrates_upstream_base_url_out_of_config() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        let settings = BackendSettings {
            relay_profiles: vec![RelayProfile {
                id: "relay-chat".to_string(),
                name: "DeepSeek".to_string(),
                protocol: RelayProtocol::ChatCompletions,
                relay_mode: RelayMode::PureApi,
                config_contents: r#"model = "deepseek-chat"
codex_plus_chat_base_url = "https://api.deepseek.com"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "http://127.0.0.1:57321/v1"
"#
                .to_string(),
                auth_contents: r#"{"OPENAI_API_KEY":"sk-test"}"#.to_string(),
                ..RelayProfile::default()
            }],
            active_relay_id: "relay-chat".to_string(),
            ..BackendSettings::default()
        };

        store.save(&settings).unwrap();
        let loaded = store.load().unwrap();
        let active = loaded.active_relay_profile();

        assert_eq!(active.protocol, RelayProtocol::ChatCompletions);
        assert_eq!(active.base_url, "https://api.deepseek.com");
        assert_eq!(active.upstream_base_url, "https://api.deepseek.com");
        assert_eq!(active.api_key, "sk-test");
        assert!(!active.config_contents.contains("codex_plus_chat_base_url"));

        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap())
                .unwrap();
        let profile = &saved["relayProfiles"][0];
        assert!(profile.get("baseUrl").is_none());
        assert_eq!(profile["upstreamBaseUrl"], "https://api.deepseek.com");
        assert!(profile.get("apiKey").is_none());
        assert!(
            !profile["configContents"]
                .as_str()
                .unwrap()
                .contains("codex_plus_chat_base_url")
        );
    }

    #[test]
    fn official_profile_without_mix_does_not_persist_api_config() {
        let settings = BackendSettings {
            relay_profiles: vec![RelayProfile {
                id: "official".to_string(),
                name: "官方".to_string(),
                relay_mode: RelayMode::Official,
                official_mix_api_key: false,
                hide_official_usage_alert: false,
                model: "gpt-5.5".to_string(),
                base_url: "https://relay.example/v1".to_string(),
                api_key: "sk-test".to_string(),
                config_contents: r#"model = "gpt-5.5"
model_provider = "custom"

[model_providers.custom]
requires_openai_auth = true
"#
                .to_string(),
                auth_contents: r#"{"OPENAI_API_KEY":"sk-test"}"#.to_string(),
                ..RelayProfile::default()
            }],
            active_relay_id: "official".to_string(),
            ..BackendSettings::default()
        };

        let value = settings_to_object(&normalize_settings_config_sections(settings));
        let profile = &value["relayProfiles"][0];
        assert_eq!(profile["relayMode"], "official");
        assert_eq!(profile["officialMixApiKey"], false);
        assert_eq!(profile["configContents"], "");
        assert_eq!(profile["authContents"], "");
        assert!(profile.get("model").is_none());
        assert!(profile.get("baseUrl").is_none());
        assert!(profile.get("apiKey").is_none());
    }

    #[test]
    fn official_mix_profile_keeps_key_in_config_not_auth() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        let settings = BackendSettings {
            relay_profiles: vec![RelayProfile {
                id: "official-mix".to_string(),
                name: "官方混入".to_string(),
                relay_mode: RelayMode::Official,
                official_mix_api_key: true,
                hide_official_usage_alert: false,
                model: "gpt-5.5".to_string(),
                base_url: "https://relay.example/v1".to_string(),
                api_key: "sk-mix".to_string(),
                config_contents: r#"model = "gpt-5.5"
model_provider = "custom"

[model_providers.custom]
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-mix"
"#
                .to_string(),
                auth_contents: r#"{"OPENAI_API_KEY":"sk-mix","auth_mode":"chatgpt"}"#.to_string(),
                ..RelayProfile::default()
            }],
            active_relay_id: "official-mix".to_string(),
            ..BackendSettings::default()
        };

        store.save(&settings).unwrap();
        let loaded = store.load().unwrap();
        let profile = &loaded.relay_profiles[0];

        assert_eq!(profile.relay_mode, RelayMode::Official);
        assert!(profile.official_mix_api_key);
        assert_eq!(profile.api_key, "sk-mix");
        assert!(!profile.auth_contents.contains("OPENAI_API_KEY"));
        assert!(
            profile
                .config_contents
                .contains(r#"experimental_bearer_token = "sk-mix""#)
        );

        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(saved["relayProfiles"][0].get("apiKey").is_none());
        assert!(
            !saved["relayProfiles"][0]["authContents"]
                .as_str()
                .unwrap()
                .contains("OPENAI_API_KEY")
        );
        assert!(
            saved["relayProfiles"][0]["configContents"]
                .as_str()
                .unwrap()
                .contains(r#"experimental_bearer_token = "sk-mix""#)
        );
    }

    #[test]
    fn settings_update_preserves_official_mix_key_when_payload_loses_it() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        store
            .save(&BackendSettings {
                relay_profiles: vec![RelayProfile {
                    id: "official-mix".to_string(),
                    name: "官方混入".to_string(),
                    relay_mode: RelayMode::Official,
                    official_mix_api_key: true,
                    hide_official_usage_alert: false,
                    config_contents: r#"model_provider = "custom"

[model_providers.other]
base_url = "https://other.example/v1"
experimental_bearer_token = "sk-other"

[model_providers.custom]
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-existing"
"#
                    .to_string(),
                    ..RelayProfile::default()
                }],
                active_relay_id: "official-mix".to_string(),
                ..BackendSettings::default()
            })
            .unwrap();

        let updated = store
            .update(json!({
                "relayProfiles": [{
                    "id": "official-mix",
                    "name": "官方混入",
                    "relayMode": "official",
                    "officialMixApiKey": true,
                    "configContents": "model_provider = \"custom\"\n\n[model_providers.other]\nbase_url = \"https://other.example/v1\"\nexperimental_bearer_token = \"sk-other\"\n\n[model_providers.custom]\nbase_url = \"https://relay.example/v1\"\nexperimental_bearer_token = \"\"\n",
                    "authContents": ""
                }],
                "activeRelayId": "official-mix"
            }))
            .unwrap();

        let profile = &updated.relay_profiles[0];
        assert_eq!(profile.api_key, "sk-existing");
        assert!(!profile.config_contents.contains("sk-other"));
        assert!(profile.config_contents.contains(
            r#"[model_providers.custom]
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-existing""#
        ));
    }

    #[test]
    fn official_mix_update_uses_api_key_when_config_token_missing() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "relayProfiles": [{
                    "id": "official-mix",
                    "name": "官方混入",
                    "relayMode": "official",
                    "officialMixApiKey": true,
                    "baseUrl": "https://relay.example/v1",
                    "apiKey": "sk-new",
                    "configContents": "model_provider = \"custom\"\n\n[model_providers.custom]\nbase_url = \"https://relay.example/v1\"\n",
                    "authContents": ""
                }],
                "activeRelayId": "official-mix"
            }))
            .unwrap();

        let profile = &updated.relay_profiles[0];
        assert_eq!(profile.api_key, "sk-new");
        assert!(
            profile
                .config_contents
                .contains(r#"experimental_bearer_token = "sk-new""#)
        );
        assert!(!profile.auth_contents.contains("OPENAI_API_KEY"));
    }

    #[test]
    fn settings_update_preserves_manual_official_mix_config_token() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "relayProfiles": [{
                    "id": "official-mix",
                    "name": "官方混入",
                    "relayMode": "official",
                    "officialMixApiKey": true,
                    "configContents": "model_provider = \"custom\"\n\n[model_providers.custom]\nbase_url = \"https://relay.example/v1\"\nexperimental_bearer_token = \"22222222222222222222222222222222222\"\n",
                    "authContents": ""
                }],
                "activeRelayId": "official-mix"
            }))
            .unwrap();

        let profile = &updated.relay_profiles[0];
        assert_eq!(profile.relay_mode, RelayMode::Official);
        assert!(profile.official_mix_api_key);
        assert_eq!(profile.api_key, "22222222222222222222222222222222222");
        assert!(
            profile
                .config_contents
                .contains(r#"experimental_bearer_token = "22222222222222222222222222222222222""#)
        );
        assert!(!profile.auth_contents.contains("OPENAI_API_KEY"));
    }

    fn normalized_default_settings() -> BackendSettings {
        // Keep expected values independent of the production normalizer.
        let mut expected = BackendSettings::default();
        expected.tools.insert(ToolId::Codex, ToolConfig::default());
        expected
    }

    #[test]
    fn settings_store_load_missing_file_returns_default() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let mut expected = normalized_default_settings();
        expected.settings_revision = "missing".into();
        assert_eq!(store.load().unwrap(), expected);
    }

    /// 坏 JSON 不再静默退回默认设置：解析失败必须报错，避免拿默认值把磁盘上的
    /// 供应商列表覆盖掉。原文件内容必须原样保留。
    #[test]
    fn settings_store_load_bad_json_returns_error_and_keeps_file() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, "{bad json").unwrap();
        let store = SettingsStore::new(path.clone());

        let error = store
            .load()
            .expect_err("坏 JSON 必须报错，而不是退回默认值");
        assert!(
            error.to_string().contains("解析失败"),
            "错误信息应指出解析失败，实际是: {error}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{bad json");
        assert!(store.save(&BackendSettings::default()).is_err());
        assert!(store.update(json!({"providerSyncEnabled": false})).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{bad json");
    }

    #[test]
    fn settings_store_rejects_oversized_existing_file_without_overwriting() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let mut file = File::create(&path).unwrap();
        file.write_all(b"keep-original").unwrap();
        file.set_len(MAX_SETTINGS_FILE_BYTES as u64 + 1).unwrap();
        let store = SettingsStore::new(path.clone());

        for error in [
            store.load().unwrap_err(),
            store.save(&BackendSettings::default()).unwrap_err(),
            store
                .update(json!({"providerSyncEnabled": false}))
                .unwrap_err(),
            store.snapshot_raw_bytes().unwrap_err(),
            store
                .restore_raw_snapshot(Some(b"{}".as_slice()), "invalid")
                .unwrap_err(),
        ] {
            assert!(error.to_string().contains("16 MiB"));
        }
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            MAX_SETTINGS_FILE_BYTES as u64 + 1
        );
        let mut prefix = [0_u8; 13];
        File::open(&path).unwrap().read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"keep-original");
    }

    #[test]
    fn settings_store_serialized_size_limit_counts_json_escaping() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let original = r#"{"providerSyncEnabled":false,"customField":"keep"}"#;
        fs::write(&path, original).unwrap();
        let store = SettingsStore::new(path.clone());
        let mut settings = store.load().unwrap();
        settings.codex_app_image_overlay_path = "\\".repeat(MAX_SETTINGS_FILE_BYTES / 2);

        assert!(
            store
                .save(&settings)
                .unwrap_err()
                .to_string()
                .contains("16 MiB")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        let error = store
            .update(json!({
                "codexAppImageOverlayPath": settings.codex_app_image_overlay_path,
            }))
            .unwrap_err();
        assert!(error.to_string().contains("16 MiB"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn settings_store_reads_file_at_size_limit() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let mut bytes = b"{\"providerSyncEnabled\":false}".to_vec();
        bytes.resize(MAX_SETTINGS_FILE_BYTES, b' ');
        fs::write(&path, bytes).unwrap();
        assert!(
            !SettingsStore::new(path)
                .load()
                .unwrap()
                .provider_sync_enabled
        );
    }

    /// 回归：一次把 relayProfiles 传空的 update，不得清掉磁盘上已有的供应商配置。
    /// 这就是「供应商配置一个都不剩」那次故障的核心防护。
    #[test]
    fn settings_store_update_does_not_wipe_existing_relay_profiles() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            r#"{
  "relayProfiles": [
    {"id": "relay-a", "name": "A", "relayMode": "pureApi"},
    {"id": "relay-b", "name": "B", "relayMode": "pureApi"}
  ],
  "activeRelayId": "relay-a"
}"#,
        )
        .unwrap();
        let store = SettingsStore::new(path.clone());

        assert_eq!(store.load().unwrap().relay_profiles.len(), 2);

        let _ = store.update(json!({ "relayProfiles": [] }));

        let after = store.load().unwrap();
        assert_eq!(
            after.relay_profiles.len(),
            2,
            "传空 relayProfiles 不得覆盖磁盘上已有的供应商配置"
        );
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("relay-a"), "原条目不得被清空: {raw}");
        assert!(raw.contains("relay-b"), "原条目不得被清空: {raw}");
    }

    /// 回归：数组里混入一条反序列化失败的条目时，好条目必须保留，
    /// 而不是像旧实现那样整个列表退化成空。
    #[test]
    fn settings_store_update_keeps_good_profiles_when_one_entry_is_broken() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, r#"{"relayProfiles":[]}"#).unwrap();
        let store = SettingsStore::new(path.clone());

        let _ = store.update(json!({
            "relayProfiles": [
                {"id": "relay-a", "name": "A", "relayMode": "pureApi"},
                {"id": 12345, "name": "broken"}
            ]
        }));

        let after = store.load().unwrap();
        assert_eq!(
            after.relay_profiles.len(),
            1,
            "坏条目应被跳过，好条目必须保留"
        );
        assert_eq!(after.relay_profiles[0].id, "relay-a");
    }

    /// 回归：一次把 relayProfiles 退化为「仅默认 profile」的 save，不得覆盖磁盘上
    /// 多条供应商配置。这就是「20 条变 1 条」那次故障的核心防护。
    #[test]
    fn settings_store_save_does_not_collapse_to_default_single_profile() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            r#"{
  "relayProfiles": [
    {"id": "relay-a", "name": "A", "relayMode": "pureApi"},
    {"id": "relay-b", "name": "B", "relayMode": "pureApi"},
    {"id": "relay-c", "name": "C", "relayMode": "pureApi"}
  ]
}"#,
        )
        .unwrap();
        let store = SettingsStore::new(path.clone());

        let collapsed = BackendSettings {
            relay_profiles: vec![RelayProfile::default()],
            ..store.load().unwrap()
        };
        let error = store
            .save(&collapsed)
            .expect_err("退化为默认单条必须被拒绝");
        assert!(
            error.to_string().contains("退化为仅剩默认"),
            "实际错误: {error}"
        );

        let after = store.load().unwrap();
        assert_eq!(after.relay_profiles.len(), 3, "原 3 条不得被覆盖");
        assert_eq!(after.relay_profiles[0].id, "relay-a");
    }

    #[test]
    fn settings_store_save_load_roundtrip_uses_custom_path() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("nested").join("settings.json"));
        let settings = BackendSettings {
            provider_sync_enabled: true,
            codex_extra_args: vec!["--force_high_performance_gpu".to_string()],
            ccs_db_path: dir.join("cc-switch.db").to_string_lossy().to_string(),
            ..BackendSettings::default()
        };

        store.save(&settings).unwrap();

        let mut expected = settings;
        expected.settings_revision = store.revision().unwrap();
        expected.tools.insert(ToolId::Codex, ToolConfig::default());
        assert_eq!(store.load().unwrap(), expected);
    }

    #[test]
    fn settings_store_model_routes_restore_target_credentials() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        let profile = |id: &str, base_url: &str, api_key: &str| RelayProfile {
            id: id.to_string(),
            name: id.to_string(),
            relay_mode: RelayMode::PureApi,
            upstream_base_url: base_url.to_string(),
            config_contents: format!(
                "model_provider = \"custom\"\n\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nbase_url = \"{base_url}\"\n"
            ),
            auth_contents: format!(r#"{{"OPENAI_API_KEY":"{api_key}"}}"#),
            ..RelayProfile::default()
        };
        let mut source = profile("source", "https://source.example/v1", "sk-source");
        source.model_routes = vec![RelayModelRoute {
            model: "gpt-5.6-luna".to_string(),
            target_relay_id: "target".to_string(),
            target_model: String::new(),
        }];
        let settings = BackendSettings {
            active_relay_id: "source".to_string(),
            relay_profiles: vec![
                source,
                profile("target", "https://target.example/v1", "sk-target"),
            ],
            ..BackendSettings::default()
        };

        store.save(&settings).unwrap();
        let loaded = store.load().unwrap();

        assert!(loaded.active_relay_uses_protocol_proxy());
        assert_eq!(
            loaded.relay_profiles[0].base_url,
            "https://source.example/v1"
        );
        assert_eq!(
            loaded.relay_profiles[1].base_url,
            "https://target.example/v1"
        );
        assert_eq!(loaded.relay_profiles[1].api_key, "sk-target");
        assert_eq!(
            loaded.relay_profiles[0].model_routes[0].target_relay_id,
            "target"
        );
    }

    #[test]
    fn settings_store_persists_and_normalizes_stepwise_protocol_and_generation_mode() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "codexAppStepwiseProtocol": "responses",
                "codexAppStepwiseGenerationMode": " manual "
            }))
            .unwrap();
        assert_eq!(updated.codex_app_stepwise_protocol, "responses");
        assert_eq!(
            store.load().unwrap().codex_app_stepwise_protocol,
            "responses"
        );
        assert_eq!(updated.codex_app_stepwise_generation_mode, "manual");
        assert_eq!(
            store.load().unwrap().codex_app_stepwise_generation_mode,
            "manual"
        );

        let invalid = store
            .update(json!({
                "codexAppStepwiseProtocol": "not-a-protocol",
                "codexAppStepwiseGenerationMode": "not-a-mode"
            }))
            .unwrap();
        assert_eq!(invalid.codex_app_stepwise_protocol, "chat_completions");
        assert_eq!(invalid.codex_app_stepwise_generation_mode, "auto");
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(store.path).unwrap()).unwrap();
        assert_eq!(saved["codexAppStepwiseProtocol"], "chat_completions");
        assert_eq!(saved["codexAppStepwiseGenerationMode"], "auto");
    }

    #[test]
    fn settings_store_save_load_roundtrip_preserves_aggregate_relay_settings() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        let settings = BackendSettings {
            relay_profiles: vec![
                RelayProfile {
                    id: "relay-a".to_string(),
                    name: "中转 A".to_string(),
                    ..RelayProfile::default()
                },
                RelayProfile {
                    id: "relay-b".to_string(),
                    name: "中转 B".to_string(),
                    ..RelayProfile::default()
                },
                RelayProfile {
                    id: "agg".to_string(),
                    name: "聚合".to_string(),
                    relay_mode: RelayMode::Aggregate,
                    ..RelayProfile::default()
                },
            ],
            active_relay_id: "agg".to_string(),
            aggregate_relay_profiles: vec![AggregateRelayProfile {
                id: "agg".to_string(),
                name: "聚合".to_string(),
                session_provider: RelaySessionProvider::Openai,
                model_aggregation_enabled: true,
                sync_default_member_login: false,
                auto_review_relay_id: String::new(),
                memory_relay_id: String::new(),
                memory_extract_model: String::new(),
                memory_consolidation_model: String::new(),
                title_relay_id: String::new(),
                title_model: String::new(),
                strategy: AggregateRelayStrategy::WeightedRoundRobin,
                members: vec![
                    AggregateRelayMember {
                        relay_id: "relay-a".to_string(),
                        weight: 1,
                    },
                    AggregateRelayMember {
                        relay_id: "relay-b".to_string(),
                        weight: 3,
                    },
                ],
                routes: Vec::new(),
                default_relay_id: String::new(),
            }],
            active_aggregate_relay_id: "agg".to_string(),
            ..BackendSettings::default()
        };

        store.save(&settings).unwrap();

        let loaded = store.load().unwrap();
        let mut expected = normalize_settings_config_sections(settings);
        expected.settings_revision = store.revision().unwrap();
        let active_aggregate = loaded.active_aggregate_relay_profile().unwrap();
        assert_eq!(loaded, expected);
        assert_eq!(
            active_aggregate.strategy,
            AggregateRelayStrategy::WeightedRoundRobin
        );
        assert_eq!(active_aggregate.members[1].relay_id, "relay-b");
        assert_eq!(active_aggregate.members[1].weight, 3);
        assert_eq!(
            active_aggregate.session_provider,
            RelaySessionProvider::Openai
        );
        assert!(active_aggregate.model_aggregation_enabled);
        assert_eq!(
            loaded.active_relay_session_provider(),
            RelaySessionProvider::Openai
        );
        assert!(loaded.active_relay_uses_protocol_proxy());
    }

    #[test]
    fn active_relay_session_provider_reads_standard_profile_config() {
        let mut settings = BackendSettings {
            relay_profiles: vec![RelayProfile {
                config_contents: "model_provider = \"openai\"\n".to_string(),
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        };

        assert_eq!(
            settings.active_relay_session_provider(),
            RelaySessionProvider::Openai
        );

        settings.relay_profiles[0].config_contents = "model_provider = \"custom\"\n".to_string();
        assert_eq!(
            settings.active_relay_session_provider(),
            RelaySessionProvider::Custom
        );
    }

    #[test]
    fn saving_provider_sync_selection_keeps_concurrent_settings_and_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = SettingsStore::new(path.clone());
        std::fs::write(&path, br#"{"providerSyncEnabled":false,"providerSyncSavedProviders":["other"," other "],"future":{"version":4}}"#).unwrap();
        store.save_provider_sync_selection(" new ").unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["providerSyncLastSelectedProvider"], "new");
        assert_eq!(saved["providerSyncSavedProviders"], serde_json::json!(["new", "other"]));
        assert_eq!(saved["providerSyncEnabled"], false);
        assert_eq!(saved["future"]["version"], 4);
        let invalid = br#"{"providerSyncSavedProviders":false}"#;
        std::fs::write(&path, invalid).unwrap();
        assert!(store.save_provider_sync_selection("third").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), invalid);
    }

    #[test]
    fn settings_store_update_persists_manager_agent_focus() {
        // #2902：记号存进设置文件，只认已知的三个值（沿用旧的使用模式取值）。
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        store.save(&BackendSettings::default()).unwrap();
        assert_eq!(store.load().unwrap().manager_agent_focus, "");

        let updated = store.update(json!({ "managerAgentFocus": "enhance" })).unwrap();
        assert_eq!(updated.manager_agent_focus, "enhance");
        assert_eq!(store.load().unwrap().manager_agent_focus, "enhance");

        let ignored = store.update(json!({ "managerAgentFocus": "bogus" })).unwrap();
        assert_eq!(ignored.manager_agent_focus, "enhance", "未知值不覆盖");
    }

    #[test]
    fn settings_store_update_persists_hidden_sidebar_agents() {
        // #3356：隐藏的侧栏 Agent 存进 settings.json，过滤未知值并去重，且不能把所有 Agent 全隐藏。
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        store.save(&BackendSettings::default()).unwrap();
        assert!(store.load().unwrap().hidden_sidebar_agents.is_empty());

        let updated = store
            .update(json!({
                "hiddenSidebarAgents": ["claude", "claude-desktop", "claude", "unknown"]
            }))
            .unwrap();
        assert_eq!(
            updated.hidden_sidebar_agents,
            vec!["claude".to_string(), "claude-desktop".to_string()]
        );
        assert_eq!(
            store.load().unwrap().hidden_sidebar_agents,
            vec!["claude".to_string(), "claude-desktop".to_string()]
        );

        // 传入全部三个时至少保留 codex 可见。
        let guarded = store
            .update(json!({
                "hiddenSidebarAgents": ["codex", "claude", "claude-desktop"]
            }))
            .unwrap();
        assert_eq!(
            guarded.hidden_sidebar_agents,
            vec!["claude".to_string(), "claude-desktop".to_string()]
        );
    }

    #[test]
    fn settings_store_update_persists_offline_personal_chat_flag() {
        let store = SettingsStore::new(temp_dir().join("settings.json"));
        let old: BackendSettings =
            serde_json::from_value(json!({ "enhancementsEnabled": true })).unwrap();
        assert!(!old.codex_app_offline_personal_chat);
        store.save(&old).unwrap();
        for enabled in [true, false] {
            store.update(json!({ "codexAppOfflinePersonalChat": enabled })).unwrap();
            assert_eq!(store.load().unwrap().codex_app_offline_personal_chat, enabled);
        }
    }

    #[test]
    fn settings_store_update_persists_offline_auto_review_flag() {
        // #2817：默认关；不在合并白名单里时，管理器 / Codex 里的开关永远存不下来。
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        store.save(&BackendSettings::default()).unwrap();
        assert!(!store.load().unwrap().codex_app_offline_auto_review);

        let updated = store.update(json!({ "codexAppOfflineAutoReview": true })).unwrap();

        assert!(updated.codex_app_offline_auto_review);
        assert!(store.load().unwrap().codex_app_offline_auto_review);
        let parsed: BackendSettings =
            serde_json::from_value(json!({ "enhancementsEnabled": true })).unwrap();
        assert!(!parsed.codex_app_offline_auto_review, "旧设置文件没有这个键时按关处理");
    }

    #[test]
    fn settings_store_update_persists_disable_work_view_flag() {
        // 前端开关已上线，后端白名单漏掉这个键时开关永远不生效（#2632）。
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        store.save(&BackendSettings::default()).unwrap();
        assert!(!store.load().unwrap().codex_app_disable_work_view);

        let updated = store.update(json!({ "codexAppDisableWorkView": true })).unwrap();

        assert!(updated.codex_app_disable_work_view);
        assert!(store.load().unwrap().codex_app_disable_work_view);
    }

    #[test]
    fn settings_store_update_only_mutates_present_known_fields() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        let initial = BackendSettings {
            provider_sync_enabled: false,
            ..BackendSettings::default()
        };
        store.save(&initial).unwrap();

        let updated = store
            .update(json!({
            "providerSyncEnabled": true,
            "codexAppPath": "C:\\Portable\\Codex\\Codex.exe",
            "enhancementsEnabled": false,
            "codexAppSessionDelete": false,
            "codexAppSideChatSave": true,
            "codexAppConversationView": true,
            "codexAppThreadIdBadge": true,
            "codexAppNativeFastUnlock": true,
            "codexAppPetRealMouseLook": true,
            "codexGoalsEnabled": true,
            "relayBaseUrl": "https://relay.example.test/v1",
            "relayApiKey": "sk-relay",
            "codexExtraArgs": ["--force_high_performance_gpu", "", "  ", " --enable-gpu "],
            "unknownKey": "ignored"
            }))
            .unwrap();

        assert!(updated.provider_sync_enabled);
        assert_eq!(updated.codex_app_path, r"C:\Portable\Codex\Codex.exe");
        assert!(!updated.enhancements_enabled);
        assert!(!updated.codex_app_session_delete);
        assert!(updated.codex_app_side_chat_save);
        assert!(updated.codex_app_conversation_view);
        assert!(updated.codex_app_thread_id_badge);
        assert!(updated.codex_app_native_fast_unlock);
        assert!(updated.codex_app_pet_real_mouse_look);
        assert!(updated.codex_goals_enabled);
        assert_eq!(updated.relay_base_url, "https://relay.example.test/v1");
        assert_eq!(updated.relay_api_key, "sk-relay");
        assert_eq!(
            updated.codex_extra_args,
            vec![
                "--force_high_performance_gpu".to_string(),
                "--enable-gpu".to_string(),
            ]
        );
        assert_eq!(store.load().unwrap(), updated);
    }

    #[test]
    fn settings_store_update_persists_image_overlay_settings() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "codexAppImageOverlayEnabled": true,
                "codexAppImageOverlayPath": "C:\\Users\\me\\Pictures\\overlay.png",
                "codexAppImageOverlayOpacity": 42,
                "codexAppImageOverlayFitMode": "fill"
            }))
            .unwrap();

        assert!(updated.codex_app_image_overlay_enabled);
        assert_eq!(
            updated.codex_app_image_overlay_path,
            r"C:\Users\me\Pictures\overlay.png"
        );
        assert_eq!(updated.codex_app_image_overlay_opacity, 42);
        assert_eq!(updated.codex_app_image_overlay_fit_mode, "fill");
        assert_eq!(store.load().unwrap(), updated);
    }

    #[test]
    fn settings_store_defaults_invalid_image_overlay_fit_mode_to_fit() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "codexAppImageOverlayFitMode": "unknown"
            }))
            .unwrap();

        assert_eq!(updated.codex_app_image_overlay_fit_mode, "fit");
    }

    #[test]
    fn settings_store_update_persists_dream_skin_settings() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "codexAppDreamSkinEnabled": true,
                "codexAppDreamSkinTheme": "miku",
                "codexAppDreamSkinImagePath": " C:\\Users\\me\\Pictures\\dream.webp "
            }))
            .unwrap();

        assert!(updated.codex_app_dream_skin_enabled);
        assert_eq!(updated.codex_app_dream_skin_theme, "miku");
        assert_eq!(
            updated.codex_app_dream_skin_image_path,
            r"C:\Users\me\Pictures\dream.webp"
        );
        assert_eq!(store.load().unwrap(), updated);
    }

    #[test]
    fn settings_store_defaults_invalid_dream_skin_theme_to_pink() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "codexAppDreamSkinTheme": "unknown"
            }))
            .unwrap();

        assert_eq!(updated.codex_app_dream_skin_theme, "pink");
    }

    #[test]
    fn legacy_market_theme_ids_resolve_to_layout_presets() {
        assert_eq!(
            resolve_dream_skin_style_preset("preset-cyber-neon", "dream-original"),
            "cyber-neon"
        );
        assert_eq!(
            resolve_dream_skin_style_preset("codex-snow-skin", ""),
            "codex-snow"
        );
        assert_eq!(
            resolve_dream_skin_style_preset("custom-theme", "dream-original"),
            "dream-original"
        );
    }

    #[test]
    fn service_credentials_follow_the_confirmed_endpoint_across_patch_and_full_save() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path().join("settings.json"));
        let old = "https://first.example.test/v1";
        let new = "https://second.example.test/v1";
        store.update(json!({
            "dictation": { "baseUrl": old, "apiKey": "fixture-voice", "apiKeyEnv": "VOICE_FIXTURE" },
            "codexAppStepwiseBaseUrl": old,
            "codexAppStepwiseApiKey": "fixture-suggestions",
            "codexAppStepwiseApiKeyEnv": "SUGGESTIONS_FIXTURE"
        })).unwrap();
        let same = store
            .update(json!({
                "dictation": { "baseUrl": format!("{old}/"), "model": "another" },
                "codexAppStepwiseBaseUrl": format!(" {old}/ ")
            }))
            .unwrap();
        assert!(!same.dictation.api_key.is_empty());
        assert_eq!(same.dictation.api_key_env, "VOICE_FIXTURE");
        assert!(!same.codex_app_stepwise_api_key.is_empty());
        assert_eq!(same.codex_app_stepwise_api_key_env, "SUGGESTIONS_FIXTURE");
        let preview = crate::stepwise::settings_with_payload(
            same,
            &json!({ "settings": { "codexAppStepwiseBaseUrl": new } }),
        );
        assert!(preview.codex_app_stepwise_api_key.is_empty());
        assert!(preview.codex_app_stepwise_api_key_env.is_empty());

        store
            .update(json!({ "dictation": { "baseUrl": new, "provider": "api" } }))
            .unwrap();
        store
            .update(json!({ "codexAppStepwiseBaseUrl": new }))
            .unwrap();
        let reloaded = store.load().unwrap();
        assert!(reloaded.dictation.api_key.is_empty());
        assert!(reloaded.dictation.api_key_env.is_empty());
        assert!(reloaded.codex_app_stepwise_api_key.is_empty());
        assert!(reloaded.codex_app_stepwise_api_key_env.is_empty());
        let raw = store.load_raw_object().unwrap();
        assert_eq!(raw["dictation"]["apiKeyEnv"], "");
        assert_eq!(raw["codexAppStepwiseApiKeyEnv"], "");
        assert!(
            store
                .update(json!({
                    "dictation": { "expectedBaseUrl": old, "apiKey": "stale" }
                }))
                .is_err()
        );
        assert!(
            store
                .update(json!({
                    "codexAppStepwiseExpectedBaseUrl": old, "codexAppStepwiseApiKeyEnv": "STALE"
                }))
                .is_err()
        );
        let mut rebound = store
            .update(json!({
                "dictation": { "expectedBaseUrl": new, "apiKey": "new-voice" },
                "codexAppStepwiseExpectedBaseUrl": new,
                "codexAppStepwiseApiKeyEnv": "NEW_SUGGESTIONS"
            }))
            .unwrap();
        assert!(!rebound.dictation.api_key.is_empty());
        assert_eq!(rebound.codex_app_stepwise_api_key_env, "NEW_SUGGESTIONS");
        rebound.dictation.provider = DictationProvider::SenseVoice;
        rebound.codex_app_stepwise_base_url = old.into();
        store.save(&rebound).unwrap();
        let saved = store.load().unwrap();
        assert!(saved.dictation.api_key.is_empty());
        assert!(saved.codex_app_stepwise_api_key_env.is_empty());
    }

    #[test]
    fn settings_store_update_persists_stepwise_settings() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "codexAppStepwiseEnabled": true,
                "codexAppStepwiseGenerationMode": "manual",
                "codexAppAnswerOutlineEnabled": false,
                "codexAppStepwiseDirectSend": true,
                "codexAppStepwiseBaseUrl": "https://api.example.test/v1/",
                "codexAppStepwiseApiKey": " sk-stepwise ",
                "codexAppStepwiseApiKeyEnv": "",
                "codexAppStepwiseModel": " stepwise-mini ",
                "codexAppStepwiseMaxItems": 12,
                "codexAppStepwiseMaxInputChars": 25000,
                "codexAppStepwiseMaxOutputTokens": 50,
                "codexAppStepwiseTimeoutMs": 70000
            }))
            .unwrap();

        assert!(updated.codex_app_stepwise_enabled);
        assert_eq!(updated.codex_app_stepwise_generation_mode, "manual");
        assert!(!updated.codex_app_answer_outline_enabled);
        assert!(updated.codex_app_stepwise_direct_send);
        assert_eq!(
            updated.codex_app_stepwise_base_url,
            "https://api.example.test/v1"
        );
        assert_eq!(updated.codex_app_stepwise_api_key, "sk-stepwise");
        assert!(updated.codex_app_stepwise_api_key_env.is_empty());
        assert_eq!(updated.codex_app_stepwise_model, "stepwise-mini");
        assert_eq!(updated.codex_app_stepwise_max_items, 6);
        assert_eq!(updated.codex_app_stepwise_max_input_chars, 24000);
        assert_eq!(updated.codex_app_stepwise_max_output_tokens, 100);
        assert_eq!(updated.codex_app_stepwise_timeout_ms, 60000);
        assert_eq!(store.load().unwrap(), updated);
    }

    #[test]
    fn settings_store_update_persists_weixin_connect_settings() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        assert!(!store.load().unwrap().weixin_connect_allow_outbound_attachments);

        let updated = store
            .update(json!({
                "weixinConnectEnabled": true,
                "weixinConnectBaseUrl": "https://ilink.example.test/",
                "weixinConnectToken": " token ",
                "weixinConnectAccountId": " bot-1 ",
                "weixinConnectAllowFrom": " user@im.wechat ",
                "weixinConnectAllowOutboundAttachments": true,
                "weixinConnectRouteTag": " route ",
                "weixinConnectWorkDir": " /workspace ",
                "weixinConnectModel": " gpt-test ",
                "weixinConnectReasoningEffort": " high ",
                "weixinConnectProjectId": " project-1 ",
                "weixinConnectSandbox": "workspace-write",
                "weixinConnectCodexPath": " /usr/local/bin/codex "
            }))
            .unwrap();

        assert!(updated.weixin_connect_enabled);
        assert!(updated.weixin_connect_allow_outbound_attachments);
        assert_eq!(
            updated.weixin_connect_base_url,
            "https://ilink.example.test"
        );
        assert_eq!(updated.weixin_connect_token, "token");
        assert_eq!(updated.weixin_connect_account_id, "bot-1");
        assert_eq!(updated.weixin_connect_allow_from, "user@im.wechat");
        assert_eq!(updated.weixin_connect_route_tag, "route");
        assert_eq!(updated.weixin_connect_work_dir, "/workspace");
        assert_eq!(updated.weixin_connect_model, "gpt-test");
        assert_eq!(updated.weixin_connect_reasoning_effort, "high");
        assert_eq!(updated.weixin_connect_project_id, "project-1");
        assert_eq!(updated.weixin_connect_sandbox, "workspace-write");
        assert_eq!(updated.weixin_connect_codex_path, "/usr/local/bin/codex");
        assert_eq!(store.load().unwrap(), updated);
        let disabled = store.update(json!({ "weixinConnectAllowOutboundAttachments": false })).unwrap();
        assert!(!disabled.weixin_connect_allow_outbound_attachments);
        assert!(!store.load().unwrap().weixin_connect_allow_outbound_attachments);
    }

    #[test]
    fn settings_store_weixin_connect_options_preserve_values_until_explicitly_cleared() {
        let legacy: BackendSettings = serde_json::from_str("{}").unwrap();
        assert!(legacy.weixin_connect_reasoning_effort.is_empty());
        assert!(legacy.weixin_connect_project_id.is_empty());

        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        let mut settings = BackendSettings::default();
        // 目录可随供应商和项目变化；保留失效值交给 UI 提示，不能静默重置。
        settings.weixin_connect_reasoning_effort = " future-effort ".to_string();
        settings.weixin_connect_project_id = " deleted-project ".to_string();
        store.save(&settings).unwrap();
        let saved = store.load().unwrap();
        assert_eq!(saved.weixin_connect_reasoning_effort, "future-effort");
        assert_eq!(saved.weixin_connect_project_id, "deleted-project");

        let updated = store.update(json!({"weixinConnectModel": "new-model"})).unwrap();
        assert_eq!(updated.weixin_connect_reasoning_effort, "future-effort");
        assert_eq!(updated.weixin_connect_project_id, "deleted-project");
        let updated = store
            .update(json!({
                "weixinConnectReasoningEffort": null,
                "weixinConnectProjectId": 42
            }))
            .unwrap();
        assert_eq!(updated.weixin_connect_reasoning_effort, "future-effort");
        assert_eq!(updated.weixin_connect_project_id, "deleted-project");

        let cleared = store
            .update(json!({
                "weixinConnectReasoningEffort": " ",
                "weixinConnectProjectId": ""
            }))
            .unwrap();
        assert!(cleared.weixin_connect_reasoning_effort.is_empty());
        assert!(cleared.weixin_connect_project_id.is_empty());
        assert_eq!(store.load().unwrap(), cleared);
    }

    /// #2028 存量迁移：系统保护目录（WindowsApps）里的 CLI 无法被第三方进程执行，
    /// 旧版点「使用桌面版内置 CLI」写入过这类路径；归一化时置空，
    /// 让连接启动时自动选用桌面版维护的标准 CLI。
    #[test]
    fn windows_store_codex_path_is_cleared_for_auto_resolution() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "weixinConnectCodexPath":
                    r"C:\Program Files\WindowsApps\OpenAI.Codex_26.915.4065.0_x64__2p2nqsd0c76g0\app\resources\codex.exe"
            }))
            .unwrap();

        assert_eq!(updated.weixin_connect_codex_path, "");
        assert_eq!(store.load().unwrap().weixin_connect_codex_path, "");
    }

    #[test]
    fn legacy_launch_mode_is_ignored_without_changing_provider_modes() {
        for value in [
            json!("relay"),
            json!("patch"),
            json!("obsolete"),
            json!(true),
        ] {
            let mut old = serde_json::to_value(BackendSettings::default()).unwrap();
            old["launchMode"] = value;
            old["relayProfiles"][0]["relayMode"] = json!("pureApi");
            let loaded: BackendSettings = serde_json::from_value(old).unwrap();
            assert!(loaded.enhancements_enabled);
            assert_eq!(loaded.relay_profiles[0].relay_mode, RelayMode::PureApi);
            assert!(
                serde_json::to_value(loaded)
                    .unwrap()
                    .get("launchMode")
                    .is_none()
            );
        }
    }

    #[test]
    fn settings_update_cleans_legacy_launch_mode_and_preserves_provider_and_voice_configuration() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let store = SettingsStore::new(path.clone());
        let mut old = serde_json::to_value(BackendSettings::default()).unwrap();
        old["launchMode"] = json!("relay");
        old["relayProfiles"][0]["relayMode"] = json!("pureApi");
        old["dictation"]["enabled"] = json!(true);
        old["dictation"]["apiKey"] = json!("fake-asr-private-key");
        old["preservedUnknownSetting"] = json!("keep");
        std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.relay_profiles[0].relay_mode, RelayMode::PureApi);
        assert!(
            serde_json::to_value(&loaded)
                .unwrap()
                .get("launchMode")
                .is_none()
        );
        let updated = store
            .update(json!({"launchMode": "relay", "enhancementsEnabled": false}))
            .unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(saved.get("launchMode").is_none());
        assert_eq!(saved["preservedUnknownSetting"], "keep");
        assert_eq!(updated.relay_profiles[0].relay_mode, RelayMode::PureApi);
        assert!(updated.dictation.enabled);
        assert_eq!(updated.dictation.api_key, "fake-asr-private-key");
        assert!(!updated.enhancements_enabled);
        store.save(&updated).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(saved.get("launchMode").is_none());
    }

    #[test]
    fn settings_update_persists_dictation_provider_and_migrates_legacy_sensevoice_marker() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let store = SettingsStore::new(path.clone());
        let mut legacy = serde_json::to_value(BackendSettings::default()).unwrap();
        legacy["dictation"]["enabled"] = json!(true);
        legacy["dictation"]["baseUrl"] = json!("local://sensevoice");
        legacy["dictation"]["model"] = json!("SenseVoiceSmall (INT8)");
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded.dictation.provider, DictationProvider::SenseVoice);

        let updated = store
            .update(json!({
                "dictation": {
                    "provider": "sensevoice",
                    "baseUrl": "local://sensevoice",
                    "enabled": true
                }
            }))
            .unwrap();
        assert_eq!(updated.dictation.provider, DictationProvider::SenseVoice);
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["dictation"]["provider"], "sensevoice");
    }

    #[test]
    fn settings_store_update_persists_relay_profiles_and_active_profile() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "relayProfiles": [
                    {
                        "id": "relay-a",
                        "name": "中转 A",
                        "baseUrl": "https://relay-a.example/v1",
                        "apiKey": "sk-a"
                    },
                    {
                        "id": "relay-b",
                        "name": "中转 B",
                        "baseUrl": "https://relay-b.example/v1",
                        "apiKey": "sk-b"
                    }
                ],
                "activeRelayId": "relay-b",
                "relayTestModel": "claude-sonnet-4"
            }))
            .unwrap();

        let active = updated.active_relay_profile();
        assert_eq!(updated.relay_profiles.len(), 2);
        assert_eq!(active.id, "relay-b");
        assert_eq!(active.name, "中转 B");
        assert_eq!(updated.relay_test_model, "claude-sonnet-4");

        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(saved["relayProfiles"][1].get("baseUrl").is_none());
        assert!(saved["relayProfiles"][1].get("apiKey").is_none());
    }

    #[test]
    fn settings_store_update_does_not_persist_relay_profile_derived_fields() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "relayProfiles": [
                    {
                        "id": "relay-a",
                        "name": "供应商 A",
                        "model": "gpt-5.4",
                        "baseUrl": "https://relay.example/v1",
                        "apiKey": "sk-a",
                        "configContents": "model = \"gpt-5.4\"\n",
                        "authContents": "{\"OPENAI_API_KEY\":\"sk-a\"}"
                    }
                ],
                "activeRelayId": "relay-a"
            }))
            .unwrap();

        assert_eq!(updated.relay_profiles[0].id, "relay-a");
        assert_eq!(updated.relay_profiles[0].name, "供应商 A");

        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap())
                .unwrap();
        let saved_profile = &saved["relayProfiles"][0];
        assert!(saved_profile.get("model").is_none());
        assert!(saved_profile.get("baseUrl").is_none());
        assert!(saved_profile.get("apiKey").is_none());
        assert_eq!(saved_profile["configContents"], "model = \"gpt-5.4\"\n");
        assert_eq!(
            saved_profile["authContents"],
            "{\"OPENAI_API_KEY\":\"sk-a\"}"
        );
    }

    #[test]
    fn common_template_only_moves_actual_context_tables_and_round_trips_multiline_examples() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let store = SettingsStore::new(path.clone());
        let template = r#"developer_instructions = """
[mcp_servers.sample]
command = "example"
[features]
goals = false
"""
matrix = [
  [1, 2],
  [3, 4]
]
[mcp_servers.sample]
command = "real"
[features]
goals = true
"#;
        store.update(json!({"relayCommonConfigContents":template})).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let common = saved["relayCommonConfigContents"].as_str().unwrap();
        let context = saved["relayContextConfigContents"].as_str().unwrap();
        let parsed: toml::Value = toml::from_str(common).unwrap();
        assert!(parsed.get("mcp_servers").is_none());
        assert_eq!(parsed["features"]["goals"].as_bool(), Some(true));
        assert!(parsed["developer_instructions"].as_str().unwrap().contains("goals = false"));
        let joined: toml::Value = toml::from_str(&format!("{common}\n{context}")).unwrap();
        assert_eq!(joined, toml::from_str::<toml::Value>(template).unwrap());
        assert_eq!(store.load().unwrap().relay_common_config_contents, common);
    }

    #[test]
    fn settings_store_update_moves_context_tables_out_of_common_config() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "relayCommonConfigContents": "[mcp_servers.context7]\ncommand = \"npx\"\n"
            }))
            .unwrap();

        assert!(updated.relay_common_config_contents.is_empty());
        assert_eq!(
            updated.relay_context_config_contents,
            "[mcp_servers.context7]\ncommand = \"npx\"\n"
        );
        assert_eq!(store.load().unwrap(), updated);
    }

    #[test]
    fn network_proxy_settings_round_trip_and_validate() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "networkProxyMode": "custom",
                "networkProxyUrl": " socks5h://127.0.0.1:1080/ ",
                "networkProxyNoProxy": " localhost, .internal.example, LOCALHOST, 10.0.0.0/8 "
            }))
            .unwrap();
        assert_eq!(updated.network_proxy_mode, NetworkProxyMode::Custom);
        assert_eq!(updated.network_proxy_url, "socks5h://127.0.0.1:1080");
        assert_eq!(
            updated.network_proxy_no_proxy,
            "localhost,.internal.example,10.0.0.0/8"
        );
        let saved: Value =
            serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(saved["networkProxyMode"], "custom");
        assert_eq!(saved["networkProxyUrl"], "socks5h://127.0.0.1:1080");
        assert_eq!(
            saved["networkProxyNoProxy"],
            "localhost,.internal.example,10.0.0.0/8"
        );

        for url in [
            "",
            "ftp://127.0.0.1:21",
            "http://127.0.0.1:7890/path",
            "http://127.0.0.1:7890?query=1",
            "http://127.0.0.1:7890#fragment",
        ] {
            assert!(
                store
                    .update(json!({"networkProxyMode": "custom", "networkProxyUrl": url}))
                    .is_err(),
                "{url}"
            );
        }
        for no_proxy in [
            "localhost internal",
            "localhost,,bad entry",
            &"a".repeat(513),
        ] {
            assert!(
                store
                    .update(json!({"networkProxyMode": "system", "networkProxyNoProxy": no_proxy}))
                    .is_err(),
                "{no_proxy}"
            );
        }
        assert_eq!(
            store.load().unwrap().network_proxy_url,
            "socks5h://127.0.0.1:1080"
        );
    }

    #[test]
    fn network_proxy_defaults_to_system_for_legacy_settings() {
        let legacy: BackendSettings = serde_json::from_value(json!({})).unwrap();
        assert_eq!(legacy.network_proxy_mode, NetworkProxyMode::System);
        assert!(legacy.network_proxy_url.is_empty());
        assert!(legacy.network_proxy_no_proxy.is_empty());
    }

    #[test]
    fn settings_store_update_extracts_context_config_from_common_config() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "relayCommonConfigContents": "model_reasoning_effort = \"high\"\n\n[mcp_servers.context7]\ncommand = \"npx\"\n\n[plugins.\"superpowers@openai-curated\"]\nenabled = true\n"
            }))
            .unwrap();

        assert_eq!(
            updated.relay_common_config_contents,
            "model_reasoning_effort = \"high\"\n"
        );
        assert!(
            updated
                .relay_context_config_contents
                .contains("[mcp_servers.context7]")
        );
        assert!(
            updated
                .relay_context_config_contents
                .contains("[plugins.\"superpowers@openai-curated\"]")
        );
        assert_eq!(store.load().unwrap(), updated);
    }

    #[test]
    fn settings_store_update_persists_aggregate_relay_profiles_and_active_id() {
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));

        let updated = store
            .update(json!({
                "relayProfiles": [
                    { "id": "relay-a", "name": "中转 A" },
                    { "id": "relay-b", "name": "中转 B" },
                    { "id": "agg", "name": "聚合", "relayMode": "aggregate" }
                ],
                "activeRelayId": "agg",
                "aggregateRelayProfiles": [
                    {
                        "id": "agg",
                        "name": "聚合",
                        "modelAggregationEnabled": true,
                        "strategy": "weightedRoundRobin",
                        "members": [
                            { "relayId": "relay-a", "weight": 1 },
                            { "relayId": "relay-b", "weight": 4 }
                        ]
                    }
                ],
                "activeAggregateRelayId": "agg"
            }))
            .unwrap();

        let active_aggregate = updated.active_aggregate_relay_profile().unwrap();
        assert_eq!(updated.active_relay_id, "agg");
        assert_eq!(updated.active_aggregate_relay_id, "agg");
        assert_eq!(
            active_aggregate.strategy,
            AggregateRelayStrategy::WeightedRoundRobin
        );
        assert!(active_aggregate.model_aggregation_enabled);
        assert_eq!(active_aggregate.members.len(), 2);
        assert_eq!(active_aggregate.members[1].relay_id, "relay-b");
        assert_eq!(active_aggregate.members[1].weight, 4);
        assert!(updated.active_relay_uses_protocol_proxy());
    }

    #[test]
    fn active_relay_profile_uses_legacy_single_relay_when_profiles_are_default() {
        let settings = BackendSettings {
            relay_base_url: "https://legacy.example/v1".to_string(),
            relay_api_key: "sk-legacy".to_string(),
            ..BackendSettings::default()
        };

        let active = settings.active_relay_profile();

        assert_eq!(active.id, "default");
        assert_eq!(active.name, "默认中转");
        assert_eq!(active.base_url, "https://legacy.example/v1");
        assert_eq!(active.api_key, "sk-legacy");
        assert_eq!(active.relay_mode, RelayMode::MixedApi);
        assert!(active.official_mix_api_key);
    }

    #[test]
    fn settings_store_update_preserves_existing_unknown_fields() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let store = SettingsStore::new(path.clone());
        std::fs::write(
            &path,
            r#"{"providerSyncEnabled":false,"customField":{"nested":true}}"#,
        )
        .unwrap();

        let updated = store
            .update(json!({
                "providerSyncEnabled": true
            }))
            .unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();

        assert!(updated.provider_sync_enabled);
        assert_eq!(saved["providerSyncEnabled"], json!(true));
        assert_eq!(saved["codexExtraArgs"], Value::Null);
        assert_eq!(saved["customField"], json!({"nested": true}));
    }

    #[test]
    fn settings_store_update_removes_obsolete_setting_fields() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let store = SettingsStore::new(path.clone());
        std::fs::write(
            &path,
            r#"{"providerSyncEnabled":false,"codexAppPluginAutoExpand":true,"computerUseGuardEnabled":true,"customField":1}"#,
        )
        .unwrap();

        store
            .update(json!({
                "providerSyncEnabled": true
            }))
            .unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();

        assert!(saved.get("codexAppPluginAutoExpand").is_none());
        assert!(saved.get("computerUseGuardEnabled").is_none());
        assert_eq!(saved["customField"], json!(1));
    }

    #[test]
    fn codex_launch_proxy_validates_full_and_partial_saves() {
        let path = temp_dir().join("settings.json");
        let store = SettingsStore::new(path.clone());
        let mut settings = store.load().unwrap();
        assert!(settings.codex_launch_proxy.is_empty());
        assert!(!settings.codex_browser_proxy_enabled);
        store.update(json!({"codexBrowserProxyEnabled": true})).unwrap();
        settings = store.load().unwrap();
        assert!(settings.codex_browser_proxy_enabled);
        settings.codex_launch_proxy = " https://proxy.example:443/ ".into();
        store.save(&settings).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["codexLaunchProxy"], "https://proxy.example:443");
        assert_eq!(saved["codexBrowserProxyEnabled"], true);
        for invalid in [
            "http://user:pass@proxy.example:80", "http://host:80/path", "http://host:80?key=x",
            "http://host:0", "http://host:65536", "http://host", "http://:80", "http://host:80;direct://",
            "http://host:80\n--flag", "file://host:80",
        ] {
            settings.codex_launch_proxy = invalid.into();
            assert!(store.validate_save(&settings).is_err());
            assert!(store.update(json!({"codexLaunchProxy": invalid})).is_err());
        }
        assert_eq!(store.load().unwrap().codex_launch_proxy, "https://proxy.example:443");
        store.update(json!({"codexLaunchProxy": "http://[::1]:8080"})).unwrap();
        assert_eq!(store.load().unwrap().codex_launch_proxy, "http://[::1]:8080");
        store.update(json!({"codexLaunchProxy": ""})).unwrap();
        assert!(store.load().unwrap().codex_launch_proxy.is_empty());
    }

    #[test]
    fn settings_store_update_persists_codex_extra_args_and_preserves_unknown_fields() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let store = SettingsStore::new(path.clone());
        std::fs::write(
            &path,
            r#"{"providerSyncEnabled":false,"customField":{"nested":true}}"#,
        )
        .unwrap();

        let updated = store
            .update(json!({
                "codexExtraArgs": ["--force_high_performance_gpu", "--enable-features=UseOzonePlatform"]
            }))
            .unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();

        assert_eq!(
            updated.codex_extra_args,
            vec![
                "--force_high_performance_gpu".to_string(),
                "--enable-features=UseOzonePlatform".to_string(),
            ]
        );
        assert_eq!(
            saved["codexExtraArgs"],
            json!([
                "--force_high_performance_gpu",
                "--enable-features=UseOzonePlatform"
            ])
        );
        assert_eq!(saved["customField"], json!({"nested": true}));
    }

    #[test]
    fn settings_store_update_with_non_object_payload_does_not_write_file() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let store = SettingsStore::new(path.clone());
        let original = r#"{"providerSyncEnabled":false,"customField":"keep me"}"#;
        std::fs::write(&path, original).unwrap();

        let updated = store.update(json!(null)).unwrap();

        assert!(!updated.provider_sync_enabled);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn relay_profile_standard_openai_protocol_defaults_off_for_legacy_profiles() {
        // 旧 profile 没有该字段：反序列化后默认关闭。
        let mut enabled = RelayProfile::default();
        enabled.standard_openai_protocol = true;
        let mut legacy = serde_json::to_value(&enabled).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("standardOpenaiProtocol");
        let profile: RelayProfile = serde_json::from_value(legacy).unwrap();
        assert!(!profile.standard_openai_protocol);
    }

    #[test]
    fn raw_settings_snapshot_restores_original_bytes_and_rejects_invalid_input() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let original = b"{\n \"providerSyncEnabled\":false,\"unknownFutureField\":{\"x\":1}}\n";
        fs::write(&path, original).unwrap();
        let store = SettingsStore::new(path.clone());
        let snapshot = store.snapshot_raw_bytes().unwrap();
        fs::write(&path, b"{\"providerSyncEnabled\":true}").unwrap();
        store.restore_raw_snapshot(snapshot.as_deref(), &store.revision().unwrap()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), original);
        for invalid in [b"{broken".as_slice(), b"[]".as_slice()] {
            assert!(store.restore_raw_snapshot(Some(invalid), &store.revision().unwrap()).is_err());
            assert_eq!(fs::read(&path).unwrap(), original);
        }
        let oversized = vec![b' '; MAX_SETTINGS_FILE_BYTES + 1];
        assert!(store.restore_raw_snapshot(Some(&oversized), &store.revision().unwrap()).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn raw_settings_snapshot_restores_a_previously_absent_file() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let store = SettingsStore::new(path.clone());
        assert!(store.snapshot_raw_bytes().unwrap().is_none());
        store.save(&BackendSettings::default()).unwrap();
        store.restore_raw_snapshot(None, &store.revision().unwrap()).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn relay_profile_standard_openai_protocol_round_trip_keeps_existing_providers() {
        // 关闭时导出不写该字段，round-trip 不改变既有 provider。
        let value = serde_json::to_value(RelayProfile::default()).unwrap();
        assert!(value.get("standardOpenaiProtocol").is_none());

        let mut enabled = RelayProfile::default();
        enabled.standard_openai_protocol = true;
        let value = serde_json::to_value(&enabled).unwrap();
        assert_eq!(value["standardOpenaiProtocol"], json!(true));
        let round_tripped: RelayProfile = serde_json::from_value(value).unwrap();
        assert!(round_tripped.standard_openai_protocol);
    }

    #[test]
    fn web_search_history_compat_is_default_off_and_round_trips_per_provider() {
        let legacy = serde_json::to_value(RelayProfile::default()).unwrap();
        assert!(legacy.get("webSearchHistoryCompat").is_none());
        let disabled: RelayProfile = serde_json::from_value(legacy).unwrap();
        assert!(!disabled.web_search_history_compat_enabled());
        let enabled = RelayProfile {
            relay_mode: RelayMode::PureApi,
            web_search_history_compat: true,
            ..RelayProfile::default()
        };
        let value = serde_json::to_value(&enabled).unwrap();
        assert_eq!(value["webSearchHistoryCompat"], json!(true));
        let restored: RelayProfile = serde_json::from_value(value).unwrap();
        assert!(restored.web_search_history_compat_enabled());
        let mut settings = BackendSettings {
            active_relay_id: "off".to_string(),
            relay_profiles: vec![
                RelayProfile { id: "off".to_string(), ..RelayProfile::default() },
                RelayProfile { id: "on".to_string(), ..enabled },
            ],
            ..BackendSettings::default()
        };
        assert!(!settings.active_relay_transport_uses_protocol_proxy());
        settings.active_relay_id = "on".to_string();
        assert!(settings.active_relay_transport_uses_protocol_proxy());
        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        store.save(&settings).unwrap();
        settings = store.load().unwrap();
        assert!(settings.relay_profiles[1].web_search_history_compat);
        settings.relay_profiles[0].web_search_history_compat = true;
        settings.relay_profiles[1].web_search_history_compat = false;
        store.save(&settings).unwrap();
        let loaded = store.load().unwrap();
        assert!(loaded.relay_profiles[0].web_search_history_compat);
        assert!(!loaded.relay_profiles[1].web_search_history_compat);
    }

    #[test]
    fn web_search_history_compat_does_not_enable_official_or_chat_paths() {
        for (mode, protocol, mixed, expected) in [
            (RelayMode::Official, RelayProtocol::Responses, false, false),
            (RelayMode::Official, RelayProtocol::Responses, true, true),
            (RelayMode::Aggregate, RelayProtocol::Responses, false, false),
            (RelayMode::PureApi, RelayProtocol::ChatCompletions, false, false),
            (RelayMode::PureApi, RelayProtocol::Responses, false, true),
        ] {
            let profile = RelayProfile {
                relay_mode: mode,
                protocol,
                official_mix_api_key: mixed,
                web_search_history_compat: true,
                ..RelayProfile::default()
            };
            assert_eq!(profile.web_search_history_compat_enabled(), expected);
        }
    }
    #[test]
    fn compression_modes_roundtrip_and_honor_provider_switches() {
        use super::ImageCompression;
        for mode in [serde_json::json!(false), serde_json::json!(true), serde_json::json!("history")] {
            let mut relay = super::RelayProfile::default();
            relay.protocol = super::RelayProtocol::Responses;
            relay.image_compress = serde_json::from_value(mode.clone()).unwrap();
            assert_eq!(serde_json::to_value(relay.image_compress).unwrap(), mode);
            for transport in [super::RelayMode::Official, super::RelayMode::PureApi] {
                relay.relay_mode = transport;
                assert_eq!(relay.compresses_large_images(), mode != false);
                relay.zstd_request_compression = false;
                assert!(!relay.compresses_zstd_request_body());
                relay.zstd_request_compression = true;
                assert!(relay.compresses_zstd_request_body());
                relay.official_mix_api_key = false;
                assert_eq!(relay.compression_requires_proxy(), transport != super::RelayMode::Official);
                relay.official_mix_api_key = true;
                assert!(relay.compression_requires_proxy());
            }
            relay.relay_mode = super::RelayMode::Aggregate;
            assert!(!relay.compresses_large_images());
            assert!(!relay.compresses_zstd_request_body());
        }
        assert_eq!(super::RelayProfile::default().image_compress, ImageCompression::Standard(false));
    }

    #[test]
    fn pure_api_image_generation_is_default_off_and_only_for_pure_api() {
        let legacy = serde_json::to_value(RelayProfile::default()).unwrap();
        assert!(legacy.get("pureApiImageGeneration").is_none());
        let enabled = RelayProfile {
            relay_mode: RelayMode::PureApi,
            pure_api_image_generation: true,
            ..RelayProfile::default()
        };
        let value = serde_json::to_value(&enabled).unwrap();
        assert_eq!(value["pureApiImageGeneration"], json!(true));
        let restored: RelayProfile = serde_json::from_value(value).unwrap();
        assert!(restored.enables_pure_api_image_generation());
        let settings = BackendSettings {
            active_relay_id: "on".to_string(),
            relay_profiles: vec![RelayProfile { id: "on".to_string(), ..enabled }],
            ..BackendSettings::default()
        };
        assert!(settings.active_relay_transport_uses_protocol_proxy());
        for mode in [RelayMode::Official, RelayMode::Aggregate] {
            let profile = RelayProfile {
                relay_mode: mode,
                official_mix_api_key: true,
                pure_api_image_generation: true,
                ..RelayProfile::default()
            };
            assert!(!profile.enables_pure_api_image_generation());
        }
    }

    /// 「移除 Responses 图片 detail 字段」只在代理里执行，打开后必须改走本地代理，
    /// 否则直连 Responses 上游时开关形同虚设（界面文案也写明会改走代理）。
    #[test]
    fn strip_responses_image_detail_routes_through_protocol_proxy() {
        let enabled = RelayProfile {
            id: "on".to_string(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::Responses,
            base_url: "https://responses.example.test/v1".to_string(),
            strip_responses_image_detail: true,
            ..RelayProfile::default()
        };
        let settings = BackendSettings {
            active_relay_id: "on".to_string(),
            relay_profiles: vec![enabled.clone()],
            ..BackendSettings::default()
        };
        assert!(settings.active_relay_transport_uses_protocol_proxy());
        let off = BackendSettings {
            active_relay_id: "on".to_string(),
            relay_profiles: vec![RelayProfile { strip_responses_image_detail: false, ..enabled }],
            ..BackendSettings::default()
        };
        assert!(!off.active_relay_transport_uses_protocol_proxy());
    }

    /// 「不发送 output.encrypted_content」也只在代理里执行：开启后必须改走本地代理，
    /// 关闭后立即恢复直连，并确认配置按 camelCase 往返。
    #[test]
    fn strip_responses_output_encrypted_content_routes_through_protocol_proxy() {
        let enabled = RelayProfile {
            id: "on".to_string(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::Responses,
            base_url: "https://responses.example.test/v1".to_string(),
            strip_responses_output_encrypted_content: true,
            ..RelayProfile::default()
        };
        assert!(enabled.strips_responses_output_encrypted_content());
        let value = serde_json::to_value(&enabled).unwrap();
        assert_eq!(value["stripResponsesOutputEncryptedContent"], true);
        let restored: RelayProfile = serde_json::from_value(value).unwrap();
        assert!(restored.strips_responses_output_encrypted_content());

        let settings = BackendSettings {
            active_relay_id: "on".to_string(),
            relay_profiles: vec![enabled.clone()],
            ..BackendSettings::default()
        };
        assert!(settings.active_relay_transport_uses_protocol_proxy());
        let off = BackendSettings {
            active_relay_id: "on".to_string(),
            relay_profiles: vec![RelayProfile {
                strip_responses_output_encrypted_content: false,
                ..enabled
            }],
            ..BackendSettings::default()
        };
        assert!(!off.active_relay_transport_uses_protocol_proxy());

        let default = serde_json::to_value(RelayProfile::default()).unwrap();
        assert!(
            default
                .get("stripResponsesOutputEncryptedContent")
                .is_none()
        );

        let dir = temp_dir();
        let store = SettingsStore::new(dir.join("settings.json"));
        let mut persisted = settings.clone();
        store.save(&persisted).unwrap();
        persisted = store.load().unwrap();
        assert!(persisted.relay_profiles[0].strip_responses_output_encrypted_content);
        persisted.relay_profiles[0].strip_responses_output_encrypted_content = false;
        store.save(&persisted).unwrap();
        assert!(!store.load().unwrap().relay_profiles[0].strip_responses_output_encrypted_content);
    }

    #[test]
    fn strip_image_generation_tool_is_default_off_and_only_for_api_responses() {
        let legacy = serde_json::to_value(RelayProfile::default()).unwrap();
        assert!(legacy.get("stripImageGenerationTool").is_none());
        let enabled = RelayProfile {
            relay_mode: RelayMode::PureApi,
            strip_image_generation_tool: true,
            ..RelayProfile::default()
        };
        let value = serde_json::to_value(&enabled).unwrap();
        assert_eq!(value["stripImageGenerationTool"], json!(true));
        let restored: RelayProfile = serde_json::from_value(value).unwrap();
        assert!(restored.strips_image_generation_tool());
        let settings = BackendSettings {
            active_relay_id: "on".to_string(),
            relay_profiles: vec![RelayProfile { id: "on".to_string(), ..enabled }],
            ..BackendSettings::default()
        };
        assert!(settings.active_relay_transport_uses_protocol_proxy());
        for (mode, protocol, mixed, expected) in [
            (RelayMode::Official, RelayProtocol::Responses, false, false),
            (RelayMode::Official, RelayProtocol::Responses, true, true),
            (RelayMode::Aggregate, RelayProtocol::Responses, false, false),
            (RelayMode::PureApi, RelayProtocol::ChatCompletions, false, false),
            (RelayMode::PureApi, RelayProtocol::Responses, false, true),
        ] {
            let profile = RelayProfile {
                relay_mode: mode,
                protocol,
                official_mix_api_key: mixed,
                strip_image_generation_tool: true,
                ..RelayProfile::default()
            };
            assert_eq!(profile.strips_image_generation_tool(), expected);
        }
    }

    // 自动接管的两个设置字段必须走既有 settings.json 链路持久化：
    // 守护线程在另一个线程里读同一个文件，写不进就等于开关无效。
    #[test]
    fn auto_takeover_settings_round_trip_through_settings_file() {
        let temp = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(temp.path().join("settings.json"));

        let initial = BackendSettings::default();
        assert!(!initial.codex_app_auto_takeover);
        assert_eq!(
            initial.codex_app_auto_takeover_when_active,
            default_auto_takeover_when_active()
        );
        assert_eq!(initial.codex_app_auto_takeover_when_active, "defer");
        store.save(&initial).unwrap();

        let updated = store
            .update(json!({
                "codexAppAutoTakeover": true,
                "codexAppAutoTakeoverWhenActive": "immediate"
            }))
            .unwrap();
        assert!(updated.codex_app_auto_takeover);
        assert_eq!(updated.codex_app_auto_takeover_when_active, "immediate");

        // 重新读盘：字段名必须与前端/守护线程约定的一致（camelCase）。
        let reloaded = store.load().unwrap();
        assert!(reloaded.codex_app_auto_takeover);
        assert_eq!(reloaded.codex_app_auto_takeover_when_active, "immediate");
    }

    // Claude 的自动接管开关：默认关闭，老配置缺键按关闭，经 update 能写进同一份 settings.json。
    #[test]
    fn claude_auto_takeover_setting_is_off_by_default_and_round_trips() {
        let temp = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(temp.path().join("settings.json"));
        assert!(!BackendSettings::default().claude_app_auto_takeover);
        store.save(&BackendSettings::default()).unwrap();
        let mut raw: Value = serde_json::from_slice(&std::fs::read(temp.path().join("settings.json")).unwrap()).unwrap();
        raw.as_object_mut().unwrap().remove("claudeAppAutoTakeover");
        let legacy: BackendSettings = serde_json::from_value(raw).unwrap();
        assert!(!legacy.claude_app_auto_takeover, "缺键时必须按关闭处理");

        let updated = store.update(json!({ "claudeAppAutoTakeover": true })).unwrap();
        assert!(updated.claude_app_auto_takeover);
        assert!(store.load().unwrap().claude_app_auto_takeover);
        // 不影响 Codex 的开关。
        assert!(!store.load().unwrap().codex_app_auto_takeover);
    }

    #[test]
    fn turn_rewind_is_opt_in_and_round_trips_through_settings_file() {
        let temp = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(temp.path().join("settings.json"));
        assert!(!BackendSettings::default().codex_app_turn_rewind);
        store.save(&BackendSettings::default()).unwrap();
        let updated = store.update(json!({ "codexAppTurnRewind": true })).unwrap();
        assert!(updated.codex_app_turn_rewind);
        assert!(store.load().unwrap().codex_app_turn_rewind);
        store.update(json!({ "codexAppTurnRewind": false })).unwrap();
        assert!(!store.load().unwrap().codex_app_turn_rewind);
    }

    #[test]
    fn session_delete_skip_confirm_is_opt_in_and_round_trips_through_settings_file() {
        // #48：快速删除默认关闭；旧设置文件没有这个字段时也按关闭读取。
        let temp = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(temp.path().join("settings.json"));
        assert!(!BackendSettings::default().codex_app_session_delete_skip_confirm);
        store.save(&BackendSettings::default()).unwrap();
        let updated = store
            .update(json!({ "codexAppSessionDeleteSkipConfirm": true }))
            .unwrap();
        assert!(updated.codex_app_session_delete_skip_confirm);
        assert!(store.load().unwrap().codex_app_session_delete_skip_confirm);
        store
            .update(json!({ "codexAppSessionDeleteSkipConfirm": false }))
            .unwrap();
        assert!(!store.load().unwrap().codex_app_session_delete_skip_confirm);
    }

    #[test]
    fn save_unrelated_setting_preserves_untouched_legacy_gateway_snapshot_with_hydrated_skip_serializing_fields() {
        // #3930：磁盘上残留未激活的旧网关快照时，前端回传设置了 skip_serializing 字段的同一份快照，
        // 修改无关设置（如 activeTool）不能被整份拒绝；真正篡改旧快照的持久字段仍必须拦截。
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let store = SettingsStore::new(path.clone());
        let legacy_config = "model_provider = \"custom\"\n[model_providers.custom]\nname = \"custom\"\nbase_url = \"http://127.0.0.1:57321/gw/codex/v1\"\nwire_api = \"responses\"\n";
        let raw = json!({
            "activeTool": "claude",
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
        std::fs::write(&path, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();

        let mut loaded = store.load().unwrap();
        assert_eq!(loaded.active_tool, crate::tools::ToolId::Claude);
        // 模拟前端 normalizeSettings / normalizeRelayProfile 回填 skip_serializing 派生字段。
        let legacy = loaded
            .relay_profiles
            .iter_mut()
            .find(|item| item.id == "relay-legacy-gw")
            .unwrap();
        legacy.base_url = "http://127.0.0.1:57321/gw/codex/v1".to_string();
        legacy.api_key = "cpx_stale_token".to_string();
        legacy.model = "gpt-5.4".to_string();
        loaded.active_tool = crate::tools::ToolId::Codex;

        store
            .save(&loaded)
            .expect("修改无关设置时应保留未改动持久字段的旧网关快照");
        let reloaded = store.load().unwrap();
        assert_eq!(reloaded.active_tool, crate::tools::ToolId::Codex);
        assert!(reloaded
            .relay_profiles
            .iter()
            .any(|item| item.id == "relay-legacy-gw"));

        // 若调用方真正修改了旧无效快照的持久字段且仍未修复成合法直连配置，仍应拒绝保存。
        let mut mutated = reloaded.clone();
        mutated
            .relay_profiles
            .iter_mut()
            .find(|item| item.id == "relay-legacy-gw")
            .unwrap()
            .name = "改名但仍无效".to_string();
        assert!(
            store.save(&mutated).is_err(),
            "真正改动了旧无效快照的持久字段时仍应拒绝保存"
        );
    }

}
