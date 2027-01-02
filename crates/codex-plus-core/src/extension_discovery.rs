//! 社区拓展：GitHub 上打了 `codexpp-extension` topic 的拓展包仓库。
//!
//! 列表来自 GitHub 搜索，逐个读仓库默认分支的 `codexpp.json`，内存外再存一份磁盘缓存（10 分钟）。
//! 安装分两步：`prepare` 解析版本（release → tag → 默认分支）、按提交下载、解包校验，把实际要装的
//! 版本的权限交给界面确认；`install` 再把暂存的包换进用户拓展目录。安装来源记在
//! `extension_community.json`，不动 `user_scripts.json` 的结构。
//!
//! 设计见 `docs/plans/2026-10-30-extension-publish-discovery-design.md`。

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::user_scripts::package::{PackageTransaction, WriteStaging, entry_exists, lock_file};
use crate::user_scripts::{
    EXTENSION_API_VERSION, EXTENSION_MANIFEST_FILE, EXTENSION_README_MAX_BYTES, UserScriptManager, extension_package_key,
    validate_extension_id,
};

/// 让仓库出现在社区栏的 GitHub topic。
pub const TOPIC: &str = "codexpp-extension";
/// 列表缓存多久（秒）：短到新打 topic 的仓库几分钟内可见，长到不撞搜索 API 的限额。
pub const CACHE_TTL_SECS: u64 = 600;
/// 解包后的上限。
pub const PACKAGE_MAX_FILES: usize = 2000;
pub const PACKAGE_MAX_BYTES: u64 = 10 * 1024 * 1024;
const PACKAGE_MAX_ENTRIES: usize = 8192;
/// 下载的压缩包上限。
const DOWNLOAD_MAX_BYTES: usize = 20 * 1024 * 1024;
const SEARCH_PAGE: usize = 100;
/// GitHub 搜索最多给 1000 条。
const SEARCH_MAX_RESULTS: usize = 1000;
const MANIFEST_CONCURRENCY: usize = 8;
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(15);
/// 国内直连 api.github.com 单页可能要几十秒。
const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
const MANIFEST_MAX_BYTES: usize = 256 * 1024;
const API_JSON_MAX_BYTES: usize = 4 * 1024 * 1024;

const STATE_FILE: &str = "extension_community.json";
const CACHE_FILE: &str = "extension_discovery.json";
pub(crate) const BACKUP_DIR: &str = "extension_backups";
/// 暂存目录放在配置目录下，和用户拓展目录同盘，安装时可以直接改名。
const STAGING_DIR: &str = ".extension_staging";
const STAGING_META: &str = "prepare.json";

/// GitHub 的几个地址。测试指向本地夹具。
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub api: String,
    pub raw: String,
    pub codeload: String,
    /// 只发往 `api`，用于提高限额。
    pub token: Option<String>,
}

impl Endpoints {
    pub fn github() -> Self {
        Self {
            api: "https://api.github.com".into(),
            raw: "https://raw.githubusercontent.com".into(),
            codeload: "https://codeload.github.com".into(),
            token: std::env::var("GITHUB_TOKEN")
                .or_else(|_| std::env::var("GH_TOKEN"))
                .ok()
                .map(|token| token.trim().to_string())
                .filter(|token| !token.is_empty()),
        }
    }

    /// 换一个 API 令牌（维护者用本机 gh 的令牌，限额高），只发往 `api`。
    pub fn with_token(mut self, token: Option<String>) -> Self {
        if token.is_some() {
            self.token = token;
        }
        self
    }

    fn client(&self) -> anyhow::Result<reqwest::Client> {
        let agent = format!("Codex++/{}", crate::version::VERSION);
        if self.api.starts_with("https://") {
            crate::http_client::proxied_client_for_url_with_timeouts(
                &agent,
                &self.api,
                Duration::from_secs(10),
                Duration::from_secs(120),
            )
        } else {
            crate::http_client::finish_proxied_client(
                reqwest::Client::builder().user_agent(agent).timeout(Duration::from_secs(30)),
                Some(&self.api),
            )
        }
    }

    fn api_get(&self, client: &reqwest::Client, path: &str) -> reqwest::RequestBuilder {
        let request = client
            .get(format!("{}{path}", self.api))
            .header(reqwest::header::ACCEPT, "application/vnd.github+json");
        match &self.token {
            Some(token) => request.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}")),
            None => request,
        }
    }
}

// ---------------------------------------------------------------------------
// 列表
// ---------------------------------------------------------------------------

/// 搜索结果里的一个仓库。
#[derive(Debug, Clone, PartialEq)]
pub struct SearchRepo {
    pub repo: String,
    pub url: String,
    pub owner: String,
    pub owner_avatar: String,
    pub description: String,
    pub stars: u64,
    pub license: String,
    pub default_branch: String,
    pub pushed_at: String,
}

/// 社区栏的一个拓展：仓库信息加默认分支上的清单。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommunityEntry {
    pub repo: String,
    pub url: String,
    pub owner: String,
    #[serde(default)]
    pub owner_avatar: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub stars: u64,
    #[serde(default)]
    pub license: String,
    pub default_branch: String,
    #[serde(default)]
    pub pushed_at: String,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub homepage: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub preview: String,
    #[serde(default)]
    pub screenshots: Vec<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    /// 整数表示拓展 API 版本，字符串表示 Codex++ 的 semver 范围，null 表示待下载时确认。
    pub engine: Value,
    /// 本机拓展 API 或 Codex++ 版本满足 `engines.codexpp`。
    pub compatible: bool,
    /// 列表清单声明的能力；实际安装版本的权限在 prepare 时重新读。
    pub permissions: Value,
}

/// 解析一页搜索结果：去掉归档和 fork 的仓库。返回仓库与总数。
pub fn parse_search_page(raw: &Value) -> anyhow::Result<(Vec<SearchRepo>, usize)> {
    let total = raw.get("total_count").and_then(Value::as_u64).unwrap_or(0) as usize;
    let items = raw.get("items").and_then(Value::as_array).context("搜索结果缺少 items")?;
    let repos = items
        .iter()
        .filter(|item| {
            !item.get("archived").and_then(Value::as_bool).unwrap_or(false)
                && !item.get("fork").and_then(Value::as_bool).unwrap_or(false)
        })
        .filter_map(|item| {
            let repo = item.get("full_name")?.as_str()?.to_string();
            if repo.split('/').count() != 2 {
                return None;
            }
            let text = |key: &str| item.get(key).and_then(Value::as_str).unwrap_or("").to_string();
            let owner = item.get("owner").cloned().unwrap_or(Value::Null);
            Some(SearchRepo {
                url: text("html_url"),
                owner: owner.get("login").and_then(Value::as_str).unwrap_or("").to_string(),
                owner_avatar: owner.get("avatar_url").and_then(Value::as_str).unwrap_or("").to_string(),
                description: text("description"),
                stars: item.get("stargazers_count").and_then(Value::as_u64).unwrap_or(0),
                // GitHub 认不出的许可证给 NOASSERTION，当作没有，回退到清单里的 license。
                license: item
                    .get("license")
                    .and_then(|license| license.get("spdx_id"))
                    .and_then(Value::as_str)
                    .filter(|id| *id != "NOASSERTION")
                    .unwrap_or("")
                    .to_string(),
                default_branch: item
                    .get("default_branch")
                    .and_then(Value::as_str)
                    .unwrap_or("main")
                    .to_string(),
                pushed_at: text("pushed_at"),
                repo,
            })
        })
        .collect();
    Ok((repos, total))
}

