use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[cfg(any(target_os = "macos", test))]
pub mod macos;

pub const DEFAULT_REPOSITORY: &str = "BigPizzaV3/CodexPlusPlus";
pub const DEFAULT_LATEST_JSON_URL: &str =
    "https://github.com/BigPizzaV3/CodexPlusPlus/releases/latest/download/latest.json";
const UPDATE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const UPDATE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateCheck {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub release_summary: String,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub update_available: bool,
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

pub fn is_newer_version(candidate: &str, current: &str) -> anyhow::Result<bool> {
    let mut left = parse_version_tag(candidate)?;
    let mut right = parse_version_tag(current)?;
    let len = left.len().max(right.len());
    left.resize(len, 0);
    right.resize(len, 0);
    Ok(left > right)
}

pub fn release_from_github_payload(payload: &Value) -> anyhow::Result<Release> {
    let version = payload
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("release payload missing tag_name"))?
        .to_string();
    let assets = payload
        .get("assets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|asset| {
            Some((
                asset.get("name")?.as_str()?.to_string(),
                asset.get("browser_download_url")?.as_str()?.to_string(),
            ))
        })
        .collect::<Vec<_>>();
    let selected = select_update_asset(&assets);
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
        asset_url: selected.map(|asset| asset.browser_download_url),
    })
}

pub fn release_from_latest_json_payload(payload: &Value) -> anyhow::Result<Release> {
    let version = payload
        .get("version")
        .or_else(|| payload.get("tag_name"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("latest.json missing version"))?
        .to_string();
    let assets = payload
        .get("assets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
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
    let selected = select_update_asset(&assets);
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
        asset_url: selected.map(|asset| asset.browser_download_url),
    })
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
    let payload = client
        .get(latest_json_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    release_from_latest_json_payload(&payload)
}

pub async fn check_for_update(current_version: &str) -> anyhow::Result<UpdateCheck> {
    let release = fetch_latest_release(DEFAULT_LATEST_JSON_URL).await?;
    let update_available = is_newer_version(&release.version, current_version)?;
    Ok(UpdateCheck {
        current_version: current_version.to_string(),
        latest_version: Some(release.version),
        release_summary: release.body,
        asset_name: release.asset_name,
        asset_url: release.asset_url,
        update_available,
    })
}

pub async fn perform_update(
    release: &Release,
    download_dir: &Path,
) -> anyhow::Result<UpdateInstall> {
    perform_update_with_progress(release, download_dir, |_| {}).await
}

pub async fn perform_update_with_progress<F>(
    release: &Release,
    download_dir: &Path,
    mut on_progress: F,
) -> anyhow::Result<UpdateInstall>
where
    F: FnMut(UpdateProgress) + Send,
{
    // 后台已经下好（「有可用更新时自动下载」）就直接用，不再下载一遍。
    let (installer_path, downloaded_bytes, total_bytes) = match downloaded_installer(release, download_dir) {
        Some((path, bytes)) => (path, bytes, Some(bytes)),
        None => download_release_asset_with_progress(release, download_dir, &mut on_progress).await?,
    };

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
    #[cfg(not(target_os = "macos"))]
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
    mut on_progress: F,
) -> anyhow::Result<PathBuf>
where
    F: FnMut(UpdateProgress) + Send,
{
    if let Some((path, _)) = downloaded_installer(release, download_dir) {
        return Ok(path);
    }
    let (path, _, _) = download_release_asset_with_progress(release, download_dir, &mut on_progress).await?;
    Ok(path)
}

/// 下载完成的标记文件：安装包旁边的 `<安装包>.complete`，内容是安装包字节数。
/// 只有标记在、且字节数和安装包一致，才算下好了（下到一半退出、或文件被改过都不算）。
fn completion_marker(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|name| name.to_os_string()).unwrap_or_default();
    name.push(".complete");
    path.with_file_name(name)
}

