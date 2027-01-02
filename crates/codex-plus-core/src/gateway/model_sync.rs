//! 供应商的模型列表与价格：用存下的凭据重新拉上游模型、手动保存模型列表、
//! 按公开价格表给没填价的模型补价格、定期检查上游有没有新模型。
//!
//! 检查结果记在 [`GatewayProvider`] 的 `upstream_new` / `upstream_gone` 里，界面据此提示；
//! 用户保存模型列表后清掉。后台检查只提示，不自动改用户整理过的列表；用户点「从上游同步」
//! 先看预览（[`preview_upstream_sync`]），勾选要删、要加的再写入（[`apply_upstream_sync`]）。

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::bail;
use serde::{Deserialize, Serialize};

use crate::gateway::accounts;
use crate::gateway::store::{GatewayProvider, GatewaySettings, GatewayStore, ProviderPrice};
use crate::gateway::subscriptions;
use crate::settings::{RelayProfile, RelayProtocol};

type PreviewProtocolsKey = (PathBuf, String);

#[derive(Default)]
struct UpstreamModels {
    models: Vec<String>,
    protocols: BTreeMap<String, RelayProtocol>,
    payload: Option<serde_json::Value>,
}

struct PreviewProtocols {
    connection: String,
    protocols: BTreeMap<String, RelayProtocol>,
}

/// 暂存「从上游同步」预览阶段读到的每模型协议覆盖（如 Copilot `supported_endpoints`），
/// 供紧随其后的 [`apply_upstream_sync`] 持久化写入；按 `(store.path, provider_id)` 隔离。
fn previewed_model_protocols(
) -> &'static Mutex<HashMap<PreviewProtocolsKey, PreviewProtocols>> {
    static CACHE: OnceLock<Mutex<HashMap<PreviewProtocolsKey, PreviewProtocols>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn store_previewed_protocols(
    store: &GatewayStore,
    provider: &GatewayProvider,
    protocols: BTreeMap<String, RelayProtocol>,
) {
    let mut map = previewed_model_protocols()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (store.path.clone(), provider.relay.id.clone());
    if protocols.is_empty() {
        map.remove(&key);
    } else {
        map.insert(key, PreviewProtocols {
            connection: super::balance::balance_revision(provider),
            protocols,
        });
    }
}

fn take_previewed_protocols(
    store: &GatewayStore,
    provider: &GatewayProvider,
) -> Option<BTreeMap<String, RelayProtocol>> {
    previewed_model_protocols()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&(store.path.clone(), provider.relay.id.clone()))
        .filter(|preview| preview.connection == super::balance::balance_revision(provider))
        .map(|preview| preview.protocols)
}

/// 将上游 `supported_endpoints` 推导出的每模型协议合并进 `existing`：
/// 同名模型（忽略大小写与 `[1M]` 后缀）若已有用户显式配置则保留不覆盖（#3712）。
fn merge_discovered_model_protocols(
    existing: &mut BTreeMap<String, RelayProtocol>,
    discovered: &BTreeMap<String, RelayProtocol>,
) {
    for (model, proto) in discovered {
        let slug = model_slug(model);
        let already_set = existing
            .keys()
            .any(|known| model_slug(known).eq_ignore_ascii_case(&slug));
        if !already_set {
            existing.insert(model.clone(), *proto);
        }
    }
}

/// 上游模型列表和现有列表的差异。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDiff {
    /// 上游现在的全部模型。
    pub upstream: Vec<String>,
    /// 上游有、列表里没有的。
    pub added: Vec<String>,
    /// 列表里有、上游已经没有的。
    pub removed: Vec<String>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// 模型名去掉 `[1M]` 这类窗口后缀：列表里的 `claude-opus-4-6[1M]` 和上游的 `claude-opus-4-6` 是同一个模型。
fn model_slug(model: &str) -> String {
    crate::model_suffix::parse_model_suffix(model.trim())
        .0
        .trim()
        .to_string()
}

/// `list` 里有没有和 `model` 同名的（忽略大小写和窗口后缀）。
fn has_model(list: &[String], model: &str) -> bool {
    let slug = model_slug(model);
    list.iter()
        .any(|item| model_slug(item).eq_ignore_ascii_case(&slug))
}

/// 比较时忽略大小写和 `[1M]` 这类窗口后缀。
pub fn diff_models(current: &[String], upstream: &[String]) -> ModelDiff {
    let has = |list: &[String], model: &str| has_model(list, model);
    ModelDiff {
        upstream: upstream.to_vec(),
        added: upstream
            .iter()
            .filter(|model| !has(current, model))
            .cloned()
            .collect(),
        removed: current
            .iter()
            .filter(|model| !has(upstream, model))
            .cloned()
            .collect(),
    }
}

/// 用存下的凭据重新拉一个网关供应商的模型：订阅账号走各自的接口，OpenCode 用目录，
/// 其它供应商拉 `/models`。订阅账号的凭据从默认网关存储读、刷新后写回那里。
pub async fn upstream_models(relay: &RelayProfile) -> anyhow::Result<Vec<String>> {
    upstream_models_in(&GatewayStore::default(), relay).await
}

/// 同 [`upstream_models`]，`store` 是供应商所在的网关存储：订阅账号刷新后的凭据写回这里。
pub async fn upstream_models_in(
    store: &GatewayStore,
    relay: &RelayProfile,
) -> anyhow::Result<Vec<String>> {
    upstream_models_with_protocols_in(store, relay)
        .await
        .map(|result| result.models)
}