/// 清单声明了哪些能力，按安装确认框的展示顺序给出。
///
/// 清单里每一种「装上就会干活」的声明都要出现在这里：确认框、社区列表徽标、审核框、README 能力表读的都是这一份，
/// 漏掉一项，对应的包就会显示成「没有声明任何能力」。新增清单字段时在这里补一项，
/// `tests/all/extension_discovery.rs` 的 `permissions_cover_every_capability_a_manifest_can_declare` 守着。
pub fn manifest_permissions(manifest: &Value) -> Value {
    let strings = |value: Option<&Value>| -> Vec<String> {
        match value {
            Some(Value::String(text)) => vec![text.clone()],
            Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            _ => Vec::new(),
        }
    };
    // 对象数组里每一项的名字（`name`，没有就用 `id`）。
    let names = |value: Option<&Value>| -> Vec<String> {
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| {
                item.get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.trim().is_empty())
                    .or_else(|| item.get("id").and_then(Value::as_str))
                    .map(str::to_string)
            })
            .collect()
    };
    let count = |value: Option<&Value>| value.and_then(Value::as_array).map_or(0, Vec::len);
    let mut hooks = Vec::new();
    if let Some(map) = manifest.get("hooks").and_then(Value::as_object) {
        for (event, items) in map {
            for item in items.as_array().into_iter().flatten() {
                let matcher = item.get("matcher").and_then(Value::as_str).unwrap_or("");
                hooks.push(json!({ "event": event, "matcher": matcher }));
            }
        }
    }
    let gateway = manifest.get("gateway");
    let backend = manifest.get("backend");
    let launch = manifest.get("launch");
    let pipeline = manifest.get("toolPipeline");
    // preload：字符串、字符串数组，或 `{ scripts }`。
    let preload = match manifest.get("preload") {
        Some(Value::Object(map)) => strings(map.get("scripts")),
        other => strings(other),
    };
    let manager = manifest.get("manager");
    let claude = &manifest["claudeDesktop"];
    let pipeline_steps = ["preExecute", "execute", "postExecute"]
        .iter()
        .map(|stage| count(pipeline.and_then(|pipeline| pipeline.get(*stage))))
        .sum::<usize>();
    let mcp_servers = manifest
        .get("mcpServers")
        .and_then(Value::as_object)
        .map(|servers| servers.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    json!({
        "backend": backend.and_then(|backend| backend.get("script")).and_then(Value::as_str),
        "backendHttp": backend.and_then(|backend| backend.get("http")).and_then(Value::as_bool).unwrap_or(false),
        "schedules": count(manifest.get("schedules")),
        "launchBefore": launch.and_then(|launch| launch.get("before")).and_then(Value::as_str),
        "launchAfter": launch.and_then(|launch| launch.get("after")).and_then(Value::as_str),
        "launchArgs": strings(launch.and_then(|launch| launch.get("args"))),
        "mcpServers": mcp_servers,
        "dsh": manifest.get("dsh").and_then(Value::as_str),
        "hooks": hooks,
        "toolPipeline": pipeline_steps,
        "gatewayRequest": count(gateway.and_then(|gateway| gateway.get("request"))),
        "gatewayResponse": count(gateway.and_then(|gateway| gateway.get("response"))),
        "gatewayError": count(gateway.and_then(|gateway| gateway.get("error"))),
        "gatewayReplaces": strings(gateway.and_then(|gateway| gateway.get("replaces"))),
        "providers": names(manifest.get("providers")),
        "tools": names(manifest.get("tools")),
        "skills": strings(manifest.get("skills")),
        "agents": names(manifest.get("agents")),
        "prompts": names(manifest.get("prompts")),
        "instructions": manifest.get("instructions").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty()),
        "replaces": strings(manifest.get("replaces")),
        "managerReplaces": strings(manager.and_then(|manager| manager.get("replaces"))),
        "managerData": strings(manager.and_then(|manager| manager.get("data"))),
        "routes": strings(manifest.get("permissions").and_then(|permissions| permissions.get("routes"))),
        "preload": preload,
        "renderer": strings(manifest.get("renderer")),
        "claudeRenderer": strings(claude.get("renderer")),
        "claudeStyles": strings(claude.get("styles")),
        "claudeMethods": strings(claude.get("methods")),
        "claudeButtons": names(claude.get("buttons")),
        "claudeTools": names(claude.get("tools")),
        "claudeEvents": claude["events"].as_object().map(|events| events.keys().collect::<Vec<_>>()).unwrap_or_default(),
    })
}

/// 同 [`manifest_permissions`]，再补上清单里没写、但装上后会从包目录里自动发现的东西：
/// 没声明 `skills` 时，`skills/<名字>/SKILL.md` 会被同步进 Codex 的技能目录（见 `extension_codex::parse`）。
pub fn package_permissions(manifest: &Value, package_dir: &Path) -> Value {
    let mut permissions = manifest_permissions(manifest);
    if manifest.get("skills").is_none() {
        let mut found = std::fs::read_dir(package_dir.join("skills"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                let path = entry.path();
                std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) && path.join("SKILL.md").is_file()
            })
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        found.sort();
        permissions["skills"] = json!(found);
    }
    permissions
}

/// 由搜索结果与默认分支上的清单组成一条社区拓展；清单不合格时报错（列表里不显示）。
pub fn community_entry(repo: &SearchRepo, raw_base: &str, manifest: &Value) -> anyhow::Result<CommunityEntry> {
    let map = manifest.as_object().with_context(|| format!("{EXTENSION_MANIFEST_FILE} 顶层必须是对象"))?;
    let text = |key: &str| map.get(key).and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
    let id = text("id");
    validate_extension_id(&id)?;
    let version = text("version");
    if version.is_empty() {
        bail!("清单缺少 version");
    }
    let engine = map
        .get("engines")
        .and_then(|engines| engines.get("codexpp"))
        .cloned()
        .unwrap_or_else(|| json!(EXTENSION_API_VERSION));
    let compatible = match &engine {
        Value::String(range) => crate::extension_semver::satisfies(
            crate::extension_semver::codexpp_version(),
            range,
        )
        .context("engines.codexpp 版本范围无效")?,
        value => {
            value.as_u64().context("engines.codexpp 必须是正整数或 semver 范围字符串")?
                <= EXTENSION_API_VERSION
        }
    };
    let icon = resolve_github_asset_url(&text("icon"), raw_base, &repo.repo, &repo.default_branch);
    let screenshots: Vec<String> = map
        .get("screenshots")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|item| resolve_github_asset_url(item.trim(), raw_base, &repo.repo, &repo.default_branch))
        .filter(|item| !item.is_empty())
        .take(6)
        .collect();
    let preview_raw = text("preview");
    let preview = resolve_github_asset_url(&preview_raw, raw_base, &repo.repo, &repo.default_branch);
    let preview = if !preview.is_empty() {
        preview
    } else {
        screenshots.first().cloned().unwrap_or_default()
    };
    let name = text("name");
    let description = text("description");
    let license = text("license");
    Ok(CommunityEntry {
        repo: repo.repo.clone(),
        url: repo.url.clone(),
        owner: repo.owner.clone(),
        owner_avatar: repo.owner_avatar.clone(),
        description: if description.is_empty() { repo.description.clone() } else { description },
        stars: repo.stars,
        license: if repo.license.is_empty() { license } else { repo.license.clone() },
        default_branch: repo.default_branch.clone(),
        pushed_at: repo.pushed_at.clone(),
        name: if name.is_empty() { id.clone() } else { name },
        version,
        author: text("author"),
        homepage: text("homepage"),
        icon,
        preview,
        screenshots,
        keywords: map
            .get("keywords")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        compatible,
        engine,
        permissions: manifest_permissions(manifest),
        id,
    })
}

/// 图标、封面与截图只认 GitHub 上的地址或仓库内相对路径：任意外链会让每个打开市场的人都去访问作者指定的主机。
pub fn resolve_github_asset_url(value: &str, raw_base: &str, repo: &str, branch: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if is_github_asset_url(trimmed) {
        return trimmed.to_string();
    }
    if !trimmed.contains("..") && !trimmed.starts_with('/') && !trimmed.contains(':') && !trimmed.contains('\\') {
        return format!("{raw_base}/{repo}/{branch}/{trimmed}");
    }
    String::new()
}

/// 基于清单声明的权限，给普通用户一份一眼能懂的自动安全体检分级。
/// 不替代权限确认与人工审核，但能让人直观区分「仅改外观」「只读本地」和「高权限」。
pub fn safety_profile(permissions: &Value) -> Value {
    let has_str = |key: &str| permissions.get(key).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
    let has_arr = |key: &str| permissions.get(key).and_then(Value::as_array).is_some_and(|items| !items.is_empty());
    let has_num = |key: &str| permissions.get(key).and_then(Value::as_u64).unwrap_or(0) > 0;
    let has_bool = |key: &str| permissions.get(key).and_then(Value::as_bool).unwrap_or(false);

    let elevated = has_str("backend")
        || has_str("dsh")
        || has_str("launchBefore")
        || has_str("launchAfter")
        || has_arr("mcpServers")
        || has_arr("hooks")
        || has_num("toolPipeline")
        || has_num("gatewayRequest")
        || has_num("gatewayResponse")
        || has_num("gatewayError")
        || has_arr("gatewayReplaces")
        || has_arr("providers");

    if elevated {
        return json!({
            "level": "elevated",
            "label": "高权限",
            "summary": "含后台进程、钩子、MCP 或模型请求改写能力，请确认信任作者后再安装"
        });
    }

    let standard = has_arr("tools")
        || has_arr("launchArgs")
        || has_bool("instructions")
        || has_arr("skills")
        || has_arr("agents")
        || has_arr("prompts")
        || has_arr("replaces")
        || has_arr("managerReplaces")
        || has_arr("preload");

    if standard {
        return json!({
            "level": "standard",
            "label": "工作流增强",
            "summary": "扩展 Codex 技能、指令、工具或页面早早期脚本，不启动常驻后台或改写网关流量"
        });
    }

    let readonly = has_arr("routes") || has_arr("managerData");
    if readonly {
        return json!({
            "level": "readonly",
            "label": "只读本地",
            "summary": "仅在界面运行并读取 Codex++ 白名单本地只读数据，不改写请求或启动后台进程"
        });
    }

    json!({
        "level": "appearance",
        "label": "仅改外观",
        "summary": "仅在界面运行脚本或样式，不启动后台、不接管模型请求、不调用本地接口"
    })
}

/// 识别明显的冒烟测试 / 占位仓库，供社区默认列表折叠隐藏（搜索仓库全名时仍可找到）。
pub fn is_low_quality_test_repo(entry: &CommunityEntry) -> bool {
    let repo_name = entry.repo.split('/').nth(1).unwrap_or("").to_lowercase();
    let id_lower = entry.id.to_lowercase();
    let desc_lower = entry.description.to_lowercase();
    if repo_name.contains("smoke-test")
        || id_lower.contains("smoke-test")
        || desc_lower.contains("实测包，可以删除")
        || desc_lower.contains("实测包,可以删除")
    {
        return true;
    }
    let only_digits_short = |text: &str| !text.is_empty() && text.len() <= 3 && text.chars().all(|ch| ch.is_ascii_digit());
    if entry.stars == 0
        && entry.description.trim().is_empty()
        && (only_digits_short(&repo_name) || only_digits_short(&entry.name))
    {
        return true;
    }
    false
}

fn is_github_asset_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    host == "github.com" || host == "raw.githubusercontent.com" || host.ends_with(".githubusercontent.com")
}

