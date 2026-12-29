use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[cfg(any(target_os = "macos", test))]
pub mod macos;

pub const DEFAULT_REPOSITORY: &str = "BigPizzaV3/CodexPlusPlus";
pub const DEFAULT_LATEST_JSON_URL: &str =
    "https://github.com/BigPizzaV3/CodexPlusPlus/releases/latest/download/latest.json";
pub const DEFAULT_RELEASES_API_URL: &str =
    "https://api.github.com/repos/BigPizzaV3/CodexPlusPlus/releases?per_page=15";
const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";
const UPDATE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const UPDATE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// 安装包下载总大小上限，避免异常响应耗尽内存。
const UPDATE_MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;

/// 更新通道（#3461）：默认稳定通道；切到 `Beta` 时同时检测预发布（Pre-release）版本。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

impl UpdateChannel {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "beta" | "prerelease" => Self::Beta,
            _ => Self::Stable,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }
}

/// 下载更新时的可选参数（#3567）：可配置安装包下载镜像源；校验和始终对照官方源核验。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateDownloadOptions {
    pub download_mirror: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub body: String,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    /// 该安装包的权威 SHA-256 摘要（64 位小写 hex），来自 `latest.json` 或官方 `SHA256SUMS.txt`（#3567）。
    #[serde(default)]
    pub asset_sha256: Option<String>,
    /// 同版本官方 `SHA256SUMS.txt` 链接，用于兜底拉取权威校验和（绝不走第三方镜像）。
    #[serde(default)]
    pub checksums_url: Option<String>,
    /// 是否为预发布版本（Beta / RC，#3461）。
    #[serde(default)]
    pub prerelease: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateCheck {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub release_summary: String,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_sha256: Option<String>,
    pub checksums_url: Option<String>,
    pub prerelease: bool,
    pub channel: String,
    pub update_available: bool,
    pub portable_release_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateInstall {
    pub release: Release,
    pub installer_path: PathBuf,
    pub launched: bool,
}

/// 更新过程中可被前端消费的真实阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateStage {
    Downloading,
    Writing,
    Launching,
}

/// 传给 UI 的进度事件；percent 仅在下载阶段且响应带 Content-Length 时存在。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgress {
    pub stage: UpdateStage,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub percent: Option<f64>,
    pub elapsed_ms: u64,
}

pub fn parse_version_tag(value: &str) -> anyhow::Result<Vec<u64>> {
    let normalized = value.trim().trim_start_matches(['v', 'V']);
    let mut digits = String::new();
    for ch in normalized.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            digits.push(ch);
        } else {
            break;
        }
    }
    if digits.is_empty() {
        anyhow::bail!("Invalid version tag: {value}");
    }
    digits
        .split('.')
        .map(|part| part.parse::<u64>().map_err(Into::into))
        .collect()
}

fn parse_semver(value: &str) -> anyhow::Result<(Vec<u64>, Option<String>)> {
    let normalized = value.trim().trim_start_matches(['v', 'V']);
    let without_build = normalized.split('+').next().unwrap_or(normalized);
    let (core_raw, pre_raw) = match without_build.split_once('-') {
        Some((core, pre)) => (core, Some(pre.trim().to_string()).filter(|s| !s.is_empty())),
        None => (without_build, None),
    };
    let core = parse_version_tag(core_raw)?;
    Ok((core, pre_raw))
}

fn compare_prerelease(left: &str, right: &str) -> Ordering {
    let numeric = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let mut left_parts = left.split('.');
    let mut right_parts = right.split('.');
    loop {
        match (left_parts.next(), right_parts.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(a), Some(b)) => {
                let ord = match (numeric(a), numeric(b)) {
                    (true, true) => {
                        // 预发布数字段没有位数限制，超出 u64 后仍按数值排序。
                        let a = a.trim_start_matches('0');
                        let b = b.trim_start_matches('0');
                        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
                    }
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (false, false) => a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

pub fn compare_version_tags(left: &str, right: &str) -> anyhow::Result<Ordering> {
    let (mut left_core, left_pre) = parse_semver(left)?;
    let (mut right_core, right_pre) = parse_semver(right)?;
    let len = left_core.len().max(right_core.len());
    left_core.resize(len, 0);
    right_core.resize(len, 0);
    let core_ord = left_core.cmp(&right_core);
    if core_ord != Ordering::Equal {
        return Ok(core_ord);
    }
    // 语义版本约定：同号正式版 > 预发布版（2.10.0 > 2.10.0-rc.1 > 2.10.0-beta.1）。
    Ok(match (left_pre.as_deref(), right_pre.as_deref()) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => compare_prerelease(a, b),
    })
}

pub fn is_newer_version(candidate: &str, current: &str) -> anyhow::Result<bool> {
    Ok(compare_version_tags(candidate, current)? == Ordering::Greater)
}

fn normalize_sha256_hex(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    (trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())).then_some(trimmed)
}

/// 解析标准 `SHA256SUMS.txt` 文本，找出 `asset_name` 对应的 64 位小写 SHA-256 摘要（#3567）。
pub fn parse_sha256sums(text: &str, asset_name: &str) -> Option<String> {
    let wanted = asset_name.trim();
    if wanted.is_empty() {
        return None;
    }
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(hash) = parts.next().and_then(normalize_sha256_hex) else {
            continue;
        };
        let Some(rest) = parts.next() else {
            continue;
        };
        let file = rest.trim().trim_start_matches('*').trim_start_matches("./");
        let file_base = file.rsplit(['/', '\\']).next().unwrap_or(file);
        if file == wanted || file_base == wanted {
            return Some(hash);
        }
    }
    None
}

/// 计算字节切片的 SHA-256 小写十六进制摘要。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// 严格校验下载内容是否匹配权威 SHA-256 摘要（#3567）。
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> anyhow::Result<()> {
    let expected = normalize_sha256_hex(expected_hex)
        .ok_or_else(|| anyhow::anyhow!("官方 SHA-256 校验和格式无效"))?;
    let actual = sha256_hex(bytes);
    if actual != expected {
        anyhow::bail!(
            "安装包 SHA-256 校验失败，已拦截安装（期望 {}…，实际 {}…）",
            &expected[..12],
            &actual[..12]
        );
    }
    Ok(())
}

/// 按用户配置的下载镜像源改写安装包下载地址（#3567）。
/// - 仅允许 `https://`（本地测试允许 `http://127.0.0.1` / `http://localhost`）；
/// - 支持包含 `{url}` 占位符的模板（如 `https://mirror.example/proxy?u={url}`），
///   或者直接作为 URL 前缀拼接（如 `https://mirror.example/` → `https://mirror.example/https://github.com/...`）。
pub fn apply_download_mirror(official_url: &str, mirror: &str) -> anyhow::Result<String> {
    let mirror = mirror.trim();
    if mirror.is_empty() {
        return Ok(official_url.to_string());
    }
    let parsed = reqwest::Url::parse(mirror)
        .map_err(|error| anyhow::anyhow!("下载源地址格式无效：{error}"))?;
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]");
    if parsed.scheme() != "https" && !(parsed.scheme() == "http" && loopback) {
        anyhow::bail!("下载源必须使用 https:// 地址");
    }
    if mirror.contains("{url}") {
        Ok(mirror.replace("{url}", official_url))
    } else {
        Ok(format!("{}/{}", mirror.trim_end_matches('/'), official_url))
    }
}

fn derive_checksums_url(asset_url: &str) -> Option<String> {
    let (prefix, _) = asset_url.rsplit_once('/')?;
    if prefix.trim().is_empty() {
        return None;
    }
    Some(format!("{prefix}/{CHECKSUMS_ASSET_NAME}"))
}

pub fn release_from_github_payload(payload: &Value) -> anyhow::Result<Release> {
    let version = payload
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("release payload missing tag_name"))?
        .to_string();
    let assets_raw = payload
        .get("assets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let assets = assets_raw
        .iter()
        .filter_map(|asset| {
            Some((
                asset.get("name")?.as_str()?.to_string(),
                asset.get("browser_download_url")?.as_str()?.to_string(),
            ))
        })
        .collect::<Vec<_>>();
    let checksums_url = assets
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(CHECKSUMS_ASSET_NAME))
        .map(|(_, url)| url.clone());
    let selected = select_update_asset(&assets);
    // GitHub API 部分版本会在 asset.digest 里带 "sha256:<hex>"。
    let asset_sha256 = selected.as_ref().and_then(|sel| {
        assets_raw
            .iter()
            .find(|raw| raw.get("name").and_then(Value::as_str) == Some(sel.name.as_str()))
            .and_then(|raw| {
                raw.get("sha256")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        raw.get("digest")
                            .and_then(Value::as_str)
                            .and_then(|d| d.strip_prefix("sha256:"))
                    })
                    .and_then(normalize_sha256_hex)
            })
    });
    let prerelease = payload
        .get("prerelease")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| version.contains('-'));
    Ok(Release {
        version,
        url: payload
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        body: payload
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        asset_name: selected.as_ref().map(|asset| asset.name.clone()),
        asset_url: selected.as_ref().map(|asset| asset.browser_download_url.clone()),
        asset_sha256,
        checksums_url: checksums_url.or_else(|| {
            selected
                .as_ref()
                .and_then(|asset| derive_checksums_url(&asset.browser_download_url))
        }),
        prerelease,
    })
}

