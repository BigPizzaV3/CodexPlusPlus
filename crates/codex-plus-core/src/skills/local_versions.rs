use super::*;

#[cfg(test)]
thread_local! {
    static BEFORE_LOCAL_ARCHIVE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

#[cfg(test)]
fn before_local_archive() {
    BEFORE_LOCAL_ARCHIVE.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() { hook(); }
    });
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSkillVersion {
    pub root: String,
    pub(super) path: PathBuf,
    modified_at_ms: Option<u128>,
    pub revision: Option<String>,
    version: Option<String>,
    content_id: Option<String>,
    management_mode: &'static str,
    pub(super) default_unified: bool,
    can_separate: bool,
    pub(super) baseline: bool,
    pub(super) repo_key: String,
    pub(super) repo_path: String,
    comparison_error: Option<String>,
    pub(super) linked: bool,
    pub(super) managed: bool,
    #[serde(skip)]
    pub(super) digest: Option<[u8; 32]>,
    #[serde(skip)]
    identity: Option<SkillPathIdentity>,
    #[serde(skip)]
    installed: Option<InstalledSkill>,
}

impl SkillsManager {
    pub(super) fn version_root(&self, kind: &str) -> anyhow::Result<PathBuf> {
        match kind {
            "source" => Ok(self.source_dir.clone()),
            "codex" => Ok(self.linked_dir()),
            "shared" => self.shared_skills_dir().map(Path::to_path_buf).context("未配置共享目录"),
            agent => self.agent_dir(agent),
        }
    }

    pub(super) fn local_version(&self, id: &str, root: &str) -> anyhow::Result<LocalSkillVersion> {
        self.local_version_with_state(id, root, &self.load_state_checked_unlocked()?)
    }

    fn local_version_with_state(&self, id: &str, root: &str, state: &SkillsState) -> anyhow::Result<LocalSkillVersion> {
        let path = self.version_root(root)?.join(id);
        let actual = path.canonicalize()?;
        anyhow::ensure!(!id.starts_with('.') && actual.join(SKILL_MANIFEST_FILE).is_file(), "不是可管理的本地 Skill");
        let identity = skill_path_identity(&path)?;
        let target = skill_path_identity(&actual)?;
        let managed = is_managed_copy(&path);
        let installed = state.instance_record(id, &actual)
            .or_else(|| state.instance_records.get(id)?.values().find(|record| {
                record.managed_copies.iter().any(|copy| copy.identity == target
                    && copy.path.canonicalize().ok().as_ref() == Some(&actual))
                    && skill_path_identity(&record.target.path).ok() == Some(record.target.identity)
            }))
            .map(|record| &record.installed)
            .or_else(|| state.installed.get(id).filter(|record| {
                if let Some(original) = &record.original_dir {
                    original.canonicalize().ok().as_ref() == Some(&actual)
                        && state.instance_targets.get(id).is_none_or(|item| item.identity == target)
                } else {
                    managed || self.source_dir.join(id).canonicalize().ok().as_ref() == Some(&actual)
                }
            })).cloned();
        let digest = skill_directory_digest(&actual)?.context("Skill 版本已不存在")?;
        let content_id = format!("{digest:x?}");
        let baseline = state.unified_baselines.get(id);
        let binding = installed.as_ref().map(|item| (&item.repo_key, &item.repo_path, &item.update_owner));
        let revision = serde_json::to_string(&(identity, target, &content_id, managed, binding,
            baseline, state.independent_ids.contains(id)))?;
        Ok(LocalSkillVersion { root: root.into(), revision: Some(revision),
            version: None, baseline: baseline == Some(&content_id),
            content_id: Some(content_id), digest: Some(digest), management_mode: "independent", default_unified: false, can_separate: false,
            repo_key: installed.as_ref().map(|item| item.repo_key.clone()).unwrap_or_default(),
            repo_path: installed.as_ref().map(|item| item.repo_path.clone()).unwrap_or_default(),
            installed, identity: Some(identity), linked: metadata_is_link(&std::fs::symlink_metadata(&path)?), managed,
            path, modified_at_ms: None, comparison_error: None })
    }

    pub fn local_versions(&self, id: &str) -> anyhow::Result<Vec<LocalSkillVersion>> {
        validate_skill_id(id)?;
        let state = self.load_state_checked_unlocked()?;
        self.collect_local_versions(id, &state, true)
    }

