use super::*;
use std::fs;

pub(super) fn stage_snapshot(source: &Path, directory: &Path, digest: [u8; 32]) -> anyhow::Result<PathBuf> {
    let source = source.canonicalize()?;
    let directory = directory.canonicalize()?;
    anyhow::ensure!(!directory.starts_with(&source), "不能将快照复制到原版本内");
    let staging = directory.join(format!(".codex-plus-snapshot-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&staging)?;
    let result = (|| -> anyhow::Result<()> {
        let mut total_bytes = 0_u64;
        copy_dir_all_inner(&source, &staging, true, true, true, 0, &mut total_bytes)?;
        anyhow::ensure!(skill_directory_digest(&staging)? == Some(digest), "复制期间 Skill 内容发生变化");
        Ok(())
    })();
    result.map_err(|error| retain_staging_context(error, &staging))?;
    Ok(staging)
}

impl SkillsState {
    pub(super) fn track_unified_restore(&mut self, id: &str, path: &Path, identity: SkillPathIdentity) -> anyhow::Result<()> {
        if let Some(primary) = self.instance_targets.get(id) {
            anyhow::ensure!(skill_path_identity(&primary.path)? == primary.identity, "原件位置已改变，请先重新统一版本");
            let record = self.instance_records.get_mut(id).and_then(|records| records.get_mut(&primary.path))
                .context("原件记录已改变，请先重新统一版本")?;
            record.managed_copies.retain(|copy| copy.path != path);
            record.managed_copies.push(SkillInstanceTarget { path: path.to_path_buf(), identity });
        }
        Ok(())
    }
}

impl SkillsManager {
    /// 手动快照只复制文件，不移动正在使用的安装，也不携带副本归属标记。
    pub fn backup_local_version(&self, id: &str, root: &str, revision: &str) -> anyhow::Result<()> {
        validate_skill_id(id)?;
        let _guard = skills_coordination();
        let mut state = self.load_state_checked_unlocked()?;
        self.ensure_skill_name_not_aliased(id, &state)?;
        let version = self.local_version(id, root)?;
        anyhow::ensure!(version.revision.as_deref() == Some(revision), "版本已改变，请重新选择");
        if metadata_is_link(&fs::symlink_metadata(&version.path)?) {
            let target = version.path.canonicalize()?;
            let known = std::iter::once(self.source_dir.as_path()).chain(self.shared_skills_dir())
                .map(|dir| dir.join(id))
                .any(|path| fs::symlink_metadata(&path).is_ok_and(|meta| !metadata_is_link(&meta))
                    && path.canonicalize().is_ok_and(|path| path == target));
            anyhow::ensure!(known, "无法确认链接指向的原件，请到实际安装位置备份");
        }
        fs::create_dir_all(&self.backups_dir)?;
        anyhow::ensure!(!metadata_is_link(&fs::symlink_metadata(&self.backups_dir)?), "备份目录是链接，未写入快照");
        let staging = stage_snapshot(&version.path, &self.backups_dir, version.digest.unwrap())?;
        let result = (|| -> anyhow::Result<()> {
            let identity = skill_path_identity(&staging)?;
            let backup = self.backup_directory_checked(id, &staging, identity)?;
            let save = (|| -> anyhow::Result<()> {
                state.backup_origins.insert(self.backup_id_for_path(&backup)?, SkillBackupOrigin {
                    path: version.path, purpose: "snapshot".into(),
                });
                self.save_state_unlocked(&state)
            })();
            if let Err(error) = save {
                restore_skill_backup(&backup, &staging, identity)
                    .with_context(|| format!("{error:#}；快照保留在 {}", backup.display()))?;
                return Err(error);
            }
            Ok(())
        })();
        result.map_err(|error| retain_staging_context(error, &staging))
    }

    /// 仅恢复选中的一个目录。与按原位置回滚整组更新不同，此操作不消耗备份。
    pub fn restore_skill_backup_to(&self, backup_id: &str, root: &str, revision: Option<&str>) -> anyhow::Result<()> {
        anyhow::ensure!(root != "source", "请选择 Agent 或共享安装位置");
        let mut coordination = skills_coordination();
        let mut state = self.load_state_checked_unlocked()?;
        let (backup, name) = self.resolve_backup(backup_id)?;
        let (id, _) = split_backup_id(&name);
        validate_skill_id(&id)?;
        self.ensure_skill_name_not_aliased(&id, &state)?;
        let metadata = fs::symlink_metadata(&backup)?;
        anyhow::ensure!(!id.starts_with('.') && metadata.is_dir() && !metadata_is_link(&metadata)
            && !metadata_is_link(&fs::symlink_metadata(backup.parent().context("备份没有父目录")?)?)
            && backup.join(SKILL_MANIFEST_FILE).is_file(), "不是可恢复的 Skill 备份");
        let directory = self.version_root(root)?;
        let target = directory.join(&id);
        let resolved = coordination_path(&target).context("无法解析恢复目标")?.normalized;
        let protected = std::iter::once(self.source_dir.clone())
            .chain(self.backup_roots().into_iter().map(|(_, dir)| dir))
            .chain(backup.parent().map(Path::to_path_buf))
            .chain(std::iter::once(self.linked_dir()).chain(self.shared_skills_dir().map(Path::to_path_buf))
                .chain(self.agent_dirs.iter().map(|(_, dir)| dir.clone())).filter(|dir| *dir != directory));
        for path in protected {
            let path = coordination_path(&path).context("无法确认 Skill 管理目录")?.normalized;
            anyhow::ensure!(!coordination_path_starts_with(&resolved, &path)
                && !coordination_path_starts_with(&path, &resolved), "恢复目标与其他 Skill 管理目录重叠");
        }
        let previous = match fs::symlink_metadata(&target) {
            Ok(metadata) => {
                anyhow::ensure!(metadata.is_dir() && !metadata_is_link(&metadata)
                    && !target.join(".git").try_exists()?, "恢复目标不是独立实体目录或是 Git 工作树");
                self.ensure_duplicate_has_no_discovered_references(&target)?;
                let identity = skill_path_identity(&target)?;
                let version = self.local_version(&id, root)?;
                anyhow::ensure!(revision.is_some() && version.revision.as_deref() == revision,
                    "目标版本已改变，请重新选择");
                Some((identity, version.digest.unwrap(), is_managed_copy(&target)))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                anyhow::ensure!(revision.is_none(), "目标版本已移走，请重新选择");
                None
            }
            Err(error) => return Err(error.into()),
        };
        let digest = skill_directory_digest(&backup)?.context("Skill 备份已不存在")?;
        fs::create_dir_all(&directory)?;
        anyhow::ensure!(!metadata_is_link(&fs::symlink_metadata(&directory)?), "安装根目录是链接，未恢复");
        let staging = stage_snapshot(&backup, &directory, digest)?;
        let mut displaced = None;
        let mut published = None;
        let result = (|| -> anyhow::Result<()> {
            let new_identity = skill_path_identity(&staging)?;
            let add_unified = previous.is_none() && state.unified_baselines.contains_key(&id);
            if add_unified {
                fs::File::create_new(staging.join(MANAGED_COPY_MARKER))?;
                state.track_unified_restore(&id, &target, new_identity)?;
            }
            if let Some((identity, old_digest, marked)) = previous {
                if marked { fs::write(staging.join(MANAGED_COPY_MARKER), "")?; }
                let saved = self.backup_directory_checked(&id, &target, identity)?;
                displaced = Some((saved.clone(), identity));
                anyhow::ensure!(skill_directory_digest(&saved)? == Some(old_digest), "恢复期间目标内容已改变");
                state.backup_origins.insert(self.backup_id_for_path(&saved)?, SkillBackupOrigin {
                    path: target.clone(), purpose: "before-restore".into(),
                });
                // 来源和管理关系属于目标位置，不应跟随备份迁移。
                let (name, description) = read_skill_manifest(&staging.join(SKILL_MANIFEST_FILE), &id);
                let update = |item: &mut InstalledSkill| {
                    item.name.clone_from(&name);
                    item.description.clone_from(&description);
                    if old_digest != digest { item.content_hash.clear(); }
                };
                if let Some(primary) = state.instance_targets.get_mut(&id).filter(|item| item.identity == identity) {
                    primary.identity = new_identity;
                    if let Some(installed) = state.installed.get_mut(&id) { update(installed); }
                }
                if let Some(records) = state.instance_records.get_mut(&id) {
                    for record in records.values_mut() {
                        if record.target.identity == identity {
                            record.target.identity = new_identity;
                            update(&mut record.installed);
                        }
                        for copy in &mut record.managed_copies {
                            if copy.identity == identity { copy.identity = new_identity; }
                        }
                    }
                }
                if let Some(shared) = state.shared_agent_paths.get_mut(target.to_string_lossy().as_ref()) {
                    if *shared == [identity.device, identity.file] { *shared = [new_identity.device, new_identity.file]; }
                }
            }
            move_path_no_replace(&staging, &target)?;
            published = Some(new_identity);
            anyhow::ensure!(skill_path_identity(&target)? == new_identity, "恢复期间目标路径发生变化");
            if displaced.is_some() || add_unified { self.save_state_unlocked(&state)?; }
            Ok(())
        })();
        if let Err(error) = result {
            if let Some(identity) = published {
                restore_skill_backup(&target, &staging, identity)
                    .with_context(|| format!("{error:#}；无法撤回恢复，旧版本保留在备份中"))?;
            }
            if let Some((saved, identity)) = displaced {
                restore_skill_backup(&saved, &target, identity)
                    .with_context(|| format!("{error:#}；旧版本保留在 {}", saved.display()))?;
            }
            return Err(retain_staging_context(error, &staging));
        }
        coordination.changed_skill(self.coordination_scope(), &id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, SkillsManager) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let manager = SkillsManager::new(root.join("source"), root.join("backups"), root.join("state.json"), root.join("home"))
            .with_agent_dirs(vec![("claude".into(), root.join("claude"))])
            .with_shared_skills_dir(root.join("shared"));
        let path = root.join("claude/example");
        fs::create_dir_all(path.join("references")).unwrap();
        fs::write(path.join(SKILL_MANIFEST_FILE), "---\nname: example\nmetadata:\n  version: \"49\"\n---\nbody").unwrap();
        fs::write(path.join("references/page"), "original").unwrap();
        fs::File::options().write(true).open(path.join("references/page")).unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000)).unwrap();
        (temp, manager)
    }

    #[test]
    fn reusable_snapshots_restore_to_selected_roots_with_original_file_times() {
        let (temp, manager) = fixture();
        let path = temp.path().join("claude/example");
        fs::write(path.join(MANAGED_COPY_MARKER), "").unwrap();
        let version = manager.local_version("example", "claude").unwrap();
        let revision = version.revision.as_deref().unwrap();
        manager.backup_local_version("example", "claude", revision).unwrap();
        manager.backup_local_version("example", "claude", revision).unwrap();
        let backups = manager.list_backups().unwrap();
        assert_eq!(backups.len(), 2);
        assert_ne!(backups[0].id, backups[1].id);
        let backup = &backups[0];
        assert_eq!(backup.version.as_deref(), Some("49"));
        assert_eq!(backup.purpose.as_deref(), Some("snapshot"));
        assert_eq!(Path::new(backup.restore_path.as_ref().unwrap()), path);
        assert!(manager.restore_backup(&backup.id).is_err());
        assert!(path.join(MANAGED_COPY_MARKER).is_file());
        fs::write(path.join("references/page"), "changed").unwrap();
        assert!(manager.backup_local_version("example", "claude", revision).is_err());
        for (root, dest) in [("codex", "home/skills"), ("shared", "shared")] {
            manager.restore_skill_backup_to(&backup.id, root, None).unwrap();
            let target = temp.path().join(dest).join("example");
            assert!(!target.join(MANAGED_COPY_MARKER).exists());
            assert_eq!(fs::read_to_string(target.join("references/page")).unwrap(), "original");
            let time = fs::metadata(target.join("references/page")).unwrap().modified().unwrap();
            assert_eq!(time, std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        }
        assert_eq!(fs::read_to_string(path.join("references/page")).unwrap(), "changed");
        assert_eq!(manager.list_backups().unwrap().len(), 2);
    }

    #[test]
    fn restore_requires_current_target_and_preserves_its_binding_and_previous_contents() {
        let (_temp, manager) = fixture();
        let source = manager.local_version("example", "claude").unwrap();
        manager.backup_local_version("example", "claude", &source.revision.unwrap()).unwrap();
        let backup = manager.list_backups().unwrap().remove(0);
        let target = manager.linked_dir().join("example");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join(SKILL_MANIFEST_FILE), "previous").unwrap();
        let path = target.canonicalize().unwrap();
        let installed = InstalledSkill { id: "example".into(), repo_key: "owner/repo@main".into(),
            repo_path: "skill".into(), original_dir: Some(path.clone()), content_hash: "previous".into(),
            ..Default::default() };
        let previous = SkillInstanceTarget { path: path.clone(), identity: skill_path_identity(&path).unwrap() };
        let mut state = manager.load_state();
        state.installed.insert("example".into(), installed.clone());
        state.instance_targets.insert("example".into(), previous.clone());
        state.instance_records.entry("example".into()).or_default().insert(path.clone(), SkillInstanceRecord {
            installed, target: previous, managed_copies: vec![],
        });
        manager.save_state_unlocked(&state).unwrap();
        let stale = manager.local_version("example", "codex").unwrap().revision;
        fs::write(target.join("edits"), "changed after selection").unwrap();
        assert!(manager.restore_skill_backup_to(&backup.id, "codex", stale.as_deref()).is_err());
        assert!(manager.restore_skill_backup_to(&backup.id, "codex", None).is_err());
        let current = manager.local_version("example", "codex").unwrap().revision;
        FAIL_SKILL_STATE_SAVE.with(|flag| flag.set(true));
        assert!(manager.restore_skill_backup_to(&backup.id, "codex", current.as_deref()).is_err());
        assert_eq!(manager.list_backups().unwrap().len(), 1);
        assert_eq!(fs::read_to_string(target.join("edits")).unwrap(), "changed after selection");
        manager.restore_skill_backup_to(&backup.id, "codex", current.as_deref()).unwrap();
        assert!(!target.join("edits").exists());
        let state = manager.load_state();
        let instance = state.instance_record("example", &path).unwrap();
        assert_eq!(instance.installed.repo_key, "owner/repo@main");
        assert!(instance.installed.content_hash.is_empty());
        assert_eq!(instance.target, state.instance_targets["example"]);
        let backups = manager.list_backups().unwrap();
        assert_eq!(backups.len(), 2);
        let saved = backups.iter().find(|item| item.purpose.as_deref() == Some("before-restore")).unwrap();
        assert_eq!(fs::read_to_string(Path::new(&saved.backup_path).join("edits")).unwrap(), "changed after selection");
    }

    #[test]
    fn snapshots_reject_invalid_targets_and_never_replace_links_or_non_skills() {
        let (temp, manager) = fixture();
        let source = manager.local_version("example", "claude").unwrap();
        manager.backup_local_version("example", "claude", &source.revision.unwrap()).unwrap();
        let backup = manager.list_backups().unwrap().remove(0);
        for root in ["source", "system", "../other"] {
            assert!(manager.restore_skill_backup_to(&backup.id, root, None).is_err());
        }
        assert!(manager.restore_skill_backup_to("../bad", "codex", None).is_err());
        let target = manager.linked_dir().join("example");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("other"), "unrelated").unwrap();
        assert!(manager.restore_skill_backup_to(&backup.id, "codex", None).is_err());
        assert_eq!(fs::read_to_string(target.join("other")).unwrap(), "unrelated");
        let root = temp.path().join("shared");
        fs::create_dir(&root).unwrap();
        let link = root.join("example");
        #[cfg(unix)]
        symlink_dir(&source.path, &link).unwrap();
        #[cfg(windows)]
        {
            let link: PathBuf = link.components().collect();
            let path: PathBuf = source.path.components().collect();
            let status = std::process::Command::new("cmd").args(["/C", "mklink", "/J"])
                .arg(link).arg(path).output().unwrap();
            assert!(status.status.success(), "{status:?}");
        }
        let linked = manager.local_version("example", "shared").unwrap();
        assert!(manager.restore_skill_backup_to(&backup.id, "shared", linked.revision.as_deref()).is_err());
        assert_eq!(link.canonicalize().unwrap(), source.path.canonicalize().unwrap());
    }
}
