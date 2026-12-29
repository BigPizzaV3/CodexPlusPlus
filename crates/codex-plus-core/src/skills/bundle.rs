//! Skill 迁移包（#2852）：把选中的 Skill 连同分组、各 Agent 的启用状态打成一个 zip，换机器后一次导入。
//!
//! 包里是 `codex-plus-skills.json`（清单）和 `skills/<id>/…`（每个 Skill 的文件）。
//! 导入走「从本地目录导入」同一套流程；本机已有同名 Skill 时不覆盖文件，只恢复分组和启用状态。
//! 分组本身存在管理窗口里，清单只带分组键，由界面在导入后写回。

use std::io::Write;

use super::*;

const SKILL_BUNDLE_MANIFEST_FILE: &str = "codex-plus-skills.json";
const SKILL_BUNDLE_FORMAT: &str = "codex-plus-skill-bundle";
const SKILL_BUNDLE_VERSION: u32 = 1;
const SKILL_BUNDLE_SKILLS_DIR: &str = "skills";
const SKILL_BUNDLE_MANIFEST_LIMIT_BYTES: u64 = 4 * 1024 * 1024;

/// 迁移包里的一个 Skill。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillBundleSkill {
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// 分组键：`custom:<名称>` 或 `repo:<owner/name>`；空串表示按来源。
    #[serde(default)]
    pub group: String,
    /// 导出时启用到了哪些 Agent。
    #[serde(default)]
    pub agents: Vec<String>,
    /// 导出时的来源，只作记录；导入后的来源是「本地导入」。
    #[serde(default)]
    pub repo_key: String,
    #[serde(default)]
    pub repo_path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SkillBundleManifest {
    format: String,
    version: u32,
    #[serde(default)]
    exported_at: String,
    /// 分组键，按导出时的显示顺序。
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    skills: Vec<SkillBundleSkill>,
}

/// 界面选中的一个 Skill 和它所在的分组键。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillBundleSelection {
    pub id: String,
    #[serde(default)]
    pub group: String,
}

/// v1 包每个 ID 只有一份文件。多版本时校验用户选中的内容和确认过的启用范围。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillBundleVersionChoice {
    pub root: String,
    pub revision: String,
    pub agents: BTreeSet<String>,
}