/// 这个版本的安装包是否已经完整下载：返回路径和字节数。
pub fn downloaded_installer(release: &Release, download_dir: &Path) -> Option<(PathBuf, u64)> {
    let name = release.asset_name.as_ref()?;
    let path = download_dir.join(safe_asset_name(name).ok()?);
    let expected: u64 = std::fs::read_to_string(completion_marker(&path)).ok()?.trim().parse().ok()?;
    let actual = std::fs::metadata(&path).ok()?.len();
    (expected > 0 && expected == actual).then_some((path, actual))
}

async fn download_release_asset_with_progress<F>(
    release: &Release,
    download_dir: &Path,
    on_progress: &mut F,
) -> anyhow::Result<(PathBuf, u64, Option<u64>)>
where
    F: FnMut(UpdateProgress),
{
    let url = release
        .asset_url
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("没有可下载的 Release asset"))?;
    let download_started = Instant::now();
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "update.perform.start",
        json!({
            "version": release.version,
            "assetName": release.asset_name,
            "assetUrl": url,
            "downloadTimeoutSeconds": UPDATE_DOWNLOAD_TIMEOUT.as_secs()
        }),
    );
    let response = match update_http_client()?.get(url).send().await {
        Ok(response) => response,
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
    let response = match response.error_for_status() {
        Ok(response) => response,
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "update.download.bad_status",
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
    on_progress(UpdateProgress {
        stage: UpdateStage::Downloading,
        downloaded_bytes: 0,
        total_bytes,
        percent: total_bytes.filter(|total| *total > 0).map(|_| 0.0),
        elapsed_ms: 0,
    });
    let client = update_http_client()?;
    let mut response = response;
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
            downloaded_bytes += chunk.len() as u64;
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
            reopened = resume_download(&client, url, downloaded_bytes).await;
        }
        let Some((next, restarted)) = reopened else {
            return Err(anyhow::anyhow!(
                "读取安装包失败：{error}（已断点续传 {resumes} 次仍未完成，请检查网络或代理后重试）"
            ));
        };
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
            "elapsedMs": download_started.elapsed().as_millis() as u64
        }),
    );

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
    let name = release
        .asset_name
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("没有可下载的 Release asset"))?;
    let safe = safe_asset_name(name)?;
    std::fs::create_dir_all(download_dir)?;
    let path = download_dir.join(safe);
    // 先写临时文件再改名，最后写完成标记：中途退出不会留下一个看着完整的半截安装包。
    let marker = completion_marker(&path);
    let _ = std::fs::remove_file(&marker);
    let mut partial_name = path.file_name().map(|name| name.to_os_string()).unwrap_or_default();
    partial_name.push(".part");
    let partial = path.with_file_name(partial_name);
    std::fs::write(&partial, bytes)?;
    std::fs::rename(&partial, &path)?;
    std::fs::write(&marker, bytes.len().to_string())?;
    // 历史安装包会一直留在 updates/ 里占磁盘（#2544）：每次下载成功后只保留
    // 最近 `UPDATE_KEEP_INSTALLERS` 个安装包（含本次），其余删除。清理失败
    // 不影响本次更新。
    prune_old_installers(download_dir, &path);
    Ok(path)
}

const UPDATE_KEEP_INSTALLERS: usize = 2;

fn prune_old_installers(download_dir: &Path, current: &Path) {
    let Ok(entries) = std::fs::read_dir(download_dir) else {
        return;
    };
    let mut installers: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path != current && is_installer_asset_path(path))
        .filter_map(|path| {
            let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    if installers.is_empty() {
        return;
    }
    installers.sort_by(|left, right| right.0.cmp(&left.0));
    for (_, stale) in installers
        .into_iter()
        .skip(UPDATE_KEEP_INSTALLERS.saturating_sub(1))
    {
        let _ = std::fs::remove_file(completion_marker(&stale));
        let _ = std::fs::remove_file(stale);
    }
}

/// 已经装上的版本不再需要安装包（#3094）：启动时删掉 `updates/` 里版本号不高于当前运行版本的
/// 安装包及其完成标记，比当前新的（后台已下好、还没装）保留。文件名里认不出版本号的不动。
/// 安装器可能还在收尾、文件被占用时删不掉，留到下次启动再删。返回删掉的安装包。
pub fn prune_installed_installers(download_dir: &Path, current_version: &str) -> Vec<PathBuf> {
    let Ok(current) = parse_version_tag(current_version) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(download_dir) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
        if !is_installer_asset_path(&path) {
            continue;
        }
        let Some(mut version) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(installer_file_version)
        else {
            continue;
        };
        let mut current = current.clone();
        let len = version.len().max(current.len());
        version.resize(len, 0);
        current.resize(len, 0);
        if version > current {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            let _ = std::fs::remove_file(completion_marker(&path));
            removed.push(path);
        }
    }
    removed
}

