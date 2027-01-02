//! 网关模式的持久状态：`<状态目录>/gateway.json`。
//!
//! 共享供应商、路由组都只存在这里，不写 `settings.json` 里 Codex / Claude / Grok 各自的供应商。
//! 例外是 Codex 的直连供应商：能共享的默认就在共享供应商里，这里只存一条引用记录，连接资料读取时
//! 从 `settings.json` 现取（见 [`crate::gateway::codex_link`]）。从 Claude / Grok 等「导入」仍是复制一份，
//! 之后两边互不影响。文件里有上游 Key 和本地 token，新建时只给本人读写。

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::Context;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::settings::RelayProfile;
use crate::tools::ToolId;

pub(super) const STORE_FILE: &str = "gateway.json";
/// 3：`auto_models` 默认改为开启；4：`restore_on_exit` 默认改为关闭（见 [`read_store`] 里的迁移）。
const STORE_VERSION: u32 = 4;
/// 客户端 token 前缀；日志里看到它就知道是网关签发的本地凭据，不是上游 Key。
pub const CLIENT_TOKEN_PREFIX: &str = "cpx-gw-";

/// 路由组当作模型名时的前缀：`group/<组 id>`。
pub const GROUP_MODEL_PREFIX: &str = "group/";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SubscriptionLimitAction {
    Stop,
    NextPermitted,
    ApiFallback,
}

impl Default for SubscriptionLimitAction {
    fn default() -> Self {
        Self::Stop
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SubscriptionUnknownUsage {
    Block,
    Allow,
}

impl Default for SubscriptionUnknownUsage {
    fn default() -> Self {
        Self::Allow
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_used_percent_limit: Option<u8>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub window_used_percent_limits: BTreeMap<String, u8>,
    /// 为 codex-auto-review 保留的官方订阅额度百分比。普通请求在此比例前停止，自动审批仍按原上限运行。
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub auto_review_reserve_percent: u8,
    #[serde(default)]
    pub on_limit: SubscriptionLimitAction,
    #[serde(default)]
    pub unknown_usage: SubscriptionUnknownUsage,
    #[serde(default = "default_subscription_max_age_seconds")]
    pub max_age_seconds: u64,
}

fn default_subscription_max_age_seconds() -> u64 {
    600
}

impl Default for SubscriptionPolicy {
    fn default() -> Self {
        Self {
            default_used_percent_limit: None,
            window_used_percent_limits: BTreeMap::new(),
            auto_review_reserve_percent: 0,
            on_limit: SubscriptionLimitAction::Stop,
            unknown_usage: SubscriptionUnknownUsage::Allow,
            max_age_seconds: default_subscription_max_age_seconds(),
        }
    }
}

impl SubscriptionPolicy {
    pub fn normalized(mut self) -> Self {
        self.default_used_percent_limit = self
            .default_used_percent_limit
            .filter(|value| *value <= 100);
        self.window_used_percent_limits
            .retain(|_, value| *value <= 100);
        self.auto_review_reserve_percent = self.auto_review_reserve_percent.min(10);
        if self.max_age_seconds == 0 {
            self.max_age_seconds = default_subscription_max_age_seconds();
        }
        self
    }
}

/// 网关共享供应商里的一个供应商。上游配置复用 [`RelayProfile`] 的结构（协议、地址、多 Key 等），
/// 但只存在网关里；`relay.id` 同时是它的短名，`<id>/<模型>` 可以指定只发给它。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayProxyProfile {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub no_proxy: String,
}

/// 不经过网关共享供应商池的 Codex++ 出站能力所使用的代理接线。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayOutboundProxyPolicy {
    /// 空串沿用原设置，`direct` 显式直连，其它值为代理档案 id。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub profile_id: String,
}

/// 插件 Git 下载时如何附带 GitHub 登录信息。直连和代理只影响 Git 传输，
/// `gh token` 只作用于本次子进程，不落盘原文。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PluginGitTokenMode {
    /// 保留旧行为：仅私有仓库尝试 `gh auth token`。
    #[default]
    PrivateOnly,
    /// 任何仓库都尝试 `gh auth token`；找不到时仍允许匿名 Git。
    Always,
    /// 从不附带 `gh token`，便于诊断 403 是否来自令牌。
    Never,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayOutboundProxySettings {
    #[serde(default)]
    pub dream_skin_community: GatewayOutboundProxyPolicy,
    #[serde(default)]
    pub plugin_git: GatewayOutboundProxyPolicy,
    #[serde(default)]
    pub plugin_git_token: PluginGitTokenMode,
}

impl GatewayOutboundProxySettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayProvider {
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// 来源：内置预设的 key，或 `codex:<id>` / `claude:<id>` / `grok:<id>`，界面用来判断「已添加」。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// 每百万 token 的价格，填了才在「用量」里估算费用。按模型的价格见 `model_prices`，
    /// 这里是没单独填价的模型用的默认价（旧版只有这一组）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<ProviderPrice>,
    /// 按模型的价格：键是上游模型名（不带供应商前缀）。同一家不同模型价格往往差好几倍。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_prices: BTreeMap<String, ProviderPrice>,
    /// 按模型的上下文窗口（token）：键是上游模型名（不带供应商前缀）。写进 Agent 的模型资料，
    /// 路由时请求比窗口还长的成员排到最后。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_windows: BTreeMap<String, u64>,
    /// 没单独写窗口的模型用的窗口；都不填就交给模型自带的资料。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// 按模型的最大输出 tokens：键是上游模型名（不带供应商前缀）。
    /// 写进 Agent 模型目录，并在请求转发到上游时生效；不填时沿用原有默认行为。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_max_output_tokens: BTreeMap<String, u64>,
    /// 没单独写最大输出的模型用的最大输出 tokens；都不填时沿用原有默认行为。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// 自动压缩阈值（#3100）：窗口的百分比，与窗口并列按模型填。都不填时不写压缩上限，
    /// Codex 按自己的默认压缩，行为与没有这项设置时完全一样；旧文件读进来是空的。
    #[serde(default, skip_serializing_if = "ProviderAutoCompact::is_empty")]
    pub auto_compact: ProviderAutoCompact,
    /// 这个供应商单独走的 HTTP 代理；空串表示不单独走代理（沿用系统代理）。
    /// 与直连模式的「供应商独立代理」互不相干。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub proxy: String,
    /// 命名代理档案 id；空串表示未由档案接管，保留上面的旧独立 `proxy` 或原系统行为。
    /// 特值 `direct` 表示明确直连。运行时生效值写入 `relay.gateway_proxy`。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub proxy_profile_id: String,
    /// 主动限速（#1130 / #2726）：每个 Key 每分钟最多发出的请求数，按滑动 60 秒计。
    /// 不填（None）表示不限，行为和没有这项设置时完全一样；旧文件读进来也是 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_rpm: Option<u32>,
    /// 主动限速：每个 Key 同时进行中的最多请求数（流式响应读完才算结束）。不填表示不限。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_concurrency: Option<u32>,
    /// 上次检查上游时，上游有、列表里没有的模型（界面提示「有新模型」，保存模型列表后清掉）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream_new: Vec<String>,
    /// 上次检查上游时，列表里有、上游已经没有的模型。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream_gone: Vec<String>,
    /// 上次检查上游模型的时间（毫秒），0 表示没检查过。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub models_checked_at_ms: u64,
    /// new-api 中转站的访问令牌与用户 ID（#2793）：只用来查账户余额，留空不查。
    /// 和 Key 一样只存在 gateway.json，界面只拿到打码后的样子。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newapi_access: Option<crate::relay_billing::NewApiAccess>,
    /// 官方订阅窗口的硬上限；未配置时沿用接入即可使用的行为。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_policy: Option<SubscriptionPolicy>,
    /// 上次「从上游同步上下文窗口 / 思考等级」写进去的值（#2807）。
    /// 现值和这里一样说明是同步来的，下次同步默认可覆盖；不一样就是用户手动改过的，默认不覆盖。
    #[serde(default, skip_serializing_if = "UpstreamMetaRecord::is_empty")]
    pub upstream_meta: UpstreamMetaRecord,
    /// 上游 `/models` 声明的思考档位（键是小写、去掉 `[1M]` 后缀的模型名），后台检查上游模型时更新。
    /// 只是缓存，不是用户设置：生成 Codex 模型目录时，这家模型资料里没写档位的模型优先用它，
    /// 再没有才借内置模板。None 表示还没拉过（启动后的检查会补拉）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_reasoning: Option<BTreeMap<String, SyncedReasoning>>,
    /// 引用的 Codex 直连供应商 id：有值时这一项不是复制品，地址、协议、Key、模型列表、模型资料、窗口
    /// 每次读取时从 settings.json 现取、不写进 gateway.json，见 [`crate::gateway::codex_link`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_codex_relay: Option<String>,
    /// 从哪个 Agent 的页面添加的（目前只记 `claude`）；空串时按来源推断，见 [`crate::gateway::codex_link::owner_of`]。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
    /// 这家的多个 Key / 多个账号怎么轮着用，以及每个凭据单独的设置。没设时沿用全局的 Key 策略。
    #[serde(default, skip_serializing_if = "ProviderCredentials::is_empty")]
    pub credentials: ProviderCredentials,
    pub relay: RelayProfile,
    /// 不认识的字段（更新版本写的）原样保留，保存时写回，回滚后再升级不丢数据。
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn is_zero_u8(value: &u8) -> bool {
    *value == 0
}

/// 一家供应商里的多个凭据（多个 Key，或多个登录账号）之间怎么分请求。
/// 不管哪种，同一个对话都固定在一个凭据上，它答不了（限流、额度用完、失效）才换下一个。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CredentialRotation {
    /// 依次：新对话总从排在前面的可用凭据开始。
    #[default]
    InOrder,
    /// 轮换：新对话轮流分给各个凭据。
    Rotate,
    /// 按权重：新对话按权重比例分给各个凭据。
    Weighted,
    /// 额度优先：新对话给剩余额度最多的凭据。
    Usage,
    /// 用完再换：一直用排在前面的，用完才换下一个；前面的恢复后对话也回到前面。
    Drain,
}

impl CredentialRotation {
    /// 没按供应商设时，由全局的 Key 策略推出。
    pub fn from_key_mode(mode: KeyRotationMode) -> Self {
        match mode {
            KeyRotationMode::Sticky => Self::InOrder,
            KeyRotationMode::RoundRobin => Self::Rotate,
        }
    }
}

/// 单个凭据（一个 Key 或一个账号）的设置，键是凭据 id（见 `key_pool::KeyRef::key_id`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialSettings {
    /// 停用：不再分请求给它，凭据本身保留。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    /// 「按权重」时的权重；不填当 1。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<u32>,
    /// 只给这些上游模型用；空表示不限。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// 账号额度用到这个百分比就先不再用它（任一额度窗口到了就算）；不填表示用到上游拒绝为止。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent_limit: Option<u8>,
}

impl CredentialSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// 这个凭据给不给 `upstream_model` 用（忽略大小写）。模型未知（空）时不限制。
    pub fn allows_model(&self, upstream_model: &str) -> bool {
        let model = upstream_model.trim();
        self.models.is_empty()
            || model.is_empty()
            || self
                .models
                .iter()
                .any(|allowed| allowed.trim().eq_ignore_ascii_case(model))
    }
}

/// 见 [`GatewayProvider::credentials`]。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCredentials {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation: Option<CredentialRotation>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, CredentialSettings>,
    /// 用户拖出来的先后（凭据 id）：排在前面的先用。没列到的照原来的顺序排在后面；空表示没调过。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<String>,
}

impl ProviderCredentials {
    pub fn is_empty(&self) -> bool {
        self.rotation.is_none() && self.settings.is_empty() && self.order.is_empty()
    }

    /// 按用户调过的先后排：列在 `order` 里的按它，其余保持原顺序跟在后面。
    pub fn sort_by_order<T>(&self, items: &mut [T], id: impl Fn(&T) -> &str) {
        if self.order.is_empty() {
            return;
        }
        let rank = |item: &T| {
            self.order
                .iter()
                .position(|known| known == id(item))
                .unwrap_or(usize::MAX)
        };
        items.sort_by_key(|item| rank(item));
    }

    /// 这家实际用的分法：按供应商设的优先，否则跟全局的 Key 策略。
    pub fn rotation_or(&self, global: KeyRotationMode) -> CredentialRotation {
        self.rotation
            .unwrap_or_else(|| CredentialRotation::from_key_mode(global))
    }

    pub fn settings_for(&self, credential_id: &str) -> Option<&CredentialSettings> {
        self.settings.get(credential_id)
    }
}

/// 供应商的自动压缩阈值（#3100），单位是窗口的百分比（如 `85.0` 表示窗口的 85%）。
/// 写进 Codex 模型目录时换算成 `auto_compact_token_limit = 窗口 × 百分比`。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAutoCompact {
    /// 按模型的阈值：键是上游模型名（不带供应商前缀）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, f64>,
    /// 没单独写阈值的模型用的阈值；不填就交给 Codex 默认。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<f64>,
}

impl ProviderAutoCompact {
    pub fn is_empty(&self) -> bool {
        self.models.is_empty() && self.fallback.is_none()
    }

    /// 合法的百分比：大于等于 1、不超过 100 的有限数。
    pub fn valid_percent(value: f64) -> bool {
        value.is_finite() && (1.0..=100.0).contains(&value)
    }
}

/// 供应商按模型 + 默认值的最大输出 tokens（用于窗口弹窗保存接口，与 `ProviderAutoCompact` 对称）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderMaxOutputTokens {
    /// 按模型的最大输出 tokens：键是上游模型名（不带供应商前缀）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, u64>,
    /// 没单独写最大输出的模型用的默认值；不填时沿用原有默认行为。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<u64>,
}

impl ProviderMaxOutputTokens {
    pub fn is_empty(&self) -> bool {
        self.models.is_empty() && self.fallback.is_none()
    }
}

/// 从上游同步写入的模型资料记录（#2807），键是小写、去掉 `[1M]` 后缀的模型名。
/// 只用来区分「同步来的」和「用户手动设的」，不参与路由和 Agent 配置。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamMetaRecord {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub windows: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reasoning: BTreeMap<String, SyncedReasoning>,
    /// 上游 `/models` 里声明的输入 / 输出模态，供网关模型列表原样转给客户端（DSH 拉模型时读）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub modalities: BTreeMap<String, SyncedModalities>,
}

impl UpstreamMetaRecord {
    pub fn is_empty(&self) -> bool {
        self.windows.is_empty() && self.reasoning.is_empty() && self.modalities.is_empty()
    }

    /// 去掉 `gone` 判定为已删除的模型的记录。
    pub fn retain_models(&mut self, keep: impl Fn(&str) -> bool) {
        self.windows.retain(|model, _| keep(model));
        self.reasoning.retain(|model, _| keep(model));
        self.modalities.retain(|model, _| keep(model));
    }
}

/// 上游给一个模型声明的输入 / 输出模态（`architecture.input_modalities` 等）。
/// 只保留网关用得上的那几种，其余（`file`、`video` 之类）原样留着由客户端自己判断。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedModalities {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output: Vec<String>,
}

/// 同步写入的一组思考等级。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedReasoning {
    #[serde(default)]
    pub levels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_level: Option<String>,
}

/// `<供应商 id>~<账号 id>` → (供应商 id, 账号 id)；没有分隔符返回 None。
pub fn split_credential_ref(reference: &str) -> Option<(&str, &str)> {
    reference
        .rsplit_once(crate::settings::ACCOUNT_REF_SEPARATOR)
        .filter(|(provider, account)| !provider.is_empty() && !account.is_empty())
}

