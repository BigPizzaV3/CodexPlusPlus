//! 网页一键安装拓展深度链接：`codexplusplus://v1/extension/install?repo=owner/repo`
//! （亦支持 `&id=<curated_id>&channel=curated` 或简写 `codexplusplus://extension/install?repo=...`）。
//!
//! 链接到达时只落盘成待确认安装请求，绝不静默安装；管理器界面读到后跳转到拓展页、
//! 走标准的 `prepare` / `preparePackage` 校验流程并弹出完整权限确认框。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::user_scripts::validate_extension_id;
use crate::user_scripts::package::lock_file;

pub const EXTENSION_INSTALL_URL_V1: &str = "codexplusplus://v1/extension/install";
pub const EXTENSION_INSTALL_URL_SHORT: &str = "codexplusplus://extension/install";
const PENDING_FILE_NAME: &str = "pending-extension-install.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionInstallLink {
    /// GitHub 仓库 `owner/repo`（社区或精选包）。
    #[serde(default)]
    pub repo: String,
    /// 可选拓展 id（精选包直接按 id 锁定审核提交安装）。
    #[serde(default)]
    pub id: String,
    /// 可选渠道提示：`curated` / `official` / `community`。
    #[serde(default)]
    pub channel: String,
    /// 来源标记（例如 `web-plaza`），仅用于展示提示。
    #[serde(default)]
    pub source: String,
}

pub fn is_extension_install_url(url: &str) -> bool {
    let trimmed = url.trim();
    let base = trimmed.split('?').next().unwrap_or("");
    base.eq_ignore_ascii_case(EXTENSION_INSTALL_URL_V1)
        || base.eq_ignore_ascii_case(EXTENSION_INSTALL_URL_SHORT)
}

/// 解析并严格校验拓展安装深度链接。
pub fn parse_extension_install_url(raw_url: &str) -> anyhow::Result<ExtensionInstallLink> {
    let trimmed = raw_url.trim();
    if !is_extension_install_url(trimmed) {
        bail!("不是有效的 Codex++ 拓展安装链接");
    }
    let parsed = reqwest::Url::parse(trimmed).context("拓展安装链接格式无效")?;
    let mut repo = String::new();
    let mut id = String::new();
    let mut channel = String::new();
    let mut source = String::new();

    for (key, value) in parsed.query_pairs() {
        let value = value.trim();
        match key.as_ref() {
            "repo" => repo = normalize_repo(value),
            "id" => id = value.to_string(),
            "channel" => channel = value.to_ascii_lowercase(),
            "source" => source = value.chars().take(64).collect(),
            _ => {}
        }
    }

    if !repo.is_empty() {
        validate_repo_slug(&repo)?;
    }
    if !id.is_empty() {
        validate_extension_id(&id)?;
    }
    if repo.is_empty() && id.is_empty() {
        bail!("拓展安装链接缺少 repo 或 id 参数");
    }
    let channel = match channel.as_str() {
        "curated" | "official" | "community" => channel,
        _ => String::new(),
    };

    Ok(ExtensionInstallLink {
        repo,
        id,
        channel,
        source,
    })
}

fn normalize_repo(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_start_matches("https://github.com/")
        .trim_start_matches("http://github.com/")
        .trim_end_matches(".git")
        .trim_matches('/');
    trimmed.to_string()
}

fn validate_repo_slug(repo: &str) -> anyhow::Result<()> {
    let parts: Vec<&str> = repo.split('/').collect();
    let valid = parts.len() == 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && *part != "."
                && *part != ".."
                && part.len() <= 100
                && part
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        });
    if !valid {
        bail!("仓库地址无效：{repo}");
    }
    Ok(())
}

pub fn pending_file_path_in(state_dir: &Path) -> PathBuf {
    state_dir.join(PENDING_FILE_NAME)
}

fn read_pending_links(path: &Path) -> anyhow::Result<VecDeque<ExtensionInstallLink>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(VecDeque::new()),
        Err(error) => return Err(error).context("无法读取待确认拓展安装链接"),
    };
    // 旧版只保存一条。单条仍用原格式，连续唤起时才写成队列。
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Pending {
        Queue(VecDeque<ExtensionInstallLink>),
        Single(ExtensionInstallLink),
    }
    Ok(match serde_json::from_slice(&bytes).context("待确认拓展安装链接内容无效")? {
        Pending::Queue(links) => links,
        Pending::Single(link) => VecDeque::from([link]),
    })
}

fn write_pending_links(path: &Path, links: &VecDeque<ExtensionInstallLink>) -> anyhow::Result<()> {
    let bytes = match links.len() {
        0 => return std::fs::remove_file(path).context("无法移除待确认拓展安装链接，请稍后重试"),
        1 => serde_json::to_vec_pretty(&links[0])?,
        _ => serde_json::to_vec_pretty(links)?,
    };
    crate::settings::atomic_write(path, &bytes)
}

