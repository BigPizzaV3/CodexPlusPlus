use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};

use super::{SettingsStore, atomic_write_secret, lock_json_file, serialize_settings_bounded};
use crate::paths;

// 自定义设置路径可能通过 ..、目录链接或硬链接与另一份配置重合。
// 锁文件也要一并核对，否则同一次恢复可能在第二次加锁时永久等待自己。
pub(crate) fn ensure_distinct_files(paths: &[PathBuf]) -> anyhow::Result<()> {
    let mut existing = std::collections::HashSet::new();
    let mut missing = std::collections::HashSet::new();
    for path in paths {
        // 目录不能与普通文件共用锁。沿用发布阶段的类型校验和失败备份流程。
        if path.is_dir() {
            continue;
        }
        let unique = if path.try_exists()? {
            ensure!(path.is_file(), "配置路径不是普通文件：{}", path.display());
            let file = fs::File::open(path)?;
            existing.insert(crate::codex_sqlite::opened_file_identity(&file)?)
        } else {
            ensure!(!path.is_symlink(), "无法写入失效的链接：{}", path.display());
            let parent = path.parent().context("配置路径缺少父目录")?;
            if !parent.try_exists()? {
                continue;
            }
            let name = path.file_name().context("配置路径缺少文件名")?;
            #[cfg(any(windows, target_os = "macos"))]
            let name = name.to_ascii_lowercase();
            missing.insert(fs::canonicalize(parent)?.join(name))
        };
        ensure!(unique, "本机配置文件或写锁路径冲突：{}", path.display());
    }
    Ok(())
}

impl SettingsStore {
    /// 导出包含顶层备份元数据，不能覆盖设置本身、路径指针或正在用的写锁。
    pub fn export_backup(&self, target: &Path, contents: &[u8]) -> anyhow::Result<()> {
        let _write = self.write_lock()?;
        fs::create_dir_all(target.parent().context("备份路径缺少父目录")?)?;
        let mut files = vec![
            self.path.clone(),
            self.path.with_extension("json.lock"),
            self.path.with_extension("json.publish.lock"),
            target.to_path_buf(),
        ];
        if self.follows_default && paths::state_dir_override().is_none() {
            files.push(paths::settings_path_pointer_path());
        }
        ensure_distinct_files(&files).context("备份请另选文件，不能覆盖当前配置或配置路径指针")?;
        atomic_write_secret(target, contents)
    }

    /// 普通保存与迁移均先锁定原路径，再核对当前指针。指针生效前持有目标锁，
    /// 让等待旧路径的写入得到冲突，让新路径的写入从完整快照开始。
    pub fn relocate(&self, path: Option<&Path>) -> anyhow::Result<()> {
        ensure!(
            self.follows_default && paths::state_dir_override().is_none(),
            "多开实例使用独立的状态目录，不支持修改配置文件路径；请在主实例中修改"
        );
        let target = path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| paths::default_app_state_dir().join("settings.json"));
        ensure!(target.is_absolute(), "配置文件路径必须是绝对路径");
        let _source = self.write_lock()?;
        if self.path == target {
            return Ok(paths::set_settings_path_pointer(path)?);
        }
        let source_lock = self.path.with_extension("json.lock");
        let target_lock = target.with_extension("json.lock");
        let mut files = vec![
            self.path.clone(),
            target.clone(),
            paths::settings_path_pointer_path(),
            source_lock.clone(),
            self.path.with_extension("json.publish.lock"),
        ];
        if source_lock != target_lock {
            files.push(target_lock.clone());
            files.push(target.with_extension("json.publish.lock"));
        }
        fs::create_dir_all(target.parent().context("配置目标缺少父目录")?)?;
        ensure_distinct_files(&files)?;
        let _destination = (source_lock != target_lock)
            .then(|| lock_json_file(&target))
            .transpose()?;
        let original = self.snapshot_raw_bytes()?;
        let bytes = match &original {
            Some(bytes) => {
                self.parse_contents(std::str::from_utf8(bytes)?)?;
                bytes.as_slice()
            }
            None if path.is_some() => &serialize_settings_bounded(&self.load()?)?,
            None => anyhow::bail!("未找到当前配置文件，已停止恢复默认路径"),
        };
        publish_location(&target, bytes, path.is_none(), || {
            self.ensure_current_path()?;
            ensure!(
                self.snapshot_raw_bytes()? == original,
                "settings_revision_conflict：迁移时原设置已更新，请重试"
            );
            paths::set_settings_path_pointer(path).context("保存配置路径失败")
        })
    }
}