pub fn release_from_latest_json_payload(payload: &Value) -> anyhow::Result<Release> {
    let version = payload
        .get("version")
        .or_else(|| payload.get("tag_name"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("latest.json missing version"))?
        .to_string();
    let assets_raw = payload
        .get("assets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let assets = assets_raw
        .iter()
        .filter_map(|asset| {
            let name = asset.get("name")?.as_str()?.to_string();
            let url = asset
                .get("url")
                .or_else(|| asset.get("browser_download_url"))?
                .as_str()?
                .to_string();
            Some((name, url))
        })
        .collect::<Vec<_>>();
    let checksums_url = assets
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(CHECKSUMS_ASSET_NAME))
        .map(|(_, url)| url.clone());
    let selected = select_update_asset(&assets);
    let asset_sha256 = selected.as_ref().and_then(|sel| {
        assets_raw
            .iter()
            .find(|raw| raw.get("name").and_then(Value::as_str) == Some(sel.name.as_str()))
            .and_then(|raw| raw.get("sha256").and_then(Value::as_str))
            .and_then(normalize_sha256_hex)
    });
    let prerelease = payload
        .get("prerelease")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| version.contains('-'));
    Ok(Release {
        version,
        url: payload
            .get("url")
            .or_else(|| payload.get("html_url"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        body: payload
            .get("body")
            .or_else(|| payload.get("release_summary"))
            .or_else(|| payload.get("notes"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        asset_name: selected.as_ref().map(|asset| asset.name.clone()),
        asset_url: selected.as_ref().map(|asset| asset.browser_download_url.clone()),
        asset_sha256,
        checksums_url: checksums_url.or_else(|| {
            selected
                .as_ref()
                .and_then(|asset| derive_checksums_url(&asset.browser_download_url))
        }),
        prerelease,
    })
}

/// 从 GitHub Releases 列表（API 返回数组）中按更新通道选出最新版本（#3461）。
/// 跳过草稿；稳定通道跳过预发布，Beta 通道同时考虑正式版与预发布版，按 semver 取最高版本。
pub fn select_release_for_channel(
    releases: &[Value],
    channel: UpdateChannel,
) -> anyhow::Result<Release> {
    let mut best: Option<Release> = None;
    for entry in releases {
        if entry.get("draft").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Ok(release) = release_from_github_payload(entry) else {
            continue;
        };
        if channel == UpdateChannel::Stable && release.prerelease {
            continue;
        }
        // 只挑包含当前平台可用安装包的 Release，避免刚建好的无附件版本误触发更新。
        if release.asset_url.is_none() {
            continue;
        }
        let take = match &best {
            None => true,
            Some(current) => compare_version_tags(&release.version, &current.version)
                .is_ok_and(|ord| ord == Ordering::Greater),
        };
        if take {
            best = Some(release);
        }
    }
    best.ok_or_else(|| anyhow::anyhow!("未找到适用于当前平台的发布版本"))
}

pub fn select_update_asset(assets: &[(String, String)]) -> Option<ReleaseAsset> {
    select_update_asset_by(assets, platform_asset_rank)
}

/// 按给定的打分函数挑附件：分数越小越好，2 及以上视为不可用，同分时先出现者胜。
/// 打分函数单独传入，测试可以不依赖编译机的系统和架构。
fn select_update_asset_by(
    assets: &[(String, String)],
    rank_of: impl Fn(&str) -> u8,
) -> Option<ReleaseAsset> {
    let named = assets
        .iter()
        .filter(|(name, url)| !name.trim().is_empty() && !url.trim().is_empty());
    let mut best: Option<(u8, &str, &str)> = None;
    for (name, url) in named {
        let rank = rank_of(&name.to_ascii_lowercase());
        if rank >= 2 {
            continue;
        }
        if best.map_or(true, |(r, _, _)| rank < r) {
            best = Some((rank, name.as_str(), url.as_str()));
        }
    }
    best.map(|(_, name, url)| ReleaseAsset {
        name: name.to_string(),
        browser_download_url: url.to_string(),
    })
}

pub async fn fetch_latest_release(latest_json_url: &str) -> anyhow::Result<Release> {
    let client = update_http_client()?;
    let response = client
        .get(latest_json_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await?
        .error_for_status()?;
    let payload = crate::http_client::read_response_json_limited(response, 4 * 1024 * 1024).await?;
    release_from_latest_json_payload(&payload)
}

pub async fn fetch_latest_release_for_channel(channel: UpdateChannel) -> anyhow::Result<Release> {
    if channel == UpdateChannel::Stable {
        return fetch_latest_release(DEFAULT_LATEST_JSON_URL).await;
    }
    let client = update_http_client()?;
    let api_result = async {
        let response = client
            .get(DEFAULT_RELEASES_API_URL)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?;
        let payload =
            crate::http_client::read_response_json_limited(response, 4 * 1024 * 1024).await?;
        let releases = payload
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("GitHub Releases API 响应不是数组"))?;
        select_release_for_channel(releases, UpdateChannel::Beta)
    }
    .await;
    match api_result {
        Ok(release) => Ok(release),
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "update.beta_channel.fallback",
                json!({ "error": error.to_string() }),
            );
            // GitHub Releases API 限流或异常时，安全回退到稳定通道静态元数据，避免无法检查更新。
            fetch_latest_release(DEFAULT_LATEST_JSON_URL).await
        }
    }
}

pub async fn check_for_update(current_version: &str) -> anyhow::Result<UpdateCheck> {
    check_for_update_with_channel(current_version, UpdateChannel::Stable).await
}

pub async fn check_for_update_with_channel(
    current_version: &str,
    channel: UpdateChannel,
) -> anyhow::Result<UpdateCheck> {
    let release = fetch_latest_release_for_channel(channel).await?;
    update_check(current_version, channel, release, is_windows_portable())
}

pub fn is_windows_portable() -> bool {
    #[cfg(windows)]
    {
        crate::install::windows::current_installation_dir().is_none()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn update_check(
    current_version: &str,
    channel: UpdateChannel,
    mut release: Release,
    portable: bool,
) -> anyhow::Result<UpdateCheck> {
    let update_available = is_newer_version(&release.version, current_version)?;
    // Windows ZIP 与安装版可共用状态目录。便携版只展示对应发布页，不能复用缓存的安装器。
    let portable_release_url = portable.then(|| {
        release.asset_name = None;
        release.asset_url = None;
        release.asset_sha256 = None;
        release.checksums_url = None;
        let releases = format!("https://github.com/{DEFAULT_REPOSITORY}/releases");
        match installer_version(&release.version) {
            Some(version) => format!("{releases}/tag/v{version}"),
            None => releases,
        }
    });
    Ok(UpdateCheck {
        current_version: current_version.to_string(),
        latest_version: Some(release.version),
        release_summary: release.body,
        asset_name: release.asset_name,
        asset_url: release.asset_url,
        asset_sha256: release.asset_sha256,
        checksums_url: release.checksums_url,
        prerelease: release.prerelease,
        channel: channel.as_str().to_string(),
        update_available,
        portable_release_url,
    })
}

pub async fn perform_update(
    release: &Release,
    download_dir: &Path,
) -> anyhow::Result<UpdateInstall> {
    perform_update_with_options(release, download_dir, &UpdateDownloadOptions::default(), |_| {})
        .await
}

pub async fn perform_update_with_progress<F>(
    release: &Release,
    download_dir: &Path,
    on_progress: F,
) -> anyhow::Result<UpdateInstall>
where
    F: FnMut(UpdateProgress) + Send,
{
    perform_update_with_options(
        release,
        download_dir,
        &UpdateDownloadOptions::default(),
        on_progress,
    )
    .await
}

pub async fn perform_update_with_options<F>(
    release: &Release,
    download_dir: &Path,
    options: &UpdateDownloadOptions,
    on_progress: F,
) -> anyhow::Result<UpdateInstall>
where
    F: FnMut(UpdateProgress) + Send,
{
    perform_update_with_preparation(release, download_dir, options, on_progress, || Ok(())).await
}

/// 下载和校验后、打开任何安装器前运行准备步骤。准备失败时必须把错误交还调用方。
pub async fn perform_update_with_preparation<F>(
    release: &Release,
    download_dir: &Path,
    options: &UpdateDownloadOptions,
    mut on_progress: F,
    prepare: impl FnOnce() -> anyhow::Result<()> + Send,
) -> anyhow::Result<UpdateInstall>
where
    F: FnMut(UpdateProgress) + Send,
{
    let download = InstallerDownload::acquire(release, download_dir)?;
    let (installer_path, downloaded_bytes, total_bytes) = download
        .get(release, download_dir, options, &mut on_progress)
        .await?;
    prepare()?;

    let launch_started = Instant::now();
    on_progress(UpdateProgress {
        stage: UpdateStage::Launching,
        downloaded_bytes,
        total_bytes,
        percent: None,
        elapsed_ms: 0,
    });
    #[cfg(target_os = "macos")]
    let launch_result = {
        let path = installer_path.clone();
        let version = release.version.clone();
        tokio::task::spawn_blocking(move || macos::launch_update(&path, &version))
            .await
            .map_err(|error| anyhow::anyhow!("准备 macOS 自动更新失败：{error}"))?
    };
    #[cfg(target_os = "linux")]
    let launch_result = {
        // xdg-open 要等桌面环境返回分发结果，不能阻塞异步执行器。
        let path = installer_path.clone();
        tokio::task::spawn_blocking(move || launch_installer(&path))
            .await
            .map_err(|error| anyhow::anyhow!("打开安装包失败：{error}"))?
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let launch_result = launch_installer(&installer_path);
    if let Err(error) = launch_result {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "update.launch.failed",
            json!({
                "version": release.version,
                "assetName": release.asset_name,
                "installerPath": installer_path.to_string_lossy(),
                "elapsedMs": launch_started.elapsed().as_millis() as u64,
                "error": error.to_string()
            }),
        );
        return Err(error);
    }
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "update.launch.completed",
        json!({
            "version": release.version,
            "assetName": release.asset_name,
            "installerPath": installer_path.to_string_lossy(),
            "elapsedMs": launch_started.elapsed().as_millis() as u64
        }),
    );
    Ok(UpdateInstall {
        release: release.clone(),
        installer_path,
        launched: true,
    })
}

/// 只下载、不安装：「有可用更新时自动下载」在后台调用，用户点「安装」时 [perform_update_with_progress]
/// 直接用下好的安装包。已经下好的不再下载。返回安装包路径。
pub async fn download_update_with_progress<F>(
    release: &Release,
    download_dir: &Path,
    on_progress: F,
) -> anyhow::Result<PathBuf>
where
    F: FnMut(UpdateProgress) + Send,
{
    download_update_with_options(
        release,
        download_dir,
        &UpdateDownloadOptions::default(),
        on_progress,
    )
    .await
}

pub async fn download_update_with_options<F>(
    release: &Release,
    download_dir: &Path,
    options: &UpdateDownloadOptions,
    mut on_progress: F,
) -> anyhow::Result<PathBuf>
where
    F: FnMut(UpdateProgress) + Send,
{
    let download = InstallerDownload::acquire(release, download_dir)?;
    let (path, _, _) = download
        .get(release, download_dir, options, &mut on_progress)
        .await?;
    Ok(path)
}

type InstallerFile = (PathBuf, u64, Option<u64>);

/// 以实际写入路径互斥，版本和校验和相同才共享结果。窗口关闭后任务仍由后端持有。
/// 调用方都释放后弱引用失效，失败可重试；初始化被取消时由下一位等待者接手。
static DOWNLOADS: LazyLock<Mutex<HashMap<PathBuf, Weak<InstallerDownload>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct InstallerDownload {
    version: String,
    sha256: Option<String>,
    result: tokio::sync::OnceCell<Result<InstallerFile, String>>,
}

fn installer_path(release: &Release, download_dir: &Path) -> anyhow::Result<PathBuf> {
    let name = release
        .asset_name
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("没有可下载的 Release asset"))?;
    Ok(download_dir.join(safe_asset_name(name)?))
}

impl InstallerDownload {
    fn matches(&self, release: &Release) -> bool {
        self.version == release.version && self.sha256 == release.asset_sha256
    }

    fn acquire(release: &Release, download_dir: &Path) -> anyhow::Result<Arc<Self>> {
        let path = installer_path(release, download_dir)?;
        let mut downloads = DOWNLOADS.lock().unwrap_or_else(|err| err.into_inner());
        downloads.retain(|_, job| job.strong_count() > 0);
        if let Some(active) = downloads.get(&path).and_then(Weak::upgrade) {
            if !active.matches(release) {
                anyhow::bail!("另一个版本正在使用同名安装包，请稍后重试。");
            }
            return Ok(active);
        }
        let download = Arc::new(Self {
            version: release.version.clone(),
            sha256: release.asset_sha256.clone(),
            result: tokio::sync::OnceCell::new(),
        });
        downloads.insert(path, Arc::downgrade(&download));
        Ok(download)
    }

    async fn get(
        &self,
        release: &Release,
        download_dir: &Path,
        options: &UpdateDownloadOptions,
        on_progress: &mut (impl FnMut(UpdateProgress) + Send),
    ) -> anyhow::Result<InstallerFile> {
        self.result
            .get_or_init(|| async {
                if let Some((path, bytes)) = downloaded_installer(release, download_dir) {
                    return Ok((path, bytes, Some(bytes)));
                }
                download_release_asset_with_options(release, download_dir, options, on_progress)
                    .await
                    .map_err(|error| format!("{error:#}"))
            })
            .await
            .clone()
            .map_err(anyhow::Error::msg)
    }
}

fn active_download(path: &Path) -> Option<Arc<InstallerDownload>> {
    DOWNLOADS
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .get(path)
        .and_then(Weak::upgrade)
}

pub fn update_download_in_progress(release: &Release, download_dir: &Path) -> bool {
    installer_path(release, download_dir)
        .ok()
        .and_then(|path| active_download(&path))
        .is_some_and(|job| job.matches(release) && !job.result.initialized())
}

/// 重建窗口只订阅已有任务。原请求取消或失败时，即使用户已关掉自动下载也不会重新联网。
pub async fn wait_for_update_download(
    release: &Release,
    download_dir: &Path,
) -> anyhow::Result<PathBuf> {
    let path = installer_path(release, download_dir)?;
    if let Some(job) = active_download(&path).filter(|job| job.matches(release)) {
        // 正在初始化时等待结果。没有执行者时返回 Err，不写入单元，后续可主动重试。
        if let Ok(result) = job.result.get_or_try_init(|| async { Err(()) }).await {
            return result
                .clone()
                .map(|file| file.0)
                .map_err(anyhow::Error::msg);
        }
    }
    downloaded_installer(release, download_dir)
        .map(|(path, _)| path)
        .ok_or_else(|| anyhow::anyhow!("后台下载已中断，请重试。"))
}

/// 下载完成的标记文件：安装包旁边的 `<安装包>.complete`。
/// 只有标记在、且字节数和安装包一致，才算下好了（下到一半退出、或文件被改过都不算）。
fn completion_marker(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|name| name.to_os_string()).unwrap_or_default();
    name.push(".complete");
    path.with_file_name(name)
}

/// 这个版本的安装包是否已经完整下载：返回路径和字节数。
/// 若 Release 带有权威 `asset_sha256`，同时核对已落盘文件的 SHA-256，防止本地被篡改。
pub fn downloaded_installer(release: &Release, download_dir: &Path) -> Option<(PathBuf, u64)> {
    let path = installer_path(release, download_dir).ok()?;
    let marker = std::fs::read_to_string(completion_marker(&path)).ok()?;
    let expected = match marker.trim().parse::<u64>() {
        // 兼容旧版只记录字节数的标记。
        Ok(bytes) => bytes,
        Err(_) => {
            let state: Value = serde_json::from_str(&marker).ok()?;
            if state["version"] != release.version
                || state["os"] != std::env::consts::OS
                || state["arch"] != std::env::consts::ARCH
            {
                return None;
            }
            state["bytes"].as_u64()?
        }
    };
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    let actual = metadata.len();
    if !metadata.is_file() || expected == 0 || expected != actual {
        return None;
    }
    if let Some(expected_sha) = release.asset_sha256.as_deref().and_then(normalize_sha256_hex) {
        let bytes = std::fs::read(&path).ok()?;
        if verify_sha256(&bytes, &expected_sha).is_err() {
            return None;
        }
    }
    Some((path, actual))
}

async fn resolve_official_sha256(
    client: &reqwest::Client,
    release: &Release,
) -> anyhow::Result<Option<String>> {
    if let Some(inline) = release
        .asset_sha256
        .as_deref()
        .and_then(normalize_sha256_hex)
    {
        return Ok(Some(inline));
    }
    let Some(asset_name) = release.asset_name.as_deref() else {
        return Ok(None);
    };
    let checksums_url = release
        .checksums_url
        .clone()
        .or_else(|| release.asset_url.as_deref().and_then(derive_checksums_url));
    let Some(checksums_url) = checksums_url else {
        return Ok(None);
    };
    // 校验清单始终从 GitHub 官方地址拉取，不经过第三方镜像（#3567）。
    let response = client.get(&checksums_url).send().await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let mut response = response.error_for_status()?;
    let text = String::from_utf8_lossy(
        &crate::protocol_proxy::read_limited_upstream_body(&mut response, 1024 * 1024).await?,
    )
    .into_owned();
    Ok(parse_sha256sums(&text, asset_name))
}

async fn download_release_asset_with_options<F>(
    release: &Release,
    download_dir: &Path,
    options: &UpdateDownloadOptions,
    on_progress: &mut F,
) -> anyhow::Result<(PathBuf, u64, Option<u64>)>
where
    F: FnMut(UpdateProgress),
{
    let official_url = release
        .asset_url
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("没有可下载的 Release asset"))?;
    let mirror = options
        .download_mirror
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let (mut active_url, mut via_mirror) = match mirror {
        Some(mirror) => (apply_download_mirror(official_url, mirror)?, true),
        None => (official_url.clone(), false),
    };
    let download_started = Instant::now();
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "update.perform.start",
        json!({
            "version": release.version,
            "assetName": release.asset_name,
            "assetUrl": active_url,
            "viaMirror": via_mirror,
            "downloadTimeoutSeconds": UPDATE_DOWNLOAD_TIMEOUT.as_secs()
        }),
    );
    let client = update_http_client()?;
    let mut response = match client.get(&active_url).send().await.and_then(|r| r.error_for_status()) {
        Ok(response) => response,
        Err(error) if via_mirror => {
            // 镜像不可用时安全回退 GitHub 官方直连。
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "update.download.mirror_fallback",
                json!({
                    "version": release.version,
                    "assetName": release.asset_name,
                    "mirrorUrl": active_url,
                    "error": error.to_string()
                }),
            );
            active_url = official_url.clone();
            via_mirror = false;
            client
                .get(&active_url)
                .send()
                .await
                .map_err(|err| anyhow::anyhow!("下载安装包失败：{err}"))?
                .error_for_status()
                .map_err(|err| anyhow::anyhow!("下载安装包失败：{err}"))?
        }
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "update.download.failed",
                json!({
                    "version": release.version,
                    "assetName": release.asset_name,
                    "elapsedMs": download_started.elapsed().as_millis() as u64,
                    "error": error.to_string()
                }),
            );
            return Err(anyhow::anyhow!("下载安装包失败：{error}"));
        }
    };

    // 用流式读取替代 response.bytes()，让 UI 能拿到真实下载字节数；
    // 仍先把完整安装包收集到内存，写盘行为与旧实现保持一致。
    let total_bytes = response.content_length();
    ensure_update_content_length(total_bytes)?;
    on_progress(UpdateProgress {
        stage: UpdateStage::Downloading,
        downloaded_bytes: 0,
        total_bytes,
        percent: total_bytes.filter(|total| *total > 0).map(|_| 0.0),
        elapsed_ms: 0,
    });
    let mut bytes = Vec::new();
    let mut downloaded_bytes = 0_u64;
    let mut last_percent_bucket = -1_i32;
    let mut resumes = 0_u32;
    loop {
        let mut stream = response.bytes_stream();
        let mut failure = None;
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    failure = Some(error.to_string());
                    break;
                }
            };
            let next_downloaded_bytes = downloaded_bytes
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| anyhow::anyhow!("下载安装包大小溢出"))?;
            ensure_update_download_size(next_downloaded_bytes, "安装包下载总大小")?;
            downloaded_bytes = next_downloaded_bytes;
            bytes.extend_from_slice(&chunk);
            let percent = total_bytes
                .filter(|total| *total > 0)
                .map(|total| (downloaded_bytes as f64 / total as f64 * 100.0).clamp(0.0, 100.0));
            let percent_bucket = percent.map(|value| value.floor() as i32).unwrap_or(-1);
            let finished_known_total = total_bytes.is_some_and(|total| downloaded_bytes >= total);
            if percent.is_none() || percent_bucket > last_percent_bucket || finished_known_total {
                last_percent_bucket = percent_bucket;
                on_progress(UpdateProgress {
                    stage: UpdateStage::Downloading,
                    downloaded_bytes,
                    total_bytes,
                    percent,
                    elapsed_ms: download_started.elapsed().as_millis() as u64,
                });
            }
        }
        let Some(error) = failure else {
            break;
        };
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "update.download.body_failed",
            json!({
                "version": release.version,
                "assetName": release.asset_name,
                "downloadedBytes": downloaded_bytes,
                "resumes": resumes,
                "elapsedMs": download_started.elapsed().as_millis() as u64,
                "error": error
            }),
        );
        // 网络慢或不稳时下载会在半途断开（或撞上单次请求的总超时），报
        // 「error decoding response body」（#3567）。从已下载的位置断点续传，不从头再来。
        let mut reopened = None;
        while reopened.is_none() && resumes < UPDATE_DOWNLOAD_RESUMES {
            resumes += 1;
            tokio::time::sleep(Duration::from_secs(u64::from(resumes).min(5))).await;
            reopened = resume_download(&client, &active_url, downloaded_bytes).await;
        }
        let Some((next, restarted)) = reopened else {
            return Err(anyhow::anyhow!(
                "读取安装包失败：{error}（已断点续传 {resumes} 次仍未完成，请检查网络或代理后重试）"
            ));
        };
        ensure_update_content_length(next.content_length())?;
        if restarted {
            // 服务器不支持续传、整包重新发：丢掉已下载的部分。
            bytes.clear();
            downloaded_bytes = 0;
            last_percent_bucket = -1;
        }
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "update.download.resumed",
            json!({
                "version": release.version,
                "assetName": release.asset_name,
                "fromBytes": downloaded_bytes,
                "restarted": restarted,
                "resumes": resumes
            }),
        );
        response = next;
    }
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "update.download.completed",
        json!({
            "version": release.version,
            "assetName": release.asset_name,
            "bytes": bytes.len(),
            "totalBytes": total_bytes,
            "viaMirror": via_mirror,
            "elapsedMs": download_started.elapsed().as_millis() as u64
        }),
    );

    // 落盘前执行 SHA-256 完整性校验（#3567）：
    // - 校验和只从权威来源读取（latest.json / 官方 SHA256SUMS.txt，绝不走第三方镜像）；
    // - 走镜像源下载时若拿不到权威校验和，明确拒绝以防中间人替换安装包；
    // - 官方直连时只要拿到权威校验和即强制核对。
    match resolve_official_sha256(&client, release).await {
        Ok(Some(expected_sha256)) => {
            if let Err(error) = verify_sha256(&bytes, &expected_sha256) {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "update.verify.failed",
                    json!({
                        "version": release.version,
                        "assetName": release.asset_name,
                        "viaMirror": via_mirror,
                        "error": error.to_string(),
                    }),
                );
                return Err(error);
            }
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "update.verify.passed",
                json!({
                    "version": release.version,
                    "assetName": release.asset_name,
                    "viaMirror": via_mirror,
                    "sha256Prefix": &expected_sha256[..12],
                }),
            );
        }
        Ok(None) if via_mirror => {
            anyhow::bail!("无法从官方渠道获取该版本的 SHA256SUMS.txt 校验和，为安全起见已阻止通过自定义下载源安装");
        }
        Err(error) if via_mirror => {
            anyhow::bail!("拉取官方 SHA256SUMS.txt 校验和失败（{error}），为安全起见已阻止通过自定义下载源安装");
        }
        Ok(None) | Err(_) => {}
    }

    on_progress(UpdateProgress {
        stage: UpdateStage::Writing,
        downloaded_bytes,
        total_bytes,
        percent: None,
        elapsed_ms: 0,
    });
    let write_started = Instant::now();
    let installer_path = match download_asset_to(release, &bytes, download_dir) {
        Ok(path) => path,
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "update.write.failed",
                json!({
                    "version": release.version,
                    "assetName": release.asset_name,
                    "downloadDir": download_dir.to_string_lossy(),
                    "bytes": bytes.len(),
                    "elapsedMs": write_started.elapsed().as_millis() as u64,
                    "error": error.to_string()
                }),
            );
            return Err(error);
        }
    };
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "update.write.completed",
        json!({
            "version": release.version,
            "assetName": release.asset_name,
            "installerPath": installer_path.to_string_lossy(),
            "bytes": bytes.len(),
            "elapsedMs": write_started.elapsed().as_millis() as u64
        }),
    );
    Ok((installer_path, downloaded_bytes, total_bytes))
}