impl GatewayProvider {
    /// 一份上游配置对应的新供应商：其余设置都是默认（打开、不填价、不单独走代理、不限速）。
    pub fn new(relay: RelayProfile, source: &str) -> Self {
        Self {
            enabled: true,
            source: source.to_string(),
            price: None,
            model_prices: BTreeMap::new(),
            model_windows: BTreeMap::new(),
            context_window: None,
            model_max_output_tokens: BTreeMap::new(),
            max_output_tokens: None,
            auto_compact: ProviderAutoCompact::default(),
            proxy: String::new(),
            proxy_profile_id: String::new(),
            key_rpm: None,
            key_concurrency: None,
            upstream_new: Vec::new(),
            upstream_gone: Vec::new(),
            models_checked_at_ms: 0,
            newapi_access: None,
            subscription_policy: None,
            upstream_meta: UpstreamMetaRecord::default(),
            upstream_reasoning: None,
            linked_codex_relay: None,
            owner: String::new(),
            credentials: ProviderCredentials::default(),
            relay,
            extra: Map::new(),
        }
    }

    /// 引用 Codex 直连供应商 `relay_id` 的新记录，共享供应商里的 id 是 `id`。连接资料读取时再填进来。
    pub fn linked(id: &str, relay_id: &str) -> Self {
        let mut provider = Self::new(
            RelayProfile {
                id: id.to_string(),
                ..RelayProfile::default()
            },
            &format!("{}{relay_id}", crate::gateway::codex_link::SOURCE_PREFIX),
        );
        provider.linked_codex_relay = Some(relay_id.to_string());
        provider
    }

    /// 某个上游模型的价格：先按模型找（忽略大小写和 `[1M]` 这类窗口后缀），找不到用默认价。
    pub fn price_for(&self, model: &str) -> Option<&ProviderPrice> {
        let (slug, _) = crate::model_suffix::parse_model_suffix(model.trim());
        let slug = slug.trim();
        self.model_prices
            .iter()
            .find(|(name, _)| {
                let (name, _) = crate::model_suffix::parse_model_suffix(name.trim());
                name.trim().eq_ignore_ascii_case(slug)
            })
            .map(|(_, price)| price)
            .or(self.price.as_ref())
    }

    /// 这家每个 Key 的主动限速上限；0 当作不限。
    pub fn key_limits(&self) -> crate::gateway::key_pool::KeyLimits {
        crate::gateway::key_pool::KeyLimits {
            rpm: self.key_rpm.filter(|value| *value > 0),
            concurrency: self.key_concurrency.filter(|value| *value > 0),
        }
    }
}

impl GatewayProvider {
    /// 某个上游模型的窗口：单独写的优先（忽略大小写和 `[1M]` 后缀），其次是这家的默认窗口；
    /// 都没有返回 None（交给模型自带的资料）。
    pub fn window_for(&self, model: &str) -> Option<u64> {
        let (slug, _) = crate::model_suffix::parse_model_suffix(model.trim());
        let slug = slug.trim();
        self.model_windows
            .iter()
            .find(|(name, _)| {
                crate::model_suffix::parse_model_suffix(name.trim())
                    .0
                    .trim()
                    .eq_ignore_ascii_case(slug)
            })
            .map(|(_, window)| *window)
            .or(self.context_window)
            .filter(|window| *window > 0)
    }

    /// 某个上游模型的最大输出 tokens：按模型单独写的优先（忽略大小写和 `[1M]` 后缀），
    /// 其次是这家的默认值，再其次兼容直连/导入 Anthropic 的 `relay.anthropic_max_tokens`（非 0 时）；
    /// 都没有返回 None（沿用原有默认行为）。
    pub fn max_output_tokens_for(&self, model: &str) -> Option<u64> {
        let (slug, _) = crate::model_suffix::parse_model_suffix(model.trim());
        let slug = slug.trim();
        self.model_max_output_tokens
            .iter()
            .find(|(name, _)| {
                crate::model_suffix::parse_model_suffix(name.trim())
                    .0
                    .trim()
                    .eq_ignore_ascii_case(slug)
            })
            .map(|(_, limit)| *limit)
            .or(self.max_output_tokens)
            .or_else(|| {
                (self.relay.anthropic_max_tokens > 0).then_some(self.relay.anthropic_max_tokens)
            })
            .filter(|limit| *limit > 0)
    }

    /// 某个上游模型的自动压缩百分比：单独写的优先（忽略大小写和 `[1M]` 后缀），其次是这家的默认值；
    /// 都没有（或值不合法）返回 None，交给 Codex 默认。
    pub fn auto_compact_for(&self, model: &str) -> Option<f64> {
        let (slug, _) = crate::model_suffix::parse_model_suffix(model.trim());
        let slug = slug.trim();
        self.auto_compact
            .models
            .iter()
            .find(|(name, _)| {
                crate::model_suffix::parse_model_suffix(name.trim())
                    .0
                    .trim()
                    .eq_ignore_ascii_case(slug)
            })
            .map(|(_, percent)| *percent)
            .or(self.auto_compact.fallback)
            .filter(|percent| ProviderAutoCompact::valid_percent(*percent))
    }

    /// 上游配置里带的窗口（从直连模式导入的、或模型列表里写了 `[1M]` 后缀的）收进网关自己的
    /// 字段，再从上游配置里清掉：之后只认网关字段，界面上删掉的窗口不会被旧记录带回来。
    pub fn adopt_relay_windows(&mut self) {
        let legacy: BTreeMap<String, String> =
            serde_json::from_str(&self.relay.model_windows).unwrap_or_default();
        for (model, token) in legacy {
            let Some(window) = crate::model_suffix::parse_window_token(&token) else {
                continue;
            };
            let (slug, _) = crate::model_suffix::parse_model_suffix(model.trim());
            if !self
                .model_windows
                .keys()
                .any(|known| known.eq_ignore_ascii_case(slug.trim()))
            {
                self.model_windows.insert(slug.trim().to_string(), window);
            }
        }
        if self.context_window.is_none() {
            self.context_window =
                crate::model_suffix::parse_window_token(&self.relay.context_window);
        }
        if self.max_output_tokens.is_none() && self.relay.anthropic_max_tokens > 0 {
            self.max_output_tokens = Some(self.relay.anthropic_max_tokens);
        }
        self.relay.model_windows.clear();
        self.relay.context_window.clear();
    }
}

/// 每百万 token 的价格。命中缓存的输入单独计价；可选支持 Fast（`priority`）独立单价或倍率（#3065）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderPrice {
    #[serde(default)]
    pub currency: String,
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub cached_input: f64,
    #[serde(default)]
    pub output: f64,
    /// Fast（service_tier = priority）相对标准价的倍率（例如 2.0）；填了独立 fast_* 单价时优先用单价。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_multiplier: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_input: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_cached_input: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_output: Option<f64>,
}

impl ProviderPrice {
    /// 按请求实际使用的 service_tier 解析计费单价（#3065）：
    /// - 标准档位（空 / `default` / `standard` / `auto`）返回原标准单价；
    /// - Fast 档位（`priority` / `fast`）优先使用 `fast_*` 独立单价，其次按 `fast_multiplier` 计算；
    ///   均未配置时返回 `None`，避免静默按标准价误算。
    pub fn for_service_tier(&self, tier: Option<&str>) -> Option<Self> {
        let normalized = tier.unwrap_or("").trim().to_ascii_lowercase();
        if normalized.is_empty()
            || matches!(normalized.as_str(), "default" | "standard" | "auto")
        {
            return Some(self.clone());
        }
        if matches!(normalized.as_str(), "priority" | "fast") {
            if self.fast_input.is_some() || self.fast_output.is_some() || self.fast_cached_input.is_some() {
                return Some(Self {
                    currency: self.currency.clone(),
                    input: self.fast_input.unwrap_or(self.input),
                    cached_input: self.fast_cached_input.unwrap_or(self.cached_input),
                    output: self.fast_output.unwrap_or(self.output),
                    fast_multiplier: self.fast_multiplier,
                    fast_input: self.fast_input,
                    fast_cached_input: self.fast_cached_input,
                    fast_output: self.fast_output,
                });
            }
            if let Some(multiplier) = self.fast_multiplier.filter(|m| m.is_finite() && *m > 0.0) {
                return Some(Self {
                    currency: self.currency.clone(),
                    input: self.input * multiplier,
                    cached_input: self.cached_input * multiplier,
                    output: self.output * multiplier,
                    fast_multiplier: self.fast_multiplier,
                    fast_input: self.fast_input,
                    fast_cached_input: self.fast_cached_input,
                    fast_output: self.fast_output,
                });
            }
            return None;
        }
        // 其他未知档位不静默按标准价误算
        None
    }
}

/// 已删除供应商留下的价格存档（见 [`GatewaySettings::forgotten_prices`]）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderPriceArchive {
    /// 没单独填价的模型用的默认价。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<ProviderPrice>,
    /// 按模型的价格：键是上游模型名（不带供应商前缀）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_prices: BTreeMap<String, ProviderPrice>,
}

impl ProviderPriceArchive {
    /// 同一供应商删后重建可能复用短 id。按登录账号分别存档，短 id 为历史无身份的用量保留。
    pub(super) fn remember(
        archives: &mut BTreeMap<String, Self>,
        provider: &GatewayProvider,
        removed_account: Option<&str>,
    ) {
        let archive = Self {
            price: provider.price.clone(),
            model_prices: provider.model_prices.clone(),
        };
        let priced = archive.price.is_some() || !archive.model_prices.is_empty();
        let id = &provider.relay.id;
        let mut login = false;
        for view in provider.relay.credential_views() {
            if removed_account.is_some_and(|removed| removed != view.account_id) {
                continue;
            }
            if let Some(identity) = super::credentials::account_fingerprint(&view) {
                login = true;
                let key = super::credentials::account_usage_key(id, &identity);
                // 空存档也标记这个短 id 曾被登录账号占用，不能把旧行算到下一任账号名下。
                archives.insert(key, archive.clone());
            }
        }
        if login {
            archives.entry(id.clone()).or_insert(archive);
        } else if priced && removed_account.is_none() {
            archives.insert(id.clone(), archive);
        }
    }

    /// 与 [`GatewayProvider::price_for`] 同一规则：先按模型找（忽略大小写和 `[1M]` 这类窗口后缀），
    /// 找不到用默认价。
    pub fn price_for(&self, model: &str) -> Option<&ProviderPrice> {
        let (slug, _) = crate::model_suffix::parse_model_suffix(model.trim());
        let slug = slug.trim();
        self.model_prices
            .iter()
            .find(|(name, _)| {
                let (name, _) = crate::model_suffix::parse_model_suffix(name.trim());
                name.trim().eq_ignore_ascii_case(slug)
            })
            .map(|(_, price)| price)
            .or(self.price.as_ref())
    }
}

fn enabled_by_default() -> bool {
    true
}

/// 宽松读取枚举：认不出的取值（更新版本加的新选项）按默认值处理，不让整份 gateway.json 读失败。
/// 原值在保存时由 [`preserve_raw_unknowns`] 写回，不会被默认值覆盖掉。
///
/// 没有用 `#[serde(other)]` 兜底变体：新增变体会让各处按枚举穷举的 `match` 都要改，
/// 而且写回时只能写成兜底变体的名字，原值还是丢了。
fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// 路由组的成员怎么排先后。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GroupMode {
    /// 依次：按成员顺序，前一个答不了才换下一个。
    #[default]
    InOrder,
    /// 轮换：每个请求从下一个成员开始。
    Rotate,
    /// 按权重：按成员权重分配第一个尝试的成员。
    Weighted,
    /// 额度优先：订阅账号里剩余额度最多的先试；没有额度数据的排在有余量的后面，用完的排最后。
    Usage,
    /// 速度优先：最近响应最快的先试；还没测过的先试一次。
    Fast,
    /// 手动：只发给选中的那个成员（`pick`，没选时是第一个），它答不了也不换。
    Manual,
}

/// 同一个会话在组里固定用哪个成员：固定才能命中上游的提示词缓存。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GroupSticky {
    /// 缓存有效期内固定：上次回答的成员一段时间内（见 `route::CACHE_STICKY_TTL`）继续先试。
    #[default]
    Cache,
    /// 整个会话固定：会话里一直先试上次回答的成员，除非它答不了。
    Session,
    /// 按原到期时间恢复未过期的会话，临时顶替不续期。仅显式启用时写入。
    SessionPersistent,
    /// 同上，但上次回答后保留 30 天。仅显式启用时写入。
    SessionPersistentLong,
    /// 不固定：每个请求按模式重新排。
    Off,
}

/// 模型组成员：`<供应商 id>/<模型>`、裸模型名（池里所有提供它的供应商）、`group/<组 id>`（嵌套），
/// 或带 `*` 的通配符（按 `<供应商 id>/<模型>` 匹配池里现有的模型，上游新增的模型自动算进来）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupMember {
    pub model: String,
    #[serde(default = "default_weight")]
    pub weight: u32,
}

fn default_weight() -> u32 {
    1
}

/// 网关自己的路由组：Agent 在模型列表里把它当一个模型（`group/<id>`）来选。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayGroup {
    pub id: String,
    /// 仅在 agentGroups 的源组上保存。目标 Agent 按自己的绑定展开，不复制组或供应商（#3711）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_with: Vec<String>,
    pub name: String,
    /// 停用后保留配置，但不再出现在模型列表或参与路由。
    #[serde(default, skip_serializing_if = "is_false")]
    pub disabled: bool,
    #[serde(default, deserialize_with = "lenient")]
    pub mode: GroupMode,
    #[serde(default, deserialize_with = "lenient")]
    pub sticky: GroupSticky,
    #[serde(default)]
    pub members: Vec<GroupMember>,
    /// 隐藏成员：组里的模型不再单独出现在 Agent 的模型列表里，只能通过这个组来选（直接写名字仍能用）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub hide_members: bool,
    /// 手动模式下选中的成员（成员的模型名）；空串表示第一个成员。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pick: String,
    /// 图像输入模型（#3150）：请求上下文里带图片时整次改发给它，没图片时照常按组路由。
    /// 写法同成员（`<供应商 id>/<模型>`、裸模型名或 `group/<组 id>`），可以不是组里的成员。
    /// 空串表示跟随默认：目录里组的图片能力取各成员交集，路由不看图片。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub image_input_model: String,
    /// 不认识的字段原样保留。
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl GatewayGroup {
    pub(crate) fn conflicts_with(&self, other: &Self) -> bool {
        self.id.eq_ignore_ascii_case(&other.id)
            || self.name.trim().to_lowercase() == other.name.trim().to_lowercase()
    }

    pub fn model_id(&self) -> String {
        format!("{GROUP_MODEL_PREFIX}{}", self.id)
    }
}

/// 自动组上用户改过的设置。成员仍由供应商池生成，只保存自定义顺序与权重。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoGroupSettings {
    #[serde(default, deserialize_with = "lenient")]
    pub mode: GroupMode,
    #[serde(default, deserialize_with = "lenient")]
    pub sticky: GroupSticky,
    /// 隐藏这个自动组：不出现在 Agent 的模型列表里，不带供应商的模型名也不再走它（回到按池顺序依次试）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hide_members: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pick: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub member_order: Vec<String>,
    /// 各成员（键为供应商 id）的自定义权重；未记录或为 1 时使用默认权重 1。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub member_weights: BTreeMap<String, u32>,
    /// 不认识的字段原样保留。
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// 请求里的模型不在绑定的模型集合里时怎么办。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UnknownModelPolicy {
    /// 改写成绑定的主模型。Claude Code 的后台任务会固定请求 claude-haiku-* 之类的
    /// 模型名，第三方上游没有，原样转发只会报错。
    #[default]
    MapToDefault,
    /// 原样转发。
    Passthrough,
}

/// Claude Code 的分档模型（opus / sonnet / haiku / 子代理）。空串表示沿用主模型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeRoleModels {
    #[serde(default)]
    pub opus: String,
    #[serde(default)]
    pub sonnet: String,
    #[serde(default)]
    pub haiku: String,
    #[serde(default)]
    pub subagent: String,
    /// 不认识的字段原样保留。
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// 开启网关前的现场，关闭时据此恢复。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayRestoreState {
    /// 开启前 Claude Code 正在用的供应商 id（`claude-providers.json` 里）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub claude_previous_provider_id: String,
    /// 开启前 Codex 正在用的供应商 id（直连模式 settings.json 里的 `active_relay_id`）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub codex_previous_relay_id: String,
    /// 写进各 Agent 配置时用的网关端口；端口变化后要重写。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_port: Option<u16>,
    /// 退出 / 更新前还原成直连后，Agent 配置里连的地址。下次启动重新接回网关前比对：
    /// 变了说明用户在这期间用别的工具改过，不再接回（会盖掉用户的新选择）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_endpoint: Option<String>,
    /// 不认识的字段原样保留。
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// 用户在供应商名下选中的默认模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DefaultModelSelection {
    pub provider_id: String,
    pub upstream_model: String,
    #[serde(default)]
    pub provider_source: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub provider_removed: bool,
}

