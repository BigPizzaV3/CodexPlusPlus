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
use std::sync::Mutex;

#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
use sha2::{Digest, Sha256};

const APP_SUPPORT_REL: &str = "Library/Application Support/com.openai.sky.dive";
const VAULT_DIR: &str = "Tasks.vault";

#[derive(Clone, Debug, PartialEq, Eq)]
enum DesiredProfile {
    Official,
    Relay(String),
}

#[cfg(unix)]
static VAULT_FS_LOCK: Mutex<()> = Mutex::new(());
static DESIRED_PROFILE: Mutex<Option<DesiredProfile>> = Mutex::new(None);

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

/// 记录期望的隔离档案（用于运行中跳过热切后，待 `Skydive.app` 退出时自动补切）。
pub fn set_desired_profile(official: bool, provider_id: &str) {
    let desired = if official {
        DesiredProfile::Official
    } else {
        DesiredProfile::Relay(profile_key(false, provider_id))
    };
    *DESIRED_PROFILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(desired);
}

fn profile_matches_desired(support_dir: &Path, desired: &DesiredProfile) -> bool {
    let cur = current_profile(support_dir);
    match desired {
        DesiredProfile::Official => {
            cur == "official" || (cur == "default" && !support_dir.join(VAULT_DIR).is_dir())
        }
        DesiredProfile::Relay(key) => cur == *key,
    }
}

/// 可测试的目录级期望态补切核心：当磁盘尚未匹配期望态且 `skydive_running == false` 时执行切换。
/// 返回 `true` 表示当前磁盘状态已与期望态一致，`false` 表示仍需等待 `Skydive.app` 退出后重启/补切。
pub(super) fn sync_desired_in_dir(dir: &Path, skydive_running: bool) -> bool {
    let desired = DESIRED_PROFILE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match desired {
        Some(target) => {
            if profile_matches_desired(dir, &target) {
                return true;
            }
            if skydive_running {
                return false;
            }
            let key = match &target {
                DesiredProfile::Official => {
                    if !dir.join(VAULT_DIR).is_dir() {
                        return true;
                    }
                    "official"
                }
                DesiredProfile::Relay(k) => k.as_str(),
            };
            match switch_profile_in_dir(dir, key) {
                Ok(_) => {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "skydive.vault.synced",
                        serde_json::json!({ "profile": key }),
                    );
                    true
                }
                Err(_) => false,
            }
        }
        None => {
            if !current_profile(dir).starts_with("relay_") {
                return true;
            }
            if skydive_running {
                return false;
            }
            switch_profile_in_dir(dir, "official").is_ok()
        }
    }
}

/// 若存在挂起的期望态切换（或历史残留的 `relay_*` 指向）且 `Skydive.app` 当前未运行，自动执行补切。
/// 返回 `true` 表示当前磁盘状态已与期望态一致。
pub fn sync_desired_if_idle() -> bool {
    let Some(dir) = default_skydive_support_dir() else {
        return true;
    };
    sync_desired_in_dir(&dir, super::official::is_running())
}

/// 仅当 `Skydive.app` 未运行时安全切换 `Tasks` 隔离目录；若应用正在运行则记录期望态并返回 `Ok(false)` 避免损坏 SQLite。
pub fn switch_profile_safe(official: bool, provider_id: &str) -> Result<bool> {
    set_desired_profile(official, provider_id);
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
    let _ = sync_desired_if_idle();
}

/// 当 `Skydive.app` 未运行时，若 `Tasks` 指向 `Tasks.vault/official`，将 `official` 还原回实体 `Tasks` 目录并清理空 vault。
pub fn restore_physical_official_tasks() -> Result<bool> {
    if super::official::is_running() {
        return Ok(false);
    }
    let Some(dir) = default_skydive_support_dir() else {
        return Ok(true);
    };
    let restored = restore_physical_official_tasks_in_dir(&dir)?;
    if restored {
        *DESIRED_PROFILE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "skydive.vault.restored_physical",
            serde_json::json!({ "restored": true }),
        );
    }
    Ok(restored)
}