fn ensure_update_content_length(content_length: Option<u64>) -> anyhow::Result<()> {
    if let Some(size) = content_length {
        ensure_update_download_size(size, "安装包 Content-Length")?;
    }
    Ok(())
}

fn ensure_update_download_size(size: u64, label: &str) -> anyhow::Result<()> {
    if size > UPDATE_MAX_DOWNLOAD_BYTES {
        anyhow::bail!("{label}超过 {} 字节限制", UPDATE_MAX_DOWNLOAD_BYTES);
    }
    Ok(())
}

/// 安装包下载半途断开时最多断点续传几次。
const UPDATE_DOWNLOAD_RESUMES: u32 = 5;

/// 从 `offset` 字节处续传。返回新的响应，以及服务器是否忽略了 Range、整包重新发送。
async fn resume_download(
    client: &reqwest::Client,
    url: &str,
    offset: u64,
) -> Option<(reqwest::Response, bool)> {
    let mut request = client.get(url);
    if offset > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={offset}-"));
    }
    let response = request.send().await.ok()?.error_for_status().ok()?;
    match response.status() {
        reqwest::StatusCode::PARTIAL_CONTENT if offset > 0 => Some((response, false)),
        status if status.is_success() => Some((response, offset > 0)),
        _ => None,
    }
}