/// 搜索全部打了 topic 的仓库并读各自的清单。第二项是读不到的仓库（网络问题），下次再试。
pub async fn search(endpoints: &Endpoints) -> anyhow::Result<(Vec<CommunityEntry>, Vec<String>)> {
    let client = endpoints.client()?;
    let query = format!("topic:{TOPIC} archived:false fork:false");
    let mut repos = Vec::new();
    for page in 1..=SEARCH_MAX_RESULTS / SEARCH_PAGE {
        let response = endpoints
            .api_get(&client, "/search/repositories")
            .query(&[
                ("q", query.as_str()),
                ("sort", "stars"),
                ("order", "desc"),
                ("per_page", &SEARCH_PAGE.to_string()),
                ("page", &page.to_string()),
            ])
            .timeout(SEARCH_TIMEOUT)
            .send()
            .await
            .context("连不上 GitHub 搜索")?;
        let raw = github_json(response).await?;
        let (items, total) = parse_search_page(&raw)?;
        let count = raw.get("items").and_then(Value::as_array).map_or(0, Vec::len);
        repos.extend(items);
        if count < SEARCH_PAGE || page * SEARCH_PAGE >= total {
            break;
        }
    }
    let reads = futures_util::stream::iter(repos.into_iter().map(|repo| {
        let client = client.clone();
        async move {
            let result = listing_entry(&client, endpoints, &repo).await;
            (repo, result)
        }
    }))
    .buffered(MANIFEST_CONCURRENCY)
    .collect::<Vec<_>>()
    .await;
    let mut entries = Vec::new();
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for (repo, result) in reads {
        match result {
            Ok(Some(entry)) => {
                if seen.insert(entry.repo.clone()) {
                    entries.push(entry);
                }
            }
            Ok(None) => {}
            Err(error) => problems.push(format!("{}：{error:#}", repo.repo)),
        }
    }
    Ok((entries, problems))
}

/// 默认分支可能在开发下一版。只在它会挡住安装时查询所选版本，避免列表耗尽匿名 API 配额。
async fn listing_entry(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    repo: &SearchRepo,
) -> anyhow::Result<Option<CommunityEntry>> {
    let Some(manifest) = read_default_manifest(client, endpoints, repo).await? else { return Ok(None) };
    let Ok(mut entry) = community_entry(repo, &endpoints.raw, &manifest) else { return Ok(None) };
    if entry.compatible {
        return Ok(Some(entry));
    }
    if let Ok(version) = resolve_version(client, endpoints, &repo.repo, &entry.id, &repo.default_branch).await {
        if version.from_default_branch {
            return Ok(Some(entry));
        }
        let pinned = SearchRepo { default_branch: version.sha, ..repo.clone() };
        if let Ok(Some(manifest)) = read_default_manifest(client, endpoints, &pinned).await
            && let Ok(mut selected) = community_entry(&pinned, &endpoints.raw, &manifest)
            && selected.id == entry.id
        {
            selected.default_branch = repo.default_branch.clone();
            // 有附件时安装的是作者上传的 ZIP，标签源码不能替附件判定不兼容。
            if !selected.compatible && version.asset.is_some() {
                selected.engine = Value::Null;
                selected.compatible = true;
            }
            return Ok(Some(selected));
        }
    }
    // 版本暂时查不到时仍可点击安装，prepare 会按下载到的包严格校验。
    entry.engine = Value::Null;
    entry.compatible = true;
    Ok(Some(entry))
}

/// 默认分支上的 codexpp.json；仓库没有这个文件时为 None。
async fn read_default_manifest(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    repo: &SearchRepo,
) -> anyhow::Result<Option<Value>> {
    let url = format!("{}/{}/{}/{EXTENSION_MANIFEST_FILE}", endpoints.raw, repo.repo, repo.default_branch);
    let response = client.get(&url).timeout(MANIFEST_TIMEOUT).send().await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let response = response.error_for_status()?;
    let bytes = read_limited(response, MANIFEST_MAX_BYTES).await?;
    Ok(serde_json::from_slice(&bytes).ok())
}

async fn github_json(response: reqwest::Response) -> anyhow::Result<Value> {
    let status = response.status();
    if status.is_success() {
        let bytes = read_limited(response, API_JSON_MAX_BYTES).await?;
        return serde_json::from_slice(&bytes).context("GitHub 返回的不是 JSON");
    }
    let limited = response
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|value| value.to_str().ok())
        == Some("0");
    if limited || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        bail!("GitHub API 限流，请稍后再试；设置 GITHUB_TOKEN 环境变量可以提高限额");
    }
    let body = String::from_utf8_lossy(&read_limited(response, API_JSON_MAX_BYTES).await?).into_owned();
    let message = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| value.get("message").and_then(Value::as_str).map(str::to_string))
        .unwrap_or(body);
    bail!("GitHub 返回 HTTP {}：{}", status.as_u16(), message.chars().take(200).collect::<String>())
}

async fn read_limited(mut response: reqwest::Response, limit: usize) -> anyhow::Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        bail!("文件超过 {} KiB", limit / 1024);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            bail!("文件超过 {} KiB", limit / 1024);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// 详情页按需读公开仓库的 README。仅接受仓库名和可选的精选提交，不代用户携带令牌。
pub async fn repository_readme(endpoints: &Endpoints, repo: &str, sha: Option<&str>) -> anyhow::Result<Value> {
    validate_repo(repo)?;
    let mut request = endpoints.client()?
        .get(format!("{}/repos/{repo}/readme", endpoints.api))
        .header(reqwest::header::ACCEPT, "application/vnd.github.raw+json")
        .timeout(MANIFEST_TIMEOUT);
    if let Some(sha) = sha {
        if sha.len() != 40 || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
            bail!("README 的提交 sha 无效");
        }
        request = request.query(&[("ref", sha)]);
    }
    let mut response = request.send().await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(json!({ "status": "ok", "markdown": "", "file": "", "assets": {}, "truncated": false }));
    }
    response.error_for_status_ref()?;
    let mut bytes = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = response.chunk().await? {
        let remaining = EXTENSION_README_MAX_BYTES - bytes.len();
        if chunk.len() > remaining {
            bytes.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(json!({
        "status": "ok", "file": "README", "markdown": String::from_utf8_lossy(&bytes),
        "assets": {}, "truncated": truncated,
        "baseUrl": format!("{}/{repo}/{}/", endpoints.raw, sha.unwrap_or("HEAD")),
    }))
}

// ---------------------------------------------------------------------------
// 本地状态：开关、安装来源、列表缓存
// ---------------------------------------------------------------------------

/// 一次从 GitHub 安装的记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallRecord {
    pub repo: String,
    pub version: String,
    #[serde(default)]
    pub tag: Option<String>,
    pub sha: String,
    /// 作者没发布版本，装的是默认分支当时的提交。
    #[serde(default)]
    pub from_default_branch: bool,
    /// 从 release 的包文件安装（计入下载量），否则从 codeload 按提交下载。
    #[serde(default)]
    pub from_asset: bool,
    pub installed_at: u64,
    /// 安装渠道：`community`（社区栏，未审核）、`curated`（精选清单，锁定到审核过的提交）、`official`（官方）。
    #[serde(default = "community_channel")]
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_digest: Option<String>,
}

impl InstallRecord {
    pub(crate) fn matches(&self, repo: &str, version: &str) -> bool {
        self.channel != CHANNEL_LOCAL && self.repo.eq_ignore_ascii_case(repo) && self.version == version
    }
}

fn community_channel() -> String {
    CHANNEL_COMMUNITY.to_string()
}

