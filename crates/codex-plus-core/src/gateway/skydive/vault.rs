//! Skydive `Tasks` 目录双态隔离（`Tasks.vault/official` <-> `Tasks.vault/relay_<hash>`）。
//!
//! 官方 Skydive.app 在连接时上传 `~/Library/Application Support/com.openai.sky.dive/Tasks`
//! 里的状态快照与 revision。切换至第三方中转和切回官方 OpenAI 时分别指向独立目录，
//! 避免本地状态 revision 漂移导致官方会话被拒；不触碰 Keychain 登录态。
//! - 严格禁止在 `Skydive.app` 运行时热切 `Tasks` 符号链接，避免损坏正在打开的 SQLite WAL/SHM；
//! - 迁移失败时自动回滚原 `Tasks` 目录；
//! - 应用启动与卸载清理时若检测到残留的 `relay_*` 指向且 `Skydive.app` 未运行，自动恢复 `official`。

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

const APP_SUPPORT_REL: &str = "Library/Application Support/com.openai.sky.dive";
const VAULT_DIR: &str = "Tasks.vault";

pub fn default_skydive_support_dir() -> Option<PathBuf> {
    crate::user_dirs::BaseDirs::new().map(|dirs| dirs.home_dir().join(APP_SUPPORT_REL))
}

pub fn profile_key(official: bool, provider_id: &str) -> String {
    if official {
        return "official".to_string();
    }
    let digest = Sha256::digest(provider_id.as_bytes());
    format!(
        "relay_{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

pub fn current_profile(support_dir: &Path) -> String {
    let tasks = support_dir.join("Tasks");
    if let Ok(target) = fs::read_link(&tasks)
        && let Some(name) = target.file_name().and_then(|n| n.to_str())
    {
        return name.to_string();
    }
    "default".to_string()
}

/// 仅当 `Skydive.app` 未运行时安全切换 `Tasks` 隔离目录；若应用正在运行返回 `Ok(false)` 避免损坏 SQLite。
pub fn switch_profile_safe(official: bool, provider_id: &str) -> Result<bool> {
    if super::official::is_running() {
        return Ok(false);
    }
    let Some(dir) = default_skydive_support_dir() else {
        return Ok(false);
    };
    if official && !dir.join(VAULT_DIR).is_dir() {
        return Ok(true);
    }
    let key = profile_key(official, provider_id);
    switch_profile_in_dir(&dir, &key)?;
    Ok(true)
}

/// 启动与卸载自愈：若上次异常退出导致 `Tasks` 滞留在 `relay_*` 且 `Skydive.app` 未运行，自动切回 `official`。
pub fn recover_stale_relay_profile() {
    if super::official::is_running() {
        return;
    }
    let Some(dir) = default_skydive_support_dir() else {
        return;
    };
    if current_profile(&dir).starts_with("relay_") {
        let _ = switch_profile_in_dir(&dir, "official");
    }
}

/// 将 `Tasks` 原子切换到 `Tasks.vault/<key>`（首次迁移保留原有 `Tasks` 到 `official`，失败时回滚）。
#[cfg(unix)]
pub fn switch_profile_in_dir(support_dir: &Path, key: &str) -> Result<PathBuf> {
    use std::os::unix::fs::symlink;

    fs::create_dir_all(support_dir)
        .with_context(|| format!("创建目录失败：{}", support_dir.display()))?;
    let vault_root = support_dir.join(VAULT_DIR);
    fs::create_dir_all(&vault_root)?;
    let official_dir = vault_root.join("official");
    let tasks_path = support_dir.join("Tasks");

    let mut migrated_real_tasks = false;
    if let Ok(meta) = fs::symlink_metadata(&tasks_path)
        && !meta.file_type().is_symlink()
        && meta.is_dir()
    {
        if !official_dir.exists() {
            fs::rename(&tasks_path, &official_dir)?;
            migrated_real_tasks = true;
        } else {
            let backup = vault_root.join(format!("backup_{}", std::process::id()));
            fs::rename(&tasks_path, &backup)?;
        }
    }

    fs::create_dir_all(&official_dir)?;
    let target_dir = vault_root.join(key);
    fs::create_dir_all(&target_dir)?;

    let tmp_link = support_dir.join(format!(".Tasks.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_link);
    let rel = Path::new(VAULT_DIR).join(key);
    if let Err(err) = symlink(&rel, &tmp_link).and_then(|()| fs::rename(&tmp_link, &tasks_path)) {
        let _ = fs::remove_file(&tmp_link);
        if migrated_real_tasks && !tasks_path.exists() && official_dir.exists() {
            let _ = fs::rename(&official_dir, &tasks_path);
        }
        return Err(err.into());
    }
    Ok(target_dir)
}

#[cfg(not(unix))]
pub fn switch_profile_in_dir(support_dir: &Path, _key: &str) -> Result<PathBuf> {
    Ok(support_dir.join("Tasks"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn migrates_existing_tasks_into_official_and_switches_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("Tasks/account-1");
        fs::create_dir_all(&original).unwrap();
        fs::write(original.join("primary.sqlite3"), b"official-state").unwrap();

        let relay_key = profile_key(false, "provider-abc");
        let relay_dir = switch_profile_in_dir(dir.path(), &relay_key).unwrap();
        assert_eq!(current_profile(dir.path()), relay_key);
        assert!(relay_dir.is_dir());
        assert!(
            dir.path()
                .join("Tasks.vault/official/account-1/primary.sqlite3")
                .is_file()
        );

        switch_profile_in_dir(dir.path(), "official").unwrap();
        assert_eq!(current_profile(dir.path()), "official");
        assert_eq!(
            fs::read(dir.path().join("Tasks/account-1/primary.sqlite3")).unwrap(),
            b"official-state"
        );
    }
}