struct BundleEntry {
    path: PathBuf,
    archived: String,
    metadata: std::fs::Metadata,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillBundleExport {
    pub exported: Vec<String>,
    /// 没能导出的 Skill 及原因。
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillBundleImport {
    pub groups: Vec<String>,
    /// 导入后本机有的 Skill（新导入的和原来就有的），界面据此恢复分组。
    pub skills: Vec<SkillBundleSkill>,
    pub imported: Vec<String>,
    /// 本机原来就有、没有覆盖文件的 Skill。
    pub existing: Vec<String>,
    pub errors: Vec<String>,
}

impl SkillsManager {
    /// 把选中的 Skill 写成迁移包。单个 Skill 导不出来（未安装、有冲突、含符号链接）时跳过并记下原因；
    /// 一个都导不出来才报错。包先写到同目录的临时文件，写完再改名，不会留下半个包。
    pub fn export_skill_bundle(
        &self,
        selections: &[SkillBundleSelection],
        groups: &[String],
        destination: &Path,
    ) -> anyhow::Result<SkillBundleExport> {
        self.export_skill_bundle_with_versions(selections, groups, destination, &BTreeMap::new())
    }

    pub fn export_skill_bundle_with_versions(
        &self,
        selections: &[SkillBundleSelection],
        groups: &[String],
        destination: &Path,
        versions: &BTreeMap<String, SkillBundleVersionChoice>,
    ) -> anyhow::Result<SkillBundleExport> {
        anyhow::ensure!(!selections.is_empty(), "没有选择要导出的 Skill");
        let inventory = self.try_local_inventory()?;
        let parent = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .context("迁移包的保存位置无效")?
            .canonicalize()
            .context("无法确认迁移包的保存位置")?;
        let destination = parent.join(destination.file_name().context("迁移包的保存位置无效")?);
        self.check_bundle_destination(&inventory, selections, &parent, &destination)?;
        let mut outcome = SkillBundleExport::default();
        let mut skills = Vec::new();
        let mut files = Vec::new();
        let mut total_bytes = 0_u64;
        let mut seen = BTreeSet::new();
        for selection in selections {
            let id = selection.id.trim();
            if !seen.insert(id.to_string()) {
                continue;
            }
            match self.bundle_skill(&inventory, id, &selection.group, versions.get(id)) {
                Ok((skill, entries)) => {
                    let mut skill_bytes = 0_u64;
                    for file in entries.iter().filter(|entry| entry.metadata.is_file()) {
                        skill_bytes = skill_bytes.saturating_add(file.metadata.len());
                        total_bytes = total_bytes.saturating_add(file.metadata.len());
                        anyhow::ensure!(skill_bytes <= MAX_SKILL_COPY_BYTES && total_bytes <= REPO_ZIP_UNPACKED_LIMIT_BYTES,
                            "迁移包解压后超过上限（{} MiB），请移除大文件或分批导出：{}",
                            REPO_ZIP_UNPACKED_LIMIT_BYTES / (1024 * 1024), file.archived);
                    }
                    skills.push(skill);
                    files.extend(entries);
                }
                Err(error) => outcome.errors.push(format!("{id}：{error:#}")),
            }
        }
        anyhow::ensure!(
            !skills.is_empty(),
            "没有可导出的 Skill：{}",
            outcome.errors.join("；")
        );
        let used: BTreeSet<&str> = skills.iter().map(|skill| skill.group.as_str()).collect();
        let manifest = SkillBundleManifest {
            format: SKILL_BUNDLE_FORMAT.to_string(),
            version: SKILL_BUNDLE_VERSION,
            exported_at: current_unix_timestamp_string(),
            groups: groups
                .iter()
                .filter(|group| !group.is_empty() && used.contains(group.as_str()))
                .cloned()
                .collect(),
            skills,
        };

        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
        anyhow::ensure!(manifest_bytes.len() as u64 <= SKILL_BUNDLE_MANIFEST_LIMIT_BYTES,
            "迁移包的清单过大，请分批导出");
        let staging = parent.join(format!(".codex-plus-skill-bundle-{}", uuid::Uuid::new_v4()));
        let file = std::fs::File::create_new(&staging)
            .with_context(|| format!("创建 {} 失败", staging.display()))?;
        let written = (|| -> anyhow::Result<()> {
            let mut writer = zip::ZipWriter::new(std::io::BufWriter::new(file));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file(SKILL_BUNDLE_MANIFEST_FILE, options)?;
            writer.write_all(&manifest_bytes)?;
            for entry in files {
                write_bundle_entry(&mut writer, &entry)
                    .with_context(|| format!("打包 {} 失败", entry.archived))?;
            }
            writer.finish()?.flush()?;
            Ok(())
        })();
        if let Err(error) = written {
            let _ = std::fs::remove_file(&staging);
            return Err(error);
        }
        if let Err(error) = std::fs::rename(&staging, &destination) {
            let _ = std::fs::remove_file(&staging);
            return Err(error).with_context(|| format!("写入 {} 失败", destination.display()));
        }
        outcome.exported = manifest.skills.into_iter().map(|skill| skill.id).collect();
        Ok(outcome)
    }

    /// 检查所有选中项的实际目录，包括其他 Agent 的独立安装及指向源目录的链接。
    fn check_bundle_destination(
        &self,
        inventory: &[SkillEntry],
        selections: &[SkillBundleSelection],
        parent: &Path,
        destination: &Path,
    ) -> anyhow::Result<()> {
        if let Ok(metadata) = std::fs::symlink_metadata(destination) {
            anyhow::ensure!(!metadata_is_link(&metadata), "迁移包的保存位置不能是符号链接");
        }
        let parent = coordination_path(parent).context("无法确认迁移包的保存位置")?;
        let ids = selections.iter().map(|selection| selection.id.trim()).collect::<BTreeSet<_>>();
        let mut paths = BTreeSet::new();
        for entry in inventory.iter().filter(|entry| entry.installed && !entry.bundled && ids.contains(entry.id.as_str())) {
            paths.extend(entry.managed_source_dir.iter().cloned());
            for location in &entry.locations {
                paths.insert(self.version_root(&location.root_kind)?.join(&entry.id));
            }
        }
        for path in paths {
            let source = path.canonicalize()
                .with_context(|| format!("无法确认 Skill 目录：{}", path.display()))?;
            let identity = skill_path_identity(&source)?;
            anyhow::ensure!(
                !coordination_path_starts_with(&parent.normalized, &source)
                    && !parent.ancestors.iter().any(|(ancestor, _)| *ancestor == identity),
                "请将迁移包保存到选中的 Skill 目录之外：{}", path.display()
            );
        }
        Ok(())
    }

    /// 先逐项确认要写入的文件，再把成功的 Skill 加入清单。
    fn bundle_skill(
        &self,
        inventory: &[SkillEntry],
        id: &str,
        group: &str,
        choice: Option<&SkillBundleVersionChoice>,
    ) -> anyhow::Result<(SkillBundleSkill, Vec<BundleEntry>)> {
        validate_skill_id(id)?;
        anyhow::ensure!(!id.starts_with('.'), "非法的 skill id：{id}");
        let entries: Vec<&SkillEntry> = inventory
            .iter()
            .filter(|entry| entry.id == id && entry.installed && !entry.bundled)
            .collect();
        anyhow::ensure!(!entries.is_empty(), "未安装");
        if let Some(error) = entries.iter().flat_map(|entry| &entry.locations)
            .find_map(|location| location.status_error.as_ref())
        {
            anyhow::bail!("Codex 状态未知，请检查启用规则后重新读取：{error}");
        }
        // 按固定顺序列出：Codex 在前，其余按 Agent 目录的登记顺序。
        let agents: Vec<String> = std::iter::once("codex")
            .chain(self.agent_dirs.iter().map(|(agent, _)| agent.as_str()))
            .filter(|agent| entries.iter().any(|entry| entry.agents.iter().any(|item| item == agent)))
            .map(str::to_string)
            .collect();
        let first = entries[0];
        let (source, name, repo_key, repo_path) = if let Some(choice) = choice {
            let version = self.local_version(id, &choice.root)?;
            anyhow::ensure!(version.revision.as_deref() == Some(choice.revision.as_str())
                && agents.iter().cloned().collect::<BTreeSet<_>>() == choice.agents,
                "所选版本或启用状态已改变，请重新读取并选择");
            let (name, _) = read_skill_manifest(&version.path.join(SKILL_MANIFEST_FILE), id);
            (version.path, name, version.repo_key, version.repo_path)
        } else {
            if let Some(entry) = entries.iter().find(|entry| {
                entry.conflict_kind.as_deref() == Some("different-copies")
                    || entry.conflict.is_some() && entry.conflict_kind.as_deref() != Some("equal-independent")
                    || matches!(entry.managed_source_status.as_deref(), Some("different" | "needs-sync" | "unknown"))
            }) {
                let reason = entry.managed_source_error.as_deref().or(entry.conflict.as_deref())
                    .unwrap_or("各安装位置的内容或来源不同");
                anyhow::bail!("{reason}，请选择要导出的版本");
            }
            let source = match &first.managed_source_dir {
                Some(path) => path.clone(),
                None => self.version_root(&first.locations.first().context("找不到 Skill 的文件")?.root_kind)?.join(id),
            };
            (source, first.name.clone(), first.repo_key.clone(), first.repo_path.clone())
        };
        let source = source.canonicalize()?;
        let mut files = Vec::new();
        collect_bundle_dir(&source, &format!("{SKILL_BUNDLE_SKILLS_DIR}/{id}"), 0, &mut files)?;
        let manifest_path = source.join(SKILL_MANIFEST_FILE);
        anyhow::ensure!(files.iter().any(|file| file.metadata.is_file() && file.path == manifest_path),
            "找不到 Skill 的 SKILL.md");
        Ok((
            SkillBundleSkill {
                id: id.to_string(),
                name,
                group: group.trim().to_string(),
                agents,
                repo_key,
                repo_path,
            },
            files,
        ))
    }

    /// 导入迁移包：解到临时目录，逐个按「从本地目录导入」装进受控源，再按清单启用到各 Agent。
    /// 单个 Skill 失败不影响其余的；返回的清单交给界面恢复分组。
    pub fn import_skill_bundle(&self, archive_path: &Path) -> anyhow::Result<SkillBundleImport> {
        let file = std::fs::File::open(archive_path)
            .with_context(|| format!("打不开迁移包：{}", archive_path.display()))?;
        let mut archive = zip::ZipArchive::new(BufReader::new(file))
            .context("迁移包不是有效的 zip 文件")?;
        ensure_zip_entry_count(&archive)?;
        let manifest = read_bundle_manifest(&mut archive)?;
        let staging = std::env::temp_dir().join(format!("codex-plus-skill-bundle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&staging)
            .with_context(|| format!("创建临时目录失败：{}", staging.display()))?;
        let result = (|| -> anyhow::Result<SkillBundleImport> {
            extract_bundle_skills(&mut archive, &manifest, &staging)?;
            let installed: BTreeSet<String> = self
                .try_local_inventory()?
                .into_iter()
                .filter(|entry| entry.installed)
                .map(|entry| entry.id)
                .collect();
            let mut outcome = SkillBundleImport {
                groups: manifest.groups.clone(),
                ..Default::default()
            };
            for skill in &manifest.skills {
                let directory = staging.join(&skill.id);
                if installed.contains(&skill.id) {
                    outcome.existing.push(skill.id.clone());
                } else if !directory.join(SKILL_MANIFEST_FILE).is_file() {
                    outcome.errors.push(format!("{}：迁移包里没有它的 SKILL.md", skill.id));
                    continue;
                } else if let Err(error) = self.import_from_local_directory(&skill.id, &directory) {
                    outcome.errors.push(format!("{}：{error:#}", skill.id));
                    continue;
                } else {
                    outcome.imported.push(skill.id.clone());
                }
                for agent in &skill.agents {
                    // 这台机器上没有的 Agent 直接跳过。
                    if agent != "codex" && !self.agent_dirs.iter().any(|(known, _)| known == agent) {
                        continue;
                    }
                    if let Err(error) = self.set_enabled_for(agent, &skill.id, true) {
                        outcome.errors.push(format!("{}（启用到 {agent}）：{error:#}", skill.id));
                    }
                }
                outcome.skills.push(skill.clone());
            }
            Ok(outcome)
        })();
        let _ = std::fs::remove_dir_all(&staging);
        result
    }
}

/// 不进迁移包的文件和目录（#2852）：本机的密钥文件、版本库、依赖和缓存目录、日志。
/// 迁移包会被拷到别的机器、发给别人，这些要么敏感，要么换台机器就没用。
/// `.env.example` 这类给人照着填的模板照常打包。
fn is_left_out_of_bundles(name: &str) -> bool {
    const DIRECTORIES: &[&str] = &[".git", "node_modules", "__pycache__", ".venv", "venv", ".pytest_cache", ".mypy_cache"];
    const TEMPLATE_SUFFIXES: &[&str] = &[".example", ".sample", ".template"];
    let lower = name.to_ascii_lowercase();
    if DIRECTORIES.contains(&lower.as_str()) || lower == ".ds_store" || lower.ends_with(".log") {
        return true;
    }
    (lower == ".env" || lower.starts_with(".env."))
        && !TEMPLATE_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
}

/// 按导入时的规则逐项预检。枚举结束后只写这份清单，避免把临时文件或后来加入的内容写进包。
fn collect_bundle_dir(
    directory: &Path,
    prefix: &str,
    depth: usize,
    files: &mut Vec<BundleEntry>,
) -> anyhow::Result<()> {
    anyhow::ensure!(depth <= MAX_SKILL_COPY_DEPTH,
        "Skill 目录嵌套层级超过上限（{MAX_SKILL_COPY_DEPTH}）：{}", directory.display());
    let metadata = std::fs::symlink_metadata(directory)?;
    anyhow::ensure!(metadata.is_dir() && !metadata_is_link(&metadata), "目录已改变：{}", directory.display());
    files.push(BundleEntry { path: directory.to_path_buf(), archived: format!("{prefix}/"), metadata });
    let mut entries = std::fs::read_dir(directory)
        .with_context(|| format!("读取目录失败：{}", directory.display()))?
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        // 副本标记只属于那一份副本，不跟着走。
        if depth == 0 && name == MANAGED_COPY_MARKER {
            continue;
        }
        let name = name
            .to_str()
            .with_context(|| format!("文件名不是有效的 UTF-8：{}", entry.path().display()))?;
        if is_left_out_of_bundles(name) {
            continue;
        }
        anyhow::ensure!(!name.contains('\\'), "迁移包包含不安全路径：{name}");
        #[cfg(windows)]
        validate_windows_name(name)?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        anyhow::ensure!(!metadata_is_link(&metadata), "包含符号链接：{}", path.display());
        let archived = format!("{prefix}/{name}");
        if metadata.is_dir() {
            collect_bundle_dir(&path, &archived, depth + 1, files)?;
            continue;
        }
        anyhow::ensure!(metadata.is_file(), "包含特殊文件：{}", path.display());
        files.push(BundleEntry { path, archived, metadata });
    }
    Ok(())
}

fn write_bundle_entry<W: Write + Seek>(
    writer: &mut zip::ZipWriter<W>,
    entry: &BundleEntry,
) -> anyhow::Result<()> {
    let path = &entry.path;
    let metadata = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(!metadata_is_link(&metadata) && path.canonicalize()? == *path
        && metadata.file_type() == entry.metadata.file_type(), "打包期间路径已改变：{}", path.display());
    if metadata.is_dir() {
        writer.add_directory(&entry.archived, zip::write::SimpleFileOptions::default())?;
        return Ok(());
    }
    let expected = entry.metadata.len();
    let file = std::fs::File::open(path).with_context(|| format!("读取 {} 失败", path.display()))?;
    let current = file.metadata()?;
    anyhow::ensure!(current.is_file() && current.len() == expected && current.modified().ok() == entry.metadata.modified().ok(),
        "打包期间文件已改变：{}", path.display());
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    #[cfg(unix)]
    let options = {
        use std::os::unix::fs::PermissionsExt;
        options.unix_permissions(current.permissions().mode() & 0o777)
    };
    writer.start_file(&entry.archived, options)?;
    let copied = std::io::copy(&mut file.take(expected + 1), writer)?;
    let after = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(
        copied == expected && after.is_file() && !metadata_is_link(&after)
            && after.len() == expected && after.modified().ok() == current.modified().ok(),
        "打包期间文件已改变：{}", path.display()
    );
    Ok(())
}

fn read_bundle_manifest<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
) -> anyhow::Result<SkillBundleManifest> {
    let mut entry = archive
        .by_name(SKILL_BUNDLE_MANIFEST_FILE)
        .context("这不是 Codex++ 的 Skill 迁移包（缺少清单）")?;
    let declared = entry.size();
    anyhow::ensure!(declared <= SKILL_BUNDLE_MANIFEST_LIMIT_BYTES, "迁移包的清单过大");
    let mut total = 0;
    let bytes = read_bounded_zip_entry(&mut entry, declared, &mut total, SKILL_BUNDLE_MANIFEST_LIMIT_BYTES)?;
    let manifest: SkillBundleManifest =
        serde_json::from_slice(&bytes).context("迁移包的清单无法解析")?;
    anyhow::ensure!(manifest.format == SKILL_BUNDLE_FORMAT, "这不是 Codex++ 的 Skill 迁移包");
    anyhow::ensure!(
        manifest.version <= SKILL_BUNDLE_VERSION,
        "迁移包来自更新版本的 Codex++，请升级后再导入"
    );
    anyhow::ensure!(!manifest.skills.is_empty(), "迁移包里没有 Skill");
    let mut seen = BTreeSet::new();
    for skill in &manifest.skills {
        validate_skill_id(&skill.id)?;
        anyhow::ensure!(!skill.id.starts_with('.'), "非法的 skill id：{}", skill.id);
        anyhow::ensure!(seen.insert(skill.id.as_str()), "迁移包里有重复的 Skill：{}", skill.id);
    }
    Ok(manifest)
}

/// 把清单里列出的 Skill 解到 `staging/<id>/`。清单之外的条目不解；
/// 路径越界、符号链接、解压后超过上限都拒绝。
fn extract_bundle_skills<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    manifest: &SkillBundleManifest,
    staging: &Path,
) -> anyhow::Result<()> {
    let ids: BTreeSet<&str> = manifest.skills.iter().map(|skill| skill.id.as_str()).collect();
    let prefix = format!("{SKILL_BUNDLE_SKILLS_DIR}/");
    let mut total_size = 0;
    for index in 0..archive.len() {
        let mut file = archive
            .by_index(index)
            .with_context(|| format!("读取迁移包条目 {index} 失败"))?;
        let name = file.name().to_string();
        let Some(inner) = name.strip_prefix(&prefix) else {
            continue;
        };
        anyhow::ensure!(!name.contains('\\'), "迁移包包含不安全路径：{name}");
        let (id, rest) = inner.split_once('/').unwrap_or((inner, ""));
        if !ids.contains(id) {
            continue;
        }
        anyhow::ensure!(!file.is_symlink(), "Skill 中不允许包含符号链接：{name}");
        let rest = rest.trim_end_matches('/');
        let output = if rest.is_empty() {
            staging.join(id)
        } else {
            anyhow::ensure!(
                rest.split('/').all(|part| !part.is_empty() && part != "." && part != ".."),
                "迁移包包含不安全路径：{name}"
            );
            #[cfg(windows)]
            for part in rest.split('/') {
                validate_windows_name(part)?;
            }
            staging.join(id).join(safe_relative_path(rest)?)
        };
        if file.is_dir() {
            std::fs::create_dir_all(&output)
                .with_context(|| format!("创建目录失败：{}", output.display()))?;
            continue;
        }
        anyhow::ensure!(!rest.is_empty(), "迁移包包含不安全路径：{name}");
        let declared = file.size();
        let contents = read_bounded_zip_entry(&mut file, declared, &mut total_size, REPO_ZIP_UNPACKED_LIMIT_BYTES)
            .with_context(|| format!("读取迁移包条目 {name} 失败"))?;
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建目录失败：{}", parent.display()))?;
        }
        std::fs::write(&output, &contents)
            .with_context(|| format!("写入 {} 失败", output.display()))?;
        #[cfg(unix)]
        if let Some(mode) = file.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&output, std::fs::Permissions::from_mode(mode & 0o777))
                .with_context(|| format!("设置文件权限失败：{}", output.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager(root: &Path) -> SkillsManager {
        SkillsManager::new(
            root.join("skills"),
            root.join("skill-backups"),
            root.join("skills.json"),
            root.join("codex-home"),
        )
        .with_agent_dirs(vec![
            ("claude".into(), root.join("claude-skills")),
            ("grok".into(), root.join("grok-skills")),
        ])
    }

    fn write_skill(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\nbody of {name}")).unwrap();
        std::fs::write(dir.join("scripts").join("run.sh"), "#!/bin/sh\n").unwrap();
    }

    fn selection(id: &str, group: &str) -> SkillBundleSelection {
        SkillBundleSelection { id: id.into(), group: group.into() }
    }

    fn entry<'a>(entries: &'a [SkillEntry], id: &str) -> &'a SkillEntry {
        entries.iter().find(|item| item.id == id && item.installed).unwrap()
    }

