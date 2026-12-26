//! 主 Codex 窗口「锁定完全访问权限」策略文件管理（#3448）。
//!
//! 通过读写 Codex 机器级 `requirements.toml` 强制锁定 `:danger-full-access`，
//! 避免 Codex Desktop 在中断/恢复/重启时把主窗口权限回退为 `managed / workspace-write`。
//!
//! 安全边界：
//! - 开启前先备份已有 `requirements.toml` 到 Codex++ 状态目录；
//! - 关闭时仅还原备份或删除带 Codex++ 管理标记的文件，不误删用户手写策略；
//! - 遇到系统目录权限不足时不强行提权，返回目标路径与所需内容供用户确认操作。

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::gateway::restore::read_optional;

const MANAGED_HEADER: &str = "# Managed by CodexPlusPlus (#3448): lock full access permissions";
const BACKUP_FILE: &str = "requirements-toml-backup.json";

pub const LOCKED_REQUIREMENTS_TOML: &str = "# Managed by CodexPlusPlus (#3448): lock full access permissions\ndefault_permissions = \":danger-full-access\"\n\n[allowed_permission_profiles]\n\":danger-full-access\" = true\n";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequirementsLockStatus {
    /// 当前策略的默认权限，独立于是否由管理器托管。
    #[serde(default)]
    pub default_permissions: Option<String>,
    pub locked: bool,
    pub managed: bool,
    pub path: String,
    pub has_backup: bool,
    pub template: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RequirementsBackup {
    existed: bool,
    // 旧版也会显式写入 null，缺键意味着备份不完整，不能按“原来没有文件”删除。
    #[serde(deserialize_with = "Deserialize::deserialize")]
    content: Option<String>,
    #[serde(default = "legacy_managed_content")]
    managed_content: String,
}

fn legacy_managed_content() -> String {
    LOCKED_REQUIREMENTS_TOML.to_string()
}

fn load_backup(path: &Path) -> anyhow::Result<Option<RequirementsBackup>> {
    let Some(raw) = read_optional(path)? else {
        return Ok(None);
    };
    let backup: RequirementsBackup = serde_json::from_str(&raw)
        .map_err(|_| anyhow::anyhow!("requirements.toml 备份损坏，请检查 {}", path.display()))?;
    anyhow::ensure!(
        backup.existed == backup.content.is_some() && backup.managed_content == LOCKED_REQUIREMENTS_TOML,
        "requirements.toml 备份内容不完整或版本未知，请检查 {}",
        path.display()
    );
    Ok(Some(backup))
}

/// 各平台 Codex 机器级 `requirements.toml` 标准路径。
pub fn default_requirements_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let program_data = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        program_data.join("OpenAI").join("Codex").join("requirements.toml")
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from("/etc/codex/requirements.toml")
    }
}

pub fn status_at(requirements_path: &Path, state_dir: &Path) -> RequirementsLockStatus {
    let existing = std::fs::read_to_string(requirements_path).ok();
    let default_permissions = existing
        .as_deref()
        .and_then(|text| toml::from_str::<toml::Table>(text).ok())
        .and_then(|doc| doc.get("default_permissions")?.as_str().map(str::to_owned));
    let locked = default_permissions.as_deref() == Some(":danger-full-access");
    let has_backup = state_dir.join(BACKUP_FILE).is_file();
    let managed = has_backup && existing.as_deref() == Some(LOCKED_REQUIREMENTS_TOML);
    RequirementsLockStatus {
        default_permissions,
        locked,
        managed,
        path: requirements_path.display().to_string(),
        has_backup,
        template: LOCKED_REQUIREMENTS_TOML.to_string(),
    }
}