pub fn save_pending_extension_install_in(
    state_dir: &Path,
    raw_url: &str,
) -> anyhow::Result<ExtensionInstallLink> {
    let link = parse_extension_install_url(raw_url)?;
    let _guard = lock_file(&state_dir.join("pending-extension-install.lock"))?;
    let path = pending_file_path_in(state_dir);
    let mut links = read_pending_links(&path)?;
    links.push_back(link.clone());
    write_pending_links(&path, &links)?;
    Ok(link)
}

pub fn take_pending_extension_install_in(
    state_dir: &Path,
) -> anyhow::Result<Option<ExtensionInstallLink>> {
    let path = pending_file_path_in(state_dir);
    if !path.try_exists()? {
        return Ok(None);
    }
    let _guard = lock_file(&state_dir.join("pending-extension-install.lock"))?;
    let mut links = read_pending_links(&path)?;
    let Some(link) = links.pop_front() else {
        return Ok(None);
    };
    // 只有成功移除队首后才交付给调用方。失败时原请求仍在，可重试。
    write_pending_links(&path, &links)?;
    if !link.repo.is_empty() {
        validate_repo_slug(&link.repo)?;
    }
    if !link.id.is_empty() {
        validate_extension_id(&link.id)?;
    }
    if link.repo.is_empty() && link.id.is_empty() {
        return Ok(None);
    }
    Ok(Some(link))
}

pub fn save_pending_extension_install_from_url(
    raw_url: &str,
) -> anyhow::Result<ExtensionInstallLink> {
    let state_dir = crate::paths::default_app_state_dir();
    save_pending_extension_install_in(&state_dir, raw_url)
}

pub fn take_pending_extension_install() -> anyhow::Result<Option<ExtensionInstallLink>> {
    let state_dir = crate::paths::default_app_state_dir();
    take_pending_extension_install_in(&state_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_repo_and_curated_urls() {
        let link = parse_extension_install_url(
            "codexplusplus://v1/extension/install?repo=BigPizzaV3/codexpp-request-toasts&source=web-plaza",
        )
        .unwrap();
        assert_eq!(link.repo, "BigPizzaV3/codexpp-request-toasts");
        assert_eq!(link.id, "");
        assert_eq!(link.source, "web-plaza");

        let curated = parse_extension_install_url(
            "codexplusplus://extension/install?id=usage-statusline&channel=curated",
        )
        .unwrap();
        assert_eq!(curated.id, "usage-statusline");
        assert_eq!(curated.channel, "curated");
    }

    #[test]
    fn rejects_invalid_or_traversal_urls() {
        assert!(parse_extension_install_url("codexplusplus://v1/import/provider?name=a").is_err());
        assert!(parse_extension_install_url("codexplusplus://v1/extension/install").is_err());
        assert!(parse_extension_install_url("codexplusplus://v1/extension/install?repo=../evil").is_err());
        assert!(parse_extension_install_url("codexplusplus://v1/extension/install?id=../bad").is_err());
    }

    #[test]
    fn queued_links_are_claimed_in_order_and_only_once() {
        let dir = tempfile::tempdir().unwrap();
        for id in ["first", "second", "third"] {
            save_pending_extension_install_in(dir.path(), &format!("{EXTENSION_INSTALL_URL_V1}?id={id}")).unwrap();
        }
        assert_eq!(take_pending_extension_install_in(dir.path()).unwrap().unwrap().id, "first");
        let mut claims: Vec<_> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4).map(|_| scope.spawn(|| {
                take_pending_extension_install_in(dir.path()).unwrap().map(|link| link.id)
            })).collect();
            workers.into_iter().filter_map(|worker| worker.join().unwrap()).collect()
        });
        claims.sort();
        assert_eq!(claims, ["second", "third"]);
        assert!(!pending_file_path_in(dir.path()).exists());
    }

    #[cfg(unix)]
    #[test]
    fn failed_removal_does_not_deliver_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let link = save_pending_extension_install_in(dir.path(), &format!("{EXTENSION_INSTALL_URL_V1}?id=retry")).unwrap();
        let original = std::fs::metadata(dir.path()).unwrap().permissions();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let attempt = take_pending_extension_install_in(dir.path());
        std::fs::set_permissions(dir.path(), original).unwrap();
        // root 可在只读目录成功移除；两种情况下都只能交付一次。
        let retry = take_pending_extension_install_in(dir.path()).unwrap();
        if attempt.is_err() {
            assert_eq!(retry, Some(link));
        } else {
            assert_eq!(attempt.unwrap(), Some(link));
            assert!(retry.is_none());
        }
    }

    #[test]
    fn save_and_take_round_trips_once() {
        let dir = tempfile::tempdir().unwrap();
        let saved = save_pending_extension_install_in(
            dir.path(),
            "codexplusplus://v1/extension/install?repo=alice/codexpp-demo",
        )
        .unwrap();
        assert_eq!(saved.repo, "alice/codexpp-demo");
        let taken = take_pending_extension_install_in(dir.path()).unwrap();
        assert_eq!(taken, Some(saved));
        // 消费一次后即清除，不会重复弹窗。
        assert_eq!(take_pending_extension_install_in(dir.path()).unwrap(), None);
    }
}