impl DefaultModelSelection {
    pub fn upstream_model_name(&self) -> String {
        crate::model_suffix::parse_model_suffix(self.upstream_model.trim()).0
    }

    pub fn model_name(&self) -> String {
        format!("{}/{}", self.provider_id, self.upstream_model_name())
    }
}

/// Codex 裸模型名的显式绑定。登录账号还要校验身份，避免首账号移除后换成下一位。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeModelDefault {
    #[serde(flatten)]
    pub selection: DefaultModelSelection,
    /// 登录账号对应的凭据 id。API 供应商留空，仍由该供应商自己的 Key 池调度。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub credential_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account_fingerprint: String,
}

/// 记忆阶段和 Claude 本机分类器各自保存选择类型。供应商短名可被复用，删除后保留失效记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MemoryTarget {
    Provider {
        #[serde(flatten)]
        selection: DefaultModelSelection,
        /// 仅由选择器显式重选时传入，旧页面回写草稿不能解除删除标记。
        #[serde(default, skip_serializing)]
        reselect: bool,
    },
    Group,
    Auto,
}

/// 一个 Agent 的网关绑定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentBinding {
    #[serde(default)]
    pub enabled: bool,
    /// 自动模型只在官方订阅之间优先使用 5h 最早重置的账号。
    #[serde(default, skip_serializing_if = "is_false")]
    pub subscription_reset_priority: bool,
    /// 主模型：写进 Agent 配置的默认模型，也是未知模型的改写目标。
    /// 为空时用池里第一个供应商的默认模型。
    #[serde(default)]
    pub model: String,
    /// 用户明确从供应商下选择的默认模型；旧绑定没有该记录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model_selection: Option<DefaultModelSelection>,
    /// 已写给这个 Agent 的明确选择；更换默认模型后旧会话仍可能使用。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_selections: Vec<DefaultModelSelection>,
    /// 独立于自动建组，键是去掉窗口后缀的小写原生模型 ID。仅由专用保存命令修改。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub native_model_defaults: BTreeMap<String, NativeModelDefault>,
    /// Codex 曾公布且有明确路由的模型，失效后不能当成从未见过的模型回退。
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub known_models: std::collections::BTreeSet<String>,
    /// 额外暴露给 Agent 的模型（每行一个，可带 `[1M]` 窗口后缀）。
    #[serde(default)]
    pub extra_models: Vec<String>,
    #[serde(default)]
    pub claude_roles: ClaudeRoleModels,
    #[serde(default, deserialize_with = "lenient")]
    pub unknown_model: UnknownModelPolicy,
    /// 审批模型（#2703，目前只有 Codex 用）：Codex「替我审批」固定请求 `codex-auto-review`，
    /// 默认按「未知模型」策略改写成主模型；主模型是 ChatGPT 账号或含账号的模型组时会消耗订阅额度。
    /// 填了就把审批请求改发到这个模型（`<供应商 id>/<模型>`、裸模型名或 `group/<组 id>`）。
    /// 空串表示未设置，保持原有行为。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub auto_review_model: String,
    /// 起名模型（目前只有 Codex 用）：Codex 给会话起名 / 定期重新起名时另开临时线程，
    /// 用它内置的轻量模型（如 gpt-6-luna）或会话当前模型，池里有 ChatGPT 账号时会落到订阅额度上。
    /// 填了就把识别出的起名请求改发到这个模型（写法同审批模型）；空串表示不改，保持原有行为。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title_model: String,
    /// 压缩模型（#3142，目前只有 Codex 用）：Codex 的上下文压缩请求改发到这个模型（写法同审批模型），
    /// 普通对话、工具调用仍用主模型。空串表示跟随当前模型，保持原有行为。
    /// 只在能安全换模型的压缩形态生效；不可用、协议不兼容、窗口装不下或上游拒绝时回退原模型
    /// （见 [`crate::gateway::compaction_model`]）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub compaction_model: String,
    /// 改发到压缩模型时单独用的推理强度（如 low）；空串表示沿用原请求的推理强度。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub compaction_reasoning_effort: String,
    /// 记忆提取模型（#3718，目前只有 Codex 用）：启用后在 config.toml 的 `[memories]` 写入
    /// 托管 slug `cpx-memory/extract`，网关按该字段精确路由（`<供应商 id>/<模型>`、裸模型名或
    /// `group/<组 id>`）；目标不可用时返回明确错误，不静默回退到其他供应商或默认模型。
    /// 空串表示未指定，维持 Codex 现有默认行为。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub memory_extract_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_extract_target: Option<MemoryTarget>,
    /// 记忆整合模型（#3718，目前只有 Codex 用）：启用后在 config.toml 的 `[memories]` 写入
    /// 托管 slug `cpx-memory/consolidation`，语义同 `memory_extract_model`。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub memory_consolidation_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_consolidation_target: Option<MemoryTarget>,
    /// 写给 Agent 的上下文窗口（Claude Code 的 `CLAUDE_CODE_MAX_CONTEXT_TOKENS`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// 非 claude-* 模型名时 Claude Code 默认不发 effort，打开后强制启用。
    #[serde(default)]
    pub claude_enable_effort: bool,
    /// 将当前绑定实际暴露的模型追加到 Claude Code 的 /model 菜单。
    #[serde(default)]
    pub claude_model_picker: bool,
    /// Claude Code 本机分类器的可选目标。独立于 Codex 审批模型，不代替上游返回安全判定。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub claude_auto_mode_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_auto_mode_target: Option<MemoryTarget>,
    /// 这个 Agent 不使用的池内供应商（「挑选」里取消勾选的）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pool_exclude: Vec<String>,
    /// 往池里添加供应商时，默认也给这个 Agent 用；关掉后新供应商默认记进 `pool_exclude`。
    #[serde(default = "enabled_by_default")]
    pub auto_join_providers: bool,
    /// 网关签发给该 Agent 的本地 token，用来鉴权本地请求。
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub restore: GatewayRestoreState,
    /// 不认识的字段原样保留。
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for AgentBinding {
    fn default() -> Self {
        Self {
            enabled: false,
            subscription_reset_priority: false,
            model: String::new(),
            default_model_selection: None,
            model_selections: Vec::new(),
            native_model_defaults: BTreeMap::new(),
            known_models: Default::default(),
            extra_models: Vec::new(),
            claude_roles: ClaudeRoleModels::default(),
            unknown_model: UnknownModelPolicy::default(),
            auto_review_model: String::new(),
            title_model: String::new(),
            compaction_model: String::new(),
            compaction_reasoning_effort: String::new(),
            memory_extract_model: String::new(),
            memory_extract_target: None,
            memory_consolidation_model: String::new(),
            memory_consolidation_target: None,
            context_window: None,
            claude_enable_effort: false,
            claude_model_picker: false,
            claude_auto_mode_model: String::new(),
            claude_auto_mode_target: None,
            pool_exclude: Vec::new(),
            auto_join_providers: true,
            token: String::new(),
            restore: GatewayRestoreState::default(),
            extra: Map::new(),
        }
    }
}

impl AgentBinding {
    pub fn native_model_default(&self, model: &str) -> Option<&NativeModelDefault> {
        if self.native_model_defaults.is_empty() {
            return None;
        }
        self.native_model_defaults.get(&model.to_ascii_lowercase())
    }

    pub fn selection_for(&self, model: &str) -> Option<&DefaultModelSelection> {
        if let Some(target) = self.native_model_default(model) {
            return Some(&target.selection);
        }
        self.model_selections
            .iter()
            .find(|selection| selection.model_name().eq_ignore_ascii_case(model))
            .or_else(|| {
                self.default_model_selection.as_ref().filter(|selection| {
                    let (current, _) = crate::model_suffix::parse_model_suffix(self.model.trim());
                    selection.model_name().eq_ignore_ascii_case(model)
                        && current.eq_ignore_ascii_case(model)
                })
            })
    }

    /// 绑定里声明过的模型名（主模型、分档模型、额外模型），去掉窗口后缀、去重保序。
    pub fn declared_models(&self) -> Vec<String> {
        let mut models = Vec::new();
        let roles = [
            &self.claude_roles.opus,
            &self.claude_roles.sonnet,
            &self.claude_roles.haiku,
            &self.claude_roles.subagent,
        ];
        let candidates = std::iter::once(&self.model)
            .chain(roles)
            .chain(self.extra_models.iter());
        for raw in candidates {
            let (slug, _) = crate::model_suffix::parse_model_suffix(raw.trim());
            let slug = slug.trim().to_string();
            if !slug.is_empty() && !models.contains(&slug) {
                models.push(slug);
            }
        }
        models
    }
}

/// Key 轮换策略（多 Key 供应商）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyRotationMode {
    /// 会话粘性：同一会话固定用一个 Key，出错才换。保护上游 prompt cache。
    #[default]
    Sticky,
    /// 每个请求轮换下一个 Key。
    RoundRobin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyPolicy {
    #[serde(default, deserialize_with = "lenient")]
    pub mode: KeyRotationMode,
    /// 上游返回 401/403 认证失败时自动在内存中停用该 Key（默认开）；
    /// 关闭后改为短冷却自动恢复，避免自建中转偶发鉴权报错把单 Key 停死（#3386）。
    #[serde(default = "enabled_by_default")]
    pub disable_on_auth_error: bool,
    /// 不认识的字段原样保留。
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for KeyPolicy {
    fn default() -> Self {
        Self {
            mode: KeyRotationMode::default(),
            disable_on_auth_error: true,
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Coordinator,
    Worker,
    Reviewer,
}

impl AgentRole {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "coordinator" | "codex_plus_coordinator" => Some(Self::Coordinator),
            "worker" | "codex_plus_worker" => Some(Self::Worker),
            "reviewer" | "codex_plus_reviewer" => Some(Self::Reviewer),
            _ => None,
        }
    }

    pub fn agent_type(self) -> &'static str {
        match self {
            Self::Coordinator => "codex_plus_coordinator",
            Self::Worker => "codex_plus_worker",
            Self::Reviewer => "codex_plus_reviewer",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Coordinator => "coordinator",
            Self::Worker => "worker",
            Self::Reviewer => "reviewer",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiAgentRouting {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    /// 只把经 Codex++ 委派的 Codex CLI 子任务按角色模型组启动。
    #[serde(default, skip_serializing_if = "is_false")]
    pub route_codex_cli_tasks: bool,
    #[serde(default)]
    pub coordinator_group: String,
    #[serde(default)]
    pub worker_group: String,
    #[serde(default)]
    pub reviewer_group: String,
}

impl MultiAgentRouting {
    pub fn group_for(&self, role: AgentRole) -> &str {
        match role {
            AgentRole::Coordinator => &self.coordinator_group,
            AgentRole::Worker => &self.worker_group,
            AgentRole::Reviewer => &self.reviewer_group,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewaySettings {
    #[serde(default)]
    pub version: u32,
    /// 键是 Agent 标识（`claude` / `grok`）。
    #[serde(default)]
    pub bindings: BTreeMap<String, AgentBinding>,
    #[serde(default)]
    pub key_policy: KeyPolicy,
    /// 退出 Codex++ 时把走网关的 Agent 恢复成直连，避免网关不在时连不上。
    ///
    /// 默认关：Agent 一直指着网关，下次打开 Codex++ 就能接着用，不用每次退出、启动都改一遍 Agent 的配置。
    /// 安装更新前不看这个开关，照样还原（见 [`crate::gateway::apply::restore_all_for_exit`]）。
    /// 2.0.0 发布前的开发版默认开、文件里总会写出 `true`，读的时候统一迁移成关，见 [`read_store`]。
    #[serde(default)]
    pub restore_on_exit: bool,
    /// 退出或安装更新前已经把开着的 Agent 恢复成直连（绑定仍是开启）：下次启动要重新接回网关。
    #[serde(default, skip_serializing_if = "is_false")]
    pub restored_at_exit: bool,
    /// 网关的共享供应商（顺序即同一模型多家时的尝试顺序）。
    #[serde(default)]
    pub providers: Vec<GatewayProvider>,
    /// 可在总览“代理中间件”和供应商编辑里复用的命名代理档案。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proxy_profiles: Vec<GatewayProxyProfile>,
    /// 高级端点接线：社区皮肤下载与插件 Git；与共享供应商接线共用代理档案。
    #[serde(default, skip_serializing_if = "GatewayOutboundProxySettings::is_default")]
    pub outbound_proxy: GatewayOutboundProxySettings,
    /// 总览是否显示代理中间件拓扑；隐藏只收起展示与接线入口，不关闭代理。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub show_proxy_middleware: bool,
    /// 已删除供应商的价格存档：登录账号用供应商 id 和身份摘要，旧记录及普通供应商用短 id。
    /// 供应商被删（账号退出登录、直连供应商没了、
    /// 手动删除等）后，「用量」里的旧记录仍按原价估算费用。只留价格，不留凭据等连接资料。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub forgotten_prices: BTreeMap<String, ProviderPriceArchive>,
    /// 网关的路由组。按 Agent 单独配置以后（#2972），这里是「共用」的那一份：
    /// 还没单独改过路由组的 Agent 沿用它（旧版所有 Agent 都用这一份，升级后原样保留，不丢配置）。
    /// 某个 Agent 第一次改路由组时，先把这份复制进 [`Self::agent_groups`] 再改，之后它与别的 Agent 互不影响。
    ///
    /// 换成某个 Agent 的视角（[`Self::for_agent`]）后，这里是那个 Agent 自己的路由组，路由、模型列表都只看它。
    #[serde(default)]
    pub groups: Vec<GatewayGroup>,
    /// 按 Agent 单独配置的路由组（#2972），键是 Agent id。没有记录的 Agent 沿用共用的 [`Self::groups`]；
    /// 空列表表示这个 Agent 单独配置过、而且一个组都不要，不会回落到共用的那份。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_groups: BTreeMap<String, Vec<GatewayGroup>>,
    /// 左键点托盘图标弹出快捷面板（默认开）；关掉时托盘保持原来的点击行为。
    #[serde(default = "enabled_by_default")]
    pub tray_panel: bool,
    /// 关闭管理器主窗口时进入轻量模式：销毁主窗口（连同 WebView 渲染进程）释放内存，
    /// 后端、网关、托盘照常运行，再打开时按原配置重建窗口（#2677）。
    /// 默认关（opt-in）：关时是只隐藏窗口的旧行为。和 `tray_panel` 一样放在这里，由管理器的专用命令读写。
    #[serde(default)]
    pub lightweight_on_close: bool,
    /// 所有 Agent 是否统一使用 `groups`。关闭后恢复按 Agent 的独立组。
    #[serde(default, skip_serializing_if = "is_false")]
    pub unified_routing: bool,
    /// 自动建组：多家都有的模型自动成一个组（Agent 选不带供应商的模型名时走它）。默认开；
    /// 旧文件（version < 3）里的 false 是当时的默认值，读的时候迁移成开，见 [`read_store`]。
    #[serde(default = "enabled_by_default")]
    pub auto_models: bool,
    /// 多家都有的模型，在 Codex 的模型列表和输入框里名字后面带不带「（供应商）」。默认带。
    /// 关掉时名字后面换成看不见的字符：分组脚本照样能分清是哪一家，界面上只显示模型名。
    #[serde(default = "enabled_by_default")]
    pub model_suffix: bool,
    /// 发现本机已登录的订阅账号（Kiro、Cursor、Gemini CLI 等官方客户端的登录文件）：
    /// 开着时供应商页提示可以导入。默认关（opt-in）：关着时不读这些登录文件。
    #[serde(default)]
    pub local_login_discovery: bool,
    /// Codex 与 Codex++（直连本地代理和网关）之间用 Responses WebSocket（2.7.0 起支持）。
    /// 默认关（opt-in）：握手阶段回 426，Codex 改走 HTTP/SSE，与 2.6 一致。WS 续接依赖上游保留
    /// 连接内状态：第三方中转接受了升级却不保留状态时续接请求会丢推理和上下文（#3175），
    /// 闲置后上游断开也会让续接失败（#3169）。需要更低延迟、上游确实支持时在网关选项里打开。
    #[serde(default)]
    pub responses_websocket: bool,
    /// 自动组上改过的设置（键是小写模型名）。没改过的自动组不落盘，跟着共享供应商自动变化。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub auto_groups: BTreeMap<String, AutoGroupSettings>,
    /// 收藏的模型（管理器模型下拉里点的星标）：写给 Codex 的模型目录时标出来，Codex 的选择器里也显示星标。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub favorite_models: Vec<String>,
    /// 各 Agent 的生图模型（键是 Agent id）：没有或空串是自动（见 [`crate::gateway::images`]），
    /// `off` 是关闭，其余是 `<供应商 id>/<模型>`。不放在 [`AgentBinding`] 里：界面保存绑定时整份替换。
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "BTreeMap::is_empty")]
    pub image_models: BTreeMap<String, String>,
    /// Codex 原生生图没有 MCP 条目，单独保存开关，停用时仍保留指定模型。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub codex_image_disabled: bool,
    /// 生图结果只给链接时原样转发、不下载成图片数据的 Agent（默认都转，见 [`Self::inline_image_urls_for`]）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_keep_urls: Vec<String>,
    /// 生图默认尺寸/比例、自定义扩展参数与 MCP 默认保存目录（#3620）。
    #[serde(
        default,
        skip_serializing_if = "crate::gateway::images::ImageGenerationConfig::is_empty"
    )]
    pub image_config: crate::gateway::images::ImageGenerationConfig,
    /// 模型下拉里不列自带模型（直连，不经 Codex++）的 Agent（默认都列，见 [`Self::shows_own_models_for`]）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hide_own_models: Vec<String>,
    /// 子智能体按 Codex 实际请求的模型发送（#2987）。默认关：没有显式供应商身份的
    /// 子智能体请求继承父回合的完整模型身份（改写 `request.model`，并在 spawn 工具
    /// 描述里加继承指引）；打开后按请求里的模型发送，不改写也不注入指引。
    #[serde(default, skip_serializing_if = "is_false")]
    pub subagent_model_follow_request: bool,
    /// 仅在按请求模型发送时，裸模型优先选明确指定的父回合供应商（#3743）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub subagent_prefer_parent_provider: bool,
    /// 敏感数据脱敏与还原配置（#3181）：默认关闭。
    #[serde(
        default,
        skip_serializing_if = "crate::gateway::redaction::RedactionSettings::is_default"
    )]
    pub redaction: crate::gateway::redaction::RedactionSettings,
    /// 原生子智能体与显式使用 Codex++ Gateway 的 Codex CLI 协作角色路由；默认关闭。
    #[serde(default, skip_serializing_if = "is_default_multi_agent_routing")]
    pub multi_agent_routing: MultiAgentRouting,
    /// 请求报文抓包与重放开关（默认关闭，仅存内存环形缓冲区，重启清空）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub body_capture: bool,
    /// 动态路由（规则路由与可选意图分类）：默认关闭。
    #[serde(
        default,
        skip_serializing_if = "crate::gateway::dynamic_route::DynamicRoutingSettings::is_default"
    )]
    pub dynamic_routing: crate::gateway::dynamic_route::DynamicRoutingSettings,
    /// 工具输出省 Token 压缩（保守白名单，默认关闭）。
    #[serde(
        default,
        skip_serializing_if = "crate::gateway::tool_compress::ToolOutputCompressionSettings::is_default"
    )]
    pub tool_output_compression: crate::gateway::tool_compress::ToolOutputCompressionSettings,
    /// OpenTelemetry OTLP/HTTP JSON 指标与追踪导出（默认关闭）。
    #[serde(
        default,
        skip_serializing_if = "crate::gateway::otlp::OtlpSettings::is_default"
    )]
    pub otlp: crate::gateway::otlp::OtlpSettings,
    /// 局域网共享（#4011）：默认关闭。
    #[serde(default, skip_serializing_if = "crate::gateway::lan_share::LanShareSettings::is_default")]
    pub lan_share: crate::gateway::lan_share::LanShareSettings,
    /// 旧版的全局生图模型，读的时候迁移给 Codex（见 [`read_store`]），之后不再写。
    #[serde(default, skip_serializing)]
    pub image_model: String,
    /// 最后写这个文件的 Codex++ 版本。降级到旧版时旧版不会跑这里的代码，只留个记录方便排查。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub app_version: String,
    /// 不认识的字段（更新版本写的）原样保留，保存时写回。
    #[serde(flatten)]
    pub extra: Map<String, Value>,
    /// 换成某个 Agent 的视角时记下是谁、原来共用的那份路由组（见 [`Self::for_agent`]）。不落盘；
    /// 带着它的设置只能读，[`GatewayStore`] 拒绝把它存回去，免得共用的路由组被某个 Agent 的那份顶掉。
    #[serde(skip)]
    pub group_scope: Option<GroupScope>,
}