/// 列表只重读发生变化的文件；覆盖前必须核对实际内容，不依赖修改时间。
pub(crate) fn package_digest(root: &Path, cached: bool) -> anyhow::Result<String> {
    use std::sync::{LazyLock, Mutex};
    type CachedFile = (u64, std::time::SystemTime, [u8; 32]);
    static FILES: LazyLock<Mutex<BTreeMap<PathBuf, CachedFile>>> = LazyLock::new(Default::default);
    if !std::fs::symlink_metadata(root)?.is_dir() {
        bail!("拓展包不是普通目录");
    }
    let mut errors = Vec::new();
    let files = crate::extension_publish::package_files(root, &mut errors);
    if !errors.is_empty() {
        bail!("{}", errors.join("；"));
    }
    if files.len() > PACKAGE_MAX_FILES {
        bail!("拓展已超过安装包文件数量限制");
    }
    let mut digest = Sha256::new();
    let mut remaining = PACKAGE_MAX_BYTES;
    for (relative, size) in files {
        remaining = remaining.checked_sub(size).context("拓展已超过安装包大小限制")?;
        let path = root.join(&relative);
        let modified = std::fs::metadata(&path)?.modified()?;
        let saved = FILES.lock().unwrap().get(&path).copied();
        let hash = match saved {
            Some((len, stamp, hash)) if cached && len == size && stamp == modified => hash,
            _ => {
                let hash = Sha256::digest(std::fs::read(&path)?).into();
                let mut cache = FILES.lock().unwrap();
                if cache.len() >= PACKAGE_MAX_FILES * 4 {
                    cache.clear();
                }
                cache.insert(path, (size, modified, hash));
                hash
            }
        };
        digest.update(relative.as_bytes());
        digest.update([0]);
        digest.update(hash);
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub const CHANNEL_COMMUNITY: &str = "community";
pub const CHANNEL_CURATED: &str = "curated";
pub const CHANNEL_OFFICIAL: &str = "official";
/// 只用于展示：本机就是这个仓库的源码，不是从 GitHub 装的。
pub const CHANNEL_LOCAL: &str = "local";

/// 精选清单给社区栏的约束：下架名单、已收进精选的仓库（社区栏不再重复显示）、精选拓展的 id。
#[derive(Debug, Clone, Default)]
pub struct CuratedFilter {
    /// `owner/repo`，小写比较。
    pub blocked: Vec<String>,
    pub curated_repos: Vec<String>,
    /// 精选拓展 id → (仓库, 是否官方)。
    pub curated_ids: BTreeMap<String, (String, bool)>,
    /// 官方所有者（小写）。
    pub official_owners: Vec<String>,
}

impl CuratedFilter {
    fn has_repo(list: &[String], repo: &str) -> bool {
        list.iter().any(|item| item.eq_ignore_ascii_case(repo))
    }

    pub fn is_blocked(&self, repo: &str) -> bool {
        Self::has_repo(&self.blocked, repo)
    }

    /// 社区条目的警示：与精选 / 官方拓展同 id、非官方仓库自称官方。
    pub fn warnings(&self, entry: &CommunityEntry) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some((repo, official)) = self.curated_ids.get(&entry.id) {
            if !repo.eq_ignore_ascii_case(&entry.repo) {
                warnings.push(if *official {
                    format!("与官方拓展同 id（官方版本来自 {repo}），可能是仿冒")
                } else {
                    format!("与精选拓展同 id（精选版本来自 {repo}）")
                });
            }
        }
        let owner_official = self.official_owners.iter().any(|owner| owner.eq_ignore_ascii_case(&entry.owner));
        let text = format!("{} {} {}", entry.name, entry.description, entry.author).to_lowercase();
        if !owner_official && ["官方", "official", "codex++ 出品", "codex++出品"].iter().any(|word| text.contains(word)) {
            warnings.push("自称官方，但不是 Codex++ 官方仓库".to_string());
        }
        warnings
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommunityState {
    /// 社区栏开关。关闭后不发任何搜索请求。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 键是拓展 id。
    #[serde(default)]
    pub installs: BTreeMap<String, InstallRecord>,
}

impl Default for CommunityState {
    fn default() -> Self {
        Self { enabled: true, installs: BTreeMap::new() }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveryCache {
    fetched_at: u64,
    entries: Vec<CommunityEntry>,
    #[serde(default)]
    release_aware: bool,
    #[serde(default)]
    problems: Vec<String>,
}

/// 社区拓展的本地文件都在 Codex++ 用户脚本配置目录下。
#[derive(Debug, Clone)]
pub struct CommunityStore {
    config_dir: PathBuf,
}

impl CommunityStore {
    pub fn new(config_dir: impl Into<PathBuf>) -> Self {
        Self { config_dir: config_dir.into() }
    }

    pub fn load_state(&self) -> CommunityState {
        self.state_for_display().0
    }

    fn lock_state(&self) -> anyhow::Result<std::fs::File> {
        lock_file(&self.config_dir.join("extension_community.lock"))
    }

    fn read_state_document(&self) -> anyhow::Result<serde_json::Map<String, Value>> {
        let path = self.config_dir.join(STATE_FILE);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("社区拓展安装记录损坏，未覆盖"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
            Err(error) => Err(error).context("无法读取社区拓展安装记录"),
        }
    }

    fn read_state(&self) -> anyhow::Result<CommunityState> {
        serde_json::from_value(Value::Object(self.read_state_document()?)).context("社区拓展安装记录损坏，未覆盖")
    }

    // 展示时逐条读取，损坏的安装记录不能把用户明确关闭的社区搜索重新打开。
    fn state_for_display(&self) -> (CommunityState, Vec<String>) {
        let mut state = CommunityState { enabled: false, ..Default::default() };
        let mut problems = Vec::new();
        let mut document = match self.read_state_document() {
            Ok(document) => document,
            Err(error) => return (state, vec![error.to_string()]),
        };
        match document.get("enabled") {
            None => state.enabled = true,
            Some(Value::Bool(enabled)) => state.enabled = *enabled,
            Some(_) => problems.push("社区拓展开关无效，已暂停搜索".into()),
        }
        match document.remove("installs") {
            None => {}
            Some(Value::Object(records)) => {
                for (id, value) in records {
                    match serde_json::from_value(value) {
                        Ok(record) if validate_extension_id(&id).is_ok() => { state.installs.insert(id, record); }
                        _ => problems.push(format!("社区拓展 {id} 的安装记录损坏")),
                    }
                }
            }
            Some(_) => problems.push("社区拓展安装记录格式无效".into()),
        }
        (state, problems)
    }

    pub(crate) fn source_repo(&self, id: &str, manifest: &Value) -> Option<String> {
        manifest["repository"].as_str().and_then(manifest_repository).map(str::to_owned)
            .or_else(|| self.load_state().installs.get(id).map(|record| record.repo.clone()))
    }

    fn save_state(&self, state: &CommunityState) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.config_dir)?;
        crate::settings::atomic_write(&self.config_dir.join(STATE_FILE), serde_json::to_string_pretty(state)?.as_bytes())
    }

    // 只改变展示用副本。保留原安装渠道，不能因此解除官方/精选包的替换保护。
    fn observed_state(&self, manager: &UserScriptManager) -> (CommunityState, Vec<String>) {
        let (mut state, problems) = self.state_for_display();
        for (id, record) in &mut state.installs {
            if let Some(expected) = &record.package_digest {
                let root = manager.user_dir().join(id);
                if validate_extension_id(id).is_err() || !package_digest(&root, true).is_ok_and(|actual| actual == *expected) {
                    record.channel = CHANNEL_LOCAL.into();
                    record.sha.clear();
                    record.tag = None;
                    record.from_default_branch = false;
                }
            }
        }
        (state, problems)
    }

    pub fn set_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        let _guard = self.lock_state()?;
        let mut document = self.read_state_document()?;
        document.insert("enabled".into(), json!(enabled));
        crate::settings::atomic_write(&self.config_dir.join(STATE_FILE), &serde_json::to_vec_pretty(&document)?)
    }

    pub(crate) fn forget_install(&self, id: &str) -> anyhow::Result<()> {
        let _guard = self.lock_state()?;
        let mut state = self.read_state()?;
        if state.installs.remove(id).is_some() {
            self.save_state(&state)?;
        }
        Ok(())
    }

    fn load_cache(&self) -> Option<DiscoveryCache> {
        let bytes = std::fs::read(self.config_dir.join(CACHE_FILE)).ok()?;
        let mut cache: DiscoveryCache = serde_json::from_slice(&bytes).ok()?;
        if !cache.release_aware {
            for entry in cache.entries.iter_mut().filter(|entry| !entry.compatible) {
                entry.engine = Value::Null;
                entry.compatible = true;
            }
        }
        self.apply_publications(&mut cache);
        Some(cache)
    }

    // 发布记录来自已成功的 release，不用尚未发布的工作副本替换市场信息。
    fn apply_publications(&self, cache: &mut DiscoveryCache) {
        let published = crate::extension_publish::load_publish_state(&self.config_dir);
        for entry in &mut cache.entries {
            let Some(record) = published.get(&entry.id) else { continue };
            let Some(version) = record["version"].as_str() else { continue };
            let Some(at) = record["publishedAt"].as_u64() else { continue };
            if !record["repo"].as_str().is_some_and(|repo| repo.eq_ignore_ascii_case(&entry.repo))
                || cache.fetched_at.saturating_sub(at) > CACHE_TTL_SECS {
                continue;
            }
            // 较晚完成的刷新可能仍读到旧索引；不降级远端更高的版本或猜测预发布顺序。
            if version != entry.version {
                let stable = |v: &str| parse_version_tag(&format!("v{v}")).filter(|v| v.3.is_none());
                let (Some(local), Some(remote)) = (stable(version), stable(&entry.version)) else { continue };
                if local <= remote {
                    continue;
                }
            }
            entry.version = version.to_owned();
            if let Some(name) = record["name"].as_str().filter(|name| !name.is_empty()) {
                entry.name = name.to_owned();
            }
            if let Some(images) = record["screenshots"].as_array() {
                entry.screenshots = images.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            }
            if let Some(preview) = record["preview"].as_str() {
                entry.preview = if preview.is_empty() {
                    entry.screenshots.first().cloned().unwrap_or_default()
                } else {
                    preview.to_owned()
                };
            }
        }
    }

    fn save_cache(&self, cache: &DiscoveryCache) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.config_dir)?;
        crate::settings::atomic_write(&self.config_dir.join(CACHE_FILE), serde_json::to_vec(cache)?.as_slice())
    }

    /// 作者下架或删除了某个仓库：直接从缓存里拿掉，社区栏不用等缓存过期（GitHub 搜索索引也有延迟）。
    pub fn forget_repo(&self, repo: &str) -> anyhow::Result<()> {
        let Some(mut cache) = self.load_cache() else {
            return Ok(());
        };
        let before = cache.entries.len();
        cache.entries.retain(|entry| !entry.repo.eq_ignore_ascii_case(repo));
        if cache.entries.len() != before {
            self.save_cache(&cache)?;
        }
        Ok(())
    }

    /// 社区栏列表。缓存未过期且不强制刷新时不联网；搜索失败时退回上次的缓存。
    pub async fn list(&self, endpoints: &Endpoints, manager: &UserScriptManager, force: bool) -> Value {
        self.list_filtered(endpoints, manager, force, &CuratedFilter::default()).await
    }

    /// 带精选清单约束的列表：下架的仓库与已收进精选的仓库不显示，可疑条目带警示。
    pub async fn list_filtered(
        &self,
        endpoints: &Endpoints,
        manager: &UserScriptManager,
        force: bool,
        filter: &CuratedFilter,
    ) -> Value {
        let (state, state_problems) = self.observed_state(manager);
        if !state.enabled {
            return json!({
                "enabled": false, "entries": [], "fetchedAt": 0, "stale": false, "problems": state_problems,
                "message": if state_problems.is_empty() { "社区拓展已关闭".to_owned() } else { state_problems.join("；") },
            });
        }
        let cached = self.load_cache();
        let now = now_secs();
        let fresh = cached
            .as_ref()
            .is_some_and(|cache| now.saturating_sub(cache.fetched_at) < CACHE_TTL_SECS);
        let (cache, stale, message) = if fresh && !force {
            (cached.unwrap_or_default(), false, String::new())
        } else {
            match search(endpoints).await {
                Ok((entries, problems)) => {
                    let mut cache = DiscoveryCache { fetched_at: now, entries, problems, release_aware: true };
                    self.apply_publications(&mut cache);
                    if let Err(error) = self.save_cache(&cache) {
                        cache.problems.push(format!("无法保存社区拓展缓存：{error:#}"));
                    }
                    (cache, false, String::new())
                }
                Err(error) => match cached {
                    Some(cache) => {
                        let minutes = now.saturating_sub(cache.fetched_at) / 60;
                        let message = format!("GitHub 暂时连不上（{error:#}），显示的是 {minutes} 分钟前的列表");
                        (cache, true, message)
                    }
                    None => (DiscoveryCache::default(), true, format!("读取社区拓展失败：{error:#}")),
                },
            }
        };
        let entries = cache
            .entries
            .iter()
            .filter(|entry| !filter.is_blocked(&entry.repo) && !CuratedFilter::has_repo(&filter.curated_repos, &entry.repo))
            .map(|entry| {
                let mut item = serde_json::to_value(entry).unwrap_or(Value::Null);
                item["installed"] = installed_status(&state, manager, &entry.id, &entry.repo);
                item["warnings"] = json!(filter.warnings(entry));
                item["safetyProfile"] = safety_profile(&entry.permissions);
                item["lowQuality"] = json!(is_low_quality_test_repo(entry));
                item
            })
            .collect::<Vec<_>>();
        let mut problems = cache.problems;
        problems.extend_from_slice(&state_problems);
        let message = std::iter::once(message).chain(state_problems).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("；");
        json!({
            "enabled": true,
            "entries": entries,
            "fetchedAt": cache.fetched_at,
            "stale": stale,
            "problems": problems,
            "message": message,
        })
    }

    // -----------------------------------------------------------------------
    // 安装
    // -----------------------------------------------------------------------

    /// 解析要装的版本、下载、解包并校验，暂存起来等用户确认。返回暂存令牌与实际版本的权限。
    pub async fn prepare(
        &self,
        endpoints: &Endpoints,
        manager: &UserScriptManager,
        repo: &str,
    ) -> anyhow::Result<Value> {
        validate_repo(repo)?;
        let client = endpoints.client()?;
        let entry = match self.load_cache().and_then(|cache| cache.entries.into_iter().find(|entry| entry.repo == repo)) {
            Some(entry) => entry,
            None => fetch_entry(&client, endpoints, repo).await?,
        };
        let resolved = resolve_version(&client, endpoints, repo, &entry.id, &entry.default_branch).await?;
        let bytes = download(&client, endpoints, repo, &resolved).await?;
        self.stage(manager, repo, &entry.id, &resolved, &bytes, CHANNEL_COMMUNITY)
    }

    /// 精选 / 官方拓展：清单给定仓库与审核过的提交，直接按提交下载，不解析最新版本。
    pub async fn prepare_pinned(
        &self,
        endpoints: &Endpoints,
        manager: &UserScriptManager,
        pinned: &PinnedPackage,
    ) -> anyhow::Result<Value> {
        validate_repo(&pinned.repo)?;
        validate_extension_id(&pinned.id)?;
        if pinned.sha.len() != 40 || !pinned.sha.chars().all(|ch| ch.is_ascii_hexdigit()) {
            bail!("精选清单里 {} 的提交 sha 无效", pinned.id);
        }
        let client = endpoints.client()?;
        let resolved = ResolvedVersion { tag: pinned.tag.clone(), sha: pinned.sha.to_lowercase(), asset: None, from_default_branch: false };
        let bytes = download(&client, endpoints, &pinned.repo, &resolved).await?;
        self.stage(manager, &pinned.repo, &pinned.id, &resolved, &bytes, &pinned.channel)
    }

    /// 解包、校验并暂存，返回给确认框的信息。
    fn stage(
        &self,
        manager: &UserScriptManager,
        repo: &str,
        id: &str,
        resolved: &ResolvedVersion,
        bytes: &[u8],
        channel: &str,
    ) -> anyhow::Result<Value> {
        self.prune_staging();
        let token = format!("{id}-{}", uuid::Uuid::new_v4());
        let staging = self.staging_dir().join(&token);
        let package_dir = staging.join("user").join(id);
        let result = (|| -> anyhow::Result<Value> {
            extract_package(bytes, id, &package_dir)?;
            let manifest = validate_staged(&staging, id)?;
            let version = manifest.get("version").and_then(Value::as_str).unwrap_or("").to_string();
            let local = local_package_digest(manager, id)?;
            let meta = json!({
                "localDigest": local,
                "repo": repo,
                "id": id,
                "version": version,
                "tag": resolved.tag,
                "sha": resolved.sha,
                "fromDefaultBranch": resolved.from_default_branch,
                "fromAsset": resolved.asset.is_some(),
                "channel": channel,
            });
            std::fs::write(staging.join(STAGING_META), serde_json::to_vec_pretty(&meta)?)?;
            let permissions = package_permissions(&manifest, &package_dir);
            let safety = safety_profile(&permissions);
            Ok(json!({
                "token": token,
                "repo": repo,
                "id": id,
                "name": manifest.get("name").and_then(Value::as_str).unwrap_or(id),
                "version": version,
                "tag": resolved.tag,
                "sha": resolved.sha,
                "fromDefaultBranch": resolved.from_default_branch,
                "fromAsset": resolved.asset.is_some(),
                "channel": channel,
                "permissions": permissions,
                "safetyProfile": safety,
                // 本机已装着同 id 的包（更新、重新安装、替换）时带上它现在的能力：确认框据此标出这一版新增了哪些。
                "previousPermissions": installed_permissions(manager, id),
                "conflict": local_conflict(&self.load_state(), manager, id, repo, local.as_deref()),
            }))
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        result
    }

    /// 把 prepare 暂存的包换进用户拓展目录。同 id 的本地拓展来自别处时，需要 `replace` 确认。
    pub fn install(
        &self,
        manager: &UserScriptManager,
        token: &str,
        enable: bool,
        replace: bool,
    ) -> anyhow::Result<Value> {
        if token.is_empty() || !token.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
            bail!("暂存令牌无效");
        }
        // 删除、安装都按开关 → 社区记录的顺序加锁，检查本地摘要到提交之间不会有另一次写入。
        let _scripts = manager.lock_for_update()?;
        let _state = self.lock_state()?;
        let staging = self.staging_dir().join(token);
        let meta: Value = serde_json::from_slice(
            &std::fs::read(staging.join(STAGING_META)).context("暂存的安装包已失效，请重新安装")?,
        )?;
        let text = |key: &str| meta.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        let (repo, id) = (text("repo"), text("id"));
        validate_extension_id(&id)?;
        let mut state = self.read_state()?;
        let channel = meta.get("channel").and_then(Value::as_str).unwrap_or(CHANNEL_COMMUNITY).to_string();
        // 已装的官方 / 精选版本不能被社区版本替换（防止同 id 的仿冒包顶掉审核过的版本）。
        if channel == CHANNEL_COMMUNITY {
            if let Some(existing) = state.installs.get(&id).filter(|record| record.channel != CHANNEL_COMMUNITY) {
                if !existing.repo.eq_ignore_ascii_case(&repo) {
                    bail!("本机已装 {} 的{}版本 {id}，社区里的同 id 拓展不能替换它", existing.repo, channel_label(&existing.channel));
                }
            }
        }
        let local = local_package_digest(manager, &id)?;
        if meta["localDigest"].as_str() != local.as_deref() {
            bail!("确认期间本地拓展文件已变化，请重新检查后再安装");
        }
        if !local_conflict(&state, manager, &id, &repo, local.as_deref()).is_null() && !replace {
            bail!("本机已有同 id 的拓展 {id}，确认替换后再安装");
        }
        let key = extension_package_key(&id);
        let target = manager.user_dir().join(&id);
        let candidate = staging.join("user").join(&id);
        let digest = package_digest(&candidate, false)?;
        let manifest = validate_staged(&staging, &id)?;
        let mut config = manager.load_config_for_update()?;
        let previous_permissions = installed_permissions(manager, &id);
        // 只信任旧包的来源。旧发布包可能仅有本地清单，清单和原安装记录冲突时不继承。
        let existing = state.installs.get(&id);
        let same_source = local.is_some() && existing.is_none_or(|record| record.repo.eq_ignore_ascii_case(&repo))
            && matching_install(manager, &id, &repo, existing).is_some();
        if !same_source {
            config.configs.remove(&key);
            config.claude_scripts.remove(&key);
        }
        let had_claude = ["claudeRenderer", "claudeStyles", "claudeMethods", "claudeButtons", "claudeTools", "claudeEvents"]
            .iter().any(|field| previous_permissions[field].as_array().is_some_and(|items| !items.is_empty()));
        if manifest.get("claudeDesktop").is_some() && (!same_source || !had_claude) {
            config.claude_scripts.entry(key.clone()).or_insert(enable);
        }
        config.scripts.insert(key.clone(), enable);
        let backup = local.as_ref().map(|_| {
            self.config_dir.join(BACKUP_DIR).join(format!("{id}-{}", uuid::Uuid::new_v4()))
        });
        let record = InstallRecord {
            repo: repo.clone(),
            version: text("version"),
            tag: meta.get("tag").and_then(Value::as_str).map(str::to_string),
            sha: text("sha"),
            from_default_branch: meta.get("fromDefaultBranch").and_then(Value::as_bool).unwrap_or(false),
            from_asset: meta.get("fromAsset").and_then(Value::as_bool).unwrap_or(false),
            installed_at: now_secs(),
            channel,
            package_digest: Some(digest),
        };
        state.installs.insert(id.clone(), record.clone());
        // 新目录最后出现，避免开关缺失时被当作默认启用。任何一步失败都按原字节恢复，暂存可重试。
        PackageTransaction::run(|transaction| {
            if let Some(destination) = &backup {
                transaction.rename(&target, destination)?;
            }
            transaction.write_json(manager.config_path(), &config)?;
            transaction.write_json(&self.config_dir.join(STATE_FILE), &state)?;
            transaction.rename(&candidate, &target)
        })?;
        crate::extension_backend::invalidate_scan_cache();
        crate::extension_backend::stop_disabled(manager, &config);
        let _ = std::fs::remove_dir_all(&staging);
        // 调用方按 hooks 决定是否同步。新版移除最后一项声明时也要撤销旧资源。
        let has_hooks = (local.is_some() && previous_permissions.is_null())
            || needs_codex_sync(&previous_permissions)
            || needs_codex_sync(&package_permissions(&manifest, &target));
        Ok(json!({
            "id": id,
            "key": key,
            "enabled": enable,
            "record": record,
            "hooks": has_hooks,
            "backup": backup.map(|path| path.to_string_lossy().to_string()),
        }))
    }

    /// 用户取消安装：清掉暂存。
    /// prepare 暂存的包：包目录与暂存元数据（repo / id / version / tag / sha）。精选审核在暂存的包上检查。
    pub fn staged(&self, token: &str) -> anyhow::Result<(PathBuf, Value)> {
        if token.is_empty() || !token.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
            bail!("暂存令牌无效");
        }
        let staging = self.staging_dir().join(token);
        let meta: Value = serde_json::from_slice(&std::fs::read(staging.join(STAGING_META)).context("暂存的包已过期，请重新审核")?)?;
        let id = meta.get("id").and_then(Value::as_str).context("暂存元数据缺少 id")?;
        Ok((staging.join("user").join(id), meta))
    }

    /// 社区缓存里的条目（仓库信息与默认分支清单）。
    pub fn cached_entry(&self, repo: &str) -> Option<CommunityEntry> {
        self.cached_entries().into_iter().find(|entry| entry.repo.eq_ignore_ascii_case(repo))
    }

    pub(crate) fn cached_entries(&self) -> Vec<CommunityEntry> {
        self.load_cache().map(|cache| cache.entries).unwrap_or_default()
    }

    pub fn discard(&self, token: &str) {
        let Ok(_guard) = self.lock_state() else { return };
        if !token.is_empty() && token.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
            let _ = std::fs::remove_dir_all(self.staging_dir().join(token));
        }
    }

    /// 用 AI 二创（Remix）：从本机已有的用户拓展包克隆出一份独立草稿（不启用、不覆盖原拓展），
    /// 并生成可直接发给 Codex 对话的改造提示词。
    pub fn remix_local(
        &self,
        manager: &UserScriptManager,
        source_id: &str,
        idea: Option<&str>,
    ) -> anyhow::Result<Value> {
        validate_extension_id(source_id)?;
        let source_dir = manager.user_dir().join(source_id);
        let manifest_path = source_dir.join(EXTENSION_MANIFEST_FILE);
        if !manifest_path.is_file() {
            bail!("本机没有找到拓展包 {source_id}");
        }
        let manifest: Value = serde_json::from_slice(&std::fs::read(manifest_path)?)?;
        if manifest["id"] != source_id {
            bail!("拓展目录 {source_id} 与清单 id 不一致");
        }
        let source_repo = self.source_repo(source_id, &manifest);
        create_remix_from_dir(manager, &source_dir, source_id, source_repo.as_deref(), idea)
    }

    /// 用 AI 二创（Remix）：直接从 GitHub 社区/精选仓库拉取拓展包源码克隆成独立草稿。
    /// 若本机已有同仓库源码则优先本地克隆，不重复下载。
    pub async fn remix_repo(
        &self,
        endpoints: &Endpoints,
        manager: &UserScriptManager,
        repo: &str,
        idea: Option<&str>,
    ) -> anyhow::Result<Value> {
        validate_repo(repo)?;
        // 若本机已安装同仓库拓展，直接本地克隆，速度更快。
        let state = self.load_state();
        if let Some((installed_id, record)) = state
            .installs
            .iter()
            .find(|(_, record)| record.repo.eq_ignore_ascii_case(repo))
        {
            let source_dir = manager.user_dir().join(installed_id);
            if matching_install(manager, installed_id, repo, Some(record)).is_some() {
                return create_remix_from_dir(manager, &source_dir, installed_id, Some(repo), idea);
            }
        }
        let client = endpoints.client()?;
        let entry = match self.cached_entry(repo) {
            Some(entry) => entry,
            None => fetch_entry(&client, endpoints, repo).await?,
        };
        let resolved = resolve_version(&client, endpoints, repo, &entry.id, &entry.default_branch).await?;
        let bytes = download(&client, endpoints, repo, &resolved).await?;
        let token = format!("remix-{}-{}", entry.id, uuid::Uuid::new_v4());
        let staging = self.staging_dir().join(&token);
        let staged_dir = staging.join("user").join(&entry.id);
        let result = (|| -> anyhow::Result<Value> {
            extract_package(&bytes, &entry.id, &staged_dir)?;
            let _ = validate_staged(&staging, &entry.id)?;
            create_remix_from_dir(manager, &staged_dir, &entry.id, Some(repo), idea)
        })();
        let _ = std::fs::remove_dir_all(&staging);
        result
    }

    fn staging_dir(&self) -> PathBuf {
        self.config_dir.join(STAGING_DIR)
    }

    /// 用户没确认就关掉管理器时，暂存会留下来；超过一天的清掉。
    fn prune_staging(&self) {
        let Ok(_guard) = self.lock_state() else { return };
        let Ok(entries) = std::fs::read_dir(self.staging_dir()) else {
            return;
        };
        for entry in entries.filter_map(Result::ok) {
            let stale = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(24 * 3600));
            if stale && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

fn installed_status(state: &CommunityState, manager: &UserScriptManager, id: &str, repo: &str) -> Value {
    match matching_install(manager, id, repo, state.installs.get(id)) {
        Some((_, Some(record))) => json!({
            "version": record.version,
            "tag": record.tag,
            "sha": record.sha,
            "fromDefaultBranch": record.from_default_branch,
            "channel": record.channel,
        }),
        Some((version, None)) => json!({ "version": version, "tag": null, "sha": "", "fromDefaultBranch": false, "channel": CHANNEL_LOCAL }),
        None => Value::Null,
    }
}

pub(crate) fn manifest_repository(value: &str) -> Option<&str> {
    let repo = value.trim().trim_start_matches("https://github.com/").trim_end_matches('/').trim_end_matches(".git");
    validate_repo(repo).ok().map(|()| repo)
}

/// 本地清单可能已改版或重新发布。只在仓库和版本仍一致时复用安装时的提交及渠道。
pub(crate) fn matching_install<'a>(
    manager: &UserScriptManager,
    id: &str,
    repo: &str,
    record: Option<&'a InstallRecord>,
) -> Option<(String, Option<&'a InstallRecord>)> {
    let bytes = std::fs::read(manager.user_dir().join(id).join(EXTENSION_MANIFEST_FILE)).ok()?;
    let manifest: Value = serde_json::from_slice(&bytes).ok()?;
    if manifest["id"] != id {
        return None;
    }
    let source = manifest["repository"].as_str().and_then(manifest_repository)
        .or_else(|| record.map(|r| r.repo.as_str()))?;
    if !source.eq_ignore_ascii_case(repo) {
        return None;
    }
    let version = manifest["version"].as_str().unwrap_or_default();
    let record = record.filter(|r| r.matches(repo, version));
    Some((version.to_owned(), record))
}