fn update_http_client() -> anyhow::Result<reqwest::Client> {
    // 更新与安装包下载同样要走系统代理：在需要代理才能访问 GitHub 的网络里，
    // 直连会一直超时，用户看到的是「检查更新成功但下载/安装失败」（#1329）。
    // 复用统一构造器，保留原有连接/总超时语义。
    crate::http_client::proxied_client_with_timeouts(
        &format!("Codex++/{}", crate::version::VERSION),
        UPDATE_CONNECT_TIMEOUT,
        UPDATE_DOWNLOAD_TIMEOUT,
    )
}

pub fn download_asset_to(
    release: &Release,
    bytes: &[u8],
    download_dir: &Path,
) -> anyhow::Result<PathBuf> {
    let path = installer_path(release, download_dir)?;
    std::fs::create_dir_all(download_dir)?;
    // 先写临时文件再改名，最后写完成标记：中途退出不会留下一个看着完整的半截安装包。
    let marker = completion_marker(&path);
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        anyhow::bail!("安装包目标不是普通文件：{}", path.display());
    }
    if let Err(error) = std::fs::remove_file(&marker)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error.into());
    }
    crate::settings::atomic_write(&path, bytes)?;
    let completed = serde_json::to_vec(&json!({
        "bytes": bytes.len(),
        "version": release.version,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    }))?;
    crate::settings::atomic_write(&marker, &completed)?;
    // 下载成功后清理被跳过的旧版本。其他通道或并发任务已下载的更新版本仍可使用。
    if let Some(version) = installer_asset_stem(&path).and_then(installer_file_version) {
        prune_installers(download_dir, version, Ordering::is_lt);
    }
    Ok(path)
}

fn remove_inactive_installer(path: &Path) -> bool {
    // 与 acquire 共用锁，确保检查后、删除前没有新的安装任务开始复用这个文件。
    let downloads = DOWNLOADS.lock().unwrap_or_else(|err| err.into_inner());
    if downloads.get(path).and_then(Weak::upgrade).is_some()
        || !std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
        || std::fs::remove_file(path).is_err()
    {
        return false;
    }
    let _ = std::fs::remove_file(completion_marker(path));
    true
}