/// [`GatewaySettings::for_agent`] 换出来的视角：`groups` 已是这个 Agent 的路由组，`shared` 是原来共用的那份。
#[derive(Debug, Clone, PartialEq)]
pub struct GroupScope {
    pub agent: String,
    pub shared: Vec<GatewayGroup>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Default for GatewaySettings {
    fn default() -> Self {
        Self {
            version: 0,
            bindings: BTreeMap::new(),
            key_policy: KeyPolicy::default(),
            restore_on_exit: false,
            restored_at_exit: false,
            providers: Vec::new(),
            proxy_profiles: Vec::new(),
            outbound_proxy: GatewayOutboundProxySettings::default(),
            show_proxy_middleware: false,
            forgotten_prices: BTreeMap::new(),
            groups: Vec::new(),
            agent_groups: BTreeMap::new(),
            tray_panel: true,
            lightweight_on_close: false,
            unified_routing: false,
            auto_models: true,
            model_suffix: true,
            local_login_discovery: false,
            responses_websocket: false,
            auto_groups: BTreeMap::new(),
            favorite_models: Vec::new(),
            image_models: BTreeMap::new(),
            codex_image_disabled: false,
            image_keep_urls: Vec::new(),
            image_config: crate::gateway::images::ImageGenerationConfig::default(),
            hide_own_models: Vec::new(),
            subagent_model_follow_request: false,
            subagent_prefer_parent_provider: false,
            redaction: crate::gateway::redaction::RedactionSettings::default(),
            multi_agent_routing: MultiAgentRouting::default(),
            body_capture: false,
            dynamic_routing: crate::gateway::dynamic_route::DynamicRoutingSettings::default(),
            tool_output_compression: crate::gateway::tool_compress::ToolOutputCompressionSettings::default(),
            otlp: crate::gateway::otlp::OtlpSettings::default(),
            lan_share: Default::default(),
            image_model: String::new(),
            app_version: String::new(),
            extra: Map::new(),
            group_scope: None,
        }
    }
}

/// 路由组记在哪个 Agent 名下：Claude Desktop 完整功能模式用的 `claude-desktop-local` 绑定是内部的，
/// 用户在界面上看见、编辑的是 `claude-desktop`，两者共用一份路由组。
pub fn group_owner(agent: &str) -> &str {
    match agent {
        "claude-desktop-local" => "claude-desktop",
        other => other,
    }
}

fn is_default_multi_agent_routing(value: &MultiAgentRouting) -> bool {
    value == &MultiAgentRouting::default()
}

impl GatewaySettings {
    /// 共用的那份路由组（还没单独配置的 Agent 沿用它）。换成某个 Agent 的视角后也还是原来那份。
    pub fn shared_groups(&self) -> &[GatewayGroup] {
        match &self.group_scope {
            Some(scope) => &scope.shared,
            None => &self.groups,
        }
    }

    /// 只从源 Agent 的独立配置读取显式共享的组，不能把接收到的组再次转发。
    pub fn incoming_groups<'a>(&'a self, agent: &'a str) -> impl Iterator<Item = (&'a str, &'a GatewayGroup)> {
        let agent = group_owner(agent);
        self.agent_groups.iter().flat_map(move |(owner, groups)| {
            groups.iter()
                .filter(move |group| owner != agent && group.shared_with.iter().any(|id| id == agent))
                .map(move |group| (owner.as_str(), group))
        })
    }

    /// 某个 Agent 的有效路由组：自己的（或旧版共用的）加上明确共享给它的组。
    pub fn groups_for(&self, agent: &str) -> std::borrow::Cow<'_, [GatewayGroup]> {
        if self.unified_routing {
            return std::borrow::Cow::Borrowed(self.shared_groups());
        }
        let agent = group_owner(agent);
        if let Some(scope) = &self.group_scope
            && scope.agent == agent
        {
            return std::borrow::Cow::Borrowed(&self.groups);
        }
        let own = self.agent_groups.get(agent).map(Vec::as_slice).unwrap_or_else(|| self.shared_groups());
        let mut groups = std::borrow::Cow::Borrowed(own);
        for (_, group) in self.incoming_groups(agent) {
            // 正常保存时拒绝冲突。外部修改或旧版本写回有冲突时也不覆盖专属组。
            if !groups.iter().any(|other| other.conflicts_with(group)) {
                groups.to_mut().push(group.clone());
            }
        }
        groups
    }

    /// 这个 Agent 有没有单独配置过路由组（没有时沿用共用的那份）。
    pub fn has_own_groups(&self, agent: &str) -> bool {
        self.agent_groups.contains_key(group_owner(agent))
    }

    fn needs_group_scope(&self, name: &str) -> bool {
        if self.unified_routing {
            return false;
        }
        match &self.group_scope {
            Some(scope) => scope.agent != name,
            None => self.agent_groups.contains_key(name) || self.incoming_groups(name).next().is_some(),
        }
    }

    /// 换成某个 Agent 的视角：`groups` 换成它的路由组（[`Self::groups_for`]），路由、模型列表、
    /// 模型目录都按这一份算。只读：不能存回 gateway.json。没单独配置过、也没换过视角时原样借用，不复制。
    pub fn for_agent(&self, agent: &ToolId) -> std::borrow::Cow<'_, GatewaySettings> {
        let name = group_owner(agent.as_str());
        if name != super::lan_share::AGENT_ID && !self.needs_group_scope(name) {
            std::borrow::Cow::Borrowed(self)
        } else {
            std::borrow::Cow::Owned(self.clone().into_agent_scope(agent))
        }
    }

    /// 同 [`Self::for_agent`]，拿走所有权、不复制（每个请求现读的设置用它）。
    pub fn into_agent_scope(mut self, agent: &ToolId) -> GatewaySettings {
        let name = group_owner(agent.as_str());
        if name == super::lan_share::AGENT_ID {
            return super::lan_share::scope(self);
        }
        if !self.needs_group_scope(name) {
            return self;
        }
        let groups = self.groups_for(name).into_owned();
        let shared = match self.group_scope.take() {
            Some(scope) => scope.shared,
            None => std::mem::take(&mut self.groups),
        };
        self.groups = groups;
        self.group_scope = Some(GroupScope {
            agent: name.to_string(),
            shared,
        });
        self
    }

    /// 要改的那份路由组：`agent` 为空时是共用的那份；否则是这个 Agent 自己的，
    /// 第一次改时先从共用的那份复制一份（之后与别的 Agent 互不影响，共用的那份不动）。
    pub fn groups_mut_for(&mut self, agent: Option<&str>) -> &mut Vec<GatewayGroup> {
        if self.unified_routing {
            return &mut self.groups;
        }
        match agent.map(str::trim).filter(|agent| !agent.is_empty()) {
            None => &mut self.groups,
            Some(agent) => {
                let agent = group_owner(agent);
                let shared = &self.groups;
                self.agent_groups
                    .entry(agent.to_string())
                    .or_insert_with(|| shared.clone())
            }
        }
    }

    /// 所有路由组：共用的那份和各 Agent 自己的（删供应商时要从每一份里清掉它的成员）。
    pub fn all_groups_mut(&mut self) -> impl Iterator<Item = &mut Vec<GatewayGroup>> {
        std::iter::once(&mut self.groups).chain(self.agent_groups.values_mut())
    }

    pub fn provider(&self, id: &str) -> Option<&GatewayProvider> {
        self.providers
            .iter()
            .find(|provider| provider.relay.id == id)
    }

    /// 按 id 查找命名代理档案，供解析与命令层校验引用。
    pub fn proxy_profile_by_id(&self, id: &str) -> Option<&GatewayProxyProfile> {
        self.proxy_profiles
            .iter()
            .find(|profile| profile.id.eq_ignore_ascii_case(id.trim()))
    }

    /// 解析出站能力端点接线；空串沿用原系统/环境行为，`direct` 显式直连，
    /// 其余值必须指向现存档案（失效档案按沿用原设置处理）。
    pub fn effective_outbound_proxy(
        &self,
        policy: &GatewayOutboundProxyPolicy,
    ) -> Option<crate::settings::EffectiveNetworkProxy> {
        use crate::settings::EffectiveNetworkProxy;
        let profile_id = policy.profile_id.trim();
        if profile_id.is_empty() {
            return None;
        }
        if profile_id.eq_ignore_ascii_case("direct") {
            return Some(EffectiveNetworkProxy::Direct);
        }
        self.proxy_profile_by_id(profile_id)
            .map(|profile| EffectiveNetworkProxy::Explicit {
                url: profile.url.trim().to_string(),
                no_proxy: profile.no_proxy.clone(),
            })
    }

    /// 把供应商的档案接线解析成实际代理地址。`direct` 表示明确直连；未接管返回
    /// 供应商旧代理；档案引用优先于旧的独立代理字符串。
    pub fn effective_proxy_for_provider(&self, provider: &GatewayProvider) -> Option<String> {
        let profile_id = provider.proxy_profile_id.trim();
        if profile_id.eq_ignore_ascii_case("direct") {
            return Some(crate::relay_proxy::DIRECT_PROXY.to_string());
        }
        if !profile_id.is_empty()
            && let Some(profile) = self.proxy_profile_by_id(profile_id)
        {
            return Some(profile.url.trim().to_string());
        }
        let legacy = provider.proxy.trim();
        if crate::relay_proxy::is_direct_proxy(legacy) {
            Some(crate::relay_proxy::DIRECT_PROXY.to_string())
        } else {
            Some(legacy.to_string())
        }
    }

    /// 已删除供应商（[`Self::forgotten_prices`]）按原价找某个模型的价格：
    /// 「用量」里旧记录的估算兜底。供应商还在时一律用 [`Self::provider`] 的现价。
    pub fn forgotten_price_for(&self, id: &str, model: &str) -> Option<&ProviderPrice> {
        self.forgotten_prices.get(id)?.price_for(model)
    }

    /// 按凭据引用（`<供应商 id>` 或 `<供应商 id>~<账号 id>`，见 [`RelayProfile::credential_ref`]）
    /// 找到那个账号最新的视图。整个引用本身就是一家供应商的 id 时按供应商算。
    pub fn credential(&self, reference: &str) -> Option<RelayProfile> {
        if let Some(provider) = self.provider(reference) {
            return provider.relay.account_view("");
        }
        let (provider_id, account_id) = split_credential_ref(reference)?;
        self.provider(provider_id)?.relay.account_view(account_id)
    }

    /// 改凭据引用指向的那个账号的登录凭据；找不到返回 false。
    pub fn set_credential_auth(&mut self, reference: &str, auth_contents: String) -> bool {
        let (provider_id, account_id) = match self.provider(reference) {
            Some(_) => (reference.to_string(), String::new()),
            None => match split_credential_ref(reference) {
                Some((provider_id, account_id)) => (provider_id.to_string(), account_id.to_string()),
                None => return false,
            },
        };
        self.providers
            .iter_mut()
            .find(|provider| provider.relay.id == provider_id)
            .is_some_and(|provider| provider.relay.set_account_auth(&account_id, auth_contents))
    }

    /// 某个 Agent 的生图模型设置（空串是自动）。
    pub fn image_model_for(&self, agent: &ToolId) -> &str {
        if *agent == ToolId::Codex && self.codex_image_disabled {
            return super::images::IMAGE_OFF;
        }
        self.image_models
            .get(agent.as_str())
            .map(String::as_str)
            .unwrap_or_default()
    }

    /// 这个 Agent 的生图结果只给链接时，要不要下载下来补成 `b64_json`。
    pub fn inline_image_urls_for(&self, agent: &ToolId) -> bool {
        !self.image_keep_urls.iter().any(|id| id == agent.as_str())
    }

    /// 这个 Agent 的模型下拉里要不要列它自带的模型。
    pub fn shows_own_models_for(&self, agent: &ToolId) -> bool {
        !self.hide_own_models.iter().any(|id| id == agent.as_str())
    }

    pub fn group(&self, id: &str) -> Option<&GatewayGroup> {
        self.groups.iter().find(|group| group.id == id)
    }

    /// 给新供应商 / 路由组生成不重复的短名：按名字转小写、空白换成 `-`，重名时加 `-2`、`-3`。
    /// `group` 留给路由组前缀，供应商不能用。
    pub fn unique_slug(&self, name: &str, for_group: bool) -> String {
        let base = slugify(name);
        let base = if !for_group && base == "group" {
            "group-provider".to_string()
        } else {
            base
        };
        let taken = |candidate: &str| {
            if for_group {
                // 各 Agent 的路由组互相独立，但组 id 还是全局不重复：会话固定、轮换进度按组 id 记。
                self.groups
                    .iter()
                    .chain(self.agent_groups.values().flatten())
                    .any(|group| group.id == candidate)
            } else {
                self.providers
                    .iter()
                    .any(|provider| provider.relay.id == candidate)
            }
        };
        if !taken(&base) {
            return base;
        }
        (2..)
            .map(|index| format!("{base}-{index}"))
            .find(|candidate| !taken(candidate))
            .expect("无限序列总能找到空位")
    }

    pub fn binding(&self, agent: &ToolId) -> Option<&AgentBinding> {
        self.bindings.get(agent.as_str())
    }

    pub fn active_binding(&self, agent: &ToolId) -> Option<&AgentBinding> {
        self.binding(agent).filter(|binding| binding.enabled)
    }

    pub fn any_enabled(&self) -> bool {
        self.bindings.values().any(|binding| binding.enabled)
    }
}