    pub(super) fn collect_local_versions(&self, id: &str, state: &SkillsState, include_details: bool) -> anyhow::Result<Vec<LocalSkillVersion>> {
        let mut roots = vec!["source", "codex"];
        if self.shared_skills_dir().is_some() { roots.push("shared"); }
        roots.extend(self.agent_dirs.iter().map(|(agent, _)| agent.as_str()));
        let mut versions = Vec::new();
        for root in roots {
            let path = self.version_root(root)?.join(id);
            let result = (|| -> anyhow::Result<Option<LocalSkillVersion>> {
                if !path.join(SKILL_MANIFEST_FILE).try_exists()? { return Ok(None); }
                let mut version = self.local_version_with_state(id, root, state)?;
                // 写操作只需校验修订号，不必再遍历并排序文件时间、解析展示版本。
                if include_details {
                    let files = self.skill_file_times(id, root, None)?;
                    let latest = files.iter().filter(|f| f.path != MANAGED_COPY_MARKER)
                        .map(|f| f.modified_at_ms).max().context("Skill 目录为空")?;
                    version.modified_at_ms = Some(latest.max(0) as u128);
                    version.version = skill_declared_version(&path);
                }
                Ok(Some(version))
            })();
            match result {
                Ok(Some(version)) => versions.push(version),
                Ok(None) => {}
                Err(error) => versions.push(LocalSkillVersion {
                    root: root.into(), path, modified_at_ms: None, revision: None,
                    version: None, content_id: None, digest: None, identity: None, baseline: false,
                    management_mode: "independent", default_unified: false, can_separate: false, repo_key: String::new(), repo_path: String::new(), installed: None,
                    linked: false, managed: false, comparison_error: Some(format!("{error:#}")),
                }),
            }
        }
        // 默认值只从当前安装推断；查看详情不能写状态或接管目录。工作源不是 Agent 安装。
        let installs = versions.iter().filter(|v| v.root != "source");
        let same_contents = installs.clone().next().and_then(|v| v.digest)
            .is_some_and(|digest| installs.clone().all(|v| v.digest == Some(digest)));
        let sources = versions.iter().filter(|v| !v.repo_key.is_empty() && v.repo_key != LOCAL_IMPORT_REPO_KEY)
            .map(|v| (&v.repo_key, &v.repo_path)).collect::<BTreeSet<_>>();
        let tracked = self.unclaimed_managed_source(id, state).is_some()
            && installs.clone().all(|v| v.managed || v.linked && is_managed_link(&v.path, &self.source_dir.join(id)));
        let default_unified = !state.independent_ids.contains(id) && !state.unified_baselines.contains_key(id)
            && sources.len() <= 1 && (same_contents || tracked);
        let unified = state.unified_baselines.contains_key(id) || default_unified;
        let can_separate = versions.iter().any(|v| v.root != "source")
            && (unified || !state.independent_ids.contains(id) || versions.iter().any(|v| v.managed || v.linked));
        for version in &mut versions {
            version.can_separate = can_separate;
            version.default_unified = default_unified;
            if unified { version.management_mode = "unified"; }
        }
        Ok(versions)
    }

    pub(super) fn ensure_unified_versions_current(&self, id: &str, state: &SkillsState) -> anyhow::Result<()> {
        if !state.unified_baselines.contains_key(id) { return Ok(()); }
        let versions = self.collect_local_versions(id, state, false)?;
        anyhow::ensure!(versions.iter().any(|v| v.root == "source")
            && versions.iter().all(|v| v.baseline && v.installed.is_some()),
            "统一管理的版本已改变，请先选择要保留的内容");
        Ok(())
    }

    pub fn unify_local_versions(&self, id: &str, root: &str, revisions: BTreeMap<String, String>) -> anyhow::Result<()> {
        self.change_version_mode(id, Some(root), revisions)
    }

    pub fn separate_local_versions(&self, id: &str, revisions: BTreeMap<String, String>) -> anyhow::Result<()> {
        self.change_version_mode(id, None, revisions)
    }

    fn change_version_mode(&self, id: &str, choice: Option<&str>, revisions: BTreeMap<String, String>) -> anyhow::Result<()> {
        validate_skill_id(id)?;
        let mut coordination = skills_coordination();
        self.change_version_mode_unlocked(id, choice, revisions, &mut coordination)
    }