/// 从 `CodexPlusPlus-2.6.7-windows-x64-setup.exe` 这类文件名里取第一个 `数字.数字.数字` 版本号。
fn installer_file_version(name: &str) -> Option<Vec<u64>> {
    name.split(['-', '_', ' '])
        .map(|part| part.trim_start_matches(['v', 'V']))
        .find(|part| {
            let segments: Vec<&str> = part.split('.').collect();
            segments.len() >= 3
                && segments[..3]
                    .iter()
                    .all(|segment| !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()))
        })
        .and_then(|part| {
            part.split('.')
                .take(3)
                .map(|segment| segment.parse::<u64>().ok())
                .collect()
        })
}

fn is_installer_asset_path(path: &Path) -> bool {
    if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
        let lower = file_name.to_ascii_lowercase();
        if lower.ends_with(".pkg.tar.zst")
            || lower.ends_with(".pkg.tar.xz")
            || lower.ends_with(".tar.gz")
        {
            return true;
        }
    }
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "exe" | "msi" | "dmg" | "pkg" | "appimage" | "deb" | "rpm"
            )
        })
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

pub fn launch_installer(path: &Path) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new(path)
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
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|error| anyhow::anyhow!("打开安装包失败：{error}"))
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

    #[test]
    fn prune_old_installers_keeps_only_recent_installers() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("CodexPlusPlus-9.9.9.exe");
        std::fs::write(&current, b"current").unwrap();
        for (index, name) in [
            "old-1.exe",
            "old-2.dmg",
            "old-3.exe",
            "notes.txt",
        ]
        .iter()
        .enumerate()
        {
            let path = directory.path().join(name);
            std::fs::write(&path, b"x").unwrap();
            let stamp = std::time::SystemTime::now()
                - std::time::Duration::from_secs(100 - index as u64);
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(stamp).unwrap();
        }
        prune_old_installers(directory.path(), &current);
        assert!(current.exists(), "本次下载的安装包必须保留");
        let remaining: Vec<String> = std::fs::read_dir(directory.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        // 时间戳：old-3 最新，old-2 次之，old-1 最旧。只保留当前 + 最新的 1 个。
        assert!(
            remaining.iter().any(|name| name == "old-3.exe"),
            "最新的历史安装包应保留：{remaining:?}"
        );
        assert!(
            !remaining.iter().any(|name| name == "old-1.exe" || name == "old-2.dmg"),
            "更旧的安装包应被清理：{remaining:?}"
        );
        assert!(
            remaining.iter().any(|name| name == "notes.txt"),
            "非安装包文件不得删除：{remaining:?}"
        );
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
        };
        let directory = tempfile::tempdir().unwrap();
        let observed = Arc::new(Mutex::new(Vec::<UpdateProgress>::new()));
        let observed_for_callback = observed.clone();
        let (written_path, downloaded, total) = download_release_asset_with_progress(
            &release,
            directory.path(),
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
        };
        let directory = tempfile::tempdir().unwrap();
        let (written_path, downloaded, total) =
            download_release_asset_with_progress(&release, directory.path(), &mut |_| {})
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
        assert!(is_installer_asset_path(Path::new(
            "codex-plus-plus-2.9.3-1-x86_64.pkg.tar.zst"
        )));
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
}