/// 网关状态文件的位置。命令层用 [`GatewayStore::default_path`]，测试指向临时目录。
#[derive(Debug, Clone)]
pub struct GatewayStore {
    pub path: PathBuf,
}

/// 只记已发布的供应商 id 和直连来源。即使别的进程已刷新兼容快照，或者尚未创建 gateway.json，
/// 本进程下次读到供应商消失、同名引用换来源时也能注销旧凭据。
type ProviderSources = HashMap<String, Option<String>>;

thread_local! {
    static IN_STORE_OPERATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    // 同步引用或整理凭据时可能要读 officialAccountRef 指向的登录资料。嵌套只解析，避免递归（#3343）。
    static READING_STORE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct StoreGuard {
    store: GatewayStore,
    file: Option<crate::settings::SettingsFileLock>,
    providers: std::sync::MutexGuard<'static, ProviderSources>,
}

impl Drop for StoreGuard {
    fn drop(&mut self) {
        IN_STORE_OPERATION.set(false);
    }
}

impl StoreGuard {
    /// 读到的配置和成功写出的编辑按同一把锁的顺序进入 Key 池。只在配置层登记，
    /// 请求手里的过期副本不能把已删除或替换的 Key 注册回来。
    fn publish(&mut self, settings: &GatewaySettings) {
        // 空引用留在配置里供以后恢复，但旧请求不得再用之前的连接。只在失去连接时注销一次。
        let connected = settings.providers.iter().filter(|provider| {
            provider.linked_codex_relay.is_none() || super::codex_link::has_connection(provider)
        });
        let sources: ProviderSources = connected
            .clone()
            .map(|provider| (provider.relay.id.clone(), provider.linked_codex_relay.clone()))
            .collect();
        for (id, old_link) in self.providers.iter() {
            if sources
                .get(id)
                .is_none_or(|link| old_link.is_some() && link != old_link)
            {
                super::key_pool::remove_provider(id);
                super::quota::forget(id);
                super::speed::forget(id);
            }
        }
        *self.providers = sources;
        for provider in connected {
            super::key_pool::register_provider_in(
                provider,
                Some((&self.store, settings.key_policy.disable_on_auth_error)),
            );
        }
    }
}

impl Default for GatewayStore {
    fn default() -> Self {
        Self {
            path: Self::default_path(),
        }
    }
}

impl GatewaySettings {
    /// 并入拓展声明的模型供应商（不落盘）：来源记为 `extension:<拓展 id>`，与已有供应商同 id 时以已有的为准，
    /// 拓展写了 `override: true` 时顶替已有的（位置不变）。
    /// 只在构建 Agent 的模型资料与网关路由这些只读的地方调用，不要在读-改-写里用，免得写进 gateway.json。
    ///
    /// 网关每个请求都会走到这里：扫描结果缓存 3 秒，拓展配置变化时立即刷新。
    pub fn with_extension_providers(self) -> Self {
        type Cached = (
            std::time::Instant,
            PathBuf,
            Option<Vec<u8>>,
            Vec<(String, crate::user_scripts::ExtensionProvider)>,
        );
        static CACHE: std::sync::Mutex<Option<Cached>> = std::sync::Mutex::new(None);
        let manager = crate::user_scripts::default_user_script_manager();
        let config_path = manager.config_path().to_path_buf();
        let revision = std::fs::read(&config_path).ok();
        let providers = {
            let mut cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            match cache.as_ref() {
                Some((at, path, cached_revision, list))
                    if at.elapsed() < std::time::Duration::from_secs(3)
                        && path == &config_path && cached_revision == &revision => list.clone(),
                _ => {
                    let list = manager
                        .enabled_extension_providers()
                        .unwrap_or_default();
                    *cache = Some((std::time::Instant::now(), config_path, revision, list.clone()));
                    list
                }
            }
        };
        self.merge_extension_providers(providers)
    }

    pub fn with_extension_providers_from(self, manager: &crate::user_scripts::UserScriptManager) -> Self {
        let providers = manager.enabled_extension_providers().unwrap_or_default();
        self.merge_extension_providers(providers)
    }

    fn merge_extension_providers(mut self, providers: Vec<(String, crate::user_scripts::ExtensionProvider)>) -> Self {
        for (extension, mut provider) in providers {
            let existing = self.providers.iter().position(|existing| existing.relay.id == provider.id);
            if existing.is_some() && !provider.override_existing {
                continue;
            }
            if provider.discover_models {
                for model in discovered_extension_models(&provider) {
                    if !provider.models.contains(&model) {
                        provider.models.push(model);
                    }
                }
            }
            let relay = RelayProfile {
                id: provider.id.clone(),
                name: provider.name.clone(),
                gateway_key_scope: Some(format!("extension:{extension}/{}", provider.id)),
                base_url: provider.base_url.clone(),
                api_key: provider.api_key.clone(),
                no_auth: provider.api_key.is_empty(),
                protocol: match provider.protocol.as_str() {
                    "chat" => crate::settings::RelayProtocol::ChatCompletions,
                    "anthropic" => crate::settings::RelayProtocol::AnthropicMessages,
                    "gemini" => crate::settings::RelayProtocol::Gemini,
                    _ => crate::settings::RelayProtocol::Responses,
                },
                model: provider.models.first().cloned().unwrap_or_default(),
                model_list: provider.models.join("\n"),
                ..RelayProfile::default()
            };
            let entry = GatewayProvider::new(relay, &format!("extension:{extension}"));
            match existing {
                Some(index) => self.providers[index] = entry,
                None => self.providers.push(entry),
            }
        }
        self
    }
}

/// 拓展供应商从上游拉到的模型：供应商 id + 地址 → (拉取时间, 模型)。过期就在后台重拉，这次先用旧的。
type DiscoveredModels = std::collections::HashMap<String, (std::time::Instant, Vec<String>)>;
static DISCOVERED_MODELS: std::sync::LazyLock<std::sync::Mutex<DiscoveredModels>> = std::sync::LazyLock::new(Default::default);
static DISCOVERED_MODELS_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const DISCOVERY_TTL: std::time::Duration = std::time::Duration::from_secs(600);

pub(crate) fn discovered_models_revision() -> u64 {
    DISCOVERED_MODELS_REVISION.load(std::sync::atomic::Ordering::Relaxed)
}

fn discovered_extension_models(provider: &crate::user_scripts::ExtensionProvider) -> Vec<String> {
    let key = format!("{}|{}", provider.id, provider.base_url);
    let (models, stale) = {
        let mut cache = DISCOVERED_MODELS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match cache.get(&key) {
            Some((at, models)) => (models.clone(), at.elapsed() > DISCOVERY_TTL),
            None => {
                // 先占位，免得并发请求各拉一遍。
                cache.insert(key.clone(), (std::time::Instant::now(), Vec::new()));
                (Vec::new(), true)
            }
        }
    };
    if stale {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let relay = RelayProfile {
                id: provider.id.clone(),
                base_url: provider.base_url.clone(),
                api_key: provider.api_key.clone(),
                no_auth: provider.api_key.is_empty(),
                protocol: match provider.protocol.as_str() {
                    "chat" => crate::settings::RelayProtocol::ChatCompletions,
                    "anthropic" => crate::settings::RelayProtocol::AnthropicMessages,
                    "gemini" => crate::settings::RelayProtocol::Gemini,
                    _ => crate::settings::RelayProtocol::Responses,
                },
                ..RelayProfile::default()
            };
            DISCOVERED_MODELS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).entry(key.clone()).and_modify(|entry| entry.0 = std::time::Instant::now());
            handle.spawn(async move {
                match crate::gateway::model_sync::upstream_models(&relay).await {
                    Ok(models) => {
                        let mut cache = DISCOVERED_MODELS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        if cache.get(&key).is_none_or(|(_, previous)| previous != &models) {
                            DISCOVERED_MODELS_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        cache.insert(key, (std::time::Instant::now(), models));
                    }
                    Err(error) => {
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "extension_providers.discover_failed",
                            serde_json::json!({ "provider": relay.id, "error": format!("{error:#}") }),
                        );
                    }
                }
            });
        }
    }
    models
}

impl GatewayStore {
    pub fn default_path() -> PathBuf {
        #[cfg(test)]
        if let Some(path) = TEST_PATH.with(|path| path.borrow().clone()) {
            return path;
        }
        crate::paths::default_app_state_dir().join(STORE_FILE)
    }

    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// 读状态；文件不存在或为空视作全部关闭。
    ///
    /// Codex 直连供应商的引用在这里同步（见 [`crate::gateway::codex_link::sync`]）：有新引用、旧复制品转成引用
    /// 或引用被去掉时顺手写回，id 从此固定。读取和发布凭据共用写锁，防止较慢的旧读取覆盖新的映射。
    /// 文件还不存在时不为此新建（没用过本地服务的不多出一个文件），引用照样现算。
    pub fn load(&self) -> anyhow::Result<GatewaySettings> {
        // 查询官方登录引用、编辑回调等可能在持锁期间嵌套读。只返回磁盘视图，交给外层发布。
        if IN_STORE_OPERATION.get() {
            return read_store(&self.path).map(|(settings, _)| settings);
        }
        let mut guard = self.lock_store(false)?;
        let settings = if guard.file.is_some() {
            let (settings, report) = read_store(&self.path)?;
            if report.changed && self.path.is_file() {
                write_store(&self.path, &settings)?;
            }
            settings
        } else {
            // 首次只读不创建目录。另一个进程此时可能开始写入，不在锁外重读或回写。
            resolve_store(&self.path, GatewayBackup::default(), None)?.0
        };
        guard.publish(&settings);
        if self.path == Self::default_path() {
            crate::gateway::capture::set_enabled(settings.body_capture);
            crate::gateway::otlp::configure(&settings.otlp);
        }
        Ok(settings)
    }

    /// 与增删 Key 共用写锁，避免解析完 primary 后凭据列表发生变化。临时状态只写入内存。
    pub fn set_key_temporarily_disabled(
        &self,
        relay_id: &str,
        key_id: &str,
        disabled: bool,
    ) -> anyhow::Result<()> {
        let mut guard = self.lock()?;
        let (settings, _) = read_store(&self.path).context("读取本地服务配置失败")?;
        guard.publish(&settings);
        let provider = settings
            .provider(relay_id)
            .with_context(|| format!("供应商不存在：{relay_id}"))?;
        if !guard.providers.contains_key(relay_id) {
            anyhow::bail!("这个 Key 已经不在了，刷新后再试");
        }
        let runtime_id = super::key_pool::resolve_runtime_key_id(&provider.relay, key_id)
            .context("这个 Key 已经不在了，刷新后再试")?;
        super::key_pool::set_key_manually_disabled(relay_id, &runtime_id, disabled);
        Ok(())
    }

    /// 只修改 Codex 的自动组排序偏好，不改变接入状态或共享池的持久顺序。
    pub fn set_subscription_reset_priority(&self, enabled: bool) -> anyhow::Result<()> {
        self.update(|gateway| {
            let codex = gateway.bindings.entry(ToolId::Codex.as_str().to_string()).or_default();
            codex.subscription_reset_priority = enabled;
            Ok(())
        })?;
        Ok(())
    }

    pub fn save(&self, settings: &GatewaySettings) -> anyhow::Result<()> {
        let mut guard = self.lock()?;
        self.save_locked(&mut guard, settings)
    }