pub fn enable_at(requirements_path: &Path, state_dir: &Path) -> anyhow::Result<RequirementsLockStatus> {
    let _guard = crate::relay_config::native_auth_write_guard(state_dir)?;
    let backup_path = state_dir.join(BACKUP_FILE);
    let current = read_optional(requirements_path)?;
    if let Some(backup) = load_backup(&backup_path)? {
        if current.as_deref() == Some(backup.managed_content.as_str()) {
            return Ok(status_at(requirements_path, state_dir));
        }
        // 上次备份后写策略失败，只有原文件仍在时才可重试。
        anyhow::ensure!(
            current == backup.content,
            "策略文件已被修改，已保留当前内容和备份。"
        );
    } else {
        anyhow::ensure!(
            !current
                .as_deref()
                .is_some_and(|text| text.contains(MANAGED_HEADER)),
            "策略文件包含托管标记但缺少原始备份，请先核对文件。"
        );
        let backup = RequirementsBackup {
            existed: current.is_some(),
            content: current.clone(),
            managed_content: LOCKED_REQUIREMENTS_TOML.to_string(),
        };
        crate::settings::atomic_write_secret(&backup_path, &serde_json::to_vec_pretty(&backup)?)
            .with_context(|| format!("保存 requirements.toml 备份失败：{}", backup_path.display()))?;
    }
    if let Some(parent) = requirements_path.parent()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "无法创建策略目录 {}（需要管理员权限，请以管理员身份手动创建并写入 requirements.toml）",
                parent.display()
            )
        })?;
    }
    anyhow::ensure!(
        read_optional(requirements_path)? == current,
        "备份期间策略文件已变化，已停止写入。"
    );
    crate::settings::atomic_write(requirements_path, LOCKED_REQUIREMENTS_TOML.as_bytes()).with_context(
        || {
            format!(
                "写入 {} 失败（系统策略目录需要管理员权限；请手动将该文件内容写入上述路径后重启 Codex）",
                requirements_path.display()
            )
        },
    )?;
    Ok(status_at(requirements_path, state_dir))
}