    fn bundle_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for &(name, contents) in entries {
            writer.start_file(name, options).unwrap();
            writer.write_all(contents).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn manifest_json(ids: &[&str]) -> Vec<u8> {
        serde_json::to_vec(&SkillBundleManifest {
            format: SKILL_BUNDLE_FORMAT.into(),
            version: SKILL_BUNDLE_VERSION,
            skills: ids.iter().map(|id| SkillBundleSkill { id: id.to_string(), ..Default::default() }).collect(),
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn bundle_round_trip_restores_files_groups_and_agent_state() {
        let old = tempfile::tempdir().unwrap();
        let source = manager(old.path());
        let external = old.path().join("external");
        write_skill(&external.join("alpha"), "Alpha");
        write_skill(&external.join("beta"), "Beta");
        source.import_from_local_directory("alpha", &external.join("alpha")).unwrap();
        source.import_from_local_directory("beta", &external.join("beta")).unwrap();
        source.set_enabled_for("codex", "alpha", true).unwrap();
        source.set_enabled_for("grok", "alpha", true).unwrap();
        source.set_enabled_for("claude", "beta", true).unwrap();

        let package = old.path().join("skills.zip");
        let exported = source
            .export_skill_bundle(
                &[selection("alpha", "custom:Workflow"), selection("beta", ""), selection("missing", "")],
                &["custom:Unused".into(), "custom:Workflow".into()],
                &package,
            )
            .unwrap();
        assert_eq!(exported.exported, vec!["alpha", "beta"]);
        assert_eq!(exported.errors.len(), 1, "没安装的跳过并记下原因");
        assert!(exported.errors[0].starts_with("missing："));
        // 没留下临时文件。
        let leftovers: Vec<_> = std::fs::read_dir(old.path()).unwrap().flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".codex-plus-skill-bundle-"))
            .collect();
        assert!(leftovers.is_empty());

        let new = tempfile::tempdir().unwrap();
        let target = manager(new.path());
        let imported = target.import_skill_bundle(&package).unwrap();
        assert_eq!(imported.imported, vec!["alpha", "beta"]);
        assert!(imported.existing.is_empty());
        assert!(imported.errors.is_empty(), "{:?}", imported.errors);
        assert_eq!(imported.groups, vec!["custom:Workflow"], "只带用到的分组");
        assert_eq!(imported.skills[0].group, "custom:Workflow");
        assert_eq!(imported.skills[0].agents, vec!["codex", "grok"]);
        assert_eq!(imported.skills[1].agents, vec!["claude"]);

        let inventory = target.try_local_inventory().unwrap();
        let alpha = entry(&inventory, "alpha");
        assert_eq!(alpha.name, "Alpha");
        assert_eq!(alpha.repo_key, LOCAL_IMPORT_REPO_KEY);
        assert!(alpha.agents.contains(&"codex".to_string()) && alpha.agents.contains(&"grok".to_string()));
        assert!(!alpha.agents.contains(&"claude".to_string()));
        assert_eq!(entry(&inventory, "beta").agents, vec!["claude"]);
        assert_eq!(
            std::fs::read_to_string(target.source_dir().join("alpha").join("scripts").join("run.sh")).unwrap(),
            "#!/bin/sh\n"
        );
        assert!(!target.source_dir().join("alpha").join(MANAGED_COPY_MARKER).exists());
    }

    #[test]
    fn importing_keeps_existing_skill_files_and_only_restores_state() {
        let old = tempfile::tempdir().unwrap();
        let source = manager(old.path());
        write_skill(&old.path().join("external").join("alpha"), "Packaged");
        source.import_from_local_directory("alpha", &old.path().join("external").join("alpha")).unwrap();
        source.set_enabled_for("claude", "alpha", true).unwrap();
        let package = old.path().join("skills.zip");
        source.export_skill_bundle(&[selection("alpha", "custom:Kept")], &["custom:Kept".into()], &package).unwrap();

        let new = tempfile::tempdir().unwrap();
        let target = manager(new.path());
        write_skill(&new.path().join("external").join("alpha"), "Local");
        target.import_from_local_directory("alpha", &new.path().join("external").join("alpha")).unwrap();

        let imported = target.import_skill_bundle(&package).unwrap();
        assert!(imported.imported.is_empty());
        assert_eq!(imported.existing, vec!["alpha"]);
        assert!(imported.errors.is_empty(), "{:?}", imported.errors);
        assert_eq!(imported.skills[0].group, "custom:Kept");
        let manifest = std::fs::read_to_string(target.source_dir().join("alpha").join("SKILL.md")).unwrap();
        assert!(manifest.contains("name: Local"), "本机已有的文件不被迁移包覆盖");
        let inventory = target.try_local_inventory().unwrap();
        assert!(entry(&inventory, "alpha").agents.contains(&"claude".to_string()));
    }

    #[test]
    fn export_requires_a_current_version_and_agent_choice_for_different_copies() {
        for old_managed_source in [false, true] {
            let old = tempfile::tempdir().unwrap();
            let source = manager(old.path());
            let original = if old_managed_source {
                let external = old.path().join("external/alpha");
                write_skill(&external, "Old");
                source.import_from_local_directory("alpha", &external).unwrap();
                source.source_dir().join("alpha")
            } else {
                let path = source.linked_dir().join("alpha");
                write_skill(&path, "Old");
                path
            };
            let claude = old.path().join("claude-skills/alpha");
            write_skill(&claude, "Current");
            let selected = [selection("alpha", "custom:Workflow")];
            let package = old.path().join("skills.zip");
            let error = source.export_skill_bundle(&selected, &[], &package).unwrap_err();
            assert!(format!("{error:#}").contains("选择要导出的版本"), "{error:#}");
            assert!(!package.exists());

            let revision = source.local_versions("alpha").unwrap().into_iter()
                .find(|version| version.root == "claude").unwrap().revision.unwrap();
            let mut choice = SkillBundleVersionChoice { root: "claude".into(), revision, agents: BTreeSet::new() };
            let export = |choice: &SkillBundleVersionChoice| {
                source.export_skill_bundle_with_versions(&selected, &[], &package,
                    &BTreeMap::from([("alpha".into(), choice.clone())]))
            };
            assert!(export(&choice).is_err(), "启用范围变了需要重新确认");
            choice.agents.insert("claude".into());
            if !old_managed_source {
                choice.agents.insert("codex".into());
            }
            assert_eq!(export(&choice).unwrap().exported, ["alpha"]);
            let new = tempfile::tempdir().unwrap();
            let target = manager(new.path());
            let imported = target.import_skill_bundle(&package).unwrap();
            assert!(imported.errors.is_empty(), "{:?}", imported.errors);
            assert_eq!(imported.skills[0].name, "Current");
            assert_eq!(imported.skills[0].agents.iter().cloned().collect::<BTreeSet<_>>(), choice.agents);
            let chosen = std::fs::read(claude.join(SKILL_MANIFEST_FILE)).unwrap();
            for agent in &choice.agents {
                let path = target.version_root(agent).unwrap().join("alpha/SKILL.md");
                assert_eq!(std::fs::read(path).unwrap(), chosen);
            }
            assert!(std::fs::read_to_string(original.join(SKILL_MANIFEST_FILE)).unwrap().contains("Old"));
            write_skill(&claude, "LateEdit");
            assert!(export(&choice).is_err(), "内容改变后旧选择失效");
        }
    }

    #[test]
    fn export_skips_unknown_codex_state_until_rules_can_be_read() {
        let temp = tempfile::tempdir().unwrap();
        let source = manager(temp.path());
        write_skill(&source.linked_dir().join("alpha"), "Alpha");
        write_skill(&source.linked_dir().join("beta"), "Beta");
        let config = temp.path().join("codex-home/config.toml");
        std::fs::write(&config, "[[skills.config]]\npath='skills/alpha/SKILL.md'\nenabled='invalid'\n").unwrap();
        let package = temp.path().join("skills.zip");
        let selected = [selection("alpha", ""), selection("beta", "")];
        let error = source.export_skill_bundle(&selected[..1], &[], &package).unwrap_err();
        assert!(format!("{error:#}").contains("Codex 状态未知"), "{error:#}");
        assert!(!package.exists());
        let outcome = source.export_skill_bundle(&selected, &[], &package).unwrap();
        assert_eq!(outcome.exported, ["beta"]);
        assert!(outcome.errors[0].contains("alpha：Codex 状态未知"));
        std::fs::write(&config, "[[skills.config]]\npath='skills/alpha/SKILL.md'\nenabled=false\n").unwrap();
        assert_eq!(source.export_skill_bundle(&selected, &[], &package).unwrap().exported, ["alpha", "beta"]);
        let target = manager(&temp.path().join("target"));
        let imported = target.import_skill_bundle(&package).unwrap();
        assert!(imported.skills[0].agents.is_empty());
        assert_eq!(imported.skills[1].agents, ["codex"]);
    }

    #[test]
    fn export_rejects_oversize_files_combined_sizes_and_manifest_before_replacing_destination() {
        let temp = tempfile::tempdir().unwrap();
        let source = manager(temp.path());
        let package = temp.path().join("existing.zip");
        std::fs::write(&package, "previous").unwrap();
        let alpha = source.linked_dir().join("alpha");
        let beta = source.linked_dir().join("beta");
        write_skill(&alpha, "Alpha");
        write_skill(&beta, "Beta");
        let large = std::fs::File::create(alpha.join("large")).unwrap();
        let second = std::fs::File::create(beta.join("large")).unwrap();
        let selected = [selection("alpha", ""), selection("beta", "")];
        large.set_len(REPO_ZIP_UNPACKED_LIMIT_BYTES + 1).unwrap();
        let error = source.export_skill_bundle(&selected[..1], &[], &package).unwrap_err().to_string();
        assert!(error.contains("256 MiB") && error.contains("alpha/large"), "{error}");
        large.set_len(REPO_ZIP_UNPACKED_LIMIT_BYTES / 2).unwrap();
        second.set_len(REPO_ZIP_UNPACKED_LIMIT_BYTES / 2).unwrap();
        let error = source.export_skill_bundle(&selected, &[], &package).unwrap_err().to_string();
        assert!(error.contains("256 MiB") && error.contains("beta/large"), "{error}");
        large.set_len(0).unwrap();
        let group = "x".repeat(SKILL_BUNDLE_MANIFEST_LIMIT_BYTES as usize);
        let error = source.export_skill_bundle(&[selection("alpha", &group)], &[], &package).unwrap_err();
        assert!(format!("{error:#}").contains("清单过大"), "{error:#}");
        assert_eq!(std::fs::read_to_string(&package).unwrap(), "previous");
    }

    #[test]
    fn export_rejects_destination_inside_any_selected_directory_or_alias() {
        let temp = tempfile::tempdir().unwrap();
        let source = manager(temp.path());
        let alpha = source.linked_dir().join("alpha");
        write_skill(&alpha, "Alpha");
        write_skill(&temp.path().join("claude-skills/beta"), "Beta");
        let selected = [selection("beta", ""), selection("alpha", "")];
        let dir = alpha.join("scripts");
        let package = dir.join("previous.zip");
        let export = |path: &Path| source.export_skill_bundle(&selected, &[], path);
        assert!(export(&package).is_err());
        assert!(!package.exists());
        std::fs::write(&package, "previous").unwrap();
        assert!(export(&package).is_err());
        #[cfg(unix)]
        {
            let alias = temp.path().join("alias");
            std::os::unix::fs::symlink(&dir, &alias).unwrap();
            assert!(export(&alias.join("previous.zip")).is_err());
            let file_alias = temp.path().join("alias.zip");
            std::os::unix::fs::symlink(&package, &file_alias).unwrap();
            assert!(export(&file_alias).is_err());
            assert_eq!(std::fs::read_link(&file_alias).unwrap(), package);
        }
        assert_eq!(std::fs::read_to_string(&package).unwrap(), "previous");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 2);
    }

    #[test]
    fn export_keeps_the_importable_depth_and_reports_excessive_nesting_per_skill() {
        let temp = tempfile::tempdir().unwrap();
        let source = manager(temp.path());
        for (id, depth) in [("valid", MAX_SKILL_COPY_DEPTH), ("deep", MAX_SKILL_COPY_DEPTH + 1)] {
            let mut directory = source.linked_dir().join(id);
            write_skill(&directory, id);
            for _ in 0..depth {
                directory.push("nested");
            }
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("data"), id).unwrap();
        }
        let package = temp.path().join("skills.zip");
        let selected = [selection("deep", ""), selection("valid", "")];
        let exported = source.export_skill_bundle(&selected, &[], &package).unwrap();
        assert_eq!(exported.exported, ["valid"]);
        assert!(exported.errors[0].contains("deep") && exported.errors[0].contains("嵌套层级"));
        let imported = manager(&temp.path().join("target")).import_skill_bundle(&package).unwrap();
        assert_eq!(imported.imported, ["valid"]);
        assert!(imported.errors.is_empty(), "{:?}", imported.errors);
    }