    fn change_version_mode_unlocked(&self, id: &str, choice: Option<&str>, revisions: BTreeMap<String, String>, coordination: &mut SkillsCoordination) -> anyhow::Result<()> {
        let mut state = self.load_state_checked_unlocked()?;
        self.ensure_skill_name_not_aliased(id, &state)?;
        let versions = self.collect_local_versions(id, &state, false)?;
        let unchanged = |rows: &[LocalSkillVersion]| rows.len() == revisions.len()
            && rows.iter().all(|v| v.revision.as_ref().is_some_and(|rev| revisions.get(&v.root) == Some(rev)));
        anyhow::ensure!(unchanged(&versions), "版本、来源或安装位置已改变，请重新选择");
        let selected = choice.map(|root| versions.iter().find(|v| v.root == root).context("所选版本不存在")).transpose()?;
        let source = self.source_dir.join(id);
        let previous_source = versions.iter().find(|v| v.root == "source");
        let primary = versions.iter().find(|v| v.root == "shared")
            .or_else(|| versions.iter().find(|v| v.root != "source")).context("没有本地安装")?;
        let archive_source = selected.is_none() && previous_source.is_some_and(|v| v.installed.is_some());
        let mut locations = Vec::new();
        let overlaps = |a: &Path, b: &Path| coordination_path_starts_with(a, b) || coordination_path_starts_with(b, a);
        for v in &versions {
            let actual = v.path.canonicalize()?;
            anyhow::ensure!(!actual.join(".git").try_exists()?, "请先将 Git 工作树移出安装位置：{}", v.path.display());
            if v.linked {
                anyhow::ensure!(v.root != "source" && versions.iter().any(|other|
                    !other.linked && other.path.canonicalize().is_ok_and(|p| p == actual)),
                    "不能拆分指向管理范围外的链接：{}", v.path.display());
            }
            let target = v.path.parent().unwrap().canonicalize()?.join(id);
            anyhow::ensure!(locations.iter().all(|p: &PathBuf| !overlaps(p, &target)),
                "安装位置重复或相互包含，无法分别管理：{}", v.path.display());
            locations.push(target);
            if v.managed {
                let marker = std::fs::symlink_metadata(v.path.join(MANAGED_COPY_MARKER))?;
                anyhow::ensure!(marker.is_file() && !metadata_is_link(&marker) && marker.len() == 0, "受控副本标记已改变");
            }
        }
        if selected.is_some() && previous_source.is_none() {
            let dest = coordination_path(&source).context("无法确认工作源位置")?.normalized;
            anyhow::ensure!(!source.try_exists()? && locations.iter().all(|p| !overlaps(p, &dest)),
                "工作源目录已有其他内容或与安装位置重叠");
            locations.push(dest);
        }
        for (_, backup_root) in self.backup_roots() {
            let backup = coordination_path(&backup_root).context("无法确认备份目录位置")?.normalized;
            anyhow::ensure!(locations.iter().all(|p| !overlaps(p, &backup)), "安装位置与备份目录重叠：{}", backup_root.display());
        }
        if selected.is_some() && previous_source.is_none() {
            std::fs::create_dir_all(&self.source_dir)?;
        }

        let mut staged = Vec::new();
        let mut displaced = Vec::new();
        let mut published = Vec::new();
        let commit = (|| -> anyhow::Result<()> {
            // 每份新内容先在目标卷生成。链接变为实体副本，之后外部编辑才不会同时改掉基线。
            let targets = versions.iter().filter(|v| v.root != "source" || selected.is_some())
                .map(|v| (&v.path, Some(v))).chain((selected.is_some() && previous_source.is_none()).then_some((&source, None)));
            for (path, current) in targets {
                let from = selected.or(current).unwrap();
                let marked = selected.is_some() && path != &primary.path && path != &source;
                if current.is_some_and(|v| !v.linked && v.digest == from.digest && v.managed == marked) { continue; }
                let staging = snapshots::stage_snapshot(&from.path, path.parent().unwrap(), from.digest.unwrap())?;
                let identity = skill_path_identity(&staging)?;
                staged.push((path.clone(), staging.clone(), identity));
                if marked { std::fs::File::create_new(staging.join(MANAGED_COPY_MARKER))?; }
            }
            anyhow::ensure!(unchanged(&self.collect_local_versions(id, &self.load_state_checked_unlocked()?, false)?), "备份前版本已改变，请重新选择");
            // 先暂存内部链接，再核实被替换的实体目录没有其他引用。
            for v in versions.iter().filter(|v| v.linked).chain(versions.iter().filter(|v| !v.linked)) {
                if !(archive_source && v.root == "source") && !staged.iter().any(|(path, _, _)| path == &v.path) { continue; }
                if !v.linked { self.ensure_duplicate_has_no_discovered_references(&v.path)?; }
                let identity = v.identity.unwrap();
                let backup = self.backup_directory_checked(id, &v.path, identity)?;
                displaced.push((v.path.clone(), backup.clone(), identity, v.linked));
                if !v.linked {
                    anyhow::ensure!(skill_directory_digest(&backup)? == v.digest, "备份期间 Skill 内容改变，请重新选择");
                    state.backup_origins.insert(self.backup_id_for_path(&backup)?, SkillBackupOrigin {
                        path: v.path.clone(), purpose: "before-sync".into(),
                    });
                }
                state.shared_agent_paths.remove(v.path.to_string_lossy().as_ref());
            }
            for (path, staging, identity) in &staged {
                restore_skill_backup(staging, path, *identity)?;
                published.push((path.clone(), *identity));
            }

            let mut records = BTreeMap::new();
            for v in versions.iter().filter(|v| v.root != "source" && (selected.is_none() || v.root == primary.root)) {
                let from = selected.unwrap_or(v);
                let path = v.path.canonicalize()?;
                anyhow::ensure!(skill_directory_digest(&path)? == from.digest, "同步期间 Skill 内容发生变化");
                let mut installed = from.installed.clone().unwrap_or_else(|| InstalledSkill {
                    id: id.into(), repo_key: LOCAL_IMPORT_REPO_KEY.into(), install_channel: "local".into(),
                    installed_at: current_unix_timestamp_string(), ..Default::default()
                });
                (installed.name, installed.description) = read_skill_manifest(&path.join(SKILL_MANIFEST_FILE), id);
                installed.original_dir = Some(path.clone());
                if installed.update_owner == "manager" { installed.update_owner.clear(); }
                if !installed.content_hash.is_empty() && source_match::local_repository_hash(&path)? != installed.content_hash {
                    installed.content_hash.clear();
                }
                let target = SkillInstanceTarget { identity: skill_path_identity(&path)?, path: path.clone() };
                let mut managed_copies = Vec::new();
                if selected.is_some() {
                    for copy in versions.iter().filter(|copy| copy.root != primary.root && copy.root != "source")
                        .map(|copy| &copy.path).chain(std::iter::once(&source))
                    {
                        anyhow::ensure!(skill_directory_digest(copy)? == from.digest, "同步期间副本已改变：{}", copy.display());
                        managed_copies.push(SkillInstanceTarget { identity: skill_path_identity(copy)?, path: copy.clone() });
                    }
                }
                if v.root == primary.root {
                    state.installed.insert(id.into(), installed.clone());
                    state.instance_targets.insert(id.into(), target.clone());
                }
                records.insert(path, SkillInstanceRecord { installed, target, managed_copies });
            }
            state.instance_records.insert(id.into(), records);
            if let Some(selected) = selected {
                state.unified_baselines.insert(id.into(), selected.content_id.clone().unwrap());
                state.independent_ids.remove(id);
            } else {
                state.independent_ids.insert(id.into());
                state.unified_baselines.remove(id);
            }
            self.save_state_unlocked(&state)
        })();
        if let Err(mut error) = commit {
            for (path, identity) in published.iter().rev() {
                match recover_published_path(path, *identity) {
                    Ok(Some(saved)) => error = error.context(format!("已回滚的新副本保留于 {}", saved.display())),
                    Ok(None) => {}
                    Err(e) => error = error.context(format!("回滚新副本失败：{e:#}")),
                }
            }
            for (original, backup, identity, _) in displaced.iter().rev() {
                if let Err(e) = restore_skill_backup(backup, original, *identity) {
                    error = error.context(format!("原件保留于 {}：{e:#}", backup.display()));
                }
            }
            for (_, staging, _) in &staged { error = retain_staging_context(error, staging); }
            return Err(error);
        }
        coordination.changed_skill(self.coordination_scope(), id);
        for (_, link, identity, _) in displaced.iter().filter(|(_, _, _, linked)| *linked) {
            let metadata = std::fs::symlink_metadata(link)?;
            anyhow::ensure!(metadata_is_link(&metadata) && skill_path_identity(link)? == *identity,
                "模式已切换，但原链接被替换，未清理：{}", link.display());
            remove_symlink(link, &metadata.file_type()).with_context(|| format!("模式已切换，原链接未清理：{}", link.display()))?;
        }
        Ok(())
    }

