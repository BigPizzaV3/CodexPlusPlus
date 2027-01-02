//! 网关的路由：Agent 绑定 → 模型名 → 候选上游（供应商 × Key）列表。
//!
//! 只看网关自己的共享供应商和模型组（`gateway.json`），与直连模式的供应商无关。模型名有三种写法：
//! - 裸模型名：Codex 显式指定的原生 ID 优先，其余由自动组或池顺序路由；
//! - `<供应商 id>/<模型>`：只发给这个供应商；
//! - `group/<组 id>`：按模型组的成员与模式展开，成员也可以是另一个组，或带 `*` 的通配符。
//!
//! 模型组还会记住每个会话上次是哪个成员回答的（见 [`GroupSticky`]），下次先试它，保住上游的提示词缓存。

pub(super) mod sticky_store;

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use crate::gateway::key_pool::{self, KeyLimits, KeyRef, RequestPurpose};
use crate::gateway::quota::{ResetRank, best_reset_priority_rank};
use crate::gateway::store::{
    AgentBinding, AutoGroupSettings, GROUP_MODEL_PREFIX, GatewayGroup, GatewayProvider,
    GatewaySettings, GroupMember, GroupMode, GroupSticky, MemoryTarget, UnknownModelPolicy,
};
use crate::settings::RelayProfile;
use crate::tools::ToolId;

/// Claude Code 主动发出的本机分类器请求专用。不能被未知模型策略或意图路由改派。
pub(crate) const CLAUDE_REVIEW_MODEL: &str = "cpx-claude/auto-review";

pub(super) fn is_claude_review(agent: &ToolId, model: &str) -> bool {
    *agent == ToolId::Claude && model.trim().eq_ignore_ascii_case(CLAUDE_REVIEW_MODEL)
}

/// 嵌套模型组最多展开几层，防止组互相引用时死循环。
const MAX_GROUP_DEPTH: usize = 4;
/// 「缓存有效期内固定」：上次回答后这么久内，同一会话继续先试那个成员。上游的提示词缓存一般保留几分钟到一小时。
pub const CACHE_STICKY_TTL: Duration = Duration::from_secs(10 * 60);
/// 「整个会话固定」也不会永远记着：这么久没用的会话忘掉。
const SESSION_STICKY_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// 「整个会话固定（长期保留）」的有效期。
const LONG_SESSION_STICKY_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// 依次 / 额度优先的组里，前面的成员答不了、换到别的成员回答时只临时固定这么久
/// （从第一次换过去算起，期间再成功也不续期），之后先回去试排在前面的成员（#2767）。
pub const FALLBACK_STICKY_TTL: Duration = Duration::from_secs(10 * 60);
/// 记住的会话数上限：到了上限先按各组的有效期清掉过期的，还多就淘汰最久没用的。
const STICKY_LIMIT: usize = 2048;
/// 淘汰时一次清到上限的这个比例，免得每个请求都整表扫一遍。
const STICKY_TRIM_TO: usize = STICKY_LIMIT * 3 / 4;

/// 一个可尝试的上游：供应商（`api_key` 已换成该 Key）+ 发给它的模型名。
#[derive(Debug, Clone)]
pub struct GatewayCandidate {
    pub relay: RelayProfile,
    pub key: KeyRef,
    pub upstream_model: String,
    /// 这家这个模型的上下文窗口（共享供应商里写了才有）：请求比它还长时排到最后再试。
    pub window: Option<u64>,
    /// 这家这个模型的最大输出 tokens（共享供应商里写了才有）：转发给上游时生效。
    pub max_output_tokens: Option<u64>,
    /// 这家每个 Key 的主动限速上限（没填就是不限）；候选循环发请求前按它占名额。
    pub limits: KeyLimits,
}

#[derive(Debug, Clone)]
pub(super) struct PriorityMember {
    pub relay_id: String,
    pub upstream_model: String,
    /// 规划时仍处于可用（未额度耗尽）状态的凭据 key_id；为空且 `had_keys` 为真表示规划时就已全部额度耗尽。
    pub pending_key_ids: Vec<String>,
    pub had_keys: bool,
    /// 成员被静态策略停用（如 0% 上限或全部凭据已禁用），并非运行中 5xx 故障。
    pub statically_blocked: bool,
}

impl PriorityMember {
    fn is_quota_exhausted_now(&self, purpose: RequestPurpose, now: Instant) -> bool {
        if !self.had_keys {
            return false;
        }
        if self.pending_key_ids.is_empty() {
            return true;
        }
        self.pending_key_ids.iter().all(|key_id| {
            key_pool::has_active_quota_cooldown(
                &self.relay_id,
                key_id,
                &self.upstream_model,
                purpose,
                now,
            )
        })
    }
}

#[derive(Debug, Clone)]
pub struct RoutePlan {
    pub agent: ToolId,
    /// 客户端请求的模型名。
    pub source_model: String,
    /// 按绑定改写后的模型名。
    pub model: String,
    pub group_id: Option<String>,
    pub conversation: Option<String>,
    /// 模型组「固定」的有效期；不是模型组或组设成不固定时为 None（不记会话）。
    pub sticky_ttl: Option<Duration>,
    /// 仅显式选择跨重启固定时，才按 Agent 和组读取本地会话绑定。
    pub persistent_sticky: bool,
    /// 「依次」组本来该先试的上游 (供应商 id, 模型)，不管它是否在冷却；别的成员回答时只算临时顶替。
    /// 其余模式为 None。
    pub preferred: Option<(String, String)>,
    /// 「额度优先」组：顺序每次按实时额度重排，不能拿排第一的当首选（额度接近时会来回判成顶替）；
    /// 只有这次请求里确实换了成员（或延续还没到期的顶替），才算临时顶替。
    pub hold_on_switch: bool,
    /// 按优先级排序的组（依次 / 额度优先）在会话固定重排前的原始成员顺序与额度状态，
    /// 供 `remember_answer` 区分「更靠前成员额度耗尽」与普通错误导致的临时顶替。
    pub(super) priority_members: Vec<PriorityMember>,
    /// 本次规划是否沿用了尚未让位的临时顶替粘性（例如仍在续接中途或更靠前成员尚未恢复）。
    pub(super) recalled_fallback: bool,
    /// 「额度优先」组里会话原本记住、但本次被不可用状态顶掉的成员。
    pub(super) displaced_remembered: Option<(String, String)>,
    /// 本次请求的用途（普通对话 / 自动审批），供 `remember_answer` 按同通道核对额度冷却。
    pub(super) purpose: RequestPurpose,
    /// 记住会话重排前的成员顺序。等待结束后按当前绑定和策略重新检查，不消耗轮换进度。
    pub(super) dispatch_order: Vec<(String, String)>,
    pub(super) quota_block: Option<super::quota::SubscriptionBlocked>,
    pub(crate) dispatch_policy: key_pool::DispatchPolicy,
    pub candidates: Vec<GatewayCandidate>,
    /// 候选为空且是因为 Key 都在冷却/熔断时，最近一个恢复的等待时间。
    pub cooling: Option<Duration>,
    /// 候选为空时，冷却中的 Key（按恢复先后排）：最早的那个很快恢复时，候选循环等一等再试它，
    /// 不马上回本地 429（#2802）。有可用候选时为空。
    pub waiting: Vec<WaitingCandidate>,
    /// 本次路由沿用的网关 Key 策略：认证失败（401/403）时是否自动停用 Key（#3386）。
    pub disable_on_auth_error: bool,
}

/// 冷却中的一个候选与它还要冷却多久。
#[derive(Debug, Clone)]
pub struct WaitingCandidate {
    pub candidate: GatewayCandidate,
    pub remaining: Duration,
}

/// 供应商公布的模型（默认模型 + 模型列表），去掉窗口后缀。
pub fn relay_models(relay: &RelayProfile) -> Vec<String> {
    let mut models = Vec::new();
    let default = crate::relay_config::relay_profile_model(relay);
    if !default.trim().is_empty() {
        models.push(default.trim().to_string());
    }
    for (slug, _) in crate::tools::grok::parse_grok_model_list(&relay.model_list) {
        if !models.contains(&slug) {
            models.push(slug);
        }
    }
    models
}

/// 不能聊天的模型的名字特征：视频、转写 / 语音、嵌入、重排、审核（#3325）。
/// 上游给了端点或输出模态的，获取模型列表时已经按它筛掉；这里给没给这些字段的上游兜底。
const NON_CHAT_MODEL_MARKS: &[&str] = &[
    // 视频
    "seedance", "hailuo", "kling", "sora", "veo-", "veo2", "veo3", "wan-2", "wan-3", "wan2.", "happyhorse",
    // 转写、语音合成
    "transcribe", "scribe_", "whisper", "tts", "speech", "eleven_",
    // 嵌入、重排、审核
    "embedding", "embed-", "rerank", "moderation",
];

/// 按名字判断是不是不能聊天的模型（不分大小写，忽略供应商前缀）。生图模型另见 `is_image_model`。
pub fn is_non_chat_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    let name = model.rsplit('/').next().unwrap_or(&model);
    NON_CHAT_MODEL_MARKS.iter().any(|mark| name.contains(mark))
}

/// 能聊天的模型：去掉生图模型（见 [`crate::gateway::images::is_image_model`]）和视频、语音、嵌入这类
/// 不能聊天的模型（见 [`is_non_chat_model`]）。
pub fn chat_models(relay: &RelayProfile) -> Vec<String> {
    relay_models(relay)
        .into_iter()
        .filter(|model| !crate::gateway::images::is_image_model(model) && !is_non_chat_model(model))
        .collect()
}

fn serves(relay: &RelayProfile, model: &str) -> bool {
    relay_models(relay)
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(model))
}

/// 某个 Agent 能用的池内供应商：打开的，再去掉它「挑选」里排除的。
fn relay_allowed_for_binding(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    relay: &RelayProfile,
) -> bool {
    gateway.providers.iter().any(|provider| {
        provider.relay.id.eq_ignore_ascii_case(&relay.id)
            && provider.enabled
            && !binding
                .pool_exclude
                .iter()
                .any(|excluded| excluded.eq_ignore_ascii_case(&provider.relay.id))
    })
}

pub fn binding_pool_relays<'a>(
    gateway: &'a GatewaySettings,
    binding: &AgentBinding,
) -> Vec<&'a RelayProfile> {
    gateway
        .providers
        .iter()
        .filter(|provider| relay_allowed_for_binding(gateway, binding, &provider.relay))
        .map(|provider| &provider.relay)
        .collect()
}

/// 自动组的 id 前缀（`auto:<小写模型名>`），只在内部用（会话固定、轮换进度、界面）；Agent 选它用的是裸模型名。
pub const AUTO_GROUP_PREFIX: &str = "auto:";

/// 池里打开的供应商和它们各自的模型（只解析一次模型列表）。
fn enabled_relay_models(gateway: &GatewaySettings) -> Vec<(&RelayProfile, Vec<String>)> {
    gateway
        .providers
        .iter()
        .filter(|provider| provider.enabled)
        .map(|provider| (&provider.relay, relay_models(&provider.relay)))
        .collect()
}

/// 自动组成员的有效权重：未自定义或无效值按默认权重 1 处理。
fn auto_group_member_weight(settings: &AutoGroupSettings, relay_id: &str) -> u32 {
    settings
        .member_weights
        .get(relay_id)
        .copied()
        .unwrap_or(1)
        .max(1)
}

/// 用已解析的模型列表拼出一个模型的自动组；只有一家或没人提供时返回 None。
fn build_auto_group(
    gateway: &GatewaySettings,
    lists: &[(&RelayProfile, Vec<String>)],
    model: &str,
) -> Option<GatewayGroup> {
    let mut matching: Vec<_> = lists
        .iter()
        .filter(|(_, models)| models.iter().any(|known| known.eq_ignore_ascii_case(model)))
        .collect();
    if matching.len() < 2 {
        return None;
    }
    let key = model.to_ascii_lowercase();
    let defaults = AutoGroupSettings::default();
    let settings = gateway.auto_groups.get(&key).unwrap_or(&defaults);
    if !settings.member_order.is_empty() {
        matching.sort_by_key(|(relay, _)| {
            settings
                .member_order
                .iter()
                .position(|id| id == &relay.id)
                .unwrap_or(usize::MAX)
        });
    }
    let members = matching
        .into_iter()
        .map(|(relay, _)| GroupMember {
            model: format!("{}/{model}", relay.id),
            weight: auto_group_member_weight(settings, &relay.id),
        })
        .collect();
    Some(GatewayGroup {
        id: format!("{AUTO_GROUP_PREFIX}{key}"),
        name: model.to_string(),
        shared_with: Vec::new(),
        disabled: false,
        mode: settings.mode,
        sticky: settings.sticky,
        members,
        hide_members: settings.hide_members,
        pick: settings.pick.clone(),
        // 自动组的成员都是同一个模型，不需要另指图像输入模型。
        image_input_model: String::new(),
        extra: Default::default(),
    })
}

/// 预解析池内供应商的模型列表，避免外层按模型遍历时反复解析 `model_list`（#3623）。
struct RelayModelLookup<'a> {
    relays: Vec<&'a RelayProfile>,
    all_models: Vec<HashSet<String>>,
    chat: Vec<Vec<String>>,
    counts: HashMap<String, usize>,
}

impl<'a> RelayModelLookup<'a> {
    fn new(relays: Vec<&'a RelayProfile>) -> Self {
        let mut all_models = Vec::with_capacity(relays.len());
        let mut chat = Vec::with_capacity(relays.len());
        let mut counts: HashMap<String, usize> = HashMap::new();
        for relay in &relays {
            let parsed = relay_models(relay);
            let mut set = HashSet::with_capacity(parsed.len());
            let mut relay_chat = Vec::with_capacity(parsed.len());
            for model in parsed {
                let lower = model.to_ascii_lowercase();
                if set.insert(lower.clone()) {
                    *counts.entry(lower).or_insert(0) += 1;
                }
                if !crate::gateway::images::is_image_model(&model) && !is_non_chat_model(&model) {
                    relay_chat.push(model);
                }
            }
            all_models.push(set);
            chat.push(relay_chat);
        }
        Self {
            relays,
            all_models,
            chat,
            counts,
        }
    }

    fn serving_count(&self, model: &str) -> usize {
        self.counts
            .get(&model.to_ascii_lowercase())
            .copied()
            .unwrap_or(0)
    }

    fn declared_by_any(&self, model: &str) -> bool {
        self.serving_count(model) > 0
    }

    fn qualified_in(&self, model: &str) -> Option<(usize, &'a RelayProfile, String)> {
        if model.starts_with(GROUP_MODEL_PREFIX) {
            return None;
        }
        let (prefix, rest) = model.split_once('/')?;
        let trimmed = rest.trim();
        if trimmed.is_empty() || self.declared_by_any(model) {
            return None;
        }
        self.relays
            .iter()
            .enumerate()
            .find(|(_, relay)| relay.id.eq_ignore_ascii_case(prefix))
            .map(|(index, relay)| (index, *relay, trimmed.to_string()))
    }

    fn codex_model_owner(&self, model: &str) -> Option<(usize, String)> {
        let lower = model.to_ascii_lowercase();
        if let Some(index) = self
            .all_models
            .iter()
            .position(|models| models.contains(&lower))
        {
            return Some((index, model.to_string()));
        }
        let (index, _, upstream) = self.qualified_in(model)?;
        Some((index, upstream))
    }
}

/// 池里打开的供应商里多家都有的模型，各自一个自动组（含已隐藏的），按模型第一次出现的先后。
/// 成员是每家固定的那份 `<供应商 id>/<模型>`；未自定义顺序的成员按池顺序追加。
pub fn auto_groups(gateway: &GatewaySettings) -> Vec<GatewayGroup> {
    let lists = enabled_relay_models(gateway);
    let mut by_key: HashMap<String, Vec<usize>> = HashMap::new();
    let mut order: Vec<(String, String)> = Vec::new();
    for (relay_idx, (_, models)) in lists.iter().enumerate() {
        let mut seen_in_relay = HashSet::with_capacity(models.len());
        for model in models {
            let key = model.to_ascii_lowercase();
            if !seen_in_relay.insert(key.clone()) {
                continue;
            }
            let entry = by_key.entry(key.clone()).or_insert_with(|| {
                order.push((key, model.clone()));
                Vec::new()
            });
            entry.push(relay_idx);
        }
    }
    let defaults = AutoGroupSettings::default();
    let mut groups = Vec::new();
    for (key, model) in order {
        let Some(indices) = by_key.get(&key) else {
            continue;
        };
        if indices.len() < 2 {
            continue;
        }
        let mut matching: Vec<&RelayProfile> =
            indices.iter().map(|&idx| lists[idx].0).collect();
        let settings = gateway.auto_groups.get(&key).unwrap_or(&defaults);
        if !settings.member_order.is_empty() {
            matching.sort_by_key(|relay| {
                settings
                    .member_order
                    .iter()
                    .position(|id| id == &relay.id)
                    .unwrap_or(usize::MAX)
            });
        }
        let members = matching
            .into_iter()
            .map(|relay| GroupMember {
                model: format!("{}/{model}", relay.id),
                weight: auto_group_member_weight(settings, &relay.id),
            })
            .collect();
        groups.push(GatewayGroup {
            id: format!("{AUTO_GROUP_PREFIX}{key}"),
            name: model,
            shared_with: Vec::new(),
            disabled: false,
            mode: settings.mode,
            sticky: settings.sticky,
            members,
            hide_members: settings.hide_members,
            pick: settings.pick.clone(),
            image_input_model: String::new(),
            extra: Default::default(),
        });
    }
    groups
}

/// 自动组上改过的设置（没改过返回默认）。
pub fn auto_group_settings(gateway: &GatewaySettings, model: &str) -> AutoGroupSettings {
    gateway
        .auto_groups
        .get(&model.to_ascii_lowercase())
        .cloned()
        .unwrap_or_default()
}

/// 这个裸模型名现在走不走自动组：自动建组开着、这个自动组没被隐藏、池里确实多家都有。
pub fn active_auto_group(gateway: &GatewaySettings, model: &str) -> Option<GatewayGroup> {
    if !gateway.auto_models || model.starts_with(GROUP_MODEL_PREFIX) || is_pattern(model) {
        return None;
    }
    if auto_group_settings(gateway, model).hidden {
        return None;
    }
    build_auto_group(gateway, &enabled_relay_models(gateway), model)
}

/// 隐藏了成员的组（自建的、生效中的自动组）里，不再单独出现在 Agent 模型列表里的那些成员。
/// 只算具体的模型（`<供应商 id>/<模型>` 或裸模型名），通配符和嵌套组不算。
fn unlisted_members(gateway: &GatewaySettings, binding: &AgentBinding) -> Vec<String> {
    let mut hidden: Vec<String> = Vec::new();
    let concrete = |member: &GroupMember| {
        let model = member.model.trim();
        (!model.is_empty() && !is_pattern(model) && !model.starts_with(GROUP_MODEL_PREFIX))
            .then(|| model.to_ascii_lowercase())
    };
    for group in gateway.groups.iter().filter(|group| !group.disabled && group.hide_members) {
        hidden.extend(group.members.iter().filter_map(concrete));
    }
    if gateway.auto_models {
        for group in auto_groups(gateway) {
            if group.hide_members
                && binding.native_model_default(&group.name).is_none()
                && !auto_group_settings(gateway, &group.name).hidden
            {
                hidden.extend(group.members.iter().filter_map(concrete));
            }
        }
    }
    hidden
}

/// Agent 能用的全部模型：池内供应商的模型（去重，按池顺序），再加上有成员的路由组 `group/<id>`。
pub fn pool_models(gateway: &GatewaySettings, binding: &AgentBinding) -> Vec<String> {
    let mut models: Vec<String> = Vec::new();
    let unlisted = unlisted_members(gateway, binding);
    for relay in binding_pool_relays(gateway, binding) {
        // 生图模型不能聊天，不进 Agent 的模型列表（在「网关设置」的生图模型里选）。
        for model in chat_models(relay) {
            let model = if is_disabled_group_model(gateway, &model) {
                format!("{}/{model}", relay.id)
            } else {
                model
            };
            if !unlisted.contains(&model.to_ascii_lowercase())
                && !models
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(&model))
            {
                models.push(model);
            }
        }
    }
    for group in &gateway.groups {
        if group_listed_for_binding(gateway, binding, group) {
            models.push(group.model_id());
        }
    }
    models
}

/// 模型组要不要列进某个 Agent 的模型列表：打开、有成员的组照常列出；只有「本来能用、
/// 但成员的供应商全被这个 Agent 的『挑选』排除」时才不列（#2969），否则选了也只会报错。
/// 本来就展开不了的组（成员模型没人提供等）保持原样列出，由默认模型等环节各自处理。
/// `advance = false`：只看能不能展开，不推进轮换进度。
pub(crate) fn group_listed_for_binding(gateway: &GatewaySettings, binding: &AgentBinding, group: &GatewayGroup) -> bool {
    if group.disabled || group.members.is_empty() {
        return false;
    }
    if binding.pool_exclude.is_empty()
        || !expand_group(gateway, binding, group, 0, &mut Vec::new(), GroupExpansion::default()).is_empty()
    {
        return true;
    }
    let unrestricted = AgentBinding {
        pool_exclude: Vec::new(),
        ..binding.clone()
    };
    expand_group(gateway, &unrestricted, group, 0, &mut Vec::new(), GroupExpansion::default()).is_empty()
}

/// Codex 的模型列表：每家供应商的模型都列在它自己名下，Codex 选择器里按供应商分组时每组都完整。
/// - 只有一家提供的模型：通常用裸模型名；固定到该供应商的默认模型沿用带前缀的名称
///   （Codex 模型目录里另有一份隐藏的裸名，见 [`codex_pinned_default_alias`]）；
/// - 多家都提供的模型：每家各列一份 `<供应商 id>/<模型>`（固定发给那一家）；打开「多家自动切换」
///   （`auto_models`）时再单独列一份裸模型名，按自动组的设置路由；
/// - 最后是有成员的模型组。
pub fn codex_pool_models(gateway: &GatewaySettings, binding: &AgentBinding) -> Vec<String> {
    codex_pool_blocks(gateway, binding).concat()
}

/// 同 [`codex_pool_models`]，但把默认模型所在的那一块（某一家 / 多家自动切换 / 模型组）挪到最前面。
/// Codex 按列表顺序排模型，默认模型总是排第一（见 `merge_model_into_model_list`）；选择器的分组
/// 注入只插标题、不搬行，同一组的行必须挨在一起，否则默认模型那组会被拆成两截。
pub fn codex_pool_models_led_by(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    default_model: &str,
) -> Vec<String> {
    let mut blocks = codex_pool_blocks(gateway, binding);
    if let Some(index) = blocks.iter().position(|block| {
        block
            .iter()
            .any(|model| model.eq_ignore_ascii_case(default_model.trim()))
    }) {
        let block = blocks.remove(index);
        blocks.insert(0, block);
    }
    blocks.concat()
}

/// Codex 公布的完整列表：补齐绑定声明，按路由归属分块，默认模型及其整组排在最前。
pub fn codex_binding_models(gateway: &GatewaySettings, binding: &AgentBinding) -> Vec<String> {
    let lookup = RelayModelLookup::new(binding_pool_relays(gateway, binding));
    let block = |model: &str| {
        if model.starts_with(GROUP_MODEL_PREFIX) {
            return lookup.relays.len() + 1;
        }
        match codex_model_route_with_lookup(gateway, binding, &lookup, model) {
            Some(route) if route.shared_bare => lookup.relays.len(),
            Some(route) => route.index,
            None => lookup.relays.len() + 2,
        }
    };
    let default = binding_default_model(gateway, binding);
    let default_block = block(&default);
    let mut models: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for model in std::iter::once(default)
        .chain(codex_pool_blocks_with_lookup(gateway, binding, &lookup).concat())
        .chain(binding.declared_models())
        .chain(binding.model_selections.iter().filter_map(|selection| {
            let model = selection.model_name();
            selected_provider(gateway, binding, &model)
                .is_ok_and(|selected| selected.is_some())
                .then_some(model)
        }))
    {
        if !model.is_empty()
            && !is_disabled_group_model(gateway, &model)
            && !unavailable_registered_model(gateway, binding, &model)
            && !retired_codex_model(gateway, binding, &model)
            && seen.insert(model.to_ascii_lowercase())
        {
            models.push(model);
        }
    }
    models.sort_by_cached_key(|model| {
        let index = block(model);
        (index != default_block, index)
    });
    models
}

/// 默认模型固定成 `<供应商 id>/<模型>`、这个模型又只有那一家提供时，列表里用带前缀的名称顶替了裸名
/// （见 [`codex_pool_blocks`]）。裸名照样路由到那一家，可 Codex 的 spawn_agent 只认目录里有的名字，
/// 指定裸名会报 Unknown model（#3179）：返回这个裸名，Codex 模型目录里另列一份隐藏条目
/// （不进选择器、不重复显示，也不进 `/v1/models`）。
/// 绑定里自己声明过这个裸名时它本来就公开列着，不算别名。
pub fn codex_pinned_default_alias(gateway: &GatewaySettings, binding: &AgentBinding) -> Option<String> {
    let relays = binding_pool_relays(gateway, binding);
    let default = binding_default_model(gateway, binding);
    // 上游自己同时公布 `<本家 id>/模型` 与裸名两份写法时（#3268），整串已被当模型名声明，
    // [`qualified_in`] 会拒绝：前缀正是声明它的那家、那家也声明了裸名时，仍按固定默认别名处理。
    let (relay, upstream) = match qualified_in(&relays, &default) {
        Some(found) => found,
        None => {
            let (prefix, rest) = default.split_once('/')?;
            let relay = relays
                .iter()
                .copied()
                .find(|relay| relay.id.eq_ignore_ascii_case(prefix.trim()))?;
            let upstream = rest.trim();
            (relay, upstream.to_string())
        }
    };
    let model = chat_models(relay)
        .into_iter()
        .find(|model| model.eq_ignore_ascii_case(&upstream))?;
    (binding.native_model_default(&model).is_none()
        && serving_count(&relays, &model) == 1
        && !binding
            .declared_models()
            .iter()
            .any(|declared| declared.eq_ignore_ascii_case(&model))
        && !is_disabled_group_model(gateway, &model)
        && !unlisted_members(gateway, binding).contains(&model.to_ascii_lowercase())
        && !unavailable_registered_model(gateway, binding, &model)
        && model_is_routable(gateway, binding, &model))
    .then_some(model)
}

/// Codex 模型列表按分组切成的几块：每家一块、多家自动切换一块、模型组一块（空块不要）。
fn codex_pool_blocks(gateway: &GatewaySettings, binding: &AgentBinding) -> Vec<Vec<String>> {
    let lookup = RelayModelLookup::new(binding_pool_relays(gateway, binding));
    codex_pool_blocks_with_lookup(gateway, binding, &lookup)
}

fn codex_pool_blocks_with_lookup(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    lookup: &RelayModelLookup<'_>,
) -> Vec<Vec<String>> {
    let default_model = binding_default_model(gateway, binding);
    let pinned_default = lookup
        .qualified_in(&default_model)
        .map(|(_, provider, upstream)| (provider, upstream));
    let mut seen: HashSet<String> = HashSet::new();
    let mut fresh = |entry: &str| {
        let lower = entry.to_ascii_lowercase();
        if unavailable_registered_model(gateway, binding, entry) || !seen.insert(lower) {
            false
        } else {
            true
        }
    };
    let mut blocks: Vec<Vec<String>> = Vec::new();
    let mut shared: Vec<String> = Vec::new();
    let mut shared_seen: HashSet<String> = HashSet::new();
    // 隐藏了成员的组：成员不再单独列出，只能通过组来选。
    let unlisted = unlisted_members(gateway, binding);
    for (relay_idx, relay) in lookup.relays.iter().enumerate() {
        let mut block = Vec::new();
        // 上游列表里 `<本家 id>/<模型>` 与裸 `<模型>` 常是同一个模型的两份写法（网关类上游会
        // 同时公布两种），都列出来客户端选择器里就出现重复的模型名（#3268 / #3488）。按不区分大小写
        // 剥掉本家前缀后的模型名去重，保留先出现的那份。
        let mut identities: HashSet<String> = HashSet::new();
        let mut fresh_entry = |entry: &str, block: &mut Vec<String>, identities: &mut HashSet<String>| {
            let identity = strip_self_prefix(&relay.id, entry).to_ascii_lowercase();
            if identities.contains(&identity) {
                return;
            }
            if fresh(entry) {
                identities.insert(identity);
                block.push(entry.to_string());
            }
        };
        for model in &lookup.chat[relay_idx] {
            if is_disabled_group_model(gateway, model) {
                let pinned = format!("{}/{model}", relay.id);
                if !unlisted.contains(&pinned.to_ascii_lowercase()) {
                    fresh_entry(&pinned, &mut block, &mut identities);
                }
                continue;
            }
            // 即使后来只剩一家，也要保留带前缀的入口，避免失效的裸名指向这家。
            if lookup.serving_count(model) > 1 || binding.native_model_default(model).is_some() {
                let pinned = if unavailable_registered_model(gateway, binding, model) {
                    let Some(pinned) = qualified_catalog_model(gateway, binding, relay, model)
                    else {
                        continue;
                    };
                    pinned
                } else {
                    format!("{}/{model}", relay.id)
                };
                if !unlisted.contains(&pinned.to_ascii_lowercase()) {
                    fresh_entry(&pinned, &mut block, &mut identities);
                }
                if shared_seen.insert(model.to_ascii_lowercase()) {
                    let native = binding.native_model_default(model);
                    shared.push(native.map_or(model, |target| &target.selection.upstream_model).clone());
                }
            } else if !unlisted.contains(&model.to_ascii_lowercase()) {
                let entry = match &pinned_default {
                    Some((provider, upstream))
                        if provider.id.eq_ignore_ascii_case(&relay.id)
                            && upstream.eq_ignore_ascii_case(model) =>
                    {
                        default_model.clone()
                    }
                    _ if unavailable_registered_model(gateway, binding, model) => {
                        let Some(pinned) = qualified_catalog_model(gateway, binding, relay, model)
                        else {
                            continue;
                        };
                        if unlisted.contains(&pinned.to_ascii_lowercase()) {
                            continue;
                        }
                        pinned
                    }
                    _ => model.clone(),
                };
                fresh_entry(&entry, &mut block, &mut identities);
            }
        }
        blocks.push(block);
    }
    // 原生 ID 的显式绑定独立于自动建组。其余裸名只在自动组生效时列出。
    blocks.push(
        shared
            .into_iter()
            .filter(|model| {
                binding.native_model_default(model).is_some()
                    || (gateway.auto_models && !auto_group_settings(gateway, model).hidden)
            })
            .filter(|model| !unlisted.contains(&model.to_ascii_lowercase()))
            .filter(|model| fresh(model))
            .collect(),
    );
    blocks.push(
        gateway
            .groups
            .iter()
            .filter(|group| group_listed_for_binding(gateway, binding, group))
            .map(GatewayGroup::model_id)
            .collect(),
    );
    blocks.retain(|block| !block.is_empty());
    blocks
}

/// Agent 模型列表里一项的上下文窗口：它会发给的各家里写了窗口的取最小值（模型组、多家自动切换
/// 都按最短的那家算，保证 Agent 按这个长度压缩后每家都装得下）。都没写返回 None。
pub fn model_entry_window(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Option<u64> {
    model_entry_members(gateway, binding, model)
        .into_iter()
        .filter_map(|(relay, upstream)| {
            gateway
                .provider(&relay.id)
                .and_then(|provider| provider.window_for(&upstream))
        })
        .min()
}

/// Agent 模型列表里一项的显示名覆盖：它实际会发到的各家里，modelMetadata 写了 display_name 的
/// 取第一家（与窗口、思考档位同一套成员展开）。都没写返回 None，调用方回落到组名或裸 id。
pub fn model_entry_display_name(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Option<String> {
    model_entry_members(gateway, binding, model)
        .into_iter()
        .find_map(|(relay, upstream)| {
            let slug = crate::model_suffix::parse_model_suffix(upstream.trim()).0;
            let map = crate::relay_config::parse_model_metadata_map(&relay.model_metadata).ok()?;
            let metadata = map.get(&slug.to_ascii_lowercase())?;
            metadata
                .get("display_name")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
}

/// 这一项只发给官方账号供应商时，本机 Codex 官方缓存给这些模型的窗口（取最小）。
/// 有一家不是官方账号、或缓存里没有这个模型时返回 None，不替别家猜窗口（#3161）。
pub fn official_native_window(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Option<u64> {
    let members = model_entry_members(gateway, binding, model);
    if members.is_empty() {
        return None;
    }
    members
        .iter()
        .map(|(relay, upstream)| {
            // 只看是不是官方账号供应商（Responses、没有另配 API 地址），不看此刻是否登录：
            // 目录不能随登录状态来回变。
            let official = crate::official_login::is_official_login_profile(relay)
                && relay.protocol == crate::settings::RelayProtocol::Responses
                && !(!relay.base_url.trim().is_empty()
                    && (!relay.api_key.trim().is_empty() || relay.uses_no_auth()));
            official
                .then(|| crate::model_suffix::native_cache_context_window(upstream))
                .flatten()
        })
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .min()
}

/// Agent 模型列表里一项的最大输出 tokens：它会发给的各家里写了最大输出的取最小值
/// （与窗口取最小一致，保证每家都装得下）；都没写返回 None。
pub fn model_entry_max_output_tokens(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Option<u64> {
    model_entry_members(gateway, binding, model)
        .into_iter()
        .filter_map(|(relay, upstream)| {
            gateway
                .provider(&relay.id)
                .and_then(|provider| provider.max_output_tokens_for(&upstream))
        })
        .min()
}

/// Agent 模型列表里一项的自动压缩百分比（#3100）：它会发给的各家里单独设过的取最小值
/// （与窗口取最小一致，宁早勿晚）；都没设返回 None，交给 Agent 默认。
pub fn model_entry_auto_compact(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Option<f64> {
    model_entry_members(gateway, binding, model)
        .into_iter()
        .filter_map(|(relay, upstream)| {
            gateway
                .provider(&relay.id)
                .and_then(|provider| provider.auto_compact_for(&upstream))
        })
        .reduce(f64::min)
}

/// 某家某个模型支持的思考档位（由低到高）：用户在模型资料里写的优先，其次内置模型资料。
/// 没有资料时为空。与 Codex 模型目录、管理器的「思考等级」读同一份资料。
pub fn model_reasoning_levels(relay: &RelayProfile, model: &str) -> Vec<String> {
    let (slug, _) = crate::model_suffix::parse_model_suffix(model.trim());
    let user = crate::relay_config::parse_model_metadata_map(&relay.model_metadata)
        .ok()
        .and_then(|map| map.get(&slug.to_ascii_lowercase()).cloned());
    let Some(ui) = crate::model_suffix::model_ui_metadata_with_override(&slug, user.as_ref()) else {
        return Vec::new();
    };
    let names: Vec<String> = ui["supportedReasoningEfforts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|level| level["reasoningEffort"].as_str().map(str::to_string))
        .collect();
    crate::upstream_model_meta::normalize_levels(&names)
}

/// Agent 模型列表里一项的思考档位：它会发给的各家档位的并集（由低到高）。
/// 发到哪家时再按那家的档位套（[`crate::gateway::anthropic_inbound::fit_reasoning_effort`]）。
pub fn model_entry_reasoning_levels(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Vec<String> {
    let all: Vec<String> = model_entry_members(gateway, binding, model)
        .into_iter()
        .flat_map(|(relay, upstream)| model_reasoning_levels(&relay, &upstream))
        .collect();
    crate::upstream_model_meta::normalize_levels(&all)
}

/// 模型列表里一项实际会发给哪些（供应商, 上游模型）：模型组按成员展开（不推进轮换位置）。
pub fn model_entry_members(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Vec<(RelayProfile, String)> {
    if crate::aggregate_catalog::is_aggregate_memory_model(model) {
        return codex_memory_target_members(gateway, binding, model);
    }
    match selected_provider(gateway, binding, model) {
        Ok(Some(target)) => vec![target],
        Ok(None) => expand_model(gateway, binding, model, 0, &mut Vec::new(), GroupExpansion::default()),
        // 这项明确选择已不可用；目录和子智能体不能把它当成别家的模型。
        Err(_) => Vec::new(),
    }
}

/// 列表里有几家供应商提供这个模型（按模型名，不分大小写）。
pub fn serving_count(relays: &[&RelayProfile], model: &str) -> usize {
    relays.iter().filter(|relay| serves(relay, model)).count()
}

/// Codex 模型列表的默认归属及上游模型名：裸名按池顺序找第一家，限定名归指定供应商。
/// 模型组和认不出的返回 None。
pub fn codex_model_owner<'a>(relays: &[&'a RelayProfile], model: &str) -> Option<(usize, String)> {
    if let Some(index) = relays.iter().position(|relay| serves(relay, model)) {
        return Some((index, model.to_string()));
    }
    let (relay, upstream) = qualified_in(relays, model)?;
    let index = relays
        .iter()
        .position(|candidate| candidate.id == relay.id)?;
    Some((index, upstream))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CodexModelRoute {
    pub index: usize,
    pub upstream: String,
    pub providers: usize,
    /// 目录入口的身份。自动组首选的实际模型名可能与入口不同。
    pub shared_bare: bool,
}

/// 目录优先使用显式声明或自动组的首选供应商，不改变请求路由。
pub(crate) fn codex_model_route(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    relays: &[&RelayProfile],
    model: &str,
) -> Option<CodexModelRoute> {
    let lookup = RelayModelLookup::new(relays.to_vec());
    codex_model_route_with_lookup(gateway, binding, &lookup, model)
}

fn codex_model_route_with_lookup(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    lookup: &RelayModelLookup<'_>,
    model: &str,
) -> Option<CodexModelRoute> {
    let relays = &lookup.relays;
    if binding.selection_for(model).is_some() {
        let members = model_entry_members(gateway, binding, model);
        let (relay, upstream) = members.first()?;
        let index = relays.iter().position(|candidate| candidate.id == relay.id)?;
        return Some(CodexModelRoute {
            index,
            upstream: upstream.clone(),
            providers: lookup.serving_count(upstream),
            shared_bare: false,
        });
    }
    if model.starts_with(GROUP_MODEL_PREFIX) {
        return None;
    }
    if let Some((index, upstream)) = lookup.codex_model_owner(model) {
        let providers = lookup.serving_count(&upstream);
        let mut route = CodexModelRoute {
            index,
            shared_bare: providers > 1 && upstream.eq_ignore_ascii_case(model),
            upstream,
            providers,
        };
        if route.shared_bare
            && gateway
                .auto_groups
                .get(&model.to_ascii_lowercase())
                .is_some_and(|settings| {
                    !settings.member_order.is_empty()
                        && matches!(settings.mode, GroupMode::InOrder | GroupMode::Rotate)
                })
            && let Some(mut group) = active_auto_group(gateway, model)
        {
            // 目录取保存顺序的首个可用成员，不跟着请求的轮换位置变化。
            group.mode = GroupMode::InOrder;
            let members = expand_group(gateway, binding, &group, 0, &mut Vec::new(), GroupExpansion::default());
            if let Some((relay, upstream)) = members.first()
                && let Some(index) = relays.iter().position(|candidate| candidate.id == relay.id)
            {
                route.index = index;
                route.upstream = upstream.clone();
            }
        }
        return Some(route);
    }
    let members = codex_model_members(gateway, binding, model);
    let (relay, upstream) = members.first()?;
    let index = relays.iter().position(|candidate| candidate.id == relay.id)?;
    let providers = relays
        .iter()
        .filter(|relay| members.iter().any(|(member, _)| member.id == relay.id))
        .count();
    Some(CodexModelRoute {
        index,
        upstream: upstream.clone(),
        providers,
        shared_bare: providers > 1 && upstream.eq_ignore_ascii_case(model),
    })
}

/// 仅供目录补全：只返回能够确认归属的模型成员，未知声明不猜默认供应商。
pub(crate) fn codex_model_members(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Vec<(RelayProfile, String)> {
    let members = model_entry_members(gateway, binding, model);
    if !members.is_empty() || group_for(gateway, model).is_some() {
        members
    } else {
        Vec::new()
    }
}

/// 绑定的默认模型：绑定里写了就用它，否则用池里第一个供应商的默认模型。
pub fn binding_default_model(gateway: &GatewaySettings, binding: &AgentBinding) -> String {
    let (slug, _) = crate::model_suffix::parse_model_suffix(binding.model.trim());
    if !slug.trim().is_empty() {
        // 显式绑定失效时保留请求身份，让调度给出错误，不能把默认模型悄悄改到另一家。
        if let Some(target) = binding.native_model_default(&slug) {
            return target.selection.upstream_model.clone();
        }
        let selection_unavailable = unavailable_registered_model(gateway, binding, &slug);
        if selection_unavailable
            || retired_codex_model(gateway, binding, &slug)
            || is_disabled_group_model(gateway, &slug)
            && !binding.default_model_selection.as_ref().is_some_and(|selection| {
                slug.eq_ignore_ascii_case(&selection.model_name())
            })
        {
            let models = pool_models(gateway, binding);
            if let Some(model) = models
                .iter()
                .find(|model| !retired_codex_model(gateway, binding, model)
                    && !model_entry_members(gateway, binding, model).is_empty())
            {
                return model.clone();
            }
            let unlisted = unlisted_members(gateway, binding);
            for model in models {
                for relay in binding_pool_relays(gateway, binding) {
                    if serves(relay, &model)
                        && let Some(qualified) = qualified_catalog_model(gateway, binding, relay, &model)
                        && !unlisted.contains(&qualified.to_ascii_lowercase())
                    {
                        return qualified;
                    }
                }
            }
            return String::new();
        }
        return slug.trim().to_string();
    }
    let mut qualified_fallback = None;
    for relay in binding_pool_relays(gateway, binding) {
        for model in relay_models(relay) {
            if is_disabled_group_model(gateway, &model)
                || unavailable_registered_model(gateway, binding, &model)
            {
                if let Some(qualified) = qualified_catalog_model(gateway, binding, relay, &model) {
                    qualified_fallback.get_or_insert(qualified);
                }
            } else {
                return model;
            }
        }
    }
    qualified_fallback.unwrap_or_default()
}

/// 模型名是否能在池里路由：池里的模型、`group/<id>`，或 `<供应商 id>/<任意模型>`。
pub fn model_is_routable(gateway: &GatewaySettings, binding: &AgentBinding, model: &str) -> bool {
    if binding.native_model_default(model).is_some() {
        return selected_provider(gateway, binding, model).is_ok();
    }
    if is_disabled_group_model(gateway, model) {
        return false;
    }
    pool_models(gateway, binding)
        .iter()
        .any(|known| known.eq_ignore_ascii_case(model))
        || qualified_provider(gateway, binding, model).is_some()
}

/// #2897 的跨供应商回退不能证明历史选择仍有效。
pub(super) fn codex_model_available(gateway: &GatewaySettings, binding: &AgentBinding, model: &str) -> bool {
    match selected_provider(gateway, binding, model) {
        Ok(Some(_)) => true,
        Err(_) => false,
        Ok(None) => {
            if let Some(group) = group_by_model(gateway, model) {
                return !group.disabled && !expand_group(gateway, binding, group, 0, &mut Vec::new(), GroupExpansion::default()).is_empty();
            }
            let relays = binding_pool_relays(gateway, binding);
            declared_by_any(&relays, model)
                || qualified_in(&relays, model).is_some()
        }
    }
}

pub(super) fn retired_codex_model(gateway: &GatewaySettings, binding: &AgentBinding, model: &str) -> bool {
    binding.known_models.contains(&model.to_ascii_lowercase())
        && !codex_model_available(gateway, binding, model)
}

/// #3445：登记的选择失效（供应商被编辑 / 重建、与上游自带的同名条目冲突等）不代表模型死了——
/// 只要池里仍有供应商把它当模型名声明（或组还能展开），它照常能路由，就不能从模型列表里剔除；
/// 只有真的没人服务了才判不可用（写 patch 与 `GET /gw/<agent>/v1/models` 共用本判断）。
fn listed_unavailable(gateway: &GatewaySettings, binding: &AgentBinding, model: &str) -> bool {
    if !unavailable_registered_model(gateway, binding, model) {
        return false;
    }
    if let Some(group) = group_by_model(gateway, model) {
        return expand_group(gateway, binding, group, 0, &mut Vec::new(), GroupExpansion::default()).is_empty();
    }
    !declared_by_any(&binding_pool_relays(gateway, binding), model)
}

/// 暴露给 Agent 的模型：默认模型在前，然后是池里所有能用的模型和路由组，以及绑定里声明的模型。
pub fn binding_exposed_models(gateway: &GatewaySettings, binding: &AgentBinding) -> Vec<String> {
    let mut models = Vec::new();
    let default = binding_default_model(gateway, binding);
    if !default.is_empty() && !listed_unavailable(gateway, binding, &default) {
        models.push(default);
    }
    let unlisted = unlisted_members(gateway, binding);
    for model in pool_models(gateway, binding) {
        // #3445：登记的选择失效但模型仍被池内供应商服务时，除了裸名，也把各供应商的
        // 限定名一并列出——客户端历史上选过的那份不应消失（见
        // `generic_agent_catalog_retains_available_historical_selection`）。
        let stale_but_served = unavailable_registered_model(gateway, binding, &model)
            && !listed_unavailable(gateway, binding, &model);
        if listed_unavailable(gateway, binding, &model) {
            for relay in binding_pool_relays(gateway, binding) {
                if serves(relay, &model)
                    && let Some(pinned) = qualified_catalog_model(gateway, binding, relay, &model)
                    && !unlisted.contains(&pinned.to_ascii_lowercase())
                    && !models.contains(&pinned)
                {
                    models.push(pinned);
                }
            }
        } else if !is_disabled_group_model(gateway, &model) && !models.contains(&model) {
            let qualifieds: Vec<String> = if stale_but_served {
                binding_pool_relays(gateway, binding)
                    .into_iter()
                    .filter(|relay| serves(relay, &model))
                    .filter_map(|relay| qualified_catalog_model(gateway, binding, relay, &model))
                    .filter(|pinned| !unlisted.contains(&pinned.to_ascii_lowercase()))
                    .collect()
            } else {
                Vec::new()
            };
            models.push(model);
            models.extend(qualifieds);
        }
    }
    for model in binding.declared_models() {
        if !is_disabled_group_model(gateway, &model)
            && !listed_unavailable(gateway, binding, &model)
            && !models.contains(&model)
        {
            models.push(model);
        }
    }
    for selection in &binding.model_selections {
        let model = selection.model_name();
        if !is_disabled_group_model(gateway, &model)
            && !listed_unavailable(gateway, binding, &model)
            && !models.iter().any(|known| known.eq_ignore_ascii_case(&model))
        {
            models.push(model);
        }
    }
    drop_bare_duplicates_of_pinned(gateway, binding, models)
}

/// 默认模型或挑选的模型是 `<供应商 id>/<模型>`、这个模型又只有那一家提供时，裸名和带前缀的
/// 是同一个模型，两份都列出来 Claude Desktop 等客户端的选择器里就重复了（#3296）。
/// 去掉裸名、留用户选的带前缀那份（裸名照样路由到那一家）；绑定里自己声明过的裸名保留。
fn drop_bare_duplicates_of_pinned(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    models: Vec<String>,
) -> Vec<String> {
    let lookup = RelayModelLookup::new(binding_pool_relays(gateway, binding));
    let declared = binding.declared_models();
    let default = binding_default_model(gateway, binding);
    let redundant: HashSet<String> = models
        .iter()
        .filter_map(|model| {
            let (relay_idx, _, upstream) = lookup.qualified_in(model)?;
            let bare = lookup.chat[relay_idx]
                .iter()
                .find(|known| known.eq_ignore_ascii_case(&upstream))?;
            (lookup.serving_count(bare) == 1
                && !bare.eq_ignore_ascii_case(&default)
                && !declared.iter().any(|known| known.eq_ignore_ascii_case(bare))
                // #3445：裸名上的登记选择已失效但模型仍被服务时，历史选择不该被当成
                // 冗余重复剔除——裸名与限定名都保留。
                && !unavailable_registered_model(gateway, binding, bare))
            .then(|| bare.to_ascii_lowercase())
        })
        .collect();
    if redundant.is_empty() {
        return models;
    }
    models
        .into_iter()
        .filter(|model| !redundant.contains(&model.to_ascii_lowercase()))
        .collect()
}

fn unavailable_registered_model(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> bool {
    binding.selection_for(model).is_some() && selected_provider(gateway, binding, model).is_err()
}

fn qualified_catalog_model(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    relay: &RelayProfile,
    model: &str,
) -> Option<String> {
    let qualified = format!("{}/{model}", relay.id);
    match model_entry_members(gateway, binding, &qualified).as_slice() {
        [(candidate, upstream)]
            if candidate.id == relay.id && upstream.eq_ignore_ascii_case(model) =>
        {
            Some(qualified)
        }
        _ => None,
    }
}

/// 非 Claude 模型给 Claude Desktop 用的别名前缀。
///
/// Claude Desktop 的第三方网关模式在模型列表和发起会话时都会检查模型 id：必须含 claude / opus 等字样，
/// 且不能含 gpt、grok、codex、gemini 等一长串黑名单字样，带 `claude-` 前缀也不行。
/// 所以别名用「前缀 + 纯数字」，数字拼不出黑名单里的词；真实名字放在 `display_name` 里给选择器显示。
pub const CLAUDE_ALIAS_PREFIX: &str = "claude-gw-";

/// 有思考档位的非 Claude 模型给 Claude Desktop 用的别名前缀。
///
/// Desktop 的思考等级菜单只给它认识的模型出：网关模式下不读 `/v1/models` 里的档位，
/// 档位表写死在 app.asar 里，其中 `/^(?:claude-)?(?:fable|mythos)(?:-|$)/` 匹配到的 id
/// 给 low…max 五档（同 magpie 的 `mythos-magpie-<n>`）。`mythos` 也在它的 tier 白名单里，
/// 列表过滤同样放行；句中不带 haiku / sonnet / opus，小模型选择不受影响。
/// 数字部分与 [`CLAUDE_ALIAS_PREFIX`] 的一样，两种别名都能还原，旧会话不断。
pub const CLAUDE_EFFORT_ALIAS_PREFIX: &str = "mythos-gw-";

fn alias_number(model: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(model.as_bytes());
    let mut head = [0_u8; 8];
    head.copy_from_slice(&digest[..8]);
    format!("{:010}", u64::from_be_bytes(head) % 10_000_000_000)
}

/// Claude Desktop 选择器里这个模型用的 id：名字里带 claude 的原样，其余换成稳定的数字别名
/// （同一个模型名永远得到同一个别名，网关重启、池子变化都不影响已选的会话）。
pub fn claude_alias(model: &str) -> String {
    if model.to_ascii_lowercase().contains("claude") {
        return model.to_string();
    }
    format!("{CLAUDE_ALIAS_PREFIX}{}", alias_number(model))
}

/// 同 [`claude_alias`]，但有思考档位的模型用 [`CLAUDE_EFFORT_ALIAS_PREFIX`]，让 Desktop 给它出思考等级菜单。
pub fn claude_desktop_alias(model: &str, has_effort: bool) -> String {
    if model.to_ascii_lowercase().contains("claude") || !has_effort {
        return claude_alias(model);
    }
    format!("{CLAUDE_EFFORT_ALIAS_PREFIX}{}", alias_number(model))
}

/// Claude Desktop 把网关模型标成 1M 上下文的门槛（#3107）。
///
/// Desktop 网关模式的 `/v1/models` 发现逻辑（app.asar `[custom-3p] Gateway /v1/models`）只认一个布尔：
/// 行里 `supports_1m` 是布尔就用它，否则看 `max_input_tokens >= 1e6`；数值本身不保留，
/// 没有别的档位（256K / 400K 这类窗口无法告诉它）。所以不到 1M 的模型绝不能标 1M，
/// 否则 Desktop 会把自动压缩推迟到超出上游真实窗口。
pub const CLAUDE_DESKTOP_1M_WINDOW: u64 = 1_000_000;

/// Claude Desktop `/v1/models` 一行里声明窗口的字段 `(max_input_tokens, supports_1m)`：
/// 窗口取 [`model_entry_window`]（模型组按最短的那家），达到 [`CLAUDE_DESKTOP_1M_WINDOW`] 才算 1M。
/// 池里没写窗口时 None，什么都不声明，Desktop 按它自带的 200k。
///
/// 标了 1M 的模型 Desktop 会多给一个 `<id>[1m]` 的 1M 选项，id 本身不用加后缀；
/// 选中后发回来的 `<id>[1m]` 由 [`claude_alias_target`] 剥掉后缀再还原。
pub fn claude_desktop_window(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Option<(u64, bool)> {
    let window = model_entry_window(gateway, binding, model)?;
    Some((window, window >= CLAUDE_DESKTOP_1M_WINDOW))
}

/// 把 Claude Desktop 发来的别名还原成真实模型名；不是别名、或别名对不上这个绑定的任何模型时 None。
fn claude_alias_target(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    requested: &str,
) -> Option<String> {
    // Desktop 的 1M 选项 id 是 `<别名>[1m]`（见 [`claude_desktop_window`]）：先剥掉窗口后缀再对别名。
    let (requested, _) = crate::model_suffix::parse_model_suffix(requested);
    let digits = [CLAUDE_ALIAS_PREFIX, CLAUDE_EFFORT_ALIAS_PREFIX]
        .iter()
        .find_map(|prefix| {
            requested
                .get(..prefix.len())
                .filter(|head| head.eq_ignore_ascii_case(prefix))
                .map(|_| &requested[prefix.len()..])
        })?;
    let (current, _) = crate::model_suffix::parse_model_suffix(binding.model.trim());
    binding_exposed_models(gateway, binding)
        .into_iter()
        .chain(binding.model_selections.iter().map(|selection| selection.model_name()))
        .chain(
            binding.default_model_selection.as_ref()
                .filter(|selection| selection.model_name().eq_ignore_ascii_case(&current))
                .map(|_| current),
        )
        .chain(
            binding.declared_models().into_iter()
                .filter(|model| is_disabled_group_model(gateway, model)),
        )
        .chain(
            gateway.groups.iter().filter(|group| group.disabled).map(GatewayGroup::model_id),
        )
        .find(|model| alias_number(model) == digits)
}

/// Codex 传输层纯 ASCII 路由别名前缀（#3830）。
///
/// Codex 客户端会把当前选中的模型 `slug` 写入 `x-codex-routing-hint` 等 HTTP 请求头，
/// Rust `http::HeaderValue::to_str()` 仅接受可见 ASCII 字节（`0x20..=0x7E`）；当供应商 ID
/// 或模型组 ID 含中文等非 ASCII 字符（如 `catalog(本地分组)/model-name`、`group/本地分组`）
/// 时，WebSocket 预热或远程压缩会直接报 `failed to convert header to a str` 断开。
/// 交给 Codex 传输层的标识用稳定纯 ASCII 别名（尽量保留纯 ASCII 上游模型段），
/// 原始可读名称保留在 `display_name` 里；请求回到网关后再还原成逻辑模型名。
pub const CODEX_TRANSPORT_ALIAS_PREFIX: &str = "cpx-route-";

/// 判断模型标识是否可安全写入 HTTP 请求头且通过 `HeaderValue::to_str()`。
pub fn is_codex_header_safe_model(model: &str) -> bool {
    let trimmed = model.trim();
    !trimmed.is_empty() && trimmed.bytes().all(|byte| (0x20..=0x7E).contains(&byte))
}

fn codex_alias_hex(model: &str) -> String {
    use sha2::{Digest, Sha256};
    let normalized = model.trim().to_ascii_lowercase();
    let digest = Sha256::digest(normalized.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// 逻辑模型名 → Codex 传输层安全标识：
/// - 纯可见 ASCII 模型名原样返回，零影响；
/// - 含非 ASCII 或控制字符的模型名映射为确定性纯 ASCII 别名：
///   若形如 `<前缀>/<ASCII 模型段>` 且合法不超长，生成 `cpx-route-<16 hex>/<ASCII 模型段>`，
///   否则生成 `cpx-route-<16 hex>`。
///   输入基于持久化逻辑 ID（`<relay.id>/<model>` / `group/<group.id>`），改展示名不漂移。
pub fn codex_transport_model(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() || is_codex_header_safe_model(trimmed) {
        return trimmed.to_string();
    }
    let hash_only = format!("{CODEX_TRANSPORT_ALIAS_PREFIX}{}", codex_alias_hex(trimmed));
    if let Some((_, rest)) = trimmed.split_once('/') {
        let rest = rest.trim();
        if !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_graphic() && byte != b'\\') {
            let candidate = format!("{hash_only}/{rest}");
            if crate::relay_config::sanitize_relay_model_name(&candidate).is_some() {
                return candidate;
            }
        }
    }
    hash_only
}

/// 从 `cpx-route-<16 hex>/<upstream>` 剥掉传输别名前缀，便于价格表等处提取上游模型名。
pub fn strip_codex_transport_alias_prefix(slug: &str) -> Option<&str> {
    let rest = slug
        .get(..CODEX_TRANSPORT_ALIAS_PREFIX.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(CODEX_TRANSPORT_ALIAS_PREFIX))
        .map(|_| &slug[CODEX_TRANSPORT_ALIAS_PREFIX.len()..])?;
    let (hex, upstream) = rest.split_once('/')?;
    (hex.len() == 16
        && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        && !upstream.trim().is_empty())
    .then_some(upstream)
}

/// 把 Codex 发来的纯 ASCII 传输别名还原成网关逻辑模型名；不是传输别名或对不上候选时 None。
pub fn codex_alias_target(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    requested: &str,
) -> Option<String> {
    let (requested_slug, _) = crate::model_suffix::parse_model_suffix(requested.trim());
    let rest_after_prefix = requested_slug
        .get(..CODEX_TRANSPORT_ALIAS_PREFIX.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(CODEX_TRANSPORT_ALIAS_PREFIX))
        .map(|_| &requested_slug[CODEX_TRANSPORT_ALIAS_PREFIX.len()..])?;
    let requested_upstream = rest_after_prefix
        .split_once('/')
        .map(|(_, upstream)| upstream.trim())
        .filter(|upstream| !upstream.is_empty());

    let matches = |candidate: &str| {
        let trimmed = candidate.trim();
        !trimmed.is_empty()
            && !is_codex_header_safe_model(trimmed)
            && codex_transport_model(trimmed).eq_ignore_ascii_case(&requested_slug)
    };

    let (current, _) = crate::model_suffix::parse_model_suffix(binding.model.trim());
    let configured_specials = [
        binding.title_model.as_str(),
        binding.auto_review_model.as_str(),
        binding.compaction_model.as_str(),
        binding.memory_extract_model.as_str(),
        binding.memory_consolidation_model.as_str(),
    ]
    .into_iter()
    .map(|raw| crate::model_suffix::parse_model_suffix(raw.trim()).0)
    .filter(|model| !model.is_empty());

    let direct_candidates = codex_binding_models(gateway, binding)
        .into_iter()
        .chain(codex_pinned_default_alias(gateway, binding))
        .chain((!current.is_empty()).then_some(current))
        .chain(binding.native_model_defaults.values().map(|target| target.selection.upstream_model.clone()))
        .chain(
            binding
                .model_selections
                .iter()
                .map(|selection| selection.model_name()),
        )
        .chain(
            binding
                .default_model_selection
                .iter()
                .map(|selection| selection.model_name()),
        )
        .chain(binding.declared_models())
        .chain(configured_specials)
        .chain(gateway.groups.iter().map(GatewayGroup::model_id));

    if let Some(found) = direct_candidates.into_iter().find(|candidate| matches(candidate)) {
        return Some(found);
    }

    // 覆盖关闭/排除的供应商以及历史手写模型：先用请求尾部 `<upstream>` 精确拼 `<provider.id>/<upstream>`，
    // 再回退扫描供应商声明模型及历史 `known_models`（让已停用/已关闭/已退役拦截照常生效）。
    if let Some(upstream) = requested_upstream {
        for provider in &gateway.providers {
            let qualified = format!("{}/{upstream}", provider.relay.id);
            if matches(&qualified) {
                return Some(qualified);
            }
        }
    }
    for provider in &gateway.providers {
        for model in relay_models(&provider.relay) {
            if matches(&model) {
                return Some(model);
            }
            let qualified = format!("{}/{model}", provider.relay.id);
            if matches(&qualified) {
                return Some(qualified);
            }
        }
    }
    binding
        .known_models
        .iter()
        .find(|candidate| matches(candidate))
        .cloned()
}

/// Codex 0.177+ / 26.1209 在 `client_metadata` 中附带的起名/摘要来源标记。
const CODEX_TITLE_TURN_TRIGGERS: &[&str] = &[
    "thread_title",
    "thread_description",
    "thread_summary",
];

/// Codex 起名与线程摘要请求的提示词开头：桌面版首次起名、工作区 Page 起名、语音分叉起名、
/// 定期重新起名、线程摘要/动态副标题、Workstream / Dot 起名、终端版起名。
/// 这几段由 Codex 固定拼好，作为临时线程或分叉线程里最后一条用户消息发出。
const CODEX_TITLE_PROMPT_PREFIXES: &[&str] = &[
    "You are a helpful assistant. You will be presented with a user prompt, and your job is to provide a short title for a task",
    "The description will open a workstream Page. Write one short sentence about the requested goal in at most ",
    "Write a Workstream title and description in the user's language.",
    "Name the Dot that will own the job in the JSON message below.",
    "You are in a fork of a voice chat.\nGenerate a concise UI title",
    "You are in a fork of an existing Codex thread.\nFill the structured description field",
    "You write the one-line activity update displayed beneath an existing Codex task title.\nFill the structured summary field",
    "Keep the current chat title ",
    "Generate a concise, single-line task title",
];

fn is_codex_title_trigger_value(value: Option<&str>) -> bool {
    value
        .map(str::trim)
        .is_some_and(|trigger| CODEX_TITLE_TURN_TRIGGERS.contains(&trigger))
}

fn has_codex_title_turn_metadata(request: &serde_json::Value) -> bool {
    let Some(metadata) = request.get("client_metadata").and_then(serde_json::Value::as_object)
    else {
        return false;
    };
    if is_codex_title_trigger_value(metadata.get("turn_trigger").and_then(serde_json::Value::as_str))
        || is_codex_title_trigger_value(
            metadata
                .get("thread_source")
                .and_then(serde_json::Value::as_str),
        )
    {
        return true;
    }
    let parsed_turn_meta = match metadata.get("x-codex-turn-metadata") {
        Some(serde_json::Value::String(raw)) => {
            serde_json::from_str::<serde_json::Value>(raw).ok()
        }
        Some(value @ serde_json::Value::Object(_)) => Some(value.clone()),
        _ => None,
    };
    let Some(turn_meta) = parsed_turn_meta.as_ref().and_then(serde_json::Value::as_object) else {
        return false;
    };
    is_codex_title_trigger_value(turn_meta.get("thread_source").and_then(serde_json::Value::as_str))
        || is_codex_title_trigger_value(
            turn_meta
                .get("turn_trigger")
                .and_then(serde_json::Value::as_str),
        )
}

fn has_codex_title_output_schema(request: &serde_json::Value) -> bool {
    let Some(format) = request.pointer("/text/format").and_then(serde_json::Value::as_object)
    else {
        return false;
    };
    if format.get("type").and_then(serde_json::Value::as_str) != Some("json_schema")
        || format.get("name").and_then(serde_json::Value::as_str) != Some("codex_output_schema")
    {
        return false;
    }
    let Some(schema) = format.get("schema").and_then(serde_json::Value::as_object) else {
        return false;
    };
    let Some(properties) = schema.get("properties").and_then(serde_json::Value::as_object) else {
        return false;
    };
    // Codex 0.180 的临时标题线程把 title 放在结构化输出 schema 中。summary /
    // description 是同一类线程的兼容形态，只有 Codex 自己的 schema 名称才命中。
    properties.keys().any(|key| matches!(key.as_str(), "title" | "summary" | "description"))
}

/// 是否是 Codex 自己发起的起名请求：命中结构化 `client_metadata` 起名来源标记，
/// 或最后一条用户消息以起名提示词开头。
///
/// 起名请求没有专门的模型名（首次起名用内置轻量模型，重新起名用会话当前模型），
/// 优先认 Codex 0.177+ 附带的 `thread_source`/`turn_trigger`，再按最后一条用户消息前缀兜底，
/// 用户正常对话里提到这些字不会误判。
pub fn is_codex_title_request(request: &serde_json::Value) -> bool {
    if has_codex_title_turn_metadata(request) || has_codex_title_output_schema(request) {
        return true;
    }
    let Some(items) = request.get("input").and_then(serde_json::Value::as_array) else {
        return false;
    };
    let Some(message) = items.iter().rev().find(|item| {
        item.get("role").and_then(serde_json::Value::as_str) == Some("user")
            && item
                .get("type")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|kind| kind == "message")
    }) else {
        return false;
    };
    let text = match message.get("content") {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => return false,
    };
    let text = text.trim_start();
    CODEX_TITLE_PROMPT_PREFIXES
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

/// 起名模型：绑定指定了起名模型、且这是 Codex 的起名请求时，返回要改发的模型；
/// 否则 None，请求照原来的模型路由。
pub fn title_model_override(
    gateway: &GatewaySettings,
    agent: &ToolId,
    request: &serde_json::Value,
) -> Option<String> {
    // 拓展用 gateway.replaces 关掉了起名模型改发：起名请求照原来的模型路由。
    if crate::extension_gateway::builtin_replaced("builtin:title-model") {
        return None;
    }
    let binding = gateway.active_binding(agent)?;
    let (title, _) = crate::model_suffix::parse_model_suffix(binding.title_model.trim());
    let title = title.trim();
    (!title.is_empty() && is_codex_title_request(request)).then(|| title.to_string())
}

/// 把客户端请求的模型名按绑定改写：认识的（绑定声明过的、池里能路由的）原样保留，
/// 不认识的按「未知模型」策略改成默认模型或原样转发。
pub fn effective_model(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    default_model: &str,
    requested: &str,
) -> String {
    effective_model_detailed(gateway, binding, default_model, requested).0
}

/// 同 [`effective_model`]，另外返回是否按「未知模型 → 默认模型」策略改写过（#2874）。
/// 这种改写会把请求整个换到默认模型所在的供应商，用户在 Codex 里看不出来，要记日志。
fn effective_model_detailed(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    default_model: &str,
    requested: &str,
) -> (String, bool) {
    let requested = requested.trim();
    if requested.is_empty() {
        return (default_model.to_string(), false);
    }
    // Claude Desktop 选的非 Claude 模型带的是数字别名；Codex 非 ASCII 别名走纯 ASCII 传输标识。
    // 先还原成逻辑模型名再走下面的规则。
    let aliased = claude_alias_target(gateway, binding, requested)
        .or_else(|| codex_alias_target(gateway, binding, requested));
    let requested = aliased.as_deref().unwrap_or(requested);
    // 审批模型（#2703）：codex-auto-review 改发到绑定指定的模型，优先于目录匹配与未知模型策略
    // （池里的 ChatGPT 账号可能把 codex-auto-review 列进模型表，那样会直接落到订阅额度上）。
    if requested == crate::aggregate_catalog::CODEX_AUTO_REVIEW_MODEL {
        let (review, _) = crate::model_suffix::parse_model_suffix(binding.auto_review_model.trim());
        let review = review.trim();
        if !review.is_empty() {
            return (review.to_string(), false);
        }
    }
    let (requested_slug, _) = crate::model_suffix::parse_model_suffix(requested);
    if binding.selection_for(&requested_slug).is_some() {
        return (requested_slug, false);
    }
    if is_disabled_group_model(gateway, &requested_slug) {
        return (requested_slug, false);
    }
    let declared = binding.declared_models();
    if declared
        .iter()
        .any(|model| model.eq_ignore_ascii_case(&requested_slug))
        || model_is_routable(gateway, binding, &requested_slug)
    {
        return (requested_slug, false);
    }
    // `<供应商 id>/<模型>` 的供应商不在这个 Agent 的池里（删了 / 关了 / 被排除）时，不按「未知模型」
    // 改写成默认模型（#3179：`<直连供应商>/gpt-6.1-sol` 被静默换成默认的 gpt-6-astra）。
    // 池里有别家提供同名模型的，原样交给 expand_model 去掉前缀路由（#2897）；前缀是网关里
    // 还在的供应商、池里又没人提供同名模型的，原样留着，由 resolve_plan 明确报错。
    if unpooled_qualified_bare(gateway, binding, &requested_slug).is_some()
        || unpooled_provider_prefix(gateway, binding, &requested_slug).is_some()
    {
        return (requested_slug, false);
    }
    match binding.unknown_model {
        UnknownModelPolicy::MapToDefault if !default_model.is_empty() => {
            let mapped = !default_model.eq_ignore_ascii_case(&requested_slug);
            (default_model.to_string(), mapped)
        }
        _ => (requested_slug, false),
    }
}

/// 同一个 Agent 的同一个模型名，改写日志 60 秒最多记一次：未知模型的每个请求都会走到这里。
fn should_log_model_rewrite(agent: &str, requested: &str) -> bool {
    static LAST: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let key = format!("{agent}\u{0}{requested}");
    let now = Instant::now();
    let Ok(mut last) = LAST.get_or_init(|| Mutex::new(HashMap::new())).lock() else {
        return false;
    };
    if last
        .get(&key)
        .is_some_and(|at| now.duration_since(*at) < Duration::from_secs(60))
    {
        return false;
    }
    last.retain(|_, at| now.duration_since(*at) < Duration::from_secs(600));
    last.insert(key, now);
    true
}

/// `<供应商 id>/<模型>` → (供应商, 模型)。供应商必须是这个 Agent 能用的。
///
/// 模型名本身可能带 `/`（如 OpenRouter 的 `openai/gpt-5`）：池里有供应商把整串当模型名声明时，
/// 按裸模型处理，不拆前缀；没人声明整串时才当成「供应商 id/模型」。
fn qualified_provider<'a>(
    gateway: &'a GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Option<(&'a RelayProfile, String)> {
    qualified_in(&binding_pool_relays(gateway, binding), model)
}

/// #3743：只根据已确认的父供应商为裸模型补前缀，不猜测组或裸模型实际命中了哪家。
pub(super) fn subagent_model_on_parent_provider(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    parent: &str,
    requested: &str,
) -> Option<String> {
    let (model, _) = crate::model_suffix::parse_model_suffix(requested.trim());
    if model.is_empty()
        || model.contains('/')
        || is_pattern(&model)
        || binding.selection_for(&model).is_some()
        || gateway.auto_groups.contains_key(&model.to_ascii_lowercase())
        || group_by_model(gateway, parent).is_some()
    {
        return None;
    }
    let resolve = |name: &str| {
        selected_provider(gateway, binding, name).ok()?.or_else(|| {
            qualified_provider(gateway, binding, name)
                .map(|(relay, upstream)| (relay.clone(), upstream))
        })
    };
    let (relay, _) = resolve(parent)?;
    // 限定名本身能路由任意模型，不能据此推断供应商提供它。再排除同名原生模型、选项或组冲突。
    if !serves(&relay, &model) {
        return None;
    }
    let qualified = format!("{}/{model}", relay.id);
    if group_by_model(gateway, &qualified).is_some() {
        return None;
    }
    let (target, upstream) = resolve(&qualified)?;
    (target.id == relay.id && upstream == model).then_some(qualified)
}

pub(super) fn has_explicit_model_identity(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> bool {
    let (model, _) = crate::model_suffix::parse_model_suffix(model.trim());
    if binding.selection_for(&model).is_some() {
        return true;
    }
    if group_by_model(gateway, &model).is_some() {
        return true;
    }
    let relays = binding_pool_relays(gateway, binding);
    if declared_by_any(&relays, &model) {
        return false;
    }
    if model
        .strip_prefix(GROUP_MODEL_PREFIX)
        .is_some_and(|id| !id.is_empty())
    {
        return true;
    }
    let Some((provider, name)) = model.split_once('/') else {
        return false;
    };
    !name.trim().is_empty()
        && gateway
            .providers
            .iter()
            .any(|entry| entry.relay.id.eq_ignore_ascii_case(provider))
}

pub(super) fn model_identity_kind(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> &'static str {
    if binding.selection_for(model).is_some() {
        "provider"
    } else if group_by_model(gateway, model).is_some() {
        "group"
    } else if qualified_provider(gateway, binding, model).is_some() {
        "provider"
    } else {
        "bare"
    }
}

/// 不区分大小写剥离本家 `<relay.id>/` 前缀；未命中或剥离后为空时原样返回（#3488）。
pub(crate) fn strip_self_prefix<'a>(relay_id: &str, model: &'a str) -> &'a str {
    let Some((prefix, rest)) = model.split_once('/') else {
        return model;
    };
    let rest = rest.trim();
    if !rest.is_empty() && prefix.trim().eq_ignore_ascii_case(relay_id.trim()) {
        rest
    } else {
        model
    }
}

/// [`qualified_provider`] 的规则，作用在给定的供应商列表上。
fn qualified_in<'a>(
    relays: &[&'a RelayProfile],
    model: &str,
) -> Option<(&'a RelayProfile, String)> {
    if model.starts_with(GROUP_MODEL_PREFIX) {
        return None;
    }
    let (prefix, rest) = model.split_once('/')?;
    if rest.trim().is_empty() || declared_by_any(relays, model) {
        return None;
    }
    relays
        .iter()
        .copied()
        .find(|relay| relay.id.eq_ignore_ascii_case(prefix))
        .map(|relay| (relay, rest.trim().to_string()))
}

/// `<前缀>/<模型>` 形式、前缀不是池内供应商、整串也没人当模型名声明时，拆出 (前缀, 模型)。
fn unpooled_qualified<'m>(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &'m str,
) -> Option<(&'m str, &'m str)> {
    if model.starts_with(GROUP_MODEL_PREFIX) || is_pattern(model) {
        return None;
    }
    let (prefix, rest) = model.split_once('/')?;
    let rest = rest.trim();
    if rest.is_empty()
        || qualified_provider(gateway, binding, model).is_some()
        || declared_by_any(&binding_pool_relays(gateway, binding), model)
    {
        return None;
    }
    Some((prefix, rest))
}

/// 池外供应商的限定名，池里有别家提供去掉前缀的同名模型时，返回那个模型名（expand_model 的 #2897 规则）。
fn unpooled_qualified_bare<'m>(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &'m str,
) -> Option<&'m str> {
    let (_, rest) = unpooled_qualified(gateway, binding, model)?;
    binding_pool_relays(gateway, binding)
        .iter()
        .any(|relay| serves(relay, rest))
        .then_some(rest)
}

/// 限定名的前缀是网关里还在、但这个 Agent 用不了（关了 / 被排除）的供应商时返回它。
fn unpooled_provider_prefix<'a>(
    gateway: &'a GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Option<&'a GatewayProvider> {
    let (prefix, _) = unpooled_qualified(gateway, binding, model)?;
    gateway
        .providers
        .iter()
        .find(|provider| provider.relay.id.eq_ignore_ascii_case(prefix))
}

/// 列表里有没有供应商把这个完整名字当模型名声明。
fn declared_by_any(relays: &[&RelayProfile], model: &str) -> bool {
    relays.iter().any(|relay| serves(relay, model))
}

/// 已登记的选择不能因供应商变化或完整原生名称冲突而改派。
fn selected_provider(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> anyhow::Result<Option<(RelayProfile, String)>> {
    if let Some(choice) = binding.native_model_default(model) {
        return super::native_models::resolve(gateway, binding, model, choice)
            .map(Some)
            .with_context(|| format!("原生模型 {model} 的固定供应商或账号不可用，请在「连接与供应商」重新选择"));
    }
    let Some(selection) = binding.selection_for(model) else {
        return Ok(None);
    };
    let provider = gateway
        .provider(&selection.provider_id)
        .filter(|provider| {
            !selection.provider_removed
                && relay_allowed_for_binding(gateway, binding, &provider.relay)
                && provider.source == selection.provider_source
        })
        .context("所选模型的供应商不可用或来源已变化，请重新选择模型")?;
    let relays = binding_pool_relays(gateway, binding);
    if model
        .get(..GROUP_MODEL_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(GROUP_MODEL_PREFIX))
        || is_pattern(model)
        || declared_by_any(&relays, model)
    {
        bail!("所选模型 {model} 与其他模型名称冲突，请重新选择模型");
    }
    Ok(Some((provider.relay.clone(), selection.upstream_model_name())))
}

pub(crate) fn check_selected_default(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> anyhow::Result<()> {
    selected_provider(gateway, binding, model).map(|_| ())
}

/// 删除供应商 `id` 后，模型组成员 `member` 是不是还指向别的东西（不该跟着删）：
/// 只有以 `<id>/` 开头的成员才可能指向它；其中剩下的供应商把整串声明成模型名的、
/// 或是通配符且还能匹配到剩下的模型的，保留。`remaining` 是删掉之后的池（不看开关）。
pub fn member_outlives_provider(remaining: &[GatewayProvider], id: &str, member: &str) -> bool {
    let member = member.trim();
    let Some(rest) = member
        .get(..id.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(id))
        .and_then(|_| member[id.len()..].strip_prefix('/'))
    else {
        return true;
    };
    if rest.trim().is_empty() {
        return false;
    }
    let relays: Vec<&RelayProfile> = remaining.iter().map(|provider| &provider.relay).collect();
    if is_pattern(member) {
        return relays.iter().any(|relay| {
            relay_models(relay)
                .iter()
                .any(|model| pattern_hits(member, relay, model, &relays))
        });
    }
    declared_by_any(&relays, member)
}

/// 路由组成员（或图像输入模型）对这个 Agent 来说为什么用不了（#2972）；能用、或说不清是谁的模型时为 None。
/// `gateway` 要已经换成这个 Agent 的视角（[`GatewaySettings::for_agent`]），`binding` 是它的绑定。
///
/// 成员不会因为这些原因被删掉：供应商重新接入该 Agent、重新打开后自动恢复可用。用不了的成员
/// 本来就展开不出候选（[`binding_pool_relays`] 只给打开、没被排除的供应商），这里只是给界面说明原因。
pub fn member_unavailable_reason(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    member: &str,
) -> Option<&'static str> {
    let member = member.trim();
    if member.is_empty() {
        return None;
    }
    if let Some(id) = member
        .get(..GROUP_MODEL_PREFIX.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(GROUP_MODEL_PREFIX))
        .map(|_| &member[GROUP_MODEL_PREFIX.len()..])
    {
        return match gateway
            .groups
            .iter()
            .find(|group| group.id.eq_ignore_ascii_case(id))
        {
            None => Some("模型组不存在"),
            Some(group) if group.disabled => Some("模型组已停用"),
            Some(_) => None,
        };
    }
    let pool = binding_pool_relays(gateway, binding);
    let all: Vec<&RelayProfile> = gateway.providers.iter().map(|provider| &provider.relay).collect();
    // 本来会提供它的供应商（不看开关和挑选）：这个 Agent 一家都用不了时才算不可用。
    let owners: Vec<&GatewayProvider> = if is_pattern(member) {
        if pool.iter().any(|relay| {
            relay_models(relay)
                .iter()
                .any(|model| pattern_hits(member, relay, model, &pool))
        }) {
            return None;
        }
        gateway
            .providers
            .iter()
            .filter(|provider| {
                relay_models(&provider.relay)
                    .iter()
                    .any(|model| pattern_hits(member, &provider.relay, model, &all))
            })
            .collect()
    } else {
        if qualified_provider(gateway, binding, member).is_some() || declared_by_any(&pool, member) {
            return None;
        }
        if declared_by_any(&all, member) {
            gateway
                .providers
                .iter()
                .filter(|provider| serves(&provider.relay, member))
                .collect()
        } else {
            member
                .split_once('/')
                .filter(|(_, rest)| !rest.trim().is_empty())
                .and_then(|(prefix, _)| {
                    gateway
                        .providers
                        .iter()
                        .find(|provider| provider.relay.id.eq_ignore_ascii_case(prefix))
                })
                .into_iter()
                .collect()
        }
    };
    if owners.is_empty() {
        return None;
    }
    // 有打开的、只是这个 Agent 没用它：说「未接入」，重新勾选就能恢复；全关了才说「已关闭」。
    if owners.iter().any(|provider| provider.enabled) {
        Some("未接入该 Agent")
    } else {
        Some("供应商已关闭")
    }
}

/// 展示时使用当前组名；请求里的模型 ID 保持不变。
pub fn model_display_name<'a>(gateway: &'a GatewaySettings, model: &'a str) -> &'a str {
    group_by_model(gateway, model)
        .map(|group| group.name.as_str())
        .unwrap_or(model)
}

fn group_by_model<'a>(gateway: &'a GatewaySettings, model: &str) -> Option<&'a GatewayGroup> {
    let prefix = model.get(..GROUP_MODEL_PREFIX.len())?;
    if !prefix.eq_ignore_ascii_case(GROUP_MODEL_PREFIX) {
        return None;
    }
    let id = &model[GROUP_MODEL_PREFIX.len()..];
    gateway
        .groups
        .iter()
        .find(|group| group.id.eq_ignore_ascii_case(id))
}

/// 停用组的引用不能作为普通未知模型改写或转发。
pub fn is_disabled_group_model(gateway: &GatewaySettings, model: &str) -> bool {
    let (model, _) = crate::model_suffix::parse_model_suffix(model.trim());
    group_by_model(gateway, &model).is_some_and(|group| group.disabled)
}

/// 这个模型名走哪个组：`group/<id>` 是自建的组；多家都有的裸模型名走它的自动组（生效时）。
fn group_for(gateway: &GatewaySettings, model: &str) -> Option<GatewayGroup> {
    group_by_model(gateway, model)
        .filter(|group| !group.disabled)
        .cloned()
        .or_else(|| active_auto_group(gateway, model))
}

/// 在嵌套组、候选预判和实际分配之间保留同一请求的 Agent 和用途。
#[derive(Clone, Copy, Default)]
struct GroupExpansion<'a> {
    agent: Option<&'a ToolId>,
    purpose: RequestPurpose,
    conversation: Option<&'a str>,
    advance: bool,
}

impl GroupExpansion<'_> {
    fn preview(self) -> Self {
        Self { advance: false, ..self }
    }
}

/// 一个模型名展开成 (供应商, 发给它的模型) 列表。
fn expand_model(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
    depth: usize,
    visiting: &mut Vec<String>,
    expansion: GroupExpansion<'_>,
) -> Vec<(RelayProfile, String)> {
    if is_disabled_group_model(gateway, model) {
        return Vec::new();
    }
    if let Some(group) = group_for(gateway, model) {
        return expand_group(gateway, binding, &group, depth, visiting, expansion);
    }
    if is_pattern(model) {
        return expand_pattern(gateway, binding, model);
    }
    if let Some((relay, upstream)) = qualified_provider(gateway, binding, model) {
        return vec![(relay.clone(), upstream)];
    }
    let pool = binding_pool_relays(gateway, binding);
    let serving: Vec<(RelayProfile, String)> = pool
        .iter()
        .filter(|relay| serves(relay, model))
        .map(|relay| ((*relay).clone(), model.to_string()))
        .collect();
    if !serving.is_empty() {
        return serving;
    }
    // `<供应商 id>/<模型>` 指向的供应商已经不在池里（删了 / 关了 / 被挑选排除），又没人把整串当
    // 模型名声明：前缀只是 Codex++ 的供应商 id，原样发给别家上游必然报「无权访问模型」（#2897）。
    // 池里有别家提供去掉前缀的同名模型时，改由它们回答。只对 Agent 直接请求的模型（depth 0）这样做：
    // 路由组成员钉在某家上，那家关了就该跳过，不能换成别家。
    if depth == 0
        && let Some((_, rest)) = model.split_once('/')
        && !model.starts_with(GROUP_MODEL_PREFIX)
        && !rest.trim().is_empty()
    {
        let rest = rest.trim();
        return pool
            .into_iter()
            .filter(|relay| serves(relay, rest))
            .map(|relay| (relay.clone(), rest.to_string()))
            .collect();
    }
    Vec::new()
}

/// 成员是不是通配符。
pub fn is_pattern(model: &str) -> bool {
    model.contains('*')
}

/// 通配符匹配：`*` 匹配任意一段字符（包括 `/`），不区分大小写。
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let text = text.to_ascii_lowercase();
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if parts.len() == 1 {
        return text == first;
    }
    if !text.starts_with(first) || text.len() < first.len() + last.len() || !text.ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(index) => rest = &rest[index + part.len()..],
            None => return false,
        }
    }
    true
}

/// 通配符成员展开成池里匹配的 (供应商, 模型)：`<供应商 id>/<模型>` 或裸模型名能匹配上就算，
/// 按池顺序、各供应商自己的模型顺序。
fn expand_pattern(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    pattern: &str,
) -> Vec<(RelayProfile, String)> {
    let pool = binding_pool_relays(gateway, binding);
    let mut relays = Vec::new();
    for relay in &pool {
        for model in relay_models(relay) {
            if pattern_hits(pattern, relay, &model, &pool) {
                relays.push(((*relay).clone(), model));
            }
        }
    }
    relays
}

/// 通配符是否选中某个供应商的某个模型，口径和写死的成员一致：裸模型名匹配就算；
/// `<供应商 id>/<模型>` 匹配也算，但这串如果被池里别的供应商声明成了完整模型名
/// （写死时会按裸模型走那一家），就不再算这个供应商的。
fn pattern_hits(pattern: &str, relay: &RelayProfile, model: &str, pool: &[&RelayProfile]) -> bool {
    if glob_matches(pattern, model) {
        return true;
    }
    let qualified = format!("{}/{model}", relay.id);
    glob_matches(pattern, &qualified) && !declared_by_any(pool, &qualified)
}

/// 通配符现在匹配到的 `<供应商 id>/<模型>`（所有打开的供应商，不看 Agent 的挑选），界面显示用。
pub fn pattern_matches(gateway: &GatewaySettings, pattern: &str) -> Vec<String> {
    expand_pattern(gateway, &AgentBinding::default(), pattern)
        .into_iter()
        .map(|(relay, model)| format!("{}/{model}", relay.id))
        .collect()
}

/// 模型组展开：按模式决定从哪个成员开始，成员依次展开（嵌套组递归，出现环或太深时跳过）；
/// 「额度优先」「速度优先」展开后再按额度 / 速度给所有上游排先后。
fn expand_group(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    group: &GatewayGroup,
    depth: usize,
    visiting: &mut Vec<String>,
    expansion: GroupExpansion<'_>,
) -> Vec<(RelayProfile, String)> {
    if depth >= MAX_GROUP_DEPTH || visiting.contains(&group.id) {
        return Vec::new();
    }
    // 固定命中时只预览本轮顺序，连嵌套组也不占用新会话的槽位。已失效的固定按新会话分配。
    if expansion.advance && visiting.is_empty()
        && matches!(group.mode, GroupMode::Rotate | GroupMode::Weighted)
        && let (Some(agent), Some(conversation), Some(ttl)) =
            (expansion.agent, expansion.conversation, sticky_ttl(group.sticky))
        && let Some(answer) = recall_answer(agent, group, conversation, Instant::now(), ttl)
    {
        let preview = expand_group(gateway, binding, group, depth, visiting, expansion.preview());
        let mut gate = super::quota::DispatchGate::default();
        for (relay, model) in &preview {
            match gate.check_member_for(gateway, relay, model, expansion.purpose, Instant::now()) {
                Ok(keys) if relay.id == answer.relay && *model == answer.model && !keys.available.is_empty() => {
                    return preview;
                }
                Err(error) if error.action == super::store::SubscriptionLimitAction::Stop => break,
                _ => {}
            }
        }
    }
    visiting.push(group.id.clone());
    let mut relays: Vec<(RelayProfile, String)> = Vec::new();
    for (member, member_advance) in
        select_group_members_for_expansion(gateway, binding, group, depth, visiting, expansion)
    {
        for (relay, model) in expand_model(
            gateway,
            binding,
            member.model.trim(),
            depth + 1,
            visiting,
            GroupExpansion { advance: member_advance, ..expansion },
        ) {
            if !relays
                .iter()
                .any(|(known, known_model)| known.id == relay.id && *known_model == model)
            {
                relays.push((relay, model));
            }
        }
    }
    visiting.pop();
    match group.mode {
        GroupMode::Usage => sort_by_quota(gateway, &mut relays, expansion.purpose),
        GroupMode::Fast => sort_by_speed(&mut relays),
        _ => {}
    }
    relays
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberQuotaClass {
    Empty,
    Available { has_non_subscription: bool },
    BlockedStop,
    BlockedSkippable { next_permitted_only: bool },
}

fn classify_member_quota(
    gateway: &GatewaySettings,
    relays: &[(RelayProfile, String)],
    purpose: RequestPurpose,
) -> MemberQuotaClass {
    if relays.is_empty() {
        return MemberQuotaClass::Empty;
    }
    let mut has_available = false;
    let mut has_non_subscription = false;
    let mut has_stop = false;
    let mut has_next_permitted = false;
    for (relay, model) in relays {
        let mut gate = crate::gateway::quota::DispatchGate::default();
        match gate.check_member_for(gateway, relay, model, purpose, Instant::now()) {
            Ok(keys) if !keys.is_empty() => {
                has_available = true;
                has_non_subscription |= !crate::official_login::member_uses_official_login_transport(relay);
            }
            Ok(_) => {}
            Err(error) => match error.action {
                crate::gateway::store::SubscriptionLimitAction::Stop => has_stop = true,
                crate::gateway::store::SubscriptionLimitAction::NextPermitted => {
                    has_next_permitted = true;
                }
                crate::gateway::store::SubscriptionLimitAction::ApiFallback => {}
            },
        }
    }
    if has_available {
        MemberQuotaClass::Available {
            has_non_subscription,
        }
    } else if has_stop {
        MemberQuotaClass::BlockedStop
    } else {
        MemberQuotaClass::BlockedSkippable {
            next_permitted_only: has_next_permitted,
        }
    }
}

/// 按权重 / 轮换展开前先将确定会被本地额度策略跳过（且不违背 `Stop` / `NextPermitted` 边界）
/// 或展开为空的成员移出本轮槽位分配，避免受限成员的权重全数倾斜到紧邻的下一成员；
/// 这些成员仍保留在列表末尾，供预览和后续 `DispatchGate` 兜底处理，恢复可用后自动按原权重回归。
fn select_group_members_for_expansion(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    group: &GatewayGroup,
    depth: usize,
    visiting: &mut Vec<String>,
    expansion: GroupExpansion<'_>,
) -> Vec<(GroupMember, bool)> {
    let advance = expansion.advance;
    if !matches!(group.mode, GroupMode::Weighted | GroupMode::Rotate) || group.members.len() < 2 {
        return ordered_members(group, expansion)
            .into_iter()
            .map(|member| (member, advance))
            .collect();
    }
    let classes: Vec<MemberQuotaClass> = group
        .members
        .iter()
        .map(|member| {
            let preview = expand_model(
                gateway,
                binding,
                member.model.trim(),
                depth + 1,
                visiting,
                expansion.preview(),
            );
            classify_member_quota(gateway, &preview, expansion.purpose)
        })
        .collect();
    let any_available = classes
        .iter()
        .any(|class| matches!(class, MemberQuotaClass::Available { .. }));
    if !any_available {
        return ordered_members(group, expansion)
            .into_iter()
            .map(|member| (member, advance))
            .collect();
    }
    let any_available_non_subscription = classes.iter().any(|class| {
        matches!(
            class,
            MemberQuotaClass::Available {
                has_non_subscription: true
            }
        )
    });
    let mut active = Vec::with_capacity(group.members.len());
    let mut deferred = Vec::new();
    for (member, class) in group.members.iter().cloned().zip(classes) {
        let defer = match class {
            MemberQuotaClass::Empty => true,
            MemberQuotaClass::BlockedSkippable {
                next_permitted_only: false,
            } => true,
            MemberQuotaClass::BlockedSkippable {
                next_permitted_only: true,
            } => !any_available_non_subscription,
            MemberQuotaClass::Available { .. } | MemberQuotaClass::BlockedStop => false,
        };
        if defer {
            deferred.push(member);
        } else {
            active.push(member);
        }
    }
    if deferred.is_empty() || active.is_empty() {
        return ordered_members(group, expansion)
            .into_iter()
            .map(|member| (member, advance))
            .collect();
    }
    ordered_member_slice(&group.id, group.mode, &group.pick, &active, expansion)
        .into_iter()
        .map(|member| (member, advance))
        .chain(deferred.into_iter().map(|member| (member, false)))
        .collect()
}

/// 模型组的图像输入模型展开成 (供应商, 模型)（#3150）；没设图像输入模型时为空。
/// 按组成员的口径展开（depth 1）：`<供应商 id>/<模型>` 钉在那一家，那家关了就是不可用，
/// 不换成别家的同名模型；指向自己的组时视为环，展开为空。
fn expand_image_input_model(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    group: &GatewayGroup,
    expansion: GroupExpansion<'_>,
) -> Vec<(RelayProfile, String)> {
    let image = group.image_input_model.trim();
    if image.is_empty() {
        return Vec::new();
    }
    expand_model(gateway, binding, image, 1, &mut vec![group.id.clone()], expansion)
}

/// 目录用：模型组的图像输入模型实际会发给哪些（供应商, 上游模型），不推进轮换位置。
pub fn group_image_input_members(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    group: &GatewayGroup,
) -> Vec<(RelayProfile, String)> {
    expand_image_input_model(gateway, binding, group, GroupExpansion::default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GatewayMemoryStage {
    Extract,
    Consolidation,
}

impl GatewayMemoryStage {
    fn from_model(slug: &str) -> Option<Self> {
        match slug.trim() {
            crate::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL => Some(Self::Extract),
            crate::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL => Some(Self::Consolidation),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Extract => "提取",
            Self::Consolidation => "整合",
        }
    }

    fn configured_target<'a>(self, binding: &'a AgentBinding) -> &'a str {
        match self {
            Self::Extract => binding.memory_extract_model.trim(),
            Self::Consolidation => binding.memory_consolidation_model.trim(),
        }
    }
}

/// 全局聚合模式记忆托管模型（`cpx-memory/extract` / `cpx-memory/consolidation`，#3718）对应的配置目标；
/// 非记忆托管模型返回 `None`。
pub fn codex_memory_target_model<'a>(binding: &'a AgentBinding, slug: &str) -> Option<&'a str> {
    GatewayMemoryStage::from_model(slug).map(|stage| stage.configured_target(binding))
}

/// 严格展开全局聚合的记忆目标模型（#3718）：
/// - `<供应商 id>/<模型>` 仅命中该供应商且要求其确实提供该模型，绝不剥离前缀回退到其他供应商；
/// - `group/<组 id>` 按 `depth = 1` 严格展开并过滤已不再提供对应模型的成员；
/// - 裸模型名仅匹配当前 Agent 池内提供该模型的供应商，绝不按「未知模型」改写成默认模型。
fn expand_strict_memory_target(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    stage: GatewayMemoryStage,
    requested_slug: &str,
    expansion: GroupExpansion<'_>,
) -> anyhow::Result<(String, Option<GatewayGroup>, Vec<(RelayProfile, String)>)> {
    let stage_label = stage.label();
    let raw_target = stage.configured_target(binding);
    let (target, _) = crate::model_suffix::parse_model_suffix(raw_target);
    let target = target.trim();
    if target.is_empty() {
        bail!(
            "Codex 未配置记忆{stage_label}模型，无法路由 {requested_slug}；请在本地服务「Codex → 高级」重新选择或清除残留的 [memories] 托管项"
        );
    }
    let selection = match stage {
        GatewayMemoryStage::Extract => binding.memory_extract_target.as_ref(),
        GatewayMemoryStage::Consolidation => binding.memory_consolidation_target.as_ref(),
    };
    let unavailable = || anyhow::anyhow!(
        "记忆{stage_label}模型 {target} 的原目标不可用，没有改发给其他供应商；请在本地服务「Codex → 高级」重新选择记忆{stage_label}模型"
    );
    expand_strict_target(gateway, binding, target, selection, expansion, unavailable)
}

fn expand_strict_target(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    target: &str,
    selection: Option<&MemoryTarget>,
    expansion: GroupExpansion<'_>,
    unavailable: impl Fn() -> anyhow::Error + Copy,
) -> anyhow::Result<(String, Option<GatewayGroup>, Vec<(RelayProfile, String)>)> {
    // 固定选择绝不交给 qualified_provider 或 group_for 推断。其他供应商可能恰好声明了整个限定名。
    let group = match selection {
        Some(MemoryTarget::Provider { selection, .. }) => {
            let upstream = selection.upstream_model_name();
            let provider = gateway.provider(&selection.provider_id).filter(|provider| {
                !selection.provider_removed
                    && selection.model_name() == target
                    && provider.source == selection.provider_source
                    && relay_allowed_for_binding(gateway, binding, &provider.relay)
                    && serves(&provider.relay, &upstream)
            }).ok_or_else(unavailable)?;
            return Ok((target.to_owned(), None, vec![(provider.relay.clone(), upstream)]));
        }
        Some(MemoryTarget::Group) => Some(
            group_by_model(gateway, target)
                .filter(|group| !group.disabled)
                .cloned()
                .ok_or_else(unavailable)?,
        ),
        Some(MemoryTarget::Auto) => active_auto_group(gateway, target),
        None => return Err(unavailable()),
    };
    let relays: Vec<_> = if let Some(group) = &group {
        expand_group(gateway, binding, group, 1, &mut Vec::new(), expansion)
            .into_iter()
            .filter(|(relay, upstream)| {
                serves(relay, upstream)
                    && (!matches!(selection, Some(MemoryTarget::Auto)) || upstream.eq_ignore_ascii_case(target))
            })
            .collect()
    } else {
        binding_pool_relays(gateway, binding)
            .into_iter()
            .filter(|relay| serves(relay, target))
            .map(|relay| (relay.clone(), target.to_owned()))
            .collect()
    };
    if relays.is_empty() {
        return Err(unavailable());
    }
    Ok((target.to_owned(), group, relays))
}

/// 目录用：全局聚合记忆托管模型实际会发给哪些（供应商, 上游模型），不推进轮换位置。
pub fn codex_memory_target_members(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    slug: &str,
) -> Vec<(RelayProfile, String)> {
    let Some(stage) = GatewayMemoryStage::from_model(slug) else {
        return Vec::new();
    };
    expand_strict_memory_target(gateway, binding, stage, slug.trim(), GroupExpansion::default())
        .map(|(_, _, relays)| relays)
        .unwrap_or_default()
}

/// 请求上下文里有没有图片（#3150）。认 Responses（`input_image` 和电脑截图）、Chat Completions（`image_url`）、
/// Anthropic（`image`）与 Gemini（`inlineData` / `fileData` 的 `image/*`）几种写法，
/// 历史消息、工具输出里的图片也算。只看消息字段（`input` / `messages` / `contents`），
/// 不看工具定义等别处，免得 JSON Schema 里的同名字段误判。
pub fn request_has_images(request: &serde_json::Value) -> bool {
    ["input", "messages", "contents"]
        .iter()
        .filter_map(|key| request.get(*key))
        .any(value_has_image)
}

fn value_has_image(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Array(items) => items.iter().any(value_has_image),
        Value::Object(map) => {
            if map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| {
                    matches!(kind, "input_image" | "computer_screenshot" | "image_url" | "image")
                })
            {
                return true;
            }
            let gemini_image = ["inlineData", "inline_data", "fileData", "file_data"]
                .iter()
                .filter_map(|key| map.get(*key))
                .filter_map(|data| data.get("mimeType").or_else(|| data.get("mime_type")))
                .filter_map(Value::as_str)
                .any(|mime| mime.trim().to_ascii_lowercase().starts_with("image/"));
            gemini_image || map.values().any(value_has_image)
        }
        _ => false,
    }
}

/// 额度优先：有余量的按剩余比例从多到少，其次是没有额度数据的（保持原顺序），用完的排最后。
fn sort_by_quota(
    gateway: &GatewaySettings,
    relays: &mut Vec<(RelayProfile, String)>,
    purpose: RequestPurpose,
) {
    let now = Instant::now();
    let mut ranked = Vec::with_capacity(relays.len());
    for (relay, model) in relays.drain(..) {
        let mut gate = super::quota::DispatchGate::default();
        let rank = match gate.check_member_for(gateway, &relay, &model, purpose, now) {
            Ok(keys) => {
                // 只用本次可以派发的凭据。未知排在正余额之后，已耗尽排在未知之后。
                let remaining = keys.available.iter()
                    .filter_map(|key| super::quota::remaining_for_relay(&key.relay))
                    .reduce(f64::max);
                Some(match remaining {
                    Some(left) if left > 0.0 => left,
                    None => 0.0,
                    Some(_) => -1.0,
                })
            }
            Err(error) if error.action == super::store::SubscriptionLimitAction::ApiFallback => Some(-1.0),
            // 不把后面的付费成员排到禁止 API 回退的订阅之前。
            Err(_) => None,
        };
        ranked.push((rank, (relay, model)));
    }
    for segment in ranked.split_mut(|(rank, _)| rank.is_none()) {
        segment.sort_by(|a, b| b.0.unwrap_or_default().total_cmp(&a.0.unwrap_or_default()));
    }
    relays.extend(ranked.into_iter().map(|(_, relay)| relay));
}

#[derive(Default)]
struct PermittedMember {
    relay: RelayProfile,
    model: String,
    keys: key_pool::KeyOrder,
}

/// 在原顺序通过 DispatchGate 后，只交换放行的官方订阅。单个订阅沿用组原有的固定和顶替规则。
fn sort_subscription_slots(gateway: &GatewaySettings, permitted: &mut [PermittedMember]) -> bool {
    let slots: Vec<_> = permitted
        .iter()
        .enumerate()
        .filter(|(_, member)| crate::official_login::member_uses_official_login_transport(&member.relay))
        .map(|(index, _)| index)
        .collect();
    if slots.len() < 2 {
        return false;
    }
    let mut subscriptions: Vec<_> = slots
        .iter()
        .map(|&index| std::mem::take(&mut permitted[index]))
        .collect();
    subscriptions.sort_by_cached_key(|member| best_reset_priority_rank(gateway, &member.keys));
    for (index, subscription) in slots.into_iter().zip(subscriptions) {
        permitted[index] = subscription;
    }
    true
}

/// 速度优先：还没试过的先试一次，其余按平均首包耗时从快到慢；失败过的按连续失败次数加罚时，
/// 排到能用的成员后面（试过一次失败了就不会再排第一）。
fn sort_by_speed(relays: &mut [(RelayProfile, String)]) {
    relays.sort_by_key(|(relay, model)| {
        crate::gateway::speed::rank(&relay.id, model)
            .map_or((0, Duration::ZERO), |latency| (1, latency))
    });
}

/// 临时顶替的分类：用于区分「更靠前成员额度耗尽」与普通错误（5xx / 网络 / 普通限流）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum FallbackKind {
    #[default]
    None,
    /// 普通故障触发的临时顶替，保持完整 10 分钟固定避免抖动。
    Other,
    /// 更靠前成员因额度耗尽被顶替；该成员额度重置并确认可用后，在安全边界立即切回。
    QuotaExhausted,
}

impl FallbackKind {
    pub(super) fn is_fallback(self) -> bool {
        !matches!(self, Self::None)
    }

    pub(super) fn as_db_int(self) -> i64 {
        match self {
            Self::None => 0,
            Self::Other => 1,
            Self::QuotaExhausted => 2,
        }
    }

    pub(super) fn from_db_int(value: i64) -> Self {
        match value {
            0 => Self::None,
            2 => Self::QuotaExhausted,
            _ => Self::Other,
        }
    }

    fn from_flags(was_fallback: bool, quota_exhausted: bool) -> Self {
        if !was_fallback {
            Self::None
        } else if quota_exhausted {
            Self::QuotaExhausted
        } else {
            Self::Other
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct RecalledAnswer {
    pub relay: String,
    pub model: String,
    pub fallback: FallbackKind,
}

/// (Agent, 组 id, 会话) → (供应商 id, 模型, 记下的时间, 这条的有效期, 是否临时顶替, 是否因额度耗尽顶替)。
type StickyTable = HashMap<(ToolId, String, String), (String, String, Instant, Duration, bool, bool)>;

fn sticky_table() -> &'static Mutex<StickyTable> {
    static TABLE: OnceLock<Mutex<StickyTable>> = OnceLock::new();
    TABLE.get_or_init(Mutex::default)
}

pub(super) fn fallback_kind(
    plan: &RoutePlan,
    candidate: &GatewayCandidate,
    held: Option<FallbackKind>,
) -> FallbackKind {
    let same = |relay: &str, model: &str| {
        relay == candidate.relay.id && model == candidate.upstream_model
    };
    let now = Instant::now();
    let ahead_failed_by_quota = || {
        let pos = plan
            .priority_members
            .iter()
            .position(|member| same(&member.relay_id, &member.upstream_model))
            .unwrap_or(plan.priority_members.len());
        let ahead = &plan.priority_members[..pos];
        ahead
            .iter()
            .any(|member| member.is_quota_exhausted_now(plan.purpose, now))
            && ahead.iter().all(|member| {
                member.statically_blocked || member.is_quota_exhausted_now(plan.purpose, now)
            })
    };
    match &plan.preferred {
        Some((relay, model)) => {
            if same(relay, model) {
                FallbackKind::None
            } else if plan.recalled_fallback && held == Some(FallbackKind::QuotaExhausted) {
                FallbackKind::QuotaExhausted
            } else if ahead_failed_by_quota() {
                FallbackKind::QuotaExhausted
            } else {
                FallbackKind::Other
            }
        }
        None if plan.hold_on_switch => {
            if plan.recalled_fallback
                && let Some(kind) = held.filter(|kind| kind.is_fallback())
            {
                return kind;
            }
            if let Some((displaced_relay, displaced_model)) = &plan.displaced_remembered
                && !same(displaced_relay, displaced_model)
            {
                let displaced_quota = plan.priority_members.iter().any(|member| {
                    member.relay_id == *displaced_relay
                        && member.upstream_model == *displaced_model
                        && member.is_quota_exhausted_now(plan.purpose, now)
                });
                return if displaced_quota {
                    FallbackKind::QuotaExhausted
                } else {
                    FallbackKind::Other
                };
            }
            if plan
                .candidates
                .first()
                .is_some_and(|first| !same(&first.relay.id, &first.upstream_model))
            {
                let switched_from_quota = plan.candidates.iter().take_while(|item| {
                    !same(&item.relay.id, &item.upstream_model)
                }).any(|item| {
                    plan.priority_members.iter().any(|member| {
                        member.relay_id == item.relay.id
                            && member.upstream_model == item.upstream_model
                            && member.is_quota_exhausted_now(plan.purpose, now)
                    })
                });
                return if switched_from_quota {
                    FallbackKind::QuotaExhausted
                } else {
                    FallbackKind::Other
                };
            }
            // 额度优先下：无额度数据的 API 中转站仅因订阅成员额度耗尽才排到前面时，
            // 按额度耗尽临时顶替记录，避免 5 小时耗尽跨过多个 10 分钟后变成 24 小时固定。
            if crate::gateway::quota::quota_for_relay(&candidate.relay).is_none()
                && plan
                    .priority_members
                    .iter()
                    .any(|member| member.is_quota_exhausted_now(plan.purpose, now))
            {
                return FallbackKind::QuotaExhausted;
            }
            if held.is_some_and(FallbackKind::is_fallback) {
                held.unwrap_or(FallbackKind::Other)
            } else {
                FallbackKind::None
            }
        }
        None => {
            // reset_priority 模式下若更靠前的官方订阅在本次请求中途全部额度耗尽并回落到后续成员，
            // 同样标记为额度耗尽临时顶替，待官方订阅恢复后立即切回。
            if !plan.priority_members.is_empty()
                && !crate::official_login::member_uses_official_login_transport(&candidate.relay)
                && ahead_failed_by_quota()
            {
                FallbackKind::QuotaExhausted
            } else {
                FallbackKind::None
            }
        }
    }
}

/// 记下这个会话在组里是哪个上游回答的。没有组、组不固定或没有会话标识时不记。
/// 按优先级排序的组里由后面的成员顶替回答时，只临时固定 [`FALLBACK_STICKY_TTL`]，
/// 而且从第一次顶替算起，不随后续成功续期。
pub fn remember_answer(plan: &RoutePlan, candidate: &GatewayCandidate) {
    let (Some(group), Some(conversation), Some(ttl)) =
        (&plan.group_id, &plan.conversation, plan.sticky_ttl)
    else {
        return;
    };
    if plan.persistent_sticky {
        sticky_store::remember(plan, candidate, group, conversation);
        return;
    }
    let now = Instant::now();
    let mut table = sticky_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (plan.agent.clone(), group.clone(), conversation.clone());
    if table.len() >= STICKY_LIMIT && !table.contains_key(&key) {
        trim_sticky(&mut table, now);
    }
    let existing = table
        .get(&key)
        .filter(|(relay, model, at, ttl, was_fallback, _)| {
            *was_fallback
                && *relay == candidate.relay.id
                && *model == candidate.upstream_model
                && now.duration_since(*at) < *ttl
        })
        .map(|(_, _, at, _, was_fallback, quota_exhausted)| {
            (*at, FallbackKind::from_flags(*was_fallback, *quota_exhausted))
        });
    let fallback = fallback_kind(plan, candidate, existing.map(|(_, kind)| kind));
    let (ttl, at) = if fallback.is_fallback() {
        // 同一个顶替成员还在临时固定期内：保留第一次顶替的时间，到期就回去试前面的成员。
        let since = existing.map_or(now, |(at, _)| at);
        (ttl.min(FALLBACK_STICKY_TTL), since)
    } else {
        (ttl, now)
    };
    table.insert(
        key,
        (
            candidate.relay.id.clone(),
            candidate.upstream_model.clone(),
            at,
            ttl,
            fallback.is_fallback(),
            fallback == FallbackKind::QuotaExhausted,
        ),
    );
}

/// 这个成员刚按成功被记成会话固定，结果流半途断了（#3563）：撤掉这条固定，
/// 下一次请求重新按组的顺序挑成员。已经改记成别的成员时不动。
pub fn forget_answer(agent: &ToolId, group: &str, conversation: &str, relay_id: &str, upstream_model: &str) {
    let mut table = sticky_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (agent.clone(), group.to_string(), conversation.to_string());
    if table
        .get(&key)
        .is_some_and(|(relay, model, ..)| relay == relay_id && model == upstream_model)
    {
        table.remove(&key);
    }
}

/// 表满了：先按各条自己的有效期清掉过期的；还多就从最久没用的开始淘汰，清到上限的 3/4，
/// 之后一段时间的请求不用再扫表。
fn trim_sticky(table: &mut StickyTable, now: Instant) {
    table.retain(|_, (_, _, at, ttl, _, _)| now.duration_since(*at) < *ttl);
    if table.len() < STICKY_TRIM_TO {
        return;
    }
    let mut ages: Vec<Instant> = table.values().map(|(_, _, at, _, _, _)| *at).collect();
    ages.sort_unstable();
    // 比这一刻早（或同时）记下的都淘汰，剩下的不超过 STICKY_TRIM_TO 条。
    let cutoff = ages[table.len() - STICKY_TRIM_TO];
    table.retain(|_, (_, _, at, _, _, _)| *at > cutoff);
}

/// 这个会话在组里该先试的上游 (供应商 id, 模型) 及顶替类型：按组的固定方式，过期或不固定时返回 None。
fn recall_answer(
    agent: &ToolId,
    group: &GatewayGroup,
    conversation: &str,
    now: Instant,
    ttl: Duration,
) -> Option<RecalledAnswer> {
    if is_persistent_sticky(group.sticky) {
        return sticky_store::recall(agent, &group.id, conversation, ttl);
    }
    let table = sticky_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (relay, model, at, stored_ttl, was_fallback, quota_exhausted) =
        table.get(&(agent.clone(), group.id.clone(), conversation.to_string()))?;
    // 临时顶替记的有效期比组的短，按两者中短的算。
    (now.duration_since(*at) < ttl.min(*stored_ttl)).then(|| RecalledAnswer {
        relay: relay.clone(),
        model: model.clone(),
        fallback: FallbackKind::from_flags(*was_fallback, *quota_exhausted),
    })
}

/// 判断入站请求是否处于一轮进行中的续接（WS `previous_response_id` 续接或各协议工具调用结果续接）。
/// 续接请求只能在安全边界切换账号，绝不能在一轮中途强行换号。
fn request_is_continuation(request: &serde_json::Value) -> bool {
    if crate::gateway::dynamic_route::is_websocket_continuation(request) {
        return true;
    }
    if let Some(last) = request
        .get("input")
        .and_then(serde_json::Value::as_array)
        .and_then(|items| items.last())
        && matches!(
            last.get("type").and_then(serde_json::Value::as_str),
            Some(
                "function_call_output"
                    | "custom_tool_call_output"
                    | "local_shell_call_output"
                    | "computer_call_output"
                    | "mcp_call_output"
            )
        )
    {
        return true;
    }
    if let Some(last) = request
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|items| items.last())
    {
        if matches!(
            last.get("role").and_then(serde_json::Value::as_str),
            Some("tool" | "function")
        ) {
            return true;
        }
        if last
            .get("content")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    block.get("type").and_then(serde_json::Value::as_str) == Some("tool_result")
                })
            })
        {
            return true;
        }
    }
    if let Some(last) = request
        .get("contents")
        .and_then(serde_json::Value::as_array)
        .and_then(|items| items.last())
        && last
            .get("parts")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    part.get("functionResponse").is_some()
                        || part.get("function_response").is_some()
                })
            })
    {
        return true;
    }
    false
}

/// 构造单个成员的额度耗尽追踪信息：只看未被手动停用且允许当前模型的凭据。
fn build_priority_member(
    gateway: &GatewaySettings,
    relay: &RelayProfile,
    upstream_model: &str,
    purpose: RequestPurpose,
    now_instant: Instant,
    now_ms: u64,
) -> PriorityMember {
    let provider = gateway.provider(&relay.id);
    let no_credentials = crate::gateway::store::ProviderCredentials::default();
    let credentials = provider.map_or(&no_credentials, |provider| &provider.credentials);
    let mut pending_key_ids = Vec::new();
    let mut had_keys = false;
    let mut all_statically_blocked = true;
    for candidate in key_pool::expand_keys(relay) {
        if let Some(settings) = credentials.settings_for(&candidate.key.key_id)
            && (settings.disabled || !settings.allows_model(upstream_model))
        {
            continue;
        }
        had_keys = true;
        let zero_capped = gateway
            .provider(&candidate.relay.id)
            .and_then(|provider| provider.subscription_policy.as_ref())
            .is_some_and(|policy| policy.default_used_percent_limit == Some(0));
        if zero_capped {
            continue;
        }
        all_statically_blocked = false;
        let cred_limit_reached = credentials
            .settings_for(&candidate.key.key_id)
            .and_then(|settings| settings.used_percent_limit)
            .is_some_and(|cap| {
                cap > 0
                    && crate::gateway::quota::used_percent_for_relay(&candidate.relay)
                        .is_some_and(|used| used >= f64::from(cap.min(100)))
            });
        let already_exhausted = cred_limit_reached
            || crate::gateway::quota::is_view_quota_exhausted_at(gateway, &candidate.relay, now_ms)
            || key_pool::has_active_quota_cooldown(
                &candidate.key.relay_id,
                &candidate.key.key_id,
                upstream_model,
                purpose,
                now_instant,
            );
        if !already_exhausted {
            pending_key_ids.push(candidate.key.key_id);
        }
    }
    PriorityMember {
        relay_id: relay.id.clone(),
        upstream_model: upstream_model.to_string(),
        pending_key_ids,
        had_keys: had_keys && !all_statically_blocked,
        statically_blocked: !had_keys || all_statically_blocked,
    }
}

/// 检查更靠前成员是否已过重置时间且**确认可用**（通过 DispatchGate、有新鲜可用额度快照、key_pool 无冷却/熔断）。
/// 全程只读，不推进任何轮询或权重计数。
fn member_confirmed_quota_recovered(
    gateway: &GatewaySettings,
    relay: &RelayProfile,
    upstream_model: &str,
    purpose: RequestPurpose,
    now_instant: Instant,
    now_ms: u64,
) -> bool {
    let provider = gateway.provider(&relay.id);
    let no_credentials = crate::gateway::store::ProviderCredentials::default();
    let order = key_pool::order_credentials_for(
        relay,
        upstream_model,
        provider.map_or(&no_credentials, |provider| &provider.credentials),
        gateway.key_policy.mode,
        None,
        now_instant,
        false,
        purpose,
    );
    order.available.iter().any(|candidate| {
        crate::gateway::quota::dispatch_decision_for(gateway, &candidate.relay, purpose).is_ok()
            && crate::gateway::quota::confirmed_quota_available_at(
                gateway,
                &candidate.relay,
                now_ms,
            )
    })
}

/// 固定记录是否写进本机数据库、重启后继续用。
fn is_persistent_sticky(sticky: GroupSticky) -> bool {
    matches!(sticky, GroupSticky::SessionPersistent | GroupSticky::SessionPersistentLong)
}

/// 组的固定方式对应的有效期；不固定返回 None。
fn sticky_ttl(sticky: GroupSticky) -> Option<Duration> {
    match sticky {
        GroupSticky::Off => None,
        GroupSticky::Cache => Some(CACHE_STICKY_TTL),
        GroupSticky::Session | GroupSticky::SessionPersistent => Some(SESSION_STICKY_TTL),
        GroupSticky::SessionPersistentLong => Some(LONG_SESSION_STICKY_TTL),
    }
}

/// 把会话上次回答的上游挪到最前面；它已经不在候选里（被移出组、关掉）就不动。
fn prefer_remembered(relays: &mut Vec<PermittedMember>, remembered: &(String, String)) {
    if let Some(index) = relays
        .iter()
        .position(|member| member.relay.id == remembered.0 && member.model == remembered.1)
    {
        let item = relays.remove(index);
        relays.insert(0, item);
    }
}

/// 按模型组模式排出成员的尝试顺序。轮换 / 权重的进度存在内存里，各组独立；
/// `advance` 为 false 时只看当前进度、不往前推（count_tokens 这类预览用）。
fn ordered_members(group: &GatewayGroup, expansion: GroupExpansion<'_>) -> Vec<GroupMember> {
    ordered_member_slice(&group.id, group.mode, &group.pick, &group.members, expansion)
}

fn ordered_member_slice(
    group_id: &str,
    mode: GroupMode,
    pick: &str,
    members: &[GroupMember],
    expansion: GroupExpansion<'_>,
) -> Vec<GroupMember> {
    if mode == GroupMode::Manual {
        // 手动：只用选中的那个成员（没选或选的已不在组里时用第一个），答不了也不换。
        let picked = members
            .iter()
            .find(|member| member.model.eq_ignore_ascii_case(pick.trim()))
            .or_else(|| members.first())
            .cloned();
        return picked.into_iter().collect();
    }
    if members.len() < 2 {
        return members.to_vec();
    }
    let start = match mode {
        GroupMode::InOrder | GroupMode::Usage | GroupMode::Fast | GroupMode::Manual => 0,
        GroupMode::Rotate => (group_counter(group_id, expansion) % members.len() as u64) as usize,
        GroupMode::Weighted => {
            let total: u64 = members
                .iter()
                .map(|member| u64::from(member.weight.max(1)))
                .sum();
            let mut slot = group_counter(group_id, expansion) % total.max(1);
            let mut index = 0;
            for (position, member) in members.iter().enumerate() {
                let weight = u64::from(member.weight.max(1));
                if slot < weight {
                    index = position;
                    break;
                }
                slot -= weight;
            }
            index
        }
    };
    let mut ordered = members[start..].to_vec();
    ordered.extend_from_slice(&members[..start]);
    ordered
}

/// 组的轮换进度按 Agent 和用途隔离。目录展开没有请求上下文，始终从保存顺序开始。
fn group_counter(group_id: &str, expansion: GroupExpansion<'_>) -> u64 {
    let Some(agent) = expansion.agent else { return 0 };
    type Counters = HashMap<(ToolId, String, RequestPurpose), u64>;
    static COUNTERS: OnceLock<Mutex<Counters>> = OnceLock::new();
    let key = (agent.clone(), group_id.to_string(), expansion.purpose);
    let mut guard = COUNTERS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !expansion.advance {
        return guard.get(&key).copied().unwrap_or_default();
    }
    let counter = guard.entry(key).or_default();
    let value = *counter;
    *counter = counter.wrapping_add(1);
    value
}

/// 预览某个绑定和目标模型实际会命中的所有候选 `(供应商, 上游模型)`（不推进轮换 / 权重 / 会话固定状态）。
pub(crate) fn preview_binding_model_targets(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    requested_model: &str,
) -> Vec<(RelayProfile, String)> {
    if binding_pool_relays(gateway, binding).is_empty() {
        return Vec::new();
    }
    let default_model = binding_default_model(gateway, binding);
    let (model, _) = effective_model_detailed(gateway, binding, &default_model, requested_model);
    let selected = match selected_provider(gateway, binding, &model) {
        Ok(selected) => selected,
        Err(_) => return Vec::new(),
    };
    if let Some(target) = selected {
        return vec![target];
    }
    if is_disabled_group_model(gateway, &model) {
        return Vec::new();
    }
    expand_model(gateway, binding, &model, 0, &mut Vec::new(), GroupExpansion::default())
}

/// 预览某个绑定和目标模型实际会命中的所有候选供应商（不推进轮换 / 权重进度）。
/// 若目标模型是带图像输入模型的路由组，也会把图像输入模型的候选一并纳入。
pub(crate) fn preview_binding_model_relays(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    requested_model: &str,
) -> Vec<RelayProfile> {
    if binding_pool_relays(gateway, binding).is_empty() {
        return Vec::new();
    }
    let default_model = binding_default_model(gateway, binding);
    let (model, _) = effective_model_detailed(gateway, binding, &default_model, requested_model);
    let selected = match selected_provider(gateway, binding, &model) {
        Ok(selected) => selected,
        Err(_) => return Vec::new(),
    };
    if let Some((relay, _)) = selected {
        return vec![relay];
    }
    if is_disabled_group_model(gateway, &model) {
        return Vec::new();
    }
    let mut relays = expand_model(gateway, binding, &model, 0, &mut Vec::new(), GroupExpansion::default())
        .into_iter()
        .map(|(relay, _)| relay)
        .collect::<Vec<_>>();
    if let Some(group) = group_for(gateway, &model)
        && !group.image_input_model.trim().is_empty()
    {
        for (relay, _) in expand_image_input_model(gateway, binding, &group, GroupExpansion::default()) {
            if !relays.iter().any(|existing| existing.id == relay.id) {
                relays.push(relay);
            }
        }
    }
    relays
}

/// 按绑定解析出本次请求的候选上游。会推进模型组的轮换 / 权重进度和多 Key 的轮询进度。
pub fn resolve_plan(
    gateway: &GatewaySettings,
    agent: &ToolId,
    requested_model: &str,
    conversation: Option<&str>,
) -> anyhow::Result<RoutePlan> {
    resolve_plan_with(gateway, agent, requested_model, conversation, true, false, false, None)
}

/// 同 [`resolve_plan`]，再看请求体里有没有图片：模型组设了图像输入模型、请求上下文又带图片时，
/// 这次只发给图像输入模型（#3150）。
pub fn resolve_plan_for_request(
    gateway: &GatewaySettings,
    agent: &ToolId,
    requested_model: &str,
    conversation: Option<&str>,
    request: &serde_json::Value,
) -> anyhow::Result<RoutePlan> {
    let images = request_has_images(request);
    let continuation = request_is_continuation(request);
    resolve_plan_with(gateway, agent, requested_model, conversation, true, images, continuation, request.get("model").and_then(serde_json::Value::as_str))
}

/// 只预览：和 [`resolve_plan`] 选出同样的第一个候选，但不推进模型组轮换 / 权重和 Key 轮询的进度。
/// 给 count_tokens 这类不真正发请求的地方用，免得它们把下一个真实请求的顺序拨走。
pub fn preview_plan(
    gateway: &GatewaySettings,
    agent: &ToolId,
    requested_model: &str,
    conversation: Option<&str>,
) -> anyhow::Result<RoutePlan> {
    resolve_plan_with(gateway, agent, requested_model, conversation, false, false, false, None)
}

/// 同 [`preview_plan`]，带图片的请求按图像输入模型预览（与 [`resolve_plan_for_request`] 一致）。
pub fn preview_plan_for_request(
    gateway: &GatewaySettings,
    agent: &ToolId,
    requested_model: &str,
    conversation: Option<&str>,
    request: &serde_json::Value,
) -> anyhow::Result<RoutePlan> {
    let images = request_has_images(request);
    let continuation = request_is_continuation(request);
    resolve_plan_with(gateway, agent, requested_model, conversation, false, images, continuation, request.get("model").and_then(serde_json::Value::as_str))
}

pub(super) fn is_codex_review(model: &str) -> bool {
    let (slug, _) = crate::model_suffix::parse_model_suffix(model.trim());
    slug.rsplit('/').next().is_some_and(|name| name == crate::aggregate_catalog::CODEX_AUTO_REVIEW_MODEL)
}

#[allow(clippy::too_many_arguments)]
fn resolve_plan_with(
    gateway: &GatewaySettings,
    agent: &ToolId,
    requested_model: &str,
    conversation: Option<&str>,
    advance: bool,
    images: bool,
    continuation: bool,
    source_model: Option<&str>,
) -> anyhow::Result<RoutePlan> {
    // 路由组按 Agent 各自一份（#2972）：只按这个 Agent 的路由组展开。
    let scoped = gateway.for_agent(agent);
    let gateway: &GatewaySettings = &scoped;
    let binding = gateway
        .active_binding(agent)
        .with_context(|| format!("Codex++ 本地服务模式没有为 {} 开启", agent.as_str()))?;
    if binding_pool_relays(gateway, binding).is_empty() {
        bail!("共享供应商是空的或都已关闭：请在本地服务的「供应商」里添加或打开供应商");
    }
    let conversation = conversation
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    // #3871 在绑定、动态规则或模型组改写之前记住用途。不能把所有直接请求判定模型的对话都当成审批。
    let purpose = if *agent == ToolId::Codex
        && (is_codex_review(requested_model) || source_model.is_some_and(is_codex_review))
    {
        RequestPurpose::AutoReview
    } else {
        RequestPurpose::General
    };
    let expansion = GroupExpansion {
        agent: Some(agent),
        purpose,
        conversation: conversation.as_deref().filter(|_| {
            purpose == RequestPurpose::General && !is_claude_review(agent, requested_model)
        }),
        advance,
    };
    let memory_stage = GatewayMemoryStage::from_model(requested_model);
    let (model, mapped_to_default, group, group_id, image_group, mut sticky_ttl, mut relays) =
        if is_claude_review(agent, requested_model) {
            let (name, _) = crate::model_suffix::parse_model_suffix(binding.claude_auto_mode_model.trim());
            let (target, group, relays) = expand_strict_target(
                gateway, binding, name.trim(), binding.claude_auto_mode_target.as_ref(), expansion,
                || anyhow::anyhow!("Claude 自动模式判定模型未配置或已不可用，没有改发给主模型。请在 Claude 高级设置中重新选择。"),
            )?;
            let group_id = group.as_ref().map(|group| group.id.clone());
            // 判定请求不读写主对话的会话固定记录。
            (target, false, group, group_id, None, None, relays)
        } else if let Some(stage) = memory_stage {
            // 全局聚合记忆模型（#3718）：严格按该阶段配置的目标路由，不可用时直接报错，
            // 不走「未知模型 → 默认模型」也不剥离供应商前缀回退给其他供应商。
            let (target, group, relays) = expand_strict_memory_target(
                gateway,
                binding,
                stage,
                requested_model.trim(),
                expansion,
            )?;
            let group_id = group.as_ref().map(|group| group.id.clone());
            let sticky_ttl = group.as_ref().and_then(|group| sticky_ttl(group.sticky));
            (target, false, group, group_id, None, sticky_ttl, relays)
        } else {
            let default_model = binding_default_model(gateway, binding);
            let (model, mapped_to_default) =
                effective_model_detailed(gateway, binding, &default_model, requested_model);
            let selected = selected_provider(gateway, binding, &model)?;
            if selected.is_none() && is_disabled_group_model(gateway, &model) {
                bail!("模型组 {model} 已停用");
            }

            let group = selected.is_none().then(|| group_for(gateway, &model)).flatten();
            let group_id = group.as_ref().map(|group| group.id.clone());
            // 图像输入模型（#3150）：组设了图像输入模型、请求上下文里又有图片时，这次只发给图像输入模型。
            // 看的是整段上下文而不只是本轮新消息：历史里的图片每轮都会随上下文重发，交给不收图的成员
            // 照样会被拒（或被上游悄悄丢掉），所以只要上下文里还带着图，就一直走图像输入模型，
            // 直到压缩 / 新会话把图片移出上下文。
            let image_group = group
                .as_ref()
                .filter(|group| images && !group.image_input_model.trim().is_empty())
                .cloned();
            // 改发图像输入模型的请求不参与会话固定：不记、不读，免得没图片的请求被拉去固定在图像输入模型上。
            let sticky_ttl = group
                .as_ref()
                .filter(|_| image_group.is_none())
                .and_then(|group| sticky_ttl(group.sticky));
            let mut relays = match (selected, image_group.as_ref()) {
                (Some(target), _) => vec![target],
                (None, Some(group)) => {
                    let relays = expand_image_input_model(gateway, binding, group, expansion);
                    if relays.is_empty() {
                        // 不退回组里其它成员：它们多半不收图，转过去只会报错或把图片丢掉。
                        bail!(
                            "模型组「{}」的图像输入模型 {} 不可用（池里没有打开的供应商提供它）：请求里带图片，没有改发给组里其它成员。请在本地服务「路由」里改选图像输入模型",
                            group.name,
                            group.image_input_model.trim()
                        );
                    }
                    relays
                }
                (None, None) => expand_model(gateway, binding, &model, 0, &mut Vec::new(), expansion),
            };
            if relays.is_empty()
                && group_id.is_none()
                && let Some(provider) = unpooled_provider_prefix(gateway, binding, &model)
            {
                // 显式指定了某家供应商的模型：那家用不了、池里也没人提供同名模型时明确报错，
                // 不改发到默认模型，也不把带前缀的名字原样发给别家（#3179）。
                let reason = if !provider.enabled {
                    "已关闭".to_string()
                } else {
                    format!("不在 {} 的共享供应商里", agent.as_str())
                };
                let rest = model
                    .split_once('/')
                    .map(|(_, rest)| rest.trim())
                    .unwrap_or_default();
                bail!(
                    "模型 {model} 指定的供应商「{}」{reason}，池里也没有其它供应商提供 {rest}；为避免换成别的模型，这次请求没有发出。请在本地服务里打开该供应商或把它加回共享供应商，或改选其它模型",
                    provider.relay.name
                );
            }
            if relays.is_empty() && group_id.is_none() {
                // 原样转发的未知模型：交给默认模型所在的供应商。
                relays = match selected_provider(gateway, binding, &default_model)? {
                    Some(target) => vec![target],
                    None => expand_model(
                        gateway,
                        binding,
                        &default_model,
                        0,
                        &mut Vec::new(),
                        expansion,
                    ),
                }
                .into_iter()
                .map(|(relay, _)| (relay, model.clone()))
                .collect();
                if relays.is_empty() {
                    bail!("共享供应商里没有供应商提供模型 {model}");
                }
            }
            (model, mapped_to_default, group, group_id, image_group, sticky_ttl, relays)
        };
    if purpose == RequestPurpose::AutoReview {
        sticky_ttl = None;
    }
    // 展开、会话固定和未知模型回退后再做一次最终权限检查。这样即使旧的固定记录、共享组或
    // 某条特殊展开路径带回已停用供应商，也不会进入 DispatchGate 或真正的请求候选。
    relays.retain(|(relay, _)| relay_allowed_for_binding(gateway, binding, relay));
    if relays.is_empty() {
        if let Some(group) = &group {
            bail!("模型组「{}」没有可用成员：组内供应商可能已停用或被当前 Agent 排除", group.name);
        }
        bail!("模型 {} 没有可用供应商：供应商可能已停用或被当前 Agent 排除", model);
    }
    // 只有 Codex 的依次自动组参与。先按原顺序检查额度，连会话记住的 API 也不能越过 Stop / NextPermitted。
    let check_reset_order = purpose == RequestPurpose::General && *agent == ToolId::Codex
        && binding.subscription_reset_priority
        && memory_stage.is_none()
        && image_group.is_none()
        && group.as_ref().is_some_and(|group| group.mode == GroupMode::InOrder)
        && group_by_model(gateway, &model).is_none()
        && relays.iter().any(|(relay, _)| crate::official_login::member_uses_official_login_transport(relay));
    // 依次：排序本身就是优先级，记下本来该先试的成员（会话固定挪动顺序之前）。
    let preferred = group
        .as_ref()
        .filter(|group| image_group.is_none() && group.mode == GroupMode::InOrder)
        .and_then(|_| relays.first())
        .map(|(relay, model)| (relay.id.clone(), model.clone()));
    let hold_on_switch = image_group.is_none()
        && group
            .as_ref()
            .is_some_and(|group| group.mode == GroupMode::Usage);
    let priority_ordered = image_group.is_none()
        && group
            .as_ref()
            .is_some_and(|group| matches!(group.mode, GroupMode::InOrder | GroupMode::Usage));
    let now = Instant::now();
    let now_ms = crate::launcher::current_time_ms();
    let pinned_key = crate::responses_websocket::pinned_key();
    let in_turn_continuation = continuation
        || pinned_key.is_some()
        || crate::responses_websocket::pinned_relay().is_some();
    let priority_relays: Vec<(RelayProfile, String)> = if priority_ordered {
        relays.clone()
    } else {
        Vec::new()
    };
    let should_yield_quota_fallback = |answer: &RecalledAnswer| -> bool {
        if !priority_ordered
            || answer.fallback != FallbackKind::QuotaExhausted
            || in_turn_continuation
        {
            return false;
        }
        let Some(pos) = priority_relays
            .iter()
            .position(|(relay, model)| relay.id == answer.relay && *model == answer.model)
        else {
            return false;
        };
        priority_relays[..pos].iter().any(|(ahead_relay, ahead_model)| {
            member_confirmed_quota_recovered(
                gateway,
                ahead_relay,
                ahead_model,
                purpose,
                now,
                now_ms,
            )
        })
    };
    let remembered = |ttl: Option<Duration>| {
        let group = group.as_ref().filter(|group| group.mode != GroupMode::Manual)?;
        recall_answer(agent, group, conversation.as_deref()?, now, ttl?)
    };
    let mut recalled_fallback = false;
    let mut recalled_pair: Option<(String, String)> = None;
    // 先按本轮组成员原顺序划定允许范围，任何会话固定都只能在范围内调整先后。
    let mut gate = crate::gateway::quota::DispatchGate::default();
    let mut permitted = Vec::new();
    let dispatch_order = relays.iter()
        .map(|(relay, model)| (relay.id.clone(), model.clone()))
        .collect();
    let mut blocked: Option<super::quota::SubscriptionBlocked> = None;
    let mut skipped_log: Vec<serde_json::Value> = Vec::new();
    for (relay, model) in relays {
        match gate.check_member_for(gateway, &relay, &model, purpose, now) {
            Ok(keys) if !keys.is_empty() => permitted.push(PermittedMember { relay, model, keys }),
            Ok(_) => continue,
            Err(error) => {
                if advance && skipped_log.len() < 16 {
                    let retry_after_secs = crate::gateway::quota::quota_for_relay(&relay)
                        .and_then(|q| q.official_limit_resets_at_ms)
                        .and_then(|reset_at| {
                            reset_at.checked_sub(now_ms).map(|ms| (ms / 1000).max(1))
                        });
                    skipped_log.push(serde_json::json!({
                        "relayId": relay.id,
                        "relayName": crate::gateway::accounts::mask_account_name(&relay.name),
                        "reason": "subscription_quota_blocked",
                        "status": error.status,
                        "retryAfterSecs": retry_after_secs,
                    }));
                }
                let stop = matches!(
                    &error.action,
                    &crate::gateway::store::SubscriptionLimitAction::Stop
                );
                // 跳过禁止回退的 API 只是筛选候选，不能用它的 403 覆盖订阅达限或用量未知。
                if blocked.as_ref().is_none_or(|old| {
                    error.status != 403
                        && super::quota::action_rank(&error.action)
                            <= super::quota::action_rank(&old.action)
                }) {
                    blocked = Some(error);
                }
                if stop {
                    break;
                }
            }
        }
    }
    if permitted.is_empty() && let Some(error) = blocked.take() {
        return Err(error.into());
    }
    let reset_priority = check_reset_order && sort_subscription_slots(gateway, &mut permitted);
    if reset_priority && sticky_ttl != Some(LONG_SESSION_STICKY_TTL) {
        sticky_ttl = Some(SESSION_STICKY_TTL);
    }
    if let Some(answer) = remembered(sticky_ttl)
        && !should_yield_quota_fallback(&answer)
        && !permitted.iter().any(|member| {
            reset_priority
                && member.relay.id == answer.relay
                && member.model == answer.model
                && crate::official_login::member_uses_official_login_transport(&member.relay)
                && best_reset_priority_rank(gateway, &member.keys) == ResetRank::Limited
        })
    {
        recalled_fallback = answer.fallback.is_fallback();
        let pair = (answer.relay, answer.model);
        prefer_remembered(&mut permitted, &pair);
        recalled_pair = Some(pair);
    }
    // 依次模式下不因首选成员暂时被 DispatchGate 拦下就丢掉 preferred，
    // 否则顶替回答的中转站会被误记成 24 小时常规固定，恢复后无法及时切回（#3914）。
    let preferred = preferred.filter(|_| !reset_priority);
    let priority_members = if priority_ordered && sticky_ttl.is_some() {
        priority_relays
            .iter()
            .map(|(relay, upstream_model)| {
                build_priority_member(gateway, relay, upstream_model, purpose, now, now_ms)
            })
            .collect()
    } else {
        Vec::new()
    };
    if mapped_to_default && advance && should_log_model_rewrite(agent.as_str(), requested_model.trim()) {
        // 请求的模型池里没人提供，按「未知模型」策略整个改发到默认模型的供应商（#2874）。
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "gateway.model_mapped_to_default",
            serde_json::json!({
                "agent": agent.as_str(),
                "requestedModel": requested_model.trim(),
                "model": model,
                "provider": permitted.first().map(|member| member.relay.name.as_str()).unwrap_or_default(),
                "providerId": permitted.first().map(|member| member.relay.id.as_str()).unwrap_or_default(),
                "hint": "请求的模型不在共享供应商里（或所在供应商已关闭），已按「未知模型」策略改发到默认模型；可在本地服务的 Agent 接入设置里改成原样转发",
            }),
        );
    }

    let mut candidates = Vec::new();
    let mut cooling: Option<Duration> = None;
    // 冷却 / 熔断中的候选：只在一个可用候选都没有时才用得上。
    let mut waiting: Vec<(GatewayCandidate, Duration, key_pool::WaitReason)> = Vec::new();
    // 拓展用 gateway.replaces 关掉的内置环节：冷却 / 熔断中的 Key 照常当候选（排在可用的后面），
    // 本地限速（RPM / 并发）不再生效。要避开哪些 Key 由拓展在 route 段自己筛。
    let cooldown_off = crate::extension_gateway::builtin_replaced("builtin:key-cooldown");
    let breaker_off = crate::extension_gateway::builtin_replaced("builtin:key-breaker");
    let rate_limit_off = crate::extension_gateway::builtin_replaced("builtin:local-rate-limit");
    for PermittedMember { relay, model: upstream_model, keys: mut order } in permitted {
        let provider = gateway.provider(&relay.id);
        let window = provider.and_then(|provider| provider.window_for(&upstream_model));
        let max_output_tokens =
            provider.and_then(|provider| provider.max_output_tokens_for(&upstream_model));
        // 限速满了的 Key 照样进候选：是否跳过、排队由候选循环在发请求时按实时名额决定。
        let limits = provider
            .filter(|_| !rate_limit_off)
            .map(GatewayProvider::key_limits)
            .unwrap_or_default();
        let no_credentials = crate::gateway::store::ProviderCredentials::default();
        key_pool::sort_available(
            &mut order.available,
            &relay,
            provider.map_or(&no_credentials, |provider| &provider.credentials),
            gateway.key_policy.mode,
            conversation.as_deref().filter(|_| purpose == RequestPurpose::General),
            advance,
        );
        if let Some(soonest) = order.soonest {
            cooling = Some(cooling.map_or(soonest, |current| current.min(soonest)));
        }
        let candidate = |mut key: key_pool::KeyCandidate| {
            key.relay.protocol = key.relay.protocol_for_model(&upstream_model);
            GatewayCandidate {
                relay: key.relay,
                key: key.key,
                upstream_model: upstream_model.clone(),
                window,
                max_output_tokens,
                limits,
            }
        };
        for key in order.available {
            if pinned_key.as_ref().is_some_and(|pinned| pinned != &key.key) {
                continue;
            }
            candidates.push(candidate(key));
        }
        for key in order.waiting {
            if pinned_key.as_ref().is_some_and(|pinned| pinned != &key.candidate.key) {
                continue;
            }
            let bypass = match key.reason {
                // 自己在冷却的 Key 可能同时赶上供应商熔断：熔断没关掉时仍按熔断拦着。
                key_pool::WaitReason::Cooling => {
                    cooldown_off && (breaker_off || !key_pool::breaker_open_for(&key.candidate.key, &upstream_model, now))
                }
                key_pool::WaitReason::Breaker => breaker_off,
            };
            if bypass {
                candidates.push(candidate(key.candidate));
            } else {
                if advance && skipped_log.len() < 16 {
                    let reason = match key.reason {
                        key_pool::WaitReason::Cooling => "key_cooling",
                        key_pool::WaitReason::Breaker => "provider_breaker",
                    };
                    skipped_log.push(serde_json::json!({
                        "relayId": key.candidate.relay.id,
                        "relayName": crate::gateway::accounts::mask_account_name(&key.candidate.relay.name),
                        "reason": reason,
                        "retryAfterSecs": key.remaining.as_secs().max(1),
                    }));
                }
                waiting.push((candidate(key.candidate), key.remaining, key.reason));
            }
        }
    }
    if advance && !skipped_log.is_empty() {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "gateway.route_skipped_candidates",
            serde_json::json!({
                "agent": agent.as_str(),
                "model": model,
                "remainingCandidates": candidates.len(),
                "skipped": skipped_log,
            }),
        );
    }
    let mut waiting_candidates = Vec::new();
    let mut breaker_probe_at = None;
    if candidates.is_empty() {
        // 熔断是为了把请求引到别家（#2802）：一个可用候选都没有时它拦下的就是全部请求，
        // 把偶发的 5xx / 断连放大成整整一分钟的本地 429，比直连还糟。这时熔断中的供应商照常放行
        // （相当于半开探测），成功一次就关闭熔断；失败时客户端拿到的是上游的真实错误。
        for (candidate, remaining, reason) in waiting {
            match reason {
                key_pool::WaitReason::Breaker => {
                    breaker_probe_at = Some(now);
                    candidates.push(candidate);
                }
                key_pool::WaitReason::Cooling => waiting_candidates.push(WaitingCandidate {
                    candidate,
                    remaining,
                }),
            }
        }
        waiting_candidates.sort_by_key(|item| item.remaining);
        if candidates.is_empty() {
            cooling = waiting_candidates
                .first()
                .map(|item| item.remaining)
                .or(cooling);
        } else {
            // 熔断中的供应商已放行成候选：`cooling` 只在一个候选都没有时才有意义（#2761）。
            waiting_candidates.clear();
            cooling = None;
        }
    }
    if candidates.is_empty() && waiting_candidates.is_empty() && binding.native_model_default(&model).is_some() {
        bail!("原生模型 {model} 固定的供应商或账号当前没有可用凭据，请检查账号状态和模型分配");
    }
    let displaced_remembered = hold_on_switch
        .then_some(recalled_pair)
        .flatten()
        .filter(|(relay_id, upstream_model)| {
            candidates.first().is_some_and(|first| {
                first.relay.id != *relay_id || first.upstream_model != *upstream_model
            })
        });
    Ok(RoutePlan {
        agent: agent.clone(),
        source_model: source_model.filter(|_| purpose == RequestPurpose::AutoReview).unwrap_or(requested_model).trim().to_string(),
        model,
        group_id,
        conversation,
        sticky_ttl,
        persistent_sticky: sticky_ttl.is_some() && group.as_ref().is_some_and(|group| {
            is_persistent_sticky(group.sticky) && group.mode != GroupMode::Manual
        }),
        preferred,
        hold_on_switch,
        priority_members,
        recalled_fallback,
        displaced_remembered,
        purpose,
        dispatch_order,
        quota_block: blocked.filter(|error| error.action != super::store::SubscriptionLimitAction::ApiFallback),
        dispatch_policy: key_pool::DispatchPolicy {
            cooldown_off,
            breaker_off,
            breaker_probe_at,
            use_registered_limits: !rate_limit_off,
        },
        candidates,
        cooling,
        waiting: waiting_candidates,
        disable_on_auth_error: gateway.key_policy.disable_on_auth_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::RelayMode;

    #[test]
    fn model_entry_display_name_prefers_model_metadata_over_bare_id() {
        // #3444 / #3455：裸模型在 modelMetadata 里写了 display_name 时优先使用它。
        let mut gateway = gateway("deepseek-v4-pro");
        gateway.providers[0].relay.model_metadata = serde_json::json!({
            "deepseek-v4-pro": { "display_name": "DeepSeek V4 Pro Custom" }
        })
        .to_string();
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        assert_eq!(
            model_entry_display_name(&gateway, &binding, "deepseek-v4-pro").as_deref(),
            Some("DeepSeek V4 Pro Custom")
        );
        // 没有写 display_name 的模型返回 None，交由调用方回落默认名。
        assert_eq!(model_entry_display_name(&gateway, &binding, "deepseek-v4-flash"), None);
    }

    #[test]
    fn chat_models_leave_out_video_audio_and_embedding_models() {
        // #3325：上游没给端点 / 模态时按名字兜底。
        let relay = RelayProfile {
            model_list: [
                "gpt-6", "qwen3-max", "qwen2.5-coder", "deepseek-v4-pro", "kimi-k3",
                "alibaba/wan-3.0", "bytedance/seedance-2.5", "minimax/hailuo-3", "openai/gpt-4o-mini-transcribe",
                "elevenlabs/scribe_v2", "elevenlabs/eleven_v4", "gpt-4o-mini-tts", "openai/text-embedding-3-small",
                "qwen/text-embedding-v4", "google/gemini-nano-banana-2.1", "gpt-image-2",
            ]
            .join("\n"),
            ..RelayProfile::default()
        };
        assert_eq!(chat_models(&relay), vec!["gpt-6", "qwen3-max", "qwen2.5-coder", "deepseek-v4-pro", "kimi-k3"]);
    }

    fn provider(id: &str, models: &str) -> GatewayProvider {
        GatewayProvider {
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
            proxy: String::new(), proxy_profile_id: String::new(),
            key_rpm: None,
            key_concurrency: None,
            upstream_new: Vec::new(),
            upstream_gone: Vec::new(),
            models_checked_at_ms: 0,
            newapi_access: None,
            upstream_meta: Default::default(),
            upstream_reasoning: None,
            auto_compact: Default::default(),
            subscription_policy: None,
            relay: RelayProfile {
                id: id.to_string(),
                name: id.to_string(),
                relay_mode: RelayMode::PureApi,
                base_url: format!("https://{id}.test/v1"),
                api_key: format!("sk-{id}"),
                model_list: models.to_string(),
                ..RelayProfile::default()
            },
            extra: Default::default(),
            credentials: Default::default(),
        }
    }

    fn member(model: &str) -> GroupMember {
        GroupMember {
            model: model.to_string(),
            weight: 1,
        }
    }

    fn group(id: &str, mode: GroupMode, members: Vec<GroupMember>) -> GatewayGroup {
        GatewayGroup {
            id: id.to_string(),
            name: id.to_string(),
            mode,
            sticky: GroupSticky::Cache,
            members,
            ..GatewayGroup::default()
        }
    }

    fn gateway(model: &str) -> GatewaySettings {
        let mut gateway = GatewaySettings {
            providers: vec![
                provider("ds", "deepseek-v4-pro\ndeepseek-v4-flash"),
                provider("kimi", "kimi-k3"),
                provider("mirror", "deepseek-v4-pro"),
                GatewayProvider {
                    enabled: false,
                    ..provider("off", "off-model")
                },
            ],
            groups: vec![
                group(
                    "fast",
                    GroupMode::InOrder,
                    vec![member("ds/deepseek-v4-flash"), member("kimi-k3")],
                ),
                group(
                    "coder",
                    GroupMode::InOrder,
                    vec![member("mirror/deepseek-v4-pro"), member("group/fast")],
                ),
                group(
                    "loop",
                    GroupMode::InOrder,
                    vec![member("group/loop"), member("kimi-k3")],
                ),
                group("empty", GroupMode::InOrder, Vec::new()),
            ],
            ..GatewaySettings::default()
        };
        gateway.bindings.insert(
            "claude".to_string(),
            AgentBinding {
                enabled: true,
                model: model.to_string(),
                ..AgentBinding::default()
            },
        );
        gateway
    }

    fn routed(gateway: &GatewaySettings, model: &str) -> Vec<(String, String)> {
        resolve_plan(gateway, &ToolId::Claude, model, None)
            .unwrap()
            .candidates
            .into_iter()
            .map(|candidate| (candidate.relay.id, candidate.upstream_model))
            .collect()
    }

    #[test]
    fn unconfigured_exhausted_subscription_keeps_api_failover_candidates() {
        use base64::Engine;
        use crate::gateway::quota::{ProviderQuota, QuotaWindow, record_for_relay};
        use crate::gateway::store::SubscriptionPolicy;

        let model = "legacy-quota-failover-model";
        let mut official = provider("legacy-quota-subscription", model);
        official.relay.relay_mode = RelayMode::Official;
        official.relay.base_url.clear();
        official.relay.api_key.clear();
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::json!({"iss": "https://auth.openai.com", "sub": "legacy-quota-failover"})
                .to_string(),
        );
        official.relay.auth_contents = serde_json::json!({"tokens": {
            "id_token": format!("header.{claims}.signature"),
            "access_token": "legacy-quota-access",
            "account_id": "legacy-quota-workspace"
        }}).to_string();
        record_for_relay(&official.relay, ProviderQuota {
            windows: vec![QuotaWindow {
                used_percent: 100.0,
                resets_at_ms: Some(u64::MAX),
                ..Default::default()
            }],
            updated_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64,
            official_allowed: Some(false),
            ..Default::default()
        });
        let mut gateway = gateway("group/legacy-quota-failover");
        gateway.providers = vec![official, provider("legacy-quota-api", model)];
        gateway.groups = vec![group(
            "legacy-quota-failover",
            GroupMode::InOrder,
            vec![member(&format!("legacy-quota-subscription/{model}")), member(&format!("legacy-quota-api/{model}"))],
        )];
        assert_eq!(
            routed(&gateway, "group/legacy-quota-failover"),
            [
                ("legacy-quota-subscription".into(), model.into()),
                ("legacy-quota-api".into(), model.into())
            ]
        );
        gateway.providers[0].subscription_policy = Some(SubscriptionPolicy::default());
        assert!(resolve_plan(
            &gateway, &ToolId::Claude, "group/legacy-quota-failover", None,
        ).is_err(), "only an explicitly configured stop policy may stop API failover");
    }

    fn pair(relay: &str, model: &str) -> (String, String) {
        (relay.to_string(), model.to_string())
    }

    #[test]
    fn pool_exposes_enabled_models_and_groups() {
        let mut gateway = gateway("");
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        assert_eq!(
            pool_models(&gateway, &binding),
            vec![
                "deepseek-v4-pro",
                "deepseek-v4-flash",
                "kimi-k3",
                "group/fast",
                "group/coder",
                "group/loop"
            ]
        );
        assert_eq!(binding_default_model(&gateway, &binding), "deepseek-v4-pro");
        // 「挑选」排除掉的供应商：模型不再出现，默认模型顺延。
        let binding = gateway.bindings.get_mut("claude").unwrap();
        binding.pool_exclude.push("ds".to_string());
        let binding = binding.clone();
        assert_eq!(
            pool_models(&gateway, &binding)[..2],
            ["kimi-k3".to_string(), "deepseek-v4-pro".to_string()]
        );
        assert_eq!(binding_default_model(&gateway, &binding), "kimi-k3");
    }

    /// #2969：组成员的供应商全被这个 Agent「挑选」排除时，组不再列进它的模型列表；
    /// 还剩可用成员的组照常列出。
    #[test]
    fn groups_without_usable_members_for_binding_are_not_listed() {
        let mut gateway = gateway("");
        let binding = gateway.bindings.get_mut("claude").unwrap();
        binding.pool_exclude = vec!["ds".to_string(), "kimi".to_string()];
        let binding = binding.clone();
        for models in [pool_models(&gateway, &binding), codex_pool_models(&gateway, &binding)] {
            assert!(!models.contains(&"group/fast".to_string()), "{models:?}");
            assert!(!models.contains(&"group/loop".to_string()), "{models:?}");
            assert!(models.contains(&"group/coder".to_string()), "{models:?}");
        }
        // 其他 Agent 不受影响。
        let other = AgentBinding { enabled: true, ..AgentBinding::default() };
        assert!(pool_models(&gateway, &other).contains(&"group/fast".to_string()));
    }

    #[test]
    fn disabled_groups_leave_catalogs_and_reject_old_references_until_reenabled() {
        let mut gateway = gateway("group/fast");
        gateway.groups[0].hide_members = true;
        let binding = gateway.bindings.get_mut("claude").unwrap();
        binding.extra_models = vec!["group/fast[1M]".into(), "GROUP/Fast[ 1M ]".into()];
        binding.auto_review_model = "group/fast".into();
        let binding = binding.clone();
        assert!(pool_models(&gateway, &binding).contains(&"group/fast".to_string()));

        gateway.groups[0].disabled = true;
        assert_eq!(binding_default_model(&gateway, &binding), "deepseek-v4-pro");
        assert!(!model_is_routable(&gateway, &binding, "group/fast"));
        assert!(pool_models(&gateway, &binding).contains(&"kimi-k3".to_string()));
        for models in [
            pool_models(&gateway, &binding),
            codex_pool_models(&gateway, &binding),
            codex_binding_models(&gateway, &binding),
            binding_exposed_models(&gateway, &binding),
        ] {
            assert!(
                !models.iter().any(|model| {
                    crate::model_suffix::parse_model_suffix(model)
                        .0
                        .eq_ignore_ascii_case("group/fast")
                }),
                "{models:?}"
            );
        }
        for model in [
            "group/fast".to_string(),
            "GROUP/FAST[1M]".to_string(),
            claude_alias("group/fast"),
            claude_desktop_alias("group/fast", true),
            claude_alias("GROUP/Fast"),
            claude_desktop_alias("GROUP/Fast", true),
            crate::aggregate_catalog::CODEX_AUTO_REVIEW_MODEL.to_string(),
        ] {
            let error = resolve_plan(&gateway, &ToolId::Claude, &model, None).unwrap_err();
            assert!(error.to_string().contains("已停用"), "{model}: {error}");
        }
        assert_eq!(
            routed(&gateway, "group/coder"),
            vec![pair("mirror", "deepseek-v4-pro")],
            "嵌套的停用组不再展开"
        );

        gateway.groups[0].disabled = false;
        assert_eq!(binding_default_model(&gateway, &binding), "group/fast");
        assert_eq!(routed(&gateway, "group/fast").len(), 2);
        assert!(binding_exposed_models(&gateway, &binding).contains(&"group/fast".to_string()));
        assert!(codex_binding_models(&gateway, &binding).contains(&"group/fast".to_string()));
    }

    #[test]
    fn disabled_group_default_only_falls_back_to_an_expandable_model() {
        let mut gateway = gateway("group/fast");
        gateway.groups.truncate(2);
        gateway.groups[0].disabled = true;
        gateway.groups[1].mode = GroupMode::Manual;
        gateway.groups[1].pick = "group/fast".into();
        gateway.groups[1].hide_members = true;
        gateway.groups[1].members = vec![
            member("group/fast"),
            member("deepseek-v4-pro"),
            member("deepseek-v4-flash"),
            member("kimi-k3"),
        ];
        let binding = gateway.bindings.get("claude").unwrap();
        assert_eq!(pool_models(&gateway, binding), vec!["group/coder"]);
        assert_eq!(binding_default_model(&gateway, binding), "");
    }

    #[test]
    fn selected_provider_default_falls_back_on_case_insensitive_group_collision() {
        use crate::gateway::store::DefaultModelSelection;

        let mut gateway = gateway("GROUP/fast");
        let mut selected_provider = provider("GROUP", "fast");
        selected_provider.source = "extension:test".into();
        gateway.providers.push(selected_provider);
        gateway.bindings.get_mut("claude").unwrap().default_model_selection =
            Some(DefaultModelSelection {
                provider_id: "GROUP".into(),
                upstream_model: "fast".into(),
                provider_source: "extension:test".into(),
                provider_removed: false,
            });

        for disabled in [false, true] {
            gateway.groups[0].disabled = disabled;
            let binding = gateway.binding(&ToolId::Claude).unwrap();
            assert_eq!(binding_default_model(&gateway, binding), "deepseek-v4-pro");
            for model in ["", "unknown"] {
                assert_eq!(routed(&gateway, model)[0], pair("ds", "deepseek-v4-pro"));
            }
            let error = resolve_plan(&gateway, &ToolId::Claude, "GROUP/fast", None).unwrap_err();
            assert!(error.to_string().contains("冲突"), "{disabled}: {error:#}");
            assert_eq!(
                routed(&gateway, "ds/deepseek-v4-pro"),
                vec![pair("ds", "deepseek-v4-pro")]
            );
        }
    }

    #[test]
    fn unavailable_default_alias_keeps_the_original_model_identity() {
        use crate::gateway::store::DefaultModelSelection;

        for recorded in [false, true] {
            let mut gateway = gateway("DS/deepseek-v4-pro[1M]");
            let selection = DefaultModelSelection {
                provider_id: "ds".into(),
                upstream_model: "deepseek-v4-pro".into(),
                provider_source: String::new(),
                provider_removed: false,
            };
            let binding = gateway.bindings.get_mut("claude").unwrap();
            binding.default_model_selection = Some(selection.clone());
            if recorded {
                binding.model_selections.push(selection);
            }
            gateway.providers.push(provider("native", "DS/deepseek-v4-pro"));
            assert!(!routed(&gateway, "").is_empty());
            for effort in [false, true] {
                let alias = claude_desktop_alias("DS/deepseek-v4-pro", effort);
                let error = resolve_plan(&gateway, &ToolId::Claude, &alias, None).unwrap_err();
                assert!(error.to_string().contains("冲突"), "{recorded}: {alias}: {error:#}");
            }
        }
    }

    #[test]
    fn provider_models_matching_disabled_group_ids_remain_available_when_qualified() {
        let mut gateway = gateway("");
        gateway.providers = vec![provider("ds", "group/fast\nkimi-k3")];
        gateway.groups[0].disabled = true;
        let binding = gateway.bindings.get("claude").unwrap();
        assert_eq!(binding_default_model(&gateway, binding), "kimi-k3");
        assert!(!model_is_routable(&gateway, binding, "GROUP/FAST"));
        assert!(pool_models(&gateway, binding).contains(&"ds/group/fast".to_string()));
        assert!(codex_pool_models(&gateway, binding).contains(&"ds/group/fast".to_string()));
        assert_eq!(routed(&gateway, "ds/group/fast"), vec![pair("ds", "group/fast")]);

        gateway.providers = vec![provider("ds", "group/fast")];
        let binding = gateway.bindings.get("claude").unwrap();
        assert_eq!(binding_default_model(&gateway, binding), "ds/group/fast");
        assert_eq!(routed(&gateway, ""), vec![pair("ds", "group/fast")]);
    }

    #[test]
    fn unavailable_selected_default_uses_qualified_conflicting_native_model() {
        use crate::gateway::store::DefaultModelSelection;

        let mut gateway = gateway("ds/model");
        gateway.providers = vec![
            GatewayProvider { enabled: false, ..provider("ds", "model") },
            provider("other", "ds/model"),
        ];
        let binding = gateway.bindings.get_mut("claude").unwrap();
        binding.default_model_selection = Some(DefaultModelSelection {
            provider_id: "ds".into(),
            upstream_model: "model".into(),
            provider_source: String::new(),
            provider_removed: false,
        });
        let binding = binding.clone();
        assert_eq!(binding_default_model(&gateway, &binding), "other/ds/model");
        assert_eq!(routed(&gateway, ""), vec![pair("other", "ds/model")]);
        assert!(resolve_plan(&gateway, &ToolId::Claude, "ds/model", None).is_err());
    }

    #[test]
    fn empty_default_skips_a_conflicting_historical_selection() {
        use crate::gateway::store::DefaultModelSelection;

        let mut gateway = gateway("");
        gateway.providers = vec![
            provider("other", "ds/model"),
            GatewayProvider { enabled: false, ..provider("ds", "model") },
        ];
        gateway.bindings.get_mut("claude").unwrap().model_selections.push(
            DefaultModelSelection {
                provider_id: "ds".into(),
                upstream_model: "model".into(),
                provider_source: String::new(),
                provider_removed: false,
            },
        );
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        assert_eq!(binding_default_model(&gateway, binding), "other/ds/model");
        assert_eq!(routed(&gateway, ""), vec![pair("other", "ds/model")]);
        assert!(resolve_plan(&gateway, &ToolId::Claude, "ds/model", None).is_err());
    }

    #[test]
    fn disabled_group_members_are_filtered_again_after_sticky_and_agent_exclusion() {
        let mut gateway = gateway("group/disabled-member");
        gateway.groups.push(group(
            "disabled-member",
            GroupMode::InOrder,
            vec![member("ds/deepseek-v4-pro"), member("mirror/deepseek-v4-pro")],
        ));
        let first = resolve_plan(
            &gateway,
            &ToolId::Claude,
            "group/disabled-member",
            Some("disabled-member-session"),
        )
        .unwrap();
        assert_eq!(first.candidates[0].relay.id, "ds");
        remember_answer(&first, &first.candidates[0]);

        gateway.providers[0].enabled = false;
        let after_disable = resolve_plan(
            &gateway,
            &ToolId::Claude,
            "group/disabled-member",
            Some("disabled-member-session"),
        )
        .unwrap();
        assert!(after_disable.candidates.iter().all(|candidate| candidate.relay.id != "ds"));
        assert_eq!(after_disable.candidates[0].relay.id, "mirror");

        gateway.providers[2].enabled = false;
        let error = resolve_plan(
            &gateway,
            &ToolId::Claude,
            "group/disabled-member",
            Some("disabled-member-session"),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("没有可用成员"), "{error}");

        gateway.providers[0].enabled = true;
        gateway.providers[2].enabled = true;
        gateway
            .bindings
            .get_mut("claude")
            .unwrap()
            .pool_exclude
            .push("ds".into());
        let excluded = resolve_plan(
            &gateway,
            &ToolId::Claude,
            "group/disabled-member",
            Some("disabled-member-agent-excluded"),
        )
        .unwrap();
        assert!(excluded.candidates.iter().all(|candidate| candidate.relay.id != "ds"));
        assert_eq!(excluded.candidates[0].relay.id, "mirror");

        gateway.bindings.get_mut("claude").unwrap().pool_exclude.push("mirror".into());
        let error = resolve_plan(&gateway, &ToolId::Claude, "group/disabled-member", None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("模型组「disabled-member」没有可用成员"), "{error}");
    }

    #[test]
    fn disabled_provider_is_absent_from_auto_group_candidates() {
        let mut gateway = gateway("deepseek-v4-pro");
        gateway.providers[0].enabled = false;
        let plan = resolve_plan(&gateway, &ToolId::Claude, "deepseek-v4-pro", None).unwrap();
        assert!(plan.candidates.iter().all(|candidate| candidate.relay.id != "ds"));
        assert!(plan.candidates.iter().any(|candidate| candidate.relay.id == "mirror"));
    }

    #[test]
    fn bare_model_tries_every_provider_in_pool_order() {
        let gateway = gateway("deepseek-v4-pro");
        assert_eq!(
            routed(&gateway, "deepseek-v4-pro"),
            vec![
                pair("ds", "deepseek-v4-pro"),
                pair("mirror", "deepseek-v4-pro")
            ]
        );
        assert_eq!(routed(&gateway, "kimi-k3"), vec![pair("kimi", "kimi-k3")]);
        // 关掉的供应商不参与；不认识的模型改写成默认模型。
        assert_eq!(routed(&gateway, "off-model")[0].1, "deepseek-v4-pro");
        assert_eq!(routed(&gateway, "claude-opus-5-5")[0].1, "deepseek-v4-pro");
    }

    /// Claude Desktop 只认 Claude 名字：非 Claude 模型给数字别名，路由时还原成真实模型。
    #[test]
    fn claude_aliases_are_stable_digits_and_route_back() {
        // 带 claude 的名字原样；其余是「前缀 + 10 位数字」，同名永远同一个别名。
        assert_eq!(claude_alias("claude-opus-5-5"), "claude-opus-5-5");
        let alias = claude_alias("kimi-k3");
        let digits = alias.strip_prefix(CLAUDE_ALIAS_PREFIX).unwrap();
        assert_eq!(digits.len(), 10);
        assert!(digits.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(claude_alias("kimi-k3"), alias);
        assert_ne!(claude_alias("deepseek-v4-pro"), alias);

        let gateway = gateway("deepseek-v4-pro");
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        assert_eq!(
            effective_model(&gateway, &binding, "deepseek-v4-pro", &alias.to_uppercase()),
            "kimi-k3"
        );
        assert_eq!(routed(&gateway, &alias), vec![pair("kimi", "kimi-k3")]);
        // 模型组也有别名；对不上任何模型的别名按未知模型处理。
        assert_eq!(
            routed(&gateway, &claude_alias("group/fast"))[0],
            pair("ds", "deepseek-v4-flash")
        );
        assert_eq!(
            routed(&gateway, "claude-gw-0000000000")[0].1,
            "deepseek-v4-pro"
        );
    }

    /// #3107：Desktop 只认「是不是 1M」，所以窗口到 1M 才标 1M；256K / 400K 这类只报真实窗口、
    /// 明确不标 1M。模型组按最短的那家算。
    #[test]
    fn desktop_window_marks_1m_only_from_one_million() {
        let mut gateway = gateway("kimi-k3");
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        assert_eq!(claude_desktop_window(&gateway, &binding, "kimi-k3"), None);

        for (window, expected) in [
            (200_000, false),
            (400_000, false),
            (999_999, false),
            (1_000_000, true),
            (2_000_000, true),
        ] {
            gateway.providers[1]
                .model_windows
                .insert("kimi-k3".into(), window);
            assert_eq!(
                claude_desktop_window(&gateway, &binding, "kimi-k3"),
                Some((window, expected)),
                "{window}"
            );
        }

        // 组里一家 1M、一家 400K：按 400K 报，不标 1M。
        gateway.providers[1]
            .model_windows
            .insert("kimi-k3".into(), 1_000_000);
        gateway.providers[0]
            .model_windows
            .insert("deepseek-v4-flash".into(), 400_000);
        assert_eq!(
            claude_desktop_window(&gateway, &binding, "group/fast"),
            Some((400_000, false))
        );
    }

    /// #3107：Desktop 给 1M 模型出的 1M 选项 id 是 `<别名>[1m]`，两种别名带后缀都能还原成原模型。
    #[test]
    fn desktop_1m_variant_ids_route_back_to_original_model() {
        let gateway = gateway("deepseek-v4-pro");
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        for has_effort in [false, true] {
            let alias = claude_desktop_alias("kimi-k3", has_effort);
            for id in [
                alias.clone(),
                format!("{alias}[1m]"),
                format!("{alias}[1M]"),
            ] {
                assert_eq!(
                    effective_model(&gateway, &binding, "deepseek-v4-pro", &id),
                    "kimi-k3",
                    "{id}"
                );
            }
        }
    }

    /// 有思考档位的模型用 mythos-gw- 别名（Desktop 才出思考等级菜单），旧的 claude-gw- 别名仍能还原。
    #[test]
    fn effort_aliases_use_mythos_prefix_and_route_back() {
        assert_eq!(claude_desktop_alias("claude-test-model", true), "claude-test-model");
        assert_eq!(claude_desktop_alias("kimi-k3", false), claude_alias("kimi-k3"));
        let alias = claude_desktop_alias("kimi-k3", true);
        let digits = alias.strip_prefix(CLAUDE_EFFORT_ALIAS_PREFIX).unwrap();
        let old = claude_alias("kimi-k3");
        assert_eq!(digits, old.strip_prefix(CLAUDE_ALIAS_PREFIX).unwrap());
        let gateway = gateway("deepseek-v4-pro");
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        for requested in [alias.to_uppercase(), old] {
            assert_eq!(
                effective_model(&gateway, &binding, "deepseek-v4-pro", &requested),
                "kimi-k3"
            );
        }
    }

    /// #2703：绑定指定了审批模型时，codex-auto-review 改发到它；没指定时行为不变
    /// （池里有家把 codex-auto-review 列进模型表就发给它，否则改写成主模型）。
    #[test]
    fn auto_review_requests_follow_binding_review_model() {
        // 登录刷新测试会在进程内注册名为 chatgpt 的官方账号，本例用独立的 API 供应商。
        const REVIEW_PROVIDER: &str = "review-route-chatgpt";
        let mut gateway = gateway("deepseek-v4-pro");
        gateway
            .providers
            .insert(0, provider(REVIEW_PROVIDER, "gpt-5.5\ncodex-auto-review"));
        assert_eq!(
            routed(&gateway, "codex-auto-review"),
            vec![pair(REVIEW_PROVIDER, "codex-auto-review")]
        );
        gateway.providers.remove(0);
        assert_eq!(
            routed(&gateway, "codex-auto-review"),
            vec![
                pair("ds", "deepseek-v4-pro"),
                pair("mirror", "deepseek-v4-pro")
            ]
        );

        gateway
            .providers
            .insert(0, provider(REVIEW_PROVIDER, "gpt-5.5\ncodex-auto-review"));
        gateway.bindings.get_mut("claude").unwrap().auto_review_model =
            " kimi/kimi-k3 ".to_string();
        assert_eq!(
            routed(&gateway, "codex-auto-review"),
            vec![pair("kimi", "kimi-k3")]
        );
        // 模型组也可以：按组的成员展开。
        gateway.bindings.get_mut("claude").unwrap().auto_review_model = "group/fast".to_string();
        assert_eq!(
            routed(&gateway, "codex-auto-review"),
            vec![pair("ds", "deepseek-v4-flash"), pair("kimi", "kimi-k3")]
        );
        // 只影响审批请求，其它模型照旧。
        assert_eq!(routed(&gateway, "gpt-5.5"), vec![pair(REVIEW_PROVIDER, "gpt-5.5")]);
    }

    fn user_turn(text: &str) -> serde_json::Value {
        serde_json::json!({
            "model": "gpt-6-luna",
            "input": [
                { "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": "Keep the current chat title in developer text" }] },
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] }
            ]
        })
    }

    /// 起名请求只按最后一条用户消息的开头认：桌面版首次起名、重新起名、终端版起名都算，
    /// 正常对话里提到这些字、或别的角色消息里出现都不算。
    #[test]
    fn codex_title_requests_are_recognized_by_prompt_prefix() {
        assert!(is_codex_title_request(&user_turn(
            "You are a helpful assistant. You will be presented with a user prompt, and your job is to provide a short title for a task that will be created from that prompt.\nPrompt: 修一下登录"
        )));
        assert!(is_codex_title_request(&user_turn(
            "The description will open a workstream Page. Write one short sentence about the requested goal in at most 100 characters.\n\nYou are a helpful assistant. You will be presented with a user prompt, and your job is to provide a short title for a task that will be created from that prompt."
        )));
        assert!(is_codex_title_request(&user_turn(
            "You are in a fork of a voice chat.\nGenerate a concise UI title (up to 36 characters) for this chat in the thread context above."
        )));
        assert!(is_codex_title_request(&user_turn(
            "You are in a fork of an existing Codex thread.\nFill the structured description field with a compact, search-oriented summary (up to 100 characters) of the thread's current purpose."
        )));
        assert!(is_codex_title_request(&user_turn(
            "You write the one-line activity update displayed beneath an existing Codex task title.\nFill the structured summary field with one plain-text sentence of at most 96 characters."
        )));
        assert!(is_codex_title_request(&user_turn(
            "Keep the current chat title \"修登录\" if it still fits the conversation. If the focus has changed, write a more useful title."
        )));
        assert!(is_codex_title_request(&user_turn(
            "  Generate a concise, single-line task title of at most 36 characters"
        )));
        // 字符串形式的 content 也认。
        assert!(is_codex_title_request(&serde_json::json!({
            "input": [{ "role": "user", "content": "Keep the current chat title \"x\" if it still fits." }]
        })));

        assert!(!is_codex_title_request(&user_turn("帮我看看 Keep the current chat title 这句是什么意思")));
        assert!(!is_codex_title_request(&user_turn("修一下登录")));
        // 起名提示词在更早的用户消息里、最后一条是正常提问：不算。
        assert!(!is_codex_title_request(&serde_json::json!({
            "input": [
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Keep the current chat title \"x\"" }] },
                { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "好的" }] },
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "继续" }] }
            ]
        })));
        assert!(!is_codex_title_request(&serde_json::json!({ "input": "Keep the current chat title" })));
    }

    /// Codex 0.177+ / 26.1209 在 `client_metadata` 写入结构化 `thread_source` / `turn_trigger`，
    /// 并新增了 Workstream / Dot 起名提示词；两者都必须识别为起名请求且不误判普通会话（#3696）。
    #[test]
    fn codex_title_requests_are_recognized_by_turn_metadata_and_new_prompts() {
        let turn_metadata = serde_json::json!({
            "thread_source": "thread_title",
            "turn_trigger": "thread_title",
            "request_kind": "turn"
        })
        .to_string();
        assert!(is_codex_title_request(&serde_json::json!({
            "client_metadata": {
                "x-codex-turn-metadata": turn_metadata
            },
            "input": [
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Prompt with updated wording" }] }
            ]
        })));
        assert!(is_codex_title_request(&serde_json::json!({
            "client_metadata": { "turn_trigger": "thread_summary" },
            "input": [
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Summarize update" }] }
            ]
        })));
        assert!(is_codex_title_request(&user_turn(
            "Write a Workstream title and description in the user's language. Both fields will be visible to everyone with Workstream access."
        )));
        assert!(is_codex_title_request(&user_turn(
            "Name the Dot that will own the job in the JSON message below. Write its name in the title field."
        )));

        // 普通 composer 会话不能因带有 x-codex-turn-metadata 就误判为起名请求。
        let normal_metadata = serde_json::json!({
            "thread_source": "vscode",
            "turn_trigger": "composer",
            "request_kind": "turn"
        })
        .to_string();
        assert!(!is_codex_title_request(&serde_json::json!({
            "client_metadata": {
                "x-codex-turn-metadata": normal_metadata
            },
            "input": [
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "修一下登录" }] }
            ]
        })));
    }

    #[test]
    fn codex_0180_title_requests_are_recognized_by_output_schema() {
        let request = serde_json::json!({
            "model": "chatgpt/gpt-6.3-astra",
            "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Fix the login timeout" }] }],
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "codex_output_schema",
                    "strict": true,
                    "schema": {
                        "type": "object",
                        "properties": { "title": { "type": "string" } },
                        "required": ["title"],
                        "additionalProperties": false
                    }
                }
            }
        });
        assert!(is_codex_title_request(&request));

        let normal = serde_json::json!({
            "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Fix the login timeout" }] }],
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "other_schema",
                    "schema": { "type": "object", "properties": { "title": { "type": "string" } } }
                }
            }
        });
        assert!(!is_codex_title_request(&normal));
    }

    /// 绑定指定了起名模型时，起名请求改发到它；没指定、或不是起名请求时不改。
    #[test]
    fn title_requests_follow_binding_title_model() {
        let mut gateway = gateway("deepseek-v4-pro");
        let title = user_turn("Keep the current chat title \"x\" if it still fits the conversation.");
        assert_eq!(title_model_override(&gateway, &ToolId::Claude, &title), None);

        gateway.bindings.get_mut("claude").unwrap().title_model = " kimi/kimi-k3 ".to_string();
        let model = title_model_override(&gateway, &ToolId::Claude, &title).unwrap();
        assert_eq!(model, "kimi/kimi-k3");
        assert_eq!(routed(&gateway, &model), vec![pair("kimi", "kimi-k3")]);
        assert_eq!(
            title_model_override(&gateway, &ToolId::Claude, &user_turn("修一下登录")),
            None
        );
        // 没开网关的 Agent 不改。
        assert_eq!(title_model_override(&gateway, &ToolId::Codex, &title), None);
    }

    #[test]
    fn qualified_model_goes_to_that_provider_even_if_unlisted() {
        let gateway = gateway("deepseek-v4-pro");
        assert_eq!(
            routed(&gateway, "mirror/deepseek-v4-pro"),
            vec![pair("mirror", "deepseek-v4-pro")]
        );
        assert_eq!(
            routed(&gateway, "kimi/kimi-k3-preview"),
            vec![pair("kimi", "kimi-k3-preview")]
        );
        // 关掉的供应商不能用前缀绕过；也不静默换成默认模型，明确报错（#3179）。
        let error = resolve_plan(&gateway, &ToolId::Claude, "off/off-model", None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("已关闭"), "{error}");
    }

    #[test]
    fn groups_expand_members_and_nest() {
        let gateway = gateway("deepseek-v4-pro");
        let plan = resolve_plan(&gateway, &ToolId::Claude, "group/coder", None).unwrap();
        assert_eq!(plan.group_id.as_deref(), Some("coder"));
        let relays = plan
            .candidates
            .into_iter()
            .map(|candidate| (candidate.relay.id, candidate.upstream_model))
            .collect::<Vec<_>>();
        assert_eq!(
            relays,
            vec![
                pair("mirror", "deepseek-v4-pro"),
                pair("ds", "deepseek-v4-flash"),
                pair("kimi", "kimi-k3"),
            ]
        );
        // 自己引用自己的组不会死循环。
        assert_eq!(
            routed(&gateway, "group/loop"),
            vec![pair("kimi", "kimi-k3")]
        );
        // 空组不出现在模型列表里，请求它按未知模型处理。
        assert_eq!(routed(&gateway, "group/empty")[0].1, "deepseek-v4-pro");
    }

    #[test]
    fn request_images_are_detected_in_every_shape() {
        use serde_json::json;
        let cases = [
            // Responses：本轮输入里的图片。
            json!({ "input": [{ "type": "message", "role": "user", "content": [
                { "type": "input_text", "text": "看图" },
                { "type": "input_image", "image_url": "data:image/png;base64,AAAA" }
            ]}]}),
            // Responses：工具输出里的图片。
            json!({ "input": [{ "type": "function_call_output", "call_id": "c", "output": [
                { "type": "input_image", "image_url": "data:image/png;base64,AAAA" }
            ]}]}),
            json!({ "input": [{ "type": "computer_call_output", "call_id": "c", "output": {
                "type": "computer_screenshot", "file_id": "file-screen"
            }}]}),
            // Chat Completions。
            json!({ "messages": [{ "role": "user", "content": [
                { "type": "image_url", "image_url": { "url": "https://x.test/a.png" } }
            ]}]}),
            // Anthropic：工具结果里的图片块。
            json!({ "messages": [{ "role": "user", "content": [{ "type": "tool_result", "content": [
                { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AAAA" } }
            ]}]}]}),
            // Gemini。
            json!({ "contents": [{ "role": "user", "parts": [
                { "inlineData": { "mimeType": "image/jpeg", "data": "AAAA" } }
            ]}]}),
            json!({ "contents": [{ "parts": [{ "file_data": { "mime_type": "IMAGE/PNG", "file_uri": "gs://a" } }] }]}),
        ];
        for request in &cases {
            assert!(request_has_images(request), "{request}");
        }
        let text_only = [
            json!({ "input": "纯文本" }),
            json!({ "input": [{ "type": "message", "role": "user", "content": [
                { "type": "input_text", "text": "input_image image_url" }
            ]}]}),
            json!({ "messages": [{ "role": "user", "content": "hi" }] }),
            json!({ "contents": [{ "parts": [{ "inlineData": { "mimeType": "application/pdf", "data": "AAAA" } }] }]}),
            // 工具定义不算：只看消息字段。
            json!({ "input": [], "tools": [{ "type": "image" }] }),
        ];
        for request in &text_only {
            assert!(!request_has_images(request), "{request}");
        }
    }

    #[test]
    fn group_image_model_takes_requests_with_images() {
        use serde_json::json;
        let mut gateway = gateway("deepseek-v4-pro");
        gateway.providers.push(provider("vision", "gpt-6-vision"));
        let mut text = group(
            "text",
            GroupMode::InOrder,
            vec![member("ds/deepseek-v4-flash"), member("kimi-k3")],
        );
        text.image_input_model = "vision/gpt-6-vision".into();
        gateway.groups.push(text);
        let with_image = json!({ "model": "group/text", "input": [
            { "type": "message", "role": "user", "content": [
                { "type": "input_image", "image_url": "data:image/png;base64,AAAA" }
            ]},
            { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "好" }] },
            // 本轮没有新图，历史里的图片还在上下文里：照样走图像输入模型。
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "继续" }] }
        ]});
        let without = json!({ "model": "group/text", "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] }
        ]});
        let route = |request: &serde_json::Value| {
            let plan = resolve_plan_for_request(
                &gateway,
                &ToolId::Claude,
                "group/text",
                Some("image-conv"),
                request,
            )
            .unwrap();
            let pairs = plan
                .candidates
                .iter()
                .map(|candidate| (candidate.relay.id.clone(), candidate.upstream_model.clone()))
                .collect::<Vec<_>>();
            (plan, pairs)
        };

        let (plan, pairs) = route(&with_image);
        assert_eq!(pairs, vec![pair("vision", "gpt-6-vision")], "带图只发图像输入模型");
        assert_eq!(plan.group_id.as_deref(), Some("text"));
        assert_eq!(plan.sticky_ttl, None, "改发图像输入模型不记会话固定");
        assert_eq!(plan.preferred, None);

        let (plan, pairs) = route(&without);
        assert_eq!(
            pairs,
            vec![pair("ds", "deepseek-v4-flash"), pair("kimi", "kimi-k3")],
            "没图片照常按组路由"
        );
        assert_eq!(plan.sticky_ttl, Some(CACHE_STICKY_TTL));

        // 没设图像输入模型的组：带图也照旧按成员路由（行为不变）。
        assert_eq!(
            resolve_plan_for_request(&gateway, &ToolId::Claude, "group/fast", None, &with_image)
                .unwrap()
                .candidates
                .iter()
                .map(|candidate| (candidate.relay.id.clone(), candidate.upstream_model.clone()))
                .collect::<Vec<_>>(),
            vec![pair("ds", "deepseek-v4-flash"), pair("kimi", "kimi-k3")]
        );
    }

    #[test]
    fn unavailable_group_image_model_fails_instead_of_dropping_images() {
        use serde_json::json;
        let mut gateway = gateway("deepseek-v4-pro");
        let mut text = group("text", GroupMode::InOrder, vec![member("kimi-k3")]);
        // 指向关掉的供应商：不换成组里不收图的成员，也不换别家同名模型。
        text.image_input_model = "off/off-model".into();
        gateway.groups.push(text);
        let request = json!({ "messages": [{ "role": "user", "content": [
            { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
        ]}]});
        let error =
            resolve_plan_for_request(&gateway, &ToolId::Claude, "group/text", None, &request)
                .unwrap_err()
                .to_string();
        assert!(error.contains("图像输入模型 off/off-model 不可用"), "{error}");
        // 指向自己也算不可用，不会死循环。
        gateway.groups.last_mut().unwrap().image_input_model = "group/text".into();
        assert!(
            resolve_plan_for_request(&gateway, &ToolId::Claude, "group/text", None, &request)
                .is_err()
        );
        // 没图片的请求不受影响。
        assert_eq!(routed(&gateway, "group/text"), vec![pair("kimi", "kimi-k3")]);
    }

    #[test]
    fn rotate_and_weighted_change_the_first_member() {
        let mut gateway = gateway("deepseek-v4-pro");
        gateway.groups.push(group(
            "spin",
            GroupMode::Rotate,
            vec![member("ds/deepseek-v4-flash"), member("kimi/kimi-k3")],
        ));
        let firsts = (0..4)
            .map(|_| routed(&gateway, "group/spin")[0].0.clone())
            .collect::<Vec<_>>();
        assert_eq!(firsts, vec!["ds", "kimi", "ds", "kimi"]);

        gateway.groups.push(group(
            "heavy",
            GroupMode::Weighted,
            vec![
                GroupMember {
                    model: "ds/deepseek-v4-flash".to_string(),
                    weight: 3,
                },
                member("kimi/kimi-k3"),
            ],
        ));
        let ds_first = (0..8)
            .map(|_| routed(&gateway, "group/heavy")[0].0.clone())
            .filter(|id| id == "ds")
            .count();
        assert_eq!(ds_first, 6, "权重 3:1，8 次里 6 次先试 ds");
    }

    /// #2874：只有「池里没人提供 → 改写成默认模型」才算改写，要能被认出来记日志。
    #[test]
    fn mapping_unknown_model_to_default_is_reported() {
        let gateway = gateway("kimi-k3");
        let binding = gateway.active_binding(&ToolId::Claude).unwrap();
        assert_eq!(
            effective_model_detailed(&gateway, binding, "kimi-k3", "gpt-unknown"),
            ("kimi-k3".to_string(), true)
        );
        assert_eq!(
            effective_model_detailed(&gateway, binding, "kimi-k3", "kimi-k3"),
            ("kimi-k3".to_string(), false),
            "池里有的模型不算改写"
        );
        assert_eq!(
            effective_model_detailed(&gateway, binding, "kimi-k3", ""),
            ("kimi-k3".to_string(), false),
            "客户端没给模型名不算改写"
        );
        assert!(should_log_model_rewrite("claude", "gpt-unknown-throttle"));
        assert!(
            !should_log_model_rewrite("claude", "gpt-unknown-throttle"),
            "同一个模型 60 秒内只记一次"
        );
    }

    /// #2897：`<已删除的供应商>/<模型>` 不能带着前缀发给别家，池里有人提供同名模型时去掉前缀交给它。
    #[test]
    fn qualified_model_of_a_removed_provider_drops_the_prefix() {
        let mut gateway = gateway("kimi-k3");
        // 绑定里还声明着删掉的供应商的模型（删除前留下的）。
        gateway.bindings.get_mut("claude").unwrap().extra_models =
            vec!["gone/deepseek-v4-flash".to_string()];
        assert_eq!(
            routed(&gateway, "gone/deepseek-v4-flash"),
            vec![pair("ds", "deepseek-v4-flash")]
        );
        // 关掉的供应商同理。
        assert_eq!(
            routed(&gateway, "off/kimi-k3"),
            vec![pair("kimi", "kimi-k3")]
        );
        // 没人提供去掉前缀的模型时不乱发：落回原来的「未知模型」处理。
        assert!(
            routed(&gateway, "gone/nobody-serves-this")
                .iter()
                .all(|(_, model)| !model.starts_with("gone/")),
            "前缀不能原样发给上游"
        );
    }

    /// #3179：`<池外供应商>/<模型>` 不能按「未知模型」静默换成默认模型。
    #[test]
    fn qualified_model_of_an_unpooled_provider_is_never_swapped_for_the_default() {
        let codex_gateway = |policy: UnknownModelPolicy| {
            let mut gateway = GatewaySettings {
                providers: vec![
                    provider("pool-astra", "gpt-6-astra\ngpt-6.1-terra"),
                    provider("direct-cpa", "gpt-6.1-sol"),
                ],
                ..GatewaySettings::default()
            };
            gateway.bindings.insert(
                "codex".to_string(),
                AgentBinding {
                    enabled: true,
                    model: "gpt-6-astra".to_string(),
                    unknown_model: policy,
                    ..AgentBinding::default()
                },
            );
            gateway
        };
        let routed_codex = |gateway: &GatewaySettings, model: &str| {
            resolve_plan(gateway, &ToolId::Codex, model, None).map(|plan| {
                plan.candidates
                    .into_iter()
                    .map(|candidate| (candidate.relay.id, candidate.upstream_model))
                    .collect::<Vec<_>>()
            })
        };

        // 供应商在池里：照常发给它。
        let gateway = codex_gateway(UnknownModelPolicy::MapToDefault);
        assert_eq!(
            routed_codex(&gateway, "direct-cpa/gpt-6.1-sol").unwrap(),
            vec![pair("direct-cpa", "gpt-6.1-sol")]
        );

        for policy in [UnknownModelPolicy::MapToDefault, UnknownModelPolicy::Passthrough] {
            // 被排除出 Codex 的池：池里没人提供 gpt-6.1-sol → 明确报错，不改发到 gpt-6-astra。
            let mut gateway = codex_gateway(policy);
            gateway
                .bindings
                .get_mut("codex")
                .unwrap()
                .pool_exclude
                .push("direct-cpa".to_string());
            let binding = gateway.active_binding(&ToolId::Codex).unwrap();
            assert_eq!(
                effective_model_detailed(&gateway, binding, "gpt-6-astra", "direct-cpa/gpt-6.1-sol"),
                ("direct-cpa/gpt-6.1-sol".to_string(), false),
                "{policy:?}"
            );
            let error = routed_codex(&gateway, "direct-cpa/gpt-6.1-sol").unwrap_err().to_string();
            assert!(error.contains("direct-cpa") && error.contains("不在 codex 的共享供应商里"), "{error}");

            // 关掉的供应商同理。
            let mut gateway = codex_gateway(policy);
            gateway.providers[1].enabled = false;
            let error = routed_codex(&gateway, "direct-cpa/gpt-6.1-sol").unwrap_err().to_string();
            assert!(error.contains("已关闭"), "{error}");

            // 池里有别家提供同名模型：去掉前缀交给它，仍是 gpt-6.1-sol。
            gateway.providers.push(provider("official", "gpt-6.1-sol"));
            assert_eq!(
                routed_codex(&gateway, "direct-cpa/gpt-6.1-sol").unwrap(),
                vec![pair("official", "gpt-6.1-sol")],
                "{policy:?}"
            );
        }

        // 真正的未知模型仍按策略改写成默认模型（#2874 不受影响）。
        let gateway = codex_gateway(UnknownModelPolicy::MapToDefault);
        assert_eq!(
            routed_codex(&gateway, "gpt-unknown").unwrap(),
            vec![pair("pool-astra", "gpt-6-astra")]
        );
    }

    #[test]
    fn passthrough_sends_unknown_models_to_the_default_provider() {
        let mut gateway = gateway("kimi-k3");
        gateway.bindings.get_mut("claude").unwrap().unknown_model = UnknownModelPolicy::Passthrough;
        assert_eq!(
            routed(&gateway, "kimi-k3-preview"),
            vec![pair("kimi", "kimi-k3-preview")]
        );
        gateway.providers.clear();
        assert!(resolve_plan(&gateway, &ToolId::Claude, "kimi-k3", None).is_err());
    }

    #[test]
    fn glob_matches_any_run_of_characters_ignoring_case() {
        assert!(glob_matches(
            "openrouter/*:free",
            "OpenRouter/meta/llama-4:free"
        ));
        assert!(glob_matches("*-free", "big-pickle-free"));
        assert!(glob_matches("deepseek*", "deepseek-v4-pro"));
        assert!(glob_matches("*", "anything"));
        assert!(glob_matches("a*b*c", "a-x-b-y-c"));
        assert!(!glob_matches("a*b*c", "a-x-c-y-b"));
        assert!(!glob_matches("ab*ba", "aba"), "前后缀不能重叠");
        assert!(
            !glob_matches("deepseek", "deepseek-v4"),
            "没有 * 就要整串相同"
        );
    }

    #[test]
    fn pattern_members_follow_the_pool() {
        let mut gateway = gateway("group/wild");
        gateway.groups.push(group(
            "wild",
            GroupMode::InOrder,
            vec![member("*-v4-pro"), member("kimi/*")],
        ));
        assert_eq!(
            routed(&gateway, "group/wild"),
            vec![
                pair("ds", "deepseek-v4-pro"),
                pair("mirror", "deepseek-v4-pro"),
                pair("kimi", "kimi-k3"),
            ]
        );
        // 上游新增的模型自动算进来；关掉的供应商不算。
        gateway.providers[1].relay.model_list = "kimi-k3\nkimi-k3-turbo".to_string();
        assert_eq!(routed(&gateway, "group/wild").len(), 4);
        assert_eq!(
            pattern_matches(&gateway, "off/*"),
            Vec::<String>::new(),
            "关掉的供应商不匹配"
        );
        assert_eq!(
            pattern_matches(&gateway, "kimi/*"),
            vec!["kimi/kimi-k3", "kimi/kimi-k3-turbo"]
        );
    }

    #[test]
    fn persistent_sticky_reopens_the_original_deadline_and_invalidates_removed_members() {
        use crate::gateway::store::{GatewayPathTestScope, GatewayStore};
        let dir = tempfile::tempdir().unwrap();
        let _scope = GatewayPathTestScope::new(dir.path());
        let store = GatewayStore::default();
        let file = dir.path().join(sticky_store::FILE);
        let session = "session-private-3850";
        let mut settings = gateway("group/fast");
        let plan = |settings: &GatewaySettings| {
            preview_plan(settings, &ToolId::Claude, "group/fast", Some(session)).unwrap()
        };
        let default_plan = plan(&settings);
        remember_answer(&default_plan, &default_plan.candidates[0]);
        assert!(!file.exists(), "默认不会建库");

        settings.groups[0].sticky = GroupSticky::SessionPersistent;
        settings.providers[1].relay.api_key = "never-write-this-key".into();
        store.save(&settings).unwrap();
        let first = plan(&settings);
        let fallback = first.candidates.iter().find(|c| c.relay.id == "kimi").unwrap();
        remember_answer(&first, fallback);
        let bytes = std::fs::read(&file).unwrap();
        let disk = String::from_utf8_lossy(&bytes);
        assert!(!disk.contains(session) && !disk.contains("never-write-this-key"));
        let db = || rusqlite::Connection::open(&file).unwrap();
        let times = || db().query_row("SELECT updated,expires FROM bindings", [], |row| {
            Ok((row.get::<_,u64>(0)?,row.get::<_,u64>(1)?))
        }).unwrap();
        let (start, end) = times();
        assert_eq!(end - start, FALLBACK_STICKY_TTL.as_millis() as u64);
        // 关闭数据库连接后从磁盘重新加载。不等到真实时间流逝，模拟还差一分钟到期。
        db().execute("UPDATE bindings SET expires=?1", [start + 60_000]).unwrap();
        let reloaded = plan(&store.load().unwrap());
        assert_eq!(reloaded.candidates[0].relay.id, "kimi");
        remember_answer(&reloaded, &reloaded.candidates[0]);
        assert_eq!(times().1, start + 60_000);
        assert!(sticky_store::recall(&ToolId::Codex, "fast", session, SESSION_STICKY_TTL).is_none());
        assert!(sticky_store::recall(&ToolId::Claude, "fast", "another", SESSION_STICKY_TTL).is_none());
        db().execute("UPDATE bindings SET expires=0", []).unwrap();
        assert_eq!(plan(&settings).candidates[0].relay.id, "ds");
        remember_answer(&first, fallback);
        settings.providers[1].enabled = false;
        assert_eq!(plan(&settings).candidates[0].relay.id, "ds");
        store.save(&settings).unwrap();
        settings.providers[1].enabled = true;
        assert!(sticky_store::recall(&ToolId::Claude, "fast", session, SESSION_STICKY_TTL).is_none());
        remember_answer(&first, fallback);
        settings.groups[0].sticky = GroupSticky::Session;
        store.save(&settings).unwrap();
        assert!(sticky_store::recall(&ToolId::Claude, "fast", session, SESSION_STICKY_TTL).is_none());
    }

    #[test]
    fn persistent_auto_group_survives_reordering_and_only_matching_stream_failure_revokes_it() {
        use crate::gateway::store::{GatewayPathTestScope, GatewayStore};
        let dir = tempfile::tempdir().unwrap();
        let _scope = GatewayPathTestScope::new(dir.path());
        let store = GatewayStore::default();
        let mut settings = gateway("deepseek-v4-pro");
        settings.auto_models = true;
        let model = "deepseek-v4-pro";
        settings.auto_groups.insert(model.into(), AutoGroupSettings {
            sticky: GroupSticky::SessionPersistent, mode: GroupMode::InOrder,
            ..Default::default()
        });
        let plan = |settings: &GatewaySettings| {
            preview_plan(settings, &ToolId::Claude, model, Some("test-auto-3850")).unwrap()
        };
        let original = plan(&settings);
        let candidate = &original.candidates[0];
        let id = original.group_id.as_deref().unwrap();
        remember_answer(&original, candidate);
        let db = rusqlite::Connection::open(dir.path().join(sticky_store::FILE)).unwrap();
        let ttl: u64 = db.query_row("SELECT expires-updated FROM bindings", [], |row| row.get(0)).unwrap();
        assert_eq!(ttl, SESSION_STICKY_TTL.as_millis() as u64);
        drop(db);
        settings.auto_groups.get_mut(model).unwrap().member_order = vec!["mirror".into(), "ds".into()];
        store.save(&settings).unwrap();
        sticky_store::forget(&ToolId::Claude, id, "test-auto-3850", "mirror", model);
        assert_eq!(plan(&settings).candidates[0].relay.id, "ds");
        sticky_store::forget(&ToolId::Claude, id, "test-auto-3850", "ds", model);
        assert_eq!(plan(&settings).candidates[0].relay.id, "mirror");
    }

    #[test]
    fn long_persistent_sticky_is_opt_in_and_expires_after_30_days() {
        use crate::gateway::store::{GatewayPathTestScope, GatewayStore};
        let dir = tempfile::tempdir().unwrap();
        let _scope = GatewayPathTestScope::new(dir.path());
        let store = GatewayStore::default();
        let mut settings = gateway("deepseek-v4-pro");
        let model = "deepseek-v4-pro";
        let session = "long-session-3913";
        settings.auto_models = true;
        settings.auto_groups.insert(model.into(), AutoGroupSettings {
            sticky: GroupSticky::SessionPersistentLong, mode: GroupMode::InOrder,
            ..Default::default()
        });
        let plan = |settings: &GatewaySettings| {
            preview_plan(settings, &ToolId::Claude, model, Some(session)).unwrap()
        };
        let first = plan(&settings);
        assert_eq!(first.sticky_ttl, Some(LONG_SESSION_STICKY_TTL));
        assert!(first.persistent_sticky);
        let group_id = first.group_id.as_deref().unwrap();
        let chosen = &first.candidates[0];
        remember_answer(&first, chosen);
        let db = rusqlite::Connection::open(dir.path().join(sticky_store::FILE)).unwrap();
        let (updated, expires): (u64, u64) = db.query_row(
            "SELECT updated,expires FROM bindings", [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(expires - updated, LONG_SESSION_STICKY_TTL.as_millis() as u64);
        // Long affinity still uses the original short deadline for temporary fallback.
        let secondary = &first.candidates[1];
        remember_answer(&first, secondary);
        let fallback_ttl: u64 = db.query_row(
            "SELECT expires-updated FROM bindings", [], |row| row.get(0),
        ).unwrap();
        assert_eq!(fallback_ttl, FALLBACK_STICKY_TTL.as_millis() as u64);
        sticky_store::forget(&ToolId::Claude, group_id, session, &secondary.relay.id, &secondary.upstream_model);
        remember_answer(&first, chosen);
        // Simulate inactivity beyond the original 24h period without waiting.
        db.execute("UPDATE bindings SET updated=?1,expires=?2",
            [updated - 2 * SESSION_STICKY_TTL.as_millis() as u64,
             expires - 2 * SESSION_STICKY_TTL.as_millis() as u64]).unwrap();
        assert!(sticky_store::recall(&ToolId::Claude, group_id, session, LONG_SESSION_STICKY_TTL).is_some());
        assert!(sticky_store::recall(&ToolId::Claude, group_id, session, SESSION_STICKY_TTL).is_none());
        db.execute("UPDATE bindings SET expires=0", []).unwrap();
        assert!(sticky_store::recall(&ToolId::Claude, group_id, session, LONG_SESSION_STICKY_TTL).is_none());
        remember_answer(&first, chosen);
        settings.auto_groups.get_mut(model).unwrap().sticky = GroupSticky::Off;
        store.save(&settings).unwrap();
        assert!(!plan(&settings).persistent_sticky);
        assert!(sticky_store::recall(&ToolId::Claude, group_id, session, LONG_SESSION_STICKY_TTL).is_none());
    }

    #[test]
    fn sticky_groups_keep_a_conversation_on_the_member_that_answered() {
        let mut gateway = gateway("group/sticky-spin");
        gateway.groups.push(group(
            "sticky-spin",
            GroupMode::Rotate,
            vec![member("ds/deepseek-v4-flash"), member("kimi-k3")],
        ));
        let plan = |gateway: &GatewaySettings, conversation: &str| {
            resolve_plan(
                gateway,
                &ToolId::Claude,
                "group/sticky-spin",
                Some(conversation),
            )
            .unwrap()
        };
        let first = plan(&gateway, "sticky-conv");
        let answered = first.candidates[0].clone();
        remember_answer(&first, &answered);
        for _ in 0..3 {
            assert_eq!(
                plan(&gateway, "sticky-conv").candidates[0].relay.id,
                answered.relay.id,
                "轮换组里同一会话也先试上次回答的成员"
            );
        }
        // 别的会话照常轮换；不固定时按模式重新排。
        let others: Vec<String> = (0..2)
            .map(|_| {
                plan(&gateway, "another-conv").candidates[0]
                    .relay
                    .id
                    .clone()
            })
            .collect();
        assert_ne!(others[0], others[1]);
        gateway.groups.last_mut().unwrap().sticky = GroupSticky::Off;
        let spins: Vec<String> = (0..2)
            .map(|_| plan(&gateway, "sticky-conv").candidates[0].relay.id.clone())
            .collect();
        assert_ne!(spins[0], spins[1]);
    }

    #[test]
    fn slashed_model_names_beat_provider_prefixes() {
        let mut gateway = gateway("deepseek-v4-pro");
        gateway.providers.extend([
            provider("openai", "gpt-4o\ngpt-5"),
            provider("openrouter", "openai/gpt-5\nmeta/llama-5"),
        ]);
        // 池里有人把 `openai/gpt-5` 当完整模型名声明：按裸模型走 OpenRouter，不拆成 openai + gpt-5。
        assert_eq!(
            routed(&gateway, "openai/gpt-5"),
            vec![pair("openrouter", "openai/gpt-5")]
        );
        // 没人声明整串时照旧拆前缀。
        assert_eq!(
            routed(&gateway, "openai/gpt-4o"),
            vec![pair("openai", "gpt-4o")]
        );
        assert_eq!(
            routed(&gateway, "openrouter/openai/gpt-5"),
            vec![pair("openrouter", "openai/gpt-5")]
        );
        // 通配符口径相同：`openai/*` 里的 `openai/gpt-5` 归 OpenRouter，不再算 openai 的 gpt-5。
        assert_eq!(
            pattern_matches(&gateway, "openai/*"),
            vec!["openai/gpt-4o", "openrouter/openai/gpt-5"]
        );

        // 删掉 openai：指向 OpenRouter 的 `openai/gpt-5` 和还能匹配的通配符留下，只指向 openai 的去掉。
        let mut remaining = gateway.providers.clone();
        remaining.retain(|provider| provider.relay.id != "openai");
        assert!(member_outlives_provider(
            &remaining,
            "openai",
            "openai/gpt-5"
        ));
        assert!(member_outlives_provider(&remaining, "openai", "openai/*"));
        assert!(!member_outlives_provider(
            &remaining,
            "openai",
            "openai/gpt-4o"
        ));
        assert!(!member_outlives_provider(
            &remaining,
            "openai",
            "openai/gpt-*o"
        ));
        assert!(member_outlives_provider(
            &remaining,
            "openai",
            "kimi/kimi-k3"
        ));
        assert!(member_outlives_provider(&remaining, "openai", "gpt-5"));
    }

    #[test]
    fn preview_plan_does_not_advance_rotation() {
        let mut gateway = gateway("deepseek-v4-pro");
        gateway.groups.push(group(
            "peek",
            GroupMode::Rotate,
            vec![member("ds/deepseek-v4-flash"), member("kimi/kimi-k3")],
        ));
        let preview = |gateway: &GatewaySettings| {
            preview_plan(gateway, &ToolId::Claude, "group/peek", None)
                .unwrap()
                .candidates[0]
                .relay
                .id
                .clone()
        };
        let first = preview(&gateway);
        assert_eq!(preview(&gateway), first, "预览多少次都不推进轮换");
        assert_eq!(
            routed(&gateway, "group/peek")[0].0,
            first,
            "预览看到的就是下一个真实请求先试的成员"
        );
        assert_ne!(routed(&gateway, "group/peek")[0].0, first);
    }

    #[test]
    fn in_order_groups_only_hold_a_fallback_member_briefly() {
        // #2767：依次 + 整个会话固定，第一家答不了换到第二家后，不能把会话永久钉在第二家。
        let mut gateway = gateway("group/prio");
        let mut prio = group(
            "prio",
            GroupMode::InOrder,
            vec![member("ds/deepseek-v4-flash"), member("kimi-k3")],
        );
        prio.sticky = GroupSticky::Session;
        gateway.groups.push(prio);
        let plan = |conversation: &str| {
            resolve_plan(&gateway, &ToolId::Claude, "group/prio", Some(conversation)).unwrap()
        };
        let key = (ToolId::Claude, "prio".to_string(), "prio-conv".to_string());

        let first = plan("prio-conv");
        assert_eq!(
            first.preferred,
            Some(("ds".to_string(), "deepseek-v4-flash".to_string()))
        );
        let fallback = first
            .candidates
            .iter()
            .find(|candidate| candidate.relay.id == "kimi")
            .unwrap()
            .clone();
        remember_answer(&first, &fallback);
        let held = sticky_table().lock().unwrap().get(&key).cloned().unwrap();
        assert_eq!(held.3, FALLBACK_STICKY_TTL, "顶替只临时固定");
        assert!(held.4);
        assert_eq!(
            plan("prio-conv").candidates[0].relay.id,
            "kimi",
            "临时固定期内继续用顶替的成员，保住它的缓存"
        );
        // 期间再成功也不续期：仍按第一次顶替的时间算。
        remember_answer(&plan("prio-conv"), &fallback);
        assert_eq!(sticky_table().lock().unwrap().get(&key).unwrap().2, held.2);

        // 临时固定到期后先回去试排在前面的成员。
        sticky_table().lock().unwrap().get_mut(&key).unwrap().2 =
            Instant::now() - FALLBACK_STICKY_TTL - Duration::from_secs(1);
        let back = plan("prio-conv");
        assert_eq!(back.candidates[0].relay.id, "ds");
        // 排在前面的成员回答后按组的设置固定整个会话。
        let primary = back.candidates[0].clone();
        remember_answer(&back, &primary);
        let pinned = sticky_table().lock().unwrap().get(&key).cloned().unwrap();
        assert_eq!(pinned.3, SESSION_STICKY_TTL);
        assert!(!pinned.4);
        assert_eq!(plan("prio-conv").candidates[0].relay.id, "ds");
    }

    #[test]
    fn codex_auto_group_metadata_uses_ranked_members_in_agent_pool() {
        let model = "catalog-rank-fixture";
        let mut gateway = gateway(model);
        gateway.providers = [
            ("rank-a", "Alpha", "low"),
            ("rank-b", "Beta", "high"),
            ("rank-c", "Gamma", "medium"),
        ]
        .map(|(id, display, effort)| {
            let mut provider = provider(id, model);
            provider.relay.model_metadata = serde_json::json!({
                (model): {
                    "display_name": display,
                    "supported_reasoning_levels": [{ "effort": effort }],
                    "default_reasoning_level": effort,
                    "codex_plus_fast_support": if id == "rank-b" { "supported" } else { "unsupported" },
                }
            })
            .to_string();
            provider
        })
        .into();
        gateway
            .bindings
            .get_mut("claude")
            .unwrap()
            .pool_exclude
            .push("rank-c".into());
        let metadata = |gateway: &GatewaySettings| -> serde_json::Value {
            let binding = gateway.binding(&ToolId::Claude).unwrap();
            let catalog = crate::gateway::apply::codex_gateway_model_catalog(gateway, binding);
            serde_json::from_str(&catalog.model_metadata).unwrap()
        };
        assert_eq!(metadata(&gateway)[model]["default_reasoning_level"], "low");

        gateway.auto_groups.insert(
            model.into(),
            AutoGroupSettings {
                member_order: ["rank-c", "rank-b", "rank-a"].map(str::to_string).into(),
                ..AutoGroupSettings::default()
            },
        );
        assert_eq!(routed(&gateway, model)[0].0, "rank-b");
        let catalog = metadata(&gateway);
        assert_eq!(catalog[model]["default_reasoning_level"], "high");
        // Fast 和合入排序前一样跟着目录首选（现在是排在最前的成员）显示。
        assert_eq!(
            catalog[model]["additional_speed_tiers"],
            serde_json::json!(["fast"])
        );
        assert_eq!(
            catalog["rank-b/catalog-rank-fixture"]["additional_speed_tiers"],
            serde_json::json!(["fast"])
        );
        assert_eq!(
            catalog["rank-a/catalog-rank-fixture"]["default_reasoning_level"],
            "low"
        );
    }

    #[test]
    fn codex_ranked_auto_group_checks_capabilities_when_member_name_collides() {
        let model = "catalog-collision";
        let collision = "rank-b/catalog-collision";
        let mut gateway = gateway(model);
        let mut first = provider("rank-a", model);
        first.relay.model_metadata = serde_json::json!({
            (model): { "input_modalities": ["text"] }
        })
        .to_string();
        let second = provider("rank-b", model);
        let mut native = provider("native", collision);
        native.relay.model_metadata = serde_json::json!({
            (collision): {
                "input_modalities": ["text", "image"],
                "codex_plus_fast_support": "supported"
            }
        })
        .to_string();
        gateway.providers = vec![first, second, native];
        gateway.auto_groups.insert(
            model.into(),
            AutoGroupSettings {
                member_order: vec!["rank-b".into(), "rank-a".into()],
                ..AutoGroupSettings::default()
            },
        );

        let binding = gateway.binding(&ToolId::Claude).unwrap();
        let catalog = crate::gateway::apply::codex_gateway_model_catalog(&gateway, binding);
        let metadata: serde_json::Value = serde_json::from_str(&catalog.model_metadata).unwrap();
        assert_eq!(metadata[model]["codex_plus_group"], "自动组");
        assert_eq!(
            metadata[model]["input_modalities"],
            serde_json::json!(["text"])
        );
        assert_eq!(
            metadata[collision]["input_modalities"],
            serde_json::json!(["text", "image"])
        );
    }

    #[test]
    fn usage_groups_only_hold_when_this_request_switched_member() {
        // 额度优先每次按实时额度重排：固定在 A 后 A 的余量落到 B 后面，A 照常回答不能被判成顶替，
        // 否则额度接近的两个账号会每 10 分钟来回切、缓存反复失效。
        use crate::gateway::quota::{ProviderQuota, QuotaWindow, record};
        let quota = |used: f64| ProviderQuota {
            windows: vec![QuotaWindow {
                window_minutes: Some(300),
                used_percent: used,
                resets_at_ms: None,
                ..QuotaWindow::default()
            }],
            updated_at_ms: 0,
            ..ProviderQuota::default()
        };
        let mut gateway = gateway("group/usage-pin");
        gateway.providers.extend([
            provider("us-a", "usage-pin-model"),
            provider("us-b", "usage-pin-model"),
        ]);
        let mut usage = group("usage-pin", GroupMode::Usage, vec![member("usage-pin-model")]);
        usage.sticky = GroupSticky::Session;
        gateway.groups.push(usage);
        let plan = |gateway: &GatewaySettings| {
            resolve_plan(gateway, &ToolId::Claude, "group/usage-pin", Some("usage-conv")).unwrap()
        };
        let key = (ToolId::Claude, "usage-pin".to_string(), "usage-conv".to_string());
        let entry = || sticky_table().lock().unwrap().get(&key).cloned().unwrap();

        record("us-a", quota(20.0));
        record("us-b", quota(40.0));
        let first = plan(&gateway);
        assert_eq!(first.candidates[0].relay.id, "us-a");
        assert_eq!(first.preferred, None);
        remember_answer(&first, &first.candidates[0].clone());
        assert_eq!(entry().3, SESSION_STICKY_TTL);

        // A 用掉额度后排到 B 后面，但会话记着 A、A 照常回答：仍整会话固定。
        record("us-a", quota(60.0));
        let pinned = plan(&gateway);
        assert_eq!(pinned.candidates[0].relay.id, "us-a", "会话固定把 A 挪到最前");
        remember_answer(&pinned, &pinned.candidates[0].clone());
        assert_eq!(entry().3, SESSION_STICKY_TTL);
        assert!(!entry().4);

        // 这次 A 答不了、换到 B：临时固定，期间 B 接着回答也不续期。
        let switched = plan(&gateway);
        let b = switched
            .candidates
            .iter()
            .find(|candidate| candidate.relay.id == "us-b")
            .unwrap()
            .clone();
        remember_answer(&switched, &b);
        let held = entry();
        assert_eq!(held.3, FALLBACK_STICKY_TTL);
        assert!(held.4);
        let again = plan(&gateway);
        assert_eq!(again.candidates[0].relay.id, "us-b");
        remember_answer(&again, &again.candidates[0].clone());
        assert_eq!(entry().2, held.2, "顶替期内不续期");
        assert!(entry().4);
    }

    #[test]
    fn rotating_groups_keep_session_sticky_for_any_member() {
        let mut gateway = gateway("group/spin-session");
        let mut spin = group(
            "spin-session",
            GroupMode::Rotate,
            vec![member("ds/deepseek-v4-flash"), member("kimi-k3")],
        );
        spin.sticky = GroupSticky::Session;
        gateway.groups.push(spin);
        let first = resolve_plan(
            &gateway,
            &ToolId::Claude,
            "group/spin-session",
            Some("spin-conv"),
        )
        .unwrap();
        assert_eq!(first.preferred, None, "轮换没有优先级，不算顶替");
        remember_answer(&first, &first.candidates[1].clone());
        let table = sticky_table().lock().unwrap();
        let entry = table
            .get(&(ToolId::Claude, "spin-session".to_string(), "spin-conv".to_string()))
            .unwrap();
        assert_eq!(entry.3, SESSION_STICKY_TTL);
        assert!(!entry.4);
    }

    #[test]
    fn sticky_off_groups_are_not_remembered_and_the_table_stays_bounded() {
        let mut gateway = gateway("deepseek-v4-pro");
        let mut off = group(
            "never-sticky",
            GroupMode::InOrder,
            vec![member("ds/deepseek-v4-flash"), member("kimi/kimi-k3")],
        );
        off.sticky = GroupSticky::Off;
        gateway.groups.push(off);
        let plan = resolve_plan(
            &gateway,
            &ToolId::Claude,
            "group/never-sticky",
            Some("off-conv"),
        )
        .unwrap();
        assert_eq!(plan.sticky_ttl, None);
        let answered = plan.candidates[1].clone();
        remember_answer(&plan, &answered);
        let table = sticky_table().lock().unwrap();
        assert!(
            !table.contains_key(&(ToolId::Claude, "never-sticky".to_string(), "off-conv".to_string())),
            "不固定的组不记会话"
        );
        drop(table);

        // 表满时：按各条有效期清过期的，还多就淘汰最旧的，清到上限的 3/4。
        let mut table = StickyTable::new();
        let start = Instant::now();
        for index in 0..STICKY_LIMIT {
            table.insert(
                (ToolId::Claude, "g".to_string(), format!("c{index}")),
                (
                    "r".to_string(),
                    "m".to_string(),
                    start + Duration::from_millis(index as u64),
                    SESSION_STICKY_TTL,
                    false,
                    false,
                ),
            );
        }
        trim_sticky(&mut table, start + Duration::from_secs(1));
        assert!(table.len() < STICKY_TRIM_TO, "{}", table.len());
        assert!(table.contains_key(&(ToolId::Claude, "g".to_string(), format!("c{}", STICKY_LIMIT - 1))));
        assert!(!table.contains_key(&(ToolId::Claude, "g".to_string(), "c0".to_string())));
        // 短有效期的条目过期后直接清掉。
        let mut table = StickyTable::new();
        table.insert(
            (ToolId::Claude, "g".to_string(), "short".to_string()),
            (
                "r".to_string(),
                "m".to_string(),
                start,
                CACHE_STICKY_TTL,
                false,
                false,
            ),
        );
        trim_sticky(
            &mut table,
            start + CACHE_STICKY_TTL + Duration::from_secs(1),
        );
        assert!(table.is_empty());
    }

    #[test]
    fn usage_and_fast_modes_reorder_every_upstream() {
        use crate::gateway::quota::{ProviderQuota, QuotaWindow, record};
        let mut gateway = gateway("group/quota");
        gateway.providers.extend([
            provider("q-low", "same"),
            provider("q-unknown", "same"),
            provider("q-empty", "same"),
            provider("q-high", "same"),
        ]);
        let quota = |used: f64| ProviderQuota {
            windows: vec![QuotaWindow {
                window_minutes: Some(300),
                used_percent: used,
                resets_at_ms: None,
                ..QuotaWindow::default()
            }],
            updated_at_ms: 0,
            ..ProviderQuota::default()
        };
        record("q-low", quota(90.0));
        record("q-empty", quota(100.0));
        record("q-high", quota(10.0));
        gateway
            .groups
            .push(group("quota", GroupMode::Usage, vec![member("same")]));
        let order: Vec<String> = routed(&gateway, "group/quota")
            .into_iter()
            .map(|(relay, _)| relay)
            .collect();
        assert_eq!(order, ["q-high", "q-low", "q-unknown", "q-empty"]);

        gateway.providers.extend([
            provider("sp-slow", "speedy"),
            provider("sp-new", "speedy"),
            provider("sp-fast", "speedy"),
        ]);
        crate::gateway::speed::record("sp-slow", "speedy", Duration::from_millis(3000));
        crate::gateway::speed::record("sp-fast", "speedy", Duration::from_millis(400));
        gateway
            .groups
            .push(group("fastest", GroupMode::Fast, vec![member("speedy")]));
        let order: Vec<String> = routed(&gateway, "group/fastest")
            .into_iter()
            .map(|(relay, _)| relay)
            .collect();
        assert_eq!(order, ["sp-new", "sp-fast", "sp-slow"], "没测过的先试一次");

        // 没测过的试了一次失败：排到测过、能用的成员后面，不会每次都先试它。
        crate::gateway::speed::record_failure("sp-new", "speedy");
        let order: Vec<String> = routed(&gateway, "group/fastest")
            .into_iter()
            .map(|(relay, _)| relay)
            .collect();
        assert_eq!(order, ["sp-fast", "sp-slow", "sp-new"]);
    }

    #[test]
    fn codex_lists_shared_models_under_every_provider() {
        let mut gateway = gateway("deepseek-v4-pro");
        // 关了自动建组：只有各家固定的那份。
        gateway.auto_models = false;
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        assert!(
            !codex_pool_models(&gateway, &binding)
                .iter()
                .any(|model| model == "deepseek-v4-pro"),
            "关着时不列自动那份"
        );
        gateway.auto_models = true;
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        let models = codex_pool_models(&gateway, &binding);
        assert_eq!(
            models[..5],
            [
                "ds/deepseek-v4-pro".to_string(),
                "deepseek-v4-flash".to_string(),
                "kimi-k3".to_string(),
                "mirror/deepseek-v4-pro".to_string(),
                "deepseek-v4-pro".to_string(),
            ],
            "两家都有的 deepseek-v4-pro：各家名下各列一份固定的，最后一份裸名是自动切换入口"
        );
        let relays = binding_pool_relays(&gateway, &binding);
        let owner = |model: &str| {
            codex_model_owner(&relays, model)
                .map(|(index, upstream)| (relays[index].id.clone(), upstream))
        };
        assert_eq!(
            owner("ds/deepseek-v4-pro"),
            Some(pair("ds", "deepseek-v4-pro"))
        );
        assert_eq!(
            owner("mirror/deepseek-v4-pro"),
            Some(pair("mirror", "deepseek-v4-pro"))
        );
        assert_eq!(
            owner("deepseek-v4-pro"),
            Some(pair("ds", "deepseek-v4-pro"))
        );
        assert_eq!(owner("group/fast"), None);
        assert_eq!(serving_count(&relays, "DeepSeek-V4-Pro"), 2);
        // 固定的那份只发给那一家；裸名（自动）按池顺序依次尝试。
        assert_eq!(
            routed(&gateway, "ds/deepseek-v4-pro"),
            vec![pair("ds", "deepseek-v4-pro")]
        );
        assert_eq!(
            routed(&gateway, "mirror/deepseek-v4-pro"),
            vec![pair("mirror", "deepseek-v4-pro")]
        );
        assert_eq!(routed(&gateway, "deepseek-v4-pro").len(), 2);
    }

    #[test]
    fn codex_list_keeps_the_default_models_group_together() {
        let mut gateway = gateway("deepseek-v4-pro");
        gateway.auto_models = true;
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        // 默认模型是两家都有的 deepseek-v4-pro（自动切换入口）：自动那一块整体排到最前。
        let led = codex_pool_models_led_by(&gateway, &binding, "deepseek-v4-pro");
        assert_eq!(led[0], "deepseek-v4-pro");
        assert_eq!(led.len(), codex_pool_models(&gateway, &binding).len());
        // 默认模型是 kimi 独有的：kimi 那一块排最前，其余块的相对顺序不变。
        let led = codex_pool_models_led_by(&gateway, &binding, "kimi-k3");
        assert_eq!(led[0], "kimi-k3");
        assert_eq!(led[1], "ds/deepseek-v4-pro");
    }

    #[test]
    fn codex_binding_models_keep_known_declared_models_in_their_provider_block() {
        let gateway = gateway("kimi-k3");
        let mut binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        binding.extra_models = vec![
            "ds/private".into(),
            "DEEPSEEK-V4-FLASH".into(),
            "declared-only".into(),
        ];
        let models = codex_binding_models(&gateway, &binding);
        assert_eq!(&models[..2], ["kimi-k3", "ds/deepseek-v4-pro"]);
        assert!(models.windows(3).any(|block| {
            block == ["ds/deepseek-v4-pro", "deepseek-v4-flash", "ds/private"]
        }));
        assert_eq!(models.last().map(String::as_str), Some("declared-only"));
        assert_eq!(
            models
                .iter()
                .filter(|model| model.eq_ignore_ascii_case("deepseek-v4-flash"))
                .count(),
            1
        );
    }

    #[test]
    fn codex_pinned_single_provider_default_keeps_a_hidden_bare_alias() {
        // #3179：默认模型固定成「从某家下选」的 `kimi/kimi-k3`，kimi-k3 只有 kimi 一家提供。
        let gateway = gateway("kimi/kimi-k3");
        let mut binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        // 选择器那份列表照旧只有带前缀的名称，不重复显示。
        let pool = codex_pool_models(&gateway, &binding);
        assert!(pool.iter().any(|model| model == "kimi/kimi-k3"));
        assert!(!pool.iter().any(|model| model == "kimi-k3"));
        // /v1/models 也不变。
        assert!(!codex_binding_models(&gateway, &binding).iter().any(|model| model == "kimi-k3"));
        // Codex 目录里另有裸名，spawn_agent 指定 kimi-k3 才认得；路由不变，仍发给 kimi。
        assert_eq!(codex_pinned_default_alias(&gateway, &binding).as_deref(), Some("kimi-k3"));
        let catalog = crate::gateway::apply::codex_gateway_model_catalog(&gateway, &binding);
        let listed: Vec<String> = catalog
            .model_list
            .lines()
            .map(|line| crate::model_suffix::parse_model_suffix(line).0)
            .collect();
        assert_eq!(listed[0], "kimi/kimi-k3");
        assert_eq!(listed.iter().filter(|model| *model == "kimi-k3").count(), 1);
        assert!(model_is_routable(&gateway, &binding, "kimi-k3"));
        assert_eq!(routed(&gateway, "kimi-k3"), vec![pair("kimi", "kimi-k3")]);
        // 目录里裸名那份隐藏，带前缀的那份照常显示。
        let metadata: serde_json::Value = serde_json::from_str(&catalog.model_metadata).unwrap();
        assert_eq!(metadata["kimi-k3"]["visibility"], "hide");
        assert_eq!(metadata["kimi-k3"]["codex_plus_group_id"], "kimi");
        assert!(metadata["kimi/kimi-k3"].get("visibility").is_none());

        // 多家都有的模型、或默认模型本来就是裸名时没有别名。
        binding.model = "ds/deepseek-v4-pro".into();
        assert_eq!(codex_pinned_default_alias(&gateway, &binding), None);
        binding.model = "kimi-k3".into();
        assert_eq!(codex_pinned_default_alias(&gateway, &binding), None);
        let catalog = crate::gateway::apply::codex_gateway_model_catalog(&gateway, &binding);
        let metadata: serde_json::Value = serde_json::from_str(&catalog.model_metadata).unwrap();
        assert!(metadata["kimi-k3"].get("visibility").is_none());
    }

    #[test]
    fn codex_pool_dedupes_self_qualified_alias_of_a_single_provider_model() {
        // #3268：上游同时公布裸名和 `<本家 id>/模型` 两份写法时，目录里只保留一份，
        // 客户端选择器不再出现重复的模型名；只有带前缀写法的模型照常列出。
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(provider(
            "krill",
            "gpt-6.1-terra\nkrill/gpt-6.1-terra\nkrill/gpt-6.2-sol",
        ));
        gateway.bindings.insert(
            "claude".to_string(),
            AgentBinding {
                enabled: true,
                model: "krill/gpt-6.1-terra".to_string(),
                ..AgentBinding::default()
            },
        );
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        let pool = codex_pool_models(&gateway, &binding);
        assert_eq!(
            pool.iter()
                .filter(|model| model.eq_ignore_ascii_case("gpt-6.1-terra"))
                .count(),
            1
        );
        assert!(!pool
            .iter()
            .any(|model| model.eq_ignore_ascii_case("krill/gpt-6.1-terra")));
        assert!(pool.iter().any(|model| model == "krill/gpt-6.2-sol"));
        // 目录里裸名那份按固定默认别名规则隐藏，可见的仍只有一份（#3179 语义不变）。
        let catalog = crate::gateway::apply::codex_gateway_model_catalog(&gateway, &binding);
        let listed: Vec<String> = catalog
            .model_list
            .lines()
            .map(|line| crate::model_suffix::parse_model_suffix(line).0)
            .collect();
        assert_eq!(
            listed
                .iter()
                .filter(|model| model.eq_ignore_ascii_case("gpt-6.1-terra"))
                .count(),
            1
        );
        let metadata: serde_json::Value = serde_json::from_str(&catalog.model_metadata).unwrap();
        assert_eq!(metadata["gpt-6.1-terra"]["visibility"], "hide");
        assert_eq!(routed(&gateway, "gpt-6.1-terra"), vec![pair("krill", "gpt-6.1-terra")]);
    }

    #[test]
    fn codex_binding_models_dedupe_single_provider_bare_and_qualified_forms_and_case() {
        use crate::gateway::store::DefaultModelSelection;

        // 场景 A（#3488）：单供应商模型在默认固定为 `<id>/3.0` 且历史 model_selections 残留
        // `<id>/2.5` 时，目录保留旧会话可用的 `<id>/2.5` 但标为 visibility=hide，同一供应商下只露 1 条。
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(provider("MyRelay", "xxx-3.0-pro\nxxx-2.5-flash"));
        gateway.bindings.insert(
            "codex".to_string(),
            AgentBinding {
                enabled: true,
                model: "MyRelay/xxx-3.0-pro".to_string(),
                model_selections: vec![DefaultModelSelection {
                    provider_id: "MyRelay".to_string(),
                    upstream_model: "xxx-2.5-flash".to_string(),
                    provider_source: String::new(),
                    provider_removed: false,
                }],
                ..AgentBinding::default()
            },
        );
        let binding = gateway.binding(&ToolId::Codex).unwrap().clone();
        let catalog = crate::gateway::apply::codex_gateway_model_catalog(&gateway, &binding);
        let listed: Vec<String> = catalog
            .model_list
            .lines()
            .map(|line| crate::model_suffix::parse_model_suffix(line).0)
            .collect();
        let metadata: serde_json::Value = serde_json::from_str(&catalog.model_metadata).unwrap();
        let visible_25: Vec<&String> = listed
            .iter()
            .filter(|m| {
                (m.eq_ignore_ascii_case("xxx-2.5-flash")
                    || m.eq_ignore_ascii_case("MyRelay/xxx-2.5-flash"))
                    && metadata[m.as_str()]["visibility"] != "hide"
            })
            .collect();
        assert_eq!(visible_25.len(), 1, "目录里 2.5 可见条目应只有 1 条：{listed:?}");
        assert_eq!(metadata["MyRelay/xxx-2.5-flash"]["visibility"], "hide");
        assert_eq!(metadata["xxx-3.0-pro"]["visibility"], "hide");

        // 场景 B：上游同时公布裸名与大小写不同的 `<id>/<model>` 前缀时，池列表直接去重。
        let mut mixed_case = GatewaySettings::default();
        mixed_case.providers.push(provider(
            "MyRelay",
            "xxx-2.5-flash\nmyrelay/xxx-2.5-flash",
        ));
        mixed_case.bindings.insert(
            "codex".to_string(),
            AgentBinding {
                enabled: true,
                model: "xxx-2.5-flash".to_string(),
                ..AgentBinding::default()
            },
        );
        let mixed_binding = mixed_case.binding(&ToolId::Codex).unwrap().clone();
        let pool = codex_pool_models(&mixed_case, &mixed_binding);
        assert_eq!(
            pool.iter()
                .filter(|m| m.eq_ignore_ascii_case("xxx-2.5-flash")
                    || m.eq_ignore_ascii_case("myrelay/xxx-2.5-flash"))
                .count(),
            1,
            "池列表对大小写不同的本家前缀只应保留 1 条：{pool:?}"
        );
    }

    #[test]
    fn codex_endpoint_uses_provider_entries_without_changing_other_agents() {
        let mut gateway = gateway("kimi-k3");
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        gateway.bindings.insert("codex".into(), binding.clone());
        let codex = crate::gateway::server::exposed_models(&gateway, &ToolId::Codex);
        assert_eq!(codex, codex_binding_models(&gateway, &binding));
        assert!(codex.iter().any(|model| model == "ds/deepseek-v4-pro"));
        assert!(codex.iter().any(|model| model == "mirror/deepseek-v4-pro"));
        let claude = crate::gateway::server::exposed_models(&gateway, &ToolId::Claude);
        assert_eq!(claude, binding_exposed_models(&gateway, &binding));
        assert!(!claude.iter().any(|model| model == "ds/deepseek-v4-pro"));
    }

    #[test]
    fn codex_hidden_shared_member_does_not_hide_qualified_provider_entries() {
        let mut gateway = gateway("kimi-k3");
        gateway.auto_models = true;
        gateway.groups.push(GatewayGroup {
            hide_members: true,
            ..group(
                "shared",
                GroupMode::InOrder,
                vec![member("DeepSeek-V4-Pro")],
            )
        });
        let mut binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        let models = codex_binding_models(&gateway, &binding);
        assert!(!models.iter().any(|model| model == "deepseek-v4-pro"));
        assert!(models.iter().any(|model| model == "ds/deepseek-v4-pro"));
        assert!(models.iter().any(|model| model == "mirror/deepseek-v4-pro"));
        assert!(models.iter().any(|model| model == "group/shared"));
        assert_eq!(
            routed(&gateway, "ds/deepseek-v4-pro"),
            vec![pair("ds", "deepseek-v4-pro")]
        );
        assert_eq!(
            routed(&gateway, "mirror/deepseek-v4-pro"),
            vec![pair("mirror", "deepseek-v4-pro")]
        );

        // 默认及显式声明仍沿用通用发布逻辑的例外。
        binding.extra_models.push("deepseek-v4-pro".into());
        assert!(
            codex_binding_models(&gateway, &binding)
                .iter()
                .any(|model| model == "deepseek-v4-pro")
        );
        binding.extra_models.clear();
        binding.model = "deepseek-v4-pro".into();
        assert_eq!(codex_binding_models(&gateway, &binding)[0], "deepseek-v4-pro");
    }

    #[test]
    fn codex_hide_members_still_hides_the_selected_provider_entry() {
        let mut gateway = gateway("kimi-k3");
        gateway.auto_models = true;
        gateway.groups.push(GatewayGroup {
            hide_members: true,
            ..group(
                "selected",
                GroupMode::InOrder,
                vec![member("ds/deepseek-v4-pro")],
            )
        });
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        let models = codex_binding_models(&gateway, binding);
        assert!(!models.iter().any(|model| model == "ds/deepseek-v4-pro"));
        assert!(models.iter().any(|model| model == "mirror/deepseek-v4-pro"));
        assert!(models.iter().any(|model| model == "deepseek-v4-pro"));
        assert!(models.iter().any(|model| model == "group/selected"));
        assert_eq!(
            routed(&gateway, "ds/deepseek-v4-pro"),
            vec![pair("ds", "deepseek-v4-pro")]
        );
    }

    #[test]
    fn codex_catalog_owner_accepts_qualified_models_but_preserves_slashed_ids() {
        let mut gateway = gateway("ds/private-model");
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        let relays = binding_pool_relays(&gateway, &binding);
        assert_eq!(
            codex_model_owner(&relays, "DS/private-model"),
            Some((0, "private-model".into()))
        );
        assert_eq!(codex_model_owner(&relays, "off/private-model"), None);
        assert_eq!(
            routed(&gateway, "DS/private-model"),
            vec![pair("ds", "private-model")]
        );
        gateway
            .providers
            .push(provider("catalog-router", "ds/private-model"));
        let relays = binding_pool_relays(&gateway, &binding);
        assert_eq!(
            codex_model_owner(&relays, "ds/private-model"),
            Some((3, "ds/private-model".into()))
        );
        assert_eq!(
            routed(&gateway, "ds/private-model"),
            vec![pair("catalog-router", "ds/private-model")]
        );
    }

    #[test]
    fn known_codex_models_remain_available_when_their_route_still_works() {
        use crate::gateway::store::DefaultModelSelection;

        let mut gateway = gateway("deepseek-v4-pro");
        let binding = gateway.bindings.get_mut("claude").unwrap();
        binding.known_models.extend([
            "deepseek-v4-pro".into(),
            "group/fast".into(),
            "ds/private-model".into(),
        ]);
        binding.model_selections.push(DefaultModelSelection {
            provider_id: "ds".into(),
            upstream_model: "private-model".into(),
            provider_source: String::new(),
            provider_removed: false,
        });
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        assert!(!retired_codex_model(&gateway, binding, "ds/private-model"));

        gateway.providers[0].enabled = false;
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        assert!(!retired_codex_model(&gateway, binding, "deepseek-v4-pro"));
        assert!(!retired_codex_model(&gateway, binding, "group/fast"));
        assert!(retired_codex_model(&gateway, binding, "ds/private-model"));

        gateway.providers[1].enabled = false;
        gateway.providers[2].enabled = false;
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        assert!(retired_codex_model(&gateway, binding, "deepseek-v4-pro"));
        assert!(retired_codex_model(&gateway, binding, "group/fast"));

        gateway.providers[0].enabled = true;
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        assert!(!retired_codex_model(&gateway, binding, "deepseek-v4-pro"));
        assert!(!retired_codex_model(&gateway, binding, "group/fast"));
        assert!(!retired_codex_model(&gateway, binding, "ds/private-model"));
        assert!(!retired_codex_model(&gateway, binding, "never-published"));
    }

    #[test]
    fn registered_selection_keeps_catalog_members_consistent_with_routing() {
        use crate::gateway::store::DefaultModelSelection;

        let mut gateway = gateway("kimi-k3");
        gateway.providers[0].source = "preset:ds".into();
        gateway.providers[0].context_window = Some(128_000);
        gateway.providers[0].relay.model_metadata = serde_json::json!({
            "deepseek-v4-pro": {
                "display_name": "Selected model",
                "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}],
                "default_reasoning_level": "high"
            }
        })
        .to_string();
        gateway.providers[2].context_window = Some(32_000);
        gateway.providers[2].relay.model_metadata = serde_json::json!({
            "deepseek-v4-pro": {
                "supported_reasoning_levels": [{"effort": "medium"}],
                "default_reasoning_level": "medium"
            }
        })
        .to_string();
        let binding = gateway.bindings.get_mut("claude").unwrap();
        binding.extra_models.push("ds/deepseek-v4-pro".into());
        binding.model_selections.push(DefaultModelSelection {
            provider_id: "ds".into(),
            upstream_model: "deepseek-v4-pro".into(),
            provider_source: "preset:ds".into(),
            provider_removed: false,
        });

        let binding = gateway.binding(&ToolId::Claude).unwrap();
        let members = model_entry_members(&gateway, binding, "ds/deepseek-v4-pro");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].0.id, "ds");
        assert_eq!(members[0].1, "deepseek-v4-pro");
        assert_eq!(
            model_entry_window(&gateway, binding, "ds/deepseek-v4-pro"),
            Some(128_000)
        );
        assert_eq!(
            model_entry_reasoning_levels(&gateway, binding, "ds/deepseek-v4-pro"),
            vec!["low", "high"]
        );
        let relays = binding_pool_relays(&gateway, binding);
        assert_eq!(
            codex_model_route(&gateway, binding, &relays, "ds/deepseek-v4-pro"),
            Some(CodexModelRoute {
                index: 0,
                upstream: "deepseek-v4-pro".into(),
                providers: 2,
                shared_bare: false,
            })
        );
        let catalog = crate::gateway::apply::codex_gateway_model_catalog(&gateway, binding);
        let metadata: serde_json::Value = serde_json::from_str(&catalog.model_metadata).unwrap();
        assert_eq!(metadata["ds/deepseek-v4-pro"]["codex_plus_group_id"], "ds");
        assert_eq!(
            metadata["ds/deepseek-v4-pro"]["default_reasoning_level"],
            "high"
        );

        for change in ["disabled", "excluded", "source", "removed", "conflict"] {
            let mut changed = gateway.clone();
            match change {
                "disabled" => changed.providers[0].enabled = false,
                "excluded" => changed
                    .bindings
                    .get_mut("claude")
                    .unwrap()
                    .pool_exclude
                    .push("ds".into()),
                "source" => changed.providers[0].source = "extension:replacement".into(),
                "removed" => {
                    changed.bindings.get_mut("claude").unwrap().model_selections[0].provider_removed = true
                }
                "conflict" => changed.providers.push(provider("native", "ds/deepseek-v4-pro")),
                _ => unreachable!(),
            }
            let binding = changed.binding(&ToolId::Claude).unwrap();
            let relays = binding_pool_relays(&changed, binding);
            assert!(
                resolve_plan(&changed, &ToolId::Claude, "ds/deepseek-v4-pro", None).is_err(),
                "{change}"
            );
            assert!(
                model_entry_members(&changed, binding, "ds/deepseek-v4-pro").is_empty(),
                "{change}"
            );
            assert_eq!(
                model_entry_window(&changed, binding, "ds/deepseek-v4-pro"),
                None,
                "{change}"
            );
            assert!(
                model_entry_reasoning_levels(&changed, binding, "ds/deepseek-v4-pro").is_empty(),
                "{change}"
            );
            assert_eq!(
                codex_model_route(&changed, binding, &relays, "ds/deepseek-v4-pro"),
                None,
                "{change}"
            );
            let catalog = crate::gateway::apply::codex_gateway_model_catalog(&changed, binding);
            let metadata: serde_json::Value = serde_json::from_str(&catalog.model_metadata).unwrap();
            assert!(metadata["ds/deepseek-v4-pro"].is_null(), "{change}");
        }

        let legacy = model_entry_members(&gateway, binding, "old/deepseek-v4-pro");
        assert_eq!(legacy.len(), 2, "未登记的旧限定名继续按原规则回退");
    }

    #[test]
    fn codex_catalog_retains_only_available_historical_selections() {
        use crate::gateway::store::DefaultModelSelection;

        let mut gateway = gateway("kimi-k3");
        gateway.providers[0].source = "preset:ds".into();
        gateway.providers[2].enabled = false;
        gateway.bindings.get_mut("claude").unwrap().model_selections.push(
            DefaultModelSelection {
                provider_id: "ds".into(),
                upstream_model: "deepseek-v4-pro".into(),
                provider_source: "preset:ds".into(),
                provider_removed: false,
            },
        );
        let selected = "ds/deepseek-v4-pro";
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        assert!(!codex_pool_models(&gateway, binding).iter().any(|model| model == selected));
        assert!(codex_binding_models(&gateway, binding).iter().any(|model| model == selected));
        let catalog = crate::gateway::apply::codex_gateway_model_catalog(&gateway, binding);
        assert!(catalog.model_list.lines().any(|model| {
            crate::model_suffix::parse_model_suffix(model).0 == selected
        }));
        let metadata: serde_json::Value = serde_json::from_str(&catalog.model_metadata).unwrap();
        assert_eq!(metadata[selected]["codex_plus_group_id"], "ds");

        gateway.providers[0].enabled = false;
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        assert!(!codex_binding_models(&gateway, binding).iter().any(|model| model == selected));

        gateway.providers[0].enabled = true;
        gateway.providers.push(provider("native", selected));
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        let relays = binding_pool_relays(&gateway, binding);
        assert_eq!(codex_model_route(&gateway, binding, &relays, selected), None);
    }

    #[test]
    fn catalog_qualifies_native_name_conflicting_with_historical_selection() {
        use crate::gateway::store::DefaultModelSelection;

        let mut gateway = gateway("kimi-k3");
        gateway.providers[0].source = "preset:ds".into();
        gateway.providers[2].enabled = false;
        gateway.providers.push(provider("native", "ds/deepseek-v4-pro"));
        gateway.bindings.get_mut("claude").unwrap().model_selections.push(
            DefaultModelSelection {
                provider_id: "ds".into(),
                upstream_model: "deepseek-v4-pro".into(),
                provider_source: "preset:ds".into(),
                provider_removed: false,
            },
        );
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        let models = codex_binding_models(&gateway, binding);
        assert!(!models.iter().any(|model| model == "ds/deepseek-v4-pro"), "{models:?}");
        assert!(models.iter().any(|model| model == "native/ds/deepseek-v4-pro"), "{models:?}");
        assert!(resolve_plan(&gateway, &ToolId::Claude, "ds/deepseek-v4-pro", None).is_err());
        assert_eq!(
            routed(&gateway, "native/ds/deepseek-v4-pro"),
            vec![pair("native", "ds/deepseek-v4-pro")]
        );
        let relays = binding_pool_relays(&gateway, binding);
        let route =
            codex_model_route(&gateway, binding, &relays, "native/ds/deepseek-v4-pro").unwrap();
        assert_eq!(relays[route.index].id, "native");
        assert_eq!(route.upstream, "ds/deepseek-v4-pro");
        let catalog = crate::gateway::apply::codex_gateway_model_catalog(&gateway, binding);
        let metadata: serde_json::Value = serde_json::from_str(&catalog.model_metadata).unwrap();
        assert_eq!(
            metadata["native/ds/deepseek-v4-pro"]["codex_plus_group_id"],
            "native"
        );

        gateway.providers.push(provider("native2", "ds/deepseek-v4-pro"));
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        for model in [
            "native/ds/deepseek-v4-pro",
            "native2/ds/deepseek-v4-pro",
        ] {
            assert!(codex_binding_models(&gateway, binding).iter().any(|entry| entry == model));
        }
        assert!(!codex_binding_models(&gateway, binding)
            .iter()
            .any(|entry| entry == "ds/deepseek-v4-pro"));

        gateway.providers.push(provider("native3", "native/ds/deepseek-v4-pro"));
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        let relays = binding_pool_relays(&gateway, binding);
        let route =
            codex_model_route(&gateway, binding, &relays, "native/ds/deepseek-v4-pro").unwrap();
        assert_eq!(relays[route.index].id, "native3");
        assert_eq!(route.upstream, "native/ds/deepseek-v4-pro");
    }

    #[test]
    fn generic_agent_catalog_retains_available_historical_selection() {
        use crate::gateway::store::DefaultModelSelection;

        let mut gateway = gateway("kimi-k3");
        gateway.providers[0].source = "preset:ds".into();
        gateway.providers[2].enabled = false;
        gateway.bindings.get_mut("claude").unwrap().model_selections.push(
            DefaultModelSelection {
                provider_id: "ds".into(),
                upstream_model: "deepseek-v4-pro".into(),
                provider_source: "preset:ds".into(),
                provider_removed: false,
            },
        );
        let grok_binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        gateway.bindings.insert("grok".into(), grok_binding);
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        assert!(binding_exposed_models(&gateway, binding)
            .iter()
            .any(|model| model == "ds/deepseek-v4-pro"));
        for agent in [ToolId::Claude, ToolId::Grok] {
            assert!(crate::gateway::server::exposed_models(&gateway, &agent)
                .iter()
                .any(|model| model == "ds/deepseek-v4-pro"));
        }
        let grok = crate::gateway::apply::grok_gateway_profile(&gateway, binding, 57394);
        assert!(grok.model_list.lines().any(|model| {
            crate::model_suffix::parse_model_suffix(model).0 == "ds/deepseek-v4-pro"
        }));
        assert_eq!(
            routed(&gateway, "ds/deepseek-v4-pro"),
            vec![pair("ds", "deepseek-v4-pro")]
        );

        gateway.providers[0].enabled = false;
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        assert!(!binding_exposed_models(&gateway, binding)
            .iter()
            .any(|model| model == "ds/deepseek-v4-pro"));

        gateway.providers[0].enabled = true;
        gateway.providers.push(provider("native", "ds/deepseek-v4-pro"));
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        let models = binding_exposed_models(&gateway, binding);
        // #3445：登记名失效但 native 仍声明该模型，照常列出（连同 native 的限定名）。
        assert!(models.iter().any(|model| model == "ds/deepseek-v4-pro"), "{models:?}");
        assert!(models.iter().any(|model| model == "native/ds/deepseek-v4-pro"), "{models:?}");
        assert_eq!(
            routed(&gateway, "native/ds/deepseek-v4-pro"),
            vec![pair("native", "ds/deepseek-v4-pro")]
        );
    }

    #[test]
    fn pinned_default_and_selections_hide_their_bare_duplicates() {
        use crate::gateway::store::DefaultModelSelection;

        // #3296：Claude Desktop 只挑了一家，默认模型和挑选都是 `ds/<模型>`，
        // 列表里不应再出现同一模型的裸名。
        let mut gateway = gateway("ds/deepseek-v4-flash");
        gateway.providers[1].enabled = false;
        gateway.providers[2].enabled = false;
        gateway.groups.clear();
        gateway.bindings.get_mut("claude").unwrap().model_selections.push(DefaultModelSelection {
            provider_id: "ds".into(),
            upstream_model: "deepseek-v4-pro".into(),
            provider_source: String::new(),
            provider_removed: false,
        });
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        let models = binding_exposed_models(&gateway, binding);
        assert_eq!(models, vec!["ds/deepseek-v4-flash".to_string(), "ds/deepseek-v4-pro".to_string()]);
        // 裸名照样能用，只是不重复列出。
        assert_eq!(routed(&gateway, "deepseek-v4-pro"), vec![pair("ds", "deepseek-v4-pro")]);

        // 另一家也提供同名模型时，裸名是「多家自动切换」，和带前缀的不是一回事，照常列出。
        gateway.providers[2].enabled = true;
        let binding = gateway.binding(&ToolId::Claude).unwrap();
        let models = binding_exposed_models(&gateway, binding);
        assert!(models.iter().any(|model| model == "deepseek-v4-pro"), "{models:?}");
        assert!(models.iter().any(|model| model == "ds/deepseek-v4-pro"), "{models:?}");
    }

    #[test]
    fn codex_catalog_does_not_guess_a_provider_for_unknown_declared_models() {
        let mut gateway = gateway("group/private");
        gateway.groups.push(group(
            "private",
            GroupMode::InOrder,
            vec![member("ds/first"), member("ds/second")],
        ));
        let binding = gateway.bindings.get_mut("claude").unwrap();
        binding.extra_models.push("unlisted".into());
        let binding = binding.clone();
        let relays = binding_pool_relays(&gateway, &binding);
        assert_eq!(codex_model_route(&gateway, &binding, &relays, "unlisted"), None);
        assert!(model_entry_members(&gateway, &binding, "unlisted").is_empty());
        assert!(codex_model_members(&gateway, &binding, "group/empty").is_empty());
        assert_eq!(
            routed(&gateway, "unlisted"),
            vec![pair("ds", "unlisted"), pair("ds", "unlisted")]
        );
        gateway
            .groups
            .last_mut()
            .unwrap()
            .members
            .push(member("kimi/third"));
        let relays = binding_pool_relays(&gateway, &binding);
        assert_eq!(codex_model_route(&gateway, &binding, &relays, "unlisted"), None);
        assert_eq!(
            routed(&gateway, "unlisted"),
            vec![
                pair("ds", "unlisted"),
                pair("ds", "unlisted"),
                pair("kimi", "unlisted"),
            ]
        );
    }

    fn reset_subscription(id: &str, model: &str, reset: u64) -> GatewayProvider {
        use crate::gateway::quota::{ProviderQuota, QuotaWindow, record_for_relay};
        use base64::Engine;

        let mut sub = provider(id, model);
        sub.relay.relay_mode = RelayMode::Official;
        sub.relay.base_url.clear();
        sub.relay.api_key.clear();
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::json!({"iss": "https://auth.openai.com", "sub": id}).to_string(),
        );
        sub.relay.auth_contents = serde_json::json!({"tokens": {
            "id_token": format!("header.{claims}.signature"),
            "access_token": format!("{id}-access"),
            "account_id": format!("{id}-workspace")
        }}).to_string();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        record_for_relay(&sub.relay, ProviderQuota {
            windows: vec![QuotaWindow {
                window_minutes: Some(300),
                used_percent: 20.0,
                resets_at_ms: Some(now + reset),
                ..Default::default()
            }],
            updated_at_ms: now,
            windows_complete: true,
            ..Default::default()
        });
        sub
    }

    fn reset_gateway(model: &str, providers: Vec<GatewayProvider>) -> GatewaySettings {
        let mut settings = GatewaySettings { providers, ..Default::default() };
        let binding = settings.bindings.entry("codex".into()).or_default();
        binding.enabled = true;
        binding.model = model.into();
        binding.subscription_reset_priority = true;
        settings
    }

    fn reset_ids(plan: &RoutePlan) -> Vec<&str> {
        plan.candidates.iter().map(|candidate| candidate.relay.id.as_str()).collect()
    }

    #[test]
    fn approval_quota_and_subscription_policy_are_independent_of_the_ordinary_pool() {
        use crate::gateway::{pipeline, quota, store::SubscriptionPolicy};
        use key_pool::FailureClass;
        let id = "review-route-isolated";
        let mut official = reset_subscription(id, "shared-review", 100_000);
        official.subscription_policy = Some(SubscriptionPolicy::default());
        let mut settings = reset_gateway("shared-review", vec![official]);
        settings.bindings.get_mut("codex").unwrap().auto_review_model = format!("{id}/shared-review");
        let plan = |settings: &GatewaySettings, model| {
            resolve_plan(settings, &ToolId::Codex, model, Some("same-session"))
        };
        let quota_error = FailureClass::QuotaExhausted { reset_after: Some(Duration::from_secs(3600)) };
        let review = plan(&settings, "codex-auto-review").unwrap().candidates.remove(0);
        assert_eq!(review.key.purpose, RequestPurpose::AutoReview);
        assert_eq!(review.upstream_model, "shared-review");
        pipeline::record_candidate_failure(&review, &quota_error, true);
        assert!(!quota::DispatchGate::default().after_exhaustion(&settings, &review.relay));
        assert_ne!(quota::quota_for_relay(&review.relay).unwrap().official_allowed, Some(false));
        assert!(plan(&settings, "codex-auto-review").unwrap().cooling.is_some());
        let normal = plan(&settings, "shared-review").unwrap().candidates.remove(0);
        assert_eq!(normal.key.purpose, RequestPurpose::General);
        assert!(key_pool::retry_blocked(&normal.key, "shared-review", Instant::now()).is_none());
        key_pool::reset(id);
        pipeline::record_candidate_failure(&normal, &quota_error, true);
        assert!(plan(&settings, "shared-review").is_err());
        assert_eq!(plan(&settings, "codex-auto-review").unwrap().candidates.len(), 1);
        let routed = resolve_plan_for_request(
            &settings, &ToolId::Codex, "shared-review", None,
            &serde_json::json!({"model":"codex-auto-review"}),
        ).unwrap();
        assert_eq!(routed.candidates[0].key.purpose, RequestPurpose::AutoReview);
        assert_eq!(routed.source_model, "codex-auto-review");
        settings.providers[0].subscription_policy.as_mut().unwrap().default_used_percent_limit = Some(0);
        assert!(plan(&settings, "codex-auto-review").is_err(), "显式停用仍生效");
        key_pool::reset(id);
        quota::forget(id);
    }

    #[test]
    fn group_rotation_and_session_pins_are_scoped_to_the_agent() {
        for mode in [GroupMode::Rotate, GroupMode::Weighted] {
            let id = format!("agent-split-{mode:?}");
            let target = format!("group/{id}");
            let mut gw = reset_gateway(&target, vec![provider("split-a", "m"), provider("split-b", "m")]);
            gw.bindings.insert("claude".into(), gw.bindings["codex"].clone());
            gw.groups = vec![group(&id, mode, vec![member("split-a/m"), member("split-b/m")])];
            gw.groups[0].sticky = GroupSticky::Off;
            gw.groups_mut_for(Some("codex"));
            gw.groups_mut_for(Some("claude"));
            for first in ["split-a", "split-b", "split-a", "split-b"] {
                for agent in [ToolId::Codex, ToolId::Claude] {
                    let plan = resolve_plan(&gw, &agent, &target, None).unwrap();
                    assert_eq!(reset_ids(&plan)[0], first, "{agent:?} {mode:?}");
                }
            }
            for sticky in [GroupSticky::Cache, GroupSticky::Session] {
                for agent in ["codex", "claude"] {
                    let group = &mut gw.groups_mut_for(Some(agent))[0];
                    group.mode = GroupMode::InOrder;
                    group.sticky = sticky;
                    if agent == "claude" {
                        group.members = vec![member("split-b/m"), member("split-a/m")];
                    }
                }
                let session = format!("shared-{sticky:?}");
                let codex = resolve_plan(&gw, &ToolId::Codex, &target, Some(&session)).unwrap();
                remember_answer(&codex, &codex.candidates[0]);
                let claude = resolve_plan(&gw, &ToolId::Claude, &target, Some(&session)).unwrap();
                assert_eq!(reset_ids(&claude)[0], "split-b");
                remember_answer(&claude, &claude.candidates[0]);
                let codex = resolve_plan(&gw, &ToolId::Codex, &target, Some(&session)).unwrap();
                assert_eq!(reset_ids(&codex)[0], "split-a");
            }
        }
    }

    #[test]
    fn pinned_followups_do_not_consume_new_conversation_slots() {
        for mode in [GroupMode::Rotate, GroupMode::Weighted] {
            for sticky in [GroupSticky::Cache, GroupSticky::Session] {
                let id = format!("new-session-{mode:?}-{sticky:?}");
                let target = format!("group/{id}");
                let mut gw = reset_gateway(&target, vec![provider("turn-a", "m"), provider("turn-b", "m")]);
                gw.groups = vec![group(&id, mode, vec![member("turn-a/m"), member("turn-b/m")])];
                gw.groups[0].sticky = sticky;
                for (session, first) in ["turn-a", "turn-b", "turn-a", "turn-b"].iter().enumerate() {
                    let session = format!("session-{session}");
                    for _ in 0..2 {
                        let plan = resolve_plan(&gw, &ToolId::Codex, &target, Some(&session)).unwrap();
                        assert_eq!(&reset_ids(&plan)[0], first, "{mode:?} {sticky:?} {session}");
                        remember_answer(&plan, &plan.candidates[0]);
                    }
                }
            }
        }
    }

    #[test]
    fn review_rotation_uses_review_capacity_when_general_usage_is_exhausted() {
        use crate::gateway::{quota, store::{SubscriptionPolicy, SubscriptionLimitAction}};

        for mode in [GroupMode::Rotate, GroupMode::Weighted] {
            let id = format!("review-purpose-{mode:?}");
            let mut first = reset_subscription("review-purpose-a", "judge", 100_000);
            first.subscription_policy = Some(SubscriptionPolicy {
                on_limit: SubscriptionLimitAction::ApiFallback,
                ..Default::default()
            });
            let now = unix_now_ms();
            quota::record_for_relay(&first.relay, complete_quota_reading(now, 100.0, false, now + 100_000));
            let other = reset_subscription("review-purpose-b", "judge", 100_000);
            let mut gw = reset_gateway("judge", vec![first, other]);
            let binding = gw.bindings.get_mut("codex").unwrap();
            binding.subscription_reset_priority = false;
            binding.auto_review_model = format!("group/{id}");
            gw.groups = vec![group(&id, mode, vec![
                member("review-purpose-a/judge"), member("review-purpose-b/judge"),
            ])];
            gw.groups[0].sticky = GroupSticky::Off;
            for first in ["review-purpose-a", "review-purpose-b", "review-purpose-a", "review-purpose-b"] {
                let plan = resolve_plan(&gw, &ToolId::Codex, "codex-auto-review", None).unwrap();
                assert_eq!(reset_ids(&plan)[0], first, "{mode:?}");
                assert_eq!(plan.candidates.len(), 2);
            }
        }
    }

    #[test]
    fn sticky_api_cannot_cross_new_limits_in_auto_or_custom_groups() {
        use crate::gateway::quota::SubscriptionBlocked;
        use crate::gateway::store::{SubscriptionLimitAction, SubscriptionPolicy};

        for custom in [false, true] {
            let model = if custom { "sticky-custom-cap" } else { "sticky-auto-cap" };
            let target = if custom { "group/sticky-custom-cap" } else { model };
            let mut gw = reset_gateway(target, vec![
                reset_subscription("sticky-capped", model, 100_000),
                provider("sticky-paid", model),
            ]);
            gw.bindings.get_mut("codex").unwrap().subscription_reset_priority = false;
            if custom {
                gw.groups = vec![group(model, GroupMode::InOrder, vec![
                    member(&format!("sticky-capped/{model}")),
                    member(&format!("sticky-paid/{model}")),
                ])];
            }
            let conversation = Some(model);
            let first = resolve_plan(&gw, &ToolId::Codex, target, conversation).unwrap();
            remember_answer(&first, &first.candidates[1]);
            let sticky = resolve_plan(&gw, &ToolId::Codex, target, conversation).unwrap();
            assert_eq!(reset_ids(&sticky)[0], "sticky-paid");
            for (on_limit, status) in [
                (SubscriptionLimitAction::Stop, 429),
                (SubscriptionLimitAction::NextPermitted, 429),
                (SubscriptionLimitAction::ApiFallback, 200),
            ] {
                gw.providers[0].subscription_policy = Some(SubscriptionPolicy {
                    default_used_percent_limit: Some(0), on_limit, ..Default::default()
                });
                for session in [conversation, None] {
                    let planned = resolve_plan(&gw, &ToolId::Codex, target, session);
                    if status == 200 {
                        assert_eq!(reset_ids(&planned.unwrap()), ["sticky-paid"]);
                    } else {
                        assert_eq!(planned.unwrap_err().downcast_ref::<SubscriptionBlocked>().unwrap().status, status);
                    }
                }
            }
        }
    }

    #[test]
    fn quota_priority_only_counts_credentials_available_for_this_model() {
        use crate::gateway::{quota, store::{CredentialRotation, CredentialSettings}};
        let model = "quota-rank-m";
        let mut first = reset_subscription("rank-first", model, 100_000);
        first.credentials.rotation = Some(CredentialRotation::Usage);
        first.relay.accounts.push(crate::settings::RelayAccount {
            id: "second".into(),
            name: "Second".into(),
            auth_contents: reset_subscription("rank-second", model, 100_000).relay.auth_contents,
        });
        let second = first.relay.account_view("second").unwrap();
        let other = reset_subscription("rank-other", model, 100_000);
        let now = unix_now_ms();
        for (relay, used) in [(&first.relay, 90.0), (&second, 5.0), (&other.relay, 30.0)] {
            quota::record_for_relay(relay, complete_quota_reading(now, used, true, now + 100_000));
        }
        let mut gw = reset_gateway("group/quota-rank", vec![first, other]);
        gw.bindings.get_mut("codex").unwrap().subscription_reset_priority = false;
        gw.groups = vec![group("quota-rank", GroupMode::Usage, vec![
            member("rank-first/quota-rank-m"), member("rank-other/quota-rank-m"),
        ])];
        for settings in [
            CredentialSettings { disabled: true, ..Default::default() },
            CredentialSettings { models: vec!["other".into()], ..Default::default() },
            CredentialSettings { used_percent_limit: Some(4), ..Default::default() },
        ] {
            gw.providers[0].credentials.settings.insert("second".into(), settings);
            let plan = resolve_plan(&gw, &ToolId::Codex, "group/quota-rank", None).unwrap();
            assert_eq!(reset_ids(&plan), ["rank-other", "rank-first"]);
        }
        gw.providers[0].credentials.settings.clear();
        let plan = resolve_plan(&gw, &ToolId::Codex, "group/quota-rank", None).unwrap();
        assert_eq!(plan.candidates[0].key.key_id, "second");
    }

    #[test]
    fn account_cap_cannot_hide_subscription_stop_or_subscription_only() {
        use crate::gateway::{quota, store::{SubscriptionLimitAction, SubscriptionPolicy}};
        let model = "overlapping-caps";
        let mut sub = reset_subscription("caps-sub", model, 100_000);
        let extra = reset_subscription("caps-extra", model, 100_000);
        let now = unix_now_ms();
        for relay in [&sub.relay, &extra.relay] {
            quota::record_for_relay(relay, complete_quota_reading(now, 95.0, true, now + 100_000));
        }
        for id in ["official", "second"] {
            sub.credentials.settings.entry(id.into()).or_default().used_percent_limit = Some(80);
        }
        let mut gw = reset_gateway("group/overlap", vec![sub, provider("caps-paid", model)]);
        gw.groups = vec![group("overlap", GroupMode::InOrder, vec![
            member("caps-sub/overlapping-caps"), member("caps-paid/overlapping-caps"),
        ])];
        for multiple in [false, true] {
            if multiple {
                gw.providers[0].relay.accounts.push(crate::settings::RelayAccount {
                    id: "second".into(), name: "Second".into(), auth_contents: extra.relay.auth_contents.clone(),
                });
            }
            for (on_limit, status) in [
                (SubscriptionLimitAction::Stop, 429),
                (SubscriptionLimitAction::NextPermitted, 429),
                (SubscriptionLimitAction::ApiFallback, 200),
            ] {
                gw.providers[0].subscription_policy = Some(SubscriptionPolicy {
                    default_used_percent_limit: Some(90), on_limit, ..Default::default()
                });
                let plan = resolve_plan(&gw, &ToolId::Codex, "group/overlap", None);
                if status == 200 {
                    assert_eq!(reset_ids(&plan.unwrap()), ["caps-paid"]);
                } else {
                    assert_eq!(plan.unwrap_err().downcast_ref::<quota::SubscriptionBlocked>().unwrap().status, status);
                }
            }
        }
    }

    #[tokio::test]
    async fn image_route_keeps_subscription_policy_when_account_limit_also_applies() {
        use crate::gateway::quota::{record_for_relay, used_percent_for_relay};
        use crate::gateway::server::{ImageRequest, handle_codex_images_from_helper};
        use crate::gateway::store::{
            GatewayPathTestScope, GatewayStore, SubscriptionLimitAction, SubscriptionPolicy,
        };
        use tokio::io::AsyncReadExt;
        use tokio::net::{TcpListener, TcpStream};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

        let _log = crate::request_log::request_log_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let _scope = GatewayPathTestScope::new(dir.path());
        let paid = MockServer::start().await;
        Mock::given(path("/v1/images/generations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"b64_json": "AA=="}]
            })))
            .mount(&paid)
            .await;

        let model = "gpt-image-1";
        let mut sub = reset_subscription("caps-image-sub", model, 100_000);
        let mut auth: serde_json::Value = serde_json::from_str(&sub.relay.auth_contents).unwrap();
        auth["auth_mode"] = serde_json::json!("chatgpt");
        auth["codex_plus_gateway"] = serde_json::json!(true);
        sub.relay.auth_contents = auth.to_string();
        sub.relay.model = model.into();
        sub.source = "login:chatgpt".into();
        sub.proxy = paid.uri();
        sub.credentials.settings.entry(key_pool::OFFICIAL_KEY_ID.into())
            .or_default().used_percent_limit = Some(95);
        let now = unix_now_ms();
        record_for_relay(&sub.relay, complete_quota_reading(now, 95.0, true, now + 100_000));
        let mut api = provider("caps-image-paid", model);
        api.proxy = "direct".into();
        api.relay.base_url = format!("{}/v1", paid.uri());
        api.relay.upstream_base_url.clone_from(&api.relay.base_url);
        api.relay.model = model.into();
        crate::relay_config::normalize_relay_profile_for_storage(&mut api.relay).unwrap();
        let mut gateway = reset_gateway(model, vec![sub, api]);
        let store = GatewayStore::default();

        for (on_limit, expected, calls) in [
            (SubscriptionLimitAction::Stop, 429, 0),
            (SubscriptionLimitAction::NextPermitted, 403, 0),
            (SubscriptionLimitAction::ApiFallback, 200, 1),
        ] {
            gateway.providers[0].subscription_policy = Some(SubscriptionPolicy {
                default_used_percent_limit: Some(90), on_limit, ..Default::default()
            });
            store.save(&gateway).unwrap();
            let saved = store.load().unwrap();
            let subscription = &saved.providers[0];
            assert_eq!(used_percent_for_relay(&subscription.relay), Some(95.0));
            assert_eq!(
                subscription.credentials.settings[key_pool::OFFICIAL_KEY_ID].used_percent_limit,
                Some(95),
            );
            assert_eq!(saved.providers[1].relay.upstream_base_url, format!("{}/v1", paid.uri()));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            let dispatch = handle_codex_images_from_helper(
                &mut server,
                ImageRequest {
                    edits: false,
                    body: br#"{"model":"gpt-image-1","prompt":"fixture"}"#,
                    content_type: "application/json",
                    user_agent: None,
                },
                "POST",
                "/v1/images/generations",
                None,
            );
            tokio::time::timeout(Duration::from_secs(8), dispatch).await.unwrap().unwrap();
            drop(server);
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with(&format!("HTTP/1.1 {expected}")), "{on_limit:?}");
            assert_eq!(paid.received_requests().await.unwrap().len(), calls);
        }
    }

    #[test]
    fn quota_preflight_excludes_disabled_and_wrong_model_accounts_even_with_cooling() {
        use crate::gateway::quota::{self, SubscriptionBlocked};
        use crate::gateway::store::{CredentialSettings, SubscriptionLimitAction, SubscriptionPolicy};

        let model = "eligible-quota-model";
        let mut sub = reset_subscription("eligible-quota", model, 100_000);
        let exhausted = reset_subscription("eligible-exhausted", model, 100_000);
        sub.relay.accounts.push(crate::settings::RelayAccount {
            id: "second".into(), name: "Second".into(), auth_contents: exhausted.relay.auth_contents,
        });
        let second = sub.relay.account_view("second").unwrap();
        quota::record_official_limit_reached(&second, Some(Duration::from_secs(60)));
        let key = key_pool::expand_keys(&second).remove(0).key;
        key_pool::record_failure(&key, model, &key_pool::FailureClass::QuotaExhausted {
            reset_after: Some(Duration::from_secs(60)),
        }, Instant::now());
        let mut gw = gateway("group/eligible-quota");
        gw.providers = vec![sub, provider("eligible-paid", model)];
        gw.groups = vec![group("eligible-quota", GroupMode::InOrder, vec![
            member("eligible-quota/eligible-quota-model"), member("eligible-paid/eligible-quota-model"),
        ])];
        for settings in [
            CredentialSettings { disabled: true, ..Default::default() },
            CredentialSettings { models: vec!["other".into()], ..Default::default() },
        ] {
            gw.providers[0].credentials.settings.insert("official".into(), settings);
            for on_limit in [SubscriptionLimitAction::Stop, SubscriptionLimitAction::NextPermitted] {
                gw.providers[0].subscription_policy = Some(SubscriptionPolicy { on_limit, ..Default::default() });
                for mode in [GroupMode::InOrder, GroupMode::Rotate, GroupMode::Weighted] {
                    gw.groups[0].mode = mode;
                    let err = preview_plan(&gw, &ToolId::Claude, "group/eligible-quota", None).unwrap_err();
                    assert_eq!(err.downcast_ref::<SubscriptionBlocked>().unwrap().status, 429);
                }
            }
        }
        gw.providers[0].credentials.settings.clear();
        let restored = preview_plan(&gw, &ToolId::Claude, "group/eligible-quota", None).unwrap();
        assert_eq!(restored.candidates[0].key.key_id, "official");
        key_pool::reset("eligible-quota");
    }

    #[test]
    fn subscription_limits_exclude_accounts_before_rotation_and_weighting() {
        use crate::gateway::{quota, store::{CredentialRotation, SubscriptionPolicy}};

        for (rotation, expected) in [
            (CredentialRotation::Rotate, vec!["second", "third", "second", "third"]),
            (CredentialRotation::Weighted, vec!["second", "third", "third", "second", "third", "third"]),
        ] {
            let id = format!("quota-before-{rotation:?}");
            let model = "quota-before-rotation";
            let mut provider = reset_subscription(&id, model, 100_000);
            provider.subscription_policy = Some(SubscriptionPolicy::default());
            provider.credentials.rotation = Some(rotation);
            provider.credentials.settings.entry("third".into()).or_default().weight = Some(2);
            for slot in ["second", "third"] {
                let account = reset_subscription(&format!("{id}-{slot}"), model, 100_000);
                provider.relay.accounts.push(crate::settings::RelayAccount {
                    id: slot.into(), name: slot.into(), auth_contents: account.relay.auth_contents,
                });
            }
            // 仅有额度缓存，尚未给主账号记 Key 冷却，也不能把它的轮换份额给紧邻的账号。
            quota::record_official_limit_reached(&provider.relay, Some(Duration::from_secs(60)));
            let gateway = reset_gateway(model, vec![provider]);
            for slot in expected {
                let plan = resolve_plan(&gateway, &ToolId::Codex, model, None).unwrap();
                assert_eq!(plan.candidates.len(), 2);
                assert_eq!(plan.candidates[0].key.key_id, slot);
            }
            key_pool::reset(&id);
            quota::forget(&id);
        }
    }

    #[test]
    fn auto_group_preserves_quota_error_after_trying_the_next_subscription() {
        use crate::gateway::quota::SubscriptionBlocked;
        use crate::gateway::store::{SubscriptionLimitAction, SubscriptionPolicy};

        let model = "auto-quota-switch";
        let mut gw = reset_gateway(
            model,
            vec![
                reset_subscription("quota-first", model, 100_000),
                reset_subscription("quota-second", model, 200_000),
                provider("quota-paid-api", model),
            ],
        );
        gw.bindings
            .get_mut("codex")
            .unwrap()
            .subscription_reset_priority = false;
        let plan =
            |gw: &GatewaySettings| resolve_plan(gw, &ToolId::Codex, model, Some("quota-switch"));
        let initial = plan(&gw).unwrap();
        remember_answer(&initial, &initial.candidates[0]);
        let limit = SubscriptionPolicy {
            default_used_percent_limit: Some(0),
            on_limit: SubscriptionLimitAction::NextPermitted,
            ..Default::default()
        };
        gw.providers[0].subscription_policy = Some(limit.clone());
        assert_eq!(reset_ids(&plan(&gw).unwrap()), ["quota-second"]);
        gw.providers[1].subscription_policy = Some(limit);
        let error = plan(&gw).unwrap_err();
        assert_eq!(
            error.downcast_ref::<SubscriptionBlocked>().unwrap().status,
            429
        );
    }

    #[test]
    fn subscription_reset_priority_checks_stop_and_next_permitted_before_sort_or_sticky() {
        use crate::gateway::quota::SubscriptionBlocked;
        use crate::gateway::store::{SubscriptionLimitAction, SubscriptionPolicy};

        let model = "reset-gate";
        let mut gw = reset_gateway(model, vec![
            reset_subscription("gate-first", model, 3_600_000),
            provider("gate-api", model),
            reset_subscription("gate-late", model, 1_800_000),
            reset_subscription("gate-early", model, 900_000),
        ]);
        let conversation = Some("reset-gate-paid");
        let first = resolve_plan(&gw, &ToolId::Codex, model, conversation).unwrap();
        assert_eq!(reset_ids(&first), ["gate-early", "gate-api", "gate-late", "gate-first"]);
        remember_answer(&first, &first.candidates[1]);
        gw.providers[0].subscription_policy = Some(SubscriptionPolicy {
            default_used_percent_limit: Some(0),
            ..Default::default()
        });
        for conv in [None, conversation] {
            let error = resolve_plan(&gw, &ToolId::Codex, model, conv).unwrap_err();
            assert_eq!(error.downcast_ref::<SubscriptionBlocked>().unwrap().action, SubscriptionLimitAction::Stop);
        }
        // Stop 前已有可用成员时，只可尝试这段前缀。后面的早重置账号、已记住的 API 都不能越界。
        gw.providers[..3].rotate_right(1);
        let prefix = resolve_plan(&gw, &ToolId::Codex, model, conversation).unwrap();
        assert_eq!(reset_ids(&prefix), ["gate-late"]);
        assert_eq!(prefix.sticky_ttl, Some(CACHE_STICKY_TTL));
        gw.providers[..3].rotate_left(1);
        gw.providers[0].subscription_policy.as_mut().unwrap().on_limit = SubscriptionLimitAction::NextPermitted;
        for conv in [None, conversation] {
            let plan = resolve_plan(&gw, &ToolId::Codex, model, conv).unwrap();
            assert_eq!(reset_ids(&plan), ["gate-early", "gate-late"]);
            assert_eq!(reset_ids(&preview_plan(&gw, &ToolId::Codex, model, conv).unwrap()), reset_ids(&plan));
        }
        gw.providers[0].subscription_policy.as_mut().unwrap().on_limit = SubscriptionLimitAction::ApiFallback;
        let plan = resolve_plan(&gw, &ToolId::Codex, model, None).unwrap();
        assert_eq!(reset_ids(&plan), ["gate-api", "gate-early", "gate-late"]);
    }

    #[test]
    fn subscription_reset_priority_keeps_sessions_and_respects_explicit_routes() {
        let model = "reset-session";
        let mut gw = reset_gateway(model, vec![
            reset_subscription("session-late", model, 3_600_000),
            provider("session-api", model),
            reset_subscription("session-early", model, 900_000),
        ]);
        let conv = Some("reset-session-conv");
        let first = resolve_plan(&gw, &ToolId::Codex, model, conv).unwrap();
        assert_eq!(reset_ids(&first), ["session-early", "session-api", "session-late"]);
        assert_eq!(first.sticky_ttl, Some(SESSION_STICKY_TTL));
        assert_eq!(first.preferred, None);
        remember_answer(&first, &first.candidates[0]);
        gw.providers[0] = reset_subscription("session-late", model, 300_000);
        let next = resolve_plan(&gw, &ToolId::Codex, model, conv).unwrap();
        assert_eq!(reset_ids(&next)[0], "session-early");
        let fresh = resolve_plan(&gw, &ToolId::Codex, model, None).unwrap();
        assert_eq!(reset_ids(&fresh)[0], "session-late");
        let explicit = resolve_plan(&gw, &ToolId::Codex, "session-early/reset-session", conv).unwrap();
        assert_eq!(reset_ids(&explicit), ["session-early"]);
        assert_eq!(explicit.sticky_ttl, None);
        gw.groups.push(group("reset-custom", GroupMode::InOrder, vec![
            member("session-early/reset-session"), member("session-late/reset-session"),
        ]));
        let custom = resolve_plan(&gw, &ToolId::Codex, "group/reset-custom", conv).unwrap();
        assert_eq!(reset_ids(&custom), ["session-early", "session-late"]);
        assert_eq!(custom.sticky_ttl, Some(CACHE_STICKY_TTL));
        gw.bindings.get_mut("codex").unwrap().subscription_reset_priority = false;
        gw.providers.swap(0, 2);
        let off = resolve_plan(&gw, &ToolId::Codex, model, None).unwrap();
        assert_eq!(reset_ids(&off), ["session-early", "session-api", "session-late"]);
        assert_eq!(off.preferred, Some(pair("session-early", model)));
    }

    #[test]
    fn subscription_reset_priority_requires_two_permitted_slots_and_keeps_api_fallback_ttl() {
        use crate::gateway::store::{SubscriptionLimitAction, SubscriptionPolicy};

        let model = "reset-api-only";
        let mut gw = reset_gateway(model, vec![provider("reset-api-a", model), provider("reset-api-b", model)]);
        let conv = "reset-api-conv";
        let first = resolve_plan(&gw, &ToolId::Codex, model, Some(conv)).unwrap();
        assert_eq!(first.sticky_ttl, Some(CACHE_STICKY_TTL));
        assert_eq!(first.preferred, Some(pair("reset-api-a", model)));
        remember_answer(&first, &first.candidates[1]);
        let key = (ToolId::Codex, first.group_id.clone().unwrap(), conv.to_string());
        let held = sticky_table().lock().unwrap()[&key].clone();
        assert_eq!(held.3, FALLBACK_STICKY_TTL);
        assert!(held.4);
        let next = resolve_plan(&gw, &ToolId::Codex, model, Some(conv)).unwrap();
        assert_eq!(reset_ids(&next)[0], "reset-api-b");
        assert_eq!(next.preferred, first.preferred);
        gw.auto_groups.entry(model.into()).or_default().sticky = GroupSticky::Off;
        gw.providers.push(reset_subscription("reset-only", model, 900_000));
        let mut blocked = reset_subscription("reset-blocked", model, 300_000);
        blocked.subscription_policy = Some(SubscriptionPolicy {
            default_used_percent_limit: Some(0),
            on_limit: SubscriptionLimitAction::ApiFallback,
            ..Default::default()
        });
        gw.providers.push(blocked);
        let single = resolve_plan(&gw, &ToolId::Codex, model, Some(conv)).unwrap();
        assert_eq!(reset_ids(&single), ["reset-api-a", "reset-api-b", "reset-only"]);
        assert_eq!(single.sticky_ttl, None);
        assert_eq!(single.preferred, first.preferred);
    }

    #[test]
    fn subscription_reset_priority_leaves_weighted_and_rotating_auto_groups_alone() {
        use crate::gateway::store::{SubscriptionLimitAction, SubscriptionPolicy};

        for (model, mode) in [("reset-rotate", GroupMode::Rotate), ("reset-weighted", GroupMode::Weighted)] {
            let mut blocked = reset_subscription(&format!("{model}-blocked"), model, 100_000);
            blocked.subscription_policy = Some(SubscriptionPolicy {
                default_used_percent_limit: Some(0),
                on_limit: SubscriptionLimitAction::ApiFallback,
                ..Default::default()
            });
            let slow = format!("{model}-slow");
            let fast = format!("{model}-fast");
            let mut gw = reset_gateway(model, vec![
                blocked,
                reset_subscription(&slow, model, 3_600_000),
                reset_subscription(&fast, model, 900_000),
            ]);
            let auto = gw.auto_groups.entry(model.into()).or_default();
            auto.mode = mode;
            auto.sticky = GroupSticky::Off;
            auto.member_weights.insert(slow.clone(), 3);
            let mut slow_hits = 0;
            for _ in 0..4 {
                let plan = resolve_plan(&gw, &ToolId::Codex, model, None).unwrap();
                assert_eq!(plan.candidates.len(), 2);
                assert_eq!(plan.sticky_ttl, None);
                if plan.candidates[0].relay.id == slow { slow_hits += 1; }
            }
            assert_eq!(slow_hits, if mode == GroupMode::Weighted { 3 } else { 2 });
        }
    }

    #[test]
    fn shared_bare_models_route_through_their_auto_group() {
        let mut gateway = gateway("deepseek-v4-pro");
        // 自动组：成员是两家各自固定的那份，按池顺序；默认依次。
        let auto = auto_groups(&gateway);
        assert_eq!(auto.len(), 1);
        assert_eq!(auto[0].id, "auto:deepseek-v4-pro");
        assert_eq!(
            auto[0]
                .members
                .iter()
                .map(|m| m.model.as_str())
                .collect::<Vec<_>>(),
            ["ds/deepseek-v4-pro", "mirror/deepseek-v4-pro"]
        );
        let plan =
            resolve_plan(&gateway, &ToolId::Claude, "deepseek-v4-pro", Some("conv")).unwrap();
        assert_eq!(
            plan.group_id.as_deref(),
            Some("auto:deepseek-v4-pro"),
            "裸名走自动组，会话固定按组记"
        );
        assert_eq!(routed(&gateway, "deepseek-v4-pro").len(), 2);

        // 手动：只发给选中的那一家，答不了也不换。
        gateway.auto_groups.insert(
            "deepseek-v4-pro".into(),
            AutoGroupSettings {
                mode: GroupMode::Manual,
                pick: "mirror/deepseek-v4-pro".into(),
                ..AutoGroupSettings::default()
            },
        );
        assert_eq!(
            routed(&gateway, "deepseek-v4-pro"),
            vec![pair("mirror", "deepseek-v4-pro")]
        );

        // 隐藏这个自动组：裸名回到按池顺序依次试，也不再出现在 Codex 的列表里。
        gateway
            .auto_groups
            .get_mut("deepseek-v4-pro")
            .unwrap()
            .hidden = true;
        assert_eq!(routed(&gateway, "deepseek-v4-pro").len(), 2);
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        assert!(
            !codex_pool_models(&gateway, &binding)
                .iter()
                .any(|m| m == "deepseek-v4-pro")
        );
    }

    #[test]
    fn auto_group_reorder_changes_route_and_keeps_rotation() {
        let model = "auto-order-regression";
        let mut initial = gateway(model);
        initial.providers = ["order-a", "order-b", "order-c"]
            .map(|id| provider(id, model))
            .into();
        let temp = tempfile::tempdir().unwrap();
        let store = crate::gateway::store::GatewayStore::at(temp.path().join("gateway.json"));
        store.save(&initial).unwrap();
        let resolve = |gateway: &GatewaySettings, conversation| {
            resolve_plan(gateway, &ToolId::Claude, model, Some(conversation)).unwrap()
        };
        let first = resolve(&initial, "auto-order-regression-cache");
        assert_eq!(first.candidates[0].relay.id, "order-a");
        remember_answer(&first, &first.candidates[0]);
        let set_mode = |mode, sticky| {
            store
                .update(|gateway| {
                    let settings = gateway.auto_groups.entry(model.into()).or_default();
                    settings.mode = mode;
                    settings.sticky = sticky;
                    Ok(())
                })
                .unwrap()
                .0
        };
        let session = set_mode(GroupMode::InOrder, GroupSticky::Session);
        let first = resolve(&session, "auto-order-regression-session");
        remember_answer(&first, &first.candidates[0]);
        let reorder = |ids: [&str; 3]| {
            crate::gateway::apply::reorder_auto_group_members(
                &store,
                model,
                &ids.map(|id| format!("order-{id}/{model}")),
            )
            .unwrap()
        };
        let reordered = reorder(["c", "b", "a"]);
        assert_eq!(
            auto_groups(&reordered)[0]
                .members
                .iter()
                .map(|member| member.model.as_str())
                .collect::<Vec<_>>(),
            [
                "order-c/auto-order-regression",
                "order-b/auto-order-regression",
                "order-a/auto-order-regression"
            ]
        );
        assert_eq!(
            routed(&reordered, model),
            [
                pair("order-c", model),
                pair("order-b", model),
                pair("order-a", model)
            ]
        );
        // 排序后，固定在旧首选上的会话仍先试它，但它回答只算临时顶替，到期回到新排的第一个。
        let session_after_reorder = resolve(&reordered, "auto-order-regression-session");
        assert_eq!(session_after_reorder.candidates[0].relay.id, "order-a");
        remember_answer(&session_after_reorder, &session_after_reorder.candidates[0]);
        let session_key = (
            ToolId::Claude,
            session_after_reorder.group_id.clone().unwrap(),
            "auto-order-regression-session".to_string(),
        );
        let session_sticky = sticky_table()
            .lock()
            .unwrap()
            .get(&session_key)
            .cloned()
            .unwrap();
        assert_eq!(session_sticky.3, FALLBACK_STICKY_TTL, "排序后旧首选只临时固定");
        assert!(session_sticky.4);
        sticky_table()
            .lock()
            .unwrap()
            .get_mut(&session_key)
            .unwrap()
            .2 = Instant::now() - FALLBACK_STICKY_TTL - Duration::from_secs(1);
        assert_eq!(
            resolve(&reordered, "auto-order-regression-session").candidates[0]
                .relay
                .id,
            "order-c",
            "临时固定到期后按新顺序"
        );
        let off = set_mode(GroupMode::InOrder, GroupSticky::Off);
        assert_eq!(
            resolve(&off, "auto-order-regression-cache").candidates[0]
                .relay
                .id,
            "order-c"
        );

        let rotate = set_mode(GroupMode::Rotate, GroupSticky::Off);
        assert_eq!(routed(&rotate, model)[0].0, "order-c");
        let reordered = reorder(["a", "c", "b"]);
        let preview = preview_plan(&reordered, &ToolId::Claude, model, None).unwrap();
        assert_eq!(preview.candidates[0].relay.id, "order-c");
        let firsts: Vec<_> = (0..3)
            .map(|_| routed(&reordered, model).remove(0).0)
            .collect();
        assert_eq!(firsts, ["order-c", "order-b", "order-a"]);
    }

    #[test]
    fn hidden_members_leave_the_lists_but_still_route() {
        let mut gateway = gateway("deepseek-v4-pro");
        let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
        // 自动组隐藏成员：各家固定的那份不再单独列出，只剩自动那份。
        gateway.auto_groups.insert(
            "deepseek-v4-pro".into(),
            AutoGroupSettings {
                hide_members: true,
                ..AutoGroupSettings::default()
            },
        );
        let models = codex_pool_models(&gateway, &binding);
        assert!(
            !models
                .iter()
                .any(|m| m == "ds/deepseek-v4-pro" || m == "mirror/deepseek-v4-pro")
        );
        assert!(models.iter().any(|m| m == "deepseek-v4-pro"));
        assert_eq!(
            routed(&gateway, "ds/deepseek-v4-pro"),
            vec![pair("ds", "deepseek-v4-pro")],
            "直接写名字仍能用"
        );
        // 自建组隐藏成员：成员里的裸模型名不再出现在 Claude / Grok 的列表里。
        gateway.groups[0].hide_members = true;
        let models = pool_models(&gateway, &binding);
        assert!(
            !models.iter().any(|m| m == "kimi-k3"),
            "fast 组的成员 kimi-k3 被隐藏：{models:?}"
        );
    }

    /// 主动限速：上限按供应商带到每个候选上；没填（或填 0）就是不限。限速满了的 Key 不从候选里去掉。
    #[test]
    fn candidates_carry_their_provider_key_limits() {
        let mut gateway = gateway("deepseek-v4-pro");
        gateway.providers[0].key_rpm = Some(10);
        gateway.providers[0].key_concurrency = Some(2);
        gateway.providers[2].key_rpm = Some(0);
        let plan = resolve_plan(&gateway, &ToolId::Claude, "deepseek-v4-pro", None).unwrap();
        let limits: Vec<(String, KeyLimits)> = plan
            .candidates
            .iter()
            .map(|candidate| (candidate.relay.id.clone(), candidate.limits))
            .collect();
        assert_eq!(
            limits,
            vec![
                (
                    "ds".to_string(),
                    KeyLimits {
                        rpm: Some(10),
                        concurrency: Some(2)
                    }
                ),
                ("mirror".to_string(), KeyLimits::default()),
            ]
        );
        let key = plan.candidates[0].key.clone();
        let _slot = key_pool::try_acquire(&key, plan.candidates[0].limits, Instant::now());
        let _second = key_pool::try_acquire(&key, plan.candidates[0].limits, Instant::now());
        let again = resolve_plan(&gateway, &ToolId::Claude, "deepseek-v4-pro", None).unwrap();
        assert_eq!(again.candidates.len(), 2, "并发满了也不算冷却");
        assert_eq!(again.cooling, None);
    }

    #[test]
    fn codex_transport_model_preserves_ascii_and_encodes_non_ascii_deterministically() {
        use reqwest::header::HeaderValue;

        // 纯 ASCII 模型名（含限定名、路由组、常见符号）原样保留。
        for ascii in [
            "gpt-6.3-astra",
            "deepseek/deepseek-v4-pro",
            "group/daily",
            "catalog(local)/model-name",
        ] {
            assert!(is_codex_header_safe_model(ascii));
            assert_eq!(codex_transport_model(ascii), ascii);
        }

        // 非 ASCII 供应商限定名：保留 ASCII 上游模型段，整体请求头安全且大小写稳定。
        let provider_alias = codex_transport_model("catalog(本地分组)/model-name");
        assert!(provider_alias.starts_with(CODEX_TRANSPORT_ALIAS_PREFIX));
        assert!(provider_alias.ends_with("/model-name"));
        assert_eq!(
            codex_transport_model("CATALOG(本地分组)/MODEL-NAME"),
            provider_alias
                .split_once('/')
                .map(|(head, _)| format!("{head}/MODEL-NAME"))
                .unwrap()
        );
        assert_eq!(
            strip_codex_transport_alias_prefix(&provider_alias),
            Some("model-name")
        );
        let hv = HeaderValue::from_str(&provider_alias).unwrap();
        assert_eq!(hv.to_str().unwrap(), provider_alias);

        // 非 ASCII 模型组与非 ASCII 上游模型名：生成纯哈希标识，同样请求头安全。
        for non_ascii in ["group/本地分组", "中文模型", "catalog(本地分组)/中文模型"] {
            assert!(!is_codex_header_safe_model(non_ascii));
            let alias = codex_transport_model(non_ascii);
            assert!(alias.starts_with(CODEX_TRANSPORT_ALIAS_PREFIX));
            assert!(!alias.contains('/'));
            let hv = HeaderValue::from_str(&alias).unwrap();
            assert_eq!(hv.to_str().unwrap(), alias);
        }
    }

    #[test]
    fn weighted_group_excludes_quota_limited_member_and_restores_on_recovery() {
        use base64::Engine;
        use crate::gateway::quota::{ProviderQuota, QuotaWindow, forget, record_for_relay};
        use crate::gateway::store::{SubscriptionLimitAction, SubscriptionPolicy};

        let model = "weighted-quota-skip-model";
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let make_sub = |id: &str, cap: u8| {
            let mut p = provider(id, model);
            p.relay.relay_mode = RelayMode::Official;
            p.relay.base_url.clear();
            p.relay.api_key.clear();
            let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                serde_json::json!({"iss": "https://auth.openai.com", "sub": id}).to_string(),
            );
            p.relay.auth_contents = serde_json::json!({"tokens": {
                "id_token": format!("header.{claims}.signature"),
                "access_token": format!("{id}-access"),
                "account_id": format!("{id}-workspace")
            }})
            .to_string();
            let mut policy = SubscriptionPolicy {
                on_limit: SubscriptionLimitAction::NextPermitted,
                ..SubscriptionPolicy::default()
            };
            policy.window_used_percent_limits.insert("300".into(), cap);
            p.subscription_policy = Some(policy);
            p
        };
        let reading = |used: f64, allowed: bool| ProviderQuota {
            windows: vec![QuotaWindow {
                window_minutes: Some(300),
                used_percent: used,
                resets_at_ms: Some(u64::MAX),
                observed_at_ms: Some(now),
            }],
            updated_at_ms: now,
            official_allowed: Some(allowed),
            official_limit_reached: Some(!allowed),
            windows_complete: true,
            ..Default::default()
        };

        let sub_a = make_sub("wq-sub-a", 99);
        let sub_b = make_sub("wq-sub-b", 99);
        let sub_c = make_sub("wq-sub-c", 99);
        let mut gateway = gateway("group/wq-skip");
        gateway.providers = vec![sub_a.clone(), sub_b.clone(), sub_c.clone()];
        gateway.groups = vec![group(
            "wq-skip",
            GroupMode::Weighted,
            vec![
                GroupMember {
                    model: format!("wq-sub-a/{model}"),
                    weight: 3,
                },
                GroupMember {
                    model: format!("wq-sub-b/{model}"),
                    weight: 1,
                },
                GroupMember {
                    model: format!("wq-sub-c/{model}"),
                    weight: 3,
                },
            ],
        )];

        // 1) A 触达手动 99% 上限：排除 A 后，仅在 B(1) 与 C(3) 之间严格按 1:3 分配。
        record_for_relay(&sub_a.relay, reading(99.0, true));
        record_for_relay(&sub_b.relay, reading(10.0, true));
        record_for_relay(&sub_c.relay, reading(10.0, true));
        let mut counts = std::collections::HashMap::<String, usize>::new();
        for _ in 0..8 {
            let plan = resolve_plan(&gateway, &ToolId::Claude, "group/wq-skip", None).unwrap();
            assert!(
                plan.candidates.iter().all(|c| c.relay.id != "wq-sub-a"),
                "达到上限的账号 A 不应进入候选列表"
            );
            *counts.entry(plan.candidates[0].relay.id.clone()).or_default() += 1;
        }
        assert_eq!(counts.get("wq-sub-b").copied().unwrap_or(0), 2, "B 权重 1 应命中 2/8");
        assert_eq!(counts.get("wq-sub-c").copied().unwrap_or(0), 6, "C 权重 3 应命中 6/8");

        // 2) A 官方额度耗尽：同样排除 A，B 与 C 保持 1:3。
        record_for_relay(&sub_a.relay, reading(100.0, false));
        counts.clear();
        for _ in 0..8 {
            let plan = resolve_plan(&gateway, &ToolId::Claude, "group/wq-skip", None).unwrap();
            assert!(plan.candidates.iter().all(|c| c.relay.id != "wq-sub-a"));
            *counts.entry(plan.candidates[0].relay.id.clone()).or_default() += 1;
        }
        assert_eq!(counts.get("wq-sub-b").copied().unwrap_or(0), 2);
        assert_eq!(counts.get("wq-sub-c").copied().unwrap_or(0), 6);

        // 3) A 额度恢复后，自动按原权重 3:1:3 重新参与分配。
        record_for_relay(&sub_a.relay, reading(20.0, true));
        counts.clear();
        for _ in 0..7 {
            let plan = resolve_plan(&gateway, &ToolId::Claude, "group/wq-skip", None).unwrap();
            *counts.entry(plan.candidates[0].relay.id.clone()).or_default() += 1;
        }
        assert_eq!(counts.get("wq-sub-a").copied().unwrap_or(0), 3, "恢复后 A 权重 3 应命中 3/7");
        assert_eq!(counts.get("wq-sub-b").copied().unwrap_or(0), 1, "B 权重 1 应命中 1/7");
        assert_eq!(counts.get("wq-sub-c").copied().unwrap_or(0), 3, "C 权重 3 应命中 3/7");

        // 4) 全部成员耗尽时直接返回限额错误。
        record_for_relay(&sub_a.relay, reading(100.0, false));
        record_for_relay(&sub_b.relay, reading(100.0, false));
        record_for_relay(&sub_c.relay, reading(100.0, false));
        assert!(resolve_plan(&gateway, &ToolId::Claude, "group/wq-skip", None).is_err());

        for id in ["wq-sub-a", "wq-sub-b", "wq-sub-c"] {
            forget(id);
        }
    }

    #[test]
    fn rotate_group_excludes_quota_limited_member_without_skew() {
        use base64::Engine;
        use crate::gateway::quota::{ProviderQuota, QuotaWindow, forget, record_for_relay};
        use crate::gateway::store::{SubscriptionLimitAction, SubscriptionPolicy};

        let model = "rotate-quota-skip-model";
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let make_sub = |id: &str| {
            let mut p = provider(id, model);
            p.relay.relay_mode = RelayMode::Official;
            p.relay.base_url.clear();
            p.relay.api_key.clear();
            let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                serde_json::json!({"iss": "https://auth.openai.com", "sub": id}).to_string(),
            );
            p.relay.auth_contents = serde_json::json!({"tokens": {
                "id_token": format!("header.{claims}.signature"),
                "access_token": format!("{id}-access"),
                "account_id": format!("{id}-workspace")
            }})
            .to_string();
            p.subscription_policy = Some(SubscriptionPolicy {
                on_limit: SubscriptionLimitAction::NextPermitted,
                ..SubscriptionPolicy::default()
            });
            p
        };
        let reading = |used: f64, allowed: bool| ProviderQuota {
            windows: vec![QuotaWindow {
                window_minutes: Some(300),
                used_percent: used,
                resets_at_ms: Some(u64::MAX),
                observed_at_ms: Some(now),
            }],
            updated_at_ms: now,
            official_allowed: Some(allowed),
            official_limit_reached: Some(!allowed),
            windows_complete: true,
            ..Default::default()
        };

        let sub_a = make_sub("rq-sub-a");
        let sub_b = make_sub("rq-sub-b");
        let sub_c = make_sub("rq-sub-c");
        record_for_relay(&sub_a.relay, reading(100.0, false));
        record_for_relay(&sub_b.relay, reading(10.0, true));
        record_for_relay(&sub_c.relay, reading(10.0, true));

        let mut gateway = gateway("group/rq-skip");
        gateway.providers = vec![sub_a, sub_b, sub_c];
        gateway.groups = vec![group(
            "rq-skip",
            GroupMode::Rotate,
            vec![
                member(&format!("rq-sub-a/{model}")),
                member(&format!("rq-sub-b/{model}")),
                member(&format!("rq-sub-c/{model}")),
            ],
        )];
        let firsts: Vec<String> = (0..4)
            .map(|_| {
                resolve_plan(&gateway, &ToolId::Claude, "group/rq-skip", None)
                    .unwrap()
                    .candidates[0]
                    .relay
                    .id
                    .clone()
            })
            .collect();
        assert_eq!(firsts, vec!["rq-sub-b", "rq-sub-c", "rq-sub-b", "rq-sub-c"]);

        for id in ["rq-sub-a", "rq-sub-b", "rq-sub-c"] {
            forget(id);
        }
    }

    #[test]
    fn weighted_group_preserves_stop_and_next_permitted_api_boundaries() {
        use base64::Engine;
        use crate::gateway::quota::{ProviderQuota, QuotaWindow, forget, record_for_relay};
        use crate::gateway::store::{SubscriptionLimitAction, SubscriptionPolicy};

        let model = "weighted-quota-boundary-model";
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let make_sub = |id: &str, action: SubscriptionLimitAction| {
            let mut p = provider(id, model);
            p.relay.relay_mode = RelayMode::Official;
            p.relay.base_url.clear();
            p.relay.api_key.clear();
            let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                serde_json::json!({"iss": "https://auth.openai.com", "sub": id}).to_string(),
            );
            p.relay.auth_contents = serde_json::json!({"tokens": {
                "id_token": format!("header.{claims}.signature"),
                "access_token": format!("{id}-access"),
                "account_id": format!("{id}-workspace")
            }})
            .to_string();
            p.subscription_policy = Some(SubscriptionPolicy {
                on_limit: action,
                ..SubscriptionPolicy::default()
            });
            p
        };
        let reading = |used: f64, allowed: bool| ProviderQuota {
            windows: vec![QuotaWindow {
                window_minutes: Some(300),
                used_percent: used,
                resets_at_ms: Some(u64::MAX),
                observed_at_ms: Some(now),
            }],
            updated_at_ms: now,
            official_allowed: Some(allowed),
            official_limit_reached: Some(!allowed),
            windows_complete: true,
            ..Default::default()
        };

        // 1) on_limit = Stop 必须严格保持停止语义，不能悄悄跳过。
        let sub_stop = make_sub("wb-stop", SubscriptionLimitAction::Stop);
        let sub_ok = make_sub("wb-ok", SubscriptionLimitAction::NextPermitted);
        record_for_relay(&sub_stop.relay, reading(100.0, false));
        record_for_relay(&sub_ok.relay, reading(10.0, true));
        let mut stop_gw = gateway("group/wb-stop-grp");
        stop_gw.providers = vec![sub_stop, sub_ok.clone()];
        stop_gw.groups = vec![group(
            "wb-stop-grp",
            GroupMode::Weighted,
            vec![
                GroupMember {
                    model: format!("wb-stop/{model}"),
                    weight: 3,
                },
                GroupMember {
                    model: format!("wb-ok/{model}"),
                    weight: 1,
                },
            ],
        )];
        let stop_errors = (0..4)
            .filter(|_| resolve_plan(&stop_gw, &ToolId::Claude, "group/wb-stop-grp", None).is_err())
            .count();
        assert_eq!(stop_errors, 3, "Stop 策略在选中受限账号时仍应停止请求");

        // 2) on_limit = NextPermitted 且组内混有 API 供应商时，不能把受限订阅的权重泄漏到 API。
        let sub_next = make_sub("wb-next", SubscriptionLimitAction::NextPermitted);
        record_for_relay(&sub_next.relay, reading(100.0, false));
        let api = provider("wb-api", model);
        let mut mixed_gw = gateway("group/wb-mixed-grp");
        mixed_gw.providers = vec![sub_next, sub_ok.clone(), api.clone()];
        mixed_gw.groups = vec![group(
            "wb-mixed-grp",
            GroupMode::Weighted,
            vec![
                GroupMember {
                    model: format!("wb-next/{model}"),
                    weight: 3,
                },
                GroupMember {
                    model: format!("wb-ok/{model}"),
                    weight: 1,
                },
                GroupMember {
                    model: format!("wb-api/{model}"),
                    weight: 1,
                },
            ],
        )];
        let api_hits = (0..5)
            .filter(|_| {
                resolve_plan(&mixed_gw, &ToolId::Claude, "group/wb-mixed-grp", None)
                    .unwrap()
                    .candidates[0]
                    .relay
                    .id
                    == "wb-api"
            })
            .count();
        assert_eq!(api_hits, 1, "NextPermitted 受限账号的权重不得转给 API 供应商");

        // 3) on_limit = ApiFallback 允许回退 API 时，可安全排除受限账号并按剩余成员权重 1:3 分配。
        let sub_fb = make_sub("wb-fb", SubscriptionLimitAction::ApiFallback);
        record_for_relay(&sub_fb.relay, reading(100.0, false));
        let mut fb_gw = gateway("group/wb-fb-grp");
        fb_gw.providers = vec![sub_fb, sub_ok, api];
        fb_gw.groups = vec![group(
            "wb-fb-grp",
            GroupMode::Weighted,
            vec![
                GroupMember {
                    model: format!("wb-fb/{model}"),
                    weight: 3,
                },
                GroupMember {
                    model: format!("wb-ok/{model}"),
                    weight: 1,
                },
                GroupMember {
                    model: format!("wb-api/{model}"),
                    weight: 3,
                },
            ],
        )];
        let fb_api_hits = (0..8)
            .filter(|_| {
                resolve_plan(&fb_gw, &ToolId::Claude, "group/wb-fb-grp", None)
                    .unwrap()
                    .candidates[0]
                    .relay
                    .id
                    == "wb-api"
            })
            .count();
        assert_eq!(fb_api_hits, 6, "ApiFallback 排除受限账号后，API 权重 3 应命中 6/8");

        for id in ["wb-stop", "wb-ok", "wb-next", "wb-fb"] {
            forget(id);
        }
    }

    fn make_official_quota_sub(
        id: &str,
        model: &str,
        policy: Option<crate::gateway::store::SubscriptionPolicy>,
    ) -> GatewayProvider {
        use base64::Engine;
        let mut p = provider(id, model);
        p.relay.relay_mode = RelayMode::Official;
        p.relay.protocol = crate::settings::RelayProtocol::Responses;
        p.relay.base_url.clear();
        p.relay.api_key.clear();
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::json!({"iss": "https://auth.openai.com", "sub": id}).to_string(),
        );
        p.relay.auth_contents = serde_json::json!({"tokens": {
            "id_token": format!("header.{claims}.signature"),
            "access_token": format!("{id}-access"),
            "account_id": format!("{id}-workspace")
        }})
        .to_string();
        p.subscription_policy = policy;
        p
    }

    fn complete_quota_reading(
        now_ms: u64,
        used_percent: f64,
        allowed: bool,
        resets_at_ms: u64,
    ) -> crate::gateway::quota::ProviderQuota {
        crate::gateway::quota::ProviderQuota {
            windows: vec![crate::gateway::quota::QuotaWindow {
                window_minutes: Some(300),
                used_percent,
                resets_at_ms: Some(resets_at_ms),
                observed_at_ms: Some(now_ms),
            }],
            updated_at_ms: now_ms,
            windows_complete: true,
            official_allowed: Some(allowed),
            official_limit_reached: Some(!allowed),
            ..Default::default()
        }
    }

    fn unix_now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    #[test]
    fn in_order_quota_exhausted_fallback_switches_back_immediately_on_confirmed_recovery() {
        use crate::gateway::pipeline;
        use crate::gateway::quota::{forget, record_for_relay};
        use crate::gateway::store::{
            SubscriptionLimitAction, SubscriptionPolicy, SubscriptionUnknownUsage,
        };

        // 场景 A：主官方账号配置了 ApiFallback 策略，5 小时额度耗尽被 DispatchGate 拦下，回退到中转站。
        let model_a = "q3914-inorder-policy-model";
        let sub_a = make_official_quota_sub(
            "q3914-sub-a",
            model_a,
            Some(SubscriptionPolicy {
                on_limit: SubscriptionLimitAction::ApiFallback,
                unknown_usage: SubscriptionUnknownUsage::Allow,
                ..SubscriptionPolicy::default()
            }),
        );
        let relay_a = provider("q3914-relay-a", model_a);
        let mut gw_a = gateway("group/q3914-grp-a");
        gw_a.providers = vec![sub_a.clone(), relay_a.clone()];
        let mut grp_a = group(
            "q3914-grp-a",
            GroupMode::InOrder,
            vec![
                member(&format!("q3914-sub-a/{model_a}")),
                member(&format!("q3914-relay-a/{model_a}")),
            ],
        );
        grp_a.sticky = GroupSticky::Session;
        gw_a.groups.push(grp_a);

        let now = unix_now_ms();
        // 主账号 5 小时窗口已用 100%，被 DispatchGate 跳过，中转站顶替回答。
        record_for_relay(
            &sub_a.relay,
            complete_quota_reading(now, 100.0, false, now + 3_600_000),
        );
        let conv_a = "q3914-conv-a";
        let fallback_plan =
            resolve_plan(&gw_a, &ToolId::Claude, "group/q3914-grp-a", Some(conv_a)).unwrap();
        assert_eq!(fallback_plan.candidates[0].relay.id, "q3914-relay-a");
        remember_answer(&fallback_plan, &fallback_plan.candidates[0]);
        let key_a = (ToolId::Claude, "q3914-grp-a".to_string(), conv_a.to_string());
        let held_a = sticky_table().lock().unwrap().get(&key_a).cloned().unwrap();
        assert_eq!(
            held_a.3, FALLBACK_STICKY_TTL,
            "主账号因额度耗尽被 DispatchGate 跳过时，中转站应按临时顶替记录而非 24 小时固定"
        );
        assert!(held_a.4);

        // 重置时间已到，但仍是旧快照（resets_at_ms <= now）且未刷新：不得提前切回。
        record_for_relay(
            &sub_a.relay,
            complete_quota_reading(now, 100.0, false, now.saturating_sub(1_000)),
        );
        let stale_plan =
            resolve_plan(&gw_a, &ToolId::Claude, "group/q3914-grp-a", Some(conv_a)).unwrap();
        assert_eq!(
            stale_plan.candidates[0].relay.id, "q3914-relay-a",
            "额度快照已过期未刷新时不得切回"
        );

        // 额度未知（清空读数）时同样不得切回，即使策略允许 unknown_usage=Allow。
        forget("q3914-sub-a");
        let unknown_plan =
            resolve_plan(&gw_a, &ToolId::Claude, "group/q3914-grp-a", Some(conv_a)).unwrap();
        assert_eq!(
            unknown_plan.candidates[0].relay.id, "q3914-relay-a",
            "额度未知时不得提前切回"
        );

        // 权威刷新确认 5 小时额度已重置可用（仍在 10 分钟临时固定窗口内）：下一轮立即切回主账号。
        let recovered_now = unix_now_ms();
        record_for_relay(
            &sub_a.relay,
            complete_quota_reading(recovered_now, 0.0, true, recovered_now + 18_000_000),
        );
        let back_plan =
            resolve_plan(&gw_a, &ToolId::Claude, "group/q3914-grp-a", Some(conv_a)).unwrap();
        assert_eq!(
            back_plan.candidates[0].relay.id, "q3914-sub-a",
            "主账号额度重置并确认可用后，应在 10 分钟窗口内立即切回"
        );
        remember_answer(&back_plan, &back_plan.candidates[0]);
        let pinned_a = sticky_table().lock().unwrap().get(&key_a).cloned().unwrap();
        assert_eq!(pinned_a.3, SESSION_STICKY_TTL);
        assert!(!pinned_a.4);

        // 场景 B：未配置 subscription_policy 的自动组，运行时主账号返回 429 QuotaExhausted（无 resets_in_seconds），
        // 切到中转站；随后权威额度刷新确认可用，应自动解除 key_pool 遗留的 1 小时冷却并立即切回。
        let model_b = "q3914-inorder-runtime-model";
        let sub_b = make_official_quota_sub("q3914-sub-b", model_b, None);
        let relay_b = provider("q3914-relay-b", model_b);
        let mut gw_b = gateway(model_b);
        gw_b.providers = vec![sub_b.clone(), relay_b.clone()];
        let conv_b = "q3914-conv-b";

        let initial_b = resolve_plan(&gw_b, &ToolId::Claude, model_b, Some(conv_b)).unwrap();
        assert_eq!(initial_b.candidates[0].relay.id, "q3914-sub-b");
        pipeline::record_candidate_failure(
            &initial_b.candidates[0],
            &key_pool::FailureClass::QuotaExhausted { reset_after: None },
            true,
        );
        // 同一请求内回退到中转站回答。
        remember_answer(&initial_b, &initial_b.candidates[1]);

        let recovered_b = unix_now_ms();
        record_for_relay(
            &sub_b.relay,
            complete_quota_reading(recovered_b, 0.0, true, recovered_b + 18_000_000),
        );
        let back_b = resolve_plan(&gw_b, &ToolId::Claude, model_b, Some(conv_b)).unwrap();
        assert_eq!(
            back_b.candidates[0].relay.id, "q3914-sub-b",
            "运行时 429 额度耗尽回退后，权威刷新确认可用应立即切回主账号"
        );

        for id in ["q3914-sub-a", "q3914-relay-a", "q3914-sub-b", "q3914-relay-b"] {
            key_pool::reset(id);
            forget(id);
        }
    }

    #[test]
    fn in_order_non_quota_fallback_keeps_ten_minute_sticky_even_when_primary_is_healthy() {
        use crate::gateway::pipeline;
        use crate::gateway::quota::{forget, record_for_relay};

        let model = "q3914-non-quota-model";
        let sub = make_official_quota_sub("q3914-nq-sub", model, None);
        let relay = provider("q3914-nq-relay", model);
        let mut gw = gateway("group/q3914-nq");
        gw.providers = vec![sub.clone(), relay.clone()];
        let mut grp = group(
            "q3914-nq",
            GroupMode::InOrder,
            vec![
                member(&format!("q3914-nq-sub/{model}")),
                member(&format!("q3914-nq-relay/{model}")),
            ],
        );
        grp.sticky = GroupSticky::Session;
        gw.groups.push(grp);

        let now = unix_now_ms().saturating_sub(2_000);
        record_for_relay(
            &sub.relay,
            complete_quota_reading(now, 15.0, true, now + 18_000_000),
        );

        // 1) 5xx 网络/服务端错误导致顶替：10 分钟内即使主账号额度健康也必须保持固定。
        let conv_5xx = "q3914-conv-5xx";
        let first = resolve_plan(&gw, &ToolId::Claude, "group/q3914-nq", Some(conv_5xx)).unwrap();
        pipeline::record_candidate_failure(
            &first.candidates[0],
            &key_pool::FailureClass::ServerError,
            true,
        );
        remember_answer(&first, &first.candidates[1]);
        let next = resolve_plan(&gw, &ToolId::Claude, "group/q3914-nq", Some(conv_5xx)).unwrap();
        assert_eq!(
            next.candidates[0].relay.id, "q3914-nq-relay",
            "5xx 顶替必须保留 10 分钟临时固定，避免抖动"
        );

        // 2) 普通 429 限流（非额度耗尽）导致顶替：限流冷却结束后 10 分钟内仍保留临时固定。
        let conv_rl = "q3914-conv-rl";
        let first_rl = resolve_plan(&gw, &ToolId::Claude, "group/q3914-nq", Some(conv_rl)).unwrap();
        key_pool::record_failure(
            &first_rl.candidates[0].key,
            model,
            &key_pool::FailureClass::RateLimited {
                retry_after: Some(Duration::from_millis(1)),
            },
            Instant::now() - Duration::from_secs(1),
        );
        remember_answer(&first_rl, &first_rl.candidates[1]);
        let next_rl = resolve_plan(&gw, &ToolId::Claude, "group/q3914-nq", Some(conv_rl)).unwrap();
        assert_eq!(
            next_rl.candidates[0].relay.id, "q3914-nq-relay",
            "普通 429 限流顶替不应按额度耗尽提前让位"
        );

        // 3) 额度恢复探测时主账号突遇 5xx 回退中转站：顶替原因应降级为普通故障，避免每轮反复重探 5xx。
        let conv_probe = "q3914-conv-probe-5xx";
        let exhaust_at = unix_now_ms().saturating_sub(1_000);
        record_for_relay(
            &sub.relay,
            complete_quota_reading(exhaust_at, 100.0, false, exhaust_at + 3_600_000),
        );
        let p_out = resolve_plan(&gw, &ToolId::Claude, "group/q3914-nq", Some(conv_probe)).unwrap();
        remember_answer(&p_out, &p_out.candidates[1]);
        let rec = unix_now_ms();
        record_for_relay(
            &sub.relay,
            complete_quota_reading(rec, 0.0, true, rec + 18_000_000),
        );
        let p_probe =
            resolve_plan(&gw, &ToolId::Claude, "group/q3914-nq", Some(conv_probe)).unwrap();
        assert_eq!(p_probe.candidates[0].relay.id, "q3914-nq-sub");
        // 主账号本次探测遇 5xx，中转站顶替回答。
        pipeline::record_candidate_failure(
            &p_probe.candidates[0],
            &key_pool::FailureClass::ServerError,
            true,
        );
        remember_answer(&p_probe, &p_probe.candidates[1]);
        let p_after_5xx =
            resolve_plan(&gw, &ToolId::Claude, "group/q3914-nq", Some(conv_probe)).unwrap();
        assert_eq!(
            p_after_5xx.candidates[0].relay.id, "q3914-nq-relay",
            "切回探测遇 5xx 回退后应转为 10 分钟常规顶替，避免反复抖动"
        );

        for id in ["q3914-nq-sub", "q3914-nq-relay"] {
            key_pool::reset(id);
            forget(id);
        }
    }

    #[test]
    fn quota_recovery_waits_for_safe_boundary_and_does_not_switch_mid_turn_continuation() {
        use crate::gateway::quota::{forget, record_for_relay};
        use crate::gateway::store::{SubscriptionLimitAction, SubscriptionPolicy};

        let model = "q3914-boundary-model";
        let sub = make_official_quota_sub(
            "q3914-bd-sub",
            model,
            Some(SubscriptionPolicy {
                on_limit: SubscriptionLimitAction::ApiFallback,
                ..SubscriptionPolicy::default()
            }),
        );
        let relay = provider("q3914-bd-relay", model);
        let mut gw = gateway("group/q3914-bd");
        gw.providers = vec![sub.clone(), relay.clone()];
        let mut grp = group(
            "q3914-bd",
            GroupMode::InOrder,
            vec![
                member(&format!("q3914-bd-sub/{model}")),
                member(&format!("q3914-bd-relay/{model}")),
            ],
        );
        grp.sticky = GroupSticky::Session;
        gw.groups.push(grp);
        let codex_binding = gw.bindings.entry("codex".into()).or_default();
        codex_binding.enabled = true;
        codex_binding.model = "group/q3914-bd".into();

        let conv = "q3914-bd-conv";
        let now = unix_now_ms().saturating_sub(1_000);
        record_for_relay(
            &sub.relay,
            complete_quota_reading(now, 100.0, false, now + 3_600_000),
        );
        let fallback = resolve_plan(&gw, &ToolId::Codex, "group/q3914-bd", Some(conv)).unwrap();
        assert_eq!(fallback.candidates[0].relay.id, "q3914-bd-relay");
        remember_answer(&fallback, &fallback.candidates[0]);

        // 主账号额度已恢复可用。
        let recovered = unix_now_ms();
        record_for_relay(
            &sub.relay,
            complete_quota_reading(recovered, 0.0, true, recovered + 18_000_000),
        );

        // 各类一轮进行中的续接请求都不得强行换号。
        let continuations = [
            serde_json::json!({
                "model": "group/q3914-bd",
                "previous_response_id": "resp-relay-1",
                "input": [{ "role": "user", "content": "continue" }]
            }),
            serde_json::json!({
                "model": "group/q3914-bd",
                "input": [
                    { "role": "user", "content": "check files" },
                    { "type": "function_call_output", "call_id": "c1", "output": "ok" }
                ]
            }),
            serde_json::json!({
                "model": "group/q3914-bd",
                "messages": [
                    { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "ok" }] }
                ]
            }),
            serde_json::json!({
                "model": "group/q3914-bd",
                "messages": [
                    { "role": "user", "content": "run" },
                    { "role": "tool", "tool_call_id": "c1", "content": "done" }
                ]
            }),
            serde_json::json!({
                "model": "group/q3914-bd",
                "contents": [
                    { "role": "user", "parts": [{ "functionResponse": { "name": "ls", "response": { "ok": true } } }] }
                ]
            }),
        ];
        for body in &continuations {
            let plan = resolve_plan_for_request(
                &gw,
                &ToolId::Codex,
                "group/q3914-bd",
                Some(conv),
                body,
            )
            .unwrap();
            assert_eq!(
                plan.candidates[0].relay.id, "q3914-bd-relay",
                "续接请求不得在中途强行换号: {body}"
            );
            // 续接回答完成后仍要保留「额度耗尽顶替」标记，等待下一轮安全边界切回。
            remember_answer(&plan, &plan.candidates[0]);
        }

        // 历史里有旧工具输出、但本轮最后一条是新用户消息：属于安全边界，立即切回主账号。
        let new_turn = serde_json::json!({
            "model": "group/q3914-bd",
            "input": [
                { "type": "function_call_output", "call_id": "c1", "output": "old" },
                { "role": "assistant", "content": "done" },
                { "role": "user", "content": "next turn" }
            ]
        });
        let back = resolve_plan_for_request(
            &gw,
            &ToolId::Codex,
            "group/q3914-bd",
            Some(conv),
            &new_turn,
        )
        .unwrap();
        assert_eq!(
            back.candidates[0].relay.id, "q3914-bd-sub",
            "新的一轮安全边界应立即切回已恢复的主账号"
        );

        for id in ["q3914-bd-sub", "q3914-bd-relay"] {
            key_pool::reset(id);
            forget(id);
        }
    }

    #[test]
    fn sessions_recover_independently_by_fallback_reason_and_turn_boundary() {
        use crate::gateway::quota::{forget, record_for_relay};
        use crate::gateway::store::{SubscriptionLimitAction, SubscriptionPolicy};

        let model = "q3914-multi-session-model";
        let sub = make_official_quota_sub(
            "q3914-ms-sub",
            model,
            Some(SubscriptionPolicy {
                on_limit: SubscriptionLimitAction::ApiFallback,
                ..SubscriptionPolicy::default()
            }),
        );
        let relay = provider("q3914-ms-relay", model);
        let mut gw = gateway("group/q3914-ms");
        gw.providers = vec![sub.clone(), relay.clone()];
        let mut grp = group(
            "q3914-ms",
            GroupMode::InOrder,
            vec![
                member(&format!("q3914-ms-sub/{model}")),
                member(&format!("q3914-ms-relay/{model}")),
            ],
        );
        grp.sticky = GroupSticky::Session;
        gw.groups.push(grp);

        let now = unix_now_ms().saturating_sub(1_000);
        // 会话 1：主账号健康时因 5xx 切到中转站。
        record_for_relay(
            &sub.relay,
            complete_quota_reading(now, 10.0, true, now + 18_000_000),
        );
        let plan_5xx =
            resolve_plan(&gw, &ToolId::Claude, "group/q3914-ms", Some("conv-5xx")).unwrap();
        remember_answer(&plan_5xx, &plan_5xx.candidates[1]);

        // 会话 2 和会话 3：主账号额度耗尽后切到中转站。
        record_for_relay(
            &sub.relay,
            complete_quota_reading(now + 1, 100.0, false, now + 3_600_000),
        );
        for conv in ["conv-quota-ready", "conv-quota-midturn"] {
            let plan = resolve_plan(&gw, &ToolId::Claude, "group/q3914-ms", Some(conv)).unwrap();
            assert_eq!(plan.candidates[0].relay.id, "q3914-ms-relay");
            remember_answer(&plan, &plan.candidates[0]);
        }

        // 主账号额度恢复可用。
        let recovered = unix_now_ms();
        record_for_relay(
            &sub.relay,
            complete_quota_reading(recovered, 0.0, true, recovered + 18_000_000),
        );

        let user_turn = serde_json::json!({
            "model": "group/q3914-ms",
            "input": [{ "role": "user", "content": "go" }]
        });
        let tool_turn = serde_json::json!({
            "model": "group/q3914-ms",
            "input": [{ "type": "function_call_output", "call_id": "c1", "output": "ok" }]
        });

        assert_eq!(
            resolve_plan_for_request(
                &gw,
                &ToolId::Claude,
                "group/q3914-ms",
                Some("conv-quota-ready"),
                &user_turn,
            )
            .unwrap()
            .candidates[0]
                .relay
                .id,
            "q3914-ms-sub",
            "额度顶替且处于安全边界的会话应立即切回"
        );
        assert_eq!(
            resolve_plan_for_request(
                &gw,
                &ToolId::Claude,
                "group/q3914-ms",
                Some("conv-quota-midturn"),
                &tool_turn,
            )
            .unwrap()
            .candidates[0]
                .relay
                .id,
            "q3914-ms-relay",
            "处于工具续接中的另一个会话应留守中转站"
        );
        assert_eq!(
            resolve_plan_for_request(
                &gw,
                &ToolId::Claude,
                "group/q3914-ms",
                Some("conv-5xx"),
                &user_turn,
            )
            .unwrap()
            .candidates[0]
                .relay
                .id,
            "q3914-ms-relay",
            "因 5xx 顶替的会话互不影响，继续保持 10 分钟固定"
        );

        for id in ["q3914-ms-sub", "q3914-ms-relay"] {
            key_pool::reset(id);
            forget(id);
        }
    }

    #[test]
    fn persistent_sticky_preserves_quota_fallback_ttl_and_recovers_after_restart() {
        use crate::gateway::quota::{forget, record_for_relay};
        use crate::gateway::store::{
            GatewayPathTestScope, GatewayStore, SubscriptionLimitAction, SubscriptionPolicy,
        };

        let dir = tempfile::tempdir().unwrap();
        let _scope = GatewayPathTestScope::new(dir.path());
        let store = GatewayStore::default();
        let file = dir.path().join(sticky_store::FILE);

        let model = "q3914-persist-model";
        let sub = make_official_quota_sub(
            "q3914-ps-sub",
            model,
            Some(SubscriptionPolicy {
                on_limit: SubscriptionLimitAction::ApiFallback,
                ..SubscriptionPolicy::default()
            }),
        );
        let relay = provider("q3914-ps-relay", model);
        let mut gw = gateway("group/q3914-ps");
        gw.providers = vec![sub.clone(), relay.clone()];
        let mut grp = group(
            "q3914-ps",
            GroupMode::InOrder,
            vec![
                member(&format!("q3914-ps-sub/{model}")),
                member(&format!("q3914-ps-relay/{model}")),
            ],
        );
        grp.sticky = GroupSticky::SessionPersistent;
        gw.groups.push(grp);
        store.save(&gw).unwrap();

        let now = unix_now_ms().saturating_sub(1_000);
        record_for_relay(
            &sub.relay,
            complete_quota_reading(now, 100.0, false, now + 3_600_000),
        );
        let session = "q3914-ps-session";
        let fallback = resolve_plan(&gw, &ToolId::Claude, "group/q3914-ps", Some(session)).unwrap();
        assert_eq!(fallback.candidates[0].relay.id, "q3914-ps-relay");
        remember_answer(&fallback, &fallback.candidates[0]);

        let db = rusqlite::Connection::open(&file).unwrap();
        let (updated, expires): (u64, u64) = db
            .query_row("SELECT updated,expires FROM bindings", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(
            expires - updated,
            FALLBACK_STICKY_TTL.as_millis() as u64,
            "持久会话绑定中，主账号因额度耗尽被 DispatchGate 跳过时不得写成 24 小时固定"
        );
        drop(db);

        // 模拟重启重新加载配置：主账号仍耗尽时继续使用中转站。
        let reloaded = store.load().unwrap();
        let still_out =
            resolve_plan(&reloaded, &ToolId::Claude, "group/q3914-ps", Some(session)).unwrap();
        assert_eq!(still_out.candidates[0].relay.id, "q3914-ps-relay");

        // 重启后额度刷新确认主账号恢复可用：仍在 10 分钟窗口内也应立即切回。
        let recovered = unix_now_ms();
        record_for_relay(
            &sub.relay,
            complete_quota_reading(recovered, 0.0, true, recovered + 18_000_000),
        );
        let back =
            resolve_plan(&reloaded, &ToolId::Claude, "group/q3914-ps", Some(session)).unwrap();
        assert_eq!(
            back.candidates[0].relay.id, "q3914-ps-sub",
            "重启恢复持久绑定后，主账号额度恢复确认可用时应立即切回"
        );

        for id in ["q3914-ps-sub", "q3914-ps-relay"] {
            key_pool::reset(id);
            forget(id);
        }
    }

    #[test]
    fn usage_mode_and_reset_priority_fallback_switch_back_on_confirmed_quota_recovery() {
        use crate::gateway::quota::{forget, record_for_relay};
        use crate::gateway::store::{SubscriptionLimitAction, SubscriptionPolicy};

        // 1) 额度优先（GroupMode::Usage）：主账号耗尽回退中转站，恢复确认可用后立即切回。
        let model_u = "q3914-usage-model";
        let sub_u = make_official_quota_sub(
            "q3914-u-sub",
            model_u,
            Some(SubscriptionPolicy {
                on_limit: SubscriptionLimitAction::ApiFallback,
                ..SubscriptionPolicy::default()
            }),
        );
        let relay_u = provider("q3914-u-relay", model_u);
        let mut gw_u = gateway("group/q3914-u");
        gw_u.providers = vec![sub_u.clone(), relay_u.clone()];
        let mut grp_u = group(
            "q3914-u",
            GroupMode::Usage,
            vec![
                member(&format!("q3914-u-sub/{model_u}")),
                member(&format!("q3914-u-relay/{model_u}")),
            ],
        );
        grp_u.sticky = GroupSticky::Session;
        gw_u.groups.push(grp_u);

        let now = unix_now_ms().saturating_sub(1_000);
        let conv_u = "q3914-u-conv";
        record_for_relay(
            &sub_u.relay,
            complete_quota_reading(now, 20.0, true, now + 18_000_000),
        );
        let p0 = resolve_plan(&gw_u, &ToolId::Claude, "group/q3914-u", Some(conv_u)).unwrap();
        assert_eq!(p0.candidates[0].relay.id, "q3914-u-sub");
        remember_answer(&p0, &p0.candidates[0]);

        record_for_relay(
            &sub_u.relay,
            complete_quota_reading(now + 1, 100.0, false, now + 3_600_000),
        );
        let p1 = resolve_plan(&gw_u, &ToolId::Claude, "group/q3914-u", Some(conv_u)).unwrap();
        assert_eq!(p1.candidates[0].relay.id, "q3914-u-relay");
        remember_answer(&p1, &p1.candidates[0]);

        // 过期的旧快照（resets_at <= now）不切回。
        record_for_relay(
            &sub_u.relay,
            complete_quota_reading(now + 2, 100.0, false, now.saturating_sub(1_000)),
        );
        let p_stale = resolve_plan(&gw_u, &ToolId::Claude, "group/q3914-u", Some(conv_u)).unwrap();
        assert_eq!(p_stale.candidates[0].relay.id, "q3914-u-relay");

        let recovered_u = unix_now_ms();
        record_for_relay(
            &sub_u.relay,
            complete_quota_reading(recovered_u, 0.0, true, recovered_u + 18_000_000),
        );
        let p2 = resolve_plan(&gw_u, &ToolId::Claude, "group/q3914-u", Some(conv_u)).unwrap();
        assert_eq!(
            p2.candidates[0].relay.id, "q3914-u-sub",
            "额度优先模式下主账号额度恢复确认可用后应立即切回"
        );

        // 2) 开启 subscription_reset_priority 且有 2 个官方订阅 + 1 个中转站：
        // 两个官方订阅同时耗尽回退中转站后，恢复可用时不能被粘在中转站 24 小时。
        let model_r = "q3914-reset-prio-model";
        let policy = Some(SubscriptionPolicy {
            on_limit: SubscriptionLimitAction::ApiFallback,
            ..SubscriptionPolicy::default()
        });
        let sub_r1 = make_official_quota_sub("q3914-r-sub1", model_r, policy.clone());
        let sub_r2 = make_official_quota_sub("q3914-r-sub2", model_r, policy);
        let relay_r = provider("q3914-r-relay", model_r);
        let gw_r = reset_gateway(model_r, vec![sub_r1.clone(), sub_r2.clone(), relay_r.clone()]);
        let conv_r = "q3914-r-conv";
        record_for_relay(
            &sub_r1.relay,
            complete_quota_reading(now, 100.0, false, now + 3_600_000),
        );
        record_for_relay(
            &sub_r2.relay,
            complete_quota_reading(now, 100.0, false, now + 7_200_000),
        );
        let r1 = resolve_plan(&gw_r, &ToolId::Codex, model_r, Some(conv_r)).unwrap();
        assert_eq!(r1.candidates[0].relay.id, "q3914-r-relay");
        remember_answer(&r1, &r1.candidates[0]);

        let recovered_r = unix_now_ms();
        record_for_relay(
            &sub_r1.relay,
            complete_quota_reading(recovered_r, 0.0, true, recovered_r + 18_000_000),
        );
        record_for_relay(
            &sub_r2.relay,
            complete_quota_reading(recovered_r, 0.0, true, recovered_r + 10_000_000),
        );
        let r2 = resolve_plan(&gw_r, &ToolId::Codex, model_r, Some(conv_r)).unwrap();
        assert_eq!(
            r2.candidates[0].relay.id, "q3914-r-sub2",
            "开启重置优先时，官方订阅恢复后应立即从顶替中转站切回官方订阅"
        );

        for id in [
            "q3914-u-sub",
            "q3914-u-relay",
            "q3914-r-sub1",
            "q3914-r-sub2",
            "q3914-r-relay",
        ] {
            key_pool::reset(id);
            forget(id);
        }
    }
}