    /// #2852：密钥文件、版本库、依赖和缓存目录、日志不进迁移包。
    #[test]
    fn export_leaves_out_secrets_caches_and_logs() {
        let temp = tempfile::tempdir().unwrap();
        let manager = manager(temp.path());
        let external = temp.path().join("external").join("alpha");
        write_skill(&external, "Alpha");
        manager.import_from_local_directory("alpha", &external).unwrap();
        let installed = manager.source_dir().join("alpha");
        for (path, contents) in [
            (".env", "API_KEY=sk-live-secret"),
            (".env.local", "TOKEN=secret"),
            (".env.example", "API_KEY="),
            (".DS_Store", ""),
            ("debug.log", "log"),
            (".git/config", "[core]"),
            ("node_modules/pkg/index.js", "module.exports = 1"),
            ("scripts/__pycache__/run.cpython-312.pyc", "pyc"),
            ("scripts/.env", "NESTED=secret"),
            ("scripts/helper.py", "print(1)"),
        ] {
            let path = installed.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        // 依赖目录里常有符号链接（node_modules/.bin）：整个目录不打包，也就不该因此导出失败。
        #[cfg(unix)]
        {
            std::fs::create_dir_all(installed.join("node_modules").join(".bin")).unwrap();
            std::os::unix::fs::symlink("../pkg/index.js", installed.join("node_modules").join(".bin").join("pkg")).unwrap();
        }

        let package = temp.path().join("skills.zip");
        manager.export_skill_bundle(&[selection("alpha", "")], &[], &package).unwrap();
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&package).unwrap()).unwrap();
        let mut names: Vec<String> = (0..archive.len())
            .map(|index| archive.by_index(index).unwrap().name().to_string())
            .filter(|name| name.starts_with("skills/alpha/") && !name.ends_with('/'))
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "skills/alpha/.env.example",
                "skills/alpha/SKILL.md",
                "skills/alpha/scripts/helper.py",
                "skills/alpha/scripts/run.sh",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn export_skips_skills_with_symlinks_and_fails_when_nothing_is_left() {
        let temp = tempfile::tempdir().unwrap();
        let manager = manager(temp.path());
        write_skill(&temp.path().join("external").join("alpha"), "Alpha");
        manager.import_from_local_directory("alpha", &temp.path().join("external").join("alpha")).unwrap();
        std::os::unix::fs::symlink("SKILL.md", manager.source_dir().join("alpha").join("link")).unwrap();
        let package = temp.path().join("skills.zip");
        let error = manager.export_skill_bundle(&[selection("alpha", "")], &[], &package).unwrap_err();
        assert!(format!("{error:#}").contains("符号链接"), "{error:#}");
        assert!(!package.exists(), "失败时不留下半个包");
        assert!(manager.export_skill_bundle(&[], &[], &package).is_err());

        write_skill(&manager.linked_dir().join("beta"), "Beta");
        let selected = [selection("alpha", "custom:Work"), selection("beta", "custom:Work")];
        let exported = manager.export_skill_bundle(&selected, &["custom:Work".into()], &package).unwrap();
        assert_eq!(exported.exported, ["beta"]);
        assert_eq!(exported.errors.len(), 1);
        assert!(exported.errors[0].contains("alpha") && exported.errors[0].contains("符号链接"));
        let target = self::manager(&temp.path().join("target"));
        let imported = target.import_skill_bundle(&package).unwrap();
        assert_eq!(imported.groups, ["custom:Work"]);
        assert_eq!(imported.imported, ["beta"]);
        assert!(imported.errors.is_empty());

        // 已启用的受控源在库存阶段就会发现软链错误，报告也应保留具体原因。
        std::os::unix::fs::symlink(manager.source_dir().join("alpha"), manager.linked_dir().join("alpha")).unwrap();
        let exported = manager.export_skill_bundle(&selected, &[], &package).unwrap();
        assert_eq!(exported.exported, ["beta"]);
        assert!(exported.errors[0].contains("符号链接"), "{:?}", exported.errors);
    }