/// 本机同 id 的拓展包是这个仓库的源码（清单 `repository` 指向它，比如一键发布写回的）时，返回本地版本号。
pub fn local_source_version(manager: &UserScriptManager, id: &str, repo: &str) -> Option<String> {
    matching_install(manager, id, repo, None).map(|(version, _)| version)
}

/// 本机同 id 的拓展是否来自别处（手写、对话生成或另一个仓库）。是的话返回它的来源说明。
/// 本机已装着的同 id 拓展包声明的能力；没装或清单读不出来时为 null。
fn installed_permissions(manager: &UserScriptManager, id: &str) -> Value {
    let directory = manager.user_dir().join(id);
    std::fs::read(directory.join(EXTENSION_MANIFEST_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map_or(Value::Null, |manifest| package_permissions(&manifest, &directory))
}

fn needs_codex_sync(permissions: &Value) -> bool {
    ["hooks", "mcpServers", "skills", "agents", "prompts"].iter()
        .any(|key| permissions[key].as_array().is_some_and(|items| !items.is_empty()))
        || permissions["toolPipeline"].as_u64().unwrap_or(0) > 0
        || permissions["instructions"] == true
        || permissions["dsh"].is_string()
}

/// 本机已有同 id 目录但无法按正常包计算摘要（如含软链、超文件/体积上限、损坏为非目录）时的占位标记。
/// 既不会与 64 位十六进制 SHA-256 碰撞，也不会阻断用户确认替换、先备份再重装恢复。
const UNREADABLE_LOCAL_DIGEST: &str = "unreadable";

fn local_package_digest(manager: &UserScriptManager, id: &str) -> anyhow::Result<Option<String>> {
    let root = manager.user_dir().join(id);
    match std::fs::symlink_metadata(&root) {
        Ok(_) => Ok(Some(
            package_digest(&root, false).unwrap_or_else(|_| UNREADABLE_LOCAL_DIGEST.to_string()),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn local_conflict(state: &CommunityState, manager: &UserScriptManager, id: &str, repo: &str, local: Option<&str>) -> Value {
    if local.is_none() {
        return Value::Null;
    }
    // 旧记录没有可验证的安装基准，不能把用户当前的工作副本认作原版。
    if let Some(record) = state.installs.get(id).filter(|r| r.repo.eq_ignore_ascii_case(repo)) {
        if record.package_digest.as_deref() != local {
            return json!({ "source": "local" });
        }
    }
    match state.installs.get(id) {
        Some(record) if record.repo.eq_ignore_ascii_case(repo) => {
            match matching_install(manager, id, repo, Some(record)) {
                Some((_, Some(_))) => Value::Null,
                _ => json!({ "source": "local" }),
            }
        }
        Some(record) => json!({ "source": "github", "repo": record.repo, "channel": record.channel }),
        None => json!({ "source": "local" }),
    }
}

fn channel_label(channel: &str) -> &'static str {
    match channel {
        CHANNEL_OFFICIAL => "官方",
        CHANNEL_CURATED => "精选",
        _ => "社区",
    }
}

/// 精选清单里一个锁定版本的拓展包。
#[derive(Debug, Clone, PartialEq)]
pub struct PinnedPackage {
    pub repo: String,
    pub id: String,
    pub tag: Option<String>,
    pub sha: String,
    /// `curated` 或 `official`。
    pub channel: String,
}

/// 本机从 GitHub 安装过的拓展：id → 记录。精选面板用它算「已安装 / 有更新」。
pub fn installed_records(store: &CommunityStore, manager: &UserScriptManager) -> BTreeMap<String, InstallRecord> {
    store
        .observed_state(manager)
        .0
        .installs
        .into_iter()
        .filter(|(id, _)| manager.user_dir().join(id).join(EXTENSION_MANIFEST_FILE).is_file())
        .collect()
}

fn validate_repo(repo: &str) -> anyhow::Result<()> {
    let parts = repo.split('/').collect::<Vec<_>>();
    let valid = parts.len() == 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && *part != "."
                && *part != ".."
                && part.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        });
    if !valid {
        bail!("仓库必须写成 owner/repo");
    }
    Ok(())
}

/// 缓存里没有这个仓库时（比如刚打 topic），直接读仓库信息和默认分支清单。
async fn fetch_entry(client: &reqwest::Client, endpoints: &Endpoints, repo: &str) -> anyhow::Result<CommunityEntry> {
    let response = endpoints.api_get(client, &format!("/repos/{repo}")).send().await?;
    let raw = github_json(response).await?;
    let wrapped = json!({ "total_count": 1, "items": [raw] });
    let (repos, _) = parse_search_page(&wrapped)?;
    let found = repos.into_iter().next().context("仓库已归档或是 fork，不能安装")?;
    let manifest = read_default_manifest(client, endpoints, &found)
        .await?
        .with_context(|| format!("{repo} 的默认分支上没有 {EXTENSION_MANIFEST_FILE}"))?;
    community_entry(&found, &endpoints.raw, &manifest)
}

// ---------------------------------------------------------------------------
// 版本解析与下载
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    /// `sha256:<hex>`，GitHub 给出时校验。
    pub digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedVersion {
    pub tag: Option<String>,
    pub sha: String,
    pub asset: Option<ReleaseAsset>,
    pub from_default_branch: bool,
}

/// 发布流程上传的包文件名。
pub fn asset_name(id: &str, tag: &str) -> String {
    format!("{id}-{tag}.zip")
}

/// 从 tag 名里挑最新的 `v<semver>`：有正式版只看正式版，否则取最新的预发布版。
pub fn pick_latest_tag<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let parsed = names
        .into_iter()
        .filter_map(|name| parse_version_tag(name).map(|version| (version, name)))
        .collect::<Vec<_>>();
    let stable = parsed.iter().filter(|(version, _)| version.3.is_none()).max_by(|a, b| a.0.cmp(&b.0));
    stable
        .or_else(|| parsed.iter().max_by(|a, b| {
            crate::update::compare_version_tags(a.1, b.1).unwrap_or(std::cmp::Ordering::Equal)
        }))
        .map(|(_, name)| name.to_string())
}

type TagVersion = (u64, u64, u64, Option<String>);

fn parse_version_tag(name: &str) -> Option<TagVersion> {
    let rest = name.strip_prefix('v')?;
    let rest = rest.split('+').next()?;
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, Some(pre.to_string())),
        None => (rest, None),
    };
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??, pre);
    if parts.next().is_some() {
        return None;
    }
    Some(version)
}