/// 已经装上的版本不再需要安装包（#3094）：启动时删掉 `updates/` 里版本号不高于当前运行版本的
/// 安装包及其完成标记，比当前新的（后台已下好、还没装）保留。文件名里认不出版本号的不动。
/// 安装器可能还在收尾、文件被占用时删不掉，留到下次启动再删。返回删掉的安装包。
pub fn prune_installed_installers(download_dir: &Path, current_version: &str) -> Vec<PathBuf> {
    prune_installers(download_dir, current_version, Ordering::is_le)
}

fn prune_installers(
    download_dir: &Path,
    current_version: &str,
    expired: impl Fn(Ordering) -> bool,
) -> Vec<PathBuf> {
    let Some(current) = installer_version(current_version) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(download_dir) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
        let Some(version) = installer_asset_stem(&path).and_then(installer_file_version) else {
            continue;
        };
        if !compare_version_tags(version, current).is_ok_and(&expired) {
            continue;
        }
        if remove_inactive_installer(&path) {
            removed.push(path);
        }
    }
    removed
}

/// 清理只接受完整的发布版本；宽松的 parse_version_tag 会忽略未知后缀。
fn installer_version(value: &str) -> Option<&str> {
    let version = value.strip_prefix(['v', 'V']).unwrap_or(value);
    let valid_number = |part: &str| {
        !part.is_empty()
            && (part == "0" || !part.starts_with('0'))
            && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    let core = if let Some((core, pre)) = version.split_once('-') {
        if !pre.split('.').all(|part| {
            if part.bytes().all(|byte| byte.is_ascii_digit()) {
                valid_number(part)
            } else {
                part.bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }
        }) {
            return None;
        }
        core
    } else {
        version
    };
    (core.split('.').count() == 3 && core.split('.').all(valid_number)).then_some(version)
}

/// 从发布包右侧识别平台和架构，保留版本内的连字符，无法确定边界时不清理。
fn installer_file_version(stem: &str) -> Option<&str> {
    let rest = stem
        .strip_prefix("CodexPlusPlus-")
        .or_else(|| stem.strip_prefix("CodexPlusPlus_"))?;
    let version = ["-windows-", "-macos-", "-linux-", "_"]
        .into_iter()
        .filter_map(|separator| rest.rsplit_once(separator))
        .find_map(|(version, asset)| {
            let arch = asset.strip_suffix("-setup").unwrap_or(asset);
            matches!(
                arch,
                "x64" | "arm64" | "universal" | "amd64" | "aarch64" | "x86_64"
            )
            .then_some(version)
        })
        // 旧版 Windows 无架构标记，部分 Linux 包只有架构。
        .or_else(|| rest.strip_suffix("-setup").filter(|v| !v.contains('-')))
        .or_else(|| rest.strip_suffix("-x86_64").filter(|v| !v.contains('-')))
        .or_else(|| (!rest.contains('-')).then_some(rest))?;
    installer_version(version)
}

fn installer_asset_stem(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    if lower.ends_with("-windows-x64.zip") || lower.ends_with("-windows-arm64.zip") {
        return name.get(..name.len() - 4);
    }
    let suffix = [
        ".pkg.tar.zst",
        ".pkg.tar.xz",
        ".tar.gz",
        ".exe",
        ".msi",
        ".dmg",
        ".pkg",
        ".appimage",
        ".deb",
        ".rpm",
    ]
    .into_iter()
    .find(|suffix| lower.ends_with(suffix))?;
    name.get(..name.len() - suffix.len())
}

pub fn safe_asset_name(name: &str) -> anyhow::Result<String> {
    if name.trim().is_empty() {
        anyhow::bail!("非法 Release asset 文件名: {name}");
    }
    let path = Path::new(name);
    if path.components().count() != 1 {
        anyhow::bail!("非法 Release asset 文件名: {name}");
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("非法 Release asset 文件名: {name}"))?;
    if file_name == "." || file_name == ".." {
        anyhow::bail!("非法 Release asset 文件名: {name}");
    }
    Ok(file_name.to_string())
}

fn platform_asset_rank(name: &str) -> u8 {
    // 0 = exact match (current OS + native arch)
    // 1 = same OS, other arch (acceptable fallback, e.g. x86_64 on arm64 or vice versa)
    // 2 = wrong platform
    if cfg!(target_os = "macos") {
        if !is_macos_installer_asset(name) {
            return 2;
        }
        if is_macos_native_arch_asset(name) {
            return 0;
        }
        return 1;
    }
    if cfg!(windows) {
        return windows_asset_rank(name, std::env::consts::ARCH);
    }
    if cfg!(target_os = "linux") {
        return linux_asset_rank(name, std::env::consts::ARCH, detect_linux_package_manager());
    }
    2
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinuxPackageManager {
    Dpkg,
    Pacman,
    Rpm,
    Other,
}

fn linux_package_manager_from_os_release(contents: &str) -> Option<LinuxPackageManager> {
    let mut id = None;
    let mut id_like = None;
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if let Some(value) = line.strip_prefix("ID=") {
            id = Some(value.trim_matches('"').trim_matches('\'').to_ascii_lowercase());
        } else if let Some(value) = line.strip_prefix("ID_LIKE=") {
            id_like = Some(value.trim_matches('"').trim_matches('\'').to_ascii_lowercase());
        }
    }
    let classify = |tokens: &str| -> Option<LinuxPackageManager> {
        for token in tokens.split_whitespace() {
            match token {
                "arch" | "manjaro" | "endeavouros" | "cachyos" | "garuda" | "artix"
                | "steamos" => return Some(LinuxPackageManager::Pacman),
                "debian" | "ubuntu" | "linuxmint" | "pop" | "kali" | "raspbian" | "deepin"
                | "uos" => return Some(LinuxPackageManager::Dpkg),
                "fedora" | "rhel" | "centos" | "rocky" | "almalinux" | "opensuse"
                | "opensuse-tumbleweed" | "opensuse-leap" | "suse" | "nobara" | "bazzite" => {
                    return Some(LinuxPackageManager::Rpm);
                }
                _ => {}
            }
        }
        None
    };
    id.as_deref()
        .and_then(classify)
        .or_else(|| id_like.as_deref().and_then(classify))
}

fn detect_linux_package_manager() -> LinuxPackageManager {
    if let Ok(contents) = std::fs::read_to_string("/etc/os-release") {
        if let Some(pm) = linux_package_manager_from_os_release(&contents) {
            return pm;
        }
    }
    if Path::new("/var/lib/pacman").is_dir() && Path::new("/usr/bin/pacman").is_file() {
        return LinuxPackageManager::Pacman;
    }
    if Path::new("/var/lib/dpkg/status").is_file() && Path::new("/usr/bin/dpkg").is_file() {
        return LinuxPackageManager::Dpkg;
    }
    if Path::new("/usr/bin/rpm").is_file() {
        return LinuxPackageManager::Rpm;
    }
    LinuxPackageManager::Other
}

fn linux_asset_arch_compatible(lower: &str, arch: &str) -> bool {
    let has_x64 = lower.contains("amd64") || lower.contains("x86_64") || lower.contains("x64");
    let has_arm64 = lower.contains("arm64") || lower.contains("aarch64");
    match arch {
        "x86_64" => !has_arm64 || has_x64,
        "aarch64" => !has_x64 || has_arm64,
        _ => true,
    }
}

/// Linux 安装包打分：按发行版包管理器只匹配兼容格式（避免非 dpkg 系统下载 .deb，#3449）。
/// - 0 = 当前包管理器原生格式 + 架构匹配
/// - 1 = 通用包（AppImage / tar.gz）+ 架构匹配
/// - 2 = 不兼容（其他包管理器格式或架构不匹配）
fn linux_asset_rank(name: &str, arch: &str, pm: LinuxPackageManager) -> u8 {
    let lower = name.to_ascii_lowercase();
    if !(lower.contains("codex") && lower.contains("plus")) {
        return 2;
    }
    if !linux_asset_arch_compatible(&lower, arch) {
        return 2;
    }
    let is_deb = lower.ends_with(".deb");
    let is_pacman = lower.ends_with(".pkg.tar.zst") || lower.ends_with(".pkg.tar.xz");
    let is_rpm = lower.ends_with(".rpm");
    let is_generic = lower.ends_with(".appimage") || lower.ends_with(".tar.gz");
    match pm {
        LinuxPackageManager::Dpkg if is_deb => 0,
        LinuxPackageManager::Pacman if is_pacman => 0,
        LinuxPackageManager::Rpm if is_rpm => 0,
        _ if is_generic => 1,
        _ => 2,
    }
}

fn is_macos_native_arch_asset(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let native_arch_token = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return true, // unknown arch — accept anything
    };
    // Modern filename shape: `...-macos-x64.dmg` or `...-macos-arm64.dmg`
    if lower.contains(&format!("-{native_arch_token}.")) {
        return true;
    }
    // Old filename shape: `CodexPlusPlus_1.0.9_x64.dmg`
    if lower.contains(&format!("_{native_arch_token}.")) {
        return true;
    }
    // Newer but alternative shape: `..._x64.dmg` (no `macos-` token)
    let other_token = if native_arch_token == "x64" {
        "arm64"
    } else {
        "x64"
    };
    if lower.contains(&format!("_{other_token}.")) || lower.contains(&format!("-{other_token}.")) {
        return false;
    }
    // No arch token at all — assume it matches the current arch.
    true
}