    /// 恢复到新设备时，要等 settings.json 提交后再解析本机直连引用。
    pub(crate) fn restore_backup(
        &self,
        backup: Value,
        expected: Option<Vec<u8>>,
        published: &crate::settings::BackendSettings,
    ) -> anyhow::Result<()> {
        let mut guard = self.lock()?;
        let current = match fs::read(&self.path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !self.path.is_symlink() => None,
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(current == expected, "备份后 gateway.json 已变更，请重新恢复");
        let local = parse_store(&self.path)?;
        let replace_providers = backup.get("providers").is_some();
        let mut backup = GatewayBackup::from_value(backup)?;
        if !replace_providers {
            backup.settings.providers = local.settings.providers.clone();
            backup.snapshots = local.snapshots;
        }
        let (mut settings, _) = resolve_store(&self.path, backup, Some(&published.relay_profiles))?;
        let previous = local.settings;
        if let Some(reference) = crate::native_auth::selection_account_ref(published) {
            let prior = previous.credential(reference);
            let restored = settings.credential(reference);
            anyhow::ensure!(
                prior.zip(restored).is_some_and(|(prior, next)| {
                    crate::native_auth::can_select_native_login(&next.auth_contents)
                        && crate::native_auth::same_account(&prior.auth_contents, &next.auth_contents)
                }),
                "快照无法保留本机已选择的原生登录账号，请先更改登录选择再恢复网关"
            );
        }
        for provider in &mut settings.providers {
            let Some(prior) = previous.provider(&provider.relay.id) else {
                continue;
            };
            for (key, generation) in &prior.extra {
                let Some(slot) = crate::native_auth::projection_key_slot(key) else {
                    continue;
                };
                let accounts = prior.relay.account_auth(slot).zip(provider.relay.account_auth(slot));
                if accounts.is_some_and(|(old, new)| crate::native_auth::same_account(old, new)) {
                    provider.extra.insert(key.clone(), generation.clone());
                }
            }
        }
        // 连接令牌、接入前的文件和本机授权与这台设备绑定，不能从别的设备恢复。
        settings.bindings = previous.bindings;
        settings.local_login_discovery = previous.local_login_discovery;
        settings.body_capture = previous.body_capture;
        settings.otlp = previous.otlp;
        settings.restore_on_exit = previous.restore_on_exit;
        settings.restored_at_exit = previous.restored_at_exit;
        settings.lightweight_on_close = previous.lightweight_on_close;
        settings.tray_panel = previous.tray_panel;
        settings.redaction = previous.redaction;
        write_store(&self.path, &settings)?;
        self.publish_locked(&mut guard, &settings);
        Ok(())
    }

    fn save_locked(&self, guard: &mut StoreGuard, settings: &GatewaySettings) -> anyhow::Result<()> {
        write_store(&self.path, settings)?;
        // 整份导入可能只有 auth / config，api_key 字段本身不序列化。登记实际能读回的凭据。
        let (stored, _) = read_store(&self.path)?;
        self.publish_locked(guard, &stored);
        Ok(())
    }

    fn publish_locked(&self, guard: &mut StoreGuard, settings: &GatewaySettings) {
        guard.publish(settings);
        super::key_pool::notify_limits_changed();
        if self.path == Self::default_path() {
            crate::gateway::capture::set_enabled(settings.body_capture);
            crate::gateway::otlp::configure(&settings.otlp);
        }
    }

    /// 带锁的读-改-写：不同进程对同一个文件的 `update` 依次进行，后台任务（检查模型、
    /// 刷新登录 token）与界面命令同时改时不会互相覆盖。`edit` 出错时不写盘；改完和读到的
    /// 一样时也不写盘。返回改后的状态与 `edit` 的返回值。
    ///
    /// `edit` 里可以读取已落盘的配置，嵌套写入会返回错误。
    pub fn update<T>(
        &self,
        edit: impl FnOnce(&mut GatewaySettings) -> anyhow::Result<T>,
    ) -> anyhow::Result<(GatewaySettings, T)> {
        let mut guard = self.lock()?;
        let (before, report) = read_store(&self.path)?;
        // 先同步已经落盘的状态，包括来自其他进程的直连变更。编辑成功后才发布新凭据。
        guard.publish(&before);
        let mut settings = before.clone();
        let value = edit(&mut settings)?;
        reconcile_credential_settings(&before, &mut settings);
        let codex = ToolId::Codex.as_str();
        if let Some(previous) = before.active_binding(&ToolId::Codex)
            && let Some(binding) = settings.active_binding(&ToolId::Codex)
            && (before.providers != settings.providers
                || before.groups_for(codex) != settings.groups_for(codex)
                || previous.pool_exclude != binding.pool_exclude)
        {
            // 只看 Codex 自己的路由组（#2972）。
            let retired: Vec<_> = {
                let (old_view, new_view) = (before.for_agent(&ToolId::Codex), settings.for_agent(&ToolId::Codex));
                super::route::codex_binding_models(&old_view, previous)
                    .into_iter()
                    .filter(|model| super::route::codex_model_available(&old_view, previous, model)
                        && !super::route::codex_model_available(&new_view, binding, model))
                    .map(|model| model.to_ascii_lowercase())
                    .collect()
            };
            settings.bindings.get_mut(ToolId::Codex.as_str()).unwrap().known_models.extend(retired);
        }
        // 引用同步出的变化（新引用、转换、去掉）也要写回，哪怕这次编辑本身什么都没改。
        if settings != before || report.changed {
            write_store(&self.path, &settings)?;
            if settings.providers != before.providers || settings.key_policy != before.key_policy {
                guard.publish(&settings);
            }
            super::key_pool::notify_limits_changed();
        }
        if self.path == Self::default_path() {
            crate::gateway::capture::set_enabled(settings.body_capture);
            crate::gateway::otlp::configure(&settings.otlp);
        }
        Ok((settings, value))
    }

    /// 进程内按路径串行发布凭据，跨进程用稳定的旁路锁覆盖读取、引用同步和原子替换。
    /// 云恢复先锁 settings 再锁 gateway，持锁时同步直连资料只能读 settings。
    fn lock(&self) -> anyhow::Result<StoreGuard> {
        self.lock_store(true)
    }

    fn lock_store(&self, create: bool) -> anyhow::Result<StoreGuard> {
        anyhow::ensure!(!IN_STORE_OPERATION.get(), "不能在网关配置事务中再次写入网关配置");
        let providers = self
            .lock_cell()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let file = if create || self.path.try_exists()? || self.path.with_extension("json.lock").try_exists()? {
            Some(crate::settings::lock_json_file(&self.path).context("获取网关配置写锁失败")?)
        } else {
            None
        };
        IN_STORE_OPERATION.set(true);
        Ok(StoreGuard { store: self.clone(), file, providers })
    }

    fn lock_cell(&self) -> &'static Mutex<ProviderSources> {
        static LOCKS: OnceLock<Mutex<HashMap<PathBuf, &'static Mutex<ProviderSources>>>> =
            OnceLock::new();
        let mut locks = LOCKS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks
            .entry(self.path.clone())
            // 每个路径只泄漏一把锁，进程里用到的 gateway.json 路径屈指可数。
            .or_insert_with(|| Box::leak(Box::new(Mutex::default())))
    }
}

#[cfg(test)]
thread_local! {
    static TEST_PATH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct GatewayPathTestScope(Option<PathBuf>);

#[cfg(test)]
impl GatewayPathTestScope {
    pub(crate) fn new(directory: &Path) -> Self {
        Self(TEST_PATH.with(|path| path.replace(Some(directory.join(STORE_FILE)))))
    }
}

#[cfg(test)]
impl Drop for GatewayPathTestScope {
    fn drop(&mut self) {
        TEST_PATH.with(|path| path.replace(self.0.take()));
    }
}

/// 单项增删、替换和整表编辑都在写盘前迁移持久设置。
fn reconcile_credential_settings(before: &GatewaySettings, settings: &mut GatewaySettings) {
    let previous: HashMap<_, _> = before
        .providers
        .iter()
        .map(|provider| (provider.relay.id.as_str(), &provider.relay))
        .collect();
    for provider in &mut settings.providers {
        let relay = &provider.relay;
        let Some(&old) = previous.get(relay.id.as_str()) else {
            continue;
        };
        if (old.api_keys == relay.api_keys && old.api_key == relay.api_key)
            || !super::apply::manages_api_keys(old)
            || !super::apply::manages_api_keys(relay)
        {
            continue;
        }
        let keys = super::credentials::api_keys(old);
        if keys == super::credentials::api_keys(relay) {
            continue;
        }
        super::credentials::reconcile_api_key_settings(&keys, relay, &mut provider.credentials);
        super::credentials::ensure_enabled_credential(provider);
    }
}

/// 读 gateway.json，并按 settings.json 同步 Codex 直连供应商的引用（见 [`crate::gateway::codex_link::sync`]）。
/// 读 gateway.json 只有这一个入口，所以路由、模型列表、Agent 配置、界面拿到的都是直连供应商的现值。
fn read_store(path: &Path) -> anyhow::Result<(GatewaySettings, crate::gateway::codex_link::SyncReport)> {
    resolve_store(path, parse_store(path)?, None)
}

fn resolve_store(
    path: &Path,
    backup: GatewayBackup,
    published: Option<&[RelayProfile]>,
) -> anyhow::Result<(GatewaySettings, crate::gateway::codex_link::SyncReport)> {
    let GatewayBackup { mut settings, snapshots } = backup;
    if READING_STORE.replace(true) {
        return Ok((settings, Default::default()));
    }
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            READING_STORE.set(false);
        }
    }
    let _reset = Reset;
    let loaded;
    let profiles = if let Some(profiles) = published {
        Some(profiles)
    } else {
        loaded = super::codex_link::codex_profiles_for(path);
        loaded.as_deref().map(Vec::as_slice)
    };
    let mut report = profiles
        .map(|profiles| super::codex_link::sync_with_snapshots(&mut settings, profiles, &snapshots))
        .unwrap_or_default();
    report.changed |= normalize_providers(&mut settings);
    // 引用记录的兼容快照（#3358）缺了或过期了（在 Codex 里改过连接资料）：顺手写回刷新。
    // 只在这次真按 settings.json 同步过时判断，没读到 settings.json 时不动快照。
    if profiles.is_some()
        && !report.changed
        && crate::gateway::codex_link::stale_snapshots(&settings, &snapshots)
    {
        report.changed = true;
    }
    Ok((settings, report))
}

/// 磁盘和云同步共用迁移路径，兼容快照只用于比对旧凭据。
#[derive(Default)]
pub(crate) struct GatewayBackup {
    settings: GatewaySettings,
    snapshots: BTreeMap<String, Value>,
}

impl GatewayBackup {
    pub(crate) fn from_value(mut value: Value) -> anyhow::Result<Self> {
        let snapshots = super::codex_link::take_snapshots(&mut value);
        let settings = GatewaySettings::deserialize(&value)?;
        Ok(migrate_gateway(settings, snapshots))
    }
}

fn parse_store(path: &Path) -> anyhow::Result<GatewayBackup> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Default::default());
        }
        Err(error) => return Err(error).with_context(|| format!("无法读取 {}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(Default::default());
    }
    if text.contains("\"linkedCodexRelay\"") {
        let value: Value =
            serde_json::from_str(&text).with_context(|| format!("无法解析 {}", path.display()))?;
        return GatewayBackup::from_value(value).with_context(|| format!("无法解析 {}", path.display()));
    }
    let settings = serde_json::from_str(&text).with_context(|| format!("无法解析 {}", path.display()))?;
    Ok(migrate_gateway(settings, BTreeMap::new()))
}

fn migrate_gateway(mut settings: GatewaySettings, snapshots: BTreeMap<String, Value>) -> GatewayBackup {
    // 版本 4 之前只有发布前的开发版，`restoreOnExit` 总会写出来，是当时的默认值（开）而不是用户选的：
    // 统一迁移成关；用户想要，再打开一次即可（之后的文件是版本 4，不再迁移）。
    if settings.version < 4 {
        settings.restore_on_exit = false;
    }
    // 版本 2 的 `autoModels: false` 是那时「多家自动切换」的默认值；自动建组改成默认开以后统一迁移成开。
    if settings.version < 3 {
        settings.auto_models = true;
    }
    // 旧版只有一个全局生图模型，当时只有 Codex 会发生图请求：迁移成 Codex 的。
    let legacy_image = std::mem::take(&mut settings.image_model);
    if !legacy_image.trim().is_empty() {
        settings
            .image_models
            .entry(ToolId::Codex.as_str().to_string())
            .or_insert(legacy_image);
    }
    GatewayBackup { settings, snapshots }
}

fn normalize_providers(settings: &mut GatewaySettings) -> bool {
    let mut repaired = false;
    // 地址、默认模型、Key 落盘时存在 config / auth 文本里，读回来要像 settings.json 一样还原出来。
    for provider in &mut settings.providers {
        let mut normalized = provider.relay.clone();
        // 登录型供应商只从账号资料恢复 token。通用归一化会把选中的命名 Key 写进 auth，
        // 切换认证方式时不能让遗留的 Key 覆盖账号凭据。
        if !normalized.api_keys.is_empty()
            && super::accounts::relay_account_kind(&normalized).is_some()
        {
            normalized.api_keys.clear();
            normalized.active_api_key_id.clear();
        }
        if crate::relay_config::normalize_relay_profile_for_storage(&mut normalized).is_ok() {
            provider.relay = normalized;
        }
        crate::gateway::opencode::normalize_deepseek_reasoning_metadata(&mut provider.relay);
        crate::gateway::opencode::normalize_hy4_reasoning_metadata(&mut provider.relay);
        // 导入或手写 `[1M]` 带进上游配置的窗口，收进网关自己的按模型窗口。
        provider.adopt_relay_windows();
        if provider.linked_codex_relay.is_some() {
            // 同步时已按旧快照匹配。未能读取直连配置时，不能拿空引用修复凭据。
            if !super::codex_link::has_connection(provider) {
                continue;
            }
        } else {
            repaired |= super::credentials::reconcile_api_key_settings(
                &[],
                &provider.relay,
                &mut provider.credentials,
            );
        }
        if crate::gateway::credentials::ensure_enabled_credential(provider) {
            repaired = true;
        }
    }
    resolve_provider_proxies(settings);
    repaired
}

pub(super) fn resolve_provider_proxies(settings: &mut GatewaySettings) {
    let valid_profiles: std::collections::BTreeSet<String> = settings
        .proxy_profiles
        .iter()
        .map(|profile| profile.id.clone())
        .collect();
    for provider in &mut settings.providers {
        if crate::relay_proxy::is_direct_proxy(&provider.proxy_profile_id) {
            provider.proxy_profile_id = "direct".to_string();
        }
        if !provider.proxy_profile_id.is_empty()
            && !crate::relay_proxy::is_direct_proxy(&provider.proxy_profile_id)
            && !valid_profiles.contains(&provider.proxy_profile_id)
        {
            provider.proxy_profile_id.clear();
        }
    }
    let resolved: Vec<(Option<String>, Option<String>)> = settings
        .providers
        .iter()
        .map(|provider| {
            let proxy = settings.effective_proxy_for_provider(provider);
            let no_proxy = settings
                .proxy_profile_by_id(&provider.proxy_profile_id)
                .map(|profile| profile.no_proxy.clone())
                .filter(|value| !value.trim().is_empty());
            (proxy, no_proxy)
        })
        .collect();
    for (provider, (proxy, no_proxy)) in settings.providers.iter_mut().zip(resolved) {
        provider.relay.gateway_proxy = proxy;
        provider.relay.gateway_proxy_no_proxy = no_proxy;
    }
}

fn write_store(path: &Path, settings: &GatewaySettings) -> anyhow::Result<()> {
    if let Some(scope) = &settings.group_scope {
        anyhow::bail!(
            "内部错误：按 Agent（{}）视角换过路由组的网关设置只能读，不能存回 gateway.json",
            scope.agent
        );
    }
    let mut settings = settings.clone();
    for provider in &mut settings.providers {
        if crate::relay_proxy::is_direct_proxy(provider.proxy_profile_id.trim()) {
            provider.proxy_profile_id = "direct".to_string();
        }
        provider.relay.gateway_proxy = None;
    }
    settings.version = STORE_VERSION;
    settings.app_version = crate::version::VERSION.to_string();
    let existed = path.is_file();
    let mut value = serde_json::to_value(&settings)?;
    // 磁盘上原有的、这一版不认识的取值（供应商配置里的新字段、枚举的新选项）照原样带回去。
    if let Some(old) = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    {
        preserve_raw_unknowns(&mut value, &old);
    }
    // 引用 Codex 直连供应商的：连接资料以 settings.json 为准，这里照旧版格式留一份兼容快照（整份 relay、
    // 窗口、阈值），不认识 `linkedCodexRelay` 的旧版降级后照样能发请求（#3358）。本版只据此匹配旧凭据设置。
    // 没填上连接资料的（暂时不能共享、这次没读到 settings.json）只写引用本身。
    if let Some(providers) = value.get_mut("providers").and_then(Value::as_array_mut) {
        for (provider, record) in providers.iter_mut().zip(&settings.providers) {
            if crate::gateway::codex_link::is_link_record(provider)
                && !crate::gateway::codex_link::has_connection(record)
            {
                crate::gateway::codex_link::strip_for_storage(provider);
            }
        }
    }
    let mut text = serde_json::to_string_pretty(&value)?;
    text.push('\n');
    crate::settings::atomic_write_secret(path, text.as_bytes())
        .with_context(|| format!("无法写入 {}", path.display()))?;
    // 里面有本地 token：新建的文件只给本人读写。
    if !existed {
        set_private(path)?;
    }
    // 只维护已经启用过的绑定库，写配置成功后再清除失效成员。清理错误不能阻断设置保存。
    super::route::sticky_store::prune(path, &settings);
    Ok(())
}

