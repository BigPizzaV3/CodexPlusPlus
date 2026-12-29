use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

use crate::user_scripts::package::{PackageTransaction, entry_exists};
use crate::user_scripts::UserScriptManager;

pub const DEFAULT_MARKET_INDEX_URL: &str =
    "https://raw.githubusercontent.com/BigPizzaV3/CodexPlusPlusScriptMarket/main/index.json";

/// 官方拓展的仓库所有者。精选清单里标了 `official` 的条目，仓库也必须属于这里列出的账号或组织，
/// 才显示「官方」：清单写错或被误改时，别人的仓库也拿不到官方徽章。
pub const OFFICIAL_OWNERS: &[&str] = &["BigPizzaV3"];

const MARKET_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const MARKET_TOTAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const MARKET_INDEX_MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScriptMarketManifest {
    pub version: u64,
    pub updated_at: Option<String>,
    pub scripts: Vec<MarketScript>,
    /// 精选拓展包（清单里 `kind: "package"` 的条目），锁定到审核过的提交。
    pub packages: Vec<MarketPackage>,
    /// 下架名单：`owner/repo`。社区栏不显示，已装的提示停用。
    pub blocked: Vec<String>,
}

/// 精选清单里的一个拓展包。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketPackage {
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    pub author: String,
    pub tags: Vec<String>,
    pub homepage: String,
    pub icon: String,
    pub preview: String,
    pub screenshots: Vec<String>,
    pub updated_at: String,
    /// `owner/repo`。
    pub repo: String,
    /// 审核过的版本 tag（展示用），安装以 `sha` 为准。
    pub tag: Option<String>,
    /// 审核过的提交，安装只认它。
    pub sha: String,
    /// 清单声明为官方；还要仓库属于 [`OFFICIAL_OWNERS`] 才算官方。
    pub official_claimed: bool,
}

impl MarketPackage {
    pub fn owner(&self) -> &str {
        self.repo.split('/').next().unwrap_or("")
    }

    pub fn is_official(&self) -> bool {
        self.official_claimed && OFFICIAL_OWNERS.iter().any(|owner| owner.eq_ignore_ascii_case(self.owner()))
    }