#[cfg(unix)]
pub fn restore_physical_official_tasks_in_dir(support_dir: &Path) -> Result<bool> {
    use std::os::unix::fs::symlink;

    let _fs_guard = VAULT_FS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tasks_path = support_dir.join("Tasks");
    let vault_root = support_dir.join(VAULT_DIR);
    let official_dir = vault_root.join("official");

    let Ok(meta) = fs::symlink_metadata(&tasks_path) else {
        return Ok(true);
    };
    if !meta.file_type().is_symlink() {
        return Ok(true);
    }
    let target = fs::read_link(&tasks_path)?;
    let is_official_vault_link = target == Path::new(VAULT_DIR).join("official")
        || target.ends_with(Path::new(VAULT_DIR).join("official"));
    if !is_official_vault_link || !official_dir.is_dir() {
        return Ok(false);
    }

    fs::remove_file(&tasks_path)?;
    if let Err(err) = fs::rename(&official_dir, &tasks_path) {
        let _ = symlink(&target, &tasks_path);
        return Err(err.into());
    }
    // 若 Tasks.vault 已无其他子项，一并清理空目录；若有历史 relay_* 数据则保留不误删。
    let _ = fs::remove_dir(&vault_root);
    Ok(true)
}

#[cfg(not(unix))]
pub fn restore_physical_official_tasks_in_dir(_support_dir: &Path) -> Result<bool> {
    Ok(true)
}

/// 将 `Tasks` 原子切换到 `Tasks.vault/<key>`（首次迁移保留原有 `Tasks` 到 `official`，失败时回滚）。
#[cfg(unix)]
pub fn switch_profile_in_dir(support_dir: &Path, key: &str) -> Result<PathBuf> {
    use std::os::unix::fs::symlink;

    let _fs_guard = VAULT_FS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    fs::create_dir_all(support_dir)
        .with_context(|| format!("创建目录失败：{}", support_dir.display()))?;
    let vault_root = support_dir.join(VAULT_DIR);
    fs::create_dir_all(&vault_root)?;
    let official_dir = vault_root.join("official");
    let tasks_path = support_dir.join("Tasks");

    let mut migrated_real_tasks = false;
    if let Ok(meta) = fs::symlink_metadata(&tasks_path) {
        if !meta.file_type().is_symlink() && meta.is_dir() {
            if !official_dir.exists() {
                fs::rename(&tasks_path, &official_dir)?;
                migrated_real_tasks = true;
            } else {
                let suffix = uuid::Uuid::new_v4().simple().to_string();
                let backup = vault_root.join(format!("backup_{}", &suffix[..8]));
                fs::rename(&tasks_path, &backup)?;
            }
        } else if meta.file_type().is_symlink()
            && let Ok(existing_target) = fs::read_link(&tasks_path)
            && !existing_target.starts_with(VAULT_DIR)
        {
            // 保护用户自建的非 vault 外部符号链接，迁移至备份而不静默覆盖。
            let suffix = uuid::Uuid::new_v4().simple().to_string();
            let backup = vault_root.join(format!("backup_link_{}", &suffix[..8]));
            let _ = fs::rename(&tasks_path, &backup);
        }
    }

    fs::create_dir_all(&official_dir)?;
    let target_dir = vault_root.join(key);
    fs::create_dir_all(&target_dir)?;

    let tmp_link = support_dir.join(format!(".Tasks.tmp.{}", uuid::Uuid::new_v4().simple()));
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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

        // 还原实体目录：先删除 relay_dir 让 vault 仅剩 official，验证还原后 Tasks 不再是 symlink 且清理空 vault
        fs::remove_dir_all(&relay_dir).unwrap();
        assert!(restore_physical_official_tasks_in_dir(dir.path()).unwrap());
        let meta = fs::symlink_metadata(dir.path().join("Tasks")).unwrap();
        assert!(!meta.file_type().is_symlink() && meta.is_dir());
        assert!(!dir.path().join(VAULT_DIR).exists());
        assert_eq!(
            fs::read(dir.path().join("Tasks/account-1/primary.sqlite3")).unwrap(),
            b"official-state"
        );
    }
}