async fn upstream_models_with_protocols_in(
    store: &GatewayStore,
    relay: &RelayProfile,
) -> anyhow::Result<UpstreamModels> {
    if crate::official_login::member_uses_official_login_transport(relay) {
        return Ok(UpstreamModels {
            models: crate::model_catalog::fetch_relay_profile_model_ids(relay).await?.0,
            ..Default::default()
        });
    }
    // 私有接口订阅（Antigravity、Cursor 等）：地址是请求前才拼的本机适配入口，存下的 Base URL
    // 不能拿来拉 `/models`（#3221）。
    if let Some(kind) = accounts::relay_account_kind(relay)
        && kind.starts_with(subscriptions::KIND_PREFIX)
    {
        return Ok(UpstreamModels {
            models: subscription_models(store, relay, &kind).await?,
            ..Default::default()
        });
    }
    // 模型列表也按供应商自己的代理设置拉（#2775）。
    let proxy = crate::http_client::RelayProxy::Profile(relay);
    let (models, discovered_protocols) = match accounts::relay_account_kind(relay).as_deref() {
        Some("copilot") => {
            let prepared = accounts::prepare_relay(relay).await?;
            let token = accounts::CopilotToken {
                token: prepared.api_key.clone(),
                expires_at_ms: 0,
                api_base: prepared.base_url.trim_end_matches('#').to_string(),
                sku: accounts::copilot_token_sku(&prepared),
            };
            let parsed = accounts::fetch_copilot_models_outcome(&token, proxy).await?;
            (parsed.models, parsed.model_protocols)
        }
        Some("grok") => {
            let prepared = accounts::prepare_relay(relay).await?;
            (
                accounts::grok_models(&prepared.api_key, proxy).await,
                BTreeMap::new(),
            )
        }
        Some("chatgpt-api") => {
            let prepared = accounts::prepare_relay(relay).await?;
            (
                accounts::chatgpt_api_models(
                    &prepared.api_key,
                    &crate::relay_config::default_codex_home_dir(),
                    proxy,
                )
                .await,
                BTreeMap::new(),
            )
        }
        _ => {
            let models = match crate::gateway::opencode::plan_of(&relay.base_url) {
                Some(plan) => crate::gateway::opencode::catalog_models(plan).await?,
                None => {
                    let (models, _, payload) =
                        crate::model_catalog::fetch_relay_profile_models(relay).await?;
                    return Ok(UpstreamModels { models, payload, ..Default::default() });
                }
            };
            (models, BTreeMap::new())
        }
    };
    if models.is_empty() {
        bail!("上游没有返回模型");
    }
    Ok(UpstreamModels { models, protocols: discovered_protocols, payload: None })
}

/// 订阅账号的模型：按本机适配入口的流程读最新凭据、快过期时刷新并写回，再照实调这家订阅自己的
/// 模型列表接口（[`subscriptions::Subscription::list_models`]）。拉不到就报错并记诊断日志，
/// 不拿内置默认列表冒充上游结果；没有模型列表接口的订阅给出明确提示。
async fn subscription_models(
    store: &GatewayStore,
    relay: &RelayProfile,
    kind: &str,
) -> anyhow::Result<Vec<String>> {
    let fetched = async {
        if subscriptions::kind_of(relay).is_none() {
            bail!("不认识的订阅类型 {kind}：请升级 Codex++ 或重新登录这个账号");
        }
        let (item, credentials, http) = subscriptions::server::ready_in(store, &relay.id).await?;
        let models: Vec<String> = item
            .list_models(&http, &credentials)
            .await?
            .into_iter()
            .map(|model| model.trim().to_string())
            .filter(|model| !model.is_empty())
            .collect();
        if models.is_empty() {
            bail!("{} 没有返回模型", item.name());
        }
        Ok(models)
    }
    .await;
    if let Err(error) = &fetched {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "gateway.subscription_models_failed",
            serde_json::json!({
                "relayId": relay.id,
                "kind": kind,
                "error": format!("{error:#}"),
            }),
        );
    }
    fetched
}

/// 拉上游模型并和现有列表比较；结果记进供应商（界面据此提示新模型）。
pub async fn check_provider(store: &GatewayStore, id: &str) -> anyhow::Result<ModelDiff> {
    check_provider_tracking(store, id, false).await.map(|(_, diff, _)| diff)
}

/// 检查与导入后的自动同步共用一份快照。检查提示、协议和模型列表必须在同一次更新里校验和写入。
async fn check_provider_tracking(
    store: &GatewayStore,
    id: &str,
    sync: bool,
) -> anyhow::Result<(GatewaySettings, ModelDiff, bool)> {
    let snapshot = store
        .load()?
        .provider(id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("供应商不存在：{id}"))?;
    let fetched = upstream_models_with_protocols_in(store, &snapshot.relay).await;
    // 模型、推理档位和输入输出能力必须来自同一次响应。解析放在写锁外。
    let payload = fetched.as_ref().ok().and_then(|result| result.payload.as_ref());
    let declared = payload
        .map(crate::upstream_model_meta::parse_upstream_model_metas)
        .filter(|metas| !metas.is_empty())
        .map(|metas| super::meta_sync::declared_reasoning(&metas));
    let modalities = payload.map(crate::model_catalog::payload_model_modalities);
    // 拉的这段时间里可能有别的写入：在锁里重新读一次再改。
    let (gateway, result) = store.update(|gateway| {
        let Some(provider) = gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == id)
        else {
            bail!("供应商不存在：{id}");
        };
        // id 可复用。期间换站、换凭据、另一次检查完成或用户编辑模型及其资料都会令本次拉取过期。
        if provider != &snapshot {
            bail!("供应商配置或模型列表已更新，本次获取的结果已失效，请重新获取");
        }
        if sync {
            crate::gateway::codex_link::ensure_unlinked(provider)?;
        }
        provider.models_checked_at_ms = now_ms().max(snapshot.models_checked_at_ms.saturating_add(1));
        let mut reasoning_changed = false;
        match declared {
            Some(declared) if provider.upstream_reasoning.as_ref() != Some(&declared) => {
                provider.upstream_reasoning = Some(declared);
                reasoning_changed = true;
            }
            Some(_) => {}
            // 这类供应商不声明档位，或这次没读到：记成拉过了（空），不让每小时的检查一直重试；
            // 已有的缓存保留到下次读到为止。
            None if provider.upstream_reasoning.is_none() => {
                provider.upstream_reasoning = Some(Default::default());
            }
            None => {}
        }
        let UpstreamModels { models: upstream, protocols: discovered_protocols, .. } = match fetched {
            Ok(result) => result,
            Err(error) => return Ok(Err(error)), // 失败仍记录检查时间，避免下一轮立即重复请求。
        };
        if let Some(modalities) = modalities {
            provider.upstream_meta.modalities = modalities;
        }
        if !discovered_protocols.is_empty() {
            merge_discovered_model_protocols(
                &mut provider.relay.model_protocols,
                &discovered_protocols,
            );
        }
        let diff = if sync {
            sync_models_in(provider, &clean_upstream(&upstream)?)?
        } else {
            let diff = diff_models(&crate::gateway::route::relay_models(&provider.relay), &upstream);
            provider.upstream_new = diff.added.clone();
            provider.upstream_gone = diff.removed.clone();
            diff
        };
        Ok(Ok((diff, reasoning_changed)))
    })?;
    let (diff, reasoning_changed) = result?;
    Ok((gateway, diff, reasoning_changed))
}

/// 去掉上游列表里的空名；一个都不剩时报错——拉取失败或上游临时返回空，不能据此清空用户的列表。
fn clean_upstream(upstream: &[String]) -> anyhow::Result<Vec<String>> {
    let upstream: Vec<String> = upstream
        .iter()
        .map(|model| model.trim())
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .collect();
    if upstream.is_empty() {
        bail!("上游没有返回模型，列表保持不变");
    }
    Ok(upstream)
}