/// 要装的版本：最新 release → 最新 `v*` tag → 默认分支，都解析成提交 SHA。
/// 仓库当前的最新版本（release → tag → 默认分支）。精选维护者检查新版本用。
pub async fn latest_version(endpoints: &Endpoints, repo: &str, id: &str, default_branch: &str) -> anyhow::Result<ResolvedVersion> {
    validate_repo(repo)?;
    let client = endpoints.client()?;
    resolve_version(&client, endpoints, repo, id, default_branch).await
}

pub async fn resolve_version(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    repo: &str,
    id: &str,
    default_branch: &str,
) -> anyhow::Result<ResolvedVersion> {
    let response = endpoints.api_get(client, &format!("/repos/{repo}/releases/latest")).send().await?;
    let mut tag = None;
    let mut asset = None;
    if response.status() != reqwest::StatusCode::NOT_FOUND {
        let release = github_json(response).await?;
        if let Some(name) = release.get("tag_name").and_then(Value::as_str) {
            let wanted = asset_name(id, name);
            asset = release
                .get("assets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|item| item.get("name").and_then(Value::as_str) == Some(wanted.as_str()))
                .and_then(|item| {
                    Some(ReleaseAsset {
                        name: wanted.clone(),
                        url: item.get("browser_download_url")?.as_str()?.to_string(),
                        digest: item.get("digest").and_then(Value::as_str).map(str::to_string),
                    })
                });
            tag = Some(name.to_string());
        }
    }
    if tag.is_none() {
        let response = endpoints.api_get(client, &format!("/repos/{repo}/tags?per_page=100")).send().await?;
        let tags = github_json(response).await?;
        tag = pick_latest_tag(
            tags.as_array().into_iter().flatten().filter_map(|item| item.get("name").and_then(Value::as_str)),
        );
    }
    let reference = tag.clone().unwrap_or_else(|| default_branch.to_string());
    let response = endpoints
        .api_get(client, &format!("/repos/{repo}/commits/{}", encode_ref(&reference)))
        .send()
        .await?;
    let commit = github_json(response).await?;
    let sha = commit
        .get("sha")
        .and_then(Value::as_str)
        .filter(|sha| sha.len() == 40 && sha.chars().all(|ch| ch.is_ascii_hexdigit()))
        .with_context(|| format!("无法解析 {reference} 对应的提交"))?
        .to_string();
    Ok(ResolvedVersion { from_default_branch: tag.is_none(), tag, sha, asset })
}

fn encode_ref(reference: &str) -> String {
    reference
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (byte as char).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// 下载要装的版本：有包文件就下包文件并校验摘要，否则按提交从 codeload 下载仓库压缩包。
async fn download(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    repo: &str,
    resolved: &ResolvedVersion,
) -> anyhow::Result<Vec<u8>> {
    let url = match &resolved.asset {
        Some(asset) => asset.url.clone(),
        None => format!("{}/{repo}/zip/{}", endpoints.codeload, resolved.sha),
    };
    let response = client.get(&url).send().await.with_context(|| format!("下载 {url} 失败"))?;
    let response = response.error_for_status().with_context(|| format!("下载 {url} 失败"))?;
    let bytes = read_limited(response, DOWNLOAD_MAX_BYTES).await?;
    if let Some(digest) = resolved.asset.as_ref().and_then(|asset| asset.digest.as_deref()) {
        if let Some(expected) = digest.strip_prefix("sha256:") {
            let actual = format!("{:x}", Sha256::digest(&bytes));
            if !actual.eq_ignore_ascii_case(expected) {
                bail!("包文件的 sha256 与 GitHub 记录的不一致，已拒绝安装");
            }
        }
    }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// 解包与校验
// ---------------------------------------------------------------------------

/// 把压缩包解到 `dest`。包根目录可以是压缩包根，也可以是唯一的顶层目录（codeload 的格式）。
/// 拒绝软链、越界路径、超过数量或体积上限的包，以及清单 id 与预期不符的包。
pub fn extract_package(bytes: &[u8], expected_id: &str, dest: &Path) -> anyhow::Result<()> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).context("压缩包无法解析")?;
    anyhow::ensure!(
        archive.len() <= PACKAGE_MAX_ENTRIES,
        "拓展包条目超过 {PACKAGE_MAX_ENTRIES} 个"
    );
    let mut names = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let file = archive.by_index(index)?;
        if file.is_symlink() {
            bail!("压缩包里有软链 {}，已拒绝安装", file.name());
        }
        let path = file
            .enclosed_name()
            .with_context(|| format!("压缩包里的路径 {} 越界，已拒绝安装", file.name()))?;
        // macOS 自带的压缩会多出 __MACOSX 资源目录，不属于包。
        let resource_fork = path.components().next().is_some_and(|part| part.as_os_str() == "__MACOSX");
        names.push((path, file.is_dir() || resource_fork));
    }
    let manifest = Path::new(EXTENSION_MANIFEST_FILE);
    let prefix = if names.iter().any(|(path, dir)| !dir && path == manifest) {
        PathBuf::new()
    } else {
        let tops = names
            .iter()
            .filter(|(path, _)| !path.starts_with("__MACOSX"))
            .filter_map(|(path, _)| path.components().next().map(|part| PathBuf::from(part.as_os_str())))
            .collect::<BTreeSet<_>>();
        match tops.into_iter().collect::<Vec<_>>().as_slice() {
            [top] if names.iter().any(|(path, dir)| !dir && *path == top.join(manifest)) => top.clone(),
            _ => bail!("压缩包根目录没有 {EXTENSION_MANIFEST_FILE}"),
        }
    };
    let mut files = 0usize;
    let mut total = 0u64;
    std::fs::create_dir_all(dest)?;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index)?;
        let (path, dir) = &names[index];
        let Ok(relative) = path.strip_prefix(&prefix) else {
            continue;
        };
        if relative.as_os_str().is_empty() || *dir {
            continue;
        }
        files += 1;
        if files > PACKAGE_MAX_FILES {
            bail!("拓展包超过 {PACKAGE_MAX_FILES} 个文件");
        }
        let target = dest.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut contents = Vec::new();
        (&mut file).take(PACKAGE_MAX_BYTES + 1 - total.min(PACKAGE_MAX_BYTES)).read_to_end(&mut contents)?;
        total += contents.len() as u64;
        if total > PACKAGE_MAX_BYTES {
            bail!("拓展包解开后超过 {} MiB", PACKAGE_MAX_BYTES / 1024 / 1024);
        }
        std::fs::write(&target, contents)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // 只还原普通文件的执行位，不能把归档的特殊位和额外写权限带入安装目录。
            let executable = file.unix_mode().unwrap_or_default() & 0o111;
            let mode = target.metadata()?.permissions().mode() & 0o666 | executable;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode))?;
        }
    }
    let raw: Value = serde_json::from_slice(&std::fs::read(dest.join(EXTENSION_MANIFEST_FILE))?)
        .with_context(|| format!("{EXTENSION_MANIFEST_FILE} 不是合法的 JSON"))?;
    let id = raw.get("id").and_then(Value::as_str).unwrap_or("");
    if id != expected_id {
        bail!("这个版本的清单 id 是 {id}，与列表里的 {expected_id} 不一致，已拒绝安装");
    }
    Ok(())
}