fn publish_location(
    target: &Path,
    contents: &[u8],
    restore_default: bool,
    commit: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    ensure!(!target.is_symlink(), "配置目标不能为符号链接");
    let backup = if target.try_exists()? {
        ensure!(
            restore_default,
            "目标配置文件已存在，为避免覆盖文件请先选择新路径"
        );
        ensure!(target.is_file(), "默认配置路径不是文件");
        let backup = target.with_file_name(format!(
            "settings.json.before-reset-{}.bak",
            uuid::Uuid::new_v4()
        ));
        fs::rename(target, &backup).context("备份默认位置的旧配置失败")?;
        Some(backup)
    } else {
        None
    };
    // 指针发布前目标必须是完整的私密文件。硬链接只在目标仍空闲时创建，
    // 正在选择路径的用户或外部编辑器若抢先写入，不能把新文件替换掉。
    let staged = target.with_file_name(format!(".settings-{}.tmp", uuid::Uuid::new_v4()));
    let write = atomic_write_secret(&staged, contents).and_then(|()| {
        let result = fs::hard_link(&staged, target).context("无法在目标位置安全创建配置文件");
        let _ = fs::remove_file(&staged);
        result
    });
    let written = write.is_ok();
    if let Err(error) = write.and_then(|()| commit()) {
        if written {
            ensure!(
                fs::read(target)? == contents,
                "配置路径切换失败：{error:#}；目标已被其他程序修改，已保留现场"
            );
            fs::remove_file(target)?;
        }
        if let Some(backup) = backup {
            ensure!(
                !target.try_exists()?,
                "目标已被占用，请检查 {}",
                backup.display()
            );
            fs::rename(&backup, target).with_context(|| {
                format!(
                    "写入失败（{error}），恢复旧配置失败，请检查 {}",
                    backup.display()
                )
            })?;
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exporting_a_backup_preserves_the_active_file_and_its_locks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = SettingsStore::new(path.clone());
        store.save(&store.load().unwrap()).unwrap();
        let previous = fs::read(&path).unwrap();
        let alias = dir.path().join("other.json");
        fs::hard_link(&path, &alias).unwrap();
        for target in [
            path.clone(),
            alias,
            dir.path().join("sub/../settings.json"),
            path.with_extension("json.lock"),
            path.with_extension("json.publish.lock"),
        ] {
            assert!(store.export_backup(&target, b"backup").is_err());
            assert_eq!(fs::read(&path).unwrap(), previous);
        }
        let backup = dir.path().join("backup.json");
        store
            .export_backup(&backup, br#"{"settings":{"relayProfiles":[]}}"#)
            .unwrap();
        let error = SettingsStore::new(backup).load().unwrap_err();
        assert!(error.to_string().contains("导入配置"));
    }

    #[test]
    fn failed_pointer_write_reverts_only_the_file_we_created() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        for prior in [None, Some(b"old")] {
            if let Some(bytes) = prior {
                fs::write(&target, bytes).unwrap();
            }
            let result = publish_location(&target, b"next", true, || {
                assert_eq!(fs::read(&target)?, b"next");
                anyhow::bail!("pointer unavailable")
            });
            assert!(result.is_err());
            assert_eq!(fs::read(&target).ok(), prior.map(|v| v.to_vec()));
        }
        assert!(publish_location(&target, b"next", false, || Ok(())).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert!(
            publish_location(&target, b"next", true, || {
                fs::write(&target, b"third party")?;
                anyhow::bail!("pointer unavailable")
            })
            .is_err()
        );
        assert_eq!(fs::read(target).unwrap(), b"third party");
    }

    #[test]
    fn a_writer_bound_to_a_previous_default_location_reports_a_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("previous.json");
        let previous = SettingsStore {
            path: path.clone(),
            follows_default: true,
        };
        let error = previous.save(&previous.load().unwrap()).unwrap_err();
        assert!(error.to_string().contains("settings_revision_conflict"));
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn default_settings_reset_preserves_private_backup_and_replacement() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("settings.json");
        let previous = br#"{"previous":true}"#;
        let current = br#"{"current":true}"#;
        publish_location(&target, previous, true, || Ok(())).unwrap();
        publish_location(&target, current, true, || Ok(())).unwrap();
        let backup = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "bak"))
            .unwrap();
        for (file, expected) in [
            (&target, current.as_slice()),
            (&backup, previous.as_slice()),
        ] {
            assert_eq!(fs::read(file).unwrap(), expected);
            assert_eq!(
                fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