    #[test]
    fn import_rejects_foreign_archives_unsafe_paths_and_newer_versions() {
        let temp = tempfile::tempdir().unwrap();
        let manager = manager(temp.path());
        let write = |name: &str, bytes: Vec<u8>| {
            let path = temp.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };

        let not_zip = write("plain.zip", b"not a zip".to_vec());
        assert!(manager.import_skill_bundle(&not_zip).is_err());

        let foreign = write("foreign.zip", bundle_zip(&[("skills/alpha/SKILL.md", b"alpha")]));
        let error = manager.import_skill_bundle(&foreign).unwrap_err();
        assert!(format!("{error:#}").contains("缺少清单"), "{error:#}");

        let newer = serde_json::json!({ "format": SKILL_BUNDLE_FORMAT, "version": SKILL_BUNDLE_VERSION + 1, "skills": [{ "id": "alpha" }] });
        let newer = write("newer.zip", bundle_zip(&[(SKILL_BUNDLE_MANIFEST_FILE, newer.to_string().as_bytes())]));
        assert!(format!("{:#}", manager.import_skill_bundle(&newer).unwrap_err()).contains("升级"));

        for id in ["../escape", ".hidden", "a/b"] {
            let bad_id = write("bad-id.zip", bundle_zip(&[(SKILL_BUNDLE_MANIFEST_FILE, &manifest_json(&[id]))]));
            assert!(manager.import_skill_bundle(&bad_id).is_err(), "{id}");
        }

        let escape = write("escape.zip", bundle_zip(&[
            (SKILL_BUNDLE_MANIFEST_FILE, &manifest_json(&["alpha"])),
            ("skills/alpha/SKILL.md", b"alpha"),
            ("skills/alpha/../../escape.txt", b"escape"),
        ]));
        let error = manager.import_skill_bundle(&escape).unwrap_err();
        assert!(format!("{error:#}").contains("不安全路径"), "{error:#}");
        assert!(manager.try_local_inventory().unwrap().iter().all(|item| item.id != "alpha"), "整包拒绝，不装任何 Skill");

        // 清单之外的目录不解；清单里有、包里没文件的记为失败，其余照常导入。
        let partial = write("partial.zip", bundle_zip(&[
            (SKILL_BUNDLE_MANIFEST_FILE, &manifest_json(&["alpha", "ghost"])),
            ("skills/alpha/SKILL.md", b"---\nname: Alpha\n---\n"),
            ("skills/unlisted/SKILL.md", b"unlisted"),
        ]));
        let imported = manager.import_skill_bundle(&partial).unwrap();
        assert_eq!(imported.imported, vec!["alpha"]);
        assert_eq!(imported.errors.len(), 1);
        assert!(imported.errors[0].starts_with("ghost："));
        assert!(!manager.source_dir().join("unlisted").exists());
    }
}