    pub fn archive_local_version(&self, id: &str, root: &str, revision: &str) -> anyhow::Result<()> {
        validate_skill_id(id)?;
        anyhow::ensure!(root != "source", "受控工作源请通过卸载或受控源归档管理");
        let mut coordination = skills_coordination();
        let mut state = self.load_state_checked_unlocked()?;
        self.ensure_skill_name_not_aliased(id, &state)?;
        let version = self.local_version(id, root)?;
        anyhow::ensure!(!version.linked && version.revision.as_deref() == Some(revision), "版本已改变或是目录链接，请重新选择");
        #[cfg(test)]
        before_local_archive();
        self.ensure_duplicate_has_no_discovered_references(&version.path)?;
        let identity = version.identity.context("缺少已确认的目录身份")?;
        if state.unified_baselines.contains_key(id) && state.instance_targets.get(id).is_some_and(|target| target.identity == identity) {
            // 移走统一管理的原件后，剩余副本继续跟随工作源，不能让它们依赖已卸载的路径。
            let source = self.local_version_with_state(id, "source", &state)?;
            anyhow::ensure!(source.baseline && source.installed.is_some(), "工作源已改变，请先重新统一版本");
            let installed = state.installed.get_mut(id).unwrap();
            installed.original_dir = None;
            if installed.update_owner == "in_place" { installed.update_owner = "manager".into(); }
            state.instance_targets.remove(id);
            state.instance_records.remove(id);
        }
        let backup = self.backup_directory_checked(id, &version.path, identity)?;
        let saved = (|| -> anyhow::Result<()> {
            anyhow::ensure!(skill_directory_digest(&backup)? == version.digest && is_managed_copy(&backup) == version.managed,
                "归档期间 Skill 内容改变，请重新选择");
            state.backup_origins.insert(self.backup_id_for_path(&backup)?, SkillBackupOrigin {
                path: version.path.clone(), purpose: "local-version".into(),
            });
            self.save_state_unlocked(&state)
        })();
        if let Err(error) = saved {
            restore_skill_backup(&backup, &version.path, identity)
                .with_context(|| format!("{error:#}；原版本保留于 {}", backup.display()))?;
            return Err(error);
        }
        coordination.changed_nested_skill(self.coordination_scope(), id);
        Ok(())
    }