/// 结构体自己的未知字段由 `extra` 保留；这里补上两类 `extra` 管不到的：
/// - 供应商的 `relay`（[`RelayProfile`]，与直连模式共用的结构）里不认识的字段；
/// - 枚举字段里不认识的取值：读的时候按默认值处理了，只要还是默认值（用户没改过）就写回原值。
fn preserve_raw_unknowns(new: &mut Value, old: &Value) {
    // 供应商：按 `relay.id` 对上。
    let old_providers = old.get("providers").and_then(Value::as_array);
    if let (Some(providers), Some(old_providers)) = (
        new.get_mut("providers").and_then(Value::as_array_mut),
        old_providers,
    ) {
        for provider in providers {
            let Some(id) = provider.pointer("/relay/id").and_then(Value::as_str) else {
                continue;
            };
            let Some(old_relay) = old_providers
                .iter()
                .find(|old| old.pointer("/relay/id").and_then(Value::as_str) == Some(id))
                .and_then(|old| old.get("relay"))
                .and_then(Value::as_object)
            else {
                continue;
            };
            let Some(relay) = provider.get_mut("relay").and_then(Value::as_object_mut) else {
                continue;
            };
            for (key, value) in old_relay {
                if !relay.contains_key(key)
                    && !crate::settings::RELAY_PROFILE_KNOWN_FIELDS.contains(&key.as_str())
                {
                    relay.insert(key.clone(), value.clone());
                }
            }
        }
    }
    // 模型组：按 `id` 对上。
    let old_groups = old.get("groups").and_then(Value::as_array);
    if let (Some(groups), Some(old_groups)) = (
        new.get_mut("groups").and_then(Value::as_array_mut),
        old_groups,
    ) {
        for group in groups {
            let id = group.get("id").cloned();
            let Some(old_group) = old_groups.iter().find(|old| old.get("id") == id.as_ref()) else {
                continue;
            };
            keep_unknown_enum::<GroupMode>(group, old_group, "mode");
            keep_unknown_enum::<GroupSticky>(group, old_group, "sticky");
        }
    }
    // 各 Agent 的路由组：先按同一个 Agent 原来的那份对，没有再按共用的那份对（刚从共用复制出来的）。
    if let Some(agent_groups) = new.get_mut("agentGroups").and_then(Value::as_object_mut) {
        for (agent, groups) in agent_groups {
            let Some(groups) = groups.as_array_mut() else {
                continue;
            };
            let own = old.pointer(&format!("/agentGroups/{agent}")).and_then(Value::as_array);
            for group in groups {
                let id = group.get("id").cloned();
                let Some(old_group) = own
                    .into_iter()
                    .chain(old_groups)
                    .flatten()
                    .find(|old| old.get("id") == id.as_ref())
                else {
                    continue;
                };
                keep_unknown_enum::<GroupMode>(group, old_group, "mode");
                keep_unknown_enum::<GroupSticky>(group, old_group, "sticky");
            }
        }
    }
    if let (Some(bindings), Some(old_bindings)) = (
        new.get_mut("bindings").and_then(Value::as_object_mut),
        old.get("bindings").and_then(Value::as_object),
    ) {
        for (agent, binding) in bindings {
            if let Some(old_binding) = old_bindings.get(agent) {
                keep_unknown_enum::<UnknownModelPolicy>(binding, old_binding, "unknownModel");
            }
        }
    }
    if let (Some(policy), Some(old_policy)) = (new.get_mut("keyPolicy"), old.get("keyPolicy")) {
        keep_unknown_enum::<KeyRotationMode>(policy, old_policy, "mode");
    }
}

/// `old[key]` 是这一版认不出的取值、`new[key]` 还是默认值时，写回原值。
fn keep_unknown_enum<T>(new: &mut Value, old: &Value, key: &str)
where
    T: DeserializeOwned + Serialize + Default,
{
    let Some(old_value) = old.get(key) else {
        return;
    };
    if serde_json::from_value::<T>(old_value.clone()).is_ok() {
        return;
    }
    let default = serde_json::to_value(T::default()).unwrap_or(Value::Null);
    if let Some(object) = new.as_object_mut()
        && object.get(key).is_none_or(|value| *value == default)
    {
        object.insert(key.to_string(), old_value.clone());
    }
}

#[cfg(unix)]
pub(super) fn set_private(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("无法设置权限 {}", path.display()))
}