/// 「从上游同步」的预览（#2785）：上游列表和现有列表的差异，只计算、不写入。
/// 界面据此让用户勾选要删的和要加的，确认后用 [`apply_upstream_sync`] 写入。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSyncPreview {
    /// 上游现在的全部模型。
    pub upstream: Vec<String>,
    /// 现在的列表（默认模型在最前）。
    pub current: Vec<String>,
    /// 现在的默认模型。
    pub default_model: String,
    /// 上游有、列表里没有的（忽略大小写和 `[1M]` 后缀；上游自己重名的只算一次）。
    pub added: Vec<String>,
    /// 列表里有、上游已经没有的。
    pub removed: Vec<String>,
}

/// 实际改动：加进列表的和从列表删掉的模型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelChanges {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// 弹窗打开时的版本和本次勾选。手动编辑、默认模型和同步选择一起提交。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelEditContext {
    pub original_models: Vec<String>,
    pub original_default: String,
    pub add: Vec<String>,
    pub remove: Vec<String>,
}

/// 按上游列表算出同步预览（不改任何数据）。上游列表为空时报错。
pub fn preview_upstream_sync(
    store: &GatewayStore,
    id: &str,
    upstream: &[String],
) -> anyhow::Result<ModelSyncPreview> {
    let gateway = store.load()?;
    let provider = gateway
        .provider(id)
        .ok_or_else(|| anyhow::anyhow!("供应商不存在：{id}"))?;
    model_preview(provider, upstream)
}

fn model_preview(provider: &GatewayProvider, upstream: &[String]) -> anyhow::Result<ModelSyncPreview> {
    let upstream = clean_upstream(upstream)?;
    let current = crate::gateway::route::relay_models(&provider.relay);
    let diff = diff_models(&current, &upstream);
    let mut added: Vec<String> = Vec::new();
    for model in diff.added {
        if !has_model(&added, &model) {
            added.push(model);
        }
    }
    Ok(ModelSyncPreview {
        default_model: crate::relay_config::relay_profile_model(&provider.relay)
            .trim()
            .to_string(),
        upstream,
        current,
        added,
        removed: diff.removed,
    })
}

/// 改一个供应商的模型列表：删掉 `remove` 里的（忽略大小写和窗口后缀），把 `add` 里列表还没有的追加到末尾，
/// 其余保持原顺序。默认模型还在就不变，被删了换成列表第一个。被删模型单独填的价格、上下文窗口和
/// 模型资料（思考等级等）一并清掉，同名的还留在列表里（比如只差 `[1M]` 后缀）的不动。
/// 改完列表就是用户看过的，清掉上游检查的提示。删完一个不剩时报错、不改。
fn apply_model_changes(
    provider: &mut crate::gateway::store::GatewayProvider,
    remove: &[String],
    add: &[String],
) -> anyhow::Result<ModelChanges> {
    let current = crate::gateway::route::relay_models(&provider.relay);
    let removed: Vec<String> = current
        .iter()
        .filter(|model| has_model(remove, model))
        .cloned()
        .collect();
    let mut list: Vec<String> = current
        .iter()
        .filter(|model| !has_model(remove, model))
        .cloned()
        .collect();
    // 重名（只差大小写或后缀）的只加一次，报告的新增也按实际加进去的算。
    let mut added = Vec::new();
    for model in add
        .iter()
        .map(|model| model.trim())
        .filter(|model| !model.is_empty())
    {
        if !has_model(&list, model) {
            list.push(model.to_string());
            added.push(model.to_string());
        }
    }
    write_model_list(provider, &list, None, &removed)?;
    Ok(ModelChanges { added, removed })
}

fn write_model_list(
    provider: &mut crate::gateway::store::GatewayProvider,
    list: &[String],
    default_model: Option<&str>,
    removed: &[String],
) -> anyhow::Result<()> {
    if list.is_empty() {
        bail!("改完列表里一个模型都不剩了，至少保留一个");
    }
    // 默认模型同时写进 config 快照，否则读盘时会被快照里的旧值改回来。
    let current = crate::relay_config::relay_profile_model(&provider.relay);
    let requested = default_model.unwrap_or_default().trim();
    let default = list
        .iter()
        .find(|model| model.eq_ignore_ascii_case(requested))
        .or_else(|| list.iter().find(|model| model.eq_ignore_ascii_case(current.trim())))
        .unwrap_or(&list[0])
        .clone();
    crate::relay_config::set_relay_profile_model(&mut provider.relay, &default)?;
    provider.relay.model_list = list.join("\n");
    prune_removed_models(provider, list, removed);
    Ok(())
}

pub(super) fn prune_removed_models(
    provider: &mut crate::gateway::store::GatewayProvider,
    list: &[String],
    removed: &[String],
) {
    // 被删的模型单独填的配置：列表里已经没有同名模型的才清。
    let gone = |name: &str| has_model(removed, name) && !has_model(list, name);
    provider.model_prices.retain(|name, _| !gone(name));
    provider.model_windows.retain(|name, _| !gone(name));
    provider.model_max_output_tokens.retain(|name, _| !gone(name));
    provider.auto_compact.models.retain(|name, _| !gone(name));
    provider.upstream_meta.retain_models(|name| !gone(name));
    if let Some(reasoning) = &mut provider.upstream_reasoning {
        reasoning.retain(|name, _| !gone(name));
    }
    provider.relay.model_metadata = prune_model_metadata(&provider.relay.model_metadata, &gone);
    provider.relay.model_protocols.retain(|name, _| !gone(name));
    provider.upstream_new.clear();
    provider.upstream_gone.clear();
}

fn apply_previewed_protocols(store: &GatewayStore, provider: &mut GatewayProvider) {
    if let Some(mut discovered) = take_previewed_protocols(store, provider) {
        let relay = &mut provider.relay;
        let active = crate::gateway::route::relay_models(relay);
        discovered.retain(|model, _| has_model(&active, model));
        merge_discovered_model_protocols(&mut relay.model_protocols, &discovered);
    }
}

/// 应用用户在同步预览里勾选的改动（#2785）：只删 `remove` 里的、只加 `add` 里的，
/// 没勾的上游新增不加、没勾的下架模型留着。规则见 [`apply_model_changes`]。返回实际的改动。
pub fn apply_upstream_sync(
    store: &GatewayStore,
    id: &str,
    remove: &[String],
    add: &[String],
) -> anyhow::Result<(GatewaySettings, ModelChanges)> {
    store.update(|gateway| {
        let Some(provider) = gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == id)
        else {
            bail!("供应商不存在：{id}");
        };
        crate::gateway::codex_link::ensure_unlinked(provider)?;
        let changes = apply_model_changes(provider, remove, add)?;
        apply_previewed_protocols(store, provider);
        Ok(changes)
    })
}