    pub fn reconcile_managed_versions(&self, id: &str, root: &str, revisions: BTreeMap<String, String>) -> anyhow::Result<()> {
        self.reconcile_versions(id, Some(root), revisions)
    }

    pub fn sync_installed_copies(&self, id: &str, revisions: BTreeMap<String, String>) -> anyhow::Result<()> {
        self.reconcile_versions(id, None, revisions)
    }

    fn reconcile_versions(&self, id: &str, choice: Option<&str>, revisions: BTreeMap<String, String>) -> anyhow::Result<()> {
        validate_skill_id(id)?;
        let mut coordination = skills_coordination();
        let mut state = self.load_state_checked_unlocked()?;
        self.ensure_skill_name_not_aliased(id, &state)?;
        let versions = self.collect_local_versions(id, &state, false)?;
        for version in &versions {
            if let Some(error) = &version.comparison_error {
                anyhow::bail!("无法比较 {}：{error}", version.path.display());
            }
        }
        anyhow::ensure!(versions.len() == revisions.len() && versions.iter().all(|v| revisions.get(&v.root) == v.revision.as_ref()), "版本列表已改变，请重新选择");
        let source = self.source_dir.join(id);
        let managed = self.unclaimed_managed_source(id, &state).is_some() && !state.instance_records.contains_key(id) && versions.iter().all(|v| v.root == "source" || v.root != "shared" && (is_managed_copy(&v.path) || is_managed_link(&v.path, &source)));
        let selected = if let Some(root) = choice {
            anyhow::ensure!(root != "source", "请选择实际安装的版本");
            versions.iter().find(|v| v.root == root).context("所选版本不存在")?
        } else {
            anyhow::ensure!(managed, "来源已改变，请重新查看安装位置");
            let mut copies = versions.iter().filter(|v| v.root != "source");
            let first = copies.next().context("没有本地安装")?;
            let expected = skill_directory_digest(&first.path.canonicalize()?)?.context("安装位置已消失")?;
            for copy in copies { anyhow::ensure!(skill_directory_digest(&copy.path.canonicalize()?)? == Some(expected), "各 Agent 安装不一致，请选择要保留的版本"); }
            first
        };
        if !managed {
            #[cfg(test)]
            before_local_archive();
            let keep = selected.path.canonicalize()?;
            let mut targets = BTreeMap::new();
            for v in versions.iter().filter(|v| v.root != "source") {
                if v.path.canonicalize()? == keep { continue; }
                anyhow::ensure!(!v.linked, "其他位置仍为目录链接，请先停用该位置");
                self.ensure_duplicate_has_no_discovered_references(&v.path)?;
                targets.insert(v.identity.context("缺少已确认的目录身份")?, v);
            }
            let mut moved = Vec::new();
            let result = (|| -> anyhow::Result<()> {
                for (identity, v) in targets {
                    let backup = self.backup_directory_checked(id, &v.path, identity)?;
                    moved.push((v.path.clone(), backup.clone(), identity));
                    anyhow::ensure!(skill_directory_digest(&backup)? == v.digest && is_managed_copy(&backup) == v.managed,
                        "归档期间 Skill 内容改变，请重新选择");
                    state.backup_origins.insert(self.backup_id_for_path(&backup)?, SkillBackupOrigin { path: v.path.clone(), purpose: "local-version".into() });
                }
                anyhow::ensure!(self.local_version_with_state(id, &selected.root, &state)?.revision == selected.revision,
                    "保留的版本已改变，请重新选择");
                self.save_state_unlocked(&state)
            })();
            if let Err(error) = result {
                let mut failures = Vec::new();
                for (p, b, ident) in moved.iter().rev() { if let Err(e) = restore_skill_backup(b, p, *ident) { failures.push(format!("{}: {e:#}", b.display())); } }
                failures.insert(0, format!("{error:#}"));
                anyhow::bail!("{}", failures.join("；"));
            }
            coordination.changed_nested_skill(self.coordination_scope(), id);
            return Ok(());
        }
        let mut installed = state.installed[id].clone();
        installed.content_hash = source_match::local_repository_hash(&selected.path.canonicalize()?)?;
        let staging = self.staging_dir(id);
        std::fs::create_dir(&staging)?;
        let result = (|| -> anyhow::Result<()> {
            let mut total_bytes = 0_u64;
            copy_dir_all_inner(&selected.path, &staging, true, true, true, 0, &mut total_bytes)?;
            anyhow::ensure!(skill_directory_digest(&staging)? == skill_directory_digest(&selected.path.canonicalize()?)?, "所选内容已改变");
            let scope = self.coordination_scope();
            let snapshot = AgentCopiesSnapshot { generation: coordination.mutation_generation(&scope, id), scope,
                paths: self.agent_copy_paths(id)?, source_identity: Some(skill_path_identity(&source)?) };
            self.commit_staged_skill_unlocked(&staging, installed, is_linked(&self.linked_dir().join(id)), true, Some(&snapshot), false, None, &mut coordination)?;
            Ok(())
        })();
        result.map_err(|error| retain_staging_context(error, &staging))
    }