#[cfg(not(unix))]
pub(super) fn set_private(_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// 名字 → 短名：小写，空白、`_`、`/` 换成 `-`，去掉首尾 `-`；空了用 `unnamed`。
pub fn slugify(name: &str) -> String {
    let mut slug = String::new();
    for ch in name.trim().to_lowercase().chars() {
        if ch.is_whitespace() || ch == '_' || ch == '/' {
            if !slug.ends_with('-') {
                slug.push('-');
            }
        } else {
            slug.push(ch);
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "unnamed".to_string()
    } else {
        slug.to_string()
    }
}

/// 为 Agent 签发一个新的本地 token。
pub fn new_client_token(agent: &ToolId) -> String {
    format!(
        "{CLIENT_TOKEN_PREFIX}{}-{}",
        agent.as_str(),
        uuid::Uuid::new_v4().simple()
    )
}

/// 常量时间比较，避免按响应时间猜 token。
pub fn token_matches(expected: &str, provided: &str) -> bool {
    let expected = expected.as_bytes();
    let provided = provided.as_bytes();
    if expected.is_empty() || expected.len() != provided.len() {
        return false;
    }
    expected
        .iter()
        .zip(provided)
        .fold(0_u8, |diff, (left, right)| diff | (left ^ right))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_global_image_model_moves_to_codex() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("gateway.json");
        fs::write(&path, r#"{ "version": 3, "imageModel": "jo/gpt-image-2" }"#).unwrap();
        let store = GatewayStore::at(path.clone());
        let settings = store.load().unwrap();
        assert_eq!(settings.image_model_for(&ToolId::Codex), "jo/gpt-image-2");
        assert_eq!(settings.image_model_for(&ToolId::Grok), "");
        assert!(settings.inline_image_urls_for(&ToolId::Codex));
        store.save(&settings).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("\"imageModel\""), "旧字段不再写：{text}");
        assert!(text.contains("\"imageModels\""), "{text}");
    }

    #[test]
    fn codex_image_switch_preserves_target_and_does_not_disable_other_agents() {
        let mut settings = GatewaySettings::default();
        settings.image_models.insert("codex".into(), "a/model".into());
        settings.codex_image_disabled = true;
        let mut saved: GatewaySettings = serde_json::from_value(serde_json::to_value(settings).unwrap()).unwrap();
        assert_eq!(saved.image_model_for(&ToolId::Codex), "off");
        assert_eq!(saved.image_model_for(&ToolId::Grok), "");
        saved.codex_image_disabled = false;
        assert_eq!(saved.image_model_for(&ToolId::Codex), "a/model");
    }

    #[test]
    fn array_shaped_top_level_image_models_does_not_break_parse() {
        // 历史上出现过顶层 imageModels 被写成数组（值是模型名列表）的坏文件：
        // 读侧期望 BTreeMap<String,String>，serde 报 "invalid type: sequence,
        // expected a map"，整份 gateway.json 解析失败 → 网关 503 且无法自愈
        // （update/save 先 read_store，读坏就写不回去）。用 lenient 反序列化兜底：
        // 数组型 imageModels 落成空 map，文件照常解析，下次保存自动清干净。
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("gateway.json");
        fs::write(
            &path,
            r#"{ "version": 4, "imageModels": ["glm-5.3", "glm-5-turbo", "glm-5.3-flash"] }"#,
        )
        .unwrap();
        let store = GatewayStore::at(path.clone());
        let settings = store.load().unwrap();
        assert!(
            settings.image_models.is_empty(),
            "数组型 imageModels 被丢弃成空 map：{:?}",
            settings.image_models
        );
        // 自愈：保存后坏数组不再写回（空 map 不落盘）。
        store.save(&settings).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("[\"glm-5.3\""), "坏数组不应写回：{text}");
    }

    #[test]
    fn missing_file_reads_as_all_disabled() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let settings = store.load().unwrap();
        assert!(!settings.any_enabled());
        assert!(settings.tray_panel, "托盘快捷面板默认开");
        let old: GatewaySettings = serde_json::from_str("{}").unwrap();
        assert!(old.tray_panel, "旧文件没有这个字段时也是开");
        assert!(!settings.lightweight_on_close, "关窗进入轻量模式默认关（opt-in）");
        assert!(!old.lightweight_on_close, "旧文件没有这个字段时也是关");
        assert!(settings.active_binding(&ToolId::Claude).is_none());
    }

    #[test]
    fn round_trip_keeps_bindings_and_writes_version() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut settings = GatewaySettings::default();
        settings.bindings.insert(
            "claude".to_string(),
            AgentBinding {
                enabled: true,
                model: "deepseek-v4-pro".to_string(),
                token: new_client_token(&ToolId::Claude),
                ..AgentBinding::default()
            },
        );
        store.save(&settings).unwrap();
        let text = std::fs::read_to_string(&store.path).unwrap();
        assert!(text.contains("\"version\": 4"), "{text}");
        assert!(
            text.contains(&format!("\"appVersion\": \"{}\"", crate::version::VERSION)),
            "记下写文件的版本：{text}"
        );
        let loaded = store.load().unwrap();
        assert_eq!(loaded.bindings, settings.bindings);
        assert!(loaded.any_enabled());
    }

    #[test]
    fn subscription_reset_priority_round_trips_only_on_codex_binding() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut settings = GatewaySettings::default();
        let codex = settings.bindings.entry("codex".into()).or_default();
        codex.model = "reset-model".into();
        codex.pool_exclude.push("excluded".into());
        settings.bindings.entry("claude".into()).or_default().enabled = true;
        store.save(&settings).unwrap();
        assert!(!store.load().unwrap().bindings["codex"].subscription_reset_priority);
        for enabled in [true, false] {
            store.set_subscription_reset_priority(enabled).unwrap();
            let loaded = store.load().unwrap();
            settings.bindings.get_mut("codex").unwrap().subscription_reset_priority = enabled;
            assert_eq!(loaded.bindings, settings.bindings);
            let payload = serde_json::to_value(&loaded).unwrap();
            assert_eq!(
                payload.pointer("/bindings/codex/subscriptionResetPriority").and_then(Value::as_bool),
                enabled.then_some(true),
            );
        }
    }

    #[test]
    fn declared_models_strip_window_suffix_and_dedupe() {
        let binding = AgentBinding {
            model: "deepseek-v4-pro[1M]".to_string(),
            extra_models: vec!["deepseek-v4-pro".to_string(), "glm-5.3".to_string()],
            claude_roles: ClaudeRoleModels {
                haiku: "deepseek-v4-flash".to_string(),
                ..ClaudeRoleModels::default()
            },
            ..AgentBinding::default()
        };
        assert_eq!(
            binding.declared_models(),
            vec!["deepseek-v4-pro", "deepseek-v4-flash", "glm-5.3"]
        );
    }

    #[test]
    fn older_files_with_codex_references_still_load() {
        // 早期版本把绑定指向 Codex 的供应商 / 聚合，现在这些字段直接忽略。
        let text = r#"{"version":1,"bindings":{"claude":{"enabled":true,"target":{"kind":"group","id":"x"},"model":"m","token":"t"}},"pool":["a"]}"#;
        let settings: GatewaySettings = serde_json::from_str(text).unwrap();
        assert!(settings.any_enabled());
        assert!(settings.providers.is_empty());
    }

    #[test]
    fn slugs_are_unique_and_keep_group_prefix_free() {
        let mut settings = GatewaySettings::default();
        assert_eq!(settings.unique_slug("Daily coding", true), "daily-coding");
        assert_eq!(settings.unique_slug(" 哈基米 国模 ", false), "哈基米-国模");
        assert_eq!(settings.unique_slug("Group", false), "group-provider");
        settings.providers.push(GatewayProvider {
            linked_codex_relay: None,
            owner: String::new(),
            enabled: true,
            source: String::new(),
            price: None,
            model_prices: Default::default(),
            model_windows: Default::default(),
            context_window: None,
            max_output_tokens: None,
            model_max_output_tokens: Default::default(),
            proxy: String::new(),
            proxy_profile_id: String::new(),
            key_rpm: None,
            key_concurrency: None,
            upstream_new: Vec::new(),
            upstream_gone: Vec::new(),
            models_checked_at_ms: 0,
            newapi_access: None,
            subscription_policy: None,
            upstream_meta: Default::default(),
            upstream_reasoning: None,
            auto_compact: Default::default(),
            relay: RelayProfile {
                id: "deepseek".to_string(),
                ..RelayProfile::default()
            },
            extra: Default::default(),
            credentials: Default::default(),
        });
        assert_eq!(settings.unique_slug("DeepSeek", false), "deepseek-2");
        assert_eq!(settings.unique_slug("", true), "unnamed");
    }

    /// 主动限速：旧文件没有这两项时是不限；保存后写成 keyRpm / keyConcurrency，0 当作不限、不写出。
    #[test]
    fn key_limits_default_to_unlimited_and_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        std::fs::write(
            &store.path,
            r#"{"version":4,"providers":[{"relay":{"id":"ds","name":"DS"}}]}"#,
        )
        .unwrap();
        let settings = store.load().unwrap();
        assert_eq!(settings.providers[0].key_rpm, None);
        assert_eq!(settings.providers[0].key_concurrency, None);
        assert!(settings.providers[0].key_limits().is_unlimited());

        crate::gateway::apply::set_provider_limits(&store, "ds", Some(10), Some(0)).unwrap();
        let text = std::fs::read_to_string(&store.path).unwrap();
        assert!(text.contains("\"keyRpm\": 10"), "{text}");
        assert!(
            !text.contains("keyConcurrency"),
            "0 表示不限，不写出：{text}"
        );
        let limits = store.load().unwrap().providers[0].key_limits();
        assert_eq!(limits.rpm, Some(10));
        assert_eq!(limits.concurrency, None);

        crate::gateway::apply::set_provider_limits(&store, "ds", None, None).unwrap();
        assert!(
            store.load().unwrap().providers[0]
                .key_limits()
                .is_unlimited()
        );
        assert!(crate::gateway::apply::set_provider_limits(&store, "nope", Some(1), None).is_err());
    }

    /// 回滚到这一版后：更新版本写的未知字段、枚举新取值都要能读，保存后原样还在。
    #[test]
    fn unknown_fields_and_enum_values_survive_load_and_save() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let text = r#"{
          "version": 7,
          "restoreOnExit": false,
          "futureTopLevel": {"a": 1},
          "keyPolicy": {"mode": "leastUsed", "futurePolicy": true},
          "bindings": {
            "claude": {
              "enabled": true,
              "model": "m",
              "token": "t",
              "unknownModel": "askUser",
              "futureBinding": [1, 2],
              "claudeRoles": {"opus": "o", "futureRole": "x"},
              "restore": {"appliedPort": 1, "futureRestore": "y"}
            }
          },
          "providers": [{
            "enabled": true,
            "futureProvider": "keep",
            "relay": {"id": "p", "name": "P", "futureRelayField": {"deep": true}}
          }],
          "groups": [
            {"id": "g", "name": "G", "mode": "smartest", "sticky": "forever", "futureGroup": 3, "members": []},
            {"id": "h", "name": "H", "mode": "rotate", "sticky": "off"}
          ]
        }"#;
        std::fs::write(&store.path, text).unwrap();
        let mut settings = store.load().unwrap();
        // 认不出的取值按默认处理。
        assert_eq!(settings.groups[0].mode, GroupMode::InOrder);
        assert_eq!(settings.groups[0].sticky, GroupSticky::Cache);
        assert_eq!(settings.groups[1].mode, GroupMode::Rotate);
        assert_eq!(settings.key_policy.mode, KeyRotationMode::Sticky);
        let binding = settings.binding(&ToolId::Claude).unwrap();
        assert_eq!(binding.unknown_model, UnknownModelPolicy::MapToDefault);
        assert!(
            !settings.restore_on_exit,
            "版本 4 之后的文件里显式关掉的保持关"
        );

        // 改一点别的再保存。
        settings.groups[1].mode = GroupMode::Weighted;
        settings.tray_panel = false;
        settings.lightweight_on_close = true;
        store.save(&settings).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&store.path).unwrap()).unwrap();
        assert_eq!(saved["futureTopLevel"]["a"], 1);
        assert_eq!(saved["keyPolicy"]["mode"], "leastUsed");
        assert_eq!(saved["keyPolicy"]["futurePolicy"], true);
        let claude = &saved["bindings"]["claude"];
        assert_eq!(claude["unknownModel"], "askUser");
        assert_eq!(claude["futureBinding"][1], 2);
        assert_eq!(claude["claudeRoles"]["futureRole"], "x");
        assert_eq!(claude["restore"]["futureRestore"], "y");
        assert_eq!(saved["providers"][0]["futureProvider"], "keep");
        assert_eq!(
            saved["providers"][0]["relay"]["futureRelayField"]["deep"],
            true
        );
        assert_eq!(saved["groups"][0]["mode"], "smartest");
        assert_eq!(saved["groups"][0]["sticky"], "forever");
        assert_eq!(saved["groups"][0]["futureGroup"], 3);
        assert_eq!(saved["groups"][1]["mode"], "weighted", "改过的照新值写");
        assert_eq!(saved["trayPanel"], false);
        assert_eq!(saved["lightweightOnClose"], true);
        // 再读一遍还是同样的内容。
        let again = store.load().unwrap();
        assert_eq!(again.groups[0].extra["futureGroup"], 3);
    }

    /// #2987：默认关（子智能体继承父回合身份），序列化默认值时不落键，旧文件缺键也读成关。
    #[test]
    fn subagent_model_follow_request_defaults_off_and_round_trips() {
        assert!(!GatewaySettings::default().subagent_model_follow_request);
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        store.save(&GatewaySettings::default()).unwrap();
        let text = fs::read_to_string(&store.path).unwrap();
        assert!(
            !text.contains("subagentModelFollowRequest"),
            "默认值不落键：{text}"
        );
        std::fs::write(&store.path, r#"{"subagentModelFollowRequest":true}"#).unwrap();
        assert!(!text.contains("subagentPreferParentProvider"));
        let mut gateway = store.load().unwrap();
        assert!(gateway.subagent_model_follow_request);
        assert!(!gateway.subagent_prefer_parent_provider);
        gateway.subagent_prefer_parent_provider = true;
        store.save(&gateway).unwrap();
        assert!(store.load().unwrap().subagent_prefer_parent_provider);
    }

    #[test]
    fn daemon_proxy_profiles_resolve_to_provider_runtime_proxy() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut settings = GatewaySettings::default();
        settings.providers.push(GatewayProvider::new(
            RelayProfile {
                id: "sub".into(),
                ..RelayProfile::default()
            },
            "test",
        ));
        settings.providers.push(GatewayProvider::new(
            RelayProfile {
                id: "legacy".into(),
                ..RelayProfile::default()
            },
            "test",
        ));
        settings.providers[1].proxy = "http://127.0.0.1:7000".into();
        store.save(&settings).unwrap();

        super::super::apply::save_gateway_proxy_settings(
            &store,
            true,
            vec![GatewayProxyProfile {
                id: "subscription".into(),
                name: "订阅代理".into(),
                url: "socks5h://127.0.0.1:1080".into(),
                no_proxy: "localhost".into(),
            }],
        )
        .unwrap();
        super::super::apply::set_gateway_provider_proxy_profile(
            &store,
            "sub",
            "subscription",
        )
        .unwrap();
        super::super::apply::set_gateway_provider_proxy_profile(
            &store,
            "legacy",
            "direct",
        )
        .unwrap();

        let loaded = store.load().unwrap();
        assert!(loaded.show_proxy_middleware);
        assert_eq!(loaded.proxy_profiles[0].url, "socks5h://127.0.0.1:1080");
        assert_eq!(
            loaded.provider("sub").unwrap().relay.gateway_proxy.as_deref(),
            Some("socks5h://127.0.0.1:1080")
        );
        assert_eq!(
            loaded.provider("sub").unwrap().relay.gateway_proxy_no_proxy.as_deref(),
            Some("localhost")
        );
        assert_eq!(
            loaded.provider("legacy").unwrap().relay.gateway_proxy.as_deref(),
            Some(crate::relay_proxy::DIRECT_PROXY)
        );
    }

    #[test]
    fn price_only_edits_preserve_independent_proxy_under_profile_or_direct_override() {
        use super::super::apply::{set_gateway_provider_proxy_profile, update_provider_extras};
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        for legacy in ["http://a.test:8080", "direct", ""] {
            let mut provider = GatewayProvider::new(RelayProfile {
                id: "priced".into(), ..Default::default()
            }, "test");
            provider.proxy = legacy.into();
            store.save(&GatewaySettings {
                providers: vec![provider],
                proxy_profiles: vec![GatewayProxyProfile {
                    id: "b".into(), name: "B".into(), url: "http://b.test:8080".into(),
                    no_proxy: ".internal.test".into(),
                }],
                ..Default::default()
            }).unwrap();
            for (id, effective) in [("b", "http://b.test:8080"), ("direct", "direct")] {
                set_gateway_provider_proxy_profile(&store, "priced", id).unwrap();
                let price = ProviderPrice { currency: "USD".into(), input: 7.0, ..Default::default() };
                let prices = BTreeMap::from([("model".into(), price.clone())]);
                let updated = update_provider_extras(&store, "priced", Some(price), Some(prices), None).unwrap();
                let provider = updated.provider("priced").unwrap();
                assert_eq!(provider.relay.gateway_proxy.as_deref(), Some(effective));
                let disk: Value = serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
                let row = &disk["providers"][0];
                assert_eq!(row["proxy"].as_str().unwrap_or_default(), legacy);
                assert_eq!(row["proxyProfileId"], id);
                assert_eq!(row["modelPrices"]["model"]["input"], 7.0);
                let restored = set_gateway_provider_proxy_profile(&store, "priced", "").unwrap();
                let relay = &restored.provider("priced").unwrap().relay;
                assert_eq!(relay.gateway_proxy.as_deref(), Some(legacy));
                assert!(relay.gateway_proxy_no_proxy.is_none());
            }
            let cleared = update_provider_extras(&store, "priced", None, None, Some("")).unwrap();
            assert!(cleared.provider("priced").unwrap().proxy.is_empty());
        }
    }

    #[test]
    fn proxy_profiles_and_endpoints_are_validated_and_saved_atomically() {
        use super::super::apply::update_gateway_proxy_settings;
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut provider = GatewayProvider::new(RelayProfile {
            id: "shared".into(), ..Default::default()
        }, "test");
        provider.proxy = "http://legacy.test:80".into();
        store.save(&GatewaySettings { providers: vec![provider], ..Default::default() }).unwrap();
        let profile = GatewayProxyProfile {
            id: "p".into(), name: "P".into(), url: "http://p.test:88".into(),
            no_proxy: "internal.test".into(),
        };
        let endpoints = GatewayOutboundProxySettings {
            dream_skin_community: GatewayOutboundProxyPolicy { profile_id: "P".into() },
            plugin_git: GatewayOutboundProxyPolicy { profile_id: "p".into() },
            plugin_git_token: PluginGitTokenMode::Never,
        };
        let saved = update_gateway_proxy_settings(
            &store, Some(true), Some(vec![profile.clone()]), Some(endpoints.clone()),
        ).unwrap();
        assert_eq!(saved.outbound_proxy.dream_skin_community.profile_id, "p");
        super::super::apply::set_gateway_provider_proxy_profile(&store, "shared", "p").unwrap();
        let before = fs::read(&store.path).unwrap();
        assert!(update_gateway_proxy_settings(
            &store, Some(false), Some(vec![]), Some(endpoints.clone()),
        ).is_err());
        assert_eq!(fs::read(&store.path).unwrap(), before);
        let cleared = GatewayOutboundProxySettings {
            plugin_git_token: PluginGitTokenMode::Never, ..Default::default()
        };
        let saved = update_gateway_proxy_settings(
            &store, None, Some(vec![]), Some(cleared.clone()),
        ).unwrap();
        assert!(saved.show_proxy_middleware);
        let provider = saved.provider("shared").unwrap();
        assert!(provider.proxy_profile_id.is_empty());
        assert_eq!(provider.relay.gateway_proxy.as_deref(), Some("http://legacy.test:80"));
        assert!(provider.relay.gateway_proxy_no_proxy.is_none());
        let disk: Value = serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
        assert!(disk["proxyProfiles"].as_array().is_none_or(Vec::is_empty));
        assert!(disk["providers"][0].get("proxyProfileId").is_none());
        assert_eq!(disk["outboundProxy"]["pluginGitToken"], "never");
        assert_eq!(store.load().unwrap().outbound_proxy, cleared);
        // 总览切换显示不覆盖档案，仅删除档案也必须清理旧接线。
        update_gateway_proxy_settings(&store, None, Some(vec![profile]), Some(endpoints)).unwrap();
        let hidden = update_gateway_proxy_settings(&store, Some(false), None, None).unwrap();
        assert_eq!(hidden.outbound_proxy.plugin_git.profile_id, "p");
        assert_eq!(hidden.proxy_profiles.len(), 1);
        let deleted = update_gateway_proxy_settings(&store, None, Some(vec![]), None).unwrap();
        assert_eq!(deleted.outbound_proxy, cleared);
    }

    #[test]
    fn outbound_proxy_endpoints_share_profiles_and_persist_token_mode() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        store
            .save(&GatewaySettings {
                proxy_profiles: vec![
                    GatewayProxyProfile {
                        id: "community".into(),
                        name: "社区".into(),
                        url: "http://127.0.0.1:7890".into(),
                        no_proxy: "localhost".into(),
                    },
                    GatewayProxyProfile {
                        id: "git-proxy".into(),
                        name: "Git".into(),
                        url: "socks5h://127.0.0.1:1080".into(),
                        no_proxy: String::new(),
                    },
                ],
                ..Default::default()
            })
            .unwrap();
        super::super::apply::save_gateway_outbound_proxy_settings(
            &store,
            GatewayOutboundProxySettings {
                dream_skin_community: GatewayOutboundProxyPolicy {
                    profile_id: "COMMUNITY".into(),
                },
                plugin_git: GatewayOutboundProxyPolicy {
                    profile_id: "git-proxy".into(),
                },
                plugin_git_token: PluginGitTokenMode::Always,
            },
        )
        .unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(
            loaded.effective_outbound_proxy(&loaded.outbound_proxy.dream_skin_community),
            Some(crate::settings::EffectiveNetworkProxy::Explicit {
                url: "http://127.0.0.1:7890".into(),
                no_proxy: "localhost".into(),
            })
        );
        assert_eq!(
            loaded.effective_outbound_proxy(&loaded.outbound_proxy.plugin_git),
            Some(crate::settings::EffectiveNetworkProxy::Explicit {
                url: "socks5h://127.0.0.1:1080".into(),
                no_proxy: String::new(),
            })
        );
        assert_eq!(loaded.outbound_proxy.plugin_git_token, PluginGitTokenMode::Always);
        let saved: Value = serde_json::from_str(
            &fs::read_to_string(&store.path).unwrap()
        )
        .unwrap();
        assert_eq!(saved["outboundProxy"]["pluginGit"]["profileId"], "git-proxy");
        assert_eq!(saved["outboundProxy"]["pluginGitToken"], "always");
    }

    /// #3150：旧文件的组没有 imageInputModel，读成跟随默认；没设时不落键，设了能原样读回。
    #[test]
    fn group_image_model_is_optional_and_round_trips() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        std::fs::write(
            &store.path,
            r#"{"groups":[{"id":"g","name":"G","members":[{"model":"a/m"}]}]}"#,
        )
        .unwrap();
        let mut settings = store.load().unwrap();
        assert_eq!(settings.groups[0].image_input_model, "");
        store.save(&settings).unwrap();
        let text = fs::read_to_string(&store.path).unwrap();
        assert!(!text.contains("imageInputModel"), "默认值不落键：{text}");

        settings.groups[0].image_input_model = "vision/gpt-6-vision".into();
        store.save(&settings).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&fs::read_to_string(&store.path).unwrap()).unwrap();
        assert_eq!(saved["groups"][0]["imageInputModel"], "vision/gpt-6-vision");
        let again = store.load().unwrap();
        assert_eq!(again.groups[0].image_input_model, "vision/gpt-6-vision");
        assert!(again.groups[0].extra.is_empty(), "认识的字段不进未知字段");
    }

    #[test]
    fn restore_on_exit_defaults_off_and_old_files_migrate() {
        assert!(!GatewaySettings::default().restore_on_exit);
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        // 版本 4 之前的文件总会写出 true（开发版的默认值），读的时候迁移成关。
        std::fs::write(&store.path, r#"{"version":3,"restoreOnExit":true}"#).unwrap();
        assert!(!store.load().unwrap().restore_on_exit);
        std::fs::write(&store.path, r#"{"bindings":{}}"#).unwrap();
        assert!(!store.load().unwrap().restore_on_exit);
        // 迁移后用户再打开：存成版本 4，之后保持开。
        let mut settings = store.load().unwrap();
        settings.restore_on_exit = true;
        store.save(&settings).unwrap();
        assert!(store.load().unwrap().restore_on_exit);
    }

    #[test]
    fn auto_groups_default_on_and_version_two_files_migrate() {
        assert!(GatewaySettings::default().auto_models);
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        // 版本 2 写的 false 是当时「多家自动切换」的默认值：迁移成开。
        std::fs::write(&store.path, r#"{"version":2,"autoModels":false}"#).unwrap();
        assert!(store.load().unwrap().auto_models);
        // 迁移后用户再关掉：存成版本 3，之后保持关。
        let mut settings = store.load().unwrap();
        settings.auto_models = false;
        store.save(&settings).unwrap();
        assert!(!store.load().unwrap().auto_models);
    }

    #[test]
    fn gateway_updates_share_the_lock_across_processes() {
        const CHILD: &str = "CODEX_PLUS_GATEWAY_LOCK_TEST_DIR";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let lock = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(root.join("gateway.json.lock"))
                .unwrap();
            let error = fs2::FileExt::try_lock_exclusive(&lock).unwrap_err();
            assert_eq!(error.raw_os_error(), fs2::lock_contended_error().raw_os_error());
            fs::write(root.join("contended"), []).unwrap();
            GatewayStore::at(root.join("gateway.json"))
                .set_subscription_reset_priority(true)
                .unwrap();
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        store.save(&GatewaySettings::default()).unwrap();
        let (_, mut child) = store.update(|gateway| {
            assert!(store.load()?.tray_panel);
            assert!(store.save(gateway).is_err());
            let mut child = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "gateway::store::tests::gateway_updates_share_the_lock_across_processes"])
                .env(CHILD, temp.path())
                .spawn()?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !temp.path().join("contended").exists() {
                assert!(child.try_wait()?.is_none() && std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            gateway.tray_panel = false;
            Ok(child)
        }).unwrap();
        assert!(child.wait().unwrap().success());
        let saved = store.load().unwrap();
        assert!(!saved.tray_panel);
        assert!(saved.bindings["codex"].subscription_reset_priority);
    }

    #[test]
    fn update_serializes_concurrent_writers() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let threads: Vec<_> = (0..8)
            .map(|thread| {
                let store = store.clone();
                std::thread::spawn(move || {
                    for index in 0..10 {
                        store
                            .update(|gateway| {
                                gateway.groups.push(GatewayGroup {
                                    id: format!("g-{thread}-{index}"),
                                    name: String::new(),
                                    mode: GroupMode::default(),
                                    sticky: GroupSticky::default(),
                                    members: Vec::new(),
                                    ..GatewayGroup::default()
                                });
                                Ok(())
                            })
                            .unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(store.load().unwrap().groups.len(), 80, "并发写入一条都不丢");

        // 出错时不写盘。
        let failed = store.update(|gateway| -> anyhow::Result<()> {
            gateway.groups.clear();
            anyhow::bail!("不保存")
        });
        assert!(failed.is_err());
        assert_eq!(store.load().unwrap().groups.len(), 80);
    }

    #[test]
    fn token_comparison_requires_exact_match() {
        let token = new_client_token(&ToolId::Claude);
        assert!(token.starts_with("cpx-gw-claude-"));
        assert!(token_matches(&token, &token.clone()));
        assert!(!token_matches(&token, "cpx-gw-claude-x"));
        assert!(!token_matches("", ""));
    }
}