/// Windows 安装包打分，架构作为参数传入以便测试覆盖 x64 / arm64 两种机器。
/// - x86_64：只要 x64 包或不带架构标记的旧包，arm64 包装不上，直接排除。
/// - aarch64：优先 arm64 包；没有时退回 x64 / 无标记包（Win11 ARM 可模拟运行 x64）。
/// - 其他架构：不认识，都接受，但不优先 arm64。
fn windows_asset_rank(name: &str, arch: &str) -> u8 {
    if !is_windows_installer_asset(name) {
        return 2;
    }
    match (arch, is_windows_arm64_asset(name)) {
        ("x86_64", true) => 2,
        ("aarch64", true) => 0,
        ("aarch64", false) => 1,
        (_, true) => 1,
        (_, false) => 0,
    }
}

fn is_windows_arm64_asset(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("arm64") || lower.contains("aarch64")
}

fn is_windows_installer_asset(name: &str) -> bool {
    name.contains("codex")
        && name.contains("plus")
        && (name.ends_with(".msi")
            || name.ends_with("-setup.exe")
            || name.ends_with("_setup.exe")
            || name.ends_with("setup.exe")
            || name.ends_with("installer.exe"))
}

fn is_macos_installer_asset(name: &str) -> bool {
    // Loose shape check; arch preference is handled by platform_asset_rank
    // via is_macos_native_arch_asset.
    name.contains("codex") && name.contains("plus") && name.ends_with(".dmg")
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn check_linux_installer_status(
    status: std::io::Result<std::process::ExitStatus>,
) -> anyhow::Result<()> {
    let status = status.map_err(|error| anyhow::anyhow!("打开安装包失败：{error}"))?;
    if !status.success() {
        anyhow::bail!("打开安装包失败：xdg-open {status}");
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn nsis_directory_arg(path: &Path, install_dir: &Path) -> Option<std::ffi::OsString> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    if !name.ends_with("setup.exe") {
        return None;
    }
    let mut arg = std::ffi::OsString::from("/D=");
    arg.push(install_dir);
    Some(arg)
}

pub fn launch_installer(path: &Path) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let dir = crate::install::windows::current_installation_dir()
            .ok_or_else(|| anyhow::anyhow!("Windows 便携版请从发布页下载 ZIP 并手动覆盖。"))?;
        let mut command = std::process::Command::new(path);
        if let Some(arg) = nsis_directory_arg(path, &dir) {
            // NSIS 要求 /D= 放在最后，含空格也不能加引号。
            command.raw_arg(arg);
        }
        command
            .creation_flags(crate::windows_integration::CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|error| anyhow::anyhow!("启动安装包失败：{error}"))
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|error| anyhow::anyhow!("打开 DMG 失败：{error}"))
    }

    #[cfg(target_os = "linux")]
    {
        check_linux_installer_status(std::process::Command::new("xdg-open").arg(path).status())
    }

    #[cfg(all(not(windows), not(target_os = "macos"), not(target_os = "linux")))]
    {
        let _ = path;
        anyhow::bail!("当前平台不支持启动安装包")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn windows_release(version: &str) -> Release {
        Release {
            version: format!("v{version}"),
            url: "https://example.test/ignored".into(),
            body: "release notes".into(),
            asset_name: Some(format!("CodexPlusPlus-{version}-windows-x64-setup.exe")),
            asset_url: Some("https://example.test/setup.exe".into()),
            asset_sha256: Some(sha256_hex(b"setup")),
            checksums_url: Some("https://example.test/SHA256SUMS.txt".into()),
            prerelease: version.contains('-'),
        }
    }

    #[test]
    fn portable_check_keeps_release_notes_and_official_tag_but_no_installer() {
        let release = windows_release("2.9.20-beta.1");
        let portable = update_check("2.9.12", UpdateChannel::Beta, release.clone(), true).unwrap();
        assert!(portable.update_available && portable.prerelease);
        assert_eq!(portable.release_summary, "release notes");
        assert_eq!(portable.latest_version.as_deref(), Some("v2.9.20-beta.1"));
        assert_eq!(
            portable.portable_release_url.as_deref(),
            Some("https://github.com/BigPizzaV3/CodexPlusPlus/releases/tag/v2.9.20-beta.1")
        );
        assert_eq!(portable.asset_name, None);
        assert_eq!(portable.asset_url, None);
        assert_eq!(portable.asset_sha256, None);
        assert_eq!(portable.checksums_url, None);
        let installed =
            update_check("2.9.12", UpdateChannel::Beta, release.clone(), false).unwrap();
        assert_eq!(installed.portable_release_url, None);
        assert_eq!(installed.asset_name, release.asset_name);
        assert_eq!(installed.asset_sha256, release.asset_sha256);
    }

    #[test]
    fn nsis_uses_one_unquoted_directory_argument_only_for_setup_exe() {
        let dir = Path::new(r"C:\Program Files\应用\Codex++");
        let setup = Path::new("CodexPlusPlus-2.9.20-windows-x64-setup.EXE");
        assert_eq!(
            nsis_directory_arg(setup, dir).unwrap(),
            std::ffi::OsStr::new(r"/D=C:\Program Files\应用\Codex++")
        );
        assert_eq!(
            nsis_directory_arg(Path::new("CodexPlusPlus.msi"), dir),
            None
        );
    }

    #[test]
    fn download_prunes_skipped_versions_but_preserves_other_files_and_active_jobs() {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        let keep = [
            "CodexPlusPlus-2.9.20-windows-arm64-setup.exe",
            "CodexPlusPlus-2.10.0-windows-x64-setup.exe",
            "CodexPlusPlus-2.9.11-notes.zip",
            "OtherApp-2.9.11-windows-x64-setup.exe",
            "notes.txt",
        ];
        let expired = [
            "CodexPlusPlus-2.9.19-windows-x64-setup.exe",
            "CodexPlusPlus-2.9.20-rc.2-windows-arm64.zip",
        ];
        for name in keep.iter().chain(&expired) {
            let path = dir.join(name);
            std::fs::write(&path, b"x").unwrap();
            std::fs::write(completion_marker(&path), b"1").unwrap();
        }
        let active = windows_release("2.9.18");
        let _guard = InstallerDownload::acquire(&active, dir).unwrap();
        let active_path = installer_path(&active, dir).unwrap();
        std::fs::write(&active_path, b"active").unwrap();
        let release = windows_release("2.9.20");
        let current = download_asset_to(&release, b"setup", dir).unwrap();
        assert_eq!(downloaded_installer(&release, dir), Some((current, 5)));
        assert!(active_path.exists());
        for name in keep.iter().chain(&expired) {
            let path = dir.join(name);
            assert_eq!(path.exists(), keep.contains(name), "{name}");
            assert_eq!(
                completion_marker(&path).exists(),
                keep.contains(name),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn background_download_rebuilt_window_and_install_share_one_request() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = b"fixture-installer";
        Mock::given(method("GET"))
            .and(path("/installer"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
            .expect(1)
            .mount(&server)
            .await;
        let release = Release {
            version: "v9.9.9".into(),
            url: String::new(),
            body: String::new(),
            asset_name: Some("fixture.dmg".into()),
            asset_url: Some(format!("{}/installer", server.uri())),
            asset_sha256: Some(sha256_hex(body)),
            checksums_url: None,
            prerelease: false,
        };
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let options = UpdateDownloadOptions::default();
        let background = download_update_with_progress(&release, dir, |_| {
            assert!(update_download_in_progress(&release, dir));
        });
        assert!(wait_for_update_download(&release, dir).await.is_err());
        let rebuilt = wait_for_update_download(&release, dir);
        let repeated = download_update_with_progress(&release, dir, |_| panic!("重复下载"));
        let install = perform_update_with_preparation(
            &release,
            dir,
            &options,
            |_| panic!("不应重新下载或启动安装器"),
            || {
                assert!(downloaded_installer(&release, dir).is_some());
                anyhow::bail!("fixture: 直连恢复失败")
            },
        );
        let (first, second, third, blocked) =
            tokio::join!(biased; background, rebuilt, repeated, install);
        let path = first.unwrap();
        assert_eq!(second.unwrap(), path);
        assert_eq!(third.unwrap(), path);
        assert_eq!(wait_for_update_download(&release, dir).await.unwrap(), path);
        assert_eq!(std::fs::read(path).unwrap(), body);
        assert!(blocked.unwrap_err().to_string().contains("直连恢复失败"));
        assert!(!update_download_in_progress(&release, dir));
        server.verify().await;
    }

    #[tokio::test]
    async fn failed_download_is_shared_then_released_for_manual_retry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = b"fixture-installer";
        for (url, response) in [
            ("/busy", ResponseTemplate::new(503)),
            (
                "/retry",
                ResponseTemplate::new(200).set_body_bytes(body.to_vec()),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(url))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
        }
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut release = Release {
            version: "v2.9.9".into(),
            url: String::new(),
            body: String::new(),
            asset_name: Some("CodexPlusPlus-2.9.9-windows-x64-setup.exe".into()),
            asset_url: Some(format!("{}/busy", server.uri())),
            asset_sha256: Some(sha256_hex(body)),
            checksums_url: None,
            prerelease: false,
        };
        let mut other = release.clone();
        other.version = "v3.0.0-beta.1".into();
        let (first, joined, conflict) = tokio::join!(
            biased;
            download_update_with_progress(&release, dir, |_| {}),
            wait_for_update_download(&release, dir),
            download_update_with_progress(&other, dir, |_| {}),
        );
        assert_eq!(
            first.unwrap_err().to_string(),
            joined.unwrap_err().to_string()
        );
        assert!(conflict.unwrap_err().to_string().contains("同名安装包"));
        assert!(!update_download_in_progress(&release, dir));
        assert!(wait_for_update_download(&release, dir).await.is_err());
        release.asset_url = Some(format!("{}/retry", server.uri()));
        let saved = download_update_with_progress(&release, dir, |_| {})
            .await
            .unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), body);
        let active = InstallerDownload::acquire(&release, dir).unwrap();
        assert!(prune_installed_installers(dir, "v2.9.9").is_empty());
        drop(active);
        assert_eq!(prune_installed_installers(dir, "v2.9.9"), vec![saved]);
        server.verify().await;
    }

    #[tokio::test]
    async fn download_stage_progress_reports_bytes_then_writing() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let body = b"fake-installer-payload-for-test".to_vec();
        let body_for_server = body.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body_for_server.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            let split = body_for_server.len() / 2;
            stream.write_all(&body_for_server[..split]).unwrap();
            stream.flush().unwrap();
            std::thread::sleep(Duration::from_millis(5));
            stream.write_all(&body_for_server[split..]).unwrap();
        });

        let release = Release {
            version: "v9.9.9".to_string(),
            url: String::new(),
            body: String::new(),
            asset_name: Some("CodexPlusPlus-9.9.9-windows-x64-setup.exe".to_string()),
            asset_url: Some(format!("http://{address}/installer.exe")),
            asset_sha256: Some(sha256_hex(&body)),
            checksums_url: None,
            prerelease: false,
        };
        let directory = tempfile::tempdir().unwrap();
        let observed = Arc::new(Mutex::new(Vec::<UpdateProgress>::new()));
        let observed_for_callback = observed.clone();
        let (written_path, downloaded, total) = download_release_asset_with_options(
            &release,
            directory.path(),
            &UpdateDownloadOptions::default(),
            &mut |progress| observed_for_callback.lock().unwrap().push(progress),
        )
        .await
        .unwrap();
        server.join().unwrap();

        assert_eq!(downloaded, body.len() as u64);
        assert_eq!(total, Some(body.len() as u64));
        assert_eq!(std::fs::read(&written_path).unwrap(), body);
        let observed = observed.lock().unwrap();
        assert_eq!(observed.first().map(|progress| progress.stage), Some(UpdateStage::Downloading));
        assert!(observed
            .iter()
            .any(|progress| progress.stage == UpdateStage::Downloading && progress.downloaded_bytes > 0));
        assert_eq!(observed.last().map(|progress| progress.stage), Some(UpdateStage::Writing));
    }

    #[test]
    fn installer_download_size_limits_cover_content_length_and_stream_total() {
        assert!(ensure_update_content_length(Some(UPDATE_MAX_DOWNLOAD_BYTES)).is_ok());
        assert!(ensure_update_content_length(Some(UPDATE_MAX_DOWNLOAD_BYTES + 1)).is_err());
        assert!(ensure_update_download_size(UPDATE_MAX_DOWNLOAD_BYTES, "下载总大小").is_ok());
        assert!(
            ensure_update_download_size(UPDATE_MAX_DOWNLOAD_BYTES + 1, "下载总大小").is_err()
        );
    }

    /// #3567：下载半途断开时按 Range 从断点续传，拼出完整安装包。
    #[tokio::test]
    async fn interrupted_download_resumes_from_the_received_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let body = b"fake-installer-payload-that-gets-cut-in-half".to_vec();
        let body_for_server = body.clone();
        let split = body.len() / 2;
        let server = std::thread::spawn(move || {
            // 第一次：声明完整长度，只发一半就断开。
            let (mut first, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = first.read(&mut request);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body_for_server.len()
            );
            first.write_all(header.as_bytes()).unwrap();
            first.write_all(&body_for_server[..split]).unwrap();
            first.flush().unwrap();
            drop(first);
            // 第二次：必须带 Range，从断点发剩下的部分。
            let (mut second, _) = listener.accept().unwrap();
            let read = second.read(&mut request).unwrap();
            let text = String::from_utf8_lossy(&request[..read]).to_ascii_lowercase();
            assert!(text.contains(&format!("range: bytes={split}-")), "{text}");
            let rest = &body_for_server[split..];
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {split}-{}/{}\r\nConnection: close\r\n\r\n",
                rest.len(),
                body_for_server.len() - 1,
                body_for_server.len()
            );
            second.write_all(header.as_bytes()).unwrap();
            second.write_all(rest).unwrap();
        });

        let release = Release {
            version: "v9.9.9".to_string(),
            url: String::new(),
            body: String::new(),
            asset_name: Some("CodexPlusPlus-9.9.9-windows-x64-setup.exe".to_string()),
            asset_url: Some(format!("http://{address}/installer.exe")),
            asset_sha256: Some(sha256_hex(&body)),
            checksums_url: None,
            prerelease: false,
        };
        let directory = tempfile::tempdir().unwrap();
        let (written_path, downloaded, total) =
            download_release_asset_with_options(
                &release,
                directory.path(),
                &UpdateDownloadOptions::default(),
                &mut |_| {},
            )
                .await
                .unwrap();
        server.join().unwrap();
        assert_eq!(downloaded, body.len() as u64);
        assert_eq!(total, Some(body.len() as u64));
        assert_eq!(std::fs::read(&written_path).unwrap(), body);
    }

    fn assets_from_names(names: &[&str]) -> Vec<(String, String)> {
        names
            .iter()
            .map(|name| (name.to_string(), format!("https://example.test/{name}")))
            .collect()
    }

    fn select_windows_asset(names: &[&str], arch: &str) -> Option<String> {
        select_update_asset_by(&assets_from_names(names), |name| windows_asset_rank(name, arch))
            .map(|asset| asset.name)
    }

    // latest.json 按文件名字母序列出附件，arm64 排在 x64 前面。
    const WINDOWS_X64_AND_ARM64_ASSETS: &[&str] = &[
        "CodexPlusPlus-3.0.0-macos-arm64.dmg",
        "CodexPlusPlus-3.0.0-windows-arm64-setup.exe",
        "CodexPlusPlus-3.0.0-windows-arm64.zip",
        "CodexPlusPlus-3.0.0-windows-x64-setup.exe",
        "CodexPlusPlus-3.0.0-windows-x64.zip",
    ];

    #[test]
    fn windows_x64_selects_x64_installer_when_arm64_is_listed_first() {
        assert_eq!(
            select_windows_asset(WINDOWS_X64_AND_ARM64_ASSETS, "x86_64").as_deref(),
            Some("CodexPlusPlus-3.0.0-windows-x64-setup.exe")
        );
    }

    #[test]
    fn windows_arm64_selects_arm64_installer_when_both_exist() {
        assert_eq!(
            select_windows_asset(WINDOWS_X64_AND_ARM64_ASSETS, "aarch64").as_deref(),
            Some("CodexPlusPlus-3.0.0-windows-arm64-setup.exe")
        );
        // 顺序反过来也一样，不靠先出现者胜。
        let mut reversed = WINDOWS_X64_AND_ARM64_ASSETS.to_vec();
        reversed.reverse();
        assert_eq!(
            select_windows_asset(&reversed, "aarch64").as_deref(),
            Some("CodexPlusPlus-3.0.0-windows-arm64-setup.exe")
        );
    }

    #[test]
    fn windows_arm64_falls_back_to_x64_installer() {
        let assets = [
            "CodexPlusPlus-2.9.0-macos-arm64.dmg",
            "CodexPlusPlus-2.9.0-windows-x64-setup.exe",
            "CodexPlusPlus-2.9.0-windows-x64.zip",
        ];
        assert_eq!(
            select_windows_asset(&assets, "aarch64").as_deref(),
            Some("CodexPlusPlus-2.9.0-windows-x64-setup.exe")
        );
    }

    #[test]
    fn windows_x64_never_selects_arm64_only_release() {
        let assets = [
            "CodexPlusPlus-3.0.0-windows-arm64-setup.exe",
            "CodexPlusPlus-3.0.0-windows-arm64.zip",
        ];
        assert_eq!(select_windows_asset(&assets, "x86_64"), None);
    }

    #[test]
    fn windows_accepts_installers_without_arch_token_on_both_arches() {
        // 旧版本的安装包名不带架构标记，保持向后兼容。
        let assets = ["codex-plus-plus-manager.exe", "CodexPlusPlus_1.0.9-setup.exe"];
        for arch in ["x86_64", "aarch64"] {
            assert_eq!(
                select_windows_asset(&assets, arch).as_deref(),
                Some("CodexPlusPlus_1.0.9-setup.exe"),
                "arch {arch}"
            );
        }
    }

    fn select_linux_asset(names: &[&str], arch: &str, pm: LinuxPackageManager) -> Option<String> {
        select_update_asset_by(&assets_from_names(names), |name| {
            linux_asset_rank(name, arch, pm)
        })
        .map(|asset| asset.name)
    }

    #[cfg(unix)]
    #[test]
    fn linux_installer_requires_successful_dispatch() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        check_linux_installer_status(Ok(ExitStatus::from_raw(0))).unwrap();
        let failed = check_linux_installer_status(Ok(ExitStatus::from_raw(3 << 8))).unwrap_err();
        assert!(failed.to_string().contains("xdg-open"));
        assert!(failed.to_string().contains('3'));
        assert!(check_linux_installer_status(Ok(ExitStatus::from_raw(9))).is_err());
        assert!(check_linux_installer_status(Err(std::io::ErrorKind::NotFound.into())).is_err());
    }

    #[test]
    fn linux_non_dpkg_never_selects_deb_installer() {
        let deb_only = [
            "CodexPlusPlus-2.9.3-linux-amd64.deb",
            "CodexPlusPlus-2.9.3-macos-arm64.dmg",
        ];
        assert_eq!(
            select_linux_asset(&deb_only, "x86_64", LinuxPackageManager::Dpkg).as_deref(),
            Some("CodexPlusPlus-2.9.3-linux-amd64.deb")
        );
        assert_eq!(
            select_linux_asset(&deb_only, "x86_64", LinuxPackageManager::Pacman),
            None
        );
        assert_eq!(
            select_linux_asset(&deb_only, "x86_64", LinuxPackageManager::Rpm),
            None
        );
        assert_eq!(
            select_linux_asset(&deb_only, "x86_64", LinuxPackageManager::Other),
            None
        );
    }

    #[test]
    fn linux_selects_native_package_or_generic_fallback() {
        let mixed = [
            "CodexPlusPlus-2.9.3-linux-amd64.deb",
            "codex-plus-plus-2.9.3-1-x86_64.pkg.tar.zst",
            "CodexPlusPlus-2.9.3-x86_64.rpm",
            "CodexPlusPlus-2.9.3-x86_64.AppImage",
        ];
        assert_eq!(
            select_linux_asset(&mixed, "x86_64", LinuxPackageManager::Pacman).as_deref(),
            Some("codex-plus-plus-2.9.3-1-x86_64.pkg.tar.zst")
        );
        assert_eq!(
            select_linux_asset(&mixed, "x86_64", LinuxPackageManager::Rpm).as_deref(),
            Some("CodexPlusPlus-2.9.3-x86_64.rpm")
        );
        assert_eq!(
            select_linux_asset(&mixed, "x86_64", LinuxPackageManager::Other).as_deref(),
            Some("CodexPlusPlus-2.9.3-x86_64.AppImage")
        );
        assert_eq!(
            select_linux_asset(&mixed, "aarch64", LinuxPackageManager::Pacman),
            None
        );
        assert_eq!(
            installer_asset_stem(Path::new("codex-plus-plus-2.9.3-1-x86_64.pkg.tar.zst")),
            Some("codex-plus-plus-2.9.3-1-x86_64")
        );
        assert_eq!(
            linux_package_manager_from_os_release("ID=cachyos\nID_LIKE=arch\n"),
            Some(LinuxPackageManager::Pacman)
        );
        assert_eq!(
            linux_package_manager_from_os_release("ID=ubuntu\nID_LIKE=debian\n"),
            Some(LinuxPackageManager::Dpkg)
        );
        assert_eq!(
            linux_package_manager_from_os_release("ID=fedora\n"),
            Some(LinuxPackageManager::Rpm)
        );
    }

    #[test]
    fn linux_arm64_dpkg_selects_arm64_deb() {
        let debs = [
            "CodexPlusPlus-2.9.9-linux-amd64.deb",
            "CodexPlusPlus-2.9.9-linux-arm64.deb",
            "CodexPlusPlus-2.9.9-macos-arm64.dmg",
        ];
        assert_eq!(
            select_linux_asset(&debs, "aarch64", LinuxPackageManager::Dpkg).as_deref(),
            Some("CodexPlusPlus-2.9.9-linux-arm64.deb")
        );
        assert_eq!(
            select_linux_asset(&debs, "x86_64", LinuxPackageManager::Dpkg).as_deref(),
            Some("CodexPlusPlus-2.9.9-linux-amd64.deb")
        );
        assert_eq!(
            select_linux_asset(&debs, "aarch64", LinuxPackageManager::Pacman),
            None
        );
    }

    #[test]
    fn semver_prerelease_comparison_orders_beta_rc_and_stable() {
        assert!(is_newer_version("v2.10.0-beta.1", "2.9.11").unwrap());
        assert!(is_newer_version("v2.10.0-beta.10", "2.10.0-beta.2").unwrap());
        assert!(is_newer_version("2.10.0-rc.10", "2.10.0-rc.9").unwrap());
        assert!(is_newer_version("2.10.0-beta-2", "2.10.0-beta-1").unwrap());
        assert!(is_newer_version("2.10.0-beta.1", "2.10.0-beta").unwrap());
        assert!(is_newer_version("2.10.0-beta.x", "2.10.0-beta.100").unwrap());
        assert!(
            is_newer_version(
                "2.10.0-rc.100000000000000000000",
                "2.10.0-rc.99999999999999999999"
            )
            .unwrap()
        );
        assert_eq!(
            compare_version_tags("V2.10.0-RC.1+build", "2.10.0-rc.1").unwrap(),
            Ordering::Equal
        );
        assert!(is_newer_version("v2.10.0-rc.1", "2.10.0-beta.10").unwrap());
        assert!(is_newer_version("v2.10.0", "2.10.0-rc.1").unwrap());
        assert!(!is_newer_version("v2.10.0-beta.1", "2.10.0").unwrap());
        assert!(!is_newer_version("v2.10.0-beta.1", "2.10.0-beta.1").unwrap());
    }

    #[test]
    fn sha256sums_parse_verify_and_mirror_rewrite_work() {
        let content = b"codex-plus-installer-bytes";
        let digest = sha256_hex(content);
        let sums = format!(
            "# release checksums\n{digest}  CodexPlusPlus-2.10.0-macos-universal.dmg\n{}\n",
            "0".repeat(64) + " *CodexPlusPlus-2.10.0-windows-x64-setup.exe"
        );
        assert_eq!(
            parse_sha256sums(&sums, "CodexPlusPlus-2.10.0-macos-universal.dmg").as_deref(),
            Some(digest.as_str())
        );
        assert!(verify_sha256(content, &digest).is_ok());
        assert!(verify_sha256(b"tampered", &digest).is_err());

        let official = "https://github.com/BigPizzaV3/CodexPlusPlus/releases/download/v2.10.0/pkg.dmg";
        assert_eq!(
            apply_download_mirror(official, "https://mirror.example/").unwrap(),
            format!("https://mirror.example/{official}")
        );
        assert_eq!(
            apply_download_mirror(official, "https://mirror.example/get?u={url}").unwrap(),
            format!("https://mirror.example/get?u={official}")
        );
        assert!(apply_download_mirror(official, "http://insecure.example/").is_err());
    }

    #[test]
    fn select_release_for_channel_respects_stable_and_beta() {
        let asset_name = if cfg!(target_os = "macos") {
            "CodexPlusPlus-2.10.0-macos-universal.dmg"
        } else if cfg!(target_os = "windows") {
            "CodexPlusPlus-2.10.0-windows-x64-setup.exe"
        } else {
            "CodexPlusPlus-2.10.0-linux-amd64.deb"
        };
        let releases = vec![
            json!({
                "tag_name": "v2.10.0-beta.2",
                "prerelease": true,
                "draft": false,
                "html_url": "https://github.com/BigPizzaV3/CodexPlusPlus/releases/tag/v2.10.0-beta.2",
                "body": "beta notes",
                "assets": [
                    { "name": asset_name, "browser_download_url": format!("https://example.test/beta/{asset_name}") },
                    { "name": "SHA256SUMS.txt", "browser_download_url": "https://example.test/beta/SHA256SUMS.txt" }
                ]
            }),
            json!({
                "tag_name": "v2.9.11",
                "prerelease": false,
                "draft": false,
                "html_url": "https://github.com/BigPizzaV3/CodexPlusPlus/releases/tag/v2.9.11",
                "body": "stable notes",
                "assets": [
                    { "name": asset_name, "browser_download_url": format!("https://example.test/stable/{asset_name}") }
                ]
            }),
        ];
        let stable = select_release_for_channel(&releases, UpdateChannel::Stable).unwrap();
        assert_eq!(stable.version, "v2.9.11");
        assert!(!stable.prerelease);
        let beta = select_release_for_channel(&releases, UpdateChannel::Beta).unwrap();
        assert_eq!(beta.version, "v2.10.0-beta.2");
        assert!(beta.prerelease);
        assert_eq!(beta.checksums_url.as_deref(), Some("https://example.test/beta/SHA256SUMS.txt"));
    }

    #[tokio::test]
    async fn download_via_mirror_verifies_official_sha256_and_rejects_tampering() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let official = MockServer::start().await;
        let mirror = MockServer::start().await;
        let good_bytes = b"authentic-installer-payload";
        let good_sha = sha256_hex(good_bytes);
        let sums = format!("{good_sha}  pkg.dmg\n");

        Mock::given(method("GET"))
            .and(path("/official/SHA256SUMS.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sums))
            .mount(&official)
            .await;
        // 镜像返回合法安装包：校验通过。
        Mock::given(method("GET"))
            .and(path("/mirror/pkg.dmg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(good_bytes.to_vec()))
            .mount(&mirror)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let release = Release {
            version: "v2.10.0".into(),
            url: String::new(),
            body: String::new(),
            asset_name: Some("pkg.dmg".into()),
            asset_url: Some(format!("{}/official/pkg.dmg", official.uri())),
            asset_sha256: None,
            checksums_url: Some(format!("{}/official/SHA256SUMS.txt", official.uri())),
            prerelease: false,
        };
        let opts = UpdateDownloadOptions {
            download_mirror: Some(format!("{}/mirror/pkg.dmg?orig={{url}}", mirror.uri())),
        };
        let saved = download_update_with_options(&release, dir.path(), &opts, |_| {})
            .await
            .unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), good_bytes);

        // 镜像返回被篡改的包：哈希对不上官方 SHA256SUMS.txt，必须拦截报错！
        let evil_mirror = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/evil"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"evil-tampered-bytes".to_vec()))
            .mount(&evil_mirror)
            .await;
        let dir2 = tempfile::tempdir().unwrap();
        let evil_opts = UpdateDownloadOptions {
            download_mirror: Some(format!("{}/evil?u={{url}}", evil_mirror.uri())),
        };
        let err = download_update_with_options(&release, dir2.path(), &evil_opts, |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("SHA-256"), "{err:#}");
        assert!(!dir2.path().join("pkg.dmg").exists());
    }
}