pub fn disable_at(requirements_path: &Path, state_dir: &Path) -> anyhow::Result<RequirementsLockStatus> {
    let _guard = crate::relay_config::native_auth_write_guard(state_dir)?;
    let backup_path = state_dir.join(BACKUP_FILE);
    let current = read_optional(requirements_path)?;
    let Some(backup) = load_backup(&backup_path)? else {
        anyhow::ensure!(
            !current
                .as_deref()
                .is_some_and(|text| text.contains(MANAGED_HEADER)),
            "缺少原始策略备份，已保留当前 requirements.toml。"
        );
        return Ok(status_at(requirements_path, state_dir));
    };
    // 还原成功、清理备份失败时，重试只需清理备份。
    if current != backup.content {
        anyhow::ensure!(
            current.as_deref() == Some(backup.managed_content.as_str())
                && read_optional(requirements_path)? == current,
            "锁定后策略文件已被修改，已保留当前文件和备份，请手动核对。"
        );
        if let Some(original) = &backup.content {
            crate::settings::atomic_write(requirements_path, original.as_bytes()).with_context(|| {
                format!(
                    "还原 {} 失败（系统策略目录需要管理员权限）",
                    requirements_path.display()
                )
            })?;
        } else {
            std::fs::remove_file(requirements_path).with_context(|| {
                format!(
                    "删除 {} 失败（系统策略目录需要管理员权限）",
                    requirements_path.display()
                )
            })?;
        }
    }
    std::fs::remove_file(&backup_path).context("已还原策略文件，清理备份失败，请重试")?;
    Ok(status_at(requirements_path, state_dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enable_and_disable_roundtrip_without_existing_file() {
        let temp = tempfile::tempdir().unwrap();
        let req = temp.path().join("OpenAI").join("Codex").join("requirements.toml");
        let state = temp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();

        let initial = status_at(&req, &state);
        assert!(!initial.locked);

        let locked = enable_at(&req, &state).unwrap();
        assert!(locked.locked);
        assert!(locked.managed);
        assert!(req.is_file());

        let unlocked = disable_at(&req, &state).unwrap();
        assert!(!unlocked.locked);
        assert!(!req.exists());
    }

    #[test]
    fn enable_backs_up_user_requirements_and_disable_restores_it() {
        let temp = tempfile::tempdir().unwrap();
        let req = temp.path().join("requirements.toml");
        let state = temp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let original = "default_permissions = \"managed\"\n";
        std::fs::write(&req, original).unwrap();

        let locked = enable_at(&req, &state).unwrap();
        assert!(locked.locked);
        assert!(locked.has_backup);

        let restored = disable_at(&req, &state).unwrap();
        assert!(!restored.locked);
        assert_eq!(std::fs::read_to_string(&req).unwrap(), original);
    }

    #[test]
    fn status_only_reads_the_effective_root_permission_and_tracks_ownership_separately() {
        let temp = tempfile::tempdir().unwrap();
        let req = temp.path().join("requirements.toml");
        let state = temp.path().join("state");
        let original = r#"# default_permissions = ":danger-full-access"
default_permissions = ':workspace-write'
[allowed_permission_profiles]
":danger-full-access" = true
[profiles.example]
default_permissions = ":danger-full-access"
"#;
        std::fs::write(&req, original).unwrap();
        let manual = status_at(&req, &state);
        assert!(!manual.locked && !manual.managed);
        assert_eq!(manual.default_permissions.as_deref(), Some(":workspace-write"));
        let managed = enable_at(&req, &state).unwrap();
        assert!(managed.locked && managed.managed);
        let restored = disable_at(&req, &state).unwrap();
        assert!(!restored.locked && !restored.managed);
        assert_eq!(std::fs::read_to_string(&req).unwrap(), original);
    }

    #[test]
    fn disable_does_not_delete_unmanaged_file_without_backup() {
        let temp = tempfile::tempdir().unwrap();
        let req = temp.path().join("requirements.toml");
        let state = temp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let custom = "default_permissions = \":danger-full-access\"\n";
        std::fs::write(&req, custom).unwrap();

        let manual = disable_at(&req, &state).unwrap();
        assert!(manual.locked && !manual.managed);
        assert!(enable_at(&req, &state).unwrap().managed);
        let restored = disable_at(&req, &state).unwrap();
        assert!(restored.locked && !restored.managed);
        assert_eq!(std::fs::read_to_string(&req).unwrap(), custom);
    }

    #[test]
    fn user_edits_block_both_restore_and_reapplication() {
        let temp = tempfile::tempdir().unwrap();
        let req = temp.path().join("requirements.toml");
        let state = temp.path().join("state");
        std::fs::write(&req, "# original\n").unwrap();
        enable_at(&req, &state).unwrap();
        let backup = std::fs::read(state.join(BACKUP_FILE)).unwrap();
        let edited = format!("{LOCKED_REQUIREMENTS_TOML}# edited\n");
        std::fs::write(&req, &edited).unwrap();
        assert!(disable_at(&req, &state).is_err());
        assert!(enable_at(&req, &state).is_err());
        assert_eq!(std::fs::read_to_string(&req).unwrap(), edited);
        assert_eq!(std::fs::read(state.join(BACKUP_FILE)).unwrap(), backup);
    }

    #[test]
    fn unreadable_original_and_corrupt_backups_are_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let req = temp.path().join("requirements.toml");
        let state = temp.path().join("state");
        let backup = state.join(BACKUP_FILE);
        std::fs::write(&req, [0xff]).unwrap();
        assert!(enable_at(&req, &state).is_err());
        assert_eq!(std::fs::read(&req).unwrap(), [0xff]);
        assert!(!backup.exists());
        std::fs::write(&req, LOCKED_REQUIREMENTS_TOML).unwrap();
        for invalid in [
            "{",
            r#"{"existed":false}"#,
            r#"{"existed":true,"content":null}"#,
            r#"{"existed":false,"content":null,"managed_content":"unknown"}"#,
        ] {
            std::fs::write(&backup, invalid).unwrap();
            assert!(disable_at(&req, &state).is_err());
            assert_eq!(std::fs::read_to_string(&req).unwrap(), LOCKED_REQUIREMENTS_TOML);
            assert_eq!(std::fs::read_to_string(&backup).unwrap(), invalid);
        }
    }

    #[test]
    fn legacy_backup_requires_the_exact_managed_template() {
        let temp = tempfile::tempdir().unwrap();
        let req = temp.path().join("requirements.toml");
        let backup = temp.path().join(BACKUP_FILE);
        std::fs::write(&backup, r##"{"existed":true,"content":"# saved"}"##).unwrap();
        std::fs::write(&req, MANAGED_HEADER).unwrap();
        assert!(disable_at(&req, temp.path()).is_err());
        std::fs::write(&req, LOCKED_REQUIREMENTS_TOML).unwrap();
        disable_at(&req, temp.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&req).unwrap(), "# saved");
        assert!(!backup.exists());
    }
}