/// 按上游同步模型列表（多删少补，不经用户挑选）：上游已没有的从列表删掉，上游新增的全部追加到末尾，
/// 其余保持原顺序；默认模型、被删模型资料的处理同 [`apply_model_changes`]。网页导入链接加进池后
/// 自动拉模型时用；供应商详情里的「从上游同步」走 [`preview_upstream_sync`] + [`apply_upstream_sync`]。
///
/// 返回实际新增和删掉的模型（在锁里按最新列表重新比较，`upstream` 为上游的全部模型）。
/// 上游列表为空时报错、不改列表：拉取失败或上游临时返回空，不能把用户的列表清空。
pub fn sync_upstream_models(
    store: &GatewayStore,
    id: &str,
    upstream: &[String],
) -> anyhow::Result<(GatewaySettings, ModelDiff)> {
    let upstream = clean_upstream(upstream)?;
    store.update(|gateway| {
        let Some(provider) = gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == id)
        else {
            bail!("供应商不存在：{id}");
        };
        crate::gateway::codex_link::ensure_unlinked(provider)?;
        sync_models_in(provider, &upstream)
    })
}

fn sync_models_in(
    provider: &mut crate::gateway::store::GatewayProvider,
    upstream: &[String],
) -> anyhow::Result<ModelDiff> {
    let diff = diff_models(&crate::gateway::route::relay_models(&provider.relay), upstream);
    let changes = apply_model_changes(provider, &diff.removed, &diff.added)?;
    Ok(ModelDiff {
        upstream: upstream.to_vec(),
        added: changes.added,
        removed: changes.removed,
    })
}

/// 从模型资料 JSON 里去掉 `gone` 判定为已删除的模型。解析不了就原样返回（不因此丢掉用户的资料）。
fn prune_model_metadata(metadata: &str, gone: &dyn Fn(&str) -> bool) -> String {
    let Ok(serde_json::Value::Object(mut map)) =
        serde_json::from_str::<serde_json::Value>(metadata)
    else {
        return metadata.to_string();
    };
    let before = map.len();
    map.retain(|name, _| !gone(name));
    if map.len() == before {
        return metadata.to_string();
    }
    if map.is_empty() {
        return String::new();
    }
    serde_json::to_string_pretty(&serde_json::Value::Object(map))
        .unwrap_or_else(|_| metadata.to_string())
}

/// 拉上游模型，按上游多删少补（见 [`sync_upstream_models`]），不经用户挑选。
/// 返回的差异是实际新增和删掉的模型。
pub async fn fetch_provider_models(
    store: &GatewayStore,
    id: &str,
) -> anyhow::Result<(GatewaySettings, ModelDiff)> {
    let (gateway, diff, _) = check_provider_tracking(store, id, true).await?;
    Ok((gateway, diff))
}

/// 供应商详情里「从上游同步」的第一步：用存下的凭据拉上游模型（订阅账号、OpenCode 等各走
/// [`upstream_models`] 里自己的接口），算出预览。只读，不改列表、也不记检查结果。
pub async fn preview_provider_models(
    store: &GatewayStore,
    id: &str,
) -> anyhow::Result<ModelSyncPreview> {
    preview_provider_models_with_key(store, id, None).await
}

/// 仅为本次模型目录查询选择已保存的 Key，不改变默认凭据或轮换顺序。
pub fn catalog_relay(
    store: &GatewayStore,
    id: &str,
    key_id: Option<&str>,
) -> anyhow::Result<RelayProfile> {
    let gateway = store.load()?;
    let provider = gateway.provider(id)
        .ok_or_else(|| anyhow::anyhow!("供应商不存在：{id}"))?;
    catalog_relay_for(provider, key_id)
}

fn catalog_relay_for(provider: &GatewayProvider, key_id: Option<&str>) -> anyhow::Result<RelayProfile> {
    let mut relay = provider.relay.clone();
    if let Some(key) = key_id.map(str::trim).filter(|k| !k.is_empty()) {
        if provider.credentials.settings_for(key).is_some_and(|settings| settings.disabled) {
            bail!("这个 Key 已停用，请换一个 Key 获取模型");
        }
        super::probe::select_key(&mut relay, Some(key))?;
    }
    Ok(relay)
}

pub async fn preview_provider_models_with_key(
    store: &GatewayStore,
    id: &str,
    key_id: Option<&str>,
) -> anyhow::Result<ModelSyncPreview> {
    let gateway = store.load()?;
    let provider = gateway.provider(id)
        .ok_or_else(|| anyhow::anyhow!("供应商不存在：{id}"))?;
    let relay = catalog_relay_for(provider, key_id)?;
    let result = upstream_models_with_protocols_in(store, &relay).await?;
    if store.load()?.provider(id) != Some(provider) {
        bail!("供应商配置或模型列表已更新，本次获取的结果已失效，请重新获取");
    }
    let preview = model_preview(provider, &result.models)?;
    store_previewed_protocols(store, provider, result.protocols);
    Ok(preview)
}

/// 检查所有打开的、超过 `max_age` 没检查过的供应商。单个失败不影响其它。返回检查了几个。
pub async fn check_due(store: &GatewayStore, max_age: Duration) -> usize {
    check_due_tracking(store, max_age).await.0
}

/// 同 [`check_due`]，另外返回有没有哪家上游声明的思考档位变了。
/// 还没读过上游档位的供应商（升级上来的）不等满一天，这一轮就补读。
async fn check_due_tracking(store: &GatewayStore, max_age: Duration) -> (usize, bool) {
    let Ok(gateway) = store.load() else {
        return (0, false);
    };
    let due: Vec<String> = gateway
        .providers
        .iter()
        .filter(|provider| {
            provider.enabled
                && (provider.upstream_reasoning.is_none()
                    || now_ms().saturating_sub(provider.models_checked_at_ms)
                        >= max_age.as_millis() as u64)
        })
        .map(|provider| provider.relay.id.clone())
        .collect();
    let mut changed = false;
    for id in &due {
        if let Ok((_, _, reasoning_changed)) = check_provider_tracking(store, id, false).await {
            changed |= reasoning_changed;
        }
    }
    (due.len(), changed)
}

/// 常驻任务：启动时补一次价格，之后每小时看一眼，超过一天没检查的供应商重新拉上游模型。
/// 上游声明的思考档位有变化时调 `on_reasoning_changed`（宿主据此重写 Agent 的模型目录）。
pub async fn watch(store: GatewayStore, on_reasoning_changed: impl Fn() + Send + 'static) {
    let _ = fill_missing_prices(&store, None).await;
    loop {
        if check_due_tracking(&store, Duration::from_secs(24 * 60 * 60)).await.1 {
            on_reasoning_changed();
        }
        tokio::time::sleep(Duration::from_secs(60 * 60)).await;
    }
}