    pub fn keep_local_versions(&self, id: &str, revisions: BTreeMap<String, String>) -> anyhow::Result<()> {
        validate_skill_id(id)?;
        let mut coordination = skills_coordination();
        let mut state = self.load_state_checked_unlocked()?;
        self.ensure_skill_name_not_aliased(id, &state)?;
        anyhow::ensure!(!state.unified_baselines.contains_key(id), "请先切换到独立管理，再单独解除来源绑定");
        let mut markers = Vec::new();
        for (root, revision) in revisions {
            let v = self.local_version(id, &root)?;
            anyhow::ensure!(root != "source" && v.revision.as_deref() == Some(revision.as_str()) && !v.linked, "版本已改变或为共享链接，请重新选择");
            let path = v.path.canonicalize()?;
            let identity = skill_path_identity(&path)?;
            if v.managed {
                let marker = v.path.join(MANAGED_COPY_MARKER);
                let metadata = std::fs::symlink_metadata(&marker)?;
                anyhow::ensure!(metadata.is_file() && !metadata_is_link(&metadata) && metadata.len() == 0, "受控副本标记已改变");
                if !markers.contains(&marker) { markers.push(marker); }
            }
            let (name, description) = read_skill_manifest(&path.join(SKILL_MANIFEST_FILE), id);
            let installed = InstalledSkill { id: id.into(), name, description, repo_key: LOCAL_IMPORT_REPO_KEY.into(), repo_path: String::new(), content_hash: String::new(), installed_at: current_unix_timestamp_string(), verified_cc_switch: false, install_channel: "local".into(), original_dir: Some(path.clone()), update_owner: String::new() };
            let records = state.instance_records.entry(id.into()).or_default();
            for record in records.values_mut() { record.managed_copies.retain(|copy| copy.identity != identity); }
            records.insert(path.clone(), SkillInstanceRecord { installed: installed.clone(), target: SkillInstanceTarget { path, identity }, managed_copies: vec![] });
            if state.instance_targets.get(id).is_some_and(|v| v.identity == identity) { state.installed.insert(id.into(), installed); }
        }
        let mut removed = Vec::new();
        let saved = (|| -> anyhow::Result<()> {
            for marker in markers { std::fs::remove_file(&marker)?; removed.push(marker); }
            self.save_state_unlocked(&state)
        })();
        if let Err(error) = saved {
            for marker in removed { std::fs::File::create_new(&marker).with_context(|| format!("{error:#}；未能恢复标记 {}", marker.display()))?; }
            return Err(error);
        }
        coordination.changed_nested_skill(self.coordination_scope(), id);
        Ok(())
    }

