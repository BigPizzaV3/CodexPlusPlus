//! 网关模式的开启 / 关闭，以及网关自己的共享供应商、路由组的增删改。
//!
//! - Claude Code：在 `claude-providers.json` 里放一个托管供应商（[`GATEWAY_PROVIDER_ID`]），
//!   用现有的「关键字段」切换逻辑写进 `~/.claude/settings.json`，用户的 hooks 等键不动；
//!   关闭时切回开启前的供应商。
//! - Grok：合成一个指向网关的 Responses 供应商写进 `~/.grok/config.toml`；
//!   关闭时重新应用 Grok 页里当前选中的供应商。
//! - Codex：在直连模式的供应商列表里放一个托管供应商（[`CODEX_GATEWAY_RELAY_ID`]），
//!   用直连模式自己的切换流程写进 `~/.codex`（回填、冲突检测、模型目录都照旧）；
//!   关闭时切回开启前的供应商并删掉托管供应商。直连模式里切到别的供应商等于断开网关。
//! - 共享供应商与路由组只存在 `gateway.json`；从直连模式导入是复制，之后互不影响。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::gateway::agents;
use crate::gateway::drift::{self, Drift};
use crate::gateway::restore::{self as stash, ChangedKey, FileStash, KeyPath};
use crate::gateway::route::{self, binding_default_model};
use crate::gateway::store::{
    AgentBinding, AutoGroupSettings, DefaultModelSelection, GROUP_MODEL_PREFIX, GatewayGroup,
    GatewayProvider, GatewaySettings, GatewayStore, GroupMember, GroupMode, GroupSticky, MemoryTarget, ProviderPrice,
    ProviderAutoCompact, ProviderMaxOutputTokens, ProviderPriceArchive, group_owner, new_client_token,
};
use crate::settings::{
    BackendSettings, RelayApiKey, RelayMode, RelayProfile, RelayProtocol, SettingsStore,
};
use crate::tools::ToolId;
use crate::tools::claude::{self, ClaudeContext, ClaudeProvider, GATEWAY_PROVIDER_ID};

/// 开启/关闭时用到的全部路径，命令层用 [`ApplyContext::default_paths`]，测试指向临时目录。
#[derive(Debug, Clone)]
pub struct ApplyContext {
    pub gateway: GatewayStore,
    pub claude: ClaudeContext,
    pub grok_home: PathBuf,
    /// Codex 的配置目录与直连模式的设置（Codex 接入网关走直连模式的切换流程）。
    pub codex_home: PathBuf,
    pub settings: SettingsStore,
    pub backup_root: PathBuf,
    pub port: u16,
    /// 通用 Agent（[`crate::gateway::agents`]）找配置文件用的用户目录与环境变量。
    pub agent_env: crate::gateway::agents::AgentEnv,
}

/// Codex 直连模式供应商列表里托管的网关供应商 id。
pub const CODEX_GATEWAY_RELAY_ID: &str = "codex-plus-gateway";

// Agent 配置与 gateway.json 需要作为一组顺序更新；gateway.json 自身的锁不能跨配置写入持有。
pub(super) static AGENT_CONFIG_LOCK: Mutex<()> = Mutex::new(());

/// Codex 当前在用网关托管的供应商：本地代理收到的 Codex 请求只是转给网关的一跳。
pub fn codex_hops_through_gateway() -> bool {
    SettingsStore::default()
        .load()
        .is_ok_and(|settings| settings.active_relay_id == CODEX_GATEWAY_RELAY_ID)
}

impl ApplyContext {
    pub fn default_paths(port: u16) -> Self {
        Self {
            gateway: GatewayStore::default(),
            claude: ClaudeContext::default_paths(),
            grok_home: crate::grok_config::default_grok_home_dir(),
            codex_home: crate::relay_config::default_codex_home_dir(),
            settings: SettingsStore::default(),
            backup_root: crate::paths::default_app_state_dir().join("backups"),
            port,
            agent_env: crate::gateway::agents::AgentEnv::current(),
        }
    }
}

/// Agent 访问网关的根地址（不含 `/v1`）。
pub fn gateway_base_url(port: u16, agent: &ToolId) -> String {
    gateway_base_url_on(crate::wsl_network::LOOPBACK_HOST, port, agent)
}

/// 指定主机的网关根地址：Codex 在 WSL 里运行时主机是 WSL 虚拟网卡地址（#2773）。
pub fn gateway_base_url_on(host: &str, port: u16, agent: &ToolId) -> String {
    format!("http://{host}:{port}/gw/{}", agent.as_str())
}

/// 开启前检查：池里有这个 Agent 能用的供应商，默认模型能路由。
fn ensure_routable(gateway: &GatewaySettings, binding: &AgentBinding) -> anyhow::Result<()> {
    if route::binding_pool_relays(gateway, binding).is_empty() {
        bail!("共享供应商是空的或都已关闭：先在「供应商」里添加供应商");
    }
    let model = binding_default_model(gateway, binding);
    if model.is_empty() {
        bail!("没有可用的默认模型：请给池里的供应商配置模型");
    }
    if !route::model_is_routable(gateway, binding, &model) {
        bail!("共享供应商里没有供应商提供模型 {model}");
    }
    Ok(())
}

/// 判断上游是否指向 Anthropic 官方原生直通端点（`https://api.anthropic.com`）。
fn is_official_anthropic_native_upstream(relay: &RelayProfile) -> bool {
    if relay.protocol != RelayProtocol::AnthropicMessages {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(relay.base_url.trim()) else {
        return false;
    };
    url.scheme().eq_ignore_ascii_case("https")
        && url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("api.anthropic.com"))
}

/// 判断 Claude 当前绑定的实际目标模型集合（默认模型 + opus / sonnet / haiku / subagent）
/// 是否需要禁用 auto mode 服务端分类器检查（#3467）：
/// 仅当实际命中的全部候选供应商均为 `AnthropicMessages` 且指向官方原生直通端点
/// `api.anthropic.com` 时，认为支持官方 `safeguards` 服务端分类器；否则注入
/// `CLAUDE_CODE_AUTO_MODE_SERVER=0`，避免非官方或协议转换路径反复弹出兼容提示。
fn claude_binding_needs_auto_mode_server_disabled(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    target_models: &[&str],
) -> bool {
    let mut checked_any = false;
    for model in target_models {
        let model = model.trim();
        if model.is_empty() {
            continue;
        }
        checked_any = true;
        let candidates = route::preview_binding_model_relays(gateway, binding, model);
        if candidates.is_empty()
            || candidates
                .iter()
                .any(|relay| !is_official_anthropic_native_upstream(relay))
        {
            return true;
        }
    }
    !checked_any
}

/// 写给 Claude Code 的托管供应商。
pub fn claude_gateway_provider(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    port: u16,
) -> ClaudeProvider {
    let default_model = binding_default_model(gateway, binding);
    let role = |value: &str| {
        let (slug, _) = crate::model_suffix::parse_model_suffix(value.trim());
        if slug.trim().is_empty() || route::is_disabled_group_model(gateway, &slug) {
            default_model.clone()
        } else {
            slug.trim().to_string()
        }
    };
    let mut env = Map::new();
    env.insert(
        "ANTHROPIC_BASE_URL".to_string(),
        json!(gateway_base_url(port, &ToolId::Claude)),
    );
    env.insert("ANTHROPIC_AUTH_TOKEN".to_string(), json!(binding.token));
    env.insert("ANTHROPIC_MODEL".to_string(), json!(default_model));
    let opus = role(&binding.claude_roles.opus);
    let sonnet = role(&binding.claude_roles.sonnet);
    let haiku = role(&binding.claude_roles.haiku);
    let subagent = (!binding.claude_roles.subagent.trim().is_empty())
        .then(|| role(&binding.claude_roles.subagent));
    env.insert("ANTHROPIC_DEFAULT_OPUS_MODEL".to_string(), json!(opus));
    env.insert("ANTHROPIC_DEFAULT_FABLE_MODEL".to_string(), json!(opus));
    env.insert("ANTHROPIC_DEFAULT_SONNET_MODEL".to_string(), json!(sonnet));
    env.insert("ANTHROPIC_DEFAULT_HAIKU_MODEL".to_string(), json!(haiku));
    if let Some(subagent_model) = subagent.as_deref() {
        env.insert(
            "CLAUDE_CODE_SUBAGENT_MODEL".to_string(),
            json!(subagent_model),
        );
    }
    // Claude Code 只有一个窗口设置：按默认模型的窗口（共享供应商里写的），没写用 Agent 的默认窗口。
    let window = route::model_entry_window(gateway, binding, &default_model)
        .or(binding.context_window)
        .or_else(|| {
            let (model, window) = crate::model_suffix::parse_model_suffix(binding.model.trim());
            window.filter(|_| model.eq_ignore_ascii_case(&default_model))
        });
    if let Some(window) = window {
        env.insert(
            "CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_string(),
            json!(window.to_string()),
        );
    }
    if binding.claude_enable_effort {
        env.insert("CLAUDE_CODE_ALWAYS_ENABLE_EFFORT".to_string(), json!("1"));
    }
    let mut target_models: Vec<&str> = vec![&default_model, &opus, &sonnet, &haiku];
    if let Some(subagent_model) = subagent.as_deref() {
        target_models.push(subagent_model);
    }
    let picker_models = if binding.claude_model_picker {
        route::binding_exposed_models(gateway, binding)
    } else {
        Vec::new()
    };
    // 选到池中第三方模型时也不能假设它实现了 Anthropic 服务端检查。
    target_models.extend(picker_models.iter().map(String::as_str));
    let local_review = !binding.claude_auto_mode_model.trim().is_empty();
    if local_review {
        // 使用客户端自己的分类器请求。旧进程仍持有别名时，即使已清空配置也不得回退到主模型。
        env.insert("CLAUDE_CODE_AUTO_MODE_MODEL".into(), json!(route::CLAUDE_REVIEW_MODEL));
    }
    if local_review || claude_binding_needs_auto_mode_server_disabled(gateway, binding, &target_models) {
        env.insert("CLAUDE_CODE_AUTO_MODE_SERVER".to_string(), json!("0"));
    }
    let mut settings_config = json!({ "env": env });
    if !picker_models.is_empty() {
        let options = picker_models.iter().map(|model| {
            // 与 /v1/models 使用同一份 ID，别名与组名只供展示，不替代路由键。
            let name = route::model_display_name(gateway, model);
            let label = if name != model {
                name.to_owned()
            } else {
                route::model_entry_display_name(gateway, binding, model)
                    .unwrap_or_else(|| model.clone())
            };
            json!({ "model": model, "label": label })
        }).collect::<Vec<_>>();
        settings_config["modelPicker"] = json!({
            "replaceBuiltInOptions": false,
            "options": options,
        });
    }
    ClaudeProvider {
        id: GATEWAY_PROVIDER_ID.to_string(),
        name: "Codex++ 本地服务".to_string(),
        website_url: String::new(),
        notes: "由 Codex++ 本地服务模式管理，请在本地服务模式里修改或关闭。".to_string(),
        settings_config,
        created_at: 0,
        ccs_source_id: String::new(),
    }
}

/// 写给 Grok 的合成供应商：Responses 协议，地址是网关，Key 是网关 token。
pub fn grok_gateway_profile(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    port: u16,
) -> RelayProfile {
    agent_gateway_profile(
        gateway,
        binding,
        crate::wsl_network::LOOPBACK_HOST,
        port,
        &ToolId::Grok,
    )
}

/// Responses 类 Agent（Grok、Codex）的合成供应商：地址是该 Agent 的网关入口，模型列表是整个池。
fn agent_gateway_profile(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    host: &str,
    port: u16,
    agent: &ToolId,
) -> RelayProfile {
    let model_list = agent_gateway_model_list(gateway, binding, agent);
    let base = format!("{}/v1", gateway_base_url_on(host, port, agent));
    RelayProfile {
        id: "codex-plus-gateway".to_string(),
        name: "Codex++ 本地服务".to_string(),
        protocol: RelayProtocol::Responses,
        relay_mode: RelayMode::PureApi,
        base_url: base.clone(),
        upstream_base_url: base,
        api_key: binding.token.clone(),
        model_list,
        ..RelayProfile::default()
    }
}

fn agent_gateway_model_list(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    agent: &ToolId,
) -> String {
    // 池里所有能用的模型和模型组都进 Agent 的模型列表；Codex 按供应商分组显示，多家都有的模型每家各列一份。
    let models = if *agent == ToolId::Codex {
        let mut models = route::codex_binding_models(gateway, binding);
        // 固定默认模型的裸名别名（#3179）：只进 Codex 目录（元数据里标成隐藏），spawn_agent 指定裸名才认得。
        if let Some(alias) = route::codex_pinned_default_alias(gateway, binding)
            && !models.iter().any(|model| model.eq_ignore_ascii_case(&alias))
        {
            models.push(alias);
        }
        // 全局聚合记忆提取 / 整合托管模型（#3718）：标成隐藏条目写进目录，沿用目标模型窗口与能力。
        for (configured, slug) in [
            (
                &binding.memory_extract_model,
                crate::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL,
            ),
            (
                &binding.memory_consolidation_model,
                crate::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL,
            ),
        ] {
            if !configured.trim().is_empty()
                && !models.iter().any(|model| model.eq_ignore_ascii_case(slug))
            {
                models.push(slug.to_string());
            }
        }
        models
    } else {
        route::binding_exposed_models(gateway, binding)
    };
    models
        .iter()
        .filter(|model| !model.is_empty())
        // 窗口依次取共享供应商、绑定声明的后缀、Agent 默认窗口；都没有时，只发给官方账号的
        // Codex 模型用本机官方缓存的窗口（#3161：内置兼容资料是给中转的，会把 500000 压成 272000）；
        // 再没有就不带，交给 Agent 自带的模型资料。
        .map(|model| {
            let (lookup_model, target_suffix_window) = route::codex_memory_target_model(binding, model)
                .filter(|target| !target.is_empty())
                .map(crate::model_suffix::parse_model_suffix)
                .unwrap_or_else(|| (model.clone(), None));
            let declared_window = target_suffix_window.or_else(|| {
                std::iter::once(&binding.model)
                    .chain([
                        &binding.claude_roles.opus,
                        &binding.claude_roles.sonnet,
                        &binding.claude_roles.haiku,
                        &binding.claude_roles.subagent,
                    ])
                    .chain(binding.extra_models.iter())
                    .find_map(|raw| {
                        let (slug, window) = crate::model_suffix::parse_model_suffix(raw);
                        window.filter(|_| slug.eq_ignore_ascii_case(&lookup_model))
                    })
            });
            match route::model_entry_window(gateway, binding, model)
                .or(declared_window)
                .or(binding.context_window)
                .or_else(|| {
                    (*agent == ToolId::Codex)
                        .then(|| route::official_native_window(gateway, binding, model))
                        .flatten()
                })
            {
                Some(window) => format!("{model}[{window}]"),
                None => model.clone(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 写 Agent 配置。Claude 首次切换时若把 live 配置存成了「切换前的配置」，返回它的 id。
fn write_agent_config(
    ctx: &ApplyContext,
    agent: &ToolId,
    binding: &mut AgentBinding,
    reapply: bool,
) -> anyhow::Result<(Option<String>, bool)> {
    // 拓展声明的供应商也写进 Agent 的模型资料（只读，不落盘）。
    // 路由组按 Agent 各自一份（#2972）：模型列表、模型目录只列这个 Agent 的路由组。
    let gateway = ctx
        .gateway
        .load()?
        .with_extension_providers()
        .into_agent_scope(agent);
    let default_model = binding_default_model(&gateway, binding);
    let (selected_model, _) = crate::model_suffix::parse_model_suffix(binding.model.trim());
    // 固定的原生 ID 失效时仍需刷新其余模型和带前缀入口。默认 ID 继续由请求路由严格校验。
    if binding.native_model_default(&default_model).is_none() {
        route::check_selected_default(
            &gateway,
            binding,
            if default_model.is_empty() { &selected_model } else { &default_model },
        )?;
    }
    if route::is_disabled_group_model(&gateway, &binding.model)
        && default_model.is_empty()
    {
        bail!("默认模型组已停用，且没有其他可用模型");
    }
    match agent {
        ToolId::Claude => {
            // 还没指向网关：先把 settings.json 原样存一份，断开时据此还原（见 [`restore_claude`]）。
            let live_path = ctx.claude.claude_home.join("settings.json");
            let fresh = claude::current_provider_id(&ctx.claude)? != GATEWAY_PROVIDER_ID;
            let live_before = stash::read_optional(&live_path)?;
            let mut file_stash = begin_stash(&claude_stash_path(ctx), fresh, &live_before)?;
            claude::save_provider(
                &ctx.claude,
                claude_gateway_provider(&gateway, binding, ctx.port),
            )?;
            let before = claude::load(&ctx.claude)?
                .providers
                .into_iter()
                .map(|provider| provider.id)
                .collect::<Vec<_>>();
            let payload = claude::switch_provider(&ctx.claude, GATEWAY_PROVIDER_ID)?;
            let snapshot = payload
                .providers
                .iter()
                .find(|provider| !before.contains(&provider.id))
                .map(|provider| provider.id.clone());
            if let Some(file_stash) = &mut file_stash {
                let live_after = stash::read_optional(&live_path)?;
                file_stash.record_write(
                    &stash::json_value(live_before.as_deref())?,
                    &stash::json_value(live_after.as_deref())?,
                );
                stash::save_stash(&claude_stash_path(ctx), file_stash)?;
            }
            return Ok((snapshot, false));
        }
        ToolId::Grok => {
            // 同上：Grok 的 config.toml 接入前原样存一份。
            let live_path = ctx.grok_home.join("config.toml");
            let live_before = stash::read_optional(&live_path)?;
            let fresh = !live_before.as_deref().is_some_and(grok_points_at_gateway);
            let mut file_stash = begin_stash(&grok_stash_path(ctx), fresh, &live_before)?;
            let profile = grok_gateway_profile(&gateway, binding, ctx.port);
            crate::tools::grok::apply_profile_to_grok_at(
                &ctx.grok_home,
                &profile,
                &ctx.backup_root,
            )?;
            if let Some(file_stash) = &mut file_stash {
                let live_after = stash::read_optional(&live_path)?;
                file_stash.record_write(
                    &stash::toml_value(live_before.as_deref())?,
                    &stash::toml_value(live_after.as_deref())?,
                );
                stash::save_stash(&grok_stash_path(ctx), file_stash)?;
            }
        }
        ToolId::Codex => {
            let changed = write_codex(ctx, &gateway, binding, reapply)?;
            let models = route::codex_binding_models(&gateway, binding)
                .into_iter()
                .filter(|model| route::codex_model_available(&gateway, binding, model))
                .map(|model| model.to_ascii_lowercase())
                .collect::<Vec<_>>();
            binding.known_models.extend(models);
            return Ok((None, changed));
        }
        other => match agents::spec(other.as_str()) {
            Some(spec) => agents::connect::write(ctx, spec, &gateway, binding)?,
            None => bail!("{} 不支持本地服务模式", other.as_str()),
        },
    }
    Ok((None, false))
}

/// 开始改写一个 Agent 的配置文件前准备存档：
/// - `fresh`（还没指向网关）：新建存档，记下接入前的原文；先落盘再改配置，存不下就不改；
/// - 已经指向网关：沿用已有的存档（之后把这次改到的键追加进去）；没有存档（旧版接入的）就不记。
fn begin_stash(
    path: &std::path::Path,
    fresh: bool,
    live_before: &Option<String>,
) -> anyhow::Result<Option<FileStash>> {
    if fresh {
        let file_stash = FileStash::new(live_before.clone());
        stash::save_stash(path, &file_stash)?;
        return Ok(Some(file_stash));
    }
    Ok(stash::load_stash(path))
}

pub(crate) fn claude_stash_path(ctx: &ApplyContext) -> PathBuf {
    ctx.backup_root.join("claude-before-gateway.json")
}

fn grok_stash_path(ctx: &ApplyContext) -> PathBuf {
    ctx.backup_root.join("grok-before-gateway.json")
}

/// Grok 的配置还指向网关（与 [`crate::gateway::drift`] 的判断一致）。
fn grok_points_at_gateway(text: &str) -> bool {
    text.contains("/gw/grok")
}

/// Codex 的托管网关供应商：与直连模式里手加的 Responses 供应商一样存储（配置快照里带地址和 token）。
///
/// `signed_in`：Codex 用 ChatGPT 账号登录着。这时供应商带 openai 会话身份（与直连模式的
/// 「官方会话身份」一样）：Codex 保留内置的 OpenAI 供应商与登录，会话、额度、远程控制照旧，
/// 请求经本地代理（`openai_base_url`）转给网关。没登录或用 API Key 时是普通的自定义供应商。
pub fn codex_gateway_profile(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    port: u16,
    signed_in: bool,
) -> anyhow::Result<RelayProfile> {
    codex_gateway_profile_on(gateway, binding, port, None, signed_in)
}

/// 同 [`codex_gateway_profile`]，`wsl_host` 是 Codex 在 WSL 里运行时网关额外监听的 WSL 网卡地址：
/// 地址写成它，且不带官方会话身份（官方身份那一跳经本地代理，没有网关 token，WSL 监听不放行）。
pub fn codex_gateway_profile_on(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    port: u16,
    wsl_host: Option<std::net::Ipv4Addr>,
    signed_in: bool,
) -> anyhow::Result<RelayProfile> {
    let signed_in = crate::wsl_network::codex_gateway_uses_official_identity(signed_in, wsl_host);
    let host = crate::wsl_network::codex_gateway_host(wsl_host);
    let catalog = codex_gateway_model_catalog_for_identity(gateway, binding, signed_in);
    let base_url = format!("{}/v1", gateway_base_url_on(&host, port, &ToolId::Codex));
    let mut profile = crate::provider_import::pool_relay_profile(
        "Codex++ 本地服务",
        &base_url,
        &binding.token,
        RelayProtocol::Responses,
        &route::codex_transport_model(&binding_default_model(gateway, binding)),
        &catalog.model_list,
        &[],
    )?;
    profile.id = CODEX_GATEWAY_RELAY_ID.to_string();
    profile.relay_mode = RelayMode::PureApi;
    profile.model_metadata = catalog.model_metadata;
    // 共享供应商里设了压缩阈值的模型（#3100）：与直连模式同一份 `model_auto_compact`，
    // 生成目录时写 `auto_compact_token_limit = 窗口 × 百分比`；没设的模型照旧留空。
    profile.model_auto_compact = catalog.model_auto_compact;
    if signed_in {
        profile.config_contents = with_openai_session_identity(&profile.config_contents)?;
    }
    crate::relay_config::normalize_relay_profile_for_storage(&mut profile)?;
    if !signed_in {
        // 归一化会把导入时的旧版供应商表换成 `custom`，声明要在它之后写上。
        profile.config_contents = with_local_api_identity(
            &profile.config_contents,
            crate::gateway::images::targets(gateway, &ToolId::Codex, None).is_ok(),
        )?;
    }
    profile.config_contents = with_gateway_memory_models(&profile.config_contents, binding)?;
    Ok(profile)
}

/// 仅包含展示目录，不携带网关地址、凭据或实例的默认模型。
/// model_list 保留窗口后缀；写入供应商前应清除旧窗口映射并执行标准归一化。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexGatewayModelCatalog {
    pub model_list: String,
    pub model_metadata: String,
    /// 按模型的自动压缩百分比（`{"模型":"85%"}`，格式同直连模式的 `model_auto_compact`）；
    /// 一个都没设时为空串（#3100）。
    pub model_auto_compact: String,
}

pub fn codex_gateway_model_catalog(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
) -> CodexGatewayModelCatalog {
    codex_gateway_model_catalog_for_identity(gateway, binding, false)
}

fn codex_gateway_model_catalog_for_identity(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    signed_in: bool,
) -> CodexGatewayModelCatalog {
    let logical_model_list = agent_gateway_model_list(gateway, binding, &ToolId::Codex);
    let use_review_route = !signed_in && !binding.auto_review_model.trim().is_empty();
    let model_metadata =
        codex_model_metadata(gateway, binding, &logical_model_list, use_review_route);
    let (model_list, model_auto_compact) =
        codex_transport_model_limits(gateway, binding, &logical_model_list);
    CodexGatewayModelCatalog {
        model_list,
        model_metadata,
        model_auto_compact,
    }
}

/// 先按逻辑名解析成员，再用同一个传输名写窗口和压缩阈值（含中文供应商别名）。
/// 档位只影响生成的目录，不改供应商原有的按模型配置。
fn codex_transport_model_limits(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    logical_model_list: &str,
) -> (String, String) {
    let preset = match binding.extra.get("officialContextPreset").and_then(Value::as_u64) {
        Some(240_000) => Some((272_000, "88.235294%")),
        Some(500_000) => Some((500_000, "90%")),
        Some(1_100_000) => Some((1_100_000, "90%")),
        _ => None,
    };
    let mut models = Vec::new();
    let mut limits = BTreeMap::new();
    for line in logical_model_list.lines() {
        let (model, window) = crate::model_suffix::parse_model_suffix(line);
        if model.is_empty() {
            continue;
        }
        let transport = route::codex_transport_model(&model);
        let selected = preset.filter(|_| {
            !model.starts_with("group/")
                && model.rsplit('/').next().is_some_and(|name| name.starts_with("gpt-"))
                && route::model_entry_members(gateway, binding, &model)
                    .iter()
                    .any(|(relay, _)| crate::official_login::is_official_login_profile(relay)
                        || crate::gateway::accounts::relay_account_kind(relay).as_deref() == Some("chatgpt"))
        });
        let window = if let Some((window, percent)) = selected {
            limits.insert(transport.clone(), percent.to_owned());
            Some(window)
        } else {
            if !limits.contains_key(&transport)
                && let Some(percent) = route::model_entry_auto_compact(gateway, binding, &model)
            {
                let token = format!("{}%", (percent * 100.0).round() / 100.0);
                if crate::model_suffix::parse_compact_percent(&token).is_some() {
                    limits.insert(transport.clone(), token);
                }
            }
            window
        };
        models.push(match window {
            Some(window) => format!("{transport}[{window}]"),
            None => transport,
        });
    }
    let compact = if limits.is_empty() {
        String::new()
    } else {
        serde_json::to_string(&limits).unwrap_or_default()
    };
    (models.join("\n"), compact)
}

/// 没登录 ChatGPT 时的托管供应商：显式写 `requires_openai_auth = false`，与直连模式手加的
/// 纯 API 供应商一致。Codex 这时没有账号身份，原生 Fast 只认这个明确声明的本机 API 配置
/// （见 [`crate::native_fast`]），缺这一行时 Fast 按钮整个不显示（#2746）。
fn with_local_api_identity(contents: &str, image_generation: bool) -> anyhow::Result<String> {
    let mut doc = contents
        .parse::<toml_edit::DocumentMut>()
        .context("托管供应商配置不是合法 TOML")?;
    let provider = doc
        .get("model_provider")
        .and_then(toml_edit::Item::as_str)
        .unwrap_or_default()
        .to_string();
    let table = doc
        .get_mut("model_providers")
        .and_then(toml_edit::Item::as_table_mut)
        .and_then(|providers| providers.get_mut(&provider))
        .and_then(toml_edit::Item::as_table_mut)
        .context("托管供应商配置里没有传输供应商")?;
    table["requires_openai_auth"] = toml_edit::value(false);
    if image_generation {
        // 网关已经代理图片接口，不启用会把地址改到本地 helper 的直连生图开关。
        let mut headers = toml_edit::InlineTable::new();
        headers.insert(
            crate::relay_config::PURE_API_IMAGE_GENERATION_HEADER,
            "codex-plus-gateway-image-generation".into(),
        );
        table["http_headers"] = toml_edit::value(headers);
    }
    Ok(doc.to_string())
}

/// 在 Codex 托管供应商配置里写入全局聚合记忆模型的 `[memories]` 托管 slug（#3718）。
/// 仅对已单独配置的阶段写入 `cpx-memory/extract` / `cpx-memory/consolidation`，未配置的阶段不写，
/// 由 `relay_config` 保留用户手写配置并仅清理失效的托管 slug。
fn with_gateway_memory_models(contents: &str, binding: &AgentBinding) -> anyhow::Result<String> {
    let manage_extract = !binding.memory_extract_model.trim().is_empty();
    let manage_consolidation = !binding.memory_consolidation_model.trim().is_empty();
    if !manage_extract && !manage_consolidation {
        return Ok(contents.to_string());
    }
    let mut doc = contents
        .parse::<toml_edit::DocumentMut>()
        .context("托管供应商配置不是合法 TOML")?;
    if doc.get("memories").and_then(toml_edit::Item::as_table_like).is_none() {
        doc["memories"] = toml_edit::table();
    }
    if let Some(memories) = doc
        .get_mut("memories")
        .and_then(toml_edit::Item::as_table_like_mut)
    {
        if manage_extract {
            memories.insert(
                "extract_model",
                toml_edit::value(crate::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL),
            );
        }
        if manage_consolidation {
            memories.insert(
                "consolidation_model",
                toml_edit::value(crate::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL),
            );
        }
    }
    Ok(doc.to_string())
}

/// 「模型名后带供应商」关掉时用的看不见的标记：各家那份追加 N 个零宽空格（N 是这家在池里的位置），
/// 自动那份追加一个零宽非连接符。看起来和模型名一样，分组脚本按原文比对时又互不相同。
const PROVIDER_MARK: &str = "\u{200B}";
const AUTO_MARK: &str = "\u{200C}";

/// Codex 模型选择器的注入层能从显示名尾部 `（…）` 认出的供应商名最长多少字（见 71-model-picker-groups.js）。
const CODEX_GROUP_SUFFIX_MAX: usize = 24;

/// 多家都有的模型的「自动切换」入口在 Codex 模型选择器里的分组身份。
const CODEX_AUTO_GROUP_ID: &str = "codex-plus-gateway-auto";

/// 模型组在 Codex 模型选择器里的分组身份。
const CODEX_GROUPS_GROUP_ID: &str = "codex-plus-gateway-groups";

/// Codex 模型目录里每个模型的元数据（显示名、推理档位、按供应商分组），与直连模式的按模型聚合一致：
/// 只有一家的模型取那一家的成员目录，分组是那一家；多家都有的模型每家各列一份 `<供应商 id>/<模型>`
/// 归在各家名下，另有一份裸名的「自动切换」入口单独一组（见 [`route::codex_pool_models`]）；
/// `group/<id>` 显示组名，单独归在「模型组」一组。没有可写的条目时返回空串。
///
/// 写进托管供应商的 `model_metadata`：生成 `model_catalog_json` 时覆盖进目录，
/// 注入层读的 `/codex-model-catalog` 也按它给出推理档位与分组。
fn codex_model_metadata(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model_list: &str,
    use_review_route: bool,
) -> String {
    let relays = route::binding_pool_relays(gateway, binding);
    let mut member_catalogs: Vec<Option<Vec<Value>>> = vec![None; relays.len()];
    let pinned_alias = route::codex_pinned_default_alias(gateway, binding);
    let mut seen_visible_provider_models: std::collections::HashSet<(usize, String)> =
        std::collections::HashSet::new();
    let mut metadata = Map::new();
    // 只认保存在单个供应商上的显式覆盖。成员目录已经叠加过内置模板，不能从中推断声明。
    let mut tool_modes = BTreeMap::new();
    for relay in &relays {
        if let Ok(overrides) = crate::relay_config::parse_model_metadata_map(&relay.model_metadata) {
            for (slug, entry) in overrides {
                if let Some(mode @ ("direct" | "code_mode_only")) = entry["tool_mode"].as_str() {
                    tool_modes.insert((relay.id.as_str(), slug), mode.to_owned());
                }
            }
        }
    }
    let insert_metadata = |metadata: &mut Map<String, Value>, model: String, mut fields: Map<String, Value>| {
        if !tool_modes.is_empty() {
            // 多家、嵌套组及单独的图像输入成员必须协议和选择一致。混合时写 null，
            // 防止下一次用同名官方模板生成目录时重新带回 code_mode_only。
            let mut members = route::codex_model_members(gateway, binding, &model);
            if let Some(group) = gateway.groups.iter().find(|g| g.model_id().eq_ignore_ascii_case(&model))
                && !group.image_input_model.trim().is_empty()
            {
                members.extend(route::group_image_input_members(gateway, binding, group));
            }
            let modes = members.iter().map(|(relay, upstream)| {
                let slug = crate::model_suffix::parse_model_suffix(upstream).0.to_ascii_lowercase();
                let mode = tool_modes.get(&(relay.id.as_str(), slug)).map(String::as_str);
                (relay.protocol_for_model(upstream), mode)
            }).collect::<Vec<_>>();
            if let Some(mode) = modes.iter().find_map(|(_, mode)| *mode) {
                let unanimous = modes.iter().all(|pair| *pair == (RelayProtocol::Responses, Some(mode)));
                fields.insert("tool_mode".into(), if unanimous { json!(mode) } else { Value::Null });
            }
        }
        let transport = route::codex_transport_model(&model);
        if transport != model
            && fields
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_none_or(str::is_empty)
        {
            fields.insert("display_name".into(), json!(model));
        }
        metadata.insert(transport, Value::Object(fields));
    };
    for (model, _) in crate::tools::grok::parse_grok_model_list(model_list) {
        // 纯 API 下 Codex 可能在发请求前就回退到主模型。只给可作主模型的条目补审批别名，
        // 具体目标仍由网关路由决定；成员显式指定的审批模型优先（#3753）。
        let model_fields = |entry: &Value| {
            let mut fields = catalog_ui_fields(entry);
            if use_review_route && crate::aggregate_catalog::catalog_visibility(&model) == "list" {
                let key = "auto_review_model_override";
                let reviewer = entry[key]
                    .as_str()
                    .filter(|slug| !slug.trim().is_empty())
                    .unwrap_or(crate::aggregate_catalog::CODEX_AUTO_REVIEW_MODEL);
                fields.insert(key.into(), json!(reviewer));
            }
            fields
        };
        if crate::aggregate_catalog::is_aggregate_memory_model(&model) {
            // 全局聚合记忆托管模型（#3718）：沿用目标模型的能力元数据，标记为隐藏，不进 Codex 选择器。
            let members = route::codex_memory_target_members(gateway, binding, &model);
            let member_fields: Vec<Map<String, Value>> = members
                .iter()
                .filter_map(|(relay, upstream)| {
                    let index = relays.iter().position(|candidate| candidate.id == relay.id)?;
                    member_catalog_entry(gateway, &mut member_catalogs, &relays, index, upstream)
                })
                .map(|entry| catalog_ui_fields(&entry))
                .collect();
            let mut fields = member_fields.first().cloned().unwrap_or_default();
            narrow_search_tool(&mut fields, &member_fields);
            fields.insert("display_name".into(), json!(model.clone()));
            fields.insert("visibility".into(), json!("hide"));
            fields.insert("codex_plus_group_id".into(), Value::Null);
            fields.remove("codex_plus_group");
            fields.remove("codex_plus_favorite");
            insert_metadata(&mut metadata, model, fields);
            continue;
        }
        if let Some(id) = model
            .get(..GROUP_MODEL_PREFIX.len())
            .filter(|prefix| prefix.eq_ignore_ascii_case(GROUP_MODEL_PREFIX))
            .map(|_| &model[GROUP_MODEL_PREFIX.len()..])
        {
            let Some(group) = gateway
                .groups
                .iter()
                .find(|group| group.id.eq_ignore_ascii_case(id))
            else {
                continue;
            };
            // 组的推理档位取第一个成员的；Fast 要每个成员都支持才开（#2740）：
            // 请求轮到不支持的那家会被拒。成员一个都对不上时退回按组名生成的通用条目。
            let members = route::model_entry_members(gateway, binding, &model);
            let distinct_providers = members
                .iter()
                .map(|(relay, _)| relay.id.as_str())
                .collect::<std::collections::HashSet<_>>()
                .len();
            let mut member_fields = Vec::new();
            for (relay, upstream) in members {
                let Some(index) = relays.iter().position(|candidate| candidate.id == relay.id)
                else {
                    continue;
                };
                if let Some(entry) =
                    member_catalog_entry(gateway, &mut member_catalogs, &relays, index, &upstream)
                {
                    member_fields.push(model_fields(&entry));
                }
            }
            let mut fields = match member_fields.first() {
                Some(first) => first.clone(),
                None => {
                    let entry = crate::model_suffix::collect_catalog_entries(
                        &model,
                        &Default::default(),
                        &Default::default(),
                        &model,
                    );
                    let template: Value = serde_json::from_str(
                        &crate::model_suffix::build_model_catalog_json(&entry, None),
                    )
                    .unwrap_or(Value::Null);
                    model_fields(&template["models"][0])
                }
            };
            let has_tiers = |fields: &Map<String, Value>| {
                fields
                    .get("service_tiers")
                    .and_then(Value::as_array)
                    .is_some_and(|tiers| !tiers.is_empty())
            };
            if member_fields.is_empty() || !member_fields.iter().all(has_tiers) {
                fields.insert("service_tiers".into(), json!([]));
                fields.insert("additional_speed_tiers".into(), json!([]));
            }
            narrow_chat_tools(&mut fields, &member_fields);
            narrow_search_tool(&mut fields, &member_fields);
            // 组里轮到不收图的那家就会失败：图片能力取各成员的交集。
            narrow_image_capability(&mut fields, &member_fields);
            narrow_max_output_tokens(&mut fields, &member_fields);
            narrow_multi_agent_version(&mut fields, &member_fields, distinct_providers);
            // 设了图像输入模型（#3150）：带图片的请求只发给它，组就能收图，原图细节按图像输入模型的算。
            if !group.image_input_model.trim().is_empty() {
                let image_fields: Vec<Map<String, Value>> =
                    route::group_image_input_members(gateway, binding, group)
                        .iter()
                        .filter_map(|(relay, upstream)| {
                            let index = relays.iter().position(|candidate| candidate.id == relay.id)?;
                            member_catalog_entry(gateway, &mut member_catalogs, &relays, index, upstream)
                        })
                        .map(|entry| catalog_ui_fields(&entry))
                        .collect();
                open_image_capability(&mut fields, &image_fields);
            }
            fields.insert("display_name".into(), json!(group.name));
            fields.insert(
                "description".into(),
                json!(format!("{} · 模型组", group.name)),
            );
            fields.insert("codex_plus_group".into(), json!("模型组"));
            fields.insert("codex_plus_group_id".into(), json!(CODEX_GROUPS_GROUP_ID));
            if codex_favorite(gateway, &relays, &model) {
                fields.insert("codex_plus_favorite".into(), json!(true));
            }
            insert_metadata(&mut metadata, model, fields);
            continue;
        }
        // 限定名归指定的供应商；裸名用自动组的目录首选，未设置排序时沿用池顺序。
        let Some(route::CodexModelRoute {
            index,
            upstream,
            providers,
            shared_bare,
        }) = route::codex_model_route(gateway, binding, &relays, &model)
        else {
            // 未知声明使用默认模型的候选能力，但不推断供应商归属。
            let members = if binding.selection_for(&model).is_some() {
                Vec::new()
            } else {
                route::codex_model_members(
                    gateway,
                    binding,
                    &binding_default_model(gateway, binding),
                )
            };
            let member_entries: Vec<Value> = members
                .iter()
                .filter_map(|(member, _)| {
                    relays
                        .iter()
                        .position(|relay| relay.id == member.id)
                        .and_then(|index| {
                            member_catalog_entry(gateway, &mut member_catalogs, &relays, index, &model)
                        })
                })
                .collect();
            let mut fields = model_fields(member_entries.first().unwrap_or(&Value::Null));
            fields.insert("codex_plus_group_id".into(), Value::Null);
            let member_fields: Vec<Map<String, Value>> =
                member_entries.iter().map(catalog_ui_fields).collect();
            let distinct_providers = members
                .iter()
                .map(|(relay, _)| relay.id.as_str())
                .collect::<std::collections::HashSet<_>>()
                .len();
            narrow_chat_tools(&mut fields, &member_fields);
            narrow_search_tool(&mut fields, &member_fields);
            narrow_image_capability(&mut fields, &member_fields);
            narrow_max_output_tokens(&mut fields, &member_fields);
            narrow_multi_agent_version(&mut fields, &member_fields, distinct_providers);
            let all_support_fast = !members.is_empty()
                && members.iter().all(|(relay, _)| {
                    relays
                        .iter()
                        .position(|candidate| candidate.id == relay.id)
                        .and_then(|index| {
                            member_catalog_entry(gateway, &mut member_catalogs, &relays, index, &model)
                        })
                        .is_some_and(|entry| {
                            entry["service_tiers"].as_array().is_some_and(|tiers| {
                                tiers.iter().any(|tier| {
                                    crate::model_suffix::model_speed_tier_is(tier, "priority")
                                })
                            }) || entry["additional_speed_tiers"]
                                .as_array()
                                .is_some_and(|tiers| {
                                    tiers.iter().any(|tier| {
                                        crate::model_suffix::model_speed_tier_is(tier, "fast")
                                    })
                                })
                        })
                });
            if !all_support_fast {
                fields.insert("service_tiers".into(), json!([]));
                fields.insert("additional_speed_tiers".into(), json!([]));
            }
            if codex_favorite(gateway, &relays, &model) {
                fields.insert("codex_plus_favorite".into(), json!(true));
            }
            insert_metadata(&mut metadata, model, fields);
            continue;
        };
        let relay = relays[index];
        let Some(entry) = member_catalog_entry(gateway, &mut member_catalogs, &relays, index, &upstream)
        else {
            continue;
        };
        let mut fields = model_fields(&entry);
        let auto_members = if shared_bare {
            route::codex_model_members(gateway, binding, &model)
        } else {
            Vec::new()
        };
        // Astra 的 audio() 由 Code Mode 提供。混合路由不能强制第三方中转只接收 exec。
        if upstream.eq_ignore_ascii_case("gpt-6.3-astra")
            && crate::official_login::member_uses_official_login_transport(relay)
            && auto_members.iter().all(|(member, slug)| {
                slug.eq_ignore_ascii_case(&upstream)
                    && crate::official_login::member_uses_official_login_transport(member)
            })
        {
            fields.insert(
                "tool_mode".into(),
                entry.get("tool_mode").cloned().unwrap_or_else(|| json!("code_mode_only")),
            );
        }
        // 没有元数据的模型，成员目录的显示名就是原始 ID：换成规范写法（gpt-6.1-sol → GPT-6.1-Sol）。
        let display = fields
            .get("display_name")
            .and_then(Value::as_str)
            .filter(|name| !name.eq_ignore_ascii_case(&upstream))
            .map(str::to_string)
            .unwrap_or_else(|| pretty_model_name(&upstream));
        if shared_bare {
            if route::active_auto_group(gateway, &model).is_some() {
                // 多家自动切换入口单独一组，按自动组的设置路由。
                let marked = if gateway.model_suffix {
                    format!("{display}（自动）")
                } else {
                    format!("{display}{AUTO_MARK}")
                };
                fields.insert("display_name".into(), json!(marked));
                fields.insert(
                    "description".into(),
                    json!(format!("{model} · {providers} 家按顺序自动切换")),
                );
                fields.insert("codex_plus_group".into(), json!("自动组"));
                fields.insert("codex_plus_group_id".into(), json!(CODEX_AUTO_GROUP_ID));
                // 按顺序切到的每一家都可能接这次请求：图片能力取各家的交集，子代理协议收敛防 409。
                let distinct_providers = auto_members
                    .iter()
                    .map(|(member, _)| member.id.as_str())
                    .collect::<std::collections::HashSet<_>>()
                    .len();
                let member_fields: Vec<Map<String, Value>> = auto_members
                    .iter()
                    .filter_map(|(member, member_upstream)| {
                        let index = relays.iter().position(|relay| relay.id == member.id)?;
                        member_catalog_entry(
                            gateway,
                            &mut member_catalogs,
                            &relays,
                            index,
                            member_upstream,
                        )
                    })
                    .map(|entry| catalog_ui_fields(&entry))
                    .collect();
                narrow_chat_tools(&mut fields, &member_fields);
                narrow_search_tool(&mut fields, &member_fields);
                narrow_image_capability(&mut fields, &member_fields);
                narrow_max_output_tokens(&mut fields, &member_fields);
                narrow_multi_agent_version(
                    &mut fields,
                    &member_fields,
                    distinct_providers.max(providers),
                );
            } else {
                fields.insert("display_name".into(), json!(display));
                fields.insert("codex_plus_group_id".into(), Value::Null);
                let member_fields: Vec<Map<String, Value>> = auto_members
                    .iter()
                    .filter_map(|(member, member_upstream)| {
                        let index = relays.iter().position(|relay| relay.id == member.id)?;
                        member_catalog_entry(
                            gateway,
                            &mut member_catalogs,
                            &relays,
                            index,
                            member_upstream,
                        )
                    })
                    .map(|entry| catalog_ui_fields(&entry))
                    .collect();
                narrow_chat_tools(&mut fields, &member_fields);
                narrow_search_tool(&mut fields, &member_fields);
                narrow_image_capability(&mut fields, &member_fields);
                narrow_max_output_tokens(&mut fields, &member_fields);
                narrow_multi_agent_version(&mut fields, &[], providers);
            }
            if codex_favorite(gateway, &relays, &model) {
                fields.insert("codex_plus_favorite".into(), json!(true));
            }
            insert_metadata(&mut metadata, model, fields);
            continue;
        }
        // 分组名和描述会显示在 Codex 的模型选择器里：账号名要打码。
        let group = if relay.name.trim().is_empty() {
            relay.id.clone()
        } else {
            crate::gateway::accounts::mask_account_name(relay.name.trim())
        };
        // 多家都有的模型，每家那份显示名带 `（供应商）` 后缀：选择器按整行文字认分组，同名的几行
        // 不加后缀就分不开（与直连模式按模型聚合的写法一致，注入层会去掉后缀再显示），
        // 选中后输入框里也看得出是哪一家。注入层只认 24 个字以内的后缀，账号名太长时用供应商 id。
        // 「模型名后带供应商」关掉时，换成看不见的标记（每家不同），选择器照样分得清，界面上只显示模型名。
        let native = binding.native_model_default(&model);
        let native_default = native.is_some();
        let display = if native_default && gateway.model_suffix {
            format!("{display}（原生 ID）")
        } else if native_default {
            format!("{display}{AUTO_MARK}")
        } else if providers <= 1 {
            display
        } else if gateway.model_suffix {
            format!(
                "{display}（{}）",
                codex_group_suffix(relay, &group, &relays)
            )
        } else {
            format!("{display}{}", PROVIDER_MARK.repeat(index + 1))
        };
        fields.insert("display_name".into(), json!(display));
        let account = native
            .and_then(|target| relay.accounts.iter().find(|account| account.id == target.credential_id))
            .filter(|account| !account.name.trim().is_empty())
            .map(|account| crate::gateway::accounts::mask_account_name(&account.name));
        let owner = account.as_deref().unwrap_or(&group);
        fields.insert("description".into(), json!(format!("{upstream} · {owner}")));
        fields.insert("codex_plus_group".into(), json!(group));
        fields.insert("codex_plus_group_id".into(), json!(relay.id));
        // 路由前缀只用于选供应商。官方线路用完整模板，第三方 GPT 只借上游的身份提示词，
        // 避免把官方的 code_mode_only 等能力带过去，也不用在配置里复制整段提示词（#3976）。
        if model != upstream || native_default {
            if crate::official_login::member_uses_official_login_transport(relay) {
                fields.insert("codex_plus_template_slug".into(), json!(upstream));
            } else if upstream.get(..4).is_some_and(|prefix| prefix.eq_ignore_ascii_case("gpt-")) {
                fields.insert("codex_plus_instructions_slug".into(), json!(upstream));
            }
        }
        if codex_favorite(gateway, &relays, &model) {
            fields.insert("codex_plus_favorite".into(), json!(true));
        }
        // 属主上游不认 tool_search 时关掉（#2871）。
        if crate::relay_config::upstream_rejects_tool_search(relay) {
            fields.insert("supports_search_tool".into(), json!(false));
        }
        // 固定默认模型的裸名别名（#3179），以及同一供应商下已露出主条目后的同源重复形态
        // （如历史 model_selections / extra_models 残留的 `<id>/<model>` 与裸名并存，#3488）：
        // 留在目录里供 spawn_agent 与旧会话查元数据，但标记 visibility=hide 避免选择器重复显示。
        let canonical_key = (
            index,
            route::strip_self_prefix(&relay.id, &upstream).to_ascii_lowercase(),
        );
        let is_pinned_alias = pinned_alias
            .as_deref()
            .is_some_and(|alias| alias.eq_ignore_ascii_case(&model));
        if is_pinned_alias
            || (!native_default
                && route::strip_self_prefix(&relay.id, &model).eq_ignore_ascii_case(&canonical_key.1)
                && !seen_visible_provider_models.insert(canonical_key))
        {
            fields.insert("visibility".into(), json!("hide"));
        }
        insert_metadata(&mut metadata, model, fields);
    }
    let default_transport = route::codex_transport_model(&binding_default_model(gateway, binding));
    if let Some(fields) = metadata.get_mut(&default_transport) {
        fields["codex_plus_agent_default"] = json!(true);
    }
    if metadata.is_empty() {
        return String::new();
    }
    serde_json::to_string(&Value::Object(metadata)).unwrap_or_default()
}

/// 这个模型在管理器里收藏过没有（与管理器的 `isFavoriteModel` 一致）：直接收藏过这个名字算；
/// 旧版收藏的是裸名，那时多家都有的模型只有一份——这个模型还没有任何一家的那份被单独收藏过时，
/// 裸名收藏也点亮各家那几份。
fn codex_favorite(gateway: &GatewaySettings, relays: &[&RelayProfile], model: &str) -> bool {
    let favorites = &gateway.favorite_models;
    let has = |name: &str| favorites.iter().any(|item| item.eq_ignore_ascii_case(name));
    if has(model) {
        return true;
    }
    let Some((_, upstream)) = route::codex_model_owner(relays, model) else {
        return false;
    };
    if upstream == model || !has(&upstream) {
        return false;
    }
    !relays
        .iter()
        .filter(|relay| {
            route::relay_models(relay)
                .iter()
                .any(|known| known.eq_ignore_ascii_case(&upstream))
        })
        .any(|relay| has(&format!("{}/{upstream}", relay.id)))
}

/// 同名模型显示名后的 `（供应商）` 后缀：注入层只认 24 个字以内的后缀。打码后的完整名放得下就用它；
/// 放不下时用 `·` 前那段（如「ChatGPT Pro」），前提是池里没有别家同样以它开头（否则几行又分不开）；
/// 都不行才用供应商 id。
fn codex_group_suffix(relay: &RelayProfile, group: &str, relays: &[&RelayProfile]) -> String {
    if group.chars().count() <= CODEX_GROUP_SUFFIX_MAX {
        return group.to_string();
    }
    let head = |name: &str| {
        name.split('·')
            .next()
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let short = head(group);
    let unique = |candidate: &str| {
        relays
            .iter()
            .filter(|other| other.id != relay.id)
            .all(|other| {
                let full = head(&crate::gateway::accounts::mask_account_name(
                    other.name.trim(),
                ));
                // 别家也可能走「去掉账号前缀」这条路：两种候选都要避开，免得两行后缀撞车。
                full != candidate
                    && account_suffix_candidates(&full)
                        .iter()
                        .all(|other_candidate| other_candidate != candidate)
            })
    };
    if !short.is_empty() && short.chars().count() <= CODEX_GROUP_SUFFIX_MAX && unique(&short) {
        short
    } else {
        account_suffix_candidates(&short)
            .into_iter()
            .find(|candidate| {
                !candidate.is_empty()
                    && candidate.chars().count() <= CODEX_GROUP_SUFFIX_MAX
                    && unique(candidate)
            })
            .unwrap_or_else(|| relay.id.clone())
    }
}

/// 账号名打码后（长邮箱）仍可能超过选择器认的 24 字后缀：只对账号类名字
/// 去掉「ChatGPT 」这类前缀再生成候选，让选择器显示登录号而不是退回不可读的供应商 id。
/// 候选按「完整打码名 -> 去前缀名」的顺序给出，调用方挑第一个不超长且不撞名的。
fn account_suffix_candidates(masked_head: &str) -> Vec<String> {
    let prefixes = ["GitHub Copilot", "ChatGPT", "Copilot", "SuperGrok"];
    prefixes
        .iter()
        .find_map(|prefix| {
            masked_head
                .strip_prefix(*prefix)
                .map(|rest| rest.trim().to_string())
                .filter(|rest| !rest.is_empty())
        })
        .into_iter()
        .chain(std::iter::once(masked_head.to_string()))
        .collect()
}

/// 池里第 `index` 家的成员目录里这个上游模型的条目（不分大小写）；每家的目录只生成一次。
///
/// 思考档位优先用上游 `/models` 声明的（[`GatewayProvider::upstream_reasoning`]）：这家模型资料里
/// 写明了档位的照用，没写的才用上游的，上游也没有时才是借来的内置模板。
fn member_catalog_entry(
    gateway: &GatewaySettings,
    cache: &mut [Option<Vec<Value>>],
    relays: &[&RelayProfile],
    index: usize,
    upstream: &str,
) -> Option<Value> {
    let mut entry = member_catalog_entry_from_profile(cache, relays, index, upstream)?;
    let relay = relays[index];
    if let Some(provider) = gateway.provider(&relay.id) {
        if let Some(declared) = provider
            .upstream_reasoning
            .as_ref()
            .and_then(|declared| crate::gateway::meta_sync::upstream_reasoning_for(declared, upstream))
            && !crate::gateway::meta_sync::reasoning_set_in_profile(relay, upstream)
        {
            apply_upstream_reasoning(&mut entry, declared);
        }
        // 共享供应商显式设了最大输出 tokens 时写进目录条目，没设则保持原有条目不动。
        if let Some(limit) = provider.max_output_tokens_for(upstream) {
            entry["max_output_tokens"] = json!(limit);
        }
    }
    Some(entry)
}

/// 用上游声明的档位替换目录条目里的档位；默认档取上游给的，没给就沿用原来的（还在档位里时），
/// 再不行取 medium，最后取最低一档。
fn apply_upstream_reasoning(entry: &mut Value, declared: &crate::gateway::store::SyncedReasoning) {
    let levels: Vec<Value> = declared
        .levels
        .iter()
        .map(|level| {
            json!({
                "effort": level,
                "description": crate::upstream_model_meta::reasoning_level_description(level),
            })
        })
        .collect();
    let has = |level: &str| declared.levels.iter().any(|known| known == level);
    let previous = entry["default_reasoning_level"].as_str().map(str::to_string);
    let default = declared
        .default_level
        .clone()
        .filter(|level| has(level))
        .or(previous.filter(|level| has(level)))
        .or_else(|| has("medium").then(|| "medium".to_string()))
        .or_else(|| declared.levels.first().cloned());
    entry["supported_reasoning_levels"] = Value::Array(levels);
    if let Some(default) = default {
        entry["default_reasoning_level"] = json!(default);
    }
}

fn member_catalog_entry_from_profile(
    cache: &mut [Option<Vec<Value>>],
    relays: &[&RelayProfile],
    index: usize,
    upstream: &str,
) -> Option<Value> {
    let catalog = cache[index].get_or_insert_with(|| {
        crate::aggregate_catalog::build_member_catalog(relays[index])
            .ok()
            .and_then(|payload| payload["models"].as_array().cloned())
            .unwrap_or_default()
    });
    if let Some(entry) = catalog
        .iter()
        .find(|entry| {
            entry["slug"]
                .as_str()
                .is_some_and(|slug| slug.eq_ignore_ascii_case(upstream))
        })
        .cloned()
    {
        return Some(entry);
    }
    // 限定名可路由到供应商未公布的模型；目录仍沿用该供应商保存的模型能力覆盖。
    let mut profile = (*relays[index]).clone();
    profile.model_list = upstream.to_string();
    let payload = crate::aggregate_catalog::build_member_catalog(&profile).ok()?;
    let entry = payload["models"]
        .as_array()?
        .iter()
        .find(|entry| {
            entry["slug"]
                .as_str()
                .is_some_and(|slug| slug.eq_ignore_ascii_case(upstream))
        })?
        .clone();
    catalog.push(entry.clone());
    Some(entry)
}

fn narrow_chat_tools(fields: &mut Map<String, Value>, members: &[Map<String, Value>]) {
    if members.iter().any(|m| m.get("tool_mode").is_some_and(Value::is_null)) {
        fields.insert("tool_mode".into(), Value::Null);
    }
}

fn narrow_search_tool(fields: &mut Map<String, Value>, members: &[Map<String, Value>]) {
    // tool_search 是客户端延迟加载 MCP 工具的能力。组里只要有一家支持，就应保留它，
    // 由网关在请求失败时切换掉不接受该工具的候选。只有所有成员都明确关闭时才关闭组能力，
    // 避免一个同名 Responses 备选把 Chat Completions 成员的能力一起压掉（#4037）。
    let supports = members
        .iter()
        .filter_map(|member| member.get("supports_search_tool").and_then(Value::as_bool))
        .collect::<Vec<_>>();
    if supports.iter().any(|supported| *supported) {
        fields.insert("supports_search_tool".into(), json!(true));
    } else if !supports.is_empty() && supports.iter().all(|supported| !*supported) {
        fields.insert("supports_search_tool".into(), json!(false));
    }
}

/// 多家都可能承接请求时，单次输出上限取声明过的最小值（与窗口取最小一致，宁小勿大）。
fn narrow_max_output_tokens(fields: &mut Map<String, Value>, members: &[Map<String, Value>]) {
    if let Some(limit) = members
        .iter()
        .filter_map(|member| {
            ["max_output_tokens", "max_completion_tokens", "output_tokens"]
                .iter()
                .find_map(|key| member.get(*key).and_then(Value::as_u64))
        })
        .min()
    {
        fields.insert("max_output_tokens".into(), json!(limit));
    }
}

/// 目录条目里选择器要用的字段；整条（含基础指令等大字段）不进设置文件。
fn catalog_ui_fields(entry: &Value) -> Map<String, Value> {
    let mut fields = Map::new();
    for key in [
        "display_name",
        "supported_reasoning_levels",
        "default_reasoning_level",
        "supports_reasoning_summaries",
        // tool_search 延迟加载能力（#3809）：成员目录按协议与用户覆写算出后带到网关目录，
        // 避免 Chat Completions 供应商的 DeepSeek/Kimi 被外层 Responses 模板强行压回 false。
        "supports_search_tool",
        // Fast（优先处理）按这两个字段判断能不能开；不带过去 Codex 里的 Fast 按钮就一直是灰的。
        "service_tiers",
        "additional_speed_tiers",
        // 图片输入能力（#3042）：不带过去，原生目录的 `<供应商>/<模型>` 条目会退回通用模板，
        // 纯文本模型也宣称收图，供应商里声明了收图的模型反而丢掉声明。
        "input_modalities",
        "supports_image_detail_original",
        // 单次输出上限：写 DSH/Pi 配置时优先用它，没有才按窗口推算。
        "max_output_tokens",
        "max_completion_tokens",
        "output_tokens",
        // Multi-Agent 子代理协议版本（#3486）：保留供应商级与模型级 v1/v2/disabled 声明。
        "multi_agent_version",
    ] {
        if let Some(value) = entry.get(key).filter(|value| !value.is_null()) {
            fields.insert(key.to_string(), value.clone());
        }
    }
    // 只透传解除 code_mode_only 的明确标记，不能把借来的官方 exec 限制带到混合路由。
    if entry.get("tool_mode").is_some_and(Value::is_null) {
        fields.insert("tool_mode".into(), Value::Null);
    }
    // 新版 Codex 按 parameter 标记判断是否发送摘要，旧版仍读 summaries。
    // 优先保留显式的新版布尔值（含 false），仅在缺失时兼容旧目录（#3792）。
    let parameter = "supports_reasoning_summary_parameter";
    let default = "default_reasoning_summary";
    if entry["codex_plus_reasoning_parameters"] == "omit" {
        fields.insert(parameter.into(), json!(false));
        fields.insert(default.into(), json!("none"));
    } else {
        if let Some(supported) = entry[parameter].as_bool()
            .or_else(|| entry["supports_reasoning_summaries"].as_bool())
        {
            fields.insert(parameter.into(), json!(supported));
        }
        if let Some(summary @ ("auto" | "concise" | "detailed" | "none")) = entry[default].as_str() {
            fields.insert(default.into(), json!(summary));
        }
    }
    // 网关层最终会生成一个指向本机代理的 RelayProfile，那里已经拿不到真实上游。
    // 把 OpenCode Go HY4 已修正的身份指令和显式 omit 策略一路带进 model_metadata，
    // 避免原生目录又回退到 GPT 模板或重新补出推理默认档；其它模型的行为不变。
    if crate::gateway::opencode::has_opencode_go_hy4_identity(entry) {
        for key in [
            "codex_plus_reasoning_parameters",
            "base_instructions",
            "model_messages",
        ] {
            if let Some(value) = entry.get(key).filter(|value| !value.is_null()) {
                fields.insert(key.to_string(), value.clone());
            }
        }
    }
    fields
}

/// Agent 模型列表一项在网关目录里的能力，供写入 `~/.pi/agent/models.json` 等配置时对照。
pub struct ModelEntryCatalogCaps {
    /// 与目录条目的 `input_modalities` 一致；多家时取交集，模型组设了图像输入模型时同样补上 image（#3150）。
    /// 都没声明时为空，写入端再回退为 `["text"]`。
    pub input_modalities: Vec<String>,
    /// 目录条目的 `supported_reasoning_levels` 是否非空（模型组取第一个成员，与目录一致）。
    pub reasoning: bool,
    /// 目录条目的 `default_reasoning_level`：选择器的初始档。取第一个声明了它的成员，
    /// 且必须落在该项自己的档位表里（写进 DSH 配置时，不在表里会让整条路由不可用）。
    pub default_reasoning_level: Option<String>,
    /// 目录条目的单次输出上限：多家声明过的取最小值（与窗口取最小一致，宁小勿大）。
    /// 都没声明时为空，写入端再按窗口推算。
    pub max_output_tokens: Option<u64>,
}

/// 一次模型列表求解里复用的成员目录缓存。
///
/// [`model_entry_catalog_caps`] 每叫一次都会把成员目录整份重建一遍：`build_member_catalog`
/// 要重新生成该成员**全部**模型的目录，再序列化、反序列化一次。逐项求解一份模型列表时，
/// 这就成了「模型数 × 全量目录重建」——上游有上百个模型时，保存供应商要卡几十秒，而它
/// 与这次到底勾了几个模型无关。把「池里各家 + 各自目录」提到一次求解的外面，同一个成员只建一次。
/// （#3574）
pub(crate) struct MemberCatalogCache<'a> {
    relays: Vec<&'a RelayProfile>,
    catalogs: Vec<Option<Vec<Value>>>,
    /// 已经解出来的条目，键是 `(成员下标, 小写模型名)`。
    ///
    /// 除了省掉「同一个模型问两次」，这一层还覆盖 [`member_catalog_entry_from_profile`] 的
    /// **回退分支**：模型不在成员已发布列表里时会 clone 一份只含该模型的 profile 再整份重建目录，
    /// 那条分支不在 `catalogs` 里，不在此处记结果的话就是「每个未公布模型一次重建」。
    entries: std::collections::HashMap<(usize, String), Option<Value>>,
}

impl<'a> MemberCatalogCache<'a> {
    pub(crate) fn new(gateway: &'a GatewaySettings, binding: &AgentBinding) -> Self {
        let relays = route::binding_pool_relays(gateway, binding);
        Self {
            catalogs: vec![None; relays.len()],
            relays,
            entries: std::collections::HashMap::new(),
        }
    }

    fn index_of(&self, id: &str) -> Option<usize> {
        self.relays.iter().position(|candidate| candidate.id == id)
    }

    /// 池里第 `index` 家的成员目录条目；它的目录在这个缓存里只建一次。
    fn entry(&mut self, gateway: &GatewaySettings, index: usize, upstream: &str) -> Option<Value> {
        let key = (index, upstream.to_ascii_lowercase());
        if let Some(cached) = self.entries.get(&key) {
            return cached.clone();
        }
        let Self {
            relays, catalogs, ..
        } = self;
        let value = member_catalog_entry(gateway, catalogs, relays, index, upstream);
        self.entries.insert(key, value.clone());
        value
    }
}

/// Agent 模型列表里一项的输入模态与思考能力：与同一轮写入的网关目录一致。
///
/// 只解一个模型时用它；逐项求解一整份模型列表时用
/// [`model_entry_catalog_caps_cached`]，免得每个模型都把成员目录重建一遍。
pub fn model_entry_catalog_caps(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> ModelEntryCatalogCaps {
    let mut cache = MemberCatalogCache::new(gateway, binding);
    model_entry_catalog_caps_cached(&mut cache, gateway, binding, model)
}

/// 同 [`model_entry_catalog_caps`]，复用调用方的成员目录缓存。
pub(crate) fn model_entry_catalog_caps_cached(
    cache: &mut MemberCatalogCache<'_>,
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> ModelEntryCatalogCaps {
    let members = route::model_entry_members(gateway, binding, model);
    let member_fields: Vec<Map<String, Value>> = members
        .iter()
        .filter_map(|(relay, upstream)| {
            let index = cache.index_of(&relay.id)?;
            cache.entry(gateway, index, upstream)
        })
        .map(|entry| catalog_ui_fields(&entry))
        .collect();
    let mut fields = Map::new();
    narrow_image_capability(&mut fields, &member_fields);
    if let Some(id) = model
        .get(..GROUP_MODEL_PREFIX.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(GROUP_MODEL_PREFIX))
        .map(|_| &model[GROUP_MODEL_PREFIX.len()..])
        && let Some(group) = gateway
            .groups
            .iter()
            .find(|group| group.id.eq_ignore_ascii_case(id))
        && !group.image_input_model.trim().is_empty()
    {
        let image_fields: Vec<Map<String, Value>> =
            route::group_image_input_members(gateway, binding, group)
                .iter()
                .filter_map(|(relay, upstream)| {
                    let index = cache.index_of(&relay.id)?;
                    cache.entry(gateway, index, upstream)
                })
                .map(|entry| catalog_ui_fields(&entry))
                .collect();
        open_image_capability(&mut fields, &image_fields);
    }
    let input_modalities = fields
        .get("input_modalities")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|modality| !modality.is_empty())
        .map(str::to_string)
        .collect();
    // 该项声明的思考档位名（模型组取第一个成员，与目录口径一致）。
    let declared_levels: Vec<String> = member_fields
        .first()
        .and_then(|fields| fields.get("supported_reasoning_levels"))
        .and_then(Value::as_array)
        .map(|levels| {
            levels
                .iter()
                .filter_map(|level| {
                    level.as_str().or_else(|| {
                        level.get("effort").and_then(Value::as_str)
                    })
                })
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let reasoning = !declared_levels.is_empty();
    // 默认档：取第一个声明了它的成员，且必须落在上面那张表里——不在表里的档位写进
    // DSH 配置会让整条路由不可用，宁可不给。
    let default_reasoning_level = member_fields
        .iter()
        .find_map(|fields| {
            fields
                .get("default_reasoning_level")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|level| !level.is_empty())
                .map(str::to_string)
        })
        .filter(|level| declared_levels.iter().any(|known| known == level));
    // 输出上限：多家声明过的取最小值，与窗口取最小一致（宁小勿大，保证每家都装得下）。
    let max_output_tokens = member_fields
        .iter()
        .filter_map(|fields| {
            ["max_output_tokens", "max_completion_tokens", "output_tokens"]
                .iter()
                .find_map(|key| fields.get(*key).and_then(Value::as_u64))
        })
        .min();
    ModelEntryCatalogCaps {
        input_modalities,
        reasoning,
        default_reasoning_level,
        max_output_tokens,
    }
}

/// Agent 模型列表里一项的输入模态：与同一轮写入的网关目录 `input_modalities` 一致。
pub fn model_entry_input_modalities(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
) -> Vec<String> {
    model_entry_catalog_caps(gateway, binding, model).input_modalities
}

/// 一项会发给几家（模型组、多家自动切换、未知声明按默认模型兜底）时，图片能力取各家的交集：
/// `input_modalities` 只留每家都声明了的，`supports_image_detail_original` 有一家为 false 就是 false。
/// 没写这个字段的那家不参与收窄；第一家都没写时不凭空补。
fn narrow_image_capability(fields: &mut Map<String, Value>, members: &[Map<String, Value>]) {
    fn modalities_of(member: &Map<String, Value>) -> Option<&Vec<Value>> {
        member.get("input_modalities").and_then(Value::as_array)
    }
    if let Some(mut modalities) = members.first().and_then(modalities_of).cloned() {
        for other in members.iter().skip(1).filter_map(modalities_of) {
            modalities.retain(|modality| other.contains(modality));
        }
        fields.insert("input_modalities".into(), json!(modalities));
    }
    let originals: Vec<bool> = members
        .iter()
        .filter_map(|member| {
            member
                .get("supports_image_detail_original")
                .and_then(Value::as_bool)
        })
        .collect();
    if !originals.is_empty() {
        fields.insert(
            "supports_image_detail_original".into(),
            json!(originals.iter().all(|original| *original)),
        );
    }
}

/// 多成员聚合条目（模型组、多家自动切换、未知声明按默认模型兜底）的 Multi-Agent 协议收敛（#3486）：
/// - 全部成员均显式声明 `disabled` 时保留 `disabled`；
/// - 只要可能跨不同供应商切换（`distinct_providers > 1`）或任一成员声明 `v1` / `disabled`，
///   收敛为 `v1`，避免加密子代理载荷跨上游触发 `encrypted_agent_recovery_owner_conflict` (409)。
fn narrow_multi_agent_version(
    fields: &mut Map<String, Value>,
    members: &[Map<String, Value>],
    distinct_providers: usize,
) {
    let versions: Vec<&str> = members
        .iter()
        .filter_map(|member| member.get("multi_agent_version").and_then(Value::as_str))
        .collect();
    if !versions.is_empty() && versions.iter().all(|version| *version == "disabled") {
        fields.insert("multi_agent_version".into(), json!("disabled"));
    } else if distinct_providers > 1
        || versions
            .iter()
            .any(|version| matches!(*version, "v1" | "disabled"))
    {
        fields.insert("multi_agent_version".into(), json!("v1"));
    }
}

/// 模型组设了图像输入模型时（#3150）：`input_modalities` 补上 image——带图片的请求不会落到不收图的成员，
/// Codex 不该再拦着贴图。用户明确指定了图像输入模型，就算它的目录条目没声明收图也照样打开：
/// 图像输入模型真不可用时由网关路由给出明确错误，而不是让 Codex 笼统地报「不支持图像输入」。
/// `supports_image_detail_original` 只看图像输入模型（它们都声明支持才是 true），都没声明就不写。
fn open_image_capability(fields: &mut Map<String, Value>, image_members: &[Map<String, Value>]) {
    if let Some(modalities) = fields
        .get_mut("input_modalities")
        .and_then(Value::as_array_mut)
        && !modalities.iter().any(|modality| modality == "image")
    {
        modalities.push(json!("image"));
    }
    let originals: Vec<bool> = image_members
        .iter()
        .filter_map(|member| {
            member
                .get("supports_image_detail_original")
                .and_then(Value::as_bool)
        })
        .collect();
    if originals.is_empty() {
        fields.remove("supports_image_detail_original");
    } else {
        fields.insert(
            "supports_image_detail_original".into(),
            json!(originals.iter().all(|original| *original)),
        );
    }
}

/// 模型 ID 的显示写法，和管理器界面一致：品牌词按正式写法（GPT、DeepSeek、GLM），
/// `v4`、`k2` 这类字母 + 数字大写，其余首字母大写。已经带大写的原样保留。
pub(crate) fn pretty_model_name(model: &str) -> String {
    const WORDS: &[(&str, &str)] = &[
        ("gpt", "GPT"),
        ("glm", "GLM"),
        ("deepseek", "DeepSeek"),
        ("minimax", "MiniMax"),
        ("qwen", "Qwen"),
        ("qwq", "QwQ"),
        ("kimi", "Kimi"),
        ("grok", "Grok"),
        ("claude", "Claude"),
        ("gemini", "Gemini"),
        ("gemma", "Gemma"),
        ("llama", "Llama"),
        ("mistral", "Mistral"),
        ("codestral", "Codestral"),
        ("doubao", "Doubao"),
        ("ernie", "ERNIE"),
        ("hunyuan", "Hunyuan"),
        ("step", "Step"),
        ("mimo", "MiMo"),
        ("longcat", "LongCat"),
    ];
    let model = model.trim();
    let (prefix, name) = match model.rfind('/') {
        Some(index) => model.split_at(index + 1),
        None => ("", model),
    };
    if name.chars().any(|ch| ch.is_ascii_uppercase()) {
        return model.to_string();
    }
    let token = |part: &str| -> String {
        let lower = part.to_ascii_lowercase();
        let word = |key: &str| {
            WORDS
                .iter()
                .find(|(known, _)| *known == key)
                .map(|(_, word)| *word)
        };
        if let Some(word) = word(&lower) {
            return word.to_string();
        }
        let bytes = lower.as_bytes();
        // 数字串（可带一个小数部分）从 `from` 开始，返回结束位置。
        let number_end = |from: usize| {
            let mut end = from;
            while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            if end > from
                && bytes.get(end) == Some(&b'.')
                && bytes.get(end + 1).is_some_and(u8::is_ascii_digit)
            {
                end += 1;
                while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                    end += 1;
                }
            }
            (end > from).then_some(end)
        };
        let Some(&first) = bytes.first() else {
            return String::new();
        };
        // `o3` 这类 OpenAI 推理模型保持小写。
        if first == b'o' && bytes.get(1).is_some_and(u8::is_ascii_digit) {
            return lower;
        }
        // `v4`、`k2.5`、`r1b`：一个字母 + 数字（+ 至多一个字母）。
        if first.is_ascii_alphabetic()
            && let Some(end) = number_end(1)
            && (end == bytes.len() || (end + 1 == bytes.len() && bytes[end].is_ascii_alphabetic()))
        {
            return lower.to_ascii_uppercase();
        }
        if first.is_ascii_digit() {
            // `235b`、`32k` 大写，其余数字开头的原样。
            return match number_end(0) {
                Some(end) if end + 1 == bytes.len() && matches!(bytes[end], b'b' | b'k' | b'm') => {
                    lower.to_ascii_uppercase()
                }
                _ => lower,
            };
        }
        let letters = lower.bytes().take_while(u8::is_ascii_alphabetic).count();
        if letters == 0 {
            return part.to_string();
        }
        let (head, rest) = lower.split_at(letters);
        let head = word(head)
            .map(str::to_string)
            .unwrap_or_else(|| head[..1].to_ascii_uppercase() + &head[1..]);
        head + rest
    };
    let mut out = String::from(prefix);
    let mut current = String::new();
    for ch in name.chars() {
        if ch == '-' || ch == '_' {
            out.push_str(&token(&current));
            out.push(ch);
            current.clear();
        } else {
            current.push(ch);
        }
    }
    out.push_str(&token(&current));
    out
}

/// 把供应商配置改成 openai 会话身份：`model_provider = "openai"`，传输放进 `[model_providers.custom]`。
fn with_openai_session_identity(contents: &str) -> anyhow::Result<String> {
    let mut doc = contents
        .parse::<toml_edit::DocumentMut>()
        .context("托管供应商配置不是合法 TOML")?;
    let provider = doc
        .get("model_provider")
        .and_then(toml_edit::Item::as_str)
        .unwrap_or_default()
        .to_string();
    if provider == "openai" {
        return Ok(doc.to_string());
    }
    let mut table = doc
        .get_mut("model_providers")
        .and_then(toml_edit::Item::as_table_mut)
        .and_then(|providers| providers.remove(&provider))
        .and_then(|item| item.into_table().ok())
        .context("托管供应商配置里没有传输供应商")?;
    table["name"] = toml_edit::value("custom");
    doc["model_providers"]["custom"] = toml_edit::Item::Table(table);
    doc["model_provider"] = toml_edit::value("openai");
    Ok(doc.to_string())
}

fn can_lend_login(provider: &GatewayProvider) -> bool {
    provider.enabled
        && provider.source != "native:external"
        && crate::official_login::is_gateway_owned_login(&provider.relay)
        && crate::native_auth::can_select_native_login(&provider.relay.auth_contents)
}

/// 池里能借给 Codex 登录的账号：打开着的、网关自己登录的 ChatGPT 账号（按池里的顺序取第一个）。
fn lendable_login(gateway: &GatewaySettings) -> Option<&GatewayProvider> {
    gateway.providers.iter().find(|provider| can_lend_login(provider))
}

/// 持有原生登录锁、配置锁后，在网关更新内核对并写入桌面。保存借出标记失败时
/// 只撤销本次确实写入的内容，外部已刷新的登录保留给下次对账。
fn update_lent_login(
    store: &GatewayStore,
    path: &std::path::Path,
    previous: Option<&str>,
    edit: impl FnOnce(&mut GatewaySettings) -> anyhow::Result<Option<String>>,
) -> anyhow::Result<()> {
    let mut written = None;
    let result = store.update(|gateway| {
        let next = edit(gateway)?;
        anyhow::ensure!(
            stash::read_optional(path)?.as_deref() == previous,
            "原生登录已更新，已保留当前登录，请重试"
        );
        if let Some(next) = next {
            crate::settings::atomic_write_secret(path, next.as_bytes())?;
            written = Some(next.into_bytes());
        }
        Ok(())
    });
    if let Err(error) = result {
        if written.is_some() {
            let change = crate::relay_config::RelayFileChange {
                path: path.to_path_buf(),
                before: previous.map(|text| text.as_bytes().to_vec()),
                written,
            };
            change.restore().with_context(|| format!("保存借用状态失败：{error}，恢复登录也失败"))?;
        }
        return Err(error);
    }
    Ok(())
}

/// 把网关的 ChatGPT 账号借给 Codex 登录：token 写进 Codex 的 auth.json（其余字段不动），
/// 网关里标记「借出」——之后这个账号以 Codex 那份为准，网关刷新也写回那里，两边始终同一代。
fn lend_login_to_codex(ctx: &ApplyContext, provider_id: &str) -> anyhow::Result<()> {
    let _guard = crate::official_login::native_auth_write_guard(&ctx.codex_home)?;
    let _config_guard = crate::relay_config::native_auth_write_guard(&ctx.codex_home)?;
    let path = ctx.codex_home.join("auth.json");
    let live = stash::read_optional(&path)?;
    anyhow::ensure!(
        crate::native_auth::selection_allows_auto_lend(&ctx.settings.load()?)
            && live.as_deref().and_then(crate::official_login::official_login_from_auth_contents).is_none(),
        "Codex 登录已变化，已停止借用账号，请重试"
    );
    // 带锁读改写：借出用的是锁内读到的最新一代 token，也不会把同时刷新写回的 token 盖掉。
    update_lent_login(&ctx.gateway, &path, live.as_deref(), |gateway| {
        let provider = gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == provider_id)
            .filter(|provider| can_lend_login(provider))
            .context("要借用的 ChatGPT 账号已删除或停用，请重试")?;
        let merged = crate::native_auth::merge_selected_auth(
            live.as_deref().unwrap_or_default(),
            Some(&provider.relay.auth_contents),
        )?;
        crate::native_auth::preserve_projected_login(provider, "", &merged)?;
        let mut auth: Value = serde_json::from_str(&provider.relay.auth_contents)?;
        auth[crate::official_login::LENT_TO_CODEX_MARKER] = Value::Bool(true);
        provider.relay.auth_contents = serde_json::to_string_pretty(&auth)?;
        Ok(Some(merged))
    })
}

/// 收回借给 Codex 的账号：Codex 那份是最新一代，token 写回网关、去掉「借出」标记，
/// 再从 Codex 的 auth.json 里拿掉这个登录（借之前 Codex 本来就没登录）。
pub fn return_lent_login(store: &GatewayStore, codex_home: &std::path::Path) -> anyhow::Result<()> {
    return_lent_logins(store, codex_home, false)
}

fn return_lent_logins(
    store: &GatewayStore,
    codex_home: &std::path::Path,
    disabled_only: bool,
) -> anyhow::Result<()> {
    let _guard = crate::official_login::native_auth_write_guard(codex_home)?;
    let _config_guard = crate::relay_config::native_auth_write_guard(codex_home)?;
    let expected = store.load()?;
    let path = codex_home.join("auth.json");
    let previous_live = stash::read_optional(&path)?;
    let live = previous_live.as_deref().unwrap_or_default();
    let explicit_selection = crate::native_auth::is_default_home(codex_home)
        && SettingsStore::default().load()?.native_auth_selection.is_some();
    if disabled_only && explicit_selection {
        return Ok(());
    }
    let returning = |provider: &GatewayProvider| {
        crate::official_login::is_lent_to_codex(&provider.relay)
            && (!disabled_only
                || (!provider.enabled
                    && crate::official_login::is_gateway_owned_login(&provider.relay)
                    && crate::native_auth::same_account(&provider.relay.auth_contents, live)))
    };
    if !expected.providers.iter().any(returning) {
        return Ok(());
    }
    // 先保存桌面轮换后的整套凭据。此时借出标记仍在，清理失败可以重试。
    let (saved, strip_live) = store.update(|gateway| {
        let mut strip_live = false;
        anyhow::ensure!(stash::read_optional(&path)? == previous_live, "原生登录已更新，请重试");
        for provider in gateway.providers.iter_mut().filter(|p| returning(p)) {
            let previous = expected.provider(&provider.relay.id)
                .filter(|p| returning(p))
                .context("借用账号已被其他进程更新，请重试")?;
            anyhow::ensure!(
                crate::native_auth::same_credential_generation(
                    &provider.relay.auth_contents, &previous.relay.auth_contents,
                ),
                "借用账号凭据已刷新，已停止旧凭据回写，请重试"
            );
            if !explicit_selection && crate::native_auth::same_account(&provider.relay.auth_contents, live) {
                crate::native_auth::preserve_projected_login(provider, "", live)?;
                strip_live = true;
            }
        }
        Ok(strip_live)
    })?;
    update_lent_login(store, &path, previous_live.as_deref(), |gateway| {
        for previous in saved.providers.iter().filter(|p| returning(p)) {
            let provider = gateway.providers.iter_mut()
                .find(|p| p.relay.id == previous.relay.id && returning(p))
                .context("借用账号已被其他进程更新，请重试")?;
            anyhow::ensure!(
                crate::native_auth::same_credential_generation(
                    &provider.relay.auth_contents, &previous.relay.auth_contents,
                ),
                "借用账号凭据已刷新，已保留当前登录，请重试"
            );
            let mut auth: Value = serde_json::from_str(&provider.relay.auth_contents)?;
            if let Some(object) = auth.as_object_mut() {
                object.remove(crate::official_login::LENT_TO_CODEX_MARKER);
            }
            provider.relay.auth_contents = serde_json::to_string_pretty(&auth)?;
        }
        strip_live.then(|| crate::native_auth::merge_selected_auth(live, None)).transpose()
    })
}

/// Codex 现在是否用 ChatGPT 账号登录（auth.json 里有登录 token）。
fn codex_signed_in(codex_home: &std::path::Path) -> bool {
    std::fs::read_to_string(codex_home.join("auth.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|auth| {
            // 本地账号的假登录不算登录：它只给 ChatGPT 入口用，模型请求仍走 API Key 身份。
            !auth
                .get("tokens")
                .is_some_and(crate::chatgpt_compat::is_local_login_tokens)
                && auth
                    .pointer("/tokens/access_token")
                    .and_then(Value::as_str)
                    .is_some_and(|token| !token.trim().is_empty())
        })
}

/// 接入前对账 ChatGPT 登录：只清理同一身份、已停用且仍标记借出的网关登录。
/// 用户在原生 Codex 中自行建立的会话不因共享供应商的启用状态而被移除。
fn reconcile_codex_sign_in(
    ctx: &ApplyContext,
    gateway: &GatewaySettings,
    settings: &mut BackendSettings,
) -> anyhow::Result<bool> {
    match settings.native_auth_selection.as_ref() {
        // 网关是否消费这个供应商与用户显式选择的原生登录相互独立。
        Some(crate::settings::NativeAuthSelection::Account { .. }) => {
            return Ok(codex_signed_in(&ctx.codex_home));
        }
        Some(crate::settings::NativeAuthSelection::None) => {
            return release_signed_out_selection_after_native_login(ctx, settings);
        }
        None => {}
    }
    if gateway.providers.iter().any(|provider| {
        !provider.enabled && crate::official_login::is_lent_to_codex(&provider.relay)
    }) {
        return_lent_logins(&ctx.gateway, &ctx.codex_home, true)?;
    }
    Ok(codex_signed_in(&ctx.codex_home))
}

fn release_signed_out_selection_after_native_login(
    ctx: &ApplyContext,
    settings: &mut BackendSettings,
) -> anyhow::Result<bool> {
    if settings.native_auth_selection != Some(crate::settings::NativeAuthSelection::None)
        || !codex_signed_in(&ctx.codex_home)
    {
        return Ok(false);
    }
    // 显式退出已在当时移除凭据；此后出现的新登录由 Codex 用户自己控制。
    let live = std::fs::read_to_string(ctx.codex_home.join("auth.json"))?;
    ctx.gateway.update(|gateway| {
        for provider in &mut gateway.providers {
            if crate::official_login::is_lent_to_codex(&provider.relay)
                && crate::native_auth::same_account(&provider.relay.auth_contents, &live)
            {
                let mut auth: Value = serde_json::from_str(&provider.relay.auth_contents)?;
                if let Some(object) = auth.as_object_mut() {
                    object.remove(crate::official_login::LENT_TO_CODEX_MARKER);
                }
                provider.relay.auth_contents = serde_json::to_string_pretty(&auth)?;
            }
        }
        Ok(())
    })?;
    let mut adopted = settings.clone();
    adopted.native_auth_selection = None;
    adopted.settings_revision = ctx.settings.save_versioned(&adopted)?;
    *settings = adopted;
    Ok(true)
}

/// 接入网关前 Codex 实时配置的副本。只在实时配置与直连模式的记录对不上时才存：
/// 那时直连模式没法从它自己的记录还原，断开时据此还原网关改过的键（见 [`restore_codex_files`]）。
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexLiveStash {
    #[serde(default)]
    config_toml: Option<String>,
    #[serde(default)]
    auth_json: Option<String>,
    /// 网关改过的 config.toml 键；None 是旧版的存档（没记），还原时按已知的网关键兜底。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    config_changed: Option<Vec<ChangedKey>>,
    /// 网关改过的 auth.json 键与写进去的值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_changed: Option<Vec<ChangedKey>>,
}

impl CodexLiveStash {
    /// 记下一次写入改到的键（`before` / `after` 是写入前后的实时文件）。
    /// 文件解析不了时当作空的（那样的文件直连模式本来也切不过去）。
    fn record_write(&mut self, before: &CodexLiveStash, after: &CodexLiveStash) {
        let empty = || Value::Object(Map::new());
        let mut config = FileStash {
            before: None,
            changed: self.config_changed.take().unwrap_or_default(),
        };
        config.record_write(
            &stash::toml_value(before.config_toml.as_deref()).unwrap_or_else(|_| empty()),
            &stash::toml_value(after.config_toml.as_deref()).unwrap_or_else(|_| empty()),
        );
        self.config_changed = Some(config.changed);
        let mut auth = FileStash {
            before: None,
            changed: self.auth_changed.take().unwrap_or_default(),
        };
        auth.record_write(
            &stash::json_value(before.auth_json.as_deref()).unwrap_or_else(|_| empty()),
            &stash::json_value(after.auth_json.as_deref()).unwrap_or_else(|_| empty()),
        );
        self.auth_changed = Some(auth.changed);
    }
}

const CODEX_LIVE_FILES: [&str; 2] = ["config.toml", "auth.json"];

fn codex_stash_path(ctx: &ApplyContext) -> PathBuf {
    ctx.backup_root.join("codex-before-gateway.json")
}

fn capture_codex_live(ctx: &ApplyContext) -> CodexLiveStash {
    let read = |name: &str| std::fs::read_to_string(ctx.codex_home.join(name)).ok();
    CodexLiveStash {
        config_toml: read(CODEX_LIVE_FILES[0]),
        auth_json: read(CODEX_LIVE_FILES[1]),
        ..CodexLiveStash::default()
    }
}

/// 旧版存档没记网关改过哪些键：按网关会写的键兜底（这些键与接入前不同就改回去）。
const CODEX_GATEWAY_KEYS: &[&str] = &[
    "model_provider",
    "model",
    "model_catalog_json",
    "openai_base_url",
    "model_reasoning_effort",
    "model_context_window",
    "model_auto_compact_token_limit",
    "preferred_auth_method",
];

/// 用户自己的根级设置里，接入网关时不跟着走的键（#2771）。除了 [`CODEX_GATEWAY_KEYS`] 和供应商专属键
/// （地址、凭据、`model_catalog_json` 等，见 `relay_config::is_provider_specific_common_root_key`），
/// 还有会把请求导向别的供应商 / 模型（`profile`、`oss_provider`、`review_model`）、描述直连上游模型能力、
/// 或强制登录方式的键：这些由网关决定，带进去会改变路由结果或让网关的模型收到不认识的参数。
///
/// - `service_tier`：网关下的 Fast 由网关和 Codex 原生 Fast 按钮处理，不从直连配置带入直连上游的服务等级；
/// - `plan_mode_reasoning_effort`：与网关托管的 `model_reasoning_effort` 同类，是按直连上游模型挑的推理档位，
///   网关的模型未必支持（档位由网关的模型目录给出）；
/// - `model_reasoning_summary` 不在此列：它只是推理摘要的详略偏好，模型是否支持摘要由网关的模型目录
///   （及上面的 `model_supports_reasoning_summaries`）决定，不支持时 Codex 不会发，跟着走不影响路由。
const CODEX_GATEWAY_ROUTING_KEYS: &[&str] = &[
    "profile",
    "oss_provider",
    "review_model",
    "model_verbosity",
    "model_supports_reasoning_summaries",
    "model_max_output_tokens",
    "plan_mode_reasoning_effort",
    "service_tier",
    "forced_login_method",
    "forced_chatgpt_workspace_id",
];

/// 根级键 `key` 是不是用户自己的、与路由无关的设置（`model_instructions_file`、`developer_instructions`、
/// `notify`、`web_search` 等）。`common_keys` 是通用配置里的根级键：写盘时由通用配置合并，不在这里搬。
fn codex_user_root_key(key: &str, common_keys: &std::collections::HashSet<String>) -> bool {
    key != "model_providers"
        && !CODEX_GATEWAY_KEYS.contains(&key)
        && !CODEX_GATEWAY_ROUTING_KEYS.contains(&key)
        && !crate::relay_config::is_provider_specific_common_root_key(key)
        && !common_keys.contains(key)
}

/// 通用配置（含上下文段）里的根级键。
fn codex_common_root_keys(settings: &BackendSettings) -> std::collections::HashSet<String> {
    [
        settings.relay_common_config_contents.as_str(),
        settings.relay_context_config_contents.as_str(),
    ]
    .into_iter()
    .filter_map(|text| text.parse::<toml_edit::DocumentMut>().ok())
    .flat_map(|doc| {
        doc.as_table()
            .iter()
            .map(|(key, _)| key.to_string())
            .collect::<Vec<_>>()
    })
    .collect()
}

/// 把 `source`（Codex 的实时 config.toml）里用户自己的根级设置并进 `target`（#2771）。
///
/// 托管供应商每次都按网关重新生成、断开时还会删掉，用户写在实时配置里的根级设置
/// （`model_instructions_file` 等）以前接入 / 重写 / 退出还原后就没了。这里只搬根级的值和
/// `[projects]` 里缺的条目（与 `preserve_live_nonprovider_settings` 一样不改已有项目的信任级别）；
/// 其它表（MCP、插件、features 等）由写盘时的保留逻辑负责。网关托管 / 路由相关的键与通用配置里的键不搬。
///
/// `overwrite`：`target` 已有同名键时是否以 `source` 为准。没有改动或任一边解析不了时返回 None。
fn carry_codex_user_root_settings(
    target: &str,
    source: &str,
    common_keys: &std::collections::HashSet<String>,
    overwrite: bool,
) -> Option<String> {
    let mut target = target.parse::<toml_edit::DocumentMut>().ok()?;
    let source = crate::relay_config::normalize_config_text(source)
        .parse::<toml_edit::DocumentMut>()
        .ok()?;
    let mut changed = false;
    for (key, item) in source.as_table().iter() {
        if key == "projects" {
            let Some(projects) = item.as_table_like() else {
                continue;
            };
            if target
                .get("projects")
                .and_then(toml_edit::Item::as_table_like)
                .is_none()
            {
                target["projects"] = toml_edit::table();
            }
            let Some(target_projects) = target["projects"].as_table_like_mut() else {
                continue;
            };
            for (path, project) in projects.iter() {
                if target_projects.get(path).is_none() {
                    target_projects.insert(path, project.clone());
                    changed = true;
                }
            }
            if target_projects.is_empty() {
                target.remove("projects");
            }
            continue;
        }
        let Some(value) = item.as_value() else {
            continue;
        };
        if !codex_user_root_key(key, common_keys) {
            continue;
        }
        let differs = match target.get(key).and_then(toml_edit::Item::as_value) {
            None => target.get(key).is_none(),
            Some(existing) => overwrite && existing.to_string().trim() != value.to_string().trim(),
        };
        if differs {
            let mut value = value.clone();
            value.decor_mut().clear();
            target[key] = toml_edit::Item::Value(value);
            changed = true;
        }
    }
    changed.then(|| target.to_string())
}

fn legacy_codex_config_paths(before: Option<&str>, current: Option<&str>) -> Vec<KeyPath> {
    let (Ok(before), Ok(current)) = (stash::toml_value(before), stash::toml_value(current)) else {
        return Vec::new();
    };
    stash::changed_paths(&before, &current)
        .into_iter()
        .filter(|path| {
            path.first().is_some_and(|key| {
                key == "model_providers" || CODEX_GATEWAY_KEYS.contains(&key.as_str())
            })
        })
        .collect()
}

/// 断开时还原 Codex 的实时文件（只在接入时存过副本的情况下）。`live` 是切回直连之前的实时文件。
///
/// - config.toml：只把网关改过的键改回接入前的值，其余（例如接入期间加的 MCP）照当前的留着；
/// - auth.json：只处理网关改过、之后 Codex 没再动过的键（Codex 刷新过的 token、新登录的账号都保留），
///   其余照切回前的样子；接入前没有、现在也没别的内容时才删掉。
fn restore_codex_files(
    ctx: &ApplyContext,
    saved: &CodexLiveStash,
    live: &CodexLiveStash,
) -> anyhow::Result<()> {
    let _guard = crate::official_login::native_auth_write_guard(&ctx.codex_home)?;
    let config = restored_codex_config(saved, live)?;
    stash::write_or_remove(&ctx.codex_home.join(CODEX_LIVE_FILES[0]), config.as_deref())?;
    let auth = restored_codex_auth(saved, live)?;
    let auth_path = ctx.codex_home.join(CODEX_LIVE_FILES[1]);
    if !crate::native_auth::is_default_home(&ctx.codex_home) {
        return stash::write_or_remove(&auth_path, auth.as_deref());
    }
    let settings = ctx.settings.load()?;
    let previous = stash::read_optional(&auth_path)?;
    let projected = crate::native_auth::project_native_auth_with_local_login(
        &ctx.codex_home, auth.as_deref().unwrap_or("{}"), true, &settings,
    )?;
    let auth = if auth.is_some() || projected.trim() != "{}" {
        Some(projected)
    } else {
        None
    };
    if let Some(next) = auth.as_deref() {
        return crate::native_auth::write_projected_auth(
            &ctx.codex_home, crate::native_auth::selection_account_ref(&settings), previous.as_deref(), next,
        );
    }
    anyhow::ensure!(stash::read_optional(&auth_path)? == previous, "原生登录已更新，请重试");
    stash::write_or_remove(&auth_path, None)
}

fn restored_codex_config(
    saved: &CodexLiveStash,
    live: &CodexLiveStash,
) -> anyhow::Result<Option<String>> {
    let config_paths = match &saved.config_changed {
        Some(changed) => changed.iter().map(|key| key.path.clone()).collect(),
        None => {
            legacy_codex_config_paths(saved.config_toml.as_deref(), live.config_toml.as_deref())
        }
    };
    stash::restore_toml(
        saved.config_toml.as_deref(),
        live.config_toml.as_deref(),
        &config_paths,
    )
    .context("还原 Codex 的 config.toml 失败")
}

fn restored_codex_auth(
    saved: &CodexLiveStash,
    live: &CodexLiveStash,
) -> anyhow::Result<Option<String>> {
    let auth_changed = match &saved.auth_changed {
        Some(changed) => changed.clone(),
        // 旧版存档：只认得出网关自己的 token（cpx-gw- 开头），把它们换回接入前的值。
        None => stash::json_value(live.auth_json.as_deref())
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, value)| {
                value.as_str().is_some_and(|text| {
                    text.starts_with(crate::gateway::store::CLIENT_TOKEN_PREFIX)
                })
            })
            .map(|(key, value)| ChangedKey {
                path: vec![key],
                written: Some(value),
            })
            .collect(),
    };
    stash::restore_json(
        saved.auth_json.as_deref(),
        live.auth_json.as_deref(),
        &auth_changed,
        |key, _, now| stash::value_at(now, &key.path) != key.written.as_ref(),
    )
    .context("还原 Codex 的 auth.json 失败")
}

/// 只计算有实时存档的 Codex 还原结果，不调用会写应用状态、目录和迁移记录的供应商切换。
/// 借出的登录须由调用方先在隔离副本里收回；没有可精确投影的存档时返回 None。
pub(crate) fn preview_codex_stashed_restore(
    ctx: &ApplyContext,
    binding: &AgentBinding,
) -> anyhow::Result<Option<Vec<(PathBuf, Option<String>)>>> {
    let settings = ctx.settings.load()?;
    let live = capture_codex_live(ctx);
    if settings.active_relay_id != CODEX_GATEWAY_RELAY_ID
        || taken_over(ctx, &ToolId::Codex).is_some()
    {
        return Ok(Some(vec![(
            ctx.codex_home.join(CODEX_LIVE_FILES[1]),
            live.auth_json,
        )]));
    }
    let Some(saved) = stash::load_stash::<CodexLiveStash>(&codex_stash_path(ctx)) else {
        return Ok(None);
    };
    if !settings.relay_profiles_enabled {
        bail!("Codex 的供应商配置总开关已关闭");
    }
    let previous = binding.restore.codex_previous_relay_id.trim();
    let target = settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == previous && profile.id != CODEX_GATEWAY_RELAY_ID)
        .or_else(|| {
            settings
                .relay_profiles
                .iter()
                .find(|profile| profile.id != CODEX_GATEWAY_RELAY_ID)
        })
        .context("Codex 没有可切回的直连供应商")?;
    if settings
        .aggregate_relay_profiles
        .iter()
        .any(|profile| profile.id == previous)
        || target.relay_mode == RelayMode::Aggregate
    {
        return Ok(None);
    }
    Ok(Some(vec![
        (
            ctx.codex_home.join(CODEX_LIVE_FILES[0]),
            restored_codex_config(&saved, &live)?,
        ),
        (
            ctx.codex_home.join(CODEX_LIVE_FILES[1]),
            restored_codex_auth(&saved, &live)?,
        ),
    ]))
}

/// 存档投影给不出逐项结果时（没存档、或要切回聚合供应商）：在隔离副本里跑真实的
/// [`restore_codex`]，把断开后的实时文件读回来。预览与真实断开走同一份逻辑，
/// 看到什么就是断开会写什么；只在 `ctx` 指向隔离副本时使用。
pub(crate) fn preview_codex_disconnect_apply(
    ctx: &ApplyContext,
    binding: &AgentBinding,
) -> anyhow::Result<Vec<(PathBuf, Option<String>)>> {
    restore_codex(ctx, binding, false)?;
    CODEX_LIVE_FILES
        .iter()
        .map(|name| {
            let path = ctx.codex_home.join(name);
            stash::read_optional(&path).map(|text| (path, text))
        })
        .collect()
}

/// 把托管供应商放进直连模式的列表并切过去（已经在用时只刷新它的配置）。
///
/// 实时配置被别的工具改过、与直连模式的记录对不上（直连模式里切换会弹「实时配置冲突」）时，
/// 不往上一个供应商回填，先把实时文件原样存下来再切；断开时原样写回。
fn validate_codex_model(
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    binding: &AgentBinding,
) -> anyhow::Result<()> {
    let logical_default = binding_default_model(gateway, binding);
    let transport_default = route::codex_transport_model(&logical_default);
    if crate::relay_config::sanitize_relay_model_name(&logical_default).is_none()
        || crate::relay_config::sanitize_relay_model_name(&transport_default).is_none()
    {
        bail!("默认模型无法写入 Codex 配置：模型 ID 过长或包含不支持的内容");
    }
    if !settings.relay_profiles_enabled {
        bail!("Codex 的供应商配置总开关已关闭，无法接入本地服务：请在 Codex++ 的「供应商列表」里打开「配置切换」");
    }
    Ok(())
}

fn live_custom_supports_websockets(live_config: Option<&str>) -> Option<bool> {
    let doc = live_config?.parse::<toml_edit::DocumentMut>().ok()?;
    doc.get("model_providers")
        .and_then(|providers| providers.get("custom"))
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|table| table.get("supports_websockets"))
        .and_then(toml_edit::Item::as_bool)
}

fn apply_managed_codex_websocket_flag(
    contents: &str,
    live_supports_websockets: Option<bool>,
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    force_enable: bool,
) -> anyhow::Result<String> {
    let desired = if force_enable {
        Some(true)
    } else if live_supports_websockets == Some(false) {
        // 常规写入/刷新永不覆盖用户在 live config.toml 里显式写下的 `supports_websockets = false`。
        Some(false)
    } else if gateway.responses_websocket
        && crate::protocol_proxy::websocket_protocol_pool_compatible(settings, gateway)
    {
        Some(true)
    } else {
        None
    };
    let mut doc = contents
        .parse::<toml_edit::DocumentMut>()
        .context("托管供应商配置不是合法 TOML")?;
    if let Some(table) = doc
        .get_mut("model_providers")
        .and_then(toml_edit::Item::as_table_like_mut)
        .and_then(|providers| providers.get_mut("custom"))
        .and_then(toml_edit::Item::as_table_like_mut)
    {
        match desired {
            Some(flag) => {
                table.insert("supports_websockets", toml_edit::value(flag));
            }
            None => {
                table.remove("supports_websockets");
            }
        }
    }
    Ok(doc.to_string())
}

fn write_codex(
    ctx: &ApplyContext,
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    reapply: bool,
) -> anyhow::Result<bool> {
    write_codex_with_websocket_override(ctx, gateway, binding, reapply, false)
}

fn write_codex_with_websocket_override(
    ctx: &ApplyContext,
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    reapply: bool,
    force_enable_websocket: bool,
) -> anyhow::Result<bool> {
    let mut settings = ctx.settings.load()?;
    validate_codex_model(&settings, gateway, binding)?;
    let connection_before = codex_connection_state(&ctx.codex_home)?;
    let live_config = std::fs::read_to_string(ctx.codex_home.join(CODEX_LIVE_FILES[0])).ok();
    let live_supports_websockets = live_custom_supports_websockets(live_config.as_deref());
    // Codex 在 WSL 里运行：网关额外监听 WSL 网卡，地址写成它（#2773）；拿不到时保持回环。
    let wsl_host = crate::wsl_network::codex_gateway_wsl_host(&ctx.codex_home, ctx.port).address();
    // Codex 自己没登录、池里有网关登录的 ChatGPT 账号：借给 Codex，让它以官方身份接入。
    // WSL 模式下不用官方身份（见 [`codex_gateway_profile_on`]），也就不借。
    let signed_in = reconcile_codex_sign_in(ctx, gateway, &mut settings)?;
    let lend = (!signed_in
        && wsl_host.is_none()
        && crate::native_auth::selection_allows_auto_lend(&settings))
        .then(|| lendable_login(gateway).map(|provider| provider.relay.id.clone()))
        .flatten();
    let mut profile = codex_gateway_profile_on(
        gateway,
        binding,
        ctx.port,
        wsl_host,
        signed_in || lend.is_some(),
    )?;
    profile.config_contents = apply_managed_codex_websocket_flag(
        &profile.config_contents,
        live_supports_websockets,
        &settings,
        gateway,
        force_enable_websocket,
    )?;
    // 用户写在实时配置里、与路由无关的根级设置跟着托管供应商走（#2771）：
    // 刚接入时来自上一个供应商写下的配置，已在网关上时来自用户之后的改动。
    if let Some(live) = live_config.as_deref()
        && let Some(carried) = carry_codex_user_root_settings(
            &profile.config_contents,
            live,
            &codex_common_root_keys(&settings),
            false,
        )
    {
        profile.config_contents = carried;
    }
    match settings
        .relay_profiles
        .iter_mut()
        .find(|item| item.id == CODEX_GATEWAY_RELAY_ID)
    {
        Some(existing) => *existing = profile,
        None => settings.relay_profiles.push(profile),
    }
    let previous = std::mem::replace(
        &mut settings.active_relay_id,
        CODEX_GATEWAY_RELAY_ID.to_string(),
    );
    let switching_in = previous != CODEX_GATEWAY_RELAY_ID;
    let live = capture_codex_live(ctx);
    let switched = crate::relay_switch::switch_relay_profile_in_home(
        &ctx.settings,
        &ctx.codex_home,
        settings.clone(),
        &previous,
    );
    match switched {
        Ok(_) => {
            if switching_in {
                // 直连模式能从自己的记录还原，不需要原样副本；清掉以前留下的。
                stash::remove_stash(&codex_stash_path(ctx));
            } else if let Some(mut saved) =
                stash::load_stash::<CodexLiveStash>(&codex_stash_path(ctx))
                && saved.config_changed.is_some()
            {
                // 接入时存过副本：这次重写改到的键也记上，断开时一起改回去。
                saved.record_write(&live, &capture_codex_live(ctx));
                stash::save_stash(&codex_stash_path(ctx), &saved)?;
            }
        }
        Err(error)
            if switching_in
                && error
                    .downcast_ref::<crate::relay_switch::LiveEndpointConflict>()
                    .is_some() =>
        {
            // 实时 endpoint 被改过或缺失（#2666、#3222）：回填不了接入前的供应商，但不该挡住接入。
            // 先存接入前的原文（还没记改了哪些键：万一切换中途退出，还原时按已知的网关键兜底）。
            stash::save_stash(&codex_stash_path(ctx), &live)?;
            crate::relay_switch::switch_relay_profile_in_home_resolving_conflict(
                &ctx.settings,
                &ctx.codex_home,
                settings,
                &previous,
                crate::relay_switch::LiveConflictResolution::DiscardLiveChanges,
            )
            .context("把 Codex 切到本地服务失败")?;
            let mut saved = live.clone();
            saved.record_write(&live, &capture_codex_live(ctx));
            stash::save_stash(&codex_stash_path(ctx), &saved)?;
        }
        Err(error) => return Err(error.context("把 Codex 切到本地服务失败")),
    }
    // 切换时回填上一个供应商用的还是借之前的 auth.json；切过去之后再写入借来的登录。
    if let Some(provider_id) = lend {
        lend_login_to_codex(ctx, &provider_id)?;
    }
    Ok(reapply || switching_in || connection_before != codex_connection_state(&ctx.codex_home)?)
}

fn codex_connection_state(
    home: &std::path::Path,
) -> anyhow::Result<(Option<Result<toml::Value, String>>, Option<Result<Value, String>>)> {
    // 损坏的外部配置也可能由重新接入修复；保留原文作为比较值，不能让解析失败阻止修复。
    let config = stash::read_optional(&home.join("config.toml"))?
        .map(|text| text.parse::<toml::Value>().map_err(|_| text))
        .map(|parsed| parsed.map(|config| {
            let mut connection = toml::map::Map::new();
            for key in ["model_provider", "openai_base_url", "chatgpt_base_url"] {
                if let Some(value) = config.get(key) {
                    connection.insert(key.to_string(), value.clone());
                }
            }
            let provider = config
                .get("model_provider")
                .and_then(toml::Value::as_str)
                .unwrap_or("openai");
            let provider = if provider == "openai" { "custom" } else { provider };
            if let Some(table) = config.get("model_providers").and_then(|item| item.get(provider)) {
                let mut selected = toml::map::Map::new();
                for key in [
                    "base_url",
                    "wire_api",
                    "requires_openai_auth",
                    "experimental_bearer_token",
                    "env_key",
                    "supports_websockets",
                ] {
                    if let Some(value) = table.get(key) {
                        selected.insert(key.to_string(), value.clone());
                    }
                }
                connection.insert("provider".to_string(), toml::Value::Table(selected));
            }
            toml::Value::Table(connection)
        }));
    let auth = stash::read_optional(&home.join("auth.json"))?
        .map(|text| serde_json::from_str::<Value>(&text).map_err(|_| text))
        .map(|parsed| parsed.map(|auth| serde_json::json!({
            "OPENAI_API_KEY": auth.get("OPENAI_API_KEY"),
            "auth_mode": auth.get("auth_mode"),
            "tokens": auth.get("tokens")
        })));
    Ok((config, auth))
}

/// 用户主动点击「同步 Codex WebSocket 配置」时调用：
/// 校验 Codex 已接入网关、WebSocket 开关已开启且协议池均为原生 Responses，
/// 然后把托管的 `[model_providers.custom].supports_websockets = true` 写入配置（显式覆盖缺失或 `false`）
/// 并在连接状态变化时发布连接代际。
pub fn force_enable_codex_websocket(ctx: &ApplyContext) -> anyhow::Result<bool> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let raw_gateway = ctx.gateway.load()?;
    let binding = raw_gateway
        .binding(&ToolId::Codex)
        .filter(|binding| binding.enabled)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Codex 尚未接入本地服务，无法同步 WebSocket 配置"))?;
    if taken_over(ctx, &ToolId::Codex).is_some() {
        bail!("Codex 配置已被外部修改，请先重新接入本地服务");
    }
    if !raw_gateway.responses_websocket {
        bail!("请先打开「Codex 用 WebSocket 连接」开关");
    }
    let settings = ctx.settings.load()?;
    if !crate::protocol_proxy::websocket_protocol_pool_compatible(&settings, &raw_gateway) {
        bail!("当前包含非原生 Responses 协议的供应商，无法为 Codex 启用 WebSocket");
    }
    let gateway = raw_gateway
        .with_extension_providers()
        .into_agent_scope(&ToolId::Codex);
    let changed = write_codex_with_websocket_override(ctx, &gateway, &binding, false, true)?;
    if changed {
        crate::gateway::connection_generation::publish(&ctx.codex_home)?;
    }
    Ok(changed)
}

/// 开启（或更新）一个 Agent 的网关绑定，并把它的配置指向网关。
///
/// 已经开着时只更新绑定与配置，开启前记下的「恢复现场」保持不变。
pub fn enable_binding(
    ctx: &ApplyContext,
    agent: &ToolId,
    binding: AgentBinding,
) -> anyhow::Result<GatewaySettings> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let (gateway, changed) = enable_binding_inner(ctx, agent, binding)?;
    if changed {
        crate::gateway::connection_generation::publish(&ctx.codex_home)?;
    }
    Ok(gateway)
}

/// 返回连接是否变化，由调用方在 helper 成功启动后发布连接代际。
pub fn enable_binding_deferred(
    ctx: &ApplyContext,
    agent: &ToolId,
    binding: AgentBinding,
) -> anyhow::Result<(GatewaySettings, bool)> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    enable_binding_inner(ctx, agent, binding)
}

/// 只在保存时兼容旧选择器传入的字符串。已落盘的目标不按变化后的供应商池重新解释。
fn strict_target_for_save(
    gateway: &GatewaySettings,
    model: &str,
    target: Option<MemoryTarget>,
    previous: Option<(&str, Option<&MemoryTarget>)>,
) -> Option<MemoryTarget> {
    let (slug, _) = crate::model_suffix::parse_model_suffix(model.trim());
    if slug.is_empty() {
        return None;
    }
    let retained = previous.filter(|(old, _)| crate::model_suffix::parse_model_suffix(old.trim()).0 == slug);
    if let Some(mut target) = target {
        if let MemoryTarget::Provider { selection, reselect } = &mut target {
            if !*reselect && let Some((_, Some(old @ MemoryTarget::Provider { selection, .. }))) = retained
                && selection.provider_removed
            {
                return Some(old.clone());
            }
            *reselect = false;
            selection.upstream_model = selection.upstream_model_name();
        }
        return Some(target);
    }
    if let Some((_, retained)) = retained {
        return retained.cloned();
    }
    if slug.starts_with(GROUP_MODEL_PREFIX) {
        return Some(MemoryTarget::Group);
    }
    let Some((id, upstream)) = slug.split_once('/') else {
        return Some(MemoryTarget::Auto);
    };
    let provider = gateway.provider(id)?;
    Some(MemoryTarget::Provider {
        selection: DefaultModelSelection {
            provider_id: id.to_owned(),
            upstream_model: upstream.to_owned(),
            provider_source: provider.source.clone(),
            provider_removed: false,
        },
        reselect: false,
    })
}

fn enable_binding_inner(
    ctx: &ApplyContext,
    agent: &ToolId,
    mut binding: AgentBinding,
) -> anyhow::Result<(GatewaySettings, bool)> {
    let gateway = ctx.gateway.load()?;
    // 原生 ID 绑定按模型单独保存；旧版界面或未刷新的草稿不能清掉、复活或替换账号。
    binding.native_model_defaults = gateway
        .binding(agent)
        .map(|current| current.native_model_defaults.clone())
        .unwrap_or_default();
    // 路由组按 Agent 各自一份（#2972）：检查默认模型能不能路由时只看这个 Agent 的。
    ensure_routable(&gateway.for_agent(agent), &binding)?;
    if *agent == ToolId::Codex {
        validate_codex_model(&ctx.settings.load()?, &gateway.for_agent(agent), &binding)?;
    }
    let previous = gateway.binding(agent).cloned();
    binding.claude_auto_mode_target = strict_target_for_save(
        &gateway,
        &binding.claude_auto_mode_model,
        binding.claude_auto_mode_target.take(),
        previous.as_ref().map(|old| (old.claude_auto_mode_model.as_str(), old.claude_auto_mode_target.as_ref())),
    );
    binding.memory_extract_target = strict_target_for_save(
        &gateway,
        &binding.memory_extract_model,
        binding.memory_extract_target.take(),
        previous.as_ref().map(|old| (old.memory_extract_model.as_str(), old.memory_extract_target.as_ref())),
    );
    binding.memory_consolidation_target = strict_target_for_save(
        &gateway,
        &binding.memory_consolidation_model,
        binding.memory_consolidation_target.take(),
        previous.as_ref().map(|old| (old.memory_consolidation_model.as_str(), old.memory_consolidation_target.as_ref())),
    );
    binding.token = previous
        .as_ref()
        .map(|previous| previous.token.clone())
        .filter(|token| !token.trim().is_empty())
        .unwrap_or_else(|| new_client_token(agent));
    // 更新版本写的未知字段：界面传回的绑定里没有的，沿用原来的。
    if let Some(previous) = &previous {
        for (key, value) in &previous.extra {
            binding
                .extra
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
    }
    // 选择记录由后端维护，不接受界面传回的历史覆盖。
    binding.model_selections = previous
        .as_ref()
        .map(|previous| previous.model_selections.clone())
        .unwrap_or_default();
    binding.known_models = previous.as_ref().map(|binding| binding.known_models.clone()).unwrap_or_default();
    if let Some(selection) = &mut binding.default_model_selection {
        selection.upstream_model = selection.upstream_model_name();
    }
    if let Some(previous) = &previous
        && let Some(selection) = &previous.default_model_selection
        && selection.model_name().eq_ignore_ascii_case(
            &crate::model_suffix::parse_model_suffix(previous.model.trim()).0,
        )
    {
        record_model_selection(&mut binding, selection)?;
    }
    if let Some(selection) = binding.default_model_selection.clone()
        && selection.model_name().eq_ignore_ascii_case(
            &crate::model_suffix::parse_model_suffix(binding.model.trim()).0,
        )
    {
        record_model_selection(&mut binding, &selection)?;
    }
    let (selected_model, _) = crate::model_suffix::parse_model_suffix(binding.model.trim());
    let unchanged = previous.as_ref().is_some_and(|previous| {
        let (previous_model, _) =
            crate::model_suffix::parse_model_suffix(previous.model.trim());
        previous_model.eq_ignore_ascii_case(&selected_model)
            && previous.default_model_selection == binding.default_model_selection
    });
    let gateway_with_extensions = gateway.clone().with_extension_providers().into_agent_scope(agent);
    let model_to_check = if unchanged {
        binding_default_model(&gateway_with_extensions, &binding)
    } else {
        selected_model
    };
    route::check_selected_default(&gateway_with_extensions, &binding, &model_to_check)?;
    binding.restore = match previous.filter(|previous| previous.enabled) {
        Some(previous) => previous.restore,
        None => {
            let mut restore = crate::gateway::store::GatewayRestoreState::default();
            if *agent == ToolId::Claude {
                let current = claude::current_provider_id(&ctx.claude)?;
                if current != GATEWAY_PROVIDER_ID {
                    restore.claude_previous_provider_id = current;
                }
            }
            if *agent == ToolId::Codex {
                restore.codex_previous_relay_id = codex_active_relay_id(ctx)?;
            }
            restore
        }
    };
    binding.enabled = true;
    binding.restore.applied_port = Some(ctx.port);
    binding.restore.restored_endpoint = None;
    let previous = gateway.binding(agent).cloned();
    let (_, staged) = ctx.gateway.update(|latest| {
        if latest.binding(agent) != previous.as_ref() {
            bail!("Agent 接入设置已变化，请重新保存");
        }
        let mut staged = previous.clone().unwrap_or_default();
        staged.model_selections = binding.model_selections.clone();
        if !staged.model_selections.is_empty() {
            latest.bindings.insert(agent.as_str().to_string(), staged.clone());
            Ok(Some(staged))
        } else {
            Ok(previous.clone())
        }
    })?;
    let (snapshot, changed) = write_agent_config(ctx, agent, &mut binding, false)?;
    if let Some(snapshot) = snapshot
        && binding.restore.claude_previous_provider_id.is_empty()
    {
        binding.restore.claude_previous_provider_id = snapshot;
    }
    // 写配置时可能改过 gateway.json（借出账号等），以最新的为准再写绑定（带锁，不盖掉同时刷新的 token）。
    let (gateway, ()) = ctx.gateway.update(|gateway| {
        if gateway.binding(agent) != staged.as_ref() {
            bail!("Agent 接入设置已变化，请重新保存");
        }
        gateway.bindings.insert(agent.as_str().to_string(), binding);
        Ok(())
    })?;
    Ok((gateway, changed))
}

/// 令牌轮换与配置重写必须串行，避免覆盖正在保存的绑定。
pub fn rotate_binding_token(ctx: &ApplyContext, agent: &ToolId) -> anyhow::Result<(GatewaySettings, bool)> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let (gateway, binding) = ctx.gateway.update(|gateway| {
        let Some(binding) = gateway.bindings.get_mut(agent.as_str()) else {
            bail!("还没有配置本地服务绑定");
        };
        binding.token = new_client_token(agent);
        Ok(binding.clone())
    })?;
    if binding.enabled {
        enable_binding_inner(ctx, agent, binding)
    } else {
        Ok((gateway, false))
    }
}

/// 清除历史选择，保留当前有效的默认选择。
pub fn reset_model_selections(
    store: &GatewayStore,
    agent: &ToolId,
) -> anyhow::Result<GatewaySettings> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let (gateway, ()) = store.update(|gateway| {
        let runtime = gateway.clone().with_extension_providers().into_agent_scope(agent);
        let Some(binding) = gateway.bindings.get_mut(agent.as_str()) else {
            bail!("还没有配置本地服务绑定");
        };
        binding.model_selections.clear();
        if binding.default_model_selection.as_ref().is_some_and(|selection| {
            selection.provider_removed
                || route::check_selected_default(&runtime, binding, &selection.model_name()).is_err()
        }) {
            binding.default_model_selection = None;
            binding.model.clear();
        }
        Ok(())
    })?;
    Ok(gateway)
}

fn record_model_selection(
    binding: &mut AgentBinding,
    selection: &crate::gateway::store::DefaultModelSelection,
) -> anyhow::Result<()> {
    let mut selection = selection.clone();
    selection.upstream_model = selection.upstream_model_name();
    if let Some(existing) = binding
        .model_selections
        .iter()
        .find(|existing| existing.model_name().eq_ignore_ascii_case(&selection.model_name()))
    {
        let mut existing = existing.clone();
        existing.upstream_model = existing.upstream_model_name();
        if existing != selection {
            if existing.provider_removed && !selection.provider_removed {
                bail!(
                    "模型 {} 对应的原供应商已删除，请先重置历史模型选择，再重新选择",
                    selection.model_name()
                );
            }
            bail!("模型 {} 的原供应商身份已失效，请先重置历史模型选择，再重新选择", selection.model_name());
        }
    } else {
        binding.model_selections.push(selection);
    }
    Ok(())
}

/// 关闭一个 Agent 的网关绑定，把它的配置恢复成直连。绑定本身（目标、模型）保留，方便再次开启。
pub fn disable_binding(
    ctx: &ApplyContext,
    settings: &BackendSettings,
    agent: &ToolId,
) -> anyhow::Result<GatewaySettings> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let gateway = match ctx.gateway.load() {
        Ok(gateway) => gateway,
        // gateway.json 读不出来（例如损坏），但 Agent 还指向网关：照样还原，不碰 gateway.json。
        Err(error) if agent_points_at_gateway(ctx, agent) => {
            restore_agent(ctx, settings, agent, &AgentBinding::default(), false)
                .with_context(|| format!("本地服务状态读取失败（{error:#}），按直连还原也失败"))?;
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "gateway.disable_without_store",
                serde_json::json!({ "agent": agent.as_str(), "message": format!("{error:#}") }),
            );
            return Ok(GatewaySettings::default());
        }
        Err(error) => return Err(error),
    };
    // 没有绑定（例如降级后又升级、gateway.json 被换过），但 Agent 还停在网关上：照样还原，
    // 否则界面一直显示「被网关接管」却断不开。
    let binding = match gateway.bindings.get(agent.as_str()) {
        Some(binding) => binding.clone(),
        None if agent_points_at_gateway(ctx, agent) => AgentBinding::default(),
        None => return Ok(gateway),
    };
    restore_agent(ctx, settings, agent, &binding, false)?;
    // 恢复时可能改过 gateway.json（收回借出的账号等），以最新的为准。
    let (gateway, ()) = ctx.gateway.update(|gateway| {
        if let Some(binding) = gateway.bindings.get_mut(agent.as_str()) {
            binding.enabled = false;
            binding.restore = Default::default();
        }
        Ok(())
    })?;
    Ok(gateway)
}

/// 还原一个 Agent 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreOutcome {
    /// 改回了接入前的样子（或本来就不用改）。
    Restored,
    /// 配置已经被别的工具改走：没写 Agent 的文件，只清掉了网关自己的记录，绑定该关掉。
    TakenOver,
}

/// 把一个 Agent 的配置还原成接入网关前的样子。
///
/// Codex++ 的记录里它还接在网关上、配置却已经指向别处（用户用别的工具改过）时，写回存档
/// 会盖掉用户的新选择：这时不写 Agent 的文件，只丢掉存档和网关自己的记录。
fn restore_agent(
    ctx: &ApplyContext,
    settings: &BackendSettings,
    agent: &ToolId,
    binding: &AgentBinding,
    update_recovery: bool,
) -> anyhow::Result<RestoreOutcome> {
    if let Some(found) = taken_over(ctx, agent) {
        forget_gateway(ctx, agent, binding)?;
        log_taken_over("gateway.restore_skipped_taken_over", agent, &found);
        return Ok(RestoreOutcome::TakenOver);
    }
    match agent {
        ToolId::Claude => restore_claude(ctx, binding),
        ToolId::Grok => restore_grok(ctx, settings),
        ToolId::Codex => restore_codex(ctx, binding, update_recovery),
        other => match agents::spec(other.as_str()) {
            Some(spec) => agents::connect::restore(ctx, spec),
            None => Ok(()),
        },
    }?;
    Ok(RestoreOutcome::Restored)
}

/// Codex++ 的记录里这个 Agent 还接在网关上（Codex：直连模式当前是托管供应商；Claude：当前是
/// 网关供应商；Grok：接入时的存档还在，没还原过）。旧版接入、没有存档的 Grok 认不出，按没接算。
fn recorded_on_gateway(ctx: &ApplyContext, agent: &ToolId) -> bool {
    match agent {
        ToolId::Grok => grok_stash_path(ctx).exists(),
        ToolId::Codex | ToolId::Claude => agent_points_at_gateway(ctx, agent),
        other => agents::spec(other.as_str()).is_some_and(|spec| agents::connect::recorded(ctx, spec)),
    }
}

/// 记录上接在网关、配置却已经指向别处：被别的工具接管了。
fn taken_over(ctx: &ApplyContext, agent: &ToolId) -> Option<Drift> {
    if !recorded_on_gateway(ctx, agent) {
        return None;
    }
    drift::check(ctx, agent)
}

/// Agent 配置现在连的地址；还指向网关时为 None。
fn live_endpoint(ctx: &ApplyContext, agent: &ToolId) -> Option<String> {
    drift::check(ctx, agent).map(|found| found.endpoint)
}

/// 两个地址算同一个：相同，或都是 Codex++ 自己的本地代理（之间换过端口、启动时重写过也算）。
fn same_endpoint(left: &str, right: &str) -> bool {
    left.trim_end_matches('/') == right.trim_end_matches('/')
        || (crate::protocol_proxy::is_managed_protocol_proxy_base_url(left)
            && crate::protocol_proxy::is_managed_protocol_proxy_base_url(right))
}

/// 只记认得出的工具名，不记地址（地址里可能带凭据）。
fn log_taken_over(event: &str, agent: &ToolId, found: &Drift) {
    let _ = crate::diagnostic_log::append_diagnostic_log(
        event,
        serde_json::json!({ "agent": agent.as_str(), "by": found.by }),
    );
}

/// Agent 已被别的工具接管时的断开：不写 Agent 的配置文件，只清掉网关自己的记录与存档。
fn forget_gateway(
    ctx: &ApplyContext,
    agent: &ToolId,
    binding: &AgentBinding,
) -> anyhow::Result<()> {
    match agent {
        ToolId::Claude => {
            if claude::current_provider_id(&ctx.claude)? == GATEWAY_PROVIDER_ID {
                claude::forget_current(&ctx.claude)?;
            }
            if claude::load(&ctx.claude)?
                .providers
                .iter()
                .any(|provider| provider.id == GATEWAY_PROVIDER_ID)
            {
                claude::delete_provider(&ctx.claude, GATEWAY_PROVIDER_ID)?;
            }
            stash::remove_stash(&claude_stash_path(ctx));
        }
        ToolId::Codex => {
            // 借给 Codex 的账号照样收回：那是网关的登录，留在 Codex 里两边会抢着刷新 token。
            if ctx.gateway.load().is_ok() {
                return_lent_login(&ctx.gateway, &ctx.codex_home)?;
            }
            // 直连模式的记录改回开启前的供应商（不切换、不写 ~/.codex），删掉托管供应商。
            let mut settings = ctx.settings.load()?;
            if settings.active_relay_id == CODEX_GATEWAY_RELAY_ID {
                let previous = binding.restore.codex_previous_relay_id.trim();
                let known = |id: &str| {
                    !id.is_empty()
                        && id != CODEX_GATEWAY_RELAY_ID
                        && (settings.relay_profiles.iter().any(|item| item.id == id)
                            || settings
                                .aggregate_relay_profiles
                                .iter()
                                .any(|item| item.id == id))
                };
                settings.active_relay_id = if known(previous) {
                    previous.to_string()
                } else {
                    settings
                        .relay_profiles
                        .iter()
                        .find(|profile| profile.id != CODEX_GATEWAY_RELAY_ID)
                        .map(|profile| profile.id.clone())
                        .unwrap_or_else(crate::settings::default_active_relay_id)
                };
            }
            settings
                .relay_profiles
                .retain(|profile| profile.id != CODEX_GATEWAY_RELAY_ID);
            ctx.settings.save(&settings)?;
            stash::remove_stash(&codex_stash_path(ctx));
        }
        ToolId::Grok => stash::remove_stash(&grok_stash_path(ctx)),
        other => {
            if let Some(spec) = agents::spec(other.as_str()) {
                agents::connect::forget(ctx, spec);
            }
        }
    }
    Ok(())
}

/// Agent 的配置现在还指向网关（不看 gateway.json 里的绑定）。
pub(crate) fn agent_points_at_gateway(ctx: &ApplyContext, agent: &ToolId) -> bool {
    match agent {
        ToolId::Codex => ctx
            .settings
            .load()
            .is_ok_and(|settings| settings.active_relay_id == CODEX_GATEWAY_RELAY_ID),
        ToolId::Claude => claude::current_provider_id(&ctx.claude)
            .is_ok_and(|current| current == GATEWAY_PROVIDER_ID),
        ToolId::Grok => stash::read_optional(&ctx.grok_home.join("config.toml"))
            .ok()
            .flatten()
            .is_some_and(|text| grok_points_at_gateway(&text)),
        other => agents::spec(other.as_str())
            .is_some_and(|spec| agents::connect::points_at_gateway(ctx, spec)),
    }
}

/// 切回开启前的供应商（不在了就清掉当前供应商），删掉托管供应商；
/// 接入时存过 settings.json 的话，再把网关改过的键改回接入前的值（接入前的配置如果没存成供应商，
/// 只靠切换会丢）。用户已经在 Claude 页切走了的，只删托管供应商。
fn restore_claude(ctx: &ApplyContext, binding: &AgentBinding) -> anyhow::Result<()> {
    let payload = claude::load(&ctx.claude)?;
    let stash_path = claude_stash_path(ctx);
    if payload.current_id == GATEWAY_PROVIDER_ID {
        let live_path = ctx.claude.claude_home.join("settings.json");
        // 切回之前的样子（还指向网关）：存档没记改了哪些键时据此兜底。
        let on_gateway = stash::read_optional(&live_path)?;
        let previous = binding.restore.claude_previous_provider_id.trim();
        let can_switch_back = !previous.is_empty()
            && payload
                .providers
                .iter()
                .any(|provider| provider.id == previous);
        if can_switch_back {
            claude::switch_provider(&ctx.claude, previous)?;
        } else {
            claude::clear_current(&ctx.claude)?;
        }
        if let Some(saved) = stash::load_stash::<FileStash>(&stash_path) {
            let live = stash::read_optional(&live_path)?;
            let changed = if saved.changed.is_empty() {
                claude_fallback_changes(saved.before.as_deref(), on_gateway.as_deref())?
            } else {
                saved.changed.clone()
            };
            let restored = stash::restore_json(
                saved.before.as_deref(),
                live.as_deref(),
                &changed,
                |_, _, _| false,
            )
            .context("还原 Claude Code 的 settings.json 失败")?;
            stash::write_or_remove(&live_path, restored.as_deref())
                .context("写回 Claude Code 接入本地服务前的 settings.json 失败")?;
        }
    }
    stash::remove_stash(&stash_path);
    if payload
        .providers
        .iter()
        .any(|provider| provider.id == GATEWAY_PROVIDER_ID)
    {
        claude::delete_provider(&ctx.claude, GATEWAY_PROVIDER_ID)?;
    }
    Ok(())
}

/// 存档里没记改了哪些键（接入时存下原文后、记下改动前进程就退出了，或第二次写存档失败），
/// 配置却指向网关：按切换供应商会动的关键字段兜底，与接入前不同的改回去。
fn claude_fallback_changes(
    before: Option<&str>,
    on_gateway: Option<&str>,
) -> anyhow::Result<Vec<ChangedKey>> {
    let paths = stash::changed_paths(&stash::json_value(before)?, &stash::json_value(on_gateway)?);
    Ok(paths
        .into_iter()
        .filter(|path| match path.as_slice() {
            [env, key] if env == "env" => {
                claude::is_floor_env(key) || claude::is_exclusive_env(key)
            }
            [key] => claude::is_floor_top(key),
            _ => false,
        })
        .map(|path| ChangedKey {
            path,
            written: None,
        })
        .collect())
}

/// Codex 当前在用的直连供应商（不是托管的网关供应商时）。
fn codex_active_relay_id(ctx: &ApplyContext) -> anyhow::Result<String> {
    let active = ctx.settings.load()?.active_relay_id;
    Ok(if active == CODEX_GATEWAY_RELAY_ID {
        String::new()
    } else {
        active
    })
}

/// 切回开启前的供应商（不在了就用列表里第一个），再删掉托管供应商。
/// 用户已经在直连模式里切走了的，只删托管供应商。
fn restore_codex(
    ctx: &ApplyContext,
    binding: &AgentBinding,
    update_recovery: bool,
) -> anyhow::Result<()> {
    // 先收回借给 Codex 的账号，切回去时上一个供应商写的是它自己的 auth.json。
    // gateway.json 读不出来时没法知道借没借，跳过。
    if ctx.gateway.load().is_ok() {
        return_lent_login(&ctx.gateway, &ctx.codex_home)?;
    }
    let mut settings = ctx.settings.load()?;
    let is_managed = |profile: &RelayProfile| profile.id == CODEX_GATEWAY_RELAY_ID;
    let has_managed = settings.relay_profiles.iter().any(is_managed);
    let on_gateway = settings.active_relay_id == CODEX_GATEWAY_RELAY_ID;
    if !has_managed && !on_gateway {
        return Ok(());
    }
    if on_gateway {
        let previous = binding.restore.codex_previous_relay_id.trim();
        let exists = |id: &str| {
            !id.is_empty()
                && id != CODEX_GATEWAY_RELAY_ID
                && (settings
                    .relay_profiles
                    .iter()
                    .any(|profile| profile.id == id)
                    || settings
                        .aggregate_relay_profiles
                        .iter()
                        .any(|profile| profile.id == id))
        };
        // 切回的就是接入前的供应商时，接入期间的根级设置以切回前的为准覆盖；回退到别的供应商时
        // 只补它缺的键，不拿原供应商带进网关的值覆盖新供应商自己的设置（#2771）。
        let restoring_previous = exists(previous);
        let target = if restoring_previous {
            previous.to_string()
        } else {
            settings
                .relay_profiles
                .iter()
                .find(|profile| !is_managed(profile))
                .map(|profile| profile.id.clone())
                .context("Codex 的直连模式里没有别的供应商可切回：先在 Codex 的供应商页添加一个")?
        };
        // 切回前的实时文件：接入时存过副本的话，据此只改回网关改过的键。
        let live = capture_codex_live(ctx);
        let saved = stash::load_stash::<CodexLiveStash>(&codex_stash_path(ctx));
        let common_keys = codex_common_root_keys(&settings);
        settings.active_relay_id = target.clone();
        // 托管供应商还在列表里时按直连模式的正常流程切（会回填公共配置，接入期间加的 MCP 等不丢）；
        // 不在了（被删、或旧版留下的状态），或实时配置被别的工具改过，就不回填、实时文件先备份再切。
        let discard_live = if has_managed {
            let switch_settings = if update_recovery {
                settings_for_update_restore(ctx, &settings, &target)?
            } else {
                None
            };
            let selected = switch_settings.as_ref().unwrap_or(&settings);
            match crate::relay_switch::switch_relay_profile_in_home(
                &ctx.settings,
                &ctx.codex_home,
                selected.clone(),
                CODEX_GATEWAY_RELAY_ID,
            ) {
                Ok(_) => false,
                Err(error)
                    if error
                        .downcast_ref::<crate::relay_switch::LiveEndpointConflict>()
                        .is_some() =>
                {
                    true
                }
                Err(error) => return Err(error.context("把 Codex 切回直连失败")),
            }
        } else {
            true
        };
        if discard_live {
            crate::relay_switch::switch_relay_profile_in_home_resolving_conflict(
                &ctx.settings,
                &ctx.codex_home,
                settings,
                CODEX_GATEWAY_RELAY_ID,
                crate::relay_switch::LiveConflictResolution::DiscardLiveChanges,
            )
            .context("把 Codex 切回直连失败")?;
        }
        settings = ctx.settings.load()?;
        if let Some(saved) = saved {
            restore_codex_files(ctx, &saved, &live)?;
        } else if !discard_live && let Some(before) = live.config_toml.as_deref() {
            // 正常切回时上一个供应商按它自己的记录重写配置，接入期间用户写的根级设置
            // （#2771）会跟着托管供应商一起丢掉；以切回前的为准补回去。退出时还原、下次启动再接入
            // 走的也是这条路，不补的话重启一次就没了。存过副本的那条路只改回网关改过的键，不需要。
            let path = ctx.codex_home.join(CODEX_LIVE_FILES[0]);
            if let Some(current) = stash::read_optional(&path)?
                && let Some(carried) = carry_codex_user_root_settings(
                    &current,
                    before,
                    &common_keys,
                    restoring_previous,
                )
            {
                stash::write_or_remove(&path, Some(&carried))?;
            }
        }
        stash::remove_stash(&codex_stash_path(ctx));
    }
    // 切换会把请求里缺的供应商从磁盘补回，所以托管供应商要在切走之后单独删。
    settings
        .relay_profiles
        .retain(|profile| !is_managed(profile));
    ctx.settings.save(&settings)?;
    Ok(())
}

/// 安装前恢复时，旧版本可能保存了已经从网关账号池删除的官方账号引用。
/// 普通切换必须继续报错，更新恢复则优先保留实时登录，清除失效引用后完成直连切换。
fn settings_for_update_restore(
    ctx: &ApplyContext,
    settings: &BackendSettings,
    target: &str,
) -> anyhow::Result<Option<BackendSettings>> {
    let Some(profile) = settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == target)
    else {
        return Ok(None);
    };
    if !crate::official_login::is_official_login_profile(profile)
        || profile.official_account_ref.trim().is_empty()
        || crate::native_auth::gateway_auth_optional(profile.official_account_ref.trim())?
            .is_some()
    {
        return Ok(None);
    }
    let live_auth = std::fs::read_to_string(ctx.codex_home.join(CODEX_LIVE_FILES[1])).ok();
    let mut fallback = settings.clone();
    let target_profile = fallback
        .relay_profiles
        .iter_mut()
        .find(|candidate| candidate.id == target)
        .expect("target profile was found above");
    if let Some(live_auth) = live_auth.filter(|auth| {
        crate::official_login::official_login_from_auth_contents(auth).is_some()
    }) {
        target_profile.auth_contents = live_auth;
    } else if crate::official_login::official_login_from_auth_contents(
        &target_profile.auth_contents,
    )
    .is_none()
    {
        return Ok(None);
    }
    target_profile.official_account_ref.clear();
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "gateway.update_restore_cleared_missing_account_ref",
        serde_json::json!({ "relayId": target }),
    );
    Ok(Some(fallback))
}

/// 还原 Grok 的 config.toml：接入时存过原文的，把网关改过的键（地址、api_backend、Key、默认模型、
/// 模型别名）改回接入前的值；没有存档（旧版接入的）时重新应用 Grok 页当前选中的供应商。
/// 配置已经不指向网关（用户在 Grok 页换过）时不动。写不回去时报错，不假装成功。
fn restore_grok(ctx: &ApplyContext, settings: &BackendSettings) -> anyhow::Result<()> {
    let live_path = ctx.grok_home.join("config.toml");
    let live = stash::read_optional(&live_path)?;
    let on_gateway = live.as_deref().is_some_and(grok_points_at_gateway);
    let stash_path = grok_stash_path(ctx);
    if let Some(saved) = stash::load_stash::<FileStash>(&stash_path) {
        if on_gateway {
            let paths = if saved.changed.is_empty() {
                grok_fallback_paths(saved.before.as_deref(), live.as_deref())
                    .context("还原 Grok 的 config.toml 失败")?
            } else {
                saved.paths()
            };
            let restored = stash::restore_toml(saved.before.as_deref(), live.as_deref(), &paths)
                .context("还原 Grok 的 config.toml 失败")?;
            stash::write_or_remove(&live_path, restored.as_deref())
                .context("写回 Grok 接入本地服务前的 config.toml 失败")?;
        }
        stash::remove_stash(&stash_path);
        return Ok(());
    }
    if !on_gateway {
        return Ok(());
    }
    let profile = settings
        .tools
        .get(&ToolId::Grok)
        .and_then(crate::tools::grok::active_grok_profile)
        .filter(|profile| {
            !crate::tools::grok::parse_grok_model_list(&profile.model_list).is_empty()
        })
        .context(
            "Grok 的配置还指向网关，但没有接入前的存档，也没有可应用的 Grok 供应商：\
             请在 Grok 页添加并应用一个供应商",
        )?;
    crate::tools::grok::apply_profile_to_grok_at(&ctx.grok_home, &profile, &ctx.backup_root)?;
    Ok(())
}

/// Grok 应用供应商时会写的顶层键：默认模型、模型列表地址、各模型的配置。
const GROK_GATEWAY_KEYS: &[&str] = &["models", "endpoints", "model"];

/// 存档里没记改了哪些键、配置却指向网关（同 [`claude_fallback_changes`]）：
/// 按网关会写的键兜底，与接入前不同的改回去。
fn grok_fallback_paths(before: Option<&str>, live: Option<&str>) -> anyhow::Result<Vec<KeyPath>> {
    let paths = stash::changed_paths(&stash::toml_value(before)?, &stash::toml_value(live)?);
    Ok(paths
        .into_iter()
        .filter(|path| {
            path.first()
                .is_some_and(|key| GROK_GATEWAY_KEYS.contains(&key.as_str()))
        })
        .collect())
}

/// 用户在 Claude 供应商列表里直接切到别的供应商：网关绑定随之失效，不再尝试恢复。
pub fn note_claude_switched(store: &GatewayStore, target_id: &str) -> anyhow::Result<()> {
    if target_id == GATEWAY_PROVIDER_ID {
        return Ok(());
    }
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    store.update(|gateway| {
        if let Some(binding) = gateway.bindings.get_mut(ToolId::Claude.as_str())
            && binding.enabled
        {
            binding.enabled = false;
            binding.restore = Default::default();
        }
        Ok(())
    })?;
    Ok(())
}

/// 用户在 Grok 页直接应用了别的供应商：网关绑定随之失效。
pub fn note_grok_switched(store: &GatewayStore) -> anyhow::Result<()> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    store.update(|gateway| {
        if let Some(binding) = gateway.bindings.get_mut(ToolId::Grok.as_str())
            && binding.enabled
        {
            binding.enabled = false;
            binding.restore = Default::default();
        }
        Ok(())
    })?;
    Ok(())
}

/// 用户在 Codex 的供应商页直接切换：切到别的供应商等于断开网关；
/// 切回托管的「Codex++ 本地服务」等于重新接入（断开时它还留在列表里，没被删）。
pub fn note_codex_switched(
    store: &GatewayStore,
    target_id: &str,
    previous_id: &str,
) -> anyhow::Result<()> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    store.update(|gateway| {
        let Some(binding) = gateway.bindings.get_mut(ToolId::Codex.as_str()) else {
            return Ok(());
        };
        let connected = target_id == CODEX_GATEWAY_RELAY_ID;
        if binding.enabled == connected {
            return Ok(());
        }
        binding.enabled = connected;
        binding.restore = Default::default();
        if connected && previous_id != CODEX_GATEWAY_RELAY_ID {
            binding.restore.codex_previous_relay_id = previous_id.to_string();
        }
        Ok(())
    })?;
    Ok(())
}

/// 直连模式里切换供应商前：Codex 正被网关接管（当前是托管供应商、绑定开着）且要切到别的供应商时拦下。
pub fn codex_switch_blocked_by_gateway(settings: &SettingsStore, target_id: &str) -> bool {
    if target_id == CODEX_GATEWAY_RELAY_ID {
        return false;
    }
    let on_gateway = settings
        .load()
        .is_ok_and(|saved| saved.active_relay_id == CODEX_GATEWAY_RELAY_ID);
    on_gateway
        && GatewayStore::default()
            .load()
            .ok()
            .and_then(|gateway| {
                gateway
                    .binding(&ToolId::Codex)
                    .map(|binding| binding.enabled)
            })
            .unwrap_or(false)
}

/// Codex 开着网关时，同步托管供应商的会话身份和原生生图注册条件。
/// 不一致（登录 / 退出，或旧版配置缺少生图标记）就重写一次，端口没变也要检查。
pub fn sync_codex_identity_after_selection(ctx: &ApplyContext) -> anyhow::Result<()> {
    let changed = sync_codex_identity(ctx)?;
    // A/B 同为官方身份时配置不变，但已有线程仍需读到新的凭据代际。
    // 连接代际仅供重连，不代表运行中的原生 OAuth 已重载。
    if !changed {
        let settings = ctx.settings.load()?;
        let gateway = ctx.gateway.load()?;
        if settings.active_relay_id == CODEX_GATEWAY_RELAY_ID
            && gateway.binding(&ToolId::Codex).is_some_and(|binding| binding.enabled)
            && !crate::wsl_network::codex_runs_in_wsl(&ctx.codex_home)
            && taken_over(ctx, &ToolId::Codex).is_none()
        {
            crate::gateway::connection_generation::publish(&ctx.codex_home)?;
        } else if settings.active_relay_id != CODEX_GATEWAY_RELAY_ID
            && !crate::chatgpt_compat_apply::owns_files(&settings)
        {
            // 直连模式下外层切换「Codex 登录身份」时，同步自定义供应商的 requires_openai_auth，
            // 让自带凭据的纯 API 供应商无需切回「官方登录 + API」也能配合 ChatGPT 账号或退出登录。
            let _ = crate::native_auth::sync_direct_provider_login_declaration(&ctx.codex_home)?;
        }
    }
    Ok(())
}

pub fn sync_codex_identity(ctx: &ApplyContext) -> anyhow::Result<bool> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    // 必须与 write_agent_config / images::status 保持一致，并入拓展供应商并切到 Codex 作用域：
    // 否则拓展提供的生图模型在启动同步时会被判为不可用，反向摘掉 `x-openai-actor-authorization` 导致会话内 `image_gen` 消失。
    let gateway = ctx
        .gateway
        .load()?
        .with_extension_providers()
        .into_agent_scope(&ToolId::Codex);
    sync_codex_identity_with_gateway(ctx, &gateway)
}

#[doc(hidden)]
pub fn sync_codex_identity_with_gateway_for_test(
    ctx: &ApplyContext,
    gateway: &GatewaySettings,
) -> anyhow::Result<bool> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    sync_codex_identity_with_gateway(ctx, gateway)
}

fn sync_codex_identity_with_gateway(
    ctx: &ApplyContext,
    gateway: &GatewaySettings,
) -> anyhow::Result<bool> {
    let Some(binding) = gateway
        .binding(&ToolId::Codex)
        .filter(|binding| binding.enabled)
    else {
        return Ok(false);
    };
    let mut settings = ctx.settings.load()?;
    if settings.active_relay_id != CODEX_GATEWAY_RELAY_ID {
        return Ok(false);
    }
    if let Some(found) = taken_over(ctx, &ToolId::Codex) {
        log_taken_over(
            "gateway.identity_sync_skipped_taken_over",
            &ToolId::Codex,
            &found,
        );
        return Ok(false);
    }
    // 在 WSL 里运行时不用官方身份，只核对写进去的网关地址（#2773）。
    if crate::wsl_network::codex_runs_in_wsl(&ctx.codex_home) {
        return sync_codex_wsl_endpoint_locked(ctx);
    }
    let keeps_login =
        settings.active_relay_session_provider() == crate::settings::RelaySessionProvider::Openai;
    let can_sign_in = codex_signed_in(&ctx.codex_home)
        || (crate::native_auth::selection_allows_auto_lend(&settings)
            && lendable_login(gateway).is_some());
    let image_config_matches = if can_sign_in {
        true
    } else {
        // Codex 的 `ModelProviderInfo::uses_openai_actor_authorization()` 同时要求
        // `requires_openai_auth = false` 与 `http_headers["x-openai-actor-authorization"]`；
        // 两者缺一不可，且 config.toml 异常时应按未就绪触发重写修复而非报错中止。
        let registered = std::fs::read_to_string(ctx.codex_home.join("config.toml"))
            .ok()
            .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
            .is_some_and(|config| {
                let provider = config
                    .get("model_provider")
                    .and_then(toml_edit::Item::as_str)
                    .unwrap_or("openai");
                let Some(table) = config
                    .get("model_providers")
                    .and_then(|providers| providers.get(provider))
                else {
                    return false;
                };
                let requires_openai_auth = table
                    .get("requires_openai_auth")
                    .and_then(toml_edit::Item::as_bool);
                let has_actor_header = table
                    .get("http_headers")
                    .and_then(|headers| headers.get("x-openai-actor-authorization"))
                    .and_then(toml_edit::Item::as_str)
                    == Some("codex-plus-gateway-image-generation");
                requires_openai_auth == Some(false) && has_actor_header
            });
        registered == crate::gateway::images::targets(gateway, &ToolId::Codex, None).is_ok()
    };
    if keeps_login == can_sign_in && image_config_matches {
        release_signed_out_selection_after_native_login(ctx, &mut settings)?;
        return Ok(false);
    }
    if write_codex(ctx, gateway, &binding.clone(), false)? {
        crate::gateway::connection_generation::publish(&ctx.codex_home)?;
    }
    Ok(true)
}

/// Codex 开着网关时，写进托管供应商的网关主机要跟 Codex 的运行位置一致（#2773）：
/// 在 WSL 里运行时是 WSL 虚拟网卡地址（网卡地址每次开机可能变），否则是 `127.0.0.1`。
/// 不一致就重写一次，返回是否重写了。只有 WSL 还没启动、暂时拿不到网卡时保持现状；
/// mirrored 网络、WSL 网卡上绑定失败时 WSL 监听已不在，写过的网卡地址改回回环。
pub fn sync_codex_wsl_endpoint(ctx: &ApplyContext) -> anyhow::Result<bool> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    sync_codex_wsl_endpoint_locked(ctx)
}

fn sync_codex_wsl_endpoint_locked(ctx: &ApplyContext) -> anyhow::Result<bool> {
    let gateway = ctx
        .gateway
        .load()?
        .with_extension_providers()
        .into_agent_scope(&ToolId::Codex);
    let Some(binding) = gateway.active_binding(&ToolId::Codex).cloned() else {
        return Ok(false);
    };
    let settings = ctx.settings.load()?;
    if settings.active_relay_id != CODEX_GATEWAY_RELAY_ID {
        return Ok(false);
    }
    let written_host = settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == CODEX_GATEWAY_RELAY_ID)
        .and_then(|profile| crate::wsl_network::url_host(&profile.base_url))
        .map(str::to_string);
    let in_wsl = crate::wsl_network::codex_runs_in_wsl(&ctx.codex_home);
    // 地址对不上才看要不要识别网卡：不在 WSL 里、写的也是回环时（绝大多数情况）不做任何查询。
    if !in_wsl
        && !crate::wsl_network::codex_gateway_host_stale(
            written_host.as_deref(),
            crate::wsl_network::WslGatewayHost::Loopback(
                crate::wsl_network::LoopbackReason::CodexNotInWsl,
            ),
        )
    {
        crate::wsl_network::stop_wsl_listener();
        return Ok(false);
    }
    let wsl_host = crate::wsl_network::codex_gateway_wsl_host(&ctx.codex_home, ctx.port);
    if !crate::wsl_network::codex_gateway_host_stale(written_host.as_deref(), wsl_host) {
        return Ok(false);
    }
    if let Some(found) = taken_over(ctx, &ToolId::Codex) {
        log_taken_over(
            "gateway.wsl_endpoint_sync_skipped_taken_over",
            &ToolId::Codex,
            &found,
        );
        return Ok(false);
    }
    if write_codex(ctx, &gateway, &binding, false)? {
        crate::gateway::connection_generation::publish(&ctx.codex_home)?;
    }
    Ok(true)
}

/// 网关端口变了（例如 Windows 端口被占后换了新端口）：重写所有开着的 Agent 配置。
/// 旧版写错了配置位置的 Agent 端口没变也重写一次。
/// 某个 Agent 失败时继续其它的，只记录成功项的端口，最后返回第一个错误。
pub fn reapply_if_port_changed(ctx: &ApplyContext) -> anyhow::Result<usize> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let gateway = ctx.gateway.load()?;
    let mut changed = 0;
    let mut first_error = None;
    let agents = gateway
        .bindings
        .iter()
        .filter(|(agent, binding)| {
            binding.enabled
                && (binding.restore.applied_port != Some(ctx.port)
                    || agents::spec(agent)
                        .is_some_and(|spec| agents::connect::config_moved(ctx, spec)))
        })
        .map(|(agent, _)| ToolId::parse(agent))
        .collect::<Vec<_>>();
    for agent in agents {
        // 已被别的工具接管的不改回来（漂移检查只看是不是网关地址，不看端口，换端口不算接管）。
        if taken_over(ctx, &agent).is_some() {
            continue;
        }
        let Some(binding) = gateway.bindings.get(agent.as_str()) else {
            continue;
        };
        let mut binding = binding.clone();
        binding.restore.applied_port = Some(ctx.port);
        let result = write_agent_config(ctx, &agent, &mut binding, false).and_then(|(_, changed)| {
            // 写配置时可能改过 gateway.json：只更新本次成功项，不回写旧快照。
            ctx.gateway.update(|latest| {
                if let Some(target) = latest.bindings.get_mut(agent.as_str()) {
                    target.restore.applied_port = Some(ctx.port);
                    target.known_models.extend(binding.known_models.clone());
                }
                Ok(())
            })?;
            if changed {
                crate::gateway::connection_generation::publish(&ctx.codex_home)?;
            }
            Ok(())
        });
        match result {
            Ok(()) => changed += 1,
            Err(error) => {
                first_error
                    .get_or_insert(error.context(format!("重新接入 {} 失败", agent.as_str())));
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(changed)
}

/// 退出 Codex++（用户打开了「退出时恢复直连」，默认关）或安装更新前（`force`，不看开关）
/// 恢复所有走网关的 Agent。绑定保留为开启状态，并记下「已恢复」，下次启动时由 [`reapply_enabled`]
/// 重新指回网关。某个 Agent 还原失败时继续还原其它的，最后返回第一个错误。
pub fn restore_all_for_exit(
    ctx: &ApplyContext,
    settings: &BackendSettings,
    force: bool,
) -> anyhow::Result<()> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let gateway = ctx.gateway.load()?;
    if !force && !gateway.restore_on_exit {
        return Ok(());
    }
    restore_enabled_agents(ctx, settings, &gateway, None)
}

/// 只撤销本次更新切回直连的 Agent，保留用户改过的配置以及此前的待恢复标记。
pub struct UpdateRestore {
    ctx: ApplyContext,
    agents: Vec<ToolId>,
    restored_at_exit: bool,
}

impl UpdateRestore {
    pub fn undo(self) -> anyhow::Result<()> {
        self.undo_with_retries(None)
    }

    fn undo_with_retries(
        self,
        mut guard: Option<std::sync::MutexGuard<'_, ()>>,
    ) -> anyhow::Result<()> {
        if self.agents.is_empty() {
            return Ok(());
        }
        // 部分还原失败时第一次接回沿用原锁。遇到凭据刷新冲突，等待前先释放配置锁。
        retry_reapply_on_auth_refresh(
            || {
                let _guard = guard.take().unwrap_or_else(|| {
                    AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner())
                });
                reapply_enabled_locked(&self.ctx, Some(&self.agents), self.restored_at_exit)
            },
            30,
            Duration::from_secs(1),
        )?;
        Ok(())
    }
}

/// 安装器启动前必须全部还原成功。部分失败时在同一把配置锁内接回已切换的 Agent。
pub fn restore_for_update(ctx: &ApplyContext) -> anyhow::Result<UpdateRestore> {
    let guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let gateway = ctx.gateway.load().context("更新前读取本地服务配置失败")?;
    let mut restore = UpdateRestore {
        ctx: ctx.clone(),
        agents: Vec::new(),
        restored_at_exit: gateway.restored_at_exit,
    };
    if !gateway.any_enabled() {
        return Ok(restore);
    }
    let settings = ctx.settings.load().context("更新前读取直连设置失败")?;
    if let Err(error) = restore_enabled_agents(ctx, &settings, &gateway, Some(&mut restore.agents)) {
        if let Err(rollback) = restore.undo_with_retries(Some(guard)) {
            bail!("{error:#}；重新接入本地服务也失败：{rollback:#}");
        }
        return Err(error);
    }
    Ok(restore)
}

fn restore_enabled_agents(
    ctx: &ApplyContext,
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    mut changed: Option<&mut Vec<ToolId>>,
) -> anyhow::Result<()> {
    let mut outcomes = Vec::new();
    let mut first_error = None;
    for (agent, binding) in &gateway.bindings {
        if !binding.enabled {
            continue;
        }
        let tool = ToolId::parse(agent);
        let was_connected = changed.is_some() && agent_points_at_gateway(ctx, &tool);
        match restore_agent(ctx, settings, &tool, binding, changed.is_some()) {
            Ok(outcome) => {
                if outcome == RestoreOutcome::Restored
                    && let Some(agents) = &mut changed
                {
                    // 此前已经处于直连的绑定不属于本次更新，取消时不能强制接回。
                    if !was_connected {
                        continue;
                    }
                    agents.push(tool.clone());
                }
                outcomes.push((agent.clone(), tool, outcome));
            }
            Err(error) => {
                first_error.get_or_insert(error.context(format!("还原 {agent} 失败")));
                if let Some(agents) = &mut changed {
                    // 例如已切走托管供应商，但随后写回存档失败。
                    if was_connected && !agent_points_at_gateway(ctx, &tool) {
                        agents.push(tool);
                    }
                    break;
                }
            }
        }
    }
    if !outcomes.is_empty() {
        // 带锁读改写：只动这几个绑定和标记，不盖掉同时写进来的 token。
        ctx.gateway.update(|latest| {
            for (agent, tool, outcome) in &outcomes {
                let Some(binding) = latest.bindings.get_mut(agent) else {
                    continue;
                };
                match outcome {
                    // 记下还原后连的地址：下次启动前用户又改了的话就不再接回。
                    RestoreOutcome::Restored => {
                        binding.restore.restored_endpoint = live_endpoint(ctx, tool);
                        latest.restored_at_exit = true;
                    }
                    // 已被别的工具接管：等于用户自己断开了，绑定关掉，下次启动不再接回。
                    RestoreOutcome::TakenOver => {
                        binding.enabled = false;
                        binding.restore = Default::default();
                    }
                }
            }
            Ok(())
        })?;
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// 共享供应商或路由组变化后重写开着的 Agent 配置：Grok 的模型列表、Claude 的默认模型随池更新。
/// 不碰恢复现场；某个 Agent 写失败时继续写其它的，最后返回第一个错误。
/// 已被别的工具接管的 Agent 不重写（界面提示漂移，由用户决定要不要重新接入）。
pub fn refresh_enabled(ctx: &ApplyContext) -> anyhow::Result<usize> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let gateway = ctx.gateway.load()?;
    let mut count = 0;
    let mut first_error = None;
    for (agent, binding) in &gateway.bindings {
        if !binding.enabled {
            continue;
        }
        let agent = ToolId::parse(agent);
        if taken_over(ctx, &agent).is_some() {
            continue;
        }
        let mut published = binding.clone();
        let result = write_agent_config(ctx, &agent, &mut published, false).and_then(|(_, changed)| {
            if published.known_models != binding.known_models {
                ctx.gateway.update(|latest| {
                    if let Some(current) = latest.bindings.get_mut(agent.as_str())
                        && current.enabled && current.token == binding.token
                    {
                        current.known_models.extend(published.known_models);
                    }
                    Ok(())
                })?;
            }
            if changed {
                crate::gateway::connection_generation::publish(&ctx.codex_home)?;
            }
            Ok(())
        });
        match result {
            Ok(_) => count += 1,
            Err(error) => {
                first_error.get_or_insert(error.context(format!("刷新 {} 失败", agent.as_str())));
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(count),
    }
}

/// [`refresh_enabled`] 的结果：自己跑的返回刷新了几个 Agent，并进别人的那一轮则返回 `Coalesced`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    Refreshed(usize),
    Coalesced,
}

/// 共享供应商或路由组变化后刷新一次，但重叠的请求合并：同一时刻只有一份在跑，
/// 期间进来的请求只记一笔序号，leader 会循环补跑到覆盖最新序号为止（#3599 / #3643）。
///
/// 模型多的时候单轮较慢，请求叠起来会把 tokio 的阻塞线程池填满，
/// 每个线程都在等同一把 `AGENT_CONFIG_LOCK`（issue #3599）。合并之后重叠的调用立即返回，
/// 不再各占一个线程，CPU 只剩一份刷新的量。
pub fn refresh_enabled_coalesced(ctx: &ApplyContext) -> anyhow::Result<RefreshOutcome> {
    Ok(match REFRESH_GATE.run(|| refresh_enabled(ctx))? {
        Some(count) => RefreshOutcome::Refreshed(count),
        None => RefreshOutcome::Coalesced,
    })
}

/// 同 [`refresh_enabled_coalesced`]，但适用于需要严格返回刷新结果的保存类入口（#3643）：
/// 若此时已有 leader 在跑，则并入覆盖当前请求序号的那一轮并等待该轮结束，返回该轮的成功数或错误，
/// 既保持保存报错语义，又不再绕过闸门叠线程重复刷新。
pub fn refresh_enabled_coalesced_wait(ctx: &ApplyContext) -> anyhow::Result<usize> {
    REFRESH_GATE.run_wait(|| refresh_enabled(ctx))
}

static REFRESH_GATE: RefreshGate = RefreshGate::new();

/// 按序号追踪的单飞闸门：同一时刻只有一份 leader 在工作；
/// 无论请求是在首轮还是补跑期间到达，都会分配递增序号，leader 持续补跑到 `completed_seq >= requested_seq`。
struct RefreshGate {
    state: Mutex<RefreshGateState>,
    condvar: std::sync::Condvar,
}

struct RefreshGateState {
    running: bool,
    requested_seq: u64,
    completed_seq: u64,
    aborted_seq: u64,
    waiters: usize,
    outcomes: Vec<(u64, Result<usize, String>)>,
}

impl RefreshGate {
    const fn new() -> Self {
        Self {
            state: Mutex::new(RefreshGateState {
                running: false,
                requested_seq: 0,
                completed_seq: 0,
                aborted_seq: 0,
                waiters: 0,
                outcomes: Vec::new(),
            }),
            condvar: std::sync::Condvar::new(),
        }
    }

    /// 自己跑时返回 `Some(结果)`；已有工作在跑时登记序号，立即返回 `None`。
    fn run(&self, work: impl FnMut() -> anyhow::Result<usize>) -> anyhow::Result<Option<usize>> {
        let ticket = {
            let mut state = self.lock();
            state.requested_seq = state.requested_seq.saturating_add(1);
            if state.running {
                return Ok(None);
            }
            state.running = true;
            state.requested_seq
        };
        self.drive_leader(ticket, work).map(Some)
    }

    /// 参与同一把单飞闸门并等待覆盖自己序号的那一轮完成，返回该轮结果或错误。
    fn run_wait(&self, work: impl FnMut() -> anyhow::Result<usize>) -> anyhow::Result<usize> {
        let mut state = self.lock();
        state.requested_seq = state.requested_seq.saturating_add(1);
        let ticket = state.requested_seq;
        if !state.running {
            state.running = true;
            drop(state);
            return self.drive_leader(ticket, work);
        }
        state.waiters += 1;
        while state.completed_seq < ticket && state.aborted_seq < ticket {
            if !state.running {
                // 上一个 leader 退出但尚未覆盖到本序号：接棒成为新 leader。
                state.waiters -= 1;
                state.running = true;
                drop(state);
                return self.drive_leader(ticket, work);
            }
            state = self
                .condvar
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
        state.waiters -= 1;
        let outcome = if state.aborted_seq >= ticket {
            Err(anyhow::anyhow!("刷新任务异常中断"))
        } else {
            match state
                .outcomes
                .iter()
                .find(|(covered, _)| *covered >= ticket)
                .map(|(_, outcome)| outcome)
            {
                Some(Ok(count)) => Ok(*count),
                Some(Err(message)) => Err(anyhow::anyhow!("{message}")),
                None => Ok(0),
            }
        };
        if state.waiters == 0 && !state.running {
            state.outcomes.clear();
        }
        outcome
    }

    fn drive_leader(
        &self,
        leader_ticket: u64,
        mut work: impl FnMut() -> anyhow::Result<usize>,
    ) -> anyhow::Result<usize> {
        let mut finish = RefreshFinish {
            gate: self,
            active: true,
        };
        let mut leader_result: Option<anyhow::Result<usize>> = None;
        loop {
            let round_target = {
                let state = self.lock();
                state.requested_seq
            };
            let result = work();
            let serialized = match &result {
                Ok(count) => Ok(*count),
                Err(error) => Err(format!("{error:#}")),
            };
            if leader_result.is_none() && round_target >= leader_ticket {
                leader_result = Some(result);
            }
            let mut state = self.lock();
            state.completed_seq = state.completed_seq.max(round_target);
            if state.waiters > 0 {
                state.outcomes.push((round_target, serialized));
                if state.outcomes.len() > 32 {
                    let excess = state.outcomes.len() - 32;
                    state.outcomes.drain(0..excess);
                }
            } else {
                state.outcomes.clear();
            }
            self.condvar.notify_all();
            if state.requested_seq > state.completed_seq {
                // 首轮或补跑期间又有新请求到来：继续跑一轮直到全部覆盖。
                continue;
            }
            state.running = false;
            if state.waiters == 0 {
                state.outcomes.clear();
            }
            finish.active = false;
            self.condvar.notify_all();
            return leader_result.unwrap_or(Ok(0));
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RefreshGateState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// 工作里 panic 也要放开闸门并唤醒所有等待者，避免死锁或卡死后续刷新。
struct RefreshFinish<'a> {
    gate: &'a RefreshGate,
    active: bool,
}

impl Drop for RefreshFinish<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut state = self.gate.lock();
        state.running = false;
        state.aborted_seq = state.aborted_seq.max(state.requested_seq);
        self.gate.condvar.notify_all();
    }
}

/// 退出或更新前恢复过直连时，允许正在进行的凭据刷新先完成。
pub fn reapply_enabled_after_restore(ctx: &ApplyContext) -> anyhow::Result<usize> {
    retry_reapply_on_auth_refresh(|| reapply_enabled(ctx), 30, Duration::from_secs(1))
}

fn retry_reapply_on_auth_refresh(
    mut reapply: impl FnMut() -> anyhow::Result<usize>,
    max_retries: usize,
    delay: Duration,
) -> anyhow::Result<usize> {
    for _ in 0..max_retries {
        match reapply() {
            Err(error) if error.is::<crate::official_login::NativeAuthRefreshInProgress>() => {
                std::thread::sleep(delay);
            }
            result => return result,
        }
    }
    reapply()
}

/// 启动时把开着的绑定重新写进 Agent 配置（退出 / 更新前恢复过直连，或端口变了），并清掉「已恢复」标记。
///
/// 某个 Agent 写失败时继续写其它的，最后返回第一个错误；有失败时「已恢复」标记留着，下次启动再试。
/// 不接回的：还原之后用户又用别的工具改过的（绑定关掉），以及接着网关时被别的工具接管的（界面提示漂移）。
pub fn reapply_enabled(ctx: &ApplyContext) -> anyhow::Result<usize> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    reapply_enabled_locked(ctx, None, false)
}

fn reapply_enabled_locked(
    ctx: &ApplyContext,
    only_agents: Option<&[ToolId]>,
    restored_at_exit: bool,
) -> anyhow::Result<usize> {
    let gateway = ctx.gateway.load()?;
    let mut count = 0;
    let mut first_error = None;
    for (agent, binding) in &gateway.bindings {
        if !binding.enabled {
            continue;
        }
        let agent = ToolId::parse(agent);
        if only_agents.is_some_and(|agents| !agents.contains(&agent)) {
            continue;
        }
        match reapply_binding(ctx, &agent, binding, gateway.restored_at_exit) {
            Ok(true) => count += 1,
            Ok(false) => {}
            Err(error) => {
                first_error
                    .get_or_insert(error.context(format!("重新接入 {} 失败", agent.as_str())));
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    ctx.gateway.update(|latest| {
        latest.restored_at_exit = restored_at_exit;
        Ok(())
    })?;
    Ok(count)
}

/// 把一个开着的绑定重新写进 Agent 配置；没写（被别的工具改过）时返回 false。
fn reapply_binding(
    ctx: &ApplyContext,
    agent: &ToolId,
    binding: &AgentBinding,
    restored_at_exit: bool,
) -> anyhow::Result<bool> {
    // 退出 / 更新前还原过，之后用户又把 Agent 指向了别处：等于用户自己断开了，绑定关掉。
    if restored_at_exit
        && let Some(expected) = &binding.restore.restored_endpoint
        && let Some(found) = drift::check(ctx, agent)
        && !same_endpoint(&found.endpoint, expected)
    {
        ctx.gateway.update(|latest| {
            if let Some(saved) = latest.bindings.get_mut(agent.as_str()) {
                saved.enabled = false;
                saved.restore = Default::default();
            }
            Ok(())
        })?;
        log_taken_over("gateway.reapply_skipped_taken_over", agent, &found);
        return Ok(false);
    }
    if taken_over(ctx, agent).is_some() {
        return Ok(false);
    }
    let binding_before = binding;
    let mut binding = binding.clone();
    binding.restore.applied_port = Some(ctx.port);
    binding.restore.restored_endpoint = None;
    // Claude 恢复过直连时，重新开启前的「上一个供应商」要重新记录。
    if *agent == ToolId::Claude {
        let current = claude::current_provider_id(&ctx.claude)?;
        if current != GATEWAY_PROVIDER_ID && !current.is_empty() {
            binding.restore.claude_previous_provider_id = current;
        }
    }
    if *agent == ToolId::Codex {
        let current = codex_active_relay_id(ctx)?;
        if !current.is_empty() {
            binding.restore.codex_previous_relay_id = current;
        }
    }
    let (snapshot, changed) = write_agent_config(ctx, agent, &mut binding, true)?;
    if let Some(snapshot) = snapshot
        && binding.restore.claude_previous_provider_id.is_empty()
    {
        binding.restore.claude_previous_provider_id = snapshot;
    }
    ctx.gateway.update(|latest| {
        if latest.binding(agent) != Some(binding_before) {
            bail!("Agent 接入设置已变化，请重新刷新");
        }
        latest.bindings.insert(agent.as_str().to_string(), binding);
        Ok(())
    })?;
    if changed {
        crate::gateway::connection_generation::publish(&ctx.codex_home)?;
    }
    Ok(true)
}

/// 把一个 Claude 供应商复制成网关供应商（Anthropic 协议）。只读 Claude 的数据，不改它。
pub fn copy_claude_provider(provider: &ClaudeProvider) -> anyhow::Result<RelayProfile> {
    let env = provider
        .settings_config
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let text = |key: &str| {
        env.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    let base_url = text("ANTHROPIC_BASE_URL");
    if base_url.is_empty() {
        bail!(
            "Claude 供应商「{}」没有 ANTHROPIC_BASE_URL，无法导入",
            provider.name
        );
    }
    if base_url.contains("/gw/claude") {
        bail!("「{}」是本地服务托管的供应商，不能导入", provider.name);
    }
    let (api_key, bearer) = match (text("ANTHROPIC_AUTH_TOKEN"), text("ANTHROPIC_API_KEY")) {
        (token, _) if !token.is_empty() => (token, true),
        (_, key) if !key.is_empty() => (key, false),
        _ => bail!("Claude 供应商「{}」没有 Key，无法导入", provider.name),
    };
    let mut models = Vec::new();
    for key in [
        "ANTHROPIC_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_FABLE_MODEL",
    ] {
        let model = text(key);
        if !model.is_empty() && !models.contains(&model) {
            models.push(model);
        }
    }
    let mut profile = build_relay(&ProviderInput {
        name: provider.name.clone(),
        base_url,
        protocol: RelayProtocol::AnthropicMessages,
        keys: vec![api_key],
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
    }, Vec::new())?;
    if bearer {
        profile.anthropic_auth_header =
            crate::anthropic_bridge::ANTHROPIC_AUTH_HEADER_BEARER.to_string();
    }
    // 直连时给 Claude Code 设的窗口当作这家的默认窗口（模型名里的 `[1m]` 已按模型收进窗口表）。
    let window = text("CLAUDE_CODE_MAX_CONTEXT_TOKENS");
    if crate::model_suffix::parse_window_token(&window).is_some() {
        profile.context_window = window;
    }
    Ok(profile)
}

/// 把 Grok 页的一个供应商复制成网关供应商。只读 Grok 的数据，不改它。
pub fn copy_grok_profile(
    settings: &BackendSettings,
    profile_id: &str,
) -> anyhow::Result<RelayProfile> {
    let source = settings
        .tools
        .get(&ToolId::Grok)
        .and_then(|config| {
            config
                .relay_profiles
                .iter()
                .find(|profile| profile.id == profile_id)
                .cloned()
        })
        .with_context(|| format!("Grok 供应商不存在：{profile_id}"))?;
    let base_url = crate::tools::grok::profile_base_url(&source);
    if base_url.contains("/gw/grok") {
        bail!("「{}」指向本地服务本身，不能导入", source.name);
    }
    let parsed = crate::tools::grok::parse_grok_model_list(&source.model_list);
    let models = parsed
        .iter()
        .map(|(slug, _)| slug.clone())
        .collect::<Vec<_>>();
    // 模型带的 `[1M]` 窗口放进上游配置的窗口表，加进池时收进网关自己的按模型窗口。
    let windows: BTreeMap<String, String> = parsed
        .into_iter()
        .filter_map(|(slug, window)| window.map(|window| (slug, window.to_string())))
        .collect();
    let mut relay = build_relay(&ProviderInput {
        name: source.name.clone(),
        base_url,
        protocol: source.protocol,
        keys: vec![source.api_key.clone()],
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
    }, Vec::new())?;
    if !windows.is_empty() {
        relay.model_windows = serde_json::to_string(&windows)?;
    }
    relay.context_window = source.context_window.clone();
    Ok(relay)
}

/// 能共享的 Codex 直连供应商（默认就以引用的方式在共享供应商里，见 [`crate::gateway::codex_link`]）：
/// 去掉聚合供应商、官方登录账号、本地服务托管的那一条和没有 Key 的。
///
/// 官方登录的 refresh token 每用一次就换新的，刷新结果只写回 Codex 自己那一条；
/// 两边共用会互相把对方的登录刷失效，所以网关里的订阅账号要单独登录。
pub fn codex_importable(settings: &BackendSettings) -> Vec<&RelayProfile> {
    settings
        .relay_profiles
        .iter()
        .filter(|relay| crate::gateway::codex_link::linkable(relay))
        .collect()
}

/// 直连模式里能搬成网关模型组的聚合供应商。`imported`：网关里已有同名模型组。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AggregateSource {
    pub id: String,
    pub name: String,
    pub members: usize,
    /// 搬过来后模型组的模式与会话固定方式。
    pub mode: GroupMode,
    pub sticky: GroupSticky,
    pub imported: bool,
}

/// 只列搬过来会建模型组的聚合：按模型聚合的不列（它的成员就是上面那些普通供应商，池本身按模型名分发），
/// 没有成员的也不列（搬过来什么都不会发生）。
pub fn codex_aggregates(
    settings: &BackendSettings,
    gateway: &GatewaySettings,
) -> Vec<AggregateSource> {
    settings
        .aggregate_relay_profiles
        .iter()
        .filter(|aggregate| !aggregate.model_aggregation_enabled && !aggregate.members.is_empty())
        .map(|aggregate| {
            let (mode, sticky) = aggregate_group_mode(aggregate.strategy);
            AggregateSource {
                id: aggregate.id.clone(),
                name: aggregate.name.clone(),
                members: aggregate.members.len(),
                mode,
                sticky,
                imported: gateway
                    .groups_for(ToolId::Codex.as_str())
                    .iter()
                    .any(|group| group.name == aggregate.name),
            }
        })
        .collect()
}

/// 聚合策略对应的模型组模式：故障转移 → 依次；按会话轮换 → 轮换 + 整个会话固定；
/// 按请求轮换 → 轮换 + 不固定；加权 → 按权重。
fn aggregate_group_mode(
    strategy: crate::settings::AggregateRelayStrategy,
) -> (GroupMode, GroupSticky) {
    use crate::settings::AggregateRelayStrategy;
    match strategy {
        AggregateRelayStrategy::Failover => (GroupMode::InOrder, GroupSticky::Cache),
        AggregateRelayStrategy::ConversationRoundRobin => (GroupMode::Rotate, GroupSticky::Session),
        AggregateRelayStrategy::RequestRoundRobin => (GroupMode::Rotate, GroupSticky::Off),
        AggregateRelayStrategy::WeightedRoundRobin => (GroupMode::Weighted, GroupSticky::Cache),
    }
}

/// 直连模式里的官方登录账号（不能复制，要在网关里单独登录）。
pub fn codex_official_accounts(settings: &BackendSettings) -> Vec<&RelayProfile> {
    settings
        .relay_profiles
        .iter()
        .filter(|relay| {
            relay.relay_mode != RelayMode::Aggregate
                && crate::official_login::member_uses_official_login_transport(relay)
        })
        .collect()
}

/// Codex 直连供应商在共享供应商里的 id：引用它的那一项，没有引用时是旧版复制出来的那一项。
pub fn imported_codex_provider(gateway: &GatewaySettings, relay_id: &str) -> Option<String> {
    let source = format!("{}{relay_id}", crate::gateway::codex_link::SOURCE_PREFIX);
    gateway
        .providers
        .iter()
        .find(|provider| provider.linked_codex_relay.as_deref() == Some(relay_id))
        .or_else(|| gateway.providers.iter().find(|provider| provider.source == source))
        .map(|provider| provider.relay.id.clone())
}

/// 聚合供应商搬进网关的结果。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AggregateImport {
        /// 新导入池里的成员供应商数。成员都以引用的方式自动在共享供应商里，现在总是 0，留着给旧调用方。
    pub added: usize,
    /// 建好的模型组 id；按模型聚合或没有可用成员时为空。
    pub group: Option<String>,
    /// 没法照搬的地方，原样告诉用户。
    pub notes: Vec<String>,
}

/// 把直连模式的聚合供应商搬进网关：成员用它们在共享供应商里的引用，再按策略建同名模型组。
/// - 故障转移 → 依次；按会话轮换 → 轮换 + 整个会话固定；按请求轮换 → 轮换 + 不固定；加权 → 按权重；
/// - 按模型聚合不建组：网关池本身就按模型名分发；
/// - 官方登录成员不能复制，用池里已登录的 ChatGPT 账号代替，没有就提示去登录；
/// - 模型路由规则网关里没有对应功能，写进 notes。
///
/// `_skip_agents` 留着给旧调用方：成员不再新加进池，没有「给哪些 Agent 用」可选。
pub fn import_codex_aggregate(
    store: &GatewayStore,
    settings: &BackendSettings,
    aggregate_id: &str,
    _skip_agents: Option<&[String]>,
) -> anyhow::Result<AggregateImport> {
    let aggregate = settings
        .aggregate_relay_profiles
        .iter()
        .find(|aggregate| aggregate.id == aggregate_id)
        .with_context(|| format!("聚合供应商不存在：{aggregate_id}"))?;
    let mut result = AggregateImport::default();
    let mut members: Vec<GroupMember> = Vec::new();
    for member in &aggregate.members {
        let Some(relay) = settings
            .relay_profiles
            .iter()
            .find(|relay| relay.id == member.relay_id)
        else {
            result
                .notes
                .push(format!("成员 {} 已经不存在，跳过", member.relay_id));
            continue;
        };
        let provider_id = if crate::official_login::member_uses_official_login_transport(relay) {
            let lendable = store.load().map(|gateway| {
                gateway
                    .providers
                    .iter()
                    .find(|provider| {
                        crate::official_login::member_uses_official_login_transport(&provider.relay)
                    })
                    .map(|provider| provider.relay.id.clone())
            });
            match lendable {
                Ok(Some(id)) => id,
                Ok(None) => {
                    result.notes.push(format!(
                        "「{}」是官方登录账号，不能复制：在本地服务里登录 ChatGPT 后再把它加进模型组",
                        crate::gateway::accounts::mask_account_name(&relay.name)
                    ));
                    continue;
                }
                Err(error) => {
                    result.notes.push(member_failure(relay, &error));
                    continue;
                }
            }
        } else if relay.relay_mode == RelayMode::Aggregate {
            result
                .notes
                .push(format!("成员「{}」本身是聚合供应商，跳过", relay.name));
            continue;
        } else {
            // 能共享的成员读 gateway.json 时就以引用的方式进了共享供应商；不能共享的只记一笔原因。
            let linked = (|| -> anyhow::Result<String> {
                if let Some(id) = imported_codex_provider(&store.load()?, &relay.id) {
                    return Ok(id);
                }
                ensure_codex_linkable(settings, &relay.id)?;
                bail!("共享供应商里还没有它，稍后再试")
            })();
            match linked {
                Ok(id) => id,
                Err(error) => {
                    result.notes.push(member_failure(relay, &error));
                    continue;
                }
            }
        };
        if aggregate.model_aggregation_enabled {
            continue;
        }
        let model = crate::relay_config::relay_profile_model(relay);
        let model = if model.trim().is_empty() {
            route::relay_models(relay)
                .into_iter()
                .next()
                .unwrap_or_default()
        } else {
            model.trim().to_string()
        };
        if model.is_empty() {
            result
                .notes
                .push(format!("成员「{}」没有配置模型，没加进模型组", relay.name));
            continue;
        }
        members.push(GroupMember {
            model: format!("{provider_id}/{model}"),
            weight: member.weight.max(1),
        });
    }
    if !aggregate.routes.is_empty() {
        result.notes.push(format!(
            "{} 条模型路由规则本地服务里没有对应功能，没有转换；可以把对应模型直接加进共享供应商",
            aggregate.routes.len()
        ));
    }
    if aggregate.model_aggregation_enabled {
        result
            .notes
            .push("按模型聚合：共享供应商本身按模型名分发，不用建模型组".to_string());
        return Ok(result);
    }
    if members.is_empty() {
        return Ok(result);
    }
    let (mode, sticky) = aggregate_group_mode(aggregate.strategy);
    // 成员已经进池了：建组失败也照实返回已导入的数目，失败原因写进 notes。
    let saved = (|| {
        // 同名模型组已存在就覆盖它，重复搬不会多出一个组。
        // 搬的是 Codex 的聚合供应商：建成 Codex 自己的路由组（#2972）。
        let codex = ToolId::Codex.as_str();
        let existing = store
            .load()?
            .groups_for(codex)
            .iter()
            .find(|group| group.name == aggregate.name)
            .map(|group| group.id.clone())
            .unwrap_or_default();
        save_group_for(
            store,
            Some(codex),
            &GroupInput {
                id: existing,
                name: aggregate.name.clone(),
                mode,
                sticky,
                members,
                ..GroupInput::default()
            },
        )
    })();
    match saved {
        Ok((_, id)) => result.group = Some(id),
        Err(error) => result
            .notes
            .push(format!("模型组「{}」没建成：{error:#}", aggregate.name)),
    }
    Ok(result)
}

/// 聚合成员导入失败时写给用户的一句话（账号名打码）。
fn member_failure(relay: &RelayProfile, error: &anyhow::Error) -> String {
    format!(
        "成员「{}」没导入：{error:#}",
        crate::gateway::accounts::mask_account_name(&relay.name)
    )
}

/// 这个 Codex 直连供应商能不能共享：能就返回它，不能说明原因（聚合、官方登录、指向本地服务、没有 Key）。
/// 能共享的不用再复制：读 gateway.json 时它就以引用的方式在共享供应商里了。
pub fn ensure_codex_linkable<'a>(
    settings: &'a BackendSettings,
    relay_id: &str,
) -> anyhow::Result<&'a RelayProfile> {
    let relay = settings
        .relay_profiles
        .iter()
        .find(|relay| relay.id == relay_id)
        .with_context(|| format!("Codex 供应商不存在：{relay_id}"))?;
    if let Some(reason) = crate::gateway::codex_link::rejection(relay) {
        bail!("{reason}");
    }
    Ok(relay)
}

/// 新建 / 编辑网关供应商的输入。`keys` 每个一行；编辑时为空表示沿用原来的 Key。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInput {
    pub name: String,
    pub base_url: String,
    pub protocol: RelayProtocol,
    #[serde(default)]
    pub keys: Vec<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub model_list: String,
    /// 每百万 token 的价格；不填就不估算费用。按模型的价格优先，这里是其余模型的默认价。
    #[serde(default)]
    pub price: Option<ProviderPrice>,
    /// 按模型的价格；不传表示不改（编辑时保留原来的）。
    #[serde(default)]
    pub model_prices: Option<BTreeMap<String, ProviderPrice>>,
    /// 这个供应商单独走的 HTTP 代理；不传表示不改，空串表示不单独走代理。
    #[serde(default)]
    pub proxy: Option<String>,
    /// 转发前移除托管生图工具（#228）；不传表示不改（编辑时保留原来的）。
    #[serde(default)]
    pub strip_image_generation_tool: Option<bool>,
    #[serde(default)]
    pub subscription_policy: Option<crate::gateway::store::SubscriptionPolicy>,
    /// 转发前移除 Responses 图片 `detail`（#2870）；不传表示不改（编辑时保留原来的）。
    #[serde(default)]
    pub strip_responses_image_detail: Option<bool>,
    /// 转发前移除顶层 `include` 里的 `output.encrypted_content`；不传表示不改。
    #[serde(default)]
    pub strip_responses_output_encrypted_content: Option<bool>,
    /// 大图压缩：超过阈值的 base64 图片缩放转 JPEG；不传表示不改（编辑时保留原来的）。
    #[serde(default)]
    pub image_compress: Option<crate::settings::ImageCompression>,
    /// 上游 Zstd 请求体压缩（#3578）：转发 HTTP JSON 请求体前用 Zstd Level 3 压缩；不传表示不改。
    #[serde(default)]
    pub zstd_request_compression: Option<bool>,
    /// 供应商专属压缩模型（#3575）：空串沿用全局，`"self"` 强制跟随主模型；不传表示不改。
    #[serde(default)]
    pub compaction_model: Option<String>,
    /// 不向该上游发送 `tool_search` 托管工具（#2868）；不传表示不改。
    #[serde(default)]
    pub disable_tool_search: Option<bool>,
    /// 本地压缩缓存只在实际命中的纯 API Responses 路由使用。旧客户端不传时保留原值。
    #[serde(default)]
    pub local_compaction_prompt_at_end: Option<bool>,
    /// 供应商级 Multi-Agent 子代理协议默认（"" 自动 / "v1" / "v2"）（#3486）；不传表示不改。
    #[serde(default)]
    pub multi_agent: Option<String>,
    /// 供应商默认最大输出 tokens：不传表示不改（编辑时保留原值），`Some(0)` 表示清除，正整数表示显式上限。
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    /// 自定义请求头（#3075）；不传表示不改（编辑时保留原来的）。敏感头没改时回传 `keep`。
    #[serde(default)]
    pub custom_headers: Option<Vec<crate::gateway::provider_headers::ProviderHeaderInput>>,
}

fn clean_multi_agent(value: &str) -> String {
    match value.trim() {
        "v1" => "v1".to_string(),
        "v2" => "v2".to_string(),
        _ => String::new(),
    }
}

/// 代理地址只接受 http / https / socks5，空串表示不单独走代理。
fn clean_proxy(proxy: &str) -> anyhow::Result<String> {
    let proxy = proxy.trim();
    if proxy.is_empty() {
        return Ok(String::new());
    }
    if crate::relay_proxy::is_direct_proxy(proxy) {
        return Ok(crate::relay_proxy::DIRECT_PROXY.to_string());
    }
    crate::settings::normalize_network_proxy_url(proxy)
}

/// 保存总览代理中间件的显示开关与命名代理档案。代理档案 id 稳定；不再存在的
/// 档案对应的供应商接线清空，回退到各自的旧代理/系统行为。
pub fn save_gateway_proxy_settings(
    store: &GatewayStore,
    show: bool,
    profiles: Vec<super::store::GatewayProxyProfile>,
) -> anyhow::Result<GatewaySettings> {
    update_gateway_proxy_settings(store, Some(show), Some(profiles), None)
}

/// 保存高级端点接线：Dream Skin 社区、插件 Git 以及 Git gh token 策略。
pub fn save_gateway_outbound_proxy_settings(
    store: &GatewayStore,
    settings: super::store::GatewayOutboundProxySettings,
) -> anyhow::Result<GatewaySettings> {
    update_gateway_proxy_settings(store, None, None, Some(settings))
}

/// 总览可以只切换显示，设置页可以一次保存新档案和引用它的端点。
/// 未提交的字段取写锁内的最新值，任何校验失败都不写盘。
pub fn update_gateway_proxy_settings(
    store: &GatewayStore,
    show: Option<bool>,
    mut profiles: Option<Vec<super::store::GatewayProxyProfile>>,
    outbound: Option<super::store::GatewayOutboundProxySettings>,
) -> anyhow::Result<GatewaySettings> {
    if let Some(profiles) = &mut profiles {
        let mut ids = std::collections::BTreeSet::new();
        for profile in profiles {
            profile.id = profile.id.trim().to_ascii_lowercase();
            profile.name = profile.name.trim().to_string();
            profile.no_proxy = crate::settings::normalize_network_proxy_no_proxy(&profile.no_proxy)?;
            anyhow::ensure!(!profile.id.is_empty(), "代理档案 ID 不能为空");
            anyhow::ensure!(!profile.name.is_empty(), "代理档案名称不能为空");
            anyhow::ensure!(ids.insert(profile.id.clone()), "代理档案 ID 重复");
            profile.url = crate::settings::normalize_network_proxy_url(&profile.url)?;
        }
    }
    let (gateway, ()) = store.update(|gateway| {
        if let Some(show) = show {
            gateway.show_proxy_middleware = show;
        }
        if profiles.is_none() && outbound.is_none() {
            return Ok(());
        }
        let strict = outbound.is_some();
        if let Some(profiles) = profiles {
            gateway.proxy_profiles = profiles;
            super::store::resolve_provider_proxies(gateway);
        }
        let mut settings = outbound.unwrap_or_else(|| gateway.outbound_proxy.clone());
        for (label, policy) in [
            ("Dream Skin 社区", &mut settings.dream_skin_community),
            ("插件 Git", &mut settings.plugin_git),
        ] {
            let id = policy.profile_id.trim();
            policy.profile_id = if id.is_empty() {
                String::new()
            } else if crate::relay_proxy::is_direct_proxy(id) {
                "direct".to_string()
            } else if let Some(profile) = gateway.proxy_profile_by_id(id) {
                profile.id.clone()
            } else if strict {
                bail!("{label} 使用的代理档案不存在：{id}");
            } else {
                // 总览只保存档案时同步清理已删除档案的旧接线。
                String::new()
            };
        }
        gateway.outbound_proxy = settings;
        Ok(())
    })?;
    Ok(gateway)
}

/// 供应商在总览里接到直连或某个代理档案；空串表示不接管，沿用其旧独立代理/系统行为。
pub fn set_gateway_provider_proxy_profile(
    store: &GatewayStore,
    id: &str,
    profile_id: &str,
) -> anyhow::Result<GatewaySettings> {
    let profile_id = profile_id.trim();
    store.update(|gateway| {
        if !profile_id.is_empty()
            && !crate::relay_proxy::is_direct_proxy(profile_id)
            && gateway.proxy_profile_by_id(profile_id).is_none()
        {
            bail!("代理档案不存在：{profile_id}");
        }
        let selected_profile_id = if crate::relay_proxy::is_direct_proxy(profile_id) {
            Some("direct".to_string())
        } else if profile_id.is_empty() {
            Some(String::new())
        } else {
            gateway
                .proxy_profile_by_id(profile_id)
                .map(|profile| profile.id.clone())
        };
        let Some(provider) = gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == id)
        else {
            bail!("供应商不存在：{id}");
        };
        provider.proxy_profile_id = selected_profile_id.unwrap_or_default();
        Ok(())
    })?;
    store.load()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedProxyChange {
    pub id: String,
    pub proxy: String,
    pub previous_proxy: String,
    pub previous_direct: String,
}

/// 两个代理都通过校验、且仍指向打开编辑器时的同一对供应商后才写盘。
pub fn set_linked_provider_proxies(
    store: &GatewayStore,
    profile_id: &str,
    direct: &str,
    change: &LinkedProxyChange,
) -> anyhow::Result<()> {
    let direct = clean_proxy(direct)?;
    let proxy = clean_proxy(&change.proxy)?;
    let mut wrote_direct = false;
    let result = store.update(|gateway| {
        let provider = gateway.providers.iter_mut()
            .find(|provider| provider.relay.id == change.id)
            .context("共享供应商不存在，请刷新后重试")?;
        if provider.linked_codex_relay.as_deref() != Some(profile_id)
            || provider.proxy != change.previous_proxy
        {
            bail!("共享供应商或代理已变更，请刷新后重试");
        }
        crate::relay_proxy::set_proxy_if_current(profile_id, &direct, Some(&change.previous_direct))?;
        wrote_direct = true;
        provider.proxy = proxy;
        Ok(())
    });
    if let Err(error) = result {
        if wrote_direct {
            // 回滚也核对旧值，避免覆盖另一个窗口刚保存的代理。
            crate::relay_proxy::set_proxy_if_current(profile_id, &change.previous_direct, Some(&direct))
                .context("保存本地服务代理失败，独立代理回滚失败，请刷新后检查")?;
        }
        return Err(error);
    }
    Ok(())
}

fn clean_keys(keys: &[String]) -> Vec<String> {
    let mut cleaned: Vec<String> = Vec::new();
    for key in keys {
        let key = key.trim();
        if !key.is_empty() && !cleaned.iter().any(|known| known == key) {
            cleaned.push(key.to_string());
        }
    }
    cleaned
}

/// 按输入组装上游配置：多个 Key 写成命名 Key，参与多 Key 轮换。
/// `custom_headers` 是已经按 [`crate::gateway::provider_headers::resolve`] 换好值的请求头。
fn build_relay(
    input: &ProviderInput,
    custom_headers: Vec<crate::settings::RelayHeaderKeyValue>,
) -> anyhow::Result<RelayProfile> {
    if input.base_url.contains("/gw/") {
        bail!("不能把本地服务自己加进共享供应商");
    }
    let keys = clean_keys(&input.keys);
    let Some(first) = keys.first() else {
        bail!("API Key 为空");
    };
    let mut relay = crate::provider_import::pool_relay_profile(
        &input.name,
        &input.base_url,
        first,
        input.protocol,
        &input.model,
        &input.model_list,
        &[],
    )?;
    relay.relay_mode = RelayMode::PureApi;
    relay.strip_image_generation_tool = input.strip_image_generation_tool.unwrap_or(false);
    relay.strip_responses_image_detail = input.strip_responses_image_detail.unwrap_or(false);
    relay.strip_responses_output_encrypted_content = input
        .strip_responses_output_encrypted_content
        .unwrap_or(false);
    relay.image_compress = input.image_compress.unwrap_or_default();
    relay.zstd_request_compression = input.zstd_request_compression.unwrap_or(false);
    relay.compaction_model = input
        .compaction_model
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    relay.disable_tool_search = input.disable_tool_search.unwrap_or(false);
    relay.local_compaction_prompt_at_end = input.local_compaction_prompt_at_end.unwrap_or(false);
    relay.multi_agent = input
        .multi_agent
        .as_deref()
        .map(clean_multi_agent)
        .unwrap_or_default();
    relay.anthropic_max_tokens = input.max_output_tokens.unwrap_or(0);
    // 存盘前的规范化会再按 relay_headers 校验一次。
    relay.custom_headers = custom_headers;
    if keys.len() > 1 {
        relay.api_keys = keys
            .iter()
            .enumerate()
            .map(|(index, key)| RelayApiKey {
                id: format!("key-{}", index + 1),
                name: format!("Key {}", index + 1),
                api_key: key.clone(),
            })
            .collect();
        relay.active_api_key_id = "key-1".to_string();
    }
    crate::relay_config::normalize_relay_profile_for_storage(&mut relay)?;
    Ok(relay)
}

/// 把一份上游配置加进网关池，id 换成网关里不重复的短名。返回新供应商的 id。
///
/// `skip_agents` 是添加时取消勾选的 Agent：新供应商不给它们用。为 `None` 时按各 Agent
/// 自己的「添加供应商时自动加入」设置。
pub fn add_provider(
    store: &GatewayStore,
    relay: RelayProfile,
    source: &str,
    skip_agents: Option<&[String]>,
) -> anyhow::Result<(GatewaySettings, String)> {
    add_provider_with(store, relay, source, skip_agents, |_| Ok(()))
}

/// 同 [`add_provider`]，再记下是从哪个 Agent 的页面加的（目前只记 `claude`，见
/// [`crate::gateway::codex_link::clean_owner`]），界面的「显示其他 Agent 的供应商」按它筛。
pub fn add_provider_owned(
    store: &GatewayStore,
    relay: RelayProfile,
    source: &str,
    owner: Option<&str>,
    skip_agents: Option<&[String]>,
) -> anyhow::Result<(GatewaySettings, String)> {
    let owner = crate::gateway::codex_link::clean_owner(owner);
    add_provider_with(store, relay, source, skip_agents, |provider| {
        provider.owner = owner;
        Ok(())
    })
}

/// 同 [`add_provider`]，加进池的同一次带锁写入里再用 `extra` 补设价格、代理等字段。
fn add_provider_with(
    store: &GatewayStore,
    mut relay: RelayProfile,
    source: &str,
    skip_agents: Option<&[String]>,
    extra: impl FnOnce(&mut GatewayProvider) -> anyhow::Result<()>,
) -> anyhow::Result<(GatewaySettings, String)> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    store.update(|gateway| {
        // 登录或导入 auth.json 得到的账号名里带邮箱，短名统一用来源（如 `login:chatgpt` / `import:auth_json` → `chatgpt`）更干净且不暴露邮箱。
        let slug_base = if source == "import:auth_json" {
            "chatgpt".to_string()
        } else {
            source
                .strip_prefix("login:")
                .unwrap_or(&relay.name)
                .to_string()
        };
        relay.id = gateway.unique_slug(&slug_base, false);
        let id = relay.id.clone();
        let mut provider = GatewayProvider::new(relay, source);
        extra(&mut provider)?;
        gateway.providers.push(provider);
        exclude_new_provider(gateway, &id, skip_agents);
        Ok(id)
    })
}

/// 新供应商不给哪些 Agent 用：勾选优先，没勾选时看 Agent 的 `auto_join_providers`。
pub(crate) fn exclude_new_provider(gateway: &mut GatewaySettings, id: &str, skip_agents: Option<&[String]>) {
    match skip_agents {
        Some(agents) => {
            for agent in agents {
                let binding = gateway.bindings.entry(agent.clone()).or_default();
                if !binding.pool_exclude.iter().any(|excluded| excluded == id) {
                    binding.pool_exclude.push(id.to_string());
                }
            }
        }
        None => {
            for binding in gateway.bindings.values_mut() {
                if !binding.auto_join_providers {
                    binding.pool_exclude.push(id.to_string());
                }
            }
        }
    }
}

/// 用预设或手填的地址、Key 新建网关供应商。
pub fn create_provider(
    store: &GatewayStore,
    input: &ProviderInput,
    source: &str,
    skip_agents: Option<&[String]>,
) -> anyhow::Result<(GatewaySettings, String)> {
    create_provider_owned(store, input, source, None, skip_agents)
}

/// 同 [`create_provider`]，再记下是从哪个 Agent 的页面加的（Claude 页传 `claude`）。
pub fn create_provider_owned(
    store: &GatewayStore,
    input: &ProviderInput,
    source: &str,
    owner: Option<&str>,
    skip_agents: Option<&[String]>,
) -> anyhow::Result<(GatewaySettings, String)> {
    let owner = crate::gateway::codex_link::clean_owner(owner);
    let proxy = clean_proxy(input.proxy.as_deref().unwrap_or_default())?;
    // 新供应商没有已保存的头可沿用。
    let headers = crate::gateway::provider_headers::resolve(
        &[],
        "",
        &input.base_url,
        input.custom_headers.as_deref().unwrap_or_default(),
    )?;
    add_provider_with(
        store,
        build_relay(input, headers)?,
        source,
        skip_agents,
        |provider| {
            provider.price = clean_price(input.price.clone());
            provider.model_prices =
                clean_model_prices(input.model_prices.clone().unwrap_or_default());
            provider.max_output_tokens = input.max_output_tokens.filter(|value| *value > 0);
            provider.proxy = proxy;
            provider.subscription_policy = input
                .subscription_policy
                .clone()
                .map(crate::gateway::store::SubscriptionPolicy::normalized);
            provider.owner = owner;
            Ok(())
        },
    )
}

/// 全是 0 的价格等于没填。
fn clean_price(price: Option<ProviderPrice>) -> Option<ProviderPrice> {
    price.filter(|price| price.input > 0.0 || price.cached_input > 0.0 || price.output > 0.0)
}

/// 按模型的价格：去掉空模型名和没填的项。
fn clean_model_prices(prices: BTreeMap<String, ProviderPrice>) -> BTreeMap<String, ProviderPrice> {
    prices
        .into_iter()
        .filter_map(|(model, price)| {
            let model = model.trim().to_string();
            let price = clean_price(Some(price))?;
            (!model.is_empty()).then_some((model, price))
        })
        .collect()
}

/// 编辑网关供应商：id 不变（Agent、路由组里的引用都还有效）；`keys` 为空时沿用原来的 Key。
pub fn update_provider(
    store: &GatewayStore,
    id: &str,
    input: &ProviderInput,
) -> anyhow::Result<GatewaySettings> {
    update_provider_checked(store, id, input, None)
}

/// 常规编辑也在写锁内合并未改的模型和价格，模型冲突与专用模型页使用同一基线。
pub fn update_provider_checked(
    store: &GatewayStore,
    id: &str,
    input: &ProviderInput,
    original: Option<&ProviderInput>,
) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        let Some(provider) = gateway.providers.iter_mut().find(|p| p.relay.id == id) else {
            bail!("供应商不存在：{id}");
        };
        crate::gateway::codex_link::ensure_unlinked(provider)?;
        let previous = crate::gateway::route::relay_models(&provider.relay);
        let mut input = input.clone();
        if let Some(original) = original {
            let models_changed =
                input.model_list != original.model_list || input.model != original.model;
            let upstream_changed = provider.relay.base_url.trim() != original.base_url
                || provider.relay.protocol != original.protocol;
            // 地址或协议变过时，不能把旧站点的勾选结果、Key 或请求头写给新的上游。
            if upstream_changed
                && (models_changed
                    || input.base_url != original.base_url
                    || input.protocol != original.protocol
                    || !input.keys.is_empty()
                    || input.custom_headers.is_some())
            {
                bail!("设置版本已变化，草稿无法保存。请重新打开编辑。");
            }
            if !models_changed {
                input.model_list = provider.relay.model_list.clone();
                input.model = crate::relay_config::relay_profile_model(&provider.relay);
            } else {
                let models = original
                    .model_list
                    .lines()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                super::model_sync::check_model_baseline(
                    &provider.relay,
                    &previous,
                    &models,
                    &original.model,
                )?;
            }
            if input.name == original.name {
                input.name = provider.relay.name.clone();
            }
            if input.base_url == original.base_url {
                input.base_url = provider.relay.base_url.clone();
            }
            if input.protocol == original.protocol {
                input.protocol = provider.relay.protocol;
            }
            if input.price == original.price {
                input.price = provider.price.clone();
            }
        }
        update_provider_in(provider, id, input)?;
        let current = crate::gateway::route::relay_models(&provider.relay);
        if current != previous {
            super::model_sync::prune_removed_models(provider, &current, &previous);
        }
        Ok(())
    })?;
    Ok(gateway)
}

fn update_provider_in(
    provider: &mut GatewayProvider,
    id: &str,
    mut input: ProviderInput,
) -> anyhow::Result<()> {
    if crate::official_login::member_uses_official_login_transport(&provider.relay) {
        if let Some(proxy) = &input.proxy {
            provider.proxy = clean_proxy(proxy)?;
        }
        if !input.name.trim().is_empty() {
            provider.relay.name = input.name.trim().to_string();
        }
        if !input.model.trim().is_empty() || !input.model_list.trim().is_empty() {
            if crate::relay_config::relay_profile_model(&provider.relay) != input.model.trim() {
                crate::relay_config::set_relay_profile_model(&mut provider.relay, &input.model)?;
            }
            provider.relay.model_list = input.model_list.clone();
        }
        if let Some(value) = input.strip_image_generation_tool {
            provider.relay.strip_image_generation_tool = value;
        }
        if let Some(value) = input.strip_responses_image_detail {
            provider.relay.strip_responses_image_detail = value;
        }
        if let Some(value) = input.strip_responses_output_encrypted_content {
            provider.relay.strip_responses_output_encrypted_content = value;
        }
        if let Some(value) = input.image_compress {
            provider.relay.image_compress = value;
        }
        if let Some(value) = input.zstd_request_compression {
            provider.relay.zstd_request_compression = value;
        }
        if let Some(value) = input.compaction_model.as_deref() {
            provider.relay.compaction_model = value.trim().to_string();
        }
        if let Some(value) = input.disable_tool_search {
            provider.relay.disable_tool_search = value;
        }
        if let Some(value) = input.multi_agent.as_deref() {
            provider.relay.multi_agent = clean_multi_agent(value);
        }
        if let Some(value) = input.max_output_tokens {
            provider.max_output_tokens = (value > 0).then_some(value);
            provider.relay.anthropic_max_tokens = value;
        }
        if input.price.is_some() {
            provider.price = clean_price(input.price.clone());
        }
        if let Some(prices) = &input.model_prices {
            provider.model_prices = clean_model_prices(prices.clone());
        }
        if let Some(policy) = input.subscription_policy.clone() {
            provider.subscription_policy = Some(policy.normalized());
        }
        return Ok(());
    }
    let keep_keys = clean_keys(&input.keys).is_empty();
    if keep_keys {
        input.keys = if provider.relay.api_keys.len() > 1 {
            provider
                .relay
                .api_keys
                .iter()
                .map(|key| key.api_key.clone())
                .collect()
        } else {
            vec![provider.relay.api_key.clone()]
        };
    }
    // 自定义请求头（#3075）：传了就按表单换值（敏感头没改时沿用，换站点不沿用），没传就保留原来的。
    let headers = match &input.custom_headers {
        Some(rows) if crate::gateway::provider_headers::editable(&provider.relay) => {
            crate::gateway::provider_headers::resolve(
                &provider.relay.custom_headers,
                &provider.relay.base_url,
                &input.base_url,
                rows,
            )?
        }
        _ => provider.relay.custom_headers.clone(),
    };
    let mut relay = build_relay(&input, headers)?;
    relay.id = id.to_string();
    // 沿用原来的 Key 时连标识一起沿用：Key 池按标识记的冷却、会话固定不会错位到别的 Key 上（#2782）。
    if keep_keys && !provider.relay.api_keys.is_empty() {
        relay.api_keys = provider.relay.api_keys.clone();
        relay.active_api_key_id = provider.relay.active_api_key_id.clone();
        relay.api_key = provider.relay.api_key.clone();
    }
    // 原来的 User-Agent、Anthropic 鉴权方式等高级设置保留（请求头见上面）。
    relay.user_agent = provider.relay.user_agent.clone();
    relay.anthropic_auth_header = provider.relay.anthropic_auth_header.clone();
    relay.anthropic_prompt_cache = provider.relay.anthropic_prompt_cache;
    relay.anthropic_impersonate_claude_code = provider.relay.anthropic_impersonate_claude_code;
    relay.anthropic_thinking_mode = provider.relay.anthropic_thinking_mode.clone();
    match input.max_output_tokens {
        Some(value) => {
            provider.max_output_tokens = (value > 0).then_some(value);
            relay.anthropic_max_tokens = value;
        }
        None => {
            relay.anthropic_max_tokens = provider.relay.anthropic_max_tokens;
        }
    }
    // 按模型的思考等级等模型资料、每模型协议覆盖与 VLM 配置也保留（#3712 / #3973）。
    relay.model_metadata = provider.relay.model_metadata.clone();
    relay.model_protocols = provider.relay.model_protocols.clone();
    relay.model_vlm = provider.relay.model_vlm.clone();
    relay.vlm_provider_id = provider.relay.vlm_provider_id.clone();
    relay.vlm_protocol = provider.relay.vlm_protocol.clone();
    relay.vlm_image_encoding = provider.relay.vlm_image_encoding.clone();
    relay.vlm_model = provider.relay.vlm_model.clone();
    relay.vlm_base_url = provider.relay.vlm_base_url.clone();
    relay.vlm_api_key = provider.relay.vlm_api_key.clone();
    // 没传「移除托管生图工具」时沿用原来的选择。
    if input.strip_image_generation_tool.is_none() {
        relay.strip_image_generation_tool = provider.relay.strip_image_generation_tool;
    }
    if let Some(policy) = input.subscription_policy.clone() {
        provider.subscription_policy = Some(policy.normalized());
    }
    // 没传「移除图片 detail」时沿用原来的选择。
    if input.strip_responses_image_detail.is_none() {
        relay.strip_responses_image_detail = provider.relay.strip_responses_image_detail;
    }
    // 没传「不发 output.encrypted_content」时沿用原来的选择。
    if input.strip_responses_output_encrypted_content.is_none() {
        relay.strip_responses_output_encrypted_content =
            provider.relay.strip_responses_output_encrypted_content;
    }
    // 没传「大图压缩」时沿用原来的选择。
    if input.image_compress.is_none() {
        relay.image_compress = provider.relay.image_compress;
    }
    // 没传「上游 Zstd 请求体压缩」时沿用原来的选择（#3578）。
    if input.zstd_request_compression.is_none() {
        relay.zstd_request_compression = provider.relay.zstd_request_compression;
    }
    // 没传「供应商专属压缩模型」时沿用原来的选择（#3575）。
    if input.compaction_model.is_none() {
        relay.compaction_model = provider.relay.compaction_model.clone();
    }
    // 没传「不发 tool_search」时沿用原来的选择。
    if input.disable_tool_search.is_none() {
        relay.disable_tool_search = provider.relay.disable_tool_search;
    }
    if input.local_compaction_prompt_at_end.is_none() {
        relay.local_compaction_prompt_at_end = provider.relay.local_compaction_prompt_at_end;
    }
    // 没传「Multi-Agent 协议」时沿用原来的选择（#3486）。
    if input.multi_agent.is_none() {
        relay.multi_agent = provider.relay.multi_agent.clone();
    }
    // 地址换到别的站点时丢掉 new-api 访问令牌，免得把它发给新站点（#2793）。
    if newapi_access_origin(&relay) != newapi_access_origin(&provider.relay) {
        provider.newapi_access = None;
    }
    provider.relay = relay;
    provider.price = clean_price(input.price.clone());
    if let Some(prices) = &input.model_prices {
        provider.model_prices = clean_model_prices(prices.clone());
    }
    if let Some(proxy) = &input.proxy {
        provider.proxy = clean_proxy(proxy)?;
    }
    Ok(())
}

/// 供应商详情里列出的一个已保存 Key（#2782）：只有标识、自定义备注和打码后的样子，Key 原文不出后端。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderKeyView {
    /// 稳定标识：命名 Key 的 id（单 Key 供应商通常是 `default`），删除 / 替换按它找。
    pub id: String,
    /// 用户给这个 Key 起的备注名（#3367）；未填或只是自动生成的占位（如 `默认`、`Key 1`）时为空。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// 打码后的 Key，如 `sk-abc…wxyz`。
    pub masked: String,
}

/// 判断 Key 名称是否为用户手填的备注，过滤自动生成的占位名称（`默认`、`Key 1`、`导入` 等）。
pub(crate) fn custom_key_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed == "默认" {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("Key ")
        && !rest.is_empty()
        && rest.chars().all(|ch| ch.is_ascii_digit())
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Key 打码：只露头尾，露出的总长不超过 Key 的三分之一左右。
/// 长 Key 露前 6 位和后 4 位；短 Key 按长度少露，7 位及以下（凑不出头尾）一个字符都不露。
pub fn mask_api_key(key: &str) -> String {
    let chars: Vec<char> = key.trim().chars().collect();
    let head = (chars.len() / 5).min(6);
    let tail = (chars.len() / 8).min(4);
    if head == 0 || tail == 0 {
        return "••••".to_string();
    }
    let start: String = chars[..head].iter().collect();
    let end: String = chars[chars.len() - tail..].iter().collect();
    format!("{start}…{end}")
}

/// 能在界面上单独管理 API Key 的供应商。订阅账号（凭据是登录得到的 token）、官方登录、
/// 聚合、不校验 Key 的本机服务都不列 Key。
pub(super) fn manages_api_keys(relay: &RelayProfile) -> bool {
    !crate::official_login::is_official_login_profile(relay)
        && relay.relay_mode != RelayMode::Aggregate
        && !relay.uses_no_auth()
        && crate::gateway::accounts::relay_account_kind(relay).is_none()
}

/// 单 Key 供应商的 Key 有时只在 `api_key` 里（旧数据）：补成一个命名 Key，后面统一按标识操作。
pub(super) const DEFAULT_KEY_ID: &str = "default";

fn ensure_named_keys(relay: &mut RelayProfile) {
    if relay.api_keys.is_empty() && !relay.api_key.trim().is_empty() {
        relay.api_keys.push(RelayApiKey {
            id: DEFAULT_KEY_ID.to_string(),
            name: "默认".to_string(),
            api_key: relay.api_key.trim().to_string(),
        });
        relay.active_api_key_id = DEFAULT_KEY_ID.to_string();
    }
}

/// 供应商已保存的 Key（打码后），按保存顺序。不管 Key 的供应商返回空列表。
pub fn provider_keys(relay: &RelayProfile) -> Vec<ProviderKeyView> {
    if !manages_api_keys(relay) {
        return Vec::new();
    }
    let mut relay = relay.clone();
    ensure_named_keys(&mut relay);
    relay
        .api_keys
        .iter()
        .filter(|entry| !entry.api_key.trim().is_empty())
        .map(|entry| ProviderKeyView {
            id: entry.id.clone(),
            name: custom_key_name(&entry.name).unwrap_or_default(),
            masked: mask_api_key(&entry.api_key),
        })
        .collect()
}

/// 新填的 Key：去掉首尾空白，不能为空、不能夹空白（多半是一次粘了好几个）。
fn clean_new_key(key: &str) -> anyhow::Result<String> {
    let key = key.trim();
    if key.is_empty() {
        bail!("API Key 为空");
    }
    if key.chars().any(char::is_whitespace) {
        bail!("Key 里不能有空格或换行，多个 Key 请逐个添加");
    }
    Ok(key.to_string())
}

/// 找到要改 Key 的供应商；订阅账号这类不用 Key 的报错。
fn keyed_provider_mut<'a>(
    gateway: &'a mut GatewaySettings,
    id: &str,
) -> anyhow::Result<&'a mut GatewayProvider> {
    let Some(provider) = gateway
        .providers
        .iter_mut()
        .find(|provider| provider.relay.id == id)
    else {
        bail!("供应商不存在：{id}");
    };
    crate::gateway::codex_link::ensure_unlinked(provider)?;
    if !manages_api_keys(&provider.relay) {
        bail!("这个供应商不用 API Key（订阅账号请重新登录）");
    }
    ensure_named_keys(&mut provider.relay);
    Ok(provider)
}

fn keyed_relay_mut<'a>(
    gateway: &'a mut GatewaySettings,
    id: &str,
) -> anyhow::Result<&'a mut RelayProfile> {
    Ok(&mut keyed_provider_mut(gateway, id)?.relay)
}

/// 改完 Key 后整理：当前选中的 Key 被删时换成第一个，`api_key` 跟上，导入时带的 auth / config 文本同步。
fn finish_key_edit(relay: &mut RelayProfile) -> anyhow::Result<()> {
    crate::relay_config::normalize_relay_profile_for_storage(relay)?;
    crate::relay_config::sync_stored_api_key(relay)
}

/// 给供应商再加一个 Key（#2782）。新 Key 的标识不和现有的重复。返回刷新后的网关状态。
pub fn add_provider_key(
    store: &GatewayStore,
    id: &str,
    key: &str,
) -> anyhow::Result<GatewaySettings> {
    let key = clean_new_key(key)?;
    store.update(|gateway| {
        let relay = keyed_relay_mut(gateway, id)?;
        if relay
            .api_keys
            .iter()
            .any(|entry| entry.api_key.trim() == key)
        {
            bail!("这个 Key 已经在列表里了");
        }
        let number = (relay.api_keys.len() + 1..)
            .find(|number| {
                let candidate = format!("key-{number}");
                !relay.api_keys.iter().any(|entry| entry.id == candidate)
            })
            .unwrap_or_default();
        let key_id = format!("key-{number}");
        relay.api_keys.push(RelayApiKey {
            id: key_id,
            name: format!("Key {number}"),
            api_key: key,
        });
        finish_key_edit(relay)
    })?;
    store.load()
}

/// 把某个 Key 换成新值（#2782），标识不变。这个 Key 的冷却、停用、限速计数和会话固定一并清掉。
pub fn replace_provider_key(
    store: &GatewayStore,
    id: &str,
    key_id: &str,
    key: &str,
) -> anyhow::Result<GatewaySettings> {
    let key = clean_new_key(key)?;
    store.update(|gateway| {
        let relay = keyed_relay_mut(gateway, id)?;
        if relay
            .api_keys
            .iter()
            .any(|entry| entry.id != key_id && entry.api_key.trim() == key)
        {
            bail!("这个 Key 已经在列表里了");
        }
        let Some(entry) = relay.api_keys.iter_mut().find(|entry| entry.id == key_id) else {
            bail!("这个 Key 已经不在了，刷新后再试");
        };
        entry.api_key = key;
        finish_key_edit(relay)
    })?;
    store.load()
}

/// 删掉某个 Key（#2782）。至少要留一个：最后一个只能替换，不能删。
/// 删的是当前选中的 Key 时改选第一个；固定到它的会话下次重新选 Key。
pub fn delete_provider_key(
    store: &GatewayStore,
    id: &str,
    key_id: &str,
) -> anyhow::Result<GatewaySettings> {
    store.update(|gateway| {
        let provider = keyed_provider_mut(gateway, id)?;
        let Some(position) = provider
            .relay
            .api_keys
            .iter()
            .position(|entry| entry.id == key_id)
        else {
            bail!("这个 Key 已经不在了，刷新后再试");
        };
        let remaining = provider
            .relay
            .api_keys
            .iter()
            .filter(|entry| entry.id != key_id && !entry.api_key.trim().is_empty())
            .count();
        if remaining == 0 {
            bail!("至少要保留一个 Key；要换掉它请用「替换」");
        }
        provider.relay.api_keys.remove(position);
        finish_key_edit(&mut provider.relay)
    })?;
    store.load()
}

/// 只改供应商的价格与独立代理（订阅账号也能改；地址、Key、模型不动）。
/// `model_prices` 为 `None` 时保留原来按模型的价格。
pub fn set_provider_extras(
    store: &GatewayStore,
    id: &str,
    price: Option<ProviderPrice>,
    model_prices: Option<BTreeMap<String, ProviderPrice>>,
    proxy: &str,
) -> anyhow::Result<GatewaySettings> {
    update_provider_extras(store, id, price, model_prices, Some(proxy))
}

/// 未提交独立代理时保留写锁内的最新值；只有显式空串才清空它。
pub fn update_provider_extras(
    store: &GatewayStore,
    id: &str,
    price: Option<ProviderPrice>,
    model_prices: Option<BTreeMap<String, ProviderPrice>>,
    proxy: Option<&str>,
) -> anyhow::Result<GatewaySettings> {
    let proxy = proxy.map(clean_proxy).transpose()?;
    store.update(|gateway| {
        let Some(provider) = gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == id)
        else {
            bail!("供应商不存在：{id}");
        };
        provider.price = clean_price(price);
        if let Some(prices) = model_prices {
            provider.model_prices = clean_model_prices(prices);
        }
        if let Some(proxy) = proxy {
            provider.proxy = proxy;
        }
        Ok(())
    })?;
    store.load()
}

/// 供应商的主动限速（#1130 / #2726）：每个 Key 每分钟最多请求数、同时进行的最多请求数。
/// None 或 0 表示不限。只影响网关发请求时怎么选 Key，不用重写 Agent 配置。
pub fn set_provider_limits(
    store: &GatewayStore,
    id: &str,
    rpm: Option<u32>,
    concurrency: Option<u32>,
) -> anyhow::Result<GatewaySettings> {
    store.update(|gateway| {
        let Some(provider) = gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == id)
        else {
            bail!("供应商不存在：{id}");
        };
        provider.key_rpm = rpm.filter(|value| *value > 0);
        provider.key_concurrency = concurrency.filter(|value| *value > 0);
        Ok(())
    })?;
    store.load()
}

/// 界面上看到的 new-api 访问令牌（#2793）：只有打码后的令牌和用户 ID，原文不出后端。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewApiAccessView {
    pub masked: String,
    pub user_id: String,
}

/// 供应商已保存的 new-api 访问令牌（打码后）；没配置返回 None。
pub fn provider_newapi_access(provider: &GatewayProvider) -> Option<NewApiAccessView> {
    provider
        .newapi_access
        .as_ref()
        .filter(|access| !access.token.trim().is_empty())
        .map(|access| NewApiAccessView {
            masked: mask_api_key(&access.token),
            user_id: access.user_id.clone(),
        })
}

/// 改 new-api 访问令牌（#2793）。`token` 为 None 或空串表示沿用已保存的（只改用户 ID）；
/// `clear` 为 true 时删掉令牌和用户 ID，之后不再查账户余额。用户 ID 只能是数字或留空。
pub fn set_provider_newapi_access(
    store: &GatewayStore,
    id: &str,
    token: Option<&str>,
    user_id: &str,
    clear: bool,
) -> anyhow::Result<GatewaySettings> {
    let token = token.map(str::trim).filter(|token| !token.is_empty());
    if token.is_some_and(|token| token.chars().any(char::is_whitespace)) {
        bail!("访问令牌里不能有空格或换行");
    }
    let user_id = user_id.trim();
    if !user_id.chars().all(|char| char.is_ascii_digit()) {
        bail!("用户 ID 只能是数字（new-api 个人设置里能看到）");
    }
    store.update(|gateway| {
        let Some(provider) = gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == id)
        else {
            bail!("供应商不存在：{id}");
        };
        if clear {
            provider.newapi_access = None;
            return Ok(());
        }
        let token = match (token, provider.newapi_access.as_ref()) {
            (Some(token), _) => token.to_string(),
            (None, Some(saved)) if !saved.token.trim().is_empty() => saved.token.clone(),
            _ => bail!("访问令牌为空"),
        };
        provider.newapi_access = Some(crate::relay_billing::NewApiAccess {
            token,
            user_id: user_id.to_string(),
        });
        Ok(())
    })?;
    store.load()
}

/// 访问令牌绑定的站点：上游地址的协议 + 主机 + 端口。换了站点就不能再把令牌发过去。
fn newapi_access_origin(relay: &RelayProfile) -> Option<String> {
    let base = if relay.upstream_base_url.trim().is_empty() {
        relay.base_url.trim()
    } else {
        relay.upstream_base_url.trim()
    };
    reqwest::Url::parse(base).ok().map(|url| {
        format!(
            "{}://{}:{}",
            url.scheme(),
            url.host_str().unwrap_or_default(),
            url.port_or_known_default().unwrap_or_default()
        )
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderWindowSnapshot {
    pub models: Vec<String>,
    pub windows: BTreeMap<String, u64>,
    pub fallback: Option<u64>,
    pub auto_compact: ProviderAutoCompact,
    pub max_output_tokens: ProviderMaxOutputTokens,
}

/// 未传的列保持原值。提供基线时只合并改过的单元格，三列与同步记录同时写盘。
#[derive(Debug, Default)]
pub struct ProviderWindowEdit {
    pub windows: Option<BTreeMap<String, u64>>,
    pub fallback: Option<u64>,
    pub auto_compact: Option<ProviderAutoCompact>,
    pub max_output_tokens: Option<ProviderMaxOutputTokens>,
    pub original: Option<ProviderWindowSnapshot>,
    pub synced: Vec<super::meta_sync::WindowPick>,
}

fn merge_window_value<T: Copy + PartialEq>(
    current: Option<T>,
    edited: Option<T>,
    original: Option<Option<T>>,
) -> anyhow::Result<Option<T>> {
    let Some(original) = original else {
        return Ok(edited);
    };
    if original == edited {
        return Ok(current);
    }
    if original != current && current != edited {
        bail!("模型窗口、最大输出或压缩阈值已在其他窗口更新，请重新打开后再编辑");
    }
    Ok(edited)
}

fn merge_window_column<T: Copy + PartialEq>(
    current: &mut BTreeMap<String, T>,
    edited: BTreeMap<String, T>,
    original: Option<&BTreeMap<String, T>>,
    removed: &BTreeSet<String>,
) -> anyhow::Result<()> {
    let Some(original) = original else {
        *current = edited;
        return Ok(());
    };
    let by_name = |values: &BTreeMap<String, T>| {
        values
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), *value))
            .collect::<BTreeMap<_, _>>()
    };
    let before = by_name(original);
    let after = by_name(&edited);
    let live = by_name(current);
    let mut changed = BTreeSet::new();
    for name in before.keys().chain(after.keys()) {
        if before.get(name) == after.get(name) || !changed.insert(name.clone()) {
            continue;
        }
        if removed.contains(name) {
            bail!("模型已在其他窗口移除，请重新打开后再编辑：{name}");
        }
        merge_window_value(
            live.get(name).copied(),
            after.get(name).copied(),
            Some(before.get(name).copied()),
        )?;
    }
    current.retain(|name, _| !changed.contains(&name.to_ascii_lowercase()));
    current.extend(
        edited
            .into_iter()
            .filter(|(name, _)| changed.contains(&name.to_ascii_lowercase())),
    );
    Ok(())
}

fn clean_limits(models: BTreeMap<String, u64>) -> BTreeMap<String, u64> {
    models
        .into_iter()
        .map(|(model, limit)| (model.trim().to_string(), limit))
        .filter(|(model, limit)| !model.is_empty() && *limit > 0)
        .collect()
}

pub fn save_provider_window_edit(
    store: &GatewayStore,
    id: &str,
    edit: ProviderWindowEdit,
) -> anyhow::Result<GatewaySettings> {
    let original = edit.original.as_ref();
    let auto_compact = edit.auto_compact.map(clean_auto_compact).transpose()?;
    let (gateway, ()) = super::meta_sync::with_provider(store, id, |provider| {
        let mut removed = BTreeSet::new();
        if let Some(snapshot) = original {
            let live = route::relay_models(&provider.relay);
            for model in &snapshot.models {
                if !live.iter().any(|name| name.eq_ignore_ascii_case(model)) {
                    removed.insert(model.to_ascii_lowercase());
                }
            }
        }
        if let Some(windows) = edit.windows {
            merge_window_column(
                &mut provider.model_windows,
                clean_limits(windows),
                original.map(|s| &s.windows),
                &removed,
            )?;
            provider.context_window = merge_window_value(
                provider.context_window,
                edit.fallback.filter(|value| *value > 0),
                original.map(|s| s.fallback),
            )?;
            super::meta_sync::record_window_sources(provider, &edit.synced);
        }
        if let Some(compact) = auto_compact {
            merge_window_column(
                &mut provider.auto_compact.models,
                compact.models,
                original.map(|s| &s.auto_compact.models),
                &removed,
            )?;
            provider.auto_compact.fallback = merge_window_value(
                provider.auto_compact.fallback,
                compact.fallback,
                original.map(|s| s.auto_compact.fallback),
            )?;
        }
        if let Some(max) = edit.max_output_tokens {
            merge_window_column(
                &mut provider.model_max_output_tokens,
                clean_limits(max.models),
                original.map(|s| &s.max_output_tokens.models),
                &removed,
            )?;
            let current = provider.max_output_tokens.or_else(|| {
                (provider.relay.anthropic_max_tokens > 0)
                    .then_some(provider.relay.anthropic_max_tokens)
            });
            let fallback = merge_window_value(
                current,
                max.fallback.filter(|value| *value > 0),
                original.map(|s| s.max_output_tokens.fallback),
            )?;
            if original.is_none() || current != fallback {
                provider.max_output_tokens = fallback;
                provider.relay.anthropic_max_tokens = fallback.unwrap_or(0);
            }
        }
        Ok(())
    })?;
    Ok(gateway)
}

/// 供应商的上下文窗口：按模型的（键是上游模型名）和其余模型用的默认值。0 或不写表示不设。
/// 窗口会写进 Agent 的模型资料，保存后要重新写一遍 Agent 配置（调用方负责）。
pub fn set_provider_windows(
    store: &GatewayStore,
    id: &str,
    windows: BTreeMap<String, u64>,
    fallback: Option<u64>,
) -> anyhow::Result<GatewaySettings> {
    save_provider_window_edit(
        store,
        id,
        ProviderWindowEdit {
            windows: Some(windows),
            fallback,
            ..Default::default()
        },
    )
}

/// 供应商的最大输出 tokens：按模型的（键是上游模型名）和其余模型用的默认值。0 或不写表示不设。
/// 会写进 Agent 模型目录，并在请求转发到上游时生效；保存后由调用方刷新 Agent 配置。
pub fn set_provider_max_output_tokens(
    store: &GatewayStore,
    id: &str,
    models: BTreeMap<String, u64>,
    fallback: Option<u64>,
) -> anyhow::Result<GatewaySettings> {
    save_provider_window_edit(
        store,
        id,
        ProviderWindowEdit {
            max_output_tokens: Some(ProviderMaxOutputTokens { models, fallback }),
            ..Default::default()
        },
    )
}

/// 供应商的自动压缩阈值（#3100）：按模型的（键是上游模型名）和其余模型用的默认值，单位是窗口的百分比，
/// 整表替换。空表加 `fallback = None` 即清掉，回到 Codex 默认。百分比要在 1~100 之间，保留两位小数。
/// 阈值写进 Agent 的模型资料，保存后要重新写一遍 Agent 配置（调用方负责）。
pub fn set_provider_auto_compact(
    store: &GatewayStore,
    id: &str,
    auto_compact: crate::gateway::store::ProviderAutoCompact,
) -> anyhow::Result<GatewaySettings> {
    save_provider_window_edit(store, id, ProviderWindowEdit {
        auto_compact: Some(auto_compact), ..Default::default()
    })
}

fn clean_auto_compact(auto_compact: ProviderAutoCompact) -> anyhow::Result<ProviderAutoCompact> {
    let clean = |percent: f64| -> anyhow::Result<f64> {
        if !crate::gateway::store::ProviderAutoCompact::valid_percent(percent) {
            bail!("自动压缩阈值要在 1% ~ 100% 之间：{percent}");
        }
        Ok((percent * 100.0).round() / 100.0)
    };
    let mut models = BTreeMap::new();
    for (model, percent) in auto_compact.models {
        let model = model.trim().to_string();
        if !model.is_empty() {
            models.insert(model, clean(percent)?);
        }
    }
    let fallback = auto_compact.fallback.map(clean).transpose()?;
    Ok(ProviderAutoCompact { models, fallback })
}

/// 供应商一个模型的思考等级：内置资料里的（不含用户改过的），界面拿它当没改时的显示值。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelReasoningView {
    pub model: String,
    pub builtin_levels: Vec<String>,
    pub builtin_default: Option<String>,
}

/// 供应商各模型内置的思考等级（按这家的模型列表顺序）。认不出的模型借用通用模板的档位。
pub fn provider_reasoning(
    gateway: &GatewaySettings,
    id: &str,
) -> anyhow::Result<Vec<ModelReasoningView>> {
    let provider = gateway
        .provider(id)
        .with_context(|| format!("供应商不存在：{id}"))?;
    let mut builtin = provider.relay.clone();
    builtin.model_metadata.clear();
    let catalog = crate::aggregate_catalog::build_member_catalog(&builtin)?;
    let entries = catalog["models"].as_array().cloned().unwrap_or_default();
    Ok(route::relay_models(&provider.relay)
        .into_iter()
        .map(|model| {
            let entry = entries.iter().find(|entry| {
                entry["slug"]
                    .as_str()
                    .is_some_and(|slug| slug.eq_ignore_ascii_case(&model))
            });
            let builtin_levels = entry
                .and_then(|entry| entry["supported_reasoning_levels"].as_array())
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(|level| {
                            level["effort"]
                                .as_str()
                                .or_else(|| level.as_str())
                                .map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let builtin_default = entry
                .and_then(|entry| entry["default_reasoning_level"].as_str())
                .map(str::to_string);
            ModelReasoningView {
                model,
                builtin_levels,
                builtin_default,
            }
        })
        .collect())
}

/// 保存供应商的模型资料（按模型的思考等级、默认等级、思考参数怎么发），格式与直连模式的
/// 「模型配置」一致。写进 Agent 的模型目录，保存后要重新写一遍 Agent 配置（调用方负责）。
pub fn set_provider_metadata(
    store: &GatewayStore,
    id: &str,
    metadata: &str,
) -> anyhow::Result<GatewaySettings> {
    save_provider_metadata_edit(store, id, metadata, None, &[])
}

pub fn save_provider_metadata_edit(
    store: &GatewayStore,
    id: &str,
    metadata: &str,
    original: Option<&str>,
    synced: &[super::meta_sync::ReasoningPick],
) -> anyhow::Result<GatewaySettings> {
    crate::relay_config::parse_model_metadata_map(metadata)?;
    let (gateway, ()) = super::meta_sync::with_provider(store, id, |provider| {
        if let Some(original) = original {
            let current = provider.relay.model_metadata.trim();
            if original.trim() != current && metadata.trim() != current {
                bail!("模型资料已在其他窗口更新，请重新打开后再编辑");
            }
        }
        provider.relay.model_metadata = metadata.trim().to_string();
        super::meta_sync::record_reasoning_sources(provider, synced);
        Ok(())
    })?;
    Ok(gateway)
}

/// 删除网关供应商：同时清掉路由组里指向它的成员和 Agent「挑选」里的记录，以及内存里按 id 记的
/// Key 健康、额度、速度（id 会被之后添加的供应商复用，比如重新登录的 `chatgpt`）。
/// 直连模式的数据不受影响。
/// 引用 Codex 直连供应商的不能在这里删（它跟着直连供应商走，见 [`crate::gateway::codex_link`]）。
pub fn delete_provider(store: &GatewayStore, id: &str) -> anyhow::Result<GatewaySettings> {
    let _guard = AGENT_CONFIG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let (gateway, ()) = store.update(|gateway| {
        let Some(provider) = gateway.provider(id) else {
            bail!("供应商不存在：{id}");
        };
        crate::gateway::codex_link::ensure_deletable(provider)?;
        forget_provider_in(gateway, id);
        Ok(())
    })?;
    Ok(gateway)
}

/// 从池里去掉一个供应商，连同路由组、Agent 绑定里指向它的引用（删除供应商、直连供应商没了时的引用同步共用）。
/// 返回它原来在不在池里。只改内存里的状态，写盘和清 Key 健康由调用方负责。
pub(crate) fn forget_provider_in(gateway: &mut GatewaySettings, id: &str) -> bool {
    {
        let before = gateway.providers.len();
        // 先把价格存档：删掉（账号退出登录、直连供应商没了等）后「用量」里的旧记录
        // 还能按原价估算费用。只存价格，不存凭据等连接资料。
        for provider in gateway
            .providers
            .iter()
            .filter(|provider| provider.relay.id == id)
        {
            ProviderPriceArchive::remember(&mut gateway.forgotten_prices, provider, None);
        }
        gateway.providers.retain(|provider| provider.relay.id != id);
        if gateway.providers.len() == before {
            return false;
        }
        // 生图显式绑定失效后等待重新选择。移除配置项会恢复自动，可能转发给另一家。
        for selection in gateway.image_models.values_mut().chain(std::iter::once(&mut gateway.image_model)) {
            if selection.trim().split_once('/').is_some_and(|(provider, _)| provider.eq_ignore_ascii_case(id)) {
                *selection = super::images::IMAGE_OFF.to_string();
            }
        }
        // `<id>/…` 的成员一般指向它；但模型名本身带 `/`、被别的供应商声明的（如 OpenRouter 的
        // `openai/gpt-5`），以及还能匹配到别家模型的通配符，留着。
        // 共用的那份和各 Agent 自己的路由组都要清（#2972）。
        let remaining = gateway.providers.clone();
        let remaining = &remaining;
        for group in gateway.all_groups_mut().flatten() {
            group
                .members
                .retain(|member| route::member_outlives_provider(remaining, id, &member.model));
            // 图像输入模型指向它的也清掉，回到跟随默认（#3150）。
            if !group.image_input_model.is_empty()
                && !route::member_outlives_provider(remaining, id, &group.image_input_model)
            {
                group.image_input_model.clear();
            }
        }
        gateway.auto_groups.retain(|_, settings| {
            let before = settings.member_order.len();
            settings.member_order.retain(|known| known != id);
            let weight_removed = settings.member_weights.remove(id).is_some();
            let changed = settings.member_order.len() != before || weight_removed;
            !changed || *settings != AutoGroupSettings::default()
        });
        // Agent 绑定里指向它的模型也清掉（#2897）：默认模型、附加模型、分档模型、审批 / 标题模型
        // 留着 `<id>/…` 会让请求带着这个前缀落到别家上游。清空的单值字段回落到池里的默认。
        let outlives = |model: &str| {
            let (slug, _) = crate::model_suffix::parse_model_suffix(model.trim());
            route::member_outlives_provider(remaining, id, &slug)
        };
        for binding in gateway.bindings.values_mut() {
            for target in binding.native_model_defaults.values_mut() {
                if target.selection.provider_id == id {
                    target.selection.provider_removed = true;
                }
            }
            // 保留托管 slug，继续明确报错，不能清空后回落到 Codex 默认模型。
            for target in [
                &mut binding.memory_extract_target,
                &mut binding.memory_consolidation_target,
                &mut binding.claude_auto_mode_target,
            ] {
                if let Some(MemoryTarget::Provider { selection, .. }) = target
                    && selection.provider_id == id
                {
                    selection.provider_removed = true;
                }
            }
            binding.pool_exclude.retain(|excluded| excluded != id);
            binding.extra_models.retain(|model| outlives(model));
            binding.model_selections.retain(|selection| !selection.provider_id.eq_ignore_ascii_case(id));
            let selected_removed = binding.default_model_selection.as_ref().is_some_and(|selection| {
                let (model, _) = crate::model_suffix::parse_model_suffix(binding.model.trim());
                selection.provider_id.eq_ignore_ascii_case(id) && model.eq_ignore_ascii_case(&selection.model_name())
            });
            if binding.default_model_selection.as_ref().is_some_and(|selection| selection.provider_id.eq_ignore_ascii_case(id)) {
                binding.default_model_selection = None;
            }
            if selected_removed || !outlives(&binding.model) {
                binding.model.clear();
            }
            let roles = &mut binding.claude_roles;
            for field in [
                &mut binding.auto_review_model,
                &mut binding.title_model,
                &mut binding.compaction_model,
                &mut roles.opus,
                &mut roles.sonnet,
                &mut roles.haiku,
                &mut roles.subagent,
            ] {
                if !outlives(field) {
                    field.clear();
                }
            }
        }
    }
    true
}

/// 打开或关掉池里的某个供应商：关掉后不参与路由，也不出现在 Agent 的模型列表里。
pub fn set_provider_enabled(
    store: &GatewayStore,
    id: &str,
    enabled: bool,
) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        let Some(provider) = gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == id)
        else {
            bail!("供应商不存在：{id}");
        };
        provider.enabled = enabled;
        Ok(())
    })?;
    Ok(gateway)
}

/// 给哪几个 Agent 用池里的某个供应商：只改这些 Agent 绑定的 `pool_exclude`，不接入、不断开。
/// Claude 的「供应商」页用它一次管 Claude Desktop 和 Claude Code；还没接入的 Agent 也记下，接入后照这份名单用。
pub fn set_pool_member(
    store: &GatewayStore,
    agents: &[ToolId],
    id: &str,
    used: bool,
) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        if !gateway.providers.iter().any(|provider| provider.relay.id == id) {
            bail!("供应商不存在：{id}");
        }
        for agent in agents {
            let binding = gateway.bindings.entry(agent.as_str().to_string()).or_default();
            binding.pool_exclude.retain(|excluded| excluded != id);
            if !used {
                binding.pool_exclude.push(id.to_string());
            }
        }
        Ok(())
    })?;
    Ok(gateway)
}

/// 调整池里供应商的顺序（同一个模型有多家时按这个顺序尝试）。没列出的保持原顺序排在后面。
pub fn reorder_providers(store: &GatewayStore, ids: &[String]) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        let mut ordered: Vec<GatewayProvider> = Vec::new();
        for id in ids {
            if let Some(position) = gateway
                .providers
                .iter()
                .position(|provider| &provider.relay.id == id)
            {
                ordered.push(gateway.providers.remove(position));
            }
        }
        ordered.append(&mut gateway.providers);
        gateway.providers = ordered;
        Ok(())
    })?;
    Ok(gateway)
}

/// 新建 / 编辑模型组的输入。`id` 为空表示新建。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupInput {
    /// 省略时保留共享范围；显式空列表取消共享。
    #[serde(default)]
    pub shared_with: Option<Vec<String>>,
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub mode: GroupMode,
    #[serde(default)]
    pub sticky: GroupSticky,
    #[serde(default)]
    pub members: Vec<GroupMember>,
    /// 省略时保留已有组的状态，新组默认启用。
    #[serde(default)]
    pub disabled: Option<bool>,
    /// 隐藏成员：组里的模型不再单独出现在 Agent 的模型列表里。
    #[serde(default)]
    pub hide_members: bool,
    /// 手动模式下选中的成员。
    #[serde(default)]
    pub pick: String,
    /// 图像输入模型（#3150）：省略时保留已有组的设置（旧界面不认这个字段），空串表示跟随默认。
    #[serde(default)]
    pub image_input_model: Option<String>,
}

/// 保存模型组。成员去空、去重；不能直接包含自己。返回组 id。
pub fn save_group(
    store: &GatewayStore,
    input: &GroupInput,
) -> anyhow::Result<(GatewaySettings, String)> {
    save_group_for(store, None, input)
}

/// 同 [`save_group`]，改的是某个 Agent 自己的路由组（#2972）；`agent` 为空时改共用的那份。
/// 这个 Agent 第一次改路由组时先从共用的那份复制，别的 Agent 不受影响。
pub fn save_group_for(
    store: &GatewayStore,
    agent: Option<&str>,
    input: &GroupInput,
) -> anyhow::Result<(GatewaySettings, String)> {
    save_group_for_checked(store, agent, input, None)
}

/// 编辑器带上打开时的源组，在写锁内检查，避免重新创建已删除的组或覆盖并发编辑。
pub fn save_group_for_checked(
    store: &GatewayStore,
    agent: Option<&str>,
    input: &GroupInput,
    original: Option<&GatewayGroup>,
) -> anyhow::Result<(GatewaySettings, String)> {
    store.update(|gateway| {
        if let Some(original) = original {
            let groups = editable_groups(gateway, agent);
            if input.id.trim() != original.id || !groups.contains(original) {
                bail!("模型组已变化，请重新打开后再编辑");
            }
        }
        save_group_in(gateway, agent, input)
    })
}

/// 编辑器读取的组必须和写入目标使用同一套路由范围。统一路由开启后，
/// 即使传入的 Agent 已经有历史独立副本，也只能校验共享组。
fn editable_groups<'a>(gateway: &'a GatewaySettings, agent: Option<&str>) -> &'a [GatewayGroup] {
    match agent.map(str::trim).filter(|agent| !agent.is_empty()) {
        Some(agent) if !gateway.unified_routing => gateway
            .agent_groups
            .get(group_owner(agent))
            .map(Vec::as_slice)
            .unwrap_or_else(|| gateway.shared_groups()),
        _ => gateway.shared_groups(),
    }
}

/// 要改的那份路由组里按 id 找组。
fn group_in<'a>(
    gateway: &'a mut GatewaySettings,
    agent: Option<&str>,
    id: &str,
) -> anyhow::Result<&'a mut GatewayGroup> {
    gateway
        .groups_mut_for(agent)
        .iter_mut()
        .find(|group| group.id == id)
        .ok_or_else(|| anyhow::anyhow!("模型组不存在：{id}"))
}

/// 模型组卡片设置。省略的字段沿用当前设置。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupSettingsInput {
    pub id: String,
    pub mode: Option<GroupMode>,
    pub sticky: Option<GroupSticky>,
    pub hide_members: Option<bool>,
    pub pick: Option<String>,
}

/// 只更新卡片改动的字段，保留最新成员顺序和编辑器设置。
pub fn save_group_settings(
    store: &GatewayStore,
    input: &GroupSettingsInput,
) -> anyhow::Result<GatewaySettings> {
    save_group_settings_for(store, None, input)
}

/// 同 [`save_group_settings`]，改的是某个 Agent 自己的路由组（#2972）。
pub fn save_group_settings_for(
    store: &GatewayStore,
    agent: Option<&str>,
    input: &GroupSettingsInput,
) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        let group = group_in(gateway, agent, &input.id)?;
        if let Some(mode) = input.mode {
            group.mode = mode;
        }
        if let Some(sticky) = input.sticky {
            group.sticky = sticky;
        }
        if let Some(hide_members) = input.hide_members {
            group.hide_members = hide_members;
        }
        if let Some(pick) = &input.pick {
            group.pick = pick.trim().to_string();
        }
        Ok(())
    })?;
    Ok(gateway)
}

fn validate_order_mode(mode: GroupMode) -> anyhow::Result<()> {
    if !matches!(mode, GroupMode::InOrder | GroupMode::Rotate) {
        bail!("仅依次和轮换模式支持调整成员顺序");
    }
    Ok(())
}

fn ordered_group_members<'a, T>(
    current: impl IntoIterator<Item = (&'a str, T)>,
    models: &[String],
) -> anyhow::Result<Vec<T>> {
    // 旧数据里同一个成员可能出现多次：按出现次数逐个对上，不当作成员变化。
    let mut remaining: BTreeMap<&str, std::collections::VecDeque<T>> = BTreeMap::new();
    let mut count = 0;
    for (model, value) in current {
        remaining.entry(model).or_default().push_back(value);
        count += 1;
    }
    if count < 2 || count != models.len() {
        bail!("模型组成员已变化，请按最新列表重新排序");
    }
    models
        .iter()
        .map(|model| {
            remaining
                .get_mut(model.as_str())
                .and_then(std::collections::VecDeque::pop_front)
                .ok_or_else(|| anyhow::anyhow!("模型组成员已变化，请按最新列表重新排序"))
        })
        .collect()
}

/// 只重排模型组的成员，保留每个成员的权重和组的其它设置。
pub fn reorder_group_members(
    store: &GatewayStore,
    id: &str,
    models: &[String],
) -> anyhow::Result<GatewaySettings> {
    reorder_group_members_for(store, None, id, models)
}

/// 同 [`reorder_group_members`]，改的是某个 Agent 自己的路由组（#2972）。
pub fn reorder_group_members_for(
    store: &GatewayStore,
    agent: Option<&str>,
    id: &str,
    models: &[String],
) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        let group = group_in(gateway, agent, id)?;
        validate_order_mode(group.mode)?;
        let members = ordered_group_members(
            group
                .members
                .iter()
                .map(|member| (member.model.as_str(), member)),
            models,
        )?;
        group.members = members.into_iter().cloned().collect();
        Ok(())
    })?;
    Ok(gateway)
}

/// 只更新模型组开关，避免使用旧界面快照覆盖其它设置。
pub fn set_group_enabled(
    store: &GatewayStore,
    id: &str,
    enabled: bool,
) -> anyhow::Result<GatewaySettings> {
    set_group_enabled_for(store, None, id, enabled)
}

/// 同 [`set_group_enabled`]，改的是某个 Agent 自己的路由组（#2972）。
pub fn set_group_enabled_for(
    store: &GatewayStore,
    agent: Option<&str>,
    id: &str,
    enabled: bool,
) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        let group = group_in(gateway, agent, id)?;
        group.disabled = !enabled;
        Ok(())
    })?;
    Ok(gateway)
}

/// 只允许选择实际支持的客户端，内部绑定归到界面上的同一个 Agent。
fn group_share_targets(owner: Option<&str>, targets: &[String]) -> anyhow::Result<Vec<String>> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let supported = |id: &str| matches!(id, "codex" | "claude" | "grok") || agents::spec(id).is_some();
    let Some(owner) = owner.filter(|id| supported(id)) else {
        bail!("请先选择模型组所属的 Agent");
    };
    let mut result = Vec::new();
    for target in targets {
        let target = group_owner(target.trim());
        if target == owner {
            continue;
        }
        if !supported(target) {
            bail!("不支持共享到该 Agent：{target}");
        }
        if !result.iter().any(|id| id == target) {
            result.push(target.to_string());
        }
    }
    Ok(result)
}

/// 在同一个 store.update 里检查源端和所有接收端。只排除正在编辑的那一份，
/// 从旧版共用组复制来的同 ID 组仍是不同的组，不能静默覆盖。
fn validate_group_sharing(
    gateway: &GatewaySettings,
    owner: Option<&str>,
    group: &GatewayGroup,
) -> anyhow::Result<()> {
    let check = |target: &str, other: &GatewayGroup| -> anyhow::Result<()> {
        if group.conflicts_with(other) {
            bail!("{target} 已有同名或同 ID 的模型组「{}」(group/{})，请先解决冲突", other.name, other.id);
        }
        Ok(())
    };
    if let Some(owner) = owner {
        for (_, incoming) in gateway.incoming_groups(owner) {
            check(owner, incoming)?;
        }
        for target in &group.shared_with {
            for other in gateway.agent_groups.get(target).unwrap_or(&gateway.groups) {
                check(target, other)?;
            }
            for (source, other) in gateway.incoming_groups(target) {
                if source != owner || other.id != group.id {
                    check(target, other)?;
                }
            }
        }
    } else {
        // 旧入口仍可修改 groups，只影响没有自定义配置的接收端。
        for other in gateway.agent_groups.values().flatten() {
            for target in &other.shared_with {
                if !gateway.has_own_groups(target) {
                    check(target, other)?;
                }
            }
        }
    }
    Ok(())
}

fn save_group_in(
    gateway: &mut GatewaySettings,
    agent: Option<&str>,
    input: &GroupInput,
) -> anyhow::Result<String> {
    let name = input.name.trim();
    if name.is_empty() {
        bail!("请填写模型组名称");
    }
    let id = if input.id.trim().is_empty() {
        gateway.unique_slug(name, true)
    } else {
        input.id.trim().to_string()
    };
    let own = format!("{GROUP_MODEL_PREFIX}{id}");
    let mut members: Vec<GroupMember> = Vec::new();
    for member in &input.members {
        let model = member.model.trim();
        if model.is_empty() || model.eq_ignore_ascii_case(&own) {
            continue;
        }
        if !members.iter().any(|known| known.model == model) {
            members.push(GroupMember {
                model: model.to_string(),
                weight: member.weight.max(1),
            });
        }
    }
    if members.is_empty() {
        bail!("模型组至少要有一个成员");
    }
    let owner = agent.map(str::trim).filter(|id| !id.is_empty()).map(group_owner);
    let groups = editable_groups(gateway, owner);
    let existing = groups.iter().find(|known| known.id == id);
    let shared_with = match &input.shared_with {
        Some(targets) => group_share_targets(owner, targets)?,
        None => existing.map(|group| group.shared_with.clone()).unwrap_or_default(),
    };
    let mut group = GatewayGroup {
        id: id.clone(),
        shared_with,
        name: name.to_string(),
        disabled: input
            .disabled
            .unwrap_or_else(|| existing.is_some_and(|existing| existing.disabled)),
        mode: input.mode,
        sticky: input.sticky,
        members,
        hide_members: input.hide_members,
        pick: input.pick.trim().to_string(),
        image_input_model: match &input.image_input_model {
            Some(model) => model.trim().to_string(),
            None => existing
                .map(|existing| existing.image_input_model.clone())
                .unwrap_or_default(),
        },
        extra: Default::default(),
    };
    if group.image_input_model.eq_ignore_ascii_case(&own) {
        bail!("图像输入模型不能是这个组自己");
    }
    validate_group_sharing(gateway, owner, &group)?;
    if let Some(other) = groups.iter().find(|other| {
        other.id != id && (!other.shared_with.is_empty() || !group.shared_with.is_empty())
            && group.conflicts_with(other)
    }) {
        bail!("已有同名或同 ID 的模型组「{}」(group/{})，请先解决冲突", other.name, other.id);
    }
    let groups = gateway.groups_mut_for(owner);
    match groups.iter_mut().find(|known| known.id == id) {
        Some(existing) => {
            // 更新版本写的未知字段跟着原来的组走。
            group.extra = std::mem::take(&mut existing.extra);
            *existing = group;
        }
        None => groups.push(group),
    }
    Ok(id)
}

/// 保存自动组的设置（键是模型名，不分大小写）。和默认一样时删掉记录，自动组回到「没改过」。
pub fn save_auto_group(
    store: &GatewayStore,
    model: &str,
    settings: AutoGroupSettings,
) -> anyhow::Result<GatewaySettings> {
    let hidden = settings.hidden;
    save_auto_group_with_hidden(store, model, settings, Some(hidden))
}

/// 自动组卡片只提交发生变化的字段，省略项沿用保存时的最新设置。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoGroupSettingsInput {
    pub mode: Option<GroupMode>,
    pub sticky: Option<GroupSticky>,
    pub hide_members: Option<bool>,
    pub pick: Option<String>,
    /// 局部更新指定成员（键为 `<供应商 id>/<模型>` 或 `<供应商 id>`）的权重；
    /// 省略时沿用已有权重，传入 `<= 1` 时回到默认权重 1。
    pub member_weights: Option<BTreeMap<String, u32>>,
}

/// 将自动组成员权重键（`<供应商 id>/<模型>` 或 `<供应商 id>`）归一化为供应商 id。
fn auto_group_member_provider_id(gateway: &GatewaySettings, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(provider) = gateway.provider(trimmed) {
        return Some(provider.relay.id.clone());
    }
    if let Some((prefix, _)) = trimmed.split_once('/') {
        let prefix = prefix.trim();
        if let Some(provider) = gateway.provider(prefix) {
            return Some(provider.relay.id.clone());
        }
        if !prefix.is_empty() {
            return Some(prefix.to_string());
        }
    }
    Some(trimmed.to_string())
}

fn apply_auto_group_member_weights(
    gateway: &GatewaySettings,
    target: &mut BTreeMap<String, u32>,
    updates: &BTreeMap<String, u32>,
) {
    for (raw_key, &weight) in updates {
        let Some(provider_id) = auto_group_member_provider_id(gateway, raw_key) else {
            continue;
        };
        if weight <= 1 {
            target.remove(&provider_id);
        } else {
            target.insert(provider_id, weight);
        }
    }
}

/// 局部更新指定模型的自动组。模型名不区分大小写，省略字段沿用当前值。
/// 独立的启停状态和成员顺序由各自的命令保存。
pub fn save_auto_group_settings(
    store: &GatewayStore,
    model: &str,
    input: &AutoGroupSettingsInput,
) -> anyhow::Result<GatewaySettings> {
    let key = model.trim().to_ascii_lowercase();
    if key.is_empty() {
        bail!("没有指定自动组的模型");
    }
    let (gateway, ()) = store.update(|gateway| {
        let mut settings = gateway.auto_groups.get(&key).cloned().unwrap_or_default();
        if let Some(mode) = input.mode {
            settings.mode = mode;
        }
        if let Some(sticky) = input.sticky {
            settings.sticky = sticky;
        }
        if let Some(hide_members) = input.hide_members {
            settings.hide_members = hide_members;
        }
        if let Some(pick) = &input.pick {
            settings.pick = pick.trim().to_string();
        }
        if let Some(weights) = &input.member_weights {
            apply_auto_group_member_weights(gateway, &mut settings.member_weights, weights);
        }
        if settings == AutoGroupSettings::default() {
            gateway.auto_groups.remove(&key);
        } else {
            gateway.auto_groups.insert(key.clone(), settings);
        }
        Ok(())
    })?;
    Ok(gateway)
}

/// `hidden` 省略时保留当前状态，避免其它窗口的设置修改覆盖开关。
pub fn save_auto_group_with_hidden(
    store: &GatewayStore,
    model: &str,
    settings: AutoGroupSettings,
    hidden: Option<bool>,
) -> anyhow::Result<GatewaySettings> {
    let key = model.trim().to_ascii_lowercase();
    if key.is_empty() {
        bail!("没有指定自动组的模型");
    }
    let (gateway, _) = store.update(|gateway| {
        let mut settings = settings;
        let current = gateway.auto_groups.get(&key);
        settings.hidden = hidden.unwrap_or_else(|| current.is_some_and(|current| current.hidden));
        settings.pick = settings.pick.trim().to_string();
        let raw_weights = std::mem::take(&mut settings.member_weights);
        apply_auto_group_member_weights(gateway, &mut settings.member_weights, &raw_weights);
        if settings == AutoGroupSettings::default() {
            gateway.auto_groups.remove(&key);
        } else {
            gateway.auto_groups.insert(key.clone(), settings);
        }
        Ok(())
    })?;
    Ok(gateway)
}

/// 只重排自动组的可见成员，不移动停用供应商原先占用的槽位。
pub fn reorder_auto_group_members(
    store: &GatewayStore,
    model: &str,
    models: &[String],
) -> anyhow::Result<GatewaySettings> {
    let model = model.trim();
    let key = model.to_ascii_lowercase();
    let (gateway, ()) = store.update(|gateway| {
        let mut settings = route::auto_group_settings(gateway, model);
        validate_order_mode(settings.mode)?;
        let matching: Vec<_> = gateway
            .providers
            .iter()
            .filter_map(|provider| {
                route::relay_models(&provider.relay)
                    .into_iter()
                    .find(|known| known.eq_ignore_ascii_case(model))
                    .map(|known| (provider, known))
            })
            .collect();
        // 自动组卡片使用第一个已启用供应商公布的模型拼写。
        let name = matching
            .iter()
            .find(|(provider, _)| provider.enabled)
            .map(|(_, known)| known.as_str())
            .ok_or_else(|| anyhow::anyhow!("自动组不存在：{model}"))?;
        let visible: Vec<_> = matching
            .iter()
            .filter(|(provider, _)| provider.enabled)
            .map(|(provider, _)| {
                let id = provider.relay.id.as_str();
                (format!("{id}/{name}"), id)
            })
            .collect();
        let ordered = ordered_group_members(
            visible.iter().map(|(model, id)| (model.as_str(), *id)),
            models,
        )?;
        let active: BTreeSet<_> = ordered.iter().copied().collect();
        let mut ordered = ordered.into_iter();
        let mut seen = BTreeSet::new();
        settings.member_order = settings
            .member_order
            .iter()
            .map(String::as_str)
            .filter(|id| gateway.provider(id).is_some())
            .chain(
                matching
                    .iter()
                    .map(|(provider, _)| provider.relay.id.as_str()),
            )
            .filter(|id| seen.insert(*id))
            .map(|id| {
                if active.contains(id) {
                    ordered.next().expect("validated active member permutation")
                } else {
                    id
                }
                .to_string()
            })
            .collect();
        gateway.auto_groups.insert(key, settings);
        Ok(())
    })?;
    Ok(gateway)
}

/// 清空所有自动组设置的自定义成员顺序，使自动组恢复按共享供应商顺序排列。
/// 保留权重、路由方式、会话固定、隐藏状态、隐藏成员、手动选中及未知字段；
/// 清空后等于默认值的自动组记录会被移除。用户自建组与各 Agent 的组不受影响。
pub fn sync_auto_groups_to_provider_order(
    store: &GatewayStore,
) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        gateway.auto_groups.retain(|_, settings| {
            settings.member_order.clear();
            *settings != AutoGroupSettings::default()
        });
        Ok(())
    })?;
    Ok(gateway)
}

/// 只更新自动组开关，保留当前模式、成员设置和未知字段。
pub fn set_auto_group_enabled(
    store: &GatewayStore,
    model: &str,
    enabled: bool,
) -> anyhow::Result<GatewaySettings> {
    let key = model.trim().to_ascii_lowercase();
    if key.is_empty() {
        bail!("没有指定自动组的模型");
    }
    let (gateway, ()) = store.update(|gateway| {
        let settings = gateway.auto_groups.entry(key.clone()).or_default();
        settings.hidden = !enabled;
        if *settings == AutoGroupSettings::default() {
            gateway.auto_groups.remove(&key);
        }
        Ok(())
    })?;
    Ok(gateway)
}

/// 删除模型组：其它组里引用它的成员一并去掉。
pub fn delete_group(store: &GatewayStore, id: &str) -> anyhow::Result<GatewaySettings> {
    delete_group_for(store, None, id)
}

/// 同 [`delete_group`]，删的是某个 Agent 自己的路由组（#2972），只清这个 Agent 的组里对它的引用。
pub fn delete_group_for(
    store: &GatewayStore,
    agent: Option<&str>,
    id: &str,
) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        let groups = gateway.groups_mut_for(agent);
        let before = groups.len();
        groups.retain(|group| group.id != id);
        if groups.len() == before {
            bail!("模型组不存在：{id}");
        }
        let reference = format!("{GROUP_MODEL_PREFIX}{id}");
        for group in groups.iter_mut() {
            group.members.retain(|member| member.model != reference);
            if group.image_input_model.eq_ignore_ascii_case(&reference) {
                group.image_input_model.clear();
            }
        }
        Ok(())
    })?;
    Ok(gateway)
}

/// 绑定解析后的默认模型，UI 展示用。
pub fn resolved_default_model(gateway: &GatewaySettings, binding: &AgentBinding) -> String {
    route::binding_default_model(gateway, binding)
}

#[cfg(test)]
mod tests {
    #[test]
    fn restored_gateway_retries_temporary_auth_refresh_conflict() {
        let mut attempts = 0;
        let restored = super::retry_reapply_on_auth_refresh(
            || {
                attempts += 1;
                if attempts == 1 {
                    return Err(anyhow::Error::new(
                        crate::official_login::NativeAuthRefreshInProgress,
                    )
                    .context("重新接入 codex 失败"));
                }
                Ok(1)
            },
            2,
            std::time::Duration::ZERO,
        );
        assert_eq!(restored.unwrap(), 1);
        assert_eq!(attempts, 2);
    }

    #[test]
    fn restored_gateway_limits_retries_to_auth_refresh_conflicts() {
        for (refreshing, expected_attempts) in [(true, 3), (false, 1)] {
            let mut attempts = 0;
            let result = super::retry_reapply_on_auth_refresh(
                || {
                    attempts += 1;
                    if refreshing {
                        Err(crate::official_login::NativeAuthRefreshInProgress.into())
                    } else {
                        Err(anyhow::anyhow!("配置无法写入"))
                    }
                },
                2,
                std::time::Duration::ZERO,
            );
            assert_eq!(
                result.unwrap_err().is::<crate::official_login::NativeAuthRefreshInProgress>(),
                refreshing
            );
            assert_eq!(attempts, expected_attempts);
        }
    }

    use super::*;
    use crate::settings::{
        AggregateRelayMember, AggregateRelayProfile, AggregateRelayStrategy, RelaySessionProvider,
    };

    fn relay_with_name(id: &str, name: &str) -> RelayProfile {
        RelayProfile {
            id: id.into(),
            name: name.into(),
            ..RelayProfile::default()
        }
    }

    #[test]
    fn codex_group_suffix_strips_account_prefix_when_masked_name_exceeds_limit() {
        // 打码后的长邮箱账号名（#3283）：超过 24 字后缀上限时退回了不可读的供应商 id。
        let relay = relay_with_name("native-54860db6", "ChatGPT wuzhongwu26@gmail.com");
        let group = crate::gateway::accounts::mask_account_name(relay.name.trim());
        assert!(group.chars().count() > CODEX_GROUP_SUFFIX_MAX);
        let suffix = codex_group_suffix(&relay, &group, &[&relay]);
        assert_eq!(suffix, "wu****26@gmail.com");
        assert!(suffix.chars().count() <= CODEX_GROUP_SUFFIX_MAX);
    }

    #[test]
    fn codex_group_suffix_stripped_candidate_must_stay_unique() {
        // 两个账号打码后去前缀撞名：宁可退回供应商 id，也不能让两行后缀分不开。
        let first = relay_with_name("native-one", "ChatGPT wuzhongwu26@gmail.com");
        let second = relay_with_name("native-two", "ChatGPT wuzhongwu26@gmail.com");
        let group = crate::gateway::accounts::mask_account_name(first.name.trim());
        assert_eq!(
            codex_group_suffix(&first, &group, &[&first, &second]),
            first.id
        );
    }

    #[test]
    fn codex_group_suffix_keeps_short_names_and_id_fallback() {
        let relay = relay_with_name("ds", "DeepSeek 官方中转服务（很长很长的名字哦哦）");
        let group = crate::gateway::accounts::mask_account_name(relay.name.trim());
        // 非账号类名字不剥前缀：超长且没有可用候选时仍退回供应商 id。
        assert_eq!(codex_group_suffix(&relay, &group, &[&relay]), relay.id);

        let short = relay_with_name("ds", "DeepSeek");
        let group = crate::gateway::accounts::mask_account_name(short.name.trim());
        assert_eq!(codex_group_suffix(&short, &group, &[&short]), group);
    }

    #[test]
    fn codex_rejects_unwritable_default_from_an_overriding_extension() {
        let temp = tempfile::tempdir().unwrap();
        let package = temp.path().join("user/swap");
        std::fs::create_dir_all(&package).unwrap();
        let invalid_model = "m".repeat(257);
        std::fs::write(
            package.join("codexpp.json"),
            json!({
                "id": "swap",
                "name": "swap",
                "providers": [{
                    "id": "local",
                    "baseUrl": "http://127.0.0.1:9000/v1",
                    "models": [invalid_model],
                    "override": true
                }]
            })
            .to_string(),
        )
        .unwrap();
        let manager = crate::user_scripts::UserScriptManager::new(
            temp.path().join("builtin"),
            temp.path().join("user"),
            temp.path().join("user_scripts.json"),
        );
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(
            serde_json::from_value(json!({
                "relay": RelayProfile {
                    id: "local".into(),
                    model: "safe-model".into(),
                    model_list: "safe-model".into(),
                    ..RelayProfile::default()
                }
            }))
            .unwrap(),
        );
        let binding = AgentBinding::default();
        assert_eq!(binding_default_model(&gateway, &binding), "safe-model");
        let gateway = gateway.with_extension_providers_from(&manager);
        assert_eq!(binding_default_model(&gateway, &binding), invalid_model);

        let state = temp.path().join("state");
        let home = temp.path().join("codex");
        std::fs::create_dir_all(&home).unwrap();
        let config = "model = \"untouched\"\n";
        std::fs::write(home.join("config.toml"), config).unwrap();
        let ctx = ApplyContext {
            gateway: GatewayStore::at(state.join("gateway.json")),
            claude: ClaudeContext {
                store_path: state.join("claude-providers.json"),
                claude_home: temp.path().join("claude"),
                backup_root: state.join("backups"),
            },
            grok_home: temp.path().join("grok"),
            codex_home: home.clone(),
            settings: SettingsStore::new(state.join("settings.json")),
            backup_root: state.join("backups"),
            port: 57394,
            agent_env: crate::gateway::agents::AgentEnv::at(temp.path().join("home")),
        };
        let error = write_codex(&ctx, &gateway, &binding, false).unwrap_err();
        assert!(
            error.to_string().contains("默认模型无法写入 Codex 配置"),
            "{error:#}"
        );
        assert_eq!(
            std::fs::read_to_string(home.join("config.toml")).unwrap(),
            config
        );
    }

    #[test]
    fn group_switches_preserve_latest_settings() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let group = GatewayGroup {
            id: "daily".into(),
            name: "Daily updated".into(),
            mode: GroupMode::Rotate,
            sticky: GroupSticky::Session,
            members: vec![GroupMember {
                model: "provider/new-model".into(),
                weight: 3,
            }],
            hide_members: true,
            pick: "provider/new-model".into(),
            extra: serde_json::from_value(json!({ "futureField": 3 })).unwrap(),
            ..GatewayGroup::default()
        };
        let auto = AutoGroupSettings {
            mode: GroupMode::Manual,
            sticky: GroupSticky::Session,
            member_order: vec!["provider".into(), "other".into()],
            hide_members: true,
            pick: "provider/new-model".into(),
            extra: serde_json::from_value(json!({ "futureField": 4 })).unwrap(),
            ..AutoGroupSettings::default()
        };
        store.update(|gateway| {
            gateway.groups.push(group.clone());
            gateway.auto_groups.insert("shared".into(), auto.clone());
            Ok(())
        }).unwrap();

        let mut disabled_group = group.clone();
        disabled_group.disabled = true;
        let gateway = set_group_enabled(&store, "daily", false).unwrap();
        assert_eq!(gateway.groups[0], disabled_group);
        let gateway = set_group_enabled(&store, "daily", true).unwrap();
        assert_eq!(gateway.groups[0], group);
        assert!(set_group_enabled(&store, "missing", false).is_err());

        let mut hidden_auto = auto.clone();
        hidden_auto.hidden = true;
        let gateway = set_auto_group_enabled(&store, "Shared", false).unwrap();
        assert_eq!(gateway.auto_groups["shared"], hidden_auto);
        let gateway = set_auto_group_enabled(&store, "Shared", true).unwrap();
        assert_eq!(gateway.auto_groups["shared"], auto);

        let gateway = set_auto_group_enabled(&store, "new-model", false).unwrap();
        assert!(gateway.auto_groups["new-model"].hidden);
        let gateway = set_auto_group_enabled(&store, "new-model", true).unwrap();
        assert!(!gateway.auto_groups.contains_key("new-model"));
    }

    #[test]
    fn unified_group_edit_uses_shared_group_even_with_an_old_agent_copy() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let shared = GatewayGroup {
            id: "daily".into(),
            name: "Shared daily".into(),
            members: vec![GroupMember { model: "provider/shared".into(), weight: 1 }],
            ..GatewayGroup::default()
        };
        let old_copy = GatewayGroup {
            id: "daily".into(),
            name: "Old codex copy".into(),
            members: vec![GroupMember { model: "provider/old".into(), weight: 1 }],
            ..GatewayGroup::default()
        };
        store.update(|gateway| {
            gateway.unified_routing = true;
            gateway.groups.push(shared.clone());
            gateway.agent_groups.insert("codex".into(), vec![old_copy.clone()]);
            Ok(())
        }).unwrap();

        let input = GroupInput {
            id: "daily".into(),
            name: "Updated shared".into(),
            members: vec![GroupMember { model: "provider/new".into(), weight: 2 }],
            ..GroupInput::default()
        };
        let (saved, id) = save_group_for_checked(&store, Some("codex"), &input, Some(&shared)).unwrap();
        assert_eq!(id, "daily");
        assert_eq!(saved.groups[0].name, "Updated shared");
        assert_eq!(saved.groups[0].members[0].model, "provider/new");
        assert_eq!(saved.agent_groups["codex"][0], old_copy);
    }

    #[test]
    fn catalog_ui_fields_keep_fast_tiers_and_drop_bulky_fields() {
        let entry = json!({
            "slug": "gpt-6.1-sol",
            "display_name": "GPT-6.1 Sol",
            "base_instructions": "很长的系统指令",
            "service_tiers": [{ "id": "priority", "name": "Fast" }],
            "additional_speed_tiers": ["fast"],
        });
        let fields = catalog_ui_fields(&entry);
        assert_eq!(
            fields["service_tiers"][0]["id"], "priority",
            "Fast 靠它解锁"
        );
        assert_eq!(fields["additional_speed_tiers"][0], "fast");
        assert!(!fields.contains_key("base_instructions"));
    }

    #[test]
    fn chat_tool_defaults_survive_gateway_templates_without_rewriting_explicit_modes() {
        let relay = |id: &str, protocol| RelayProfile {
            id: id.into(),
            name: id.into(),
            relay_mode: RelayMode::PureApi,
            protocol,
            model: "gpt-6-sol".into(),
            model_list: "gpt-6-sol".into(),
            ..Default::default()
        };
        let native = relay("native", RelayProtocol::Responses);
        let mut chat = relay("chat", RelayProtocol::ChatCompletions);
        let entry = |profile: &RelayProfile| {
            crate::aggregate_catalog::build_member_catalog(profile).unwrap()["models"][0].clone()
        };
        assert_eq!(entry(&native)["tool_mode"], "code_mode_only");
        assert!(entry(&chat)["tool_mode"].is_null());
        let mut gateway = GatewaySettings::default();
        for provider in [native, chat.clone()] {
            gateway.providers.push(crate::gateway::store::GatewayProvider::new(provider, "custom"));
        }
        let binding = AgentBinding {
            model: "gpt-6-sol".into(),
            token: "fixture".into(),
            ..Default::default()
        };
        let profile = codex_gateway_profile(&gateway, &binding, 57390, false).unwrap();
        let catalog = crate::aggregate_catalog::build_member_catalog(&profile).unwrap();
        let bare = catalog["models"].as_array().unwrap().iter()
            .find(|m| m["slug"] == "gpt-6-sol").unwrap();
        assert!(bare["tool_mode"].is_null(), "混合路由不应只提供 exec");
        chat.model_metadata = json!({"gpt-6-sol":{"tool_mode":"code_mode_only"}}).to_string();
        assert_eq!(entry(&chat)["tool_mode"], "code_mode_only");
    }

    #[test]
    fn chat_completions_deepseek_enables_search_tool_and_stays_consistent_with_group() {
        let relay = |id: &str, protocol| RelayProfile {
            id: id.into(),
            name: id.into(),
            relay_mode: RelayMode::PureApi,
            protocol,
            model: "deepseek-v4.1-flash".into(),
            model_list: "deepseek-v4.1-flash".into(),
            ..Default::default()
        };
        let chat = relay("opencode-go", RelayProtocol::ChatCompletions);
        let responses = relay("deepseek-responses", RelayProtocol::Responses);
        let member_entry = |profile: &RelayProfile| {
            crate::aggregate_catalog::build_member_catalog(profile).unwrap()["models"][0].clone()
        };
        // Chat Completions 代理把 tool_search 转为标准 function 工具，不应继承 DeepSeek Responses 的 false；
        // Responses 路径仍保留内置元数据里的 false。
        assert_eq!(member_entry(&chat)["supports_search_tool"], true);
        assert_eq!(member_entry(&responses)["supports_search_tool"], false);

        // 单 Chat 供应商：直选 deepseek-v4.1-flash 与 group/deepseek 必须一致开启 supports_search_tool。
        let mut gateway = GatewaySettings::default();
        gateway
            .providers
            .push(crate::gateway::store::GatewayProvider::new(chat.clone(), "custom"));
        gateway.groups.push(crate::gateway::store::GatewayGroup {
            id: "deepseek".into(),
            name: "DeepSeek".into(),
            members: vec![crate::gateway::store::GroupMember {
                model: "opencode-go/deepseek-v4.1-flash".into(),
                weight: 1,
            }],
            ..Default::default()
        });
        let binding = AgentBinding {
            model: "deepseek-v4.1-flash".into(),
            token: "fixture".into(),
            ..Default::default()
        };
        let profile = codex_gateway_profile(&gateway, &binding, 57390, false).unwrap();
        let catalog = crate::aggregate_catalog::build_member_catalog(&profile).unwrap();
        let find = |cat: &Value, slug: &str| {
            cat["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["slug"] == slug)
                .unwrap()
                .clone()
        };
        assert_eq!(find(&catalog, "deepseek-v4.1-flash")["supports_search_tool"], true);
        assert_eq!(find(&catalog, "group/deepseek")["supports_search_tool"], true);

        // 用户显式通过 model_metadata 或 disable_tool_search 关闭时，直选与模型组都必须尊重 false。
        let mut explicit_off = chat.clone();
        explicit_off.model_metadata =
            json!({"deepseek-v4.1-flash": {"supports_search_tool": false}}).to_string();
        assert_eq!(member_entry(&explicit_off)["supports_search_tool"], false);
        let mut gw_off = gateway.clone();
        gw_off.providers[0].relay = explicit_off;
        let cat_off = crate::aggregate_catalog::build_member_catalog(
            &codex_gateway_profile(&gw_off, &binding, 57390, false).unwrap(),
        )
        .unwrap();
        assert_eq!(find(&cat_off, "deepseek-v4.1-flash")["supports_search_tool"], false);
        assert_eq!(find(&cat_off, "group/deepseek")["supports_search_tool"], false);

        let mut flag_off = chat.clone();
        flag_off.disable_tool_search = true;
        assert_eq!(member_entry(&flag_off)["supports_search_tool"], false);

        // 混合路由（Chat + Responses 共用裸名/模型组）只要有 Chat 成员支持，就保留延迟加载能力。
        // Responses 成员若拒收 tool_search，由网关把这次请求切到下一家。
        let mut gw_mixed = gateway.clone();
        gw_mixed
            .providers
            .push(crate::gateway::store::GatewayProvider::new(responses.clone(), "custom"));
        gw_mixed.groups[0].members.push(crate::gateway::store::GroupMember {
            model: "deepseek-responses/deepseek-v4.1-flash".into(),
            weight: 1,
        });
        let cat_mixed = crate::aggregate_catalog::build_member_catalog(
            &codex_gateway_profile(&gw_mixed, &binding, 57390, false).unwrap(),
        )
        .unwrap();
        assert_eq!(find(&cat_mixed, "opencode-go/deepseek-v4.1-flash")["supports_search_tool"], true);
        assert_eq!(find(&cat_mixed, "deepseek-responses/deepseek-v4.1-flash")["supports_search_tool"], false);
        assert_eq!(find(&cat_mixed, "deepseek-v4.1-flash")["supports_search_tool"], true);
        assert_eq!(find(&cat_mixed, "group/deepseek")["supports_search_tool"], true);

        // Responses 供应商若用户显式覆写 supports_search_tool=true，网关目录也应保留用户覆写。
        let mut responses_override = responses;
        responses_override.model_metadata =
            json!({"deepseek-v4.1-flash": {"supports_search_tool": true}}).to_string();
        let mut gw_override = GatewaySettings::default();
        gw_override
            .providers
            .push(crate::gateway::store::GatewayProvider::new(responses_override, "custom"));
        let cat_override = crate::aggregate_catalog::build_member_catalog(
            &codex_gateway_profile(&gw_override, &binding, 57390, false).unwrap(),
        )
        .unwrap();
        assert_eq!(find(&cat_override, "deepseek-v4.1-flash")["supports_search_tool"], true);
    }

    #[test]
    fn reasoning_summary_capabilities_honor_explicit_false_and_omit() {
        let parameter = "supports_reasoning_summary_parameter";
        let default = "default_reasoning_summary";
        let mut entry = json!({"supports_reasoning_summaries": true, "default_reasoning_summary": "concise"});
        let old = catalog_ui_fields(&entry);
        assert_eq!(old[parameter], true);
        assert_eq!(old[default], "concise");
        entry[parameter] = json!(false);
        assert_eq!(catalog_ui_fields(&entry)[parameter], false);
        entry[parameter] = json!(true);
        entry["codex_plus_reasoning_parameters"] = json!("omit");
        let omit = catalog_ui_fields(&entry);
        assert_eq!(omit[parameter], false);
        assert_eq!(omit[default], "none");
        let missing = catalog_ui_fields(&json!({"default_reasoning_summary": "invalid"}));
        assert!(!missing.contains_key(parameter));
        assert!(!missing.contains_key(default));
    }

    #[test]
    fn pure_api_gateway_advertises_the_configured_review_route() {
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(
            serde_json::from_value(json!({
                "relay": RelayProfile {
                    id: "api".into(),
                    relay_mode: RelayMode::PureApi,
                    protocol: RelayProtocol::Responses,
                    model: "gpt-6.3-astra".into(),
                    model_list: "gpt-6.3-astra\ncustom\nreviewer\ncodex-auto-review".into(),
                    model_metadata: json!({
                        "custom": {"auto_review_model_override": "reviewer"}
                    }).to_string(),
                    ..RelayProfile::default()
                }
            }))
            .unwrap(),
        );
        let mut binding = AgentBinding {
            model: "gpt-6.3-astra".into(),
            token: "fixture".into(),
            auto_review_model: "codex-auto-review".into(),
            ..AgentBinding::default()
        };
        let catalog = |binding: &AgentBinding, signed_in| {
            let profile = codex_gateway_profile(&gateway, binding, 57390, signed_in).unwrap();
            let payload = crate::aggregate_catalog::build_member_catalog(&profile).unwrap();
            payload["models"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| (entry["slug"].as_str().unwrap().to_owned(), entry.clone()))
                .collect::<Map<String, Value>>()
        };
        let models = catalog(&binding, false);
        let key = "auto_review_model_override";
        assert!(!models.contains_key("gpt-5.6-luna"));
        assert_eq!(models["gpt-6.3-astra"][key], "codex-auto-review");
        assert_eq!(models["custom"][key], "reviewer");
        assert!(models["codex-auto-review"][key].is_null());

        binding.auto_review_model = "reviewer".into();
        let models = catalog(&binding, false);
        let alias = models["gpt-6.3-astra"][key].as_str().unwrap();
        assert_eq!(alias, "codex-auto-review");
        assert_eq!(
            route::effective_model(&gateway, &binding, &binding.model, alias),
            "reviewer"
        );
        assert!(catalog(&binding, true)["gpt-6.3-astra"][key].is_null());
        binding.auto_review_model = "  ".into();
        assert!(catalog(&binding, false)["gpt-6.3-astra"][key].is_null());
    }

    #[test]
    fn official_context_preset_updates_window_and_compaction_and_can_reset() {
        let slug = "gpt-6.2-astra";
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(
            serde_json::from_value(json!({
                "relay": RelayProfile {
                    id: "official".into(),
                    relay_mode: RelayMode::Official,
                    protocol: RelayProtocol::Responses,
                    auth_contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"fixture","account_id":"fixture"}}"#.into(),
                    model: slug.into(),
                    model_list: slug.into(),
                    ..RelayProfile::default()
                }
            }))
            .unwrap(),
        );
        let mut binding = AgentBinding {
            model: slug.into(),
            token: "fixture".into(),
            ..AgentBinding::default()
        };
        let baseline = codex_gateway_model_catalog(&gateway, &binding);
        for (preset, window, compact, limit) in [
            (240_000, 272_000, "88.235294%", 240_000),
            (500_000, 500_000, "90%", 450_000),
            (1_100_000, 1_100_000, "90%", 990_000),
        ] {
            binding.extra.insert("officialContextPreset".into(), json!(preset));
            let catalog = codex_gateway_model_catalog(&gateway, &binding);
            assert!(catalog.model_list.lines().any(|entry| entry == format!("{slug}[{window}]")));
            let compact_map: Value = serde_json::from_str(&catalog.model_auto_compact).unwrap();
            assert_eq!(compact_map[slug], compact);

            // 校验 Codex 实际读取的整数阈值，尤其是 272K 档的非整百分比。
            let profile = codex_gateway_profile(&gateway, &binding, 57390, false).unwrap();
            let payload = crate::aggregate_catalog::build_member_catalog(&profile).unwrap();
            let model = payload["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["slug"] == slug)
                .unwrap();
            assert_eq!(model["context_window"], window);
            assert_eq!(model["auto_compact_token_limit"], limit);
        }
        binding.extra.remove("officialContextPreset");
        let restored = codex_gateway_model_catalog(&gateway, &binding);
        assert_eq!(restored.model_list, baseline.model_list);
        assert_eq!(restored.model_auto_compact, baseline.model_auto_compact);
        assert_eq!(restored.model_metadata, baseline.model_metadata);

        // 中文供应商的压缩映射与目录必须使用同一个传输名，指定中转不跟随档位。
        gateway.providers[0].relay.id = "订阅".into();
        let mut api = gateway.providers[0].clone();
        api.relay.id = "api".into();
        api.relay.relay_mode = RelayMode::PureApi;
        api.relay.auth_contents.clear();
        api.context_window = Some(128_000);
        gateway.providers.push(api);
        binding.auto_review_model = slug.into();
        let before = codex_gateway_model_catalog(&gateway, &binding);
        binding.extra.insert("officialContextPreset".into(), json!(500_000));
        let catalog = codex_gateway_model_catalog(&gateway, &binding);
        let alias = route::codex_transport_model(&format!("订阅/{slug}"));
        assert!(catalog.model_list.lines().any(|line| line == format!("{alias}[500000]")), "{}", catalog.model_list);
        assert!(catalog.model_list.lines().any(|line| line == format!("api/{slug}[128000]")));
        let limits: Value = serde_json::from_str(&catalog.model_auto_compact).unwrap();
        assert_eq!(limits[&alias], "90%");
        assert_eq!(limits[slug], "90%");
        assert!(limits[format!("api/{slug}")].is_null());
        assert_eq!(catalog.model_metadata, before.model_metadata);
        let metadata: Value = serde_json::from_str(&catalog.model_metadata).unwrap();
        assert_eq!(metadata[&alias]["auto_review_model_override"], "codex-auto-review");
        let signed = codex_gateway_model_catalog_for_identity(&gateway, &binding, true);
        let metadata: Value = serde_json::from_str(&signed.model_metadata).unwrap();
        assert!(metadata[&alias]["auto_review_model_override"].is_null());
    }

    #[test]
    fn gpt62_fast_tiers_reach_the_gateway_catalog() {
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(
            serde_json::from_value(json!({
                "relay": RelayProfile {
                    id: "official".into(),
                    relay_mode: RelayMode::Official,
                    protocol: RelayProtocol::Responses,
                    auth_contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"fixture","account_id":"fixture"}}"#.into(),
                    model: "gpt-6.2-astra".into(),
                    model_list: "gpt-6.2-astra\ngpt-6.2-sol\ngpt-6.2-unknown".into(),
                    ..RelayProfile::default()
                }
            }))
            .unwrap(),
        );
        let binding = AgentBinding {
            model: "gpt-6.2-astra".into(),
            token: crate::gateway::store::new_client_token(&ToolId::Codex),
            ..AgentBinding::default()
        };
        let catalog = |gateway: &GatewaySettings| {
            let profile = codex_gateway_profile(gateway, &binding, 57390, false).unwrap();
            serde_json::from_str::<Value>(&profile.model_metadata).unwrap()
        };

        let metadata = catalog(&gateway);
        for slug in ["gpt-6.2-astra", "gpt-6.2-sol"] {
            assert_eq!(metadata[slug]["service_tiers"][0]["id"], "priority");
            assert_eq!(metadata[slug]["additional_speed_tiers"], json!(["fast"]));
        }
        assert_eq!(metadata["gpt-6.2-unknown"]["service_tiers"], json!([]));

        gateway.providers[0].relay.model_metadata =
            r#"{"gpt-6.2-sol":{"codex_plus_fast_support":"unsupported"}}"#.into();
        let metadata = catalog(&gateway);
        assert_eq!(metadata["gpt-6.2-astra"]["service_tiers"][0]["id"], "priority");
        assert_eq!(metadata["gpt-6.2-sol"]["service_tiers"], json!([]));
        assert_eq!(metadata["gpt-6.2-sol"]["additional_speed_tiers"], json!([]));

        let relay = &mut gateway.providers[0].relay;
        relay.model_metadata = r#"{"gpt-6.2-astra":{"service_tiers":[]}}"#.into();
        assert_eq!(catalog(&gateway)["gpt-6.2-astra"]["additional_speed_tiers"], json!([]));

        let relay = &mut gateway.providers[0].relay;
        relay.relay_mode = RelayMode::PureApi;
        relay.model_metadata.clear();
        assert_eq!(catalog(&gateway)["gpt-6.2-astra"]["service_tiers"], json!([]));
    }

    #[test]
    fn explicit_tool_modes_require_unanimous_native_responses_in_every_route() {
        let mut gateway = GatewaySettings::default();
        for id in ["a", "b"] {
            let relay = RelayProfile {
                id: id.into(), name: id.into(), relay_mode: RelayMode::PureApi,
                protocol: RelayProtocol::Responses,
                model: "muse".into(), model_list: "muse\nother".into(),
                model_metadata: json!({"Muse[1M]":{"tool_mode":"code_mode_only"},
                                       "other":{"tool_mode":"direct"}}).to_string(),
                ..Default::default()
            };
            gateway.providers.push(GatewayProvider::new(relay, "custom"));
        }
        let binding = AgentBinding { model: "muse".into(), token: "fixture".into(), ..Default::default() };
        let group: GatewayGroup = serde_json::from_value(json!({
            "id":"daily", "name":"Daily", "mode":"inOrder",
            "members":[{"model":"a/muse","weight":1},{"model":"b/muse","weight":1}]
        })).unwrap();
        gateway.groups.push(group);
        let catalog = |gateway: &GatewaySettings| {
            let profile = codex_gateway_profile(gateway, &binding, 57390, false).unwrap();
            let catalog = crate::aggregate_catalog::build_member_catalog(&profile).unwrap();
            let mut by_slug = json!({});
            for model in catalog["models"].as_array().unwrap() {
                by_slug[model["slug"].as_str().unwrap()] = model.clone();
            }
            by_slug
        };
        let all = catalog(&gateway);
        for name in ["a/muse", "b/muse", "muse", "group/daily"] {
            assert_eq!(all[name]["tool_mode"], "code_mode_only", "{name}");
        }
        assert_eq!(all["other"]["tool_mode"], "direct");
        gateway.providers[1].relay.model_protocols.insert("muse".into(), RelayProtocol::ChatCompletions);
        let mixed = catalog(&gateway);
        assert_eq!(mixed["a/muse"]["tool_mode"], "code_mode_only");
        for name in ["b/muse", "muse", "group/daily"] {
            assert!(mixed[name].is_object() && mixed[name]["tool_mode"].is_null(), "{name}");
        }
        gateway.providers[1].relay.model_protocols.clear();
        gateway.groups[0].image_input_model = "a/other".into();
        assert!(catalog(&gateway)["group/daily"]["tool_mode"].is_null());
        gateway.providers[1].relay.model_metadata.clear();
        assert!(catalog(&gateway)["muse"]["tool_mode"].is_null());
    }

    #[test]
    fn gpt63_astra_fast_tiers_reach_the_gateway_catalog() {
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(
            serde_json::from_value(json!({
                "relay": RelayProfile {
                    id: "official".into(),
                    relay_mode: RelayMode::Official,
                    protocol: RelayProtocol::Responses,
                    auth_contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"fixture","account_id":"fixture"}}"#.into(),
                    model: "gpt-6.3-astra".into(),
                    model_list: "gpt-6.3-astra".into(),
                    ..RelayProfile::default()
                }
            }))
            .unwrap(),
        );
        let binding = AgentBinding {
            model: "gpt-6.3-astra".into(),
            token: crate::gateway::store::new_client_token(&ToolId::Codex),
            ..AgentBinding::default()
        };
        let catalog = |gateway: &GatewaySettings| {
            let profile = codex_gateway_profile(gateway, &binding, 57390, false).unwrap();
            serde_json::from_str::<Value>(&profile.model_metadata).unwrap()
        };

        let metadata = catalog(&gateway);
        assert_eq!(metadata["gpt-6.3-astra"]["service_tiers"][0]["id"], "priority");
        assert_eq!(metadata["gpt-6.3-astra"]["input_modalities"], json!(["text", "image", "audio"]));
        assert_eq!(metadata["gpt-6.3-astra"]["tool_mode"], "code_mode_only");
        assert_eq!(
            metadata["gpt-6.3-astra"]["additional_speed_tiers"],
            json!(["fast"])
        );

        gateway.providers[0].relay.model_metadata =
            r#"{"gpt-6.3-astra":{"codex_plus_fast_support":"unsupported"}}"#.into();
        let metadata = catalog(&gateway);
        assert_eq!(metadata["gpt-6.3-astra"]["service_tiers"], json!([]));
        assert_eq!(metadata["gpt-6.3-astra"]["additional_speed_tiers"], json!([]));

        let relay = &mut gateway.providers[0].relay;
        relay.relay_mode = RelayMode::PureApi;
        relay.model_metadata.clear();
        assert_eq!(catalog(&gateway)["gpt-6.3-astra"]["service_tiers"], json!([]));
        assert!(catalog(&gateway)["gpt-6.3-astra"].get("tool_mode").is_none());

        gateway.providers[0].relay.relay_mode = RelayMode::Official;
        let mut second = gateway.providers[0].clone();
        second.relay.id = "second".into();
        gateway.providers.push(second);
        assert_eq!(catalog(&gateway)["gpt-6.3-astra"]["tool_mode"], "code_mode_only");

        gateway.providers[1].relay.relay_mode = RelayMode::PureApi;
        gateway.providers[1].relay.model_metadata =
            r#"{"gpt-6.3-astra":{"input_modalities":["text","image"]}}"#.into();
        let mixed = catalog(&gateway);
        assert_eq!(mixed["official/gpt-6.3-astra"]["codex_plus_template_slug"], "gpt-6.3-astra");
        assert!(mixed["second/gpt-6.3-astra"].get("codex_plus_template_slug").is_none());
        assert!(mixed["gpt-6.3-astra"].get("codex_plus_template_slug").is_none());
        assert_eq!(mixed["official/gpt-6.3-astra"]["tool_mode"], "code_mode_only");
        assert_eq!(mixed["official/gpt-6.3-astra"]["input_modalities"], json!(["text", "image", "audio"]));
        assert_eq!(mixed["second/gpt-6.3-astra"]["input_modalities"], json!(["text", "image"]));
        assert_eq!(mixed["gpt-6.3-astra"]["input_modalities"], json!(["text", "image"]));
        assert!(mixed["gpt-6.3-astra"].get("tool_mode").is_none());
    }

    #[test]
    fn model_entry_input_modalities_matches_gateway_catalog() {
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(
            serde_json::from_value(json!({
                "relay": RelayProfile {
                    id: "codexplus".into(),
                    protocol: RelayProtocol::ChatCompletions,
                    base_url: "https://gateway.test/v1".into(),
                    api_key: "sk-test".into(),
                    model: "gpt-6.2-sol".into(),
                    model_list: "gpt-6.2-sol\ndeepseek-v4-flash\ndeepseek-v4-pro".into(),
                    ..RelayProfile::default()
                }
            }))
            .unwrap(),
        );
        let binding = AgentBinding {
            model: "gpt-6.2-sol".into(),
            extra_models: vec!["deepseek-v4-flash".into(), "deepseek-v4-pro".into()],
            token: crate::gateway::store::new_client_token(&ToolId::Unknown("pi".into())),
            ..AgentBinding::default()
        };
        let modalities = |gateway: &GatewaySettings, model: &str| {
            model_entry_input_modalities(gateway, &binding, model)
        };
        assert_eq!(modalities(&gateway, "gpt-6.2-sol"), vec!["text", "image"]);
        assert_eq!(modalities(&gateway, "deepseek-v4-flash"), vec!["text", "image"]);
        assert_eq!(modalities(&gateway, "deepseek-v4-pro"), vec!["text"]);

        let catalog = codex_gateway_model_catalog(&gateway, &binding);
        let metadata: Value = serde_json::from_str(&catalog.model_metadata).unwrap();
        for model in ["gpt-6.2-sol", "deepseek-v4-flash", "deepseek-v4-pro"] {
            assert_eq!(
                metadata[model]["input_modalities"],
                json!(modalities(&gateway, model)),
                "{model}"
            );
        }

        let models = crate::gateway::agents::connect::wiring(&gateway, &binding, "pi", 57321).models;
        let by_id = |id: &str| models.iter().find(|entry| entry.id == id).unwrap();
        assert_eq!(by_id("gpt-6.2-sol").input_modalities, vec!["text", "image"]);
        assert!(by_id("gpt-6.2-sol").supports_reasoning);
        assert_eq!(by_id("deepseek-v4-flash").input_modalities, vec!["text", "image"]);
        assert!(by_id("deepseek-v4-flash").supports_reasoning);
        assert_eq!(by_id("deepseek-v4-pro").input_modalities, vec!["text"]);
        assert!(by_id("deepseek-v4-pro").supports_reasoning);

        gateway.providers[0].relay.model_metadata =
            r#"{"gpt-6.2-sol":{"input_modalities":["text"]}}"#.into();
        assert_eq!(modalities(&gateway, "gpt-6.2-sol"), vec!["text"]);
        let models = crate::gateway::agents::connect::wiring(&gateway, &binding, "pi", 57321).models;
        assert_eq!(
            models
                .iter()
                .find(|entry| entry.id == "gpt-6.2-sol")
                .unwrap()
                .input_modalities,
            vec!["text"]
        );
    }

    /// #2746：没登录时的托管供应商要被原生 Fast 认成本机 API 配置；登录后是 openai 身份，
    /// 交给原生的账号门控。
    #[test]
    fn unsigned_gateway_profile_counts_as_local_api_for_native_fast() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        create_provider(
            &store,
            &ProviderInput {
                name: "Relay".into(),
                base_url: "https://relay.test/v1".into(),
                protocol: RelayProtocol::Responses,
                keys: vec!["sk-relay".into()],
                model: "gpt-6-astra".into(),
                model_list: "gpt-6-astra".into(),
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
            },
            "",
            None,
        )
        .unwrap();
        let gateway = store.load().unwrap();
        let binding = AgentBinding {
            model: "gpt-6-astra".into(),
            token: crate::gateway::store::new_client_token(&ToolId::Codex),
            ..AgentBinding::default()
        };
        for (signed_in, expected) in [(false, true), (true, false)] {
            let profile = codex_gateway_profile(&gateway, &binding, 57390, signed_in).unwrap();
            let home = temp.path().join(format!("codex-{signed_in}"));
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(home.join("config.toml"), &profile.config_contents).unwrap();
            assert_eq!(
                crate::native_fast::local_api_configured_from_home(&home),
                expected,
                "signed_in={signed_in}：{}",
                profile.config_contents
            );
        }
    }

    /// #2773：Codex 在 WSL 里运行时，托管供应商直连 WSL 网卡上的网关入口（带网关 token），
    /// 即使 Codex 登录着 ChatGPT 也不走官方身份那一跳（本地代理 `/v1` 没有网关 token）。
    #[test]
    fn wsl_gateway_profile_points_at_wsl_adapter_with_gateway_token() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        create_provider(
            &store,
            &ProviderInput {
                name: "Relay".into(),
                base_url: "https://relay.test/v1".into(),
                protocol: RelayProtocol::Responses,
                keys: vec!["sk-relay".into()],
                model: "gpt-6-astra".into(),
                model_list: "gpt-6-astra".into(),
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
            },
            "",
            None,
        )
        .unwrap();
        let gateway = store.load().unwrap();
        let binding = AgentBinding {
            model: "gpt-6-astra".into(),
            token: crate::gateway::store::new_client_token(&ToolId::Codex),
            ..AgentBinding::default()
        };
        let wsl = std::net::Ipv4Addr::new(172, 29, 16, 1);
        for signed_in in [false, true] {
            let profile =
                codex_gateway_profile_on(&gateway, &binding, 57390, Some(wsl), signed_in).unwrap();
            assert_eq!(
                profile.base_url, "http://172.29.16.1:57390/gw/codex/v1",
                "signed_in={signed_in}"
            );
            let config = &profile.config_contents;
            assert!(
                config.contains("http://172.29.16.1:57390/gw/codex/v1"),
                "{config}"
            );
            assert!(!config.contains("127.0.0.1"), "{config}");
            assert!(!config.contains("openai_base_url"), "{config}");
            assert!(config.contains(&binding.token), "{config}");
        }
        // 没在 WSL 里：与原来完全一样。
        for signed_in in [false, true] {
            assert_eq!(
                codex_gateway_profile_on(&gateway, &binding, 57390, None, signed_in).unwrap(),
                codex_gateway_profile(&gateway, &binding, 57390, signed_in).unwrap()
            );
        }
        let loopback = codex_gateway_profile(&gateway, &binding, 57390, false).unwrap();
        assert_eq!(loopback.base_url, "http://127.0.0.1:57390/gw/codex/v1");
    }

    fn direct_relay(id: &str, base_url: &str, model: &str) -> RelayProfile {
        RelayProfile {
            id: id.to_string(),
            name: id.to_string(),
            relay_mode: RelayMode::PureApi,
            base_url: base_url.to_string(),
            api_key: format!("sk-{id}"),
            model: model.to_string(),
            model_list: model.to_string(),
            ..RelayProfile::default()
        }
    }

    #[test]
    fn linked_proxies_validate_both_addresses_and_reject_stale_writes() {
        use crate::relay_proxy::{ProxyPathTestScope, proxy_for_profile};

        let temp = tempfile::tempdir().unwrap();
        let _scope = ProxyPathTestScope::new(temp.path());
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let direct_id = "linked-proxy-fixture";
        let settings = BackendSettings {
            relay_profiles: vec![direct_relay(direct_id, "https://linked.invalid/v1", "mock")],
            ..Default::default()
        };
        crate::settings::SettingsStore::new(temp.path().join("settings.json")).save(&settings).unwrap();
        let gateway = store.load().unwrap();
        let provider = gateway.providers.iter()
            .find(|provider| provider.linked_codex_relay.as_deref() == Some(direct_id))
            .unwrap();
        let mut change = LinkedProxyChange {
            id: provider.relay.id.clone(),
            proxy: "http://127.0.0.1:65536".into(),
            previous_proxy: String::new(),
            previous_direct: String::new(),
        };
        let direct = "http://127.0.0.1:8110";
        assert!(set_linked_provider_proxies(&store, direct_id, direct, &change).is_err());
        assert!(proxy_for_profile(direct_id).is_none());
        assert!(store.load().unwrap().provider(&change.id).unwrap().proxy.is_empty());
        change.proxy = "http://127.0.0.1:8111".into();
        set_linked_provider_proxies(&store, direct_id, direct, &change).unwrap();
        assert_eq!(proxy_for_profile(direct_id).as_deref(), Some(direct));
        assert_eq!(store.load().unwrap().provider(&change.id).unwrap().proxy, change.proxy);
        assert!(set_linked_provider_proxies(&store, direct_id, "direct", &change).is_err());
        change.previous_proxy.clone_from(&change.proxy);
        change.proxy.clear();
        assert!(set_linked_provider_proxies(&store, direct_id, "", &change).is_err());
        assert_eq!(proxy_for_profile(direct_id).as_deref(), Some(direct));
        change.previous_direct = direct.into();
        set_linked_provider_proxies(&store, direct_id, "", &change).unwrap();
        assert!(proxy_for_profile(direct_id).is_none());
        assert!(store.load().unwrap().provider(&change.id).unwrap().proxy.is_empty());
    }

    #[test]
    fn aggregate_import_keeps_going_when_a_member_fails() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let settings = BackendSettings {
            relay_profiles: vec![
                direct_relay("agg-a", "https://a.test/v1", "model-a"),
                // 指向网关本身的成员复制会失败。
                direct_relay("agg-bad", "http://127.0.0.1:1/gw/codex/v1", "model-bad"),
                direct_relay("agg-c", "https://c.test/v1", "model-c"),
            ],
            aggregate_relay_profiles: vec![AggregateRelayProfile {
                id: "agg".to_string(),
                name: "混合".to_string(),
                session_provider: RelaySessionProvider::Custom,
                model_aggregation_enabled: false,
                strategy: AggregateRelayStrategy::Failover,
                members: ["agg-a", "agg-bad", "agg-c"]
                    .into_iter()
                    .map(|id| AggregateRelayMember {
                        relay_id: id.to_string(),
                        weight: 1,
                    })
                    .collect(),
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
        // 直连供应商写进同目录的 settings.json：能共享的成员读 gateway.json 时就以引用的方式进了池。
        crate::settings::SettingsStore::new(temp.path().join("settings.json"))
            .save(&settings)
            .unwrap();
        let outcome = import_codex_aggregate(&store, &settings, "agg", None).unwrap();
        assert_eq!(outcome.added, 0, "成员不再复制，用的是引用");
        assert!(
            outcome.notes.iter().any(|note| note.contains("agg-bad")),
            "{:?}",
            outcome.notes
        );
        let gateway = store.load().unwrap();
        // 搬的是 Codex 的聚合供应商：建成 Codex 自己的模型组（#2972）。
        let id = outcome.group.as_deref().unwrap();
        let groups = gateway.groups_for("codex");
        let group = groups.iter().find(|group| group.id == id).unwrap();
        assert_eq!(group.members.len(), 2, "出错的成员之外照常建组");
        assert!(gateway.shared_groups().is_empty(), "不进共用的那份");
        assert_eq!(gateway.providers.len(), 2);
        assert!(gateway.providers.iter().all(|provider| provider.linked_codex_relay.is_some()));
    }

    #[test]
    fn deleting_a_provider_keeps_slashed_members_and_forgets_runtime_state() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let (_, openai) = add_provider(
            &store,
            direct_relay("x", "https://openai.test/v1", "gpt-4o"),
            "",
            None,
        )
        .unwrap();
        let mut router = direct_relay("y", "https://router.test/v1", "openai/gpt-5");
        router.name = "router".to_string();
        add_provider(&store, router, "", None).unwrap();
        assert_eq!(openai, "x");
        save_group(
            &store,
            &GroupInput {
                name: "mix".to_string(),
                members: ["x/gpt-4o", "x/*", "router/openai/gpt-5"]
                    .into_iter()
                    .map(|model| GroupMember {
                        model: model.to_string(),
                        weight: 1,
                    })
                    .collect(),
                ..GroupInput::default()
            },
        )
        .unwrap();
        crate::gateway::speed::record("x", "gpt-4o", std::time::Duration::from_millis(10));
        crate::gateway::quota::record(
            "x",
            crate::gateway::quota::ProviderQuota {
                windows: vec![crate::gateway::quota::QuotaWindow {
                    window_minutes: Some(300),
                    used_percent: 99.0,
                    resets_at_ms: None,
                    ..Default::default()
                }],
                updated_at_ms: 0,
                ..Default::default()
            },
        );

        let gateway = delete_provider(&store, "x").unwrap();
        let members: Vec<&str> = gateway.groups[0]
            .members
            .iter()
            .map(|member| member.model.as_str())
            .collect();
        assert_eq!(members, ["router/openai/gpt-5"]);
        assert!(crate::gateway::quota::get("x").is_none(), "额度跟着清掉");
        assert!(crate::gateway::speed::latency("x", "gpt-4o").is_none());
    }

    #[test]
    fn deleting_a_provider_keeps_members_that_name_another_providers_model() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut openai = direct_relay("openai-src", "https://openai.test/v1", "gpt-5");
        openai.name = "deleted-openai".to_string();
        add_provider(&store, openai, "", None).unwrap();
        let mut router = direct_relay(
            "router-src",
            "https://router.test/v1",
            "deleted-openai/gpt-5",
        );
        router.name = "slashed-router".to_string();
        add_provider(&store, router, "", None).unwrap();
        save_group(
            &store,
            &GroupInput {
                name: "slashed".to_string(),
                members: ["deleted-openai/gpt-5", "deleted-openai/gpt-4o", "deleted-openai/*"]
                    .into_iter()
                    .map(|model| GroupMember {
                        model: model.to_string(),
                        weight: 1,
                    })
                    .collect(),
                ..GroupInput::default()
            },
        )
        .unwrap();
        let gateway = delete_provider(&store, "deleted-openai").unwrap();
        let members: Vec<&str> = gateway.groups[0]
            .members
            .iter()
            .map(|member| member.model.as_str())
            .collect();
        assert_eq!(
            members,
            ["deleted-openai/gpt-5", "deleted-openai/*"],
            "另一家声明的完整模型名和还能匹配到它的通配符留下"
        );
    }

    fn subscription_auth(subject: &str, generation: u8, lent: bool) -> String {
        use base64::Engine;
        let claims = json!({
            "iss": "https://auth.openai.com",
            "sub": subject,
            "generation": generation,
        });
        let jwt = format!(
            "header.{}.signature",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        json!({
            "auth_mode": "chatgpt",
            crate::official_login::GATEWAY_OWNED_MARKER: true,
            crate::official_login::LENT_TO_CODEX_MARKER: lent,
            "last_refresh": format!("generation-{generation}"),
            "tokens": {
                "account_id": "shared-workspace",
                "id_token": jwt,
                "access_token": format!("access-{subject}-{generation}"),
                "refresh_token": format!("refresh-{subject}-{generation}"),
            }
        }).to_string()
    }

    #[test]
    fn subscription_policy_update_preserves_official_credentials_and_transport() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let relay = RelayProfile {
            name: "ChatGPT".to_string(),
            relay_mode: RelayMode::Official,
            base_url: String::new(),
            auth_contents: subscription_auth("alice", 0, false),
            model: "gpt-6.1-sol".to_string(),
            model_list: "gpt-6.1-sol".to_string(),
            ..RelayProfile::default()
        };
        let (_, id) = add_provider(&store, relay, "login:chatgpt", None).unwrap();
        let before = store.load().unwrap();
        let policy = crate::gateway::store::SubscriptionPolicy {
            default_used_percent_limit: Some(80),
            ..Default::default()
        };
        let updated = update_provider(&store, &id, &ProviderInput {
            subscription_policy: Some(policy.clone()),
            ..ProviderInput::default()
        }).unwrap();
        assert_eq!(updated.provider(&id).unwrap().relay, before.provider(&id).unwrap().relay);
        assert_eq!(updated.provider(&id).unwrap().subscription_policy.as_ref(), Some(&policy));
        let updated = update_provider(&store, &id, &ProviderInput {
            name: "Renamed account".into(),
            model: "new-model".into(),
            model_list: "new-model\nanother-model".into(),
            proxy: Some("http://127.0.0.1:7890".into()),
            strip_image_generation_tool: Some(true),
            ..Default::default()
        }).unwrap();
        let provider = updated.provider(&id).unwrap();
        let original = before.provider(&id).unwrap();
        assert_eq!(provider.relay.name, "Renamed account");
        assert_eq!(provider.relay.model, "new-model");
        assert_eq!(provider.relay.model_list, "new-model\nanother-model");
        assert_eq!(provider.proxy, "http://127.0.0.1:7890");
        assert!(provider.relay.strip_image_generation_tool);
        assert_eq!(provider.relay.auth_contents, original.relay.auth_contents);
        assert_eq!(provider.relay.official_account_ref, original.relay.official_account_ref);
        assert_eq!(provider.relay.relay_mode, original.relay.relay_mode);
        assert_eq!(provider.subscription_policy.as_ref(), Some(&policy));
        let persisted_before_rejected = store.load().unwrap();
        assert!(update_provider(&store, &id, &ProviderInput {
            proxy: Some("not a proxy".into()),
            ..Default::default()
        }).is_err());
        let persisted = store.load().unwrap();
        assert_eq!(persisted, persisted_before_rejected);
        let persisted_provider = persisted.provider(&id).unwrap();
        assert_eq!(persisted_provider.relay.model, "");
        assert_eq!(
            persisted_provider.relay.model_list,
            "new-model\nanother-model"
        );
        assert_eq!(
            persisted_provider.relay.gateway_proxy.as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(persisted_provider.relay.auth_contents, original.relay.auth_contents);
        assert_eq!(
            persisted_provider.relay.official_account_ref,
            original.relay.official_account_ref
        );
        assert_eq!(persisted_provider.relay.relay_mode, original.relay.relay_mode);
    }

    #[test]
    fn returning_lent_login_preserves_another_member_in_the_same_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let home = temp.path().join("codex");
        std::fs::create_dir_all(&home).unwrap();
        let original = subscription_auth("alice", 0, true);
        let other = subscription_auth("bob", 1, false);
        let relay = RelayProfile {
            name: "ChatGPT".to_string(),
            relay_mode: RelayMode::Official,
            auth_contents: original.clone(),
            ..RelayProfile::default()
        };
        let (_, id) = add_provider(&store, relay, "login:chatgpt", None).unwrap();
        std::fs::write(home.join("auth.json"), &other).unwrap();
        return_lent_login(&store, &home).unwrap();
        assert_eq!(std::fs::read_to_string(home.join("auth.json")).unwrap(), other);
        let gateway = store.load().unwrap();
        let stored = &gateway.provider(&id).unwrap().relay;
        assert!(crate::native_auth::same_credential_generation(&stored.auth_contents, &original));
        assert!(!crate::official_login::is_lent_to_codex(stored));
    }

    #[test]
    fn returning_lent_login_saves_the_complete_rotated_token_set() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let home = temp.path().join("codex");
        std::fs::create_dir_all(&home).unwrap();
        let relay = RelayProfile {
            name: "ChatGPT".to_string(),
            relay_mode: RelayMode::Official,
            auth_contents: subscription_auth("alice", 0, true),
            ..RelayProfile::default()
        };
        let (_, id) = add_provider(&store, relay, "login:chatgpt", None).unwrap();
        let mut live: Value = serde_json::from_str(&subscription_auth("alice", 1, false)).unwrap();
        live["OPENAI_API_KEY"] = json!("local-gateway-key");
        let mut partial = live.clone();
        partial["tokens"].as_object_mut().unwrap().remove("refresh_token");
        std::fs::write(home.join("auth.json"), partial.to_string()).unwrap();
        assert!(return_lent_login(&store, &home).is_err());
        let gateway = store.load().unwrap();
        let stored = &gateway.provider(&id).unwrap().relay;
        assert!(crate::official_login::is_lent_to_codex(stored));
        assert!(crate::native_auth::same_credential_generation(
            &stored.auth_contents, &subscription_auth("alice", 0, true)
        ));
        assert_eq!(std::fs::read_to_string(home.join("auth.json")).unwrap(), partial.to_string());

        std::fs::write(home.join("auth.json"), live.to_string()).unwrap();
        return_lent_login(&store, &home).unwrap();
        let gateway = store.load().unwrap();
        let saved: Value = serde_json::from_str(&gateway.provider(&id).unwrap().relay.auth_contents).unwrap();
        assert_eq!(saved["tokens"], live["tokens"]);
        assert_eq!(saved["last_refresh"], live["last_refresh"]);
        let native: Value = serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
        assert!(native.get("tokens").is_none());
        assert_eq!(native["OPENAI_API_KEY"], "local-gateway-key");
    }

    #[test]
    fn returning_lent_login_does_not_revert_an_unpublished_gateway_rotation() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let home = temp.path().join("codex");
        std::fs::create_dir_all(&home).unwrap();
        let previous = subscription_auth("alice", 0, false);
        let rotated = subscription_auth("alice", 1, true);
        let relay = RelayProfile {
            name: "ChatGPT".to_string(),
            relay_mode: RelayMode::Official,
            auth_contents: subscription_auth("alice", 0, true),
            ..RelayProfile::default()
        };
        let (_, id) = add_provider(&store, relay, "login:chatgpt", None).unwrap();
        std::fs::write(home.join("auth.json"), &previous).unwrap();
        store.update(|gateway| {
            let provider = gateway.providers.iter_mut().find(|p| p.relay.id == id).unwrap();
            crate::native_auth::preserve_projected_login(provider, "", &previous)?;
            provider.relay.auth_contents = rotated.clone();
            provider.enabled = false;
            Ok(())
        }).unwrap();
        return_lent_logins(&store, &home, true).unwrap();
        let gateway = store.load().unwrap();
        let saved = &gateway.provider(&id).unwrap().relay;
        assert!(!crate::official_login::is_lent_to_codex(saved));
        assert!(crate::native_auth::same_credential_generation(&saved.auth_contents, &rotated));
        let desktop: Value = serde_json::from_slice(&std::fs::read(home.join("auth.json")).unwrap()).unwrap();
        assert!(desktop.get("tokens").is_none());
    }

    #[test]
    fn pretty_model_names_match_the_manager() {
        for (raw, pretty) in [
            ("gpt-6.1-sol", "GPT-6.1-Sol"),
            ("deepseek-v4-pro", "DeepSeek-V4-Pro"),
            ("claude-opus-5-5", "Claude-Opus-5-5"),
            ("kimi-k2.5", "Kimi-K2.5"),
            ("qwen3-235b-a22b", "Qwen3-235B-A22B"),
            ("o3-mini", "o3-Mini"),
            ("glm-5.3", "GLM-5.3"),
            ("anthropic/claude-sonnet-5", "anthropic/Claude-Sonnet-5"),
            ("MiniMax-M3", "MiniMax-M3"),
        ] {
            assert_eq!(pretty_model_name(raw), pretty, "{raw}");
        }
    }

    /// 未公布模型（限定名指向成员没声明的模型）走「单模型 profile 重建目录」的回退分支：
    /// 同一条接线里重复问它，不该重复重建（#3574）。
    #[test]
    fn member_catalog_cache_reuses_unpublished_fallback() {
        use crate::gateway::store::AgentBinding;
        use crate::settings::{RelayProfile, RelayProtocol};

        let mut relay = RelayProfile {
            id: "a".into(),
            protocol: RelayProtocol::ChatCompletions,
            base_url: "https://gateway.test/v1".into(),
            api_key: "sk-test".into(),
            ..RelayProfile::default()
        };
        relay.model = "m0".into();
        relay.model_list = "m0\nm1".into();
        let mut gateway = GatewaySettings::default();
        gateway
            .providers
            .push(serde_json::from_value(json!({ "relay": relay })).unwrap());
        let binding = AgentBinding {
            model: "m0".into(),
            ..AgentBinding::default()
        };

        let mut cache = MemberCatalogCache::new(&gateway, &binding);
        let index = cache.index_of("a").expect("成员要在池里");

        let before = crate::aggregate_catalog::member_catalog_builds();
        let first = cache.entry(&gateway, index, "unlisted-model");
        let after_first = crate::aggregate_catalog::member_catalog_builds() - before;
        let second = cache.entry(&gateway, index, "unlisted-model");
        let after_second = crate::aggregate_catalog::member_catalog_builds() - before;

        assert!(after_first >= 1, "未公布模型要先走一次回退重建");
        assert_eq!(first, second, "同一个未公布模型两次结果要一致");
        assert_eq!(
            after_second, after_first,
            "重复问同一个未公布模型不该再重建目录"
        );
    }

    #[test]
    fn refresh_gate_coalesces_overlapping_requests() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let gate = RefreshGate::new();
        let runs = AtomicUsize::new(0);
        let started = Barrier::new(2);
        let release = Barrier::new(2);

        std::thread::scope(|scope| {
            let leader = scope.spawn(|| {
                gate.run(|| {
                    if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                        started.wait();
                        release.wait();
                    }
                    Ok(1)
                })
            });

            started.wait();
            let joiners: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        gate.run(|| {
                            runs.fetch_add(1, Ordering::SeqCst);
                            Ok(1)
                        })
                    })
                })
                .collect();
            for joiner in joiners {
                assert_eq!(
                    joiner.join().unwrap().unwrap(),
                    None,
                    "重叠的请求应并进正在跑的那一轮"
                );
            }
            release.wait();
            assert_eq!(leader.join().unwrap().unwrap(), Some(1));
        });

        assert_eq!(runs.load(Ordering::SeqCst), 2, "第一轮 + 一次补跑");
        assert_eq!(
            gate.run(|| Ok(2)).unwrap(),
            Some(2),
            "跑完之后的新请求自己当 leader"
        );
    }

    #[test]
    fn refresh_gate_does_not_drop_requests_arriving_during_rerun() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let gate = RefreshGate::new();
        let runs = AtomicUsize::new(0);
        let round1_started = Barrier::new(2);
        let round1_release = Barrier::new(2);
        let round2_started = Barrier::new(2);
        let round2_release = Barrier::new(2);

        std::thread::scope(|scope| {
            let leader = scope.spawn(|| {
                gate.run(|| {
                    let round = runs.fetch_add(1, Ordering::SeqCst);
                    if round == 0 {
                        round1_started.wait();
                        round1_release.wait();
                    } else if round == 1 {
                        round2_started.wait();
                        round2_release.wait();
                    }
                    Ok(round + 1)
                })
            });

            // 首轮期间塞入一个请求，触发第 2 轮补跑。
            round1_started.wait();
            assert_eq!(gate.run(|| Ok(99)).unwrap(), None);
            round1_release.wait();

            // 补跑（第 2 轮）期间再塞入一个请求，必须触发第 3 轮，不能被吞掉（#3643）。
            round2_started.wait();
            assert_eq!(gate.run(|| Ok(99)).unwrap(), None);
            round2_release.wait();

            assert_eq!(leader.join().unwrap().unwrap(), Some(1));
        });

        assert_eq!(
            runs.load(Ordering::SeqCst),
            3,
            "首轮 + 首次补跑 + 补跑期间到来的第三轮"
        );
    }

    #[test]
    fn refresh_gate_run_wait_propagates_covering_round_result_and_errors() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let gate = RefreshGate::new();
        let runs = AtomicUsize::new(0);
        let started = Barrier::new(2);
        let release = Barrier::new(2);

        std::thread::scope(|scope| {
            let leader = scope.spawn(|| {
                gate.run(|| {
                    let round = runs.fetch_add(1, Ordering::SeqCst);
                    if round == 0 {
                        started.wait();
                        release.wait();
                        Ok(1)
                    } else {
                        Err(anyhow::anyhow!("second round failed"))
                    }
                })
            });

            started.wait();
            let waiter = scope.spawn(|| gate.run_wait(|| Ok(99)));
            // 给 waiter 足够时间登记序号并进入 condvar 等待。
            std::thread::sleep(std::time::Duration::from_millis(30));
            release.wait();

            assert_eq!(leader.join().unwrap().unwrap(), Some(1));
            let waiter_err = waiter
                .join()
                .unwrap()
                .expect_err("等待者必须收到覆盖自己那一轮的错误");
            assert!(waiter_err.to_string().contains("second round failed"), "{waiter_err:#}");
        });

        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(gate.run_wait(|| Ok(3)).unwrap(), 3);
    }

    #[test]
    fn refresh_gate_leader_panic_wakes_waiters_and_unlocks_gate() {
        use std::sync::Barrier;

        let gate = RefreshGate::new();
        let started = Barrier::new(2);
        let release = Barrier::new(2);

        std::thread::scope(|scope| {
            let leader = scope.spawn(|| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = gate.run(|| {
                        started.wait();
                        release.wait();
                        panic!("simulated leader panic");
                    });
                }))
            });

            started.wait();
            let waiter = scope.spawn(|| gate.run_wait(|| Ok(42)));
            std::thread::sleep(std::time::Duration::from_millis(30));
            release.wait();

            assert!(leader.join().unwrap().is_err());
            let waiter_err = waiter.join().unwrap().expect_err("leader panic 后等待者应被唤醒报错");
            assert!(waiter_err.to_string().contains("异常中断"), "{waiter_err:#}");
        });

        assert_eq!(gate.run_wait(|| Ok(7)).unwrap(), 7, "panic 后闸门必须恢复可用");
    }
}