/// 用拓展加载器校验暂存的包（`staging/user/<id>/`），返回它的清单。
fn validate_staged(staging: &Path, id: &str) -> anyhow::Result<Value> {
    let package = staging.join("user").join(id);
    crate::user_scripts::validate_extension_package(&package, id)?;
    Ok(serde_json::from_slice(&std::fs::read(package.join(EXTENSION_MANIFEST_FILE))?)?)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// 生成不与本机已有拓展冲突的二创 id，遵守 64 字符上限。
fn next_remix_id(user_dir: &Path, source_id: &str) -> anyhow::Result<String> {
    let base_stem = source_id.trim_end_matches("-remix");
    for index in 1..=999usize {
        let suffix = if index == 1 {
            "-remix".to_string()
        } else {
            format!("-remix-{index}")
        };
        let max_prefix = 64usize.saturating_sub(suffix.len());
        let mut prefix: String = base_stem.chars().take(max_prefix).collect();
        while prefix.ends_with('-') || prefix.ends_with('_') {
            prefix.pop();
        }
        if prefix.is_empty() {
            prefix = "ext".to_string();
        }
        let candidate = format!("{prefix}{suffix}");
        validate_extension_id(&candidate)?;
        if !entry_exists(&user_dir.join(&candidate))? {
            return Ok(candidate);
        }
    }
    bail!("二创拓展数量过多，请先清理不需要的本地草稿");
}

/// 复制拓展目录（跳过 `.git` / `.DS_Store`，拒绝软链逃逸，受文件数与总大小上限约束）。
pub(crate) fn copy_dir_no_symlinks(src: &Path, dst: &Path) -> anyhow::Result<()> {
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((from, to)) = stack.pop() {
        anyhow::ensure!(std::fs::symlink_metadata(&from)?.is_dir(), "{} 不是普通目录", from.display());
        std::fs::create_dir_all(&to)?;
        for entry in std::fs::read_dir(&from)? {
            let entry = entry?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == ".git" || name_str == ".DS_Store" {
                continue;
            }
            let from_path = entry.path();
            let to_path = to.join(&name);
            let meta = std::fs::symlink_metadata(&from_path)?;
            if meta.file_type().is_symlink() {
                bail!("拓展包包含软链 {}，拒绝复制", from_path.display());
            }
            if meta.is_dir() {
                stack.push((from_path, to_path));
            } else if meta.is_file() {
                file_count += 1;
                total_bytes = total_bytes.saturating_add(meta.len());
                if file_count > PACKAGE_MAX_FILES {
                    bail!("拓展包超过 {PACKAGE_MAX_FILES} 个文件上限");
                }
                if total_bytes > PACKAGE_MAX_BYTES {
                    bail!("拓展包超过 {} MiB 上限", PACKAGE_MAX_BYTES / 1024 / 1024);
                }
                std::fs::copy(&from_path, &to_path)?;
            } else {
                bail!("{} 不是普通文件", from_path.display());
            }
        }
    }
    Ok(())
}

/// 生成给 Codex 对话的现成二创提示词。
pub fn build_remix_prompt(
    new_id: &str,
    new_name: &str,
    source_name: &str,
    source_repo: Option<&str>,
    idea: Option<&str>,
) -> String {
    let origin = match source_repo {
        Some(repo) if !repo.trim().is_empty() => format!("「{source_name}」（{repo}）"),
        _ => format!("「{source_name}」"),
    };
    let goal = idea
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("请先总结它目前的功能与可定制点，再问我想改成什么样子");
    format!(
        "我基于 {origin} 克隆了一份 Codex++ 拓展草稿「{new_name}」（id: `{new_id}`）。\n\
请使用 codex_plus_extensions 工具先调用 codexpp_extension_read(id: \"{new_id}\", select: true) 读取并绑定这个拓展的源码，然后按以下需求改造它：\n\
{goal}\n\
改完后用 codexpp_extension_screenshot 截图确认效果；如果我满意，可以顺便把截图保存成预览图（saveAs: \"assets/preview.png\", setPreview: true）。"
    )
}

fn create_remix_from_dir(
    manager: &UserScriptManager,
    source_dir: &Path,
    source_id: &str,
    source_repo: Option<&str>,
    idea: Option<&str>,
) -> anyhow::Result<Value> {
    let _scripts = manager.lock_for_update()?;
    let mut config = manager.load_config_for_update()?;
    std::fs::create_dir_all(manager.user_dir())?;
    let new_id = next_remix_id(manager.user_dir(), source_id)?;
    let target_dir = manager.user_dir().join(&new_id);
    let staging = WriteStaging::new(manager.user_dir(), None)?;
    copy_dir_no_symlinks(source_dir, &staging.candidate)?;
    let manifest_path = staging.candidate.join(EXTENSION_MANIFEST_FILE);
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&manifest_path)?)
        .with_context(|| format!("{EXTENSION_MANIFEST_FILE} 不是合法 JSON"))?;
    anyhow::ensure!(manifest["id"] == source_id, "二创前源拓展已变化，请重新选择");
    let Some(map) = manifest.as_object_mut() else {
        bail!("{EXTENSION_MANIFEST_FILE} 顶层必须是对象");
    };
    let source_name = map
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(source_id)
        .to_string();
    let new_name = format!("{source_name}（二创）");
    map.insert("id".into(), json!(new_id));
    map.insert("name".into(), json!(new_name));
    map.insert("version".into(), json!("0.1.0"));
    // 去掉原仓库指向，避免二创发布时误推原作者仓库。
    map.remove("repository");
    map.insert(
        "remixedFrom".into(),
        json!({
            "id": source_id,
            "repo": source_repo.unwrap_or(""),
        }),
    );
    crate::settings::atomic_write(&manifest_path, serde_json::to_string_pretty(&manifest)?.as_bytes())?;
    // 二创草稿默认保持关闭，避免和原拓展同时注入冲突，等 AI 改造完后再启用。
    let key = extension_package_key(&new_id);
    config.configs.remove(&key);
    config.scripts.insert(key.clone(), false);
    config.claude_scripts.insert(key.clone(), false);
    staging.publish(&target_dir, false, |transaction| transaction.write_json(manager.config_path(), &config))?;
    crate::extension_backend::invalidate_scan_cache();
    let prompt = build_remix_prompt(&new_id, &new_name, &source_name, source_repo, idea);
    Ok(json!({
        "id": new_id,
        "key": key,
        "name": new_name,
        "sourceId": source_id,
        "sourceName": source_name,
        "sourceRepo": source_repo.unwrap_or(""),
        "directory": target_dir.to_string_lossy().to_string(),
        "prompt": prompt,
    }))
}