    pub fn export_skill_backup(&self, backup_id: &str, directory: &Path) -> anyhow::Result<()> {
        let _guard = skills_coordination();
        let (backup, name) = self.resolve_backup(backup_id)?;
        let (id, _) = split_backup_id(&name);
        validate_skill_id(&id)?;
        anyhow::ensure!(!metadata_is_link(&std::fs::symlink_metadata(&backup)?) && backup.join(SKILL_MANIFEST_FILE).is_file(), "不是可导出的 Skill 备份");
        if directory == self.linked_dir() || self.agent_dirs.iter().any(|(_, root)| root == directory) {
            std::fs::create_dir_all(directory)?;
        }
        let directory = directory.canonicalize()?;
        let protected = std::iter::once(self.source_dir.clone())
            .chain(self.backup_roots().into_iter().map(|(_, root)| root))
            .chain(self.shared_skills_dir().map(Path::to_path_buf))
            .chain(backup.parent().map(Path::to_path_buf));
        for root in protected {
            // 首次使用时根目录可能尚未创建，仍解析其现存祖先，避免通过目录别名绕过限制。
            let mut ancestor = root.as_path();
            let mut missing = Vec::new();
            let resolved = loop {
                match ancestor.canonicalize() {
                    Ok(mut resolved) => {
                        for name in missing.iter().rev() { resolved.push(name); }
                        break resolved;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        missing.push(ancestor.file_name().context("无法解析 Skill 管理目录")?.to_owned());
                        ancestor = ancestor.parent().context("无法解析 Skill 管理目录")?;
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            anyhow::ensure!(!directory.starts_with(&resolved) && !resolved.starts_with(directory.join(&id)),
                "不能另存到受控源、备份或共享目录，请选择 Agent 安装目录或其他目录");
        }
        publish_local_version(&backup, &directory, &id)
    }

    pub fn enable_local_version(&self, id: &str, root: &str, revision: &str, agent: &str) -> anyhow::Result<()> {
        validate_skill_id(id)?;
        let mut coordination = skills_coordination();
        let state = self.load_state_checked_unlocked()?;
        self.ensure_skill_name_not_aliased(id, &state)?;
        let chosen = self.local_version_with_state(id, root, &state)?;
        anyhow::ensure!(chosen.revision.as_deref() == Some(revision), "版本已改变，请重新选择");
        self.enable_version_unlocked(id, &chosen, agent, state, &mut coordination)?;
        coordination.changed_nested_skill(self.coordination_scope(), id);
        Ok(())
    }

    pub(super) fn enable_version_unlocked(&self, id: &str, chosen: &LocalSkillVersion, agent: &str, mut state: SkillsState, coordination: &mut SkillsCoordination) -> anyhow::Result<()> {
        let target = if agent == "codex" { self.linked_dir() } else { self.agent_dir(agent)? };
        if agent == "codex" {
            anyhow::ensure!(!self.shared_skills_dir().is_some_and(|dir| dir.join(id).join(SKILL_MANIFEST_FILE).is_file()), "Codex 已有共享安装，请先处理共享位置");
            let manifest = target.join(id).join(SKILL_MANIFEST_FILE);
            let (name, _) = read_skill_manifest(&chosen.path.join(SKILL_MANIFEST_FILE), id);
            let config = self.read_native_skill_config()?;
            let matched = config.name_for_matching(&manifest, &name)?;
            anyhow::ensure!(config.enabled(&manifest, &matched)?, "此位置被 Codex 原生规则停用，请先调整启用状态");
        }
        let path = target.join(id);
        anyhow::ensure!(!path.try_exists()?, "目标已存在，未覆盖：{}", path.display());
        if !state.independent_ids.contains(id) && !state.unified_baselines.contains_key(id) {
            let versions = self.collect_local_versions(id, &state, false)?;
            anyhow::ensure!(versions.iter().any(|v| v.root == chosen.root && v.revision == chosen.revision),
                "版本已改变，请重新选择");
            if versions[0].default_unified {
                anyhow::ensure!(versions.iter().all(|v| v.digest.is_some() && v.digest == chosen.digest),
                    "工作源或安装版本已改变，请先选择要保留的内容");
                let selected = versions.iter().find(|v| !v.repo_key.is_empty() && v.repo_key != LOCAL_IMPORT_REPO_KEY)
                    .unwrap_or(chosen);
                let revisions = versions.iter().map(|v| (v.root.clone(), v.revision.clone().unwrap())).collect();
                self.change_version_mode_unlocked(id, Some(&selected.root), revisions, coordination)?;
                state = self.load_state_checked_unlocked()?;
            }
        }
        let unified = state.unified_baselines.contains_key(id);
        self.ensure_unified_versions_current(id, &state)?;
        std::fs::create_dir_all(&target)?;
        if !unified && chosen.installed.is_none() {
            return publish_local_version(&chosen.path, &target, id);
        }
        let staging = snapshots::stage_snapshot(&chosen.path, &target, chosen.digest.context("不能复制此版本")?)?;
        let identity = skill_path_identity(&staging)?;
        if unified { std::fs::File::create_new(staging.join(MANAGED_COPY_MARKER))?; }
        restore_skill_backup(&staging, &path, identity).map_err(|error| retain_staging_context(error, &staging))?;
        let saved = (|| -> anyhow::Result<()> {
            if unified {
                return self.register_published_skill_copy(id, &self.source_dir.join(id), &path, identity, None);
            }
            if let Some(mut installed) = chosen.installed.clone() {
                let path = path.canonicalize()?;
                installed.original_dir = Some(path.clone());
                let target = SkillInstanceTarget { path: path.clone(), identity };
                state.instance_records.entry(id.into()).or_default().insert(path, SkillInstanceRecord {
                    installed, target, managed_copies: Vec::new(),
                });
                self.save_state_unlocked(&state)?;
            }
            Ok(())
        })();
        if let Err(error) = saved {
            restore_skill_backup(&path, &staging, identity)
                .with_context(|| format!("{error:#}；撤回安装失败：{}", path.display()))?;
            return Err(retain_staging_context(error, &staging));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn archive_rejects_replacements_and_rolls_back_edits_after_revision_check() {
        for batch in [false, true] {
            for replace in [false, true] {
                let temp = tempfile::tempdir().unwrap();
                let root = temp.path();
                let manager = SkillsManager::new(root.join("source"), root.join("backups"),
                    root.join("state.json"), root.join("home"))
                    .with_agent_dirs(vec![("claude".into(), root.join("claude")), ("other".into(), root.join("other"))]);
                let keep = manager.linked_dir().join("alpha");
                let target = root.join("claude/alpha");
                let other = root.join("other/alpha");
                for path in [&keep, &target, &other] {
                    fs::create_dir_all(path).unwrap();
                    fs::write(path.join(SKILL_MANIFEST_FILE), "original").unwrap();
                }
                let revisions: BTreeMap<_, _> = manager.local_versions("alpha").unwrap().into_iter()
                    .map(|v| (v.root, v.revision.unwrap())).collect();
                // 批量归档按身份排序，让最后一项失败，以覆盖前面已移动目录的回滚。
                let (target, other) = if batch && skill_path_identity(&target).unwrap() < skill_path_identity(&other).unwrap() {
                    (other, target)
                } else {
                    (target, other)
                };
                let changed = target.clone();
                let held = root.join("held");
                BEFORE_LOCAL_ARCHIVE.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                    if replace {
                        fs::rename(&changed, &held).unwrap();
                        copy_dir_all(&held, &changed).unwrap();
                    } else {
                        fs::write(changed.join(SKILL_MANIFEST_FILE), "late edit").unwrap();
                    }
                })));
                let result = if batch {
                    manager.reconcile_managed_versions("alpha", "codex", revisions)
                } else {
                    manager.archive_local_version("alpha", "claude", &revisions["claude"])
                };
                assert!(result.is_err(), "batch={batch}, replace={replace}");
                assert_eq!(fs::read_to_string(target.join(SKILL_MANIFEST_FILE)).unwrap(),
                    if replace { "original" } else { "late edit" });
                for path in [&keep, &other] {
                    assert_eq!(fs::read_to_string(path.join(SKILL_MANIFEST_FILE)).unwrap(), "original");
                }
                assert!(manager.list_backups().unwrap().is_empty());
                assert!(manager.load_state().backup_origins.is_empty());
            }
        }
    }
}

fn publish_local_version(source: &Path, directory: &Path, id: &str) -> anyhow::Result<()> {
    let directory = directory.canonicalize()?;
    let source = source.canonicalize()?;
    anyhow::ensure!(!directory.starts_with(&source), "目标不能位于原版本内");
    let target = directory.join(id);
    anyhow::ensure!(!target.try_exists()?, "目标已存在，未覆盖：{}", target.display());
    let staging = directory.join(skill_staging_name("staging", id));
    std::fs::create_dir(&staging)?;
    let result = (|| -> anyhow::Result<()> {
        let mut total_bytes = 0_u64;
        copy_dir_all_inner(&source, &staging, true, true, true, 0, &mut total_bytes)?;
        anyhow::ensure!(skill_directory_digest(&staging)? == skill_directory_digest(&source)?, "复制期间原版本发生变化");
        move_path_no_replace(&staging, &target)?;
        Ok(())
    })();
    result.map_err(|error| retain_staging_context(error, &staging))
}
