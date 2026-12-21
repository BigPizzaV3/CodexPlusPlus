//! Skydive `Tasks` 目录双态隔离（`Tasks.vault/official` <-> `Tasks.vault/relay_<hash>`）。
//!
//! 官方 Skydive.app 在连接时上传 `~/Library/Application Support/com.openai.sky.dive/Tasks`
//! 里的状态快照与 revision。切换至第三方中转和切回官方 OpenAI 时分别指向独立目录，
//! 避免本地状态 revision 漂移导致官方会话被拒；不触碰 Keychain 登录态。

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
    format!("relay_{:02x}{:02x}{:02x}{:02x}", digest[0], digest[1], digest[2], digest[3])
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

/// 将 `Tasks` 原子切换到 `Tasks.vault/<key>`（首次迁移时保留原有 `Tasks` 到 `official`）。
#[cfg(unix)]
pub fn switch_profile_in_dir(support_dir: &Path, key: &str) -> Result<PathBuf> {
    use std::os::unix::fs::symlink;

    fs::create_dir_all(support_dir)
        .with_context(|| format!("创建目录失败：{}", support_dir.display()))?;
    let vault_root = support_dir.join(VAULT_DIR);
    fs::create_dir_all(&vault_root)?;
    let official_dir = vault_root.join("official");
    let tasks_path = support_dir.join("Tasks");

    if let Ok(meta) = fs::symlink_metadata(&tasks_path)
        && !meta.file_type().is_symlink()
        && meta.is_dir()
    {
        if !official_dir.exists() {
            fs::rename(&tasks_path, &official_dir)?;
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
    symlink(&rel, &tmp_link)?;
    fs::rename(&tmp_link, &tasks_path)?;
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

        // 切回 official 时原有状态完整存在。
        switch_profile_in_dir(dir.path(), "official").unwrap();
        assert_eq!(current_profile(dir.path()), "official");
        assert_eq!(
            fs::read(dir.path().join("Tasks/account-1/primary.sqlite3")).unwrap(),
            b"official-state"
        );
    }
}