    pub fn channel(&self) -> &'static str {
        if self.is_official() {
            crate::extension_discovery::CHANNEL_OFFICIAL
        } else {
            crate::extension_discovery::CHANNEL_CURATED
        }
    }

    pub fn pinned(&self) -> crate::extension_discovery::PinnedPackage {
        crate::extension_discovery::PinnedPackage {
            repo: self.repo.clone(),
            id: self.id.clone(),
            tag: self.tag.clone(),
            sha: self.sha.clone(),
            channel: self.channel().to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketScript {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub homepage: String,
    pub script_url: String,
    /// 清单里的可选字段，详情页展示用；老条目没有则为空。
    #[serde(default)]
    pub requirements: Vec<String>,
    #[serde(default)]
    pub limitations: Vec<String>,
    /// 可选图标 URL。清单目前还没提供，留好通路：有就用，没有回退默认字形。
    #[serde(default)]
    pub icon: String,
    /// 该脚本最近一次更新的时间（ISO 8601，可只写日期），由市场清单逐条提供（#2781）。
    /// 老清单没有则为空，前端不显示、按更新时间排序时排到末尾。
    #[serde(default)]
    pub updated_at: String,
}

pub fn parse_market_manifest(raw: Value) -> anyhow::Result<ScriptMarketManifest> {
    let version = raw.get("version").and_then(Value::as_u64).unwrap_or(1);
    let updated_at = raw
        .get("updated_at")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let entries = raw.get("scripts").and_then(Value::as_array).cloned().unwrap_or_default();
    let is_package = |entry: &Value| entry.get("kind").and_then(Value::as_str) == Some("package");
    let scripts = entries.iter().filter(|entry| !is_package(entry)).cloned().filter_map(parse_market_script).collect();
    // 拓展包既可以混在 scripts 里（kind: "package"），也可以单独放在 packages 里。
    let packages = entries
        .iter()
        .filter(|entry| is_package(entry))
        .chain(raw.get("packages").and_then(Value::as_array).into_iter().flatten())
        .filter_map(parse_market_package)
        .collect();
    let blocked = string_list(&raw, "blocked")
        .into_iter()
        .filter(|repo| repo.split('/').count() == 2)
        .collect();

    Ok(ScriptMarketManifest {
        version,
        updated_at,
        scripts,
        packages,
        blocked,
    })
}

/// 脚本市场固定访问 GitHub raw，必须走系统代理 / 环境变量代理，
/// 否则需要代理的网络里会一直连不上（#1329 / #1339）。
fn market_http_client(url: &str) -> anyhow::Result<reqwest::Client> {
    crate::http_client::proxied_client_for_url_with_timeouts(
        "CodexPlusPlus/script-market",
        url,
        MARKET_CONNECT_TIMEOUT,
        MARKET_TOTAL_TIMEOUT,
    )
    .context("无法建立脚本市场连接")
}

pub async fn fetch_market_manifest(url: &str) -> anyhow::Result<ScriptMarketManifest> {
    let mut response = market_http_client(url)?
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to request script market index {url}"))?
        .error_for_status()
        .with_context(|| format!("script market index returned an error status {url}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > MARKET_INDEX_MAX_BYTES as u64)
    {
        anyhow::bail!("script market index exceeds {MARKET_INDEX_MAX_BYTES} bytes");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.context("failed to read script market index")? {
        if bytes.len().saturating_add(chunk.len()) > MARKET_INDEX_MAX_BYTES {
            anyhow::bail!("script market index exceeds {MARKET_INDEX_MAX_BYTES} bytes");
        }
        bytes.extend_from_slice(&chunk);
    }
    let raw = serde_json::from_slice(&bytes).context("failed to decode script market index JSON")?;
    parse_market_manifest(raw)
}

/// 单文件脚本的大小上限。脚本整份拼进注入包交给页面执行，正常的脚本远小于这个数；
/// 不设上限的话，清单里一个指错的地址就能让管理器把任意大的东西读进内存、写进拓展目录。
pub const MARKET_SCRIPT_MAX_BYTES: usize = 2 * 1024 * 1024;

pub async fn download_script(url: &str) -> anyhow::Result<Vec<u8>> {
    let mut response = market_http_client(url)?
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to request script {url}"))?
        .error_for_status()
        .with_context(|| format!("script download returned an error status {url}"))?;
    let too_large = || anyhow::anyhow!("脚本超过 {} MiB 的大小上限，没有安装：{url}", MARKET_SCRIPT_MAX_BYTES / 1024 / 1024);
    if response.content_length().is_some_and(|length| length > MARKET_SCRIPT_MAX_BYTES as u64) {
        return Err(too_large());
    }
    // 边读边数：服务器不报长度（分块传输）或报小了，也不会读过上限。
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.context("failed to read script download body")? {
        if body.len() + chunk.len() > MARKET_SCRIPT_MAX_BYTES {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Serialize, Deserialize)]
struct PendingInstall {
    id: String,
    nonce: String,
    previous_digest: Option<String>,
    config_digest: String,
}

pub(crate) fn pending_install_path(manager: &UserScriptManager) -> PathBuf {
    let mut path = manager.config_path().as_os_str().to_owned();
    path.push(".market-pending");
    path.into()
}

fn script_digest(path: &Path) -> anyhow::Result<Option<String>> {
    if !entry_exists(path)? {
        return Ok(None);
    }
    anyhow::ensure!(fs::symlink_metadata(path)?.is_file(), "脚本路径不是普通文件：{}", path.display());
    let mut hash = Sha256::new();
    std::io::copy(&mut fs::File::open(path)?, &mut hash)?;
    Ok(Some(format!("{:x}", hash.finalize())))
}

/// 持有脚本写锁。只有记录已提交、候选与记录吻合且原件未被另行修改时，才完成中断的最后一次重命名。
pub(crate) fn recover_pending_install(manager: &UserScriptManager) -> anyhow::Result<()> {
    let receipt = pending_install_path(manager);
    let bytes = match fs::read(&receipt) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("无法读取未完成的脚本安装记录"),
    };
    let pending: PendingInstall = serde_json::from_slice(&bytes).context("未完成的脚本安装记录损坏")?;
    let nonce = uuid::Uuid::parse_str(&pending.nonce)?;
    let candidate = manager.user_dir().join(format!(".codexpp-market-{nonce}"));
    if entry_exists(&candidate)? {
        let committed = manager.config_path().try_exists()?
            && format!("{:x}", Sha256::digest(fs::read(manager.config_path())?)) == pending.config_digest;
        if committed {
            let config = manager.load_config_for_update()?;
            let name = config.market_filename(&pending.id)?;
            let record = config.market.get(&format!("user:{name}")).context("缺少已提交的脚本安装记录")?;
            let target = manager.user_dir().join(&name);
            anyhow::ensure!(
                record.id == pending.id && script_digest(&candidate)? == record.content_digest
                    && script_digest(&target)? == pending.previous_digest,
                "脚本 {name} 在安装中断后有改动，已保留原件和候选文件"
            );
            fs::rename(&candidate, target).context("恢复未完成的脚本安装失败")?;
        } else {
            fs::remove_file(candidate)?;
        }
    }
    fs::remove_file(receipt)?;
    Ok(())
}

pub fn install_market_script_content(
    manager: &UserScriptManager,
    script: &MarketScript,
    content: &[u8],
) -> anyhow::Result<()> {
    let _guard = manager.lock_for_update()?;
    let mut config = manager.load_config_for_update()?;
    let name = config.market_filename(&script.id)?;
    let path = manager.user_dir().join(&name);
    fs::create_dir_all(manager.user_dir())?;
    let previous_digest = script_digest(&path)?;
    let key = format!("user:{name}");
    if !config.market.contains_key(&key) {
        anyhow::ensure!(
            previous_digest.is_none() || !config.scripts.contains_key(&key),
            "脚本 {name} 已有独立开关但缺少市场归属，已保留原文件和开关"
        );
        config.scripts.insert(key, true);
    }
    if previous_digest.is_some() {
        let backups = manager.user_dir().parent().context("缺少拓展配置目录")?.join(crate::extension_discovery::BACKUP_DIR);
        fs::create_dir_all(&backups)?;
        let backup = backups.join(format!("{}-{name}", uuid::Uuid::new_v4()));
        let mut output = fs::File::create_new(backup)?;
        std::io::copy(&mut fs::File::open(&path)?, &mut output).context("备份本地脚本失败，已取消替换")?;
        output.sync_all()?;
    }
    config.record_market_script(&name, script, content);
    let pending = PendingInstall {
        id: script.id.clone(),
        nonce: uuid::Uuid::new_v4().to_string(),
        previous_digest,
        config_digest: format!("{:x}", Sha256::digest(serde_json::to_vec_pretty(&config)?)),
    };
    let receipt = pending_install_path(manager);
    let candidate = manager.user_dir().join(format!(".codexpp-market-{}", pending.nonce));
    let result = PackageTransaction::run(|transaction| {
        transaction.write_json(&receipt, &pending)?;
        crate::settings::atomic_write_secret(&candidate, content)?;
        transaction.write_json(manager.config_path(), &config)?;
        anyhow::ensure!(script_digest(&path)? == pending.previous_digest, "本地脚本在安装期间有改动，请重新安装");
        fs::rename(&candidate, &path).with_context(|| format!("替换脚本 {} 失败", path.display()))
    });
    if let Err(error) = result {
        let _ = fs::remove_file(candidate);
        return Err(error);
    }
    let _ = fs::remove_file(receipt);
    crate::extension_backend::invalidate_scan_cache();
    crate::extension_backend::stop_disabled(manager, &config);
    Ok(())
}

pub async fn install_market_script(
    manager: &UserScriptManager,
    script: &MarketScript,
) -> anyhow::Result<()> {
    let content = download_script(&script.script_url).await?;
    install_market_script_content(manager, script, &content)
}

/// 拉清单并合并本地状态。两个 `BridgeRuntimeService` 实现共用，避免各写一遍。
pub async fn list_market_scripts(manager: &UserScriptManager) -> anyhow::Result<Value> {
    let manifest = cached_market_manifest(true).await?;
    Ok(market_scripts_payload(
        manager,
        &manifest,
        "ok",
        "脚本市场已刷新。",
    ))
}

/// 按 id 安装，返回合并后的市场清单 + 本地脚本清单。
///
/// 带上本地清单是为了让前端装完即可刷新「已安装」分组，省一次往返。
pub async fn install_market_script_by_id(
    manager: &UserScriptManager,
    id: &str,
) -> anyhow::Result<Value> {
    let manifest = fetch_market_manifest(DEFAULT_MARKET_INDEX_URL).await?;
    let Some(script) = manifest.scripts.iter().find(|script| script.id == id) else {
        anyhow::bail!("市场清单中未找到该脚本");
    };
    install_market_script(manager, script).await?;
    let mut result = market_scripts_payload(manager, &manifest, "ok", "脚本已安装。");
    result["user_scripts"] = manager.inventory()?;
    Ok(result)
}

/// 精选 / 官方拓展包的安装记录与暂存目录：和 `market_packages_payload` 判断「已安装」用的是同一处。
fn package_store(manager: &UserScriptManager) -> crate::extension_discovery::CommunityStore {
    let config_dir = manager.user_dir().parent().map(std::path::Path::to_path_buf).unwrap_or_default();
    crate::extension_discovery::CommunityStore::new(config_dir)
}

/// Codex 页内安装精选拓展包的第一步：按清单锁定的提交下载、校验并暂存，返回确认框要显示的权限。
///
/// 只收 id，仓库与提交从清单里查，不信任页面传来的 sha（与管理器的 `preparePackage` 一致）。
pub async fn prepare_market_package(manager: &UserScriptManager, id: &str) -> anyhow::Result<Value> {
    let manifest = cached_market_manifest(false).await?;
    let package = manifest
        .packages
        .iter()
        .find(|package| package.id == id)
        .with_context(|| format!("精选清单里没有拓展包 {id}"))?;
    let endpoints = crate::extension_discovery::Endpoints::github();
    package_store(manager).prepare_pinned(&endpoints, manager, &package.pinned()).await
}

/// 用户在确认框里点了安装：把暂存的包换进拓展目录，同步钩子，带回合并后的市场清单与本地脚本清单。
pub async fn install_market_package(
    manager: &UserScriptManager,
    token: &str,
    enable: bool,
    replace: bool,
) -> anyhow::Result<Value> {
    let mut installed = package_store(manager).install(manager, token, enable, replace)?;
    if installed["hooks"] == true {
        let hooks = crate::extension_hooks::sync_default(manager);
        installed["hooksError"] = hooks.get("error").cloned().unwrap_or(Value::Null);
        installed["hooksAdded"] = Value::Bool(hooks["added"].as_array().is_some_and(|added| !added.is_empty()));
    }
    let manifest = cached_market_manifest(false).await?;
    let mut result = market_scripts_payload(manager, &manifest, "ok", "拓展已安装。");
    result["installed"] = installed;
    result["user_scripts"] = manager.inventory()?;
    Ok(result)
}

/// 用户取消安装：清掉暂存。
pub fn discard_market_package(manager: &UserScriptManager, token: &str) -> Value {
    package_store(manager).discard(token);
    serde_json::json!({ "status": "ok" })
}

/// 桥接路由 `/script-market/package/*` 的分发，两个 `BridgeRuntimeService` 实现共用。
pub async fn market_package_request(manager: &UserScriptManager, action: &str, payload: &Value) -> anyhow::Result<Value> {
    let text = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .with_context(|| format!("缺少参数 {key}"))
    };
    let flag = |key: &str| payload.get(key).and_then(Value::as_bool).unwrap_or(false);
    match action {
        "prepare" => prepare_market_package(manager, text("id")?).await,
        "install" => install_market_package(manager, text("token")?, flag("enable"), flag("replace")).await,
        "discard" => Ok(discard_market_package(manager, text("token")?)),
        other => anyhow::bail!("未知操作 {other}"),
    }
}

/// 把市场清单与本地已安装状态合成给前端的 payload。
///
/// 已安装状态来自 `UserScriptManager` 的清单（`installed` / `version` 字段），
/// 这样前端不必自己比对，也能顺带算出「有更新」。
pub fn market_scripts_payload(
    manager: &UserScriptManager,
    manifest: &ScriptMarketManifest,
    status: &str,
    message: &str,
) -> Value {
    let installed = manager
        .inventory()
        .ok()
        .map(|inventory| installed_market_versions(&inventory))
        .unwrap_or_default();
    let scripts = manifest
        .scripts
        .iter()
        .map(|script| {
            let local_version = installed.get(script.id.as_str());
            serde_json::json!({
                "id": script.id,
                "name": script.name,
                "description": script.description,
                "version": script.version,
                "author": script.author,
                "tags": script.tags,
                "homepage": script.homepage,
                "requirements": script.requirements,
                "limitations": script.limitations,
                "icon": script.icon,
                "updatedAt": script.updated_at,
                "installed": local_version.is_some(),
                "installedVersion": local_version.cloned().unwrap_or_default(),
                "updateAvailable": local_version
                    .map(|version| version.as_str() != script.version)
                    .unwrap_or(false),
            })
        })
        .collect::<Vec<_>>();
    let (packages, blocked_installed) = market_packages_payload(manager, manifest);
    serde_json::json!({
        "status": status,
        "message": message,
        "indexUrl": DEFAULT_MARKET_INDEX_URL,
        "updatedAt": manifest.updated_at.clone().unwrap_or_default(),
        "scripts": scripts,
        "packages": packages,
        "blocked": manifest.blocked,
        "blockedInstalled": blocked_installed,
    })
}

/// 从用户脚本地盘清单里取出 `market_id -> version`，用于判断已安装与有更新。
fn installed_market_versions(
    inventory: &Value,
) -> std::collections::BTreeMap<String, String> {
    inventory
        .get("scripts")
        .and_then(Value::as_array)
        .map(|scripts| {
            scripts
                .iter()
                .filter_map(|script| {
                    let id = script.get("market_id").and_then(Value::as_str)?.trim();
                    if id.is_empty() || script.get("installed") != Some(&Value::Bool(true)) {
                        return None;
                    }
                    let version = script
                        .get("version")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    Some((id.to_string(), version.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_market_package(raw: &Value) -> Option<MarketPackage> {
    let id = required_string(raw, "id")?;
    crate::user_scripts::validate_extension_id(&id).ok()?;
    let repo = required_string(raw, "repo")?;
    let sha = required_string(raw, "sha")?;
    let valid_repo = repo.split('/').count() == 2 && repo.split('/').all(|part| !part.is_empty());
    let valid_sha = sha.len() == 40 && sha.chars().all(|ch| ch.is_ascii_hexdigit());
    if !valid_repo || !valid_sha {
        return None;
    }
    Some(MarketPackage {
        name: required_string(raw, "name").unwrap_or_else(|| id.clone()),
        id,
        description: optional_string(raw, "description"),
        version: optional_string(raw, "version"),
        author: optional_string(raw, "author"),
        tags: string_list(raw, "tags"),
        homepage: optional_string(raw, "homepage"),
        icon: optional_string(raw, "icon"),
        preview: optional_string(raw, "preview"),
        screenshots: string_list(raw, "screenshots"),
        updated_at: market_script_updated_at(raw),
        repo,
        tag: Some(optional_string(raw, "tag")).filter(|tag| !tag.is_empty()),
        sha: sha.to_lowercase(),
        official_claimed: raw.get("official").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// 最近一次成功拉到的清单。精选栏、社区栏的下架过滤都用它；10 分钟内不重复拉，拉失败时退回它。
static MANIFEST_CACHE: std::sync::Mutex<Option<(std::time::Instant, ScriptMarketManifest)>> = std::sync::Mutex::new(None);
const MANIFEST_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// 维护者刚写进市场仓库的清单。raw.githubusercontent 有几分钟 CDN 缓存，这段时间内以它为准，
/// 免得刚收录的拓展在刷新后又消失。
static PUBLISHED_MANIFEST: std::sync::Mutex<Option<(std::time::Instant, ScriptMarketManifest)>> = std::sync::Mutex::new(None);
const PUBLISHED_MANIFEST_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// 记下刚写进市场仓库的清单（精选收录 / 更新后调用）。
pub fn remember_published_manifest(manifest: ScriptMarketManifest) {
    *MANIFEST_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((std::time::Instant::now(), manifest.clone()));
    *PUBLISHED_MANIFEST.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((std::time::Instant::now(), manifest));
}

/// 带缓存地取清单。`force` 时跳过缓存；拉取失败且有旧清单时返回旧清单。
pub async fn cached_market_manifest(force: bool) -> anyhow::Result<ScriptMarketManifest> {
    if let Some((at, manifest)) = PUBLISHED_MANIFEST.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref() {
        if at.elapsed() < PUBLISHED_MANIFEST_TTL {
            return Ok(manifest.clone());
        }
    }
    if !force {
        if let Some((at, manifest)) = MANIFEST_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref() {
            if at.elapsed() < MANIFEST_CACHE_TTL {
                return Ok(manifest.clone());
            }
        }
    }
    match fetch_market_manifest(DEFAULT_MARKET_INDEX_URL).await {
        Ok(manifest) => {
            *MANIFEST_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((std::time::Instant::now(), manifest.clone()));
            Ok(manifest)
        }
        Err(error) => match MANIFEST_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref() {
            Some((_, manifest)) => Ok(manifest.clone()),
            None => Err(error),
        },
    }
}

/// 精选清单给社区栏的约束。
pub fn curated_filter(manifest: &ScriptMarketManifest) -> crate::extension_discovery::CuratedFilter {
    crate::extension_discovery::CuratedFilter {
        blocked: manifest.blocked.clone(),
        curated_repos: manifest.packages.iter().map(|package| package.repo.clone()).collect(),
        curated_ids: manifest
            .packages
            .iter()
            .map(|package| (package.id.clone(), (package.repo.clone(), package.is_official())))
            .collect(),
        official_owners: OFFICIAL_OWNERS.iter().map(|owner| owner.to_string()).collect(),
    }
}

/// 精选拓展包与下架提示给前端的部分。已安装状态来自社区安装记录（同仓库才算）。
pub fn market_packages_payload(manager: &UserScriptManager, manifest: &ScriptMarketManifest) -> (Vec<Value>, Vec<Value>) {
    let config_dir = manager.user_dir().parent().map(std::path::Path::to_path_buf).unwrap_or_default();
    let store = crate::extension_discovery::CommunityStore::new(config_dir);
    let installed = crate::extension_discovery::installed_records(&store, manager);
    let mut packages = manifest
        .packages
        .iter()
        .map(|package| {
            let current = crate::extension_discovery::matching_install(manager, &package.id, &package.repo, installed.get(&package.id));
            let record = current.as_ref().and_then(|(_, record)| *record);
            serde_json::json!({
                "kind": "package",
                "id": package.id,
                "name": package.name,
                "description": package.description,
                "version": package.version,
                "author": package.author,
                "tags": package.tags,
                "homepage": package.homepage,
                "icon": package.icon,
                "preview": package.preview,
                "screenshots": package.screenshots,
                "updatedAt": package.updated_at,
                "repo": package.repo,
                "tag": package.tag,
                "sha": package.sha,
                "official": package.is_official(),
                "channel": package.channel(),
                "installed": current.is_some(),
                "localSource": current.is_some() && record.is_none(),
                "installedVersion": current.map(|(version, _)| version).unwrap_or_default(),
                "installedSha": record.map(|record| record.sha.clone()).unwrap_or_default(),
                "updateAvailable": record.is_some_and(|record| !record.sha.eq_ignore_ascii_case(&package.sha)),
            })
        })
        .collect::<Vec<_>>();
    // 官方排在精选前面。
    packages.sort_by_key(|package| package["official"] != true);
    let blocked_installed = installed
        .iter()
        .filter(|(_, record)| manifest.blocked.iter().any(|repo| repo.eq_ignore_ascii_case(&record.repo)))
        .map(|(id, record)| serde_json::json!({ "id": id, "repo": record.repo }))
        .collect();
    (packages, blocked_installed)
}

fn parse_market_script(raw: Value) -> Option<MarketScript> {
    let id = required_string(&raw, "id")?;
    let name = required_string(&raw, "name")?;
    let version = required_string(&raw, "version")?;
    let script_url = required_string(&raw, "script_url")?;
    Some(MarketScript {
        id,
        name,
        description: optional_string(&raw, "description"),
        version,
        author: optional_string(&raw, "author"),
        tags: raw
            .get("tags")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        homepage: optional_string(&raw, "homepage"),
        script_url,
        requirements: string_list(&raw, "requirements"),
        limitations: string_list(&raw, "limitations"),
        icon: optional_string(&raw, "icon"),
        updated_at: market_script_updated_at(&raw),
    })
}

/// 逐条脚本的更新时间。清单手工维护，兼容 `updated_at` / `updatedAt` 两种写法；
/// 不在这里校验格式，前端解析失败时按「未标注」处理。
fn market_script_updated_at(raw: &Value) -> String {
    ["updated_at", "updatedAt"]
        .iter()
        .map(|key| optional_string(raw, key))
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

/// 取字符串数组字段，去掉空项。清单里 requirements/limitations 都是可选的。
fn string_list(raw: &Value, key: &str) -> Vec<String> {
    raw.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn required_string(raw: &Value, key: &str) -> Option<String> {
    raw.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn optional_string(raw: &Value, key: &str) -> String {
    raw.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string()
}