/// 保存手动编辑或刷新后的模型列表：默认模型不在列表里就换成第一个；清掉上游检查的提示。
pub fn set_provider_models(
    store: &GatewayStore,
    id: &str,
    models: &[String],
    default_model: Option<&str>,
) -> anyhow::Result<GatewaySettings> {
    save_provider_model_edit(store, id, models, default_model, None)
}

pub(super) fn check_model_baseline(
    relay: &RelayProfile,
    current: &[String],
    original_models: &[String],
    original_default: &str,
) -> anyhow::Result<()> {
    let default = crate::relay_config::relay_profile_model(relay);
    if current != original_models || default.trim() != original_default {
        bail!("模型列表或默认模型已在其他窗口更新，请重新打开后再编辑");
    }
    Ok(())
}

pub fn save_provider_model_edit(
    store: &GatewayStore,
    id: &str,
    models: &[String],
    default_model: Option<&str>,
    edit: Option<&ModelEditContext>,
) -> anyhow::Result<GatewaySettings> {
    let mut list: Vec<String> = Vec::new();
    for model in models {
        let model = model.trim();
        if !model.is_empty() && !list.iter().any(|item| item.eq_ignore_ascii_case(model)) {
            list.push(model.to_string());
        }
    }
    let (gateway, ()) = store.update(|gateway| {
        let Some(provider) = gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == id)
        else {
            bail!("供应商不存在：{id}");
        };
        // 引用 Codex 直连供应商的：模型列表归直连供应商，在 Codex「连接与供应商」里改。
        crate::gateway::codex_link::ensure_unlinked(provider)?;
        let current = crate::gateway::route::relay_models(&provider.relay);
        if let Some(edit) = edit {
            check_model_baseline(&provider.relay, &current, &edit.original_models, &edit.original_default)?;
            if edit.add.iter().any(|name| !has_model(&list, name))
                || edit.remove.iter().any(|name| list.contains(name))
            {
                bail!("同步选择与最终模型列表不一致，请重新确认");
            }
        }
        let removed = current.into_iter().filter(|name| !has_model(&list, name)).collect::<Vec<_>>();
        write_model_list(provider, &list, default_model, &removed)?;
        if edit.is_some_and(|edit| !edit.add.is_empty() || !edit.remove.is_empty()) {
            apply_previewed_protocols(store, provider);
        }
        Ok(())
    })?;
    Ok(gateway)
}

/// 按公开价格表给没填价的模型补价格。只补「供应商没有统一价格、这个模型也没单独填」的；
/// `only` 为 `None` 时处理全部供应商。返回补了几个模型。
/// 公开价格表的一条匹配 → 供应商价格（没写币种的按美元）。
fn price_from_match(found: crate::model_pricing::PriceMatch) -> ProviderPrice {
    ProviderPrice {
        currency: if found.currency.is_empty() {
            "USD".to_string()
        } else {
            found.currency
        },
        input: found.input,
        cached_input: found.cached_input,
        output: found.output,
        ..ProviderPrice::default()
    }
}

fn merge_public_price(prices: &mut BTreeMap<String, ProviderPrice>, model: &str, mut price: ProviderPrice) {
    let slug = model_slug(model);
    if let Some((_, previous)) = prices.iter().find(|(name, _)| model_slug(name).eq_ignore_ascii_case(&slug)) {
        // 公开表只提供标准单价。倍率与币种无关，独立 Fast 单价只能沿用相同币种的金额。
        price.fast_multiplier = previous.fast_multiplier;
        if previous.currency.trim().eq_ignore_ascii_case(price.currency.trim()) {
            price.fast_input = previous.fast_input;
            price.fast_cached_input = previous.fast_cached_input;
            price.fast_output = previous.fast_output;
        }
    }
    prices.retain(|name, _| !model_slug(name).eq_ignore_ascii_case(&slug));
    prices.insert(model.to_string(), price);
}

/// 一键同步：按公开价格表更新一个供应商所有模型的价格。查得到的覆盖（包括手动填过的），
/// 查不到的保留原值。返回（查到几个，一共几个模型）。
pub async fn sync_public_prices(store: &GatewayStore, id: &str) -> anyhow::Result<(usize, usize)> {
    let relay = store
        .load()?
        .provider(id)
        .map(|provider| provider.relay.clone())
        .ok_or_else(|| anyhow::anyhow!("供应商不存在：{id}"))?;
    let models = crate::gateway::route::relay_models(&relay);
    let (catalog, _) = crate::model_pricing::load_catalog(false).await?;
    let found: Vec<(String, ProviderPrice)> = models
        .iter()
        .filter_map(|model| {
            catalog
                .lookup(&relay.base_url, model)
                .map(|hit| (model.clone(), price_from_match(hit)))
        })
        .collect();
    if !found.is_empty() {
        store.update(|gateway| {
            let Some(provider) = gateway
                .providers
                .iter_mut()
                .find(|provider| provider.relay.id == id)
            else {
                bail!("供应商不存在：{id}");
            };
            if provider.relay.base_url != relay.base_url
                || crate::gateway::route::relay_models(&provider.relay) != models
            {
                bail!("供应商或模型列表已更新，请重新同步价格");
            }
            for (model, price) in &found {
                merge_public_price(&mut provider.model_prices, model, price.clone());
            }
            Ok(())
        })?;
    }
    Ok((found.len(), models.len()))
}

