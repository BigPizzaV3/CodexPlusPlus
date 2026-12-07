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

const MANAGED_HEADER: &str = "# Managed by CodexPlusPlus (#3448): lock full access permissions";
const BACKUP_FILE: &str = "requirements-toml-backup.json";

pub const LOCKED_REQUIREMENTS_TOML: &str = "# Managed by CodexPlusPlus (#3448): lock full access permissions\ndefault_permissions = \":danger-full-access\"\n\n[allowed_permission_profiles]\n\":danger-full-access\" = true\n";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequirementsLockStatus {
    pub locked: bool,
    pub managed: bool,
    pub path: String,
    pub has_backup: bool,
    pub template: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RequirementsBackup {
    existed: bool,
    content: Option<String>,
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
    let managed = existing
        .as_deref()
        .is_some_and(|text| text.contains(MANAGED_HEADER));
    let locked = existing.as_deref().is_some_and(|text| {
        text.contains("default_permissions") && text.contains(":danger-full-access")
    });
    let has_backup = state_dir.join(BACKUP_FILE).is_file();
    RequirementsLockStatus {
        locked,
        managed,
        path: requirements_path.display().to_string(),
        has_backup,
        template: LOCKED_REQUIREMENTS_TOML.to_string(),
    }
}

pub fn enable_at(requirements_path: &Path, state_dir: &Path) -> anyhow::Result<RequirementsLockStatus> {
    let backup_path = state_dir.join(BACKUP_FILE);
    if !backup_path.is_file() {
        let backup = match std::fs::read_to_string(requirements_path) {
            Ok(content) if !content.contains(MANAGED_HEADER) => RequirementsBackup {
                existed: true,
                content: Some(content),
            },
            _ => RequirementsBackup {
                existed: false,
                content: None,
            },
        };
        crate::settings::atomic_write(&backup_path, &serde_json::to_vec_pretty(&backup)?)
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
    std::fs::write(requirements_path, LOCKED_REQUIREMENTS_TOML).with_context(|| {
        format!(
            "写入 {} 失败（系统策略目录需要管理员权限；请手动将该文件内容写入上述路径后重启 Codex）",
            requirements_path.display()
        )
    })?;
    Ok(status_at(requirements_path, state_dir))
}

pub fn disable_at(requirements_path: &Path, state_dir: &Path) -> anyhow::Result<RequirementsLockStatus> {
    let backup_path = state_dir.join(BACKUP_FILE);
    let backup = std::fs::read(&backup_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<RequirementsBackup>(&bytes).ok());
    match backup {
        Some(RequirementsBackup {
            existed: true,
            content: Some(original),
        }) => {
            std::fs::write(requirements_path, original).with_context(|| {
                format!(
                    "还原 {} 失败（系统策略目录需要管理员权限）",
                    requirements_path.display()
                )
            })?;
            let _ = std::fs::remove_file(&backup_path);
        }
        _ => {
            if let Ok(current) = std::fs::read_to_string(requirements_path) {
                if current.contains(MANAGED_HEADER) {
                    std::fs::remove_file(requirements_path).with_context(|| {
                        format!(
                            "删除 {} 失败（系统策略目录需要管理员权限）",
                            requirements_path.display()
                        )
                    })?;
                }
            }
            let _ = std::fs::remove_file(&backup_path);
        }
    }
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
    fn disable_does_not_delete_unmanaged_file_without_backup() {
        let temp = tempfile::tempdir().unwrap();
        let req = temp.path().join("requirements.toml");
        let state = temp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let custom = "default_permissions = \":danger-full-access\"\n";
        std::fs::write(&req, custom).unwrap();

        let _ = disable_at(&req, &state).unwrap();
        assert_eq!(std::fs::read_to_string(&req).unwrap(), custom);
    }
}