pub async fn fill_missing_prices(
    store: &GatewayStore,
    only: Option<&str>,
) -> anyhow::Result<usize> {
    let gateway = store.load()?;
    let wanted: Vec<(String, String, Vec<String>)> = gateway
        .providers
        .iter()
        .filter(|provider| {
            only.is_none_or(|id| provider.relay.id == id) && provider.price.is_none()
        })
        .map(|provider| {
            let missing = crate::gateway::route::relay_models(&provider.relay)
                .into_iter()
                .filter(|model| provider.price_for(model).is_none())
                .collect::<Vec<_>>();
            (
                provider.relay.id.clone(),
                provider.relay.base_url.clone(),
                missing,
            )
        })
        .filter(|(_, _, missing)| !missing.is_empty())
        .collect();
    if wanted.is_empty() {
        return Ok(0);
    }
    let (catalog, _) = crate::model_pricing::load_catalog(false).await?;
    // 拉价格表期间可能有别的写入：在锁里重新读一次再补。
    let (_, filled) = store.update(|gateway| {
        let mut filled = 0;
        for (id, base_url, missing) in wanted {
            let Some(provider) = gateway
                .providers
                .iter_mut()
                .find(|provider| provider.relay.id == id)
            else {
                continue;
            };
            if provider.relay.base_url != base_url || provider.price.is_some() {
                continue;
            }
            let active = crate::gateway::route::relay_models(&provider.relay);
            for model in missing {
                if !active.contains(&model) || provider.price_for(&model).is_some() {
                    continue;
                }
                if let Some(found) = catalog.lookup(&base_url, &model) {
                    provider.model_prices.insert(model, price_from_match(found));
                    filled += 1;
                }
            }
        }
        Ok(filled)
    })?;
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::store::GatewayProvider;

    #[test]
    fn diff_ignores_case_and_reports_both_sides() {
        let current = vec!["GPT-6".to_string(), "old".to_string()];
        let upstream = vec!["gpt-6".to_string(), "new".to_string()];
        let diff = diff_models(&current, &upstream);
        assert_eq!(diff.added, vec!["new"]);
        assert_eq!(diff.removed, vec!["old"]);
    }

    #[test]
    fn saving_models_keeps_default_when_present_and_clears_hints() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(GatewayProvider {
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
            upstream_new: vec!["b".into()],
            upstream_gone: vec!["x".into()],
            models_checked_at_ms: 1,
            newapi_access: None,
            subscription_policy: None,
            upstream_meta: Default::default(),
            upstream_reasoning: None,
            auto_compact: Default::default(),
            relay: RelayProfile {
                id: "p".into(),
                model: "a".into(),
                model_list: "a\nx".into(),
                ..RelayProfile::default()
            },
            extra: Default::default(),
            credentials: Default::default(),
        });
        store.save(&gateway).unwrap();

        let saved = set_provider_models(
            &store,
            "p",
            &[" a ".into(), "b".into(), "B".into(), "".into()],
            None,
        )
        .unwrap();
        let provider = saved.provider("p").unwrap();
        assert_eq!(provider.relay.model_list, "a\nb");
        assert_eq!(provider.relay.model, "a");
        assert!(provider.upstream_new.is_empty() && provider.upstream_gone.is_empty());

        let saved = set_provider_models(&store, "p", &["c".into()], None).unwrap();
        assert_eq!(
            saved.provider("p").unwrap().relay.model,
            "c",
            "默认模型不在列表里就换成第一个"
        );

        let saved = set_provider_models(&store, "p", &["c".into(), "d".into()], Some("d")).unwrap();
        assert_eq!(saved.provider("p").unwrap().relay.model, "d");
        let reloaded = store.load().unwrap();
        let relay = &reloaded.provider("p").unwrap().relay;
        assert_eq!(crate::relay_config::relay_profile_model(relay), "d");
        assert_eq!(relay.model_list, "c\nd");
    }

    fn provider_with(relay: RelayProfile) -> GatewayProvider {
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
            models_checked_at_ms: 1,
            newapi_access: None,
            subscription_policy: None,
            upstream_meta: Default::default(),
            upstream_reasoning: None,
            auto_compact: Default::default(),
            relay,
            extra: Default::default(),
            credentials: Default::default(),
        }
    }

    fn price(input: f64) -> ProviderPrice {
        serde_json::from_value(serde_json::json!({ "input": input, "output": input })).unwrap()
    }

    #[test]
    fn public_price_updates_keep_fast_multiplier_and_same_currency_rates() {
        let previous = ProviderPrice {
            currency: "CNY".into(),
            fast_multiplier: Some(2.5),
            fast_input: Some(6.0),
            fast_cached_input: Some(2.0),
            fast_output: Some(12.0),
            ..price(5.0)
        };
        let mut prices = BTreeMap::from([
            ("M[1M]".into(), previous.clone()),
            ("other".into(), previous.clone()),
        ]);
        merge_public_price(&mut prices, "m", ProviderPrice { currency: "cny".into(), ..price(9.0) });
        assert_eq!(prices.len(), 2);
        let matched = &prices["m"];
        assert_eq!(matched.input, 9.0);
        assert_eq!(matched.fast_multiplier, Some(2.5));
        assert_eq!(matched.fast_input, Some(6.0));
        assert_eq!(matched.fast_cached_input, Some(2.0));
        assert_eq!(matched.fast_output, Some(12.0));
        merge_public_price(&mut prices, "m", ProviderPrice { currency: "USD".into(), ..price(1.0) });
        let matched = &prices["m"];
        assert_eq!(matched.fast_multiplier, Some(2.5));
        assert_eq!((matched.fast_input, matched.fast_cached_input, matched.fast_output), (None, None, None));
        assert_eq!(prices["other"], previous);
    }

    #[tokio::test]
    async fn stale_model_fetch_cannot_replace_edited_models_or_mark_them_gone() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

        for (sync, change_site) in [(true, true), (true, false), (false, true)] {
            let temp = tempfile::tempdir().unwrap();
            let store = GatewayStore::at(temp.path().join("gateway.json"));
            let old = MockServer::start().await;
            let new = MockServer::start().await;
            let mut relay = RelayProfile {
                id: "stale-model-fixture".into(),
                name: "mock".into(),
                model: "original".into(),
                model_list: "original".into(),
                base_url: format!("{}/v1", old.uri()),
                api_key: "mock-original".into(),
                relay_mode: crate::settings::RelayMode::PureApi,
                ..Default::default()
            };
            crate::relay_config::normalize_relay_profile_for_storage(&mut relay).unwrap();
            store.update(|gateway| {
                let mut provider = provider_with(relay);
                provider.proxy = "direct".into();
                gateway.providers.push(provider);
                Ok(())
            }).unwrap();
            assert_eq!(store.load().unwrap().providers[0].relay.base_url, format!("{}/v1", old.uri()));
            // 借旧站已收到请求但尚未发送答复的窗口，模拟另一处保存新站或手工模型。
            let editor = store.clone();
            let mut replacement = RelayProfile {
                id: "stale-model-fixture".into(),
                name: "mock".into(),
                model: "new-only".into(),
                model_list: "new-only".into(),
                base_url: format!("{}/v1", new.uri()),
                api_key: "mock-replacement".into(),
                relay_mode: crate::settings::RelayMode::PureApi,
                ..Default::default()
            };
            crate::relay_config::normalize_relay_profile_for_storage(&mut replacement).unwrap();
            Mock::given(path("/v1/models"))
                .respond_with(move |_: &wiremock::Request| {
                    editor.update(|gateway| {
                        let provider = &mut gateway.providers[0];
                        if change_site {
                            provider.relay.clone_from(&replacement);
                        } else {
                            provider.relay.model_list = "original\nnew-only".into();
                            crate::relay_config::set_relay_profile_model(&mut provider.relay, "new-only")?;
                        }
                        provider.model_windows.insert("new-only".into(), 32_000);
                        Ok(())
                    }).unwrap();
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "object":"list", "data":[{"id":"old-only", "object":"model"}]
                    }))
                })
                .mount(&old).await;
            let id = "stale-model-fixture";
            let result = if sync {
                fetch_provider_models(&store, id).await.map(|(_, diff)| diff)
            } else {
                check_provider(&store, id).await
            };
            assert!(result.unwrap_err().to_string().contains("失效"));
            let gateway = store.load().unwrap();
            let provider = gateway.provider(id).unwrap();
            let expected_url = if change_site { new.uri() } else { old.uri() };
            assert_eq!(provider.relay.base_url, format!("{expected_url}/v1"));
            assert_eq!(crate::relay_config::relay_profile_model(&provider.relay), "new-only");
            assert_eq!(provider.model_windows["new-only"], 32_000);
            assert!(!provider.relay.model_list.contains("old-only"));
            assert!(provider.upstream_new.is_empty() && provider.upstream_gone.is_empty());
            assert_eq!(provider.models_checked_at_ms, 1);
            assert!(new.received_requests().await.unwrap().is_empty());
        }
    }

    #[test]
    fn diff_treats_window_suffix_as_the_same_model() {
        let diff = diff_models(&["claude-opus-4-6[1M]".into()], &["Claude-Opus-4-6".into()]);
        assert!(diff.added.is_empty() && diff.removed.is_empty(), "{diff:?}");
    }

    #[test]
    fn model_edit_replaces_last_model_and_rejects_stale_or_empty_edits_atomically() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut gateway = GatewaySettings::default();
        let id = "model-edit-replacement";
        let mut provider = provider_with(RelayProfile {
            id: id.into(),
            config_contents: "model = \"old\"\n".into(),
            model_list: "old".into(),
            model_metadata: r#"{"old":{"default_reasoning_level":"high"}}"#.into(),
            ..RelayProfile::default()
        });
        provider.model_prices.insert("OLD".into(), price(0.5));
        provider.model_windows.insert("old[1M]".into(), 1_000_000);
        provider.model_max_output_tokens.insert("old".into(), 8192);
        provider.upstream_reasoning = Some(BTreeMap::from([("old".to_string(), Default::default())]));
        provider.upstream_gone.push("old".into());
        gateway.providers.push(provider);
        store.save(&gateway).unwrap();
        let edit = ModelEditContext {
            original_models: vec!["old".into()],
            original_default: "old".into(),
            remove: vec!["old".into()],
            add: vec![],
        };
        let save = |models: &[String]| save_provider_model_edit(&store, id, models, Some("manual-new"), Some(&edit));
        let original = std::fs::read(&store.path).unwrap();
        assert!(save(&[]).is_err());
        assert_eq!(std::fs::read(&store.path).unwrap(), original);
        save(&["manual-new".into()]).unwrap();
        let saved = store.load().unwrap();
        let provider = saved.provider(id).unwrap();
        assert_eq!(crate::relay_config::relay_profile_model(&provider.relay), "manual-new");
        assert_eq!(provider.relay.model_list, "manual-new");
        assert!(provider.upstream_gone.is_empty());
        assert!(provider.model_prices.is_empty());
        assert!(provider.model_windows.is_empty());
        assert!(provider.model_max_output_tokens.is_empty());
        assert!(!provider.relay.model_metadata.contains("old"));
        assert!(provider.upstream_reasoning.as_ref().is_none_or(|values| values.is_empty()));

        set_provider_models(&store, id, &["old".into(), "parallel".into()], Some("old")).unwrap();
        let concurrent = std::fs::read(&store.path).unwrap();
        assert!(save(&["manual-new".into()]).unwrap_err().to_string().contains("其他窗口"));
        assert_eq!(std::fs::read(&store.path).unwrap(), concurrent);
    }

    #[tokio::test]
    async fn only_a_checked_provider_can_publish_modalities_from_its_own_response() {
        use crate::model_catalog::fetch_relay_profile_model_ids;
        use crate::settings::{RelayMode, RelayProfile};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

        let temp = tempfile::tempdir().unwrap();
        let _scope = crate::gateway::store::GatewayPathTestScope::new(temp.path());
        let current = MockServer::start().await;
        let draft = MockServer::start().await;
        for (server, inputs) in [(&current, vec!["text", "image"]), (&draft, vec!["text"])] {
            let response = serde_json::json!({
                "data": [{
                    "id": "fixture-model",
                    "input_modalities": inputs,
                    "output_modalities": ["text"],
                    "supported_reasoning_levels": [{"effort": "high"}]
                }]
            });
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(response))
                .expect(1)
                .mount(server)
                .await;
        }
        let store = GatewayStore::default();
        let mut relay = RelayProfile {
            id: "model-sync-checked".into(),
            name: "Test".into(),
            base_url: current.uri(),
            relay_mode: RelayMode::PureApi,
            no_auth: true,
            ..Default::default()
        };
        crate::relay_config::normalize_relay_profile_for_storage(&mut relay).unwrap();
        store.update(|gateway| {
            gateway.providers.push(GatewayProvider::new(relay.clone(), "manual"));
            Ok(())
        }).unwrap();
        check_provider(&store, &relay.id).await.unwrap();
        let saved = store.load().unwrap();
        let selected = saved.provider(&relay.id).unwrap();
        assert_eq!(selected.upstream_meta.modalities["fixture-model"].input, ["text", "image"]);
        assert_eq!(selected.upstream_reasoning.as_ref().unwrap()["fixture-model"].levels, ["high"]);

        relay.base_url = draft.uri();
        relay.upstream_base_url = draft.uri();
        let (models, _) = fetch_relay_profile_model_ids(&relay).await.unwrap();
        assert_eq!(models, ["fixture-model"]);
        assert_eq!(store.load().unwrap().provider(&relay.id), Some(selected));
    }

    #[test]
    fn model_edit_checks_the_default_and_keeps_discovered_protocols_for_the_final_list() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut gateway = GatewaySettings::default();
        let id = "model-edit-default";
        gateway.providers.push(provider_with(RelayProfile {
            id: id.into(),
            config_contents: "model = \"base\"\n".into(),
            model_list: "base".into(),
            ..RelayProfile::default()
        }));
        store.save(&gateway).unwrap();
        store_previewed_protocols(&store, store.load().unwrap().provider(id).unwrap(), BTreeMap::from([
            ("upstream".into(), RelayProtocol::ChatCompletions),
            ("skipped".into(), RelayProtocol::Gemini),
        ]));
        let mut edit = ModelEditContext {
            original_models: vec!["base".into()],
            original_default: String::new(),
            remove: vec![],
            add: vec!["upstream".into()],
        };
        let models = ["base".into(), "upstream".into(), "manual".into()];
        assert!(save_provider_model_edit(&store, id, &models, Some("manual"), Some(&edit)).is_err());
        edit.original_default = "base".into();
        save_provider_model_edit(&store, id, &models, Some("manual"), Some(&edit)).unwrap();
        let saved = store.load().unwrap();
        let relay = &saved.provider(id).unwrap().relay;
        assert_eq!(crate::relay_config::relay_profile_model(relay), "manual");
        assert_eq!(relay.model_protocols, BTreeMap::from([("upstream".into(), RelayProtocol::ChatCompletions)]));
    }

    #[test]
    fn syncing_upstream_models_removes_gone_and_appends_new() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut gateway = GatewaySettings::default();
        let mut provider = provider_with(RelayProfile {
            id: "p".into(),
            // 默认模型存在配置快照里（`model` 字段不落盘）。
            config_contents: "model = \"b\"\n".into(),
            model_list: "a\nb\nold\nlong".into(),
            model_metadata: r#"{"old":{"default_reasoning_level":"high"},"a":{"default_reasoning_level":"low"}}"#.into(),
            ..RelayProfile::default()
        });
        provider.upstream_new = vec!["c".into()];
        provider.upstream_gone = vec!["old".into()];
        provider.model_prices.insert("old".into(), price(1.0));
        provider.model_prices.insert("A".into(), price(2.0));
        provider.model_windows.insert("old[1M]".into(), 1_000_000);
        provider.model_windows.insert("long".into(), 1_000_000);
        gateway.providers.push(provider);
        store.save(&gateway).unwrap();

        let (saved, diff) = sync_upstream_models(
            &store,
            "p",
            &[
                "A".into(),
                "b".into(),
                "long".into(),
                "codex-auto-review".into(),
                "B".into(),
            ],
        )
        .unwrap();
        assert_eq!(diff.added, vec!["codex-auto-review"]);
        assert_eq!(diff.removed, vec!["old"]);
        let provider = saved.provider("p").unwrap();
        // 上游已没有的 old 删掉，其余保持原顺序（默认模型在前），新增的追加在后面。
        assert_eq!(provider.relay.model_list, "b\na\nlong\ncodex-auto-review");
        assert_eq!(
            crate::relay_config::relay_profile_model(&provider.relay),
            "b"
        );
        assert!(provider.upstream_new.is_empty() && provider.upstream_gone.is_empty());
        // 被删模型的价格、窗口、模型资料一并清掉，留下的不动。
        assert_eq!(provider.model_prices.keys().collect::<Vec<_>>(), vec!["A"]);
        assert_eq!(
            provider.model_windows.keys().collect::<Vec<_>>(),
            vec!["long"]
        );
        assert!(
            !provider.relay.model_metadata.contains("old"),
            "{}",
            provider.relay.model_metadata
        );
        assert!(
            provider.relay.model_metadata.contains("\"a\""),
            "{}",
            provider.relay.model_metadata
        );
    }

    #[test]
    fn syncing_upstream_models_falls_back_when_the_default_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(provider_with(RelayProfile {
            id: "p".into(),
            config_contents: "model = \"retired\"\n".into(),
            model_list: "retired\nkeep".into(),
            ..RelayProfile::default()
        }));
        store.save(&gateway).unwrap();

        let (saved, _) =
            sync_upstream_models(&store, "p", &["fresh".into(), "keep".into()]).unwrap();
        let relay = &saved.provider("p").unwrap().relay;
        assert_eq!(relay.model_list, "keep\nfresh");
        assert_eq!(crate::relay_config::relay_profile_model(relay), "keep");
        // 重新读盘后旧默认模型不能被快照改回来、也不能并回列表。
        let loaded = store.load().unwrap();
        assert_eq!(
            crate::gateway::route::relay_models(&loaded.provider("p").unwrap().relay),
            vec!["keep", "fresh"]
        );
    }

    #[test]
    fn syncing_with_an_empty_upstream_keeps_the_list() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(provider_with(RelayProfile {
            id: "p".into(),
            model: "a".into(),
            model_list: "a\nb".into(),
            ..RelayProfile::default()
        }));
        store.save(&gateway).unwrap();

        assert!(sync_upstream_models(&store, "p", &[" ".into()]).is_err());
        assert_eq!(
            store
                .load()
                .unwrap()
                .provider("p")
                .unwrap()
                .relay
                .model_list,
            "a\nb"
        );
    }

    #[test]
    fn saving_models_rewrites_the_default_in_the_config_snapshot() {
        use crate::gateway::apply::{ProviderInput, create_provider};
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let input = ProviderInput {
            name: "Snapshot".into(),
            base_url: "https://snapshot.test/v1".into(),
            protocol: crate::settings::RelayProtocol::ChatCompletions,
            keys: vec!["sk-snapshot".into()],
            model: "old-model".into(),
            model_list: "old-model\nkeep-model".into(),
            ..ProviderInput::default()
        };
        let (_, id) = create_provider(&store, &input, "", None).unwrap();
        let created = store.load().unwrap();
        assert!(
            created
                .provider(&id)
                .unwrap()
                .relay
                .config_contents
                .contains("old-model"),
            "create_provider 建出来的供应商带 config 快照"
        );

        // 换默认模型并删掉旧默认：重新读盘后旧模型不能被改回来、也不能并回列表。
        set_provider_models(
            &store,
            &id,
            &["keep-model".into(), "new-model".into()],
            Some("new-model"),
        )
        .unwrap();
        let loaded = store.load().unwrap();
        let relay = &loaded.provider(&id).unwrap().relay;
        assert_eq!(relay.model, "new-model");
        assert_eq!(crate::relay_config::relay_profile_model(relay), "new-model");
        assert_eq!(
            crate::gateway::route::relay_models(relay),
            vec!["new-model", "keep-model"]
        );
        assert!(
            !relay.model_list.contains("old-model"),
            "{}",
            relay.model_list
        );

        // 没指定默认模型、原默认被删：换成列表第一个，同样落到快照里。
        set_provider_models(&store, &id, &["keep-model".into()], None).unwrap();
        let loaded = store.load().unwrap();
        let relay = &loaded.provider(&id).unwrap().relay;
        assert_eq!(relay.model, "keep-model");
        assert_eq!(relay.model_list, "keep-model");
        assert!(!relay.config_contents.contains("new-model"));
    }
}
