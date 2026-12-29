//! 联合更新只接受已识别的安装布局，前端不传下载地址、命令或写入路径。
use super::*;
use crate::settings::SettingsStore;
use std::fs;
use std::sync::LazyLock;

mod node;
use node::{NodeRuntime, node_config};

#[cfg(test)]
mod tests;

const REA: &str = "reverse-engineer-anything";
const IMPECCABLE: &str = "impeccable";

// 发布包的仓库、文件名和引擎约定仅来自受信任的内置配方。
struct Release {
    id: &'static str,
    package: &'static str,
    repo: &'static str,
    archive: &'static str,
    engine: &'static str,
}

const RELEASES: &[Release] = &[Release {
    id: IMPECCABLE,
    package: IMPECCABLE,
    repo: "pbakaus/impeccable",
    archive: "universal.zip",
    engine: IMPECCABLE,
}];

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallerLink {
    id: String,
    mcp_id: Option<String>,
    kind: &'static str,
    package: String,
    auto_check: bool,
    issue: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Receipt {
    version: String,
    entry: Option<PathBuf>,
    #[serde(default)]
    mcp_id: Option<String>,
    #[serde(default)]
    published_entry: Option<PathBuf>,
    backups: BTreeMap<String, (String, [u8; 32])>,
    published: Vec<SkillPublishedSnapshot>,
}

impl Receipt {
    pub(super) fn contains_backup(&self, id: &str) -> bool {
        self.backups.values().any(|(key, _)| key == id)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallerInfo {
    id: String,
    mcp_id: Option<String>,
    kind: &'static str,
    auto_check: bool,
    root: String,
    package: String,
    version: String,
    skill_version: String,
    engine_version: Option<String>,
    entry: Option<PathBuf>,
    enabled: bool,
    targets: BTreeMap<String, PathBuf>,
    #[serde(skip)]
    digests: BTreeMap<String, [u8; 32]>,
    independent: Vec<PathBuf>,
    revision: String,
    previous_version: Option<String>,
    aligned: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InstallerRequest {
    id: String,
    root: String,
    revision: String,
    version: String,
    rollback: bool,
}

// 下载只排斥同一管理目录的同名安装；实际发布仍由 skills_coordination 串行复核。
static UPDATES: LazyLock<Mutex<BTreeSet<(PathBuf, String)>>> = LazyLock::new(Mutex::default);

struct InstallerPermit((PathBuf, String));

impl InstallerPermit {
    fn acquire(manager: &SkillsManager, id: &str) -> anyhow::Result<Self> {
        let root = manager.state_path.parent().context("缺少安装器状态目录")?;
        let key = (
            coordination_path(root)
                .context("无法核实安装器状态目录")?
                .normalized,
            id.to_owned(),
        );
        let mut updates = UPDATES.lock().expect("安装器协调锁中毒");
        anyhow::ensure!(
            !updates
                .iter()
                .any(|(path, skill)| *path == key.0 && skill_names_may_alias(skill, id)),
            "此安装器正在执行其他操作"
        );
        updates.insert(key.clone());
        Ok(Self(key))
    }
}

impl Drop for InstallerPermit {
    fn drop(&mut self) {
        UPDATES.lock().expect("安装器协调锁中毒").remove(&self.0);
    }
}

fn release(id: &str) -> anyhow::Result<&'static Release> {
    RELEASES
        .iter()
        .find(|r| r.id == id)
        .context("没有匹配的发布安装器")
}

fn release_version(version: &str) -> anyhow::Result<[u32; 3]> {
    let parts: Vec<_> = version
        .split('.')
        .map(str::parse::<u32>)
        .collect::<Result<_, _>>()?;
    let parts: [u32; 3] = parts
        .try_into()
        .map_err(|_| anyhow::anyhow!("无法识别发布版本"))?;
    anyhow::ensure!(
        version == format!("{}.{}.{}", parts[0], parts[1], parts[2]),
        "发布版本无效"
    );
    Ok(parts)
}

fn engine_asset(recipe: &Release) -> anyhow::Result<(String, String, String)> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        value @ ("windows" | "linux") => value,
        _ => anyhow::bail!("此系统没有配套引擎"),
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => anyhow::bail!("此架构没有配套引擎"),
    };
    let platform = format!("{os}-{arch}");
    let exe = std::env::consts::EXE_SUFFIX;
    Ok((
        format!("{}-{platform}{exe}", recipe.engine),
        platform,
        format!("{}{exe}", recipe.engine),
    ))
}

fn engine_info(recipe: &Release, skill: &Path) -> anyhow::Result<(String, String, PathBuf)> {
    let (asset, platform, binary) = engine_asset(recipe)?;
    let scripts = skill.join("scripts");
    let version = fs::read_to_string(scripts.join("VERSION"))?
        .trim()
        .to_owned();
    release_version(&version)?;
    let manifest = fs::read_to_string(scripts.join("engine-checksums.txt"))?;
    let digest = manifest
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            if parts.next()? == version && parts.next()? == asset {
                parts.next()
            } else {
                None
            }
        })
        .context("发布包未提供当前平台的引擎校验值")?;
    Ok((
        version,
        digest.into(),
        scripts.join("bin").join(platform).join(binary),
    ))
}

async fn download(client: &reqwest::Client, url: &str) -> anyhow::Result<Vec<u8>> {
    let response = client
        .get(url)
        .timeout(Duration::from_secs(90))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| e.without_url())
        .context("无法读取安装器发布源")?;
    read_repo_zip_response(response).await
}

impl InstallerInfo {
    pub async fn latest(&self, revision: Option<&str>) -> anyhow::Result<String> {
        // 非预置包必须来自前端刚展示并确认过的本地关联，不能由调用方传入包名。
        anyhow::ensure!(
            revision == Some(self.revision.as_str()) || revision.is_none() && self.auto_check,
            "安装器关联已改变或未确认，请重新检查"
        );
        Ok(latest_public_package(&self.package).await?.version)
    }
}

#[derive(Deserialize)]
struct NpmRelease {
    name: String,
    version: String,
    dist: Value,
}

async fn latest_public_package(package: &str) -> anyhow::Result<NpmRelease> {
    let url = format!(
        "https://registry.npmjs.org/{}/latest",
        package.replace('/', "%2f")
    );
    let meta: NpmRelease = serde_json::from_slice(&download(&github_client().await?, &url).await?)?;
    anyhow::ensure!(meta.name == package, "npm 发布包名称不符");
    release_version(&meta.version)?;
    Ok(meta)
}

// universal.zip 按客户端分多个根目录；只解出目标，绝不运行下载的安装脚本。
fn unpack_release(recipe: &Release, bytes: &[u8], root: &str, skill: &Path) -> anyhow::Result<()> {
    let client = if root == "shared" { "agents" } else { root };
    let prefix = format!(".{client}/skills/{}/", recipe.id);
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    ensure_zip_entry_count(&archive)?;
    let mut total = 0;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index)?;
        let Some(name) = file.name().strip_prefix(&prefix) else {
            continue;
        };
        if file.is_dir() {
            continue;
        }
        anyhow::ensure!(
            !file.is_symlink()
                && !name.contains(['\\', ':'])
                && name
                    .split('/')
                    .all(|part| !part.is_empty() && !part.ends_with(['.', ' '])),
            "发布包包含不安全路径"
        );
        let path = skill.join(safe_relative_path(name)?);
        let size = file.size();
        let data =
            read_bounded_zip_entry(&mut file, size, &mut total, REPO_ZIP_UNPACKED_LIMIT_BYTES)?;
        fs::create_dir_all(path.parent().unwrap())?;
        std::io::Write::write_all(&mut fs::File::create_new(&path)?, &data)?;
        #[cfg(unix)]
        if let Some(mode) = file.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(mode & 0o777))?;
        }
    }
    anyhow::ensure!(
        skill.join(SKILL_MANIFEST_FILE).is_file(),
        "发布包缺少对应 Agent 的 Skill"
    );
    Ok(())
}

async fn stage_release(
    recipe: &'static Release,
    dir: PathBuf,
    root: String,
    version: String,
) -> anyhow::Result<PathBuf> {
    let client = github_client().await?;
    let base = format!("https://github.com/{}/releases/download", recipe.repo);
    let tag = format!("skill-v{version}");
    let url = format!(
        "https://api.github.com/repos/{}/releases/tags/{tag}",
        recipe.repo
    );
    let release: Value = serde_json::from_slice(&download(&client, &url).await?)?;
    let expected = release["assets"]
        .as_array()
        .and_then(|list| list.iter().find(|a| a["name"] == recipe.archive))
        .and_then(|a| a["digest"].as_str())
        .context("发布包缺少 GitHub 校验值")?
        .to_owned();
    let bytes = download(&client, &format!("{base}/{tag}/{}", recipe.archive)).await?;
    let (skill, engine, digest, binary) =
        tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            anyhow::ensure!(
                format!("sha256:{:x}", Sha256::digest(&bytes)) == expected,
                "安装器发布包校验失败"
            );
            let skill = dir;
            unpack_release(recipe, &bytes, &root, &skill)?;
            anyhow::ensure!(
                skill_declared_version(&skill).as_ref() == Some(&version),
                "发布包与 Skill 版本不符"
            );
            let (engine, digest, binary) = engine_info(recipe, &skill)?;
            Ok((skill, engine, digest, binary))
        })
        .await??;
    let asset = engine_asset(recipe)?.0;
    let bytes = download(&client, &format!("{base}/engine-v{engine}/{asset}")).await?;
    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        anyhow::ensure!(
            format!("{:x}", Sha256::digest(&bytes)) == digest,
            "安装器引擎校验失败"
        );
        fs::create_dir_all(binary.parent().unwrap())?;
        std::io::Write::write_all(&mut fs::File::create_new(&binary)?, &bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
        }
        Ok(skill)
    })
    .await?
}

async fn stage_node(
    dir: &Path,
    info: &InstallerInfo,
    release: &NpmRelease,
) -> anyhow::Result<(PathBuf, PathBuf)> {
    let version = &release.version;
    let integrity = release.dist["integrity"]
        .as_str()
        .filter(|s| s.starts_with("sha512-"))
        .context("npm 发布包未提供 SHA-512 完整性记录")?;
    anyhow::ensure!(
        release.dist["tarball"] == node::tarball(&info.package, version),
        "npm 发布包不在已确认的公共来源"
    );
    let npm = crate::dsh_plugins::locate_program("npm")
        .filter(|p| p.is_absolute())
        .context("未找到 npm，请安装包含 npm 的 Node.js")?;
    // 不沿用用户或工具链的 scope registry、鉴权、执行脚本或全局安装配置。
    let isolated = || {
        let mut command = tokio::process::Command::new(&npm);
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .to_ascii_lowercase()
                .starts_with("npm_config_")
            {
                command.env_remove(name);
            }
        }
        command
            .env_remove("NODE_OPTIONS")
            .env_remove("NODE_PATH")
            .env("npm_config_userconfig", dir.join("user.npmrc"))
            .env("npm_config_globalconfig", dir.join("global.npmrc"))
            .env("npm_config_update_notifier", "false")
            .current_dir(dir)
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null());
        #[cfg(windows)]
        command.creation_flags(crate::windows_create_no_window());
        command
    };
    let mut command = isolated();
    command.args([
        "install",
        "--ignore-scripts",
        "--no-audit",
        "--no-fund",
        "--no-bin-links",
        "--no-global",
        "--no-workspaces",
        "--package-lock",
        "--save-exact",
        "--registry=https://registry.npmjs.org/",
        "--fetch-retries=1",
    ]);
    if info.id != REA {
        // 老版本会忽略未知选项，且即使只生成 lock 也会先请求非 registry 来源。
        let probe = tokio::time::timeout(
            Duration::from_secs(10),
            isolated().arg("--version").output(),
        )
        .await
        .context("核实 npm 版本超时")??;
        anyhow::ensure!(probe.status.success(), "无法核实 npm 版本");
        let installed = std::str::from_utf8(&probe.stdout)?.trim();
        anyhow::ensure!(
            release_version(installed)? >= [11, 17, 0],
            "通用联合更新需要 npm 11.17 或更高版本，当前为 {installed}；未下载安装包"
        );
        command.args([
            "--allow-git=none",
            "--allow-remote=none",
            "--allow-file=none",
            "--allow-directory=none",
        ]);
    }
    command.arg(format!("{}@{version}", info.package));
    fs::write(dir.join("package.json"), r#"{"private":true}"#)?;
    let result = tokio::time::timeout(Duration::from_secs(240), command.output())
        .await
        .context("npm 下载配套运行时超时")??;
    if !result.status.success() {
        let error = String::from_utf8_lossy(&result.stderr);
        let code = error
            .lines()
            .find_map(|line| line.strip_prefix("npm error code "))
            .filter(|s| s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
            .unwrap_or("npm");
        anyhow::bail!("配套依赖安装失败（{code}），请检查 npm 和网络；未切换运行时");
    }
    node::verify_registry(dir, &info.package, version, Some(integrity))?;
    let current = info.entry.as_ref().unwrap();
    let entry = dir.join(current.strip_prefix(node::project(current)?)?);
    let runtime = NodeRuntime::read(&entry, &info.id, &info.package)?;
    anyhow::ensure!(runtime.version == *version, "运行时发布版本已改变");
    Ok((entry, runtime.skill))
}

impl SkillsManager {
    pub fn list_skill_installers(&self) -> anyhow::Result<Vec<InstallerLink>> {
        let mut links = self.node_installers()?;
        for recipe in RELEASES {
            for dir in [
                Some(self.linked_dir().as_path()),
                self.shared_skills_dir(),
                self.agent_dirs
                    .iter()
                    .find(|(agent, _)| agent == "claude")
                    .map(|(_, dir)| dir.as_path()),
            ]
            .into_iter()
            .flatten()
            {
                let path = dir.join(recipe.id);
                if path.join("scripts/engine-checksums.txt").try_exists()?
                    && path.join(SKILL_MANIFEST_FILE).is_file()
                {
                    links.push(InstallerLink {
                        id: recipe.id.into(),
                        mcp_id: None,
                        kind: "release",
                        package: recipe.package.into(),
                        auto_check: true,
                        issue: None,
                    });
                    break;
                }
            }
        }
        let mut counts = BTreeMap::new();
        for link in &links {
            *counts.entry(link.id.clone()).or_insert(0) += 1;
        }
        for link in &mut links {
            if counts[&link.id] > 1 {
                link.issue = Some("多个安装器或 MCP 同时关联此 Skill，请先核对配置".into());
                link.auto_check = false;
            }
        }
        Ok(links)
    }

    // 仓库更新不能拆开安装器管理的组件，只允许明确选中的独立副本。
    pub(super) fn ensure_separate_update<'a>(
        &self,
        id: &str,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> anyhow::Result<()> {
        if let Some(info) = self.inspect_skill_installer(id)? {
            let mut paths = paths.into_iter().peekable();
            anyhow::ensure!(
                paths.peek().is_some() && paths.all(|p| info.independent.iter().any(|v| v == p)),
                "此位置由安装器管理，请使用联合更新"
            );
        }
        Ok(())
    }

    pub async fn apply_skill_installer(
        self,
        request: InstallerRequest,
        settings: SettingsStore,
    ) -> anyhow::Result<InstallerInfo> {
        release_version(&request.version)?;
        let (manager, request, info, permit) =
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let permit = InstallerPermit::acquire(&self, &request.id)?;
                let info = self.skill_installer(&request.id, Some(&request.root))?;
                anyhow::ensure!(
                    request.revision == info.revision,
                    "本地安装已改变，请重新检查"
                );
                Ok((self, request, info, permit))
            })
            .await??;
        let (entry, source) = if request.rollback {
            anyhow::ensure!(
                info.previous_version.as_ref() == Some(&request.version),
                "联合备份已改变，请重新检查"
            );
            (None, None)
        } else {
            let published = latest_public_package(&info.package).await?;
            let latest = &published.version;
            anyhow::ensure!(
                request.version == *latest
                    && release_version(latest)? >= release_version(&info.version)?,
                "发布版本已改变，请重新检查"
            );
            let nonce = uuid::Uuid::new_v4();
            if info.mcp_id.is_some() {
                let dir = manager
                    .state_path
                    .parent()
                    .context("缺少安装器状态目录")?
                    .join("skill-runtimes")
                    .join(format!("npm-{latest}-{nonce}"));
                fs::create_dir_all(dir.parent().unwrap())?;
                fs::create_dir(&dir)?;
                let (entry, source) = stage_node(&dir, &info, &published)
                    .await
                    .with_context(|| format!("运行时暂存目录：{}", dir.display()))?;
                (Some(entry), Some(source))
            } else {
                let parent = info.targets.values().next().unwrap().parent().unwrap();
                let dir = parent.join(format!(".codex-plus-release-{nonce}"));
                fs::create_dir(&dir)?;
                let source = stage_release(
                    release(&request.id)?,
                    dir.clone(),
                    request.root.clone(),
                    published.version,
                )
                .await
                .map_err(|error| retain_staging_context(error, &dir))?;
                (None, Some(source))
            }
        };
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            manager.publish_installer(&info, &request, source, entry, &settings)
        })
        .await?
    }

    fn publish_installer(
        &self,
        info: &InstallerInfo,
        request: &InstallerRequest,
        source: Option<PathBuf>,
        mut entry: Option<PathBuf>,
        settings: &SettingsStore,
    ) -> anyhow::Result<InstallerInfo> {
        let id = info.id.as_str();
        let mut pending = Vec::new();
        if let Some(path) = &source {
            pending.push(if let Some(entry) = &entry {
                node::project(entry)?.to_path_buf()
            } else {
                path.clone()
            });
        }
        let result = (|| -> anyhow::Result<()> {
            let state = self.load_state_checked_unlocked()?;
            let prior = if request.rollback {
                let prior = state
                    .installer_receipts
                    .get(id)
                    .context("没有联合更新备份")?;
                entry = prior.entry.clone();
                Some(prior)
            } else {
                None
            };
            // 版本探测不持有全局写锁。锁内只比对本服务，保留并发更新的其他 MCP 入口。
            let config = self.codex_home.join("config.toml");
            let checked_server = if let Some(mcp_id) = info.mcp_id.as_deref() {
                let runtime = NodeRuntime::read(
                    entry.as_deref().context("缺少配套的运行时入口")?,
                    id,
                    &info.package,
                )?;
                anyhow::ensure!(
                    request.version == runtime.version
                        && (request.rollback || source.as_ref() == Some(&runtime.skill)),
                    "配套的运行时版本不匹配"
                );
                let before = fs::read_to_string(&config)?;
                let (doc, path, _) = node_config(&before, mcp_id)?;
                anyhow::ensure!(Some(&path) == info.entry.as_ref(), "MCP 入口已改变，未覆盖");
                runtime.check_node(&doc["mcp_servers"][mcp_id])?;
                Some(doc["mcp_servers"][mcp_id].to_string())
            } else {
                None
            };
            let release_digest = source
                .as_deref()
                .map(skill_directory_digest)
                .transpose()?
                .flatten();
            let mut staged = BTreeMap::new();
            for (root, path) in &info.targets {
                let (src, digest) = match prior {
                    Some(receipt) => {
                        let (backup, digest) =
                            receipt.backups.get(root).context("联合备份不完整")?;
                        let origin = state.backup_origins.get(backup).context("联合备份已移除")?;
                        anyhow::ensure!(
                            origin.purpose == "installer" && origin.path == *path,
                            "联合备份位置不匹配"
                        );
                        (self.resolve_backup(backup)?.0, *digest)
                    }
                    None => {
                        let dir = source.as_ref().unwrap();
                        (dir.clone(), release_digest.context("发布目录已移走")?)
                    }
                };
                anyhow::ensure!(
                    read_native_skill_name(&src.join(SKILL_MANIFEST_FILE))? == id,
                    "安装器清单名称不一致"
                );
                let temp = if !request.rollback && info.mcp_id.is_none() && staged.is_empty() {
                    src
                } else {
                    snapshots::stage_snapshot(&src, path.parent().unwrap(), digest)?
                };
                if !pending.contains(&temp) {
                    pending.push(temp.clone());
                }
                if is_managed_copy(path) {
                    fs::File::create_new(temp.join(MANAGED_COPY_MARKER))?;
                }
                staged.insert(
                    root.clone(),
                    (
                        skill_path_identity(path)?,
                        info.digests[root],
                        skill_path_identity(&temp)?,
                        digest,
                        temp,
                    ),
                );
            }

            // 网络和依赖安装在锁外完成。发布前重查所有副本、配置与回退收据。
            let mut coordination = skills_coordination();
            let mut state = self.load_state_checked_unlocked()?;
            self.ensure_skill_name_not_aliased(id, &state)?;
            let current = self.skill_installer(id, Some(&info.root))?;
            anyhow::ensure!(
                current.revision == request.revision
                    && prior.is_none_or(|r| state.installer_receipts.get(id) == Some(r)),
                "下载期间安装位置、内容或版本已改变，请重新检查"
            );
            let mut saved_change = None;
            let config_change = if let Some(mcp_id) = info.mcp_id.as_deref() {
                let next = entry.as_ref().unwrap();
                let before = fs::read_to_string(&config)?;
                let (mut doc, path, _) = node_config(&before, mcp_id)?;
                anyhow::ensure!(
                    Some(doc["mcp_servers"][mcp_id].to_string()) == checked_server,
                    "MCP 配置已改变，未覆盖"
                );
                let next = next.to_str().context("运行时入口路径不是有效文本")?;
                // 公共 MCP 与生效配置可能同时持有入口，避免下次应用设置时换回旧版。
                saved_change = settings.with_revision_lock(|revision, saved| {
                    let context = &saved.relay_context_config_contents;
                    let stored = context
                        .parse::<toml_edit::DocumentMut>()
                        .map_err(|_| anyhow::anyhow!("管理器 MCP 配置格式错误"))?;
                    if stored
                        .get("mcp_servers")
                        .and_then(|servers| servers.get(mcp_id))
                        .is_none()
                    {
                        return Ok(None);
                    }
                    let (mut stored, original, _) = node_config(context, mcp_id)?;
                    anyhow::ensure!(
                        original == path
                            && stored["mcp_servers"][mcp_id]["command"].as_str()
                                == doc["mcp_servers"][mcp_id]["command"].as_str(),
                        "管理器中 MCP 的配置与生效入口不同，请先核对 MCP 配置"
                    );
                    stored["mcp_servers"][mcp_id]["args"]
                        .as_array_mut()
                        .unwrap()
                        .replace(0, next);
                    Ok(Some((
                        settings.snapshot_raw_bytes()?,
                        revision.to_string(),
                        stored.to_string(),
                    )))
                })?;
                doc["mcp_servers"][mcp_id]["args"]
                    .as_array_mut()
                    .unwrap()
                    .replace(0, next);
                // 用待写入的配置重做关联检查。更新或回退后的包可能还携带其他已安装的 Skill。
                let links = self.node_installers_in(&doc)?;
                let mut related = links.iter().filter(|link| {
                    link.mcp_id.as_deref() == Some(mcp_id) || link.id == id
                });
                anyhow::ensure!(
                    related.next().is_some_and(|link| {
                        link.id == id
                            && link.mcp_id.as_deref() == Some(mcp_id)
                            && link.package == info.package
                            && link.issue.is_none()
                    }) && related.next().is_none(),
                    "切换后无法确认唯一的 MCP 与 Skill 关联，请使用原安装器联合更新"
                );
                Some((before, doc.to_string()))
            } else {
                None
            };
            let mut receipt = Receipt {
                version: info.version.clone(),
                entry: info.entry.clone(),
                mcp_id: info.mcp_id.clone(),
                published_entry: entry.clone(),
                backups: BTreeMap::new(),
                published: Vec::new(),
            };
            let mut displaced = Vec::new();
            let mut published = Vec::new();
            let mut switched = false;
            let mut saved_revision = None;
            let commit = (|| -> anyhow::Result<()> {
                for (root, path) in &info.targets {
                    let (old, digest, new, next, temp) = &staged[root];
                    let actual = path.canonicalize()?;
                    anyhow::ensure!(
                        !metadata_is_link(&fs::symlink_metadata(path)?)
                            && !path.join(".git").try_exists()?
                            && skill_path_identity(temp)? == *new,
                        "安装位置或暂存目录已被替换"
                    );
                    let backup = self.backup_directory_checked(id, path, *old)?;
                    displaced.push((path, backup.clone(), old));
                    anyhow::ensure!(
                        skill_directory_digest(&backup)? == Some(*digest),
                        "备份期间本地版本已更改"
                    );
                    let key = self.backup_id_for_path(&backup)?;
                    state.backup_origins.insert(
                        key.clone(),
                        SkillBackupOrigin {
                            path: path.clone(),
                            purpose: "installer".into(),
                        },
                    );
                    receipt.backups.insert(root.clone(), (key, *digest));
                    move_path_no_replace(temp, path)?;
                    published.push((path, temp, new));
                    anyhow::ensure!(
                        skill_path_identity(path)? == *new
                            && skill_directory_digest(path)? == Some(*next),
                        "联合更新后的文件校验失败"
                    );
                    receipt.published.push(SkillPublishedSnapshot {
                        path: path.clone(),
                        identity: *new,
                        digest: *next,
                    });
                    if let Some(target) = state
                        .instance_targets
                        .get_mut(id)
                        .filter(|t| t.path == actual && t.identity == *old)
                    {
                        target.identity = *new;
                    }
                    if let Some(records) = state.instance_records.get_mut(id) {
                        for record in records.values_mut() {
                            for tracked in std::iter::once(&mut record.target)
                                .chain(record.managed_copies.iter_mut())
                            {
                                if tracked.identity == *old
                                    && (tracked.path == actual || tracked.path == *path)
                                {
                                    tracked.identity = *new;
                                }
                            }
                        }
                    }
                    if let Some(identity) = state
                        .shared_agent_paths
                        .get_mut(path.to_string_lossy().as_ref())
                    {
                        if *identity == [old.device, old.file] {
                            *identity = [new.device, new.file];
                        }
                    }
                    if let Some(baseline) = state.unified_baselines.get_mut(id) {
                        *baseline = format!("{next:x?}");
                    }
                }
                state.installer_receipts.insert(id.into(), receipt);
                if let Some((before, after)) = &config_change {
                    anyhow::ensure!(
                        fs::read_to_string(&config)? == *before,
                        "MCP 配置已改变，未覆盖"
                    );
                    crate::settings::atomic_write(&config, after.as_bytes())?;
                    switched = true;
                    let (_, actual, enabled) = node_config(
                        &fs::read_to_string(&config)?,
                        info.mcp_id.as_deref().unwrap(),
                    )?;
                    anyhow::ensure!(
                        Some(actual) == entry && enabled == current.enabled,
                        "MCP 配置核验失败"
                    );
                }
                if let Some((_, revision, context)) = &saved_change {
                    let updated = settings.update(serde_json::json!({
                        "revision": revision, "relayContextConfigContents": context
                    }))?;
                    saved_revision = Some(updated.settings_revision);
                    let (_, actual, _) = node_config(
                        &updated.relay_context_config_contents,
                        info.mcp_id.as_deref().unwrap(),
                    )?;
                    anyhow::ensure!(Some(actual) == entry, "管理器保存的 MCP 入口核验失败");
                }
                self.save_state_unlocked(&state)
            })();
            if let Err(error) = commit {
                let mut failures = Vec::new();
                if let (Some((snapshot, _, _)), Some(revision)) = (saved_change, saved_revision)
                    && let Err(e) = settings.restore_raw_snapshot(snapshot.as_deref(), &revision)
                {
                    failures.push(format!("管理器配置恢复失败：{e:#}"));
                }
                if let Some((before, after)) = config_change.filter(|_| switched) {
                    let restore = fs::read_to_string(&config)
                        .map_err(anyhow::Error::from)
                        .and_then(|now| {
                            anyhow::ensure!(now == after, "MCP 配置被其他应用修改，未覆盖");
                            crate::settings::atomic_write(&config, before.as_bytes())
                        });
                    if let Err(e) = restore {
                        failures.push(format!("MCP 恢复失败：{e:#}"));
                    }
                }
                for (path, temp, identity) in published.into_iter().rev() {
                    if let Err(e) = restore_skill_backup(path, temp, *identity) {
                        failures.push(format!("撤回 {} 失败：{e:#}", path.display()));
                    }
                }
                for (path, backup, identity) in displaced.into_iter().rev() {
                    if let Err(e) = restore_skill_backup(&backup, path, *identity) {
                        failures.push(format!("原件保留在 {}：{e:#}", backup.display()));
                    }
                }
                if failures.is_empty() {
                    return Err(error.context("联合更新未完成，原安装已保留"));
                }
                return Err(error.context(failures.join("；")));
            }
            coordination.changed_nested_skill(self.coordination_scope(), id);
            Ok(())
        })();
        result.map_err(|error| {
            pending
                .iter()
                .fold(error, |e, temp| retain_staging_context(e, temp))
        })?;
        self.skill_installer(id, Some(&info.root))
            .context("已写入联合更新，但重新核对安装失败")
    }

    pub fn inspect_skill_installer(&self, id: &str) -> anyhow::Result<Option<InstallerInfo>> {
        self.list_skill_installers()?
            .into_iter()
            .find(|link| link.id == id)
            .map(|link| self.installer_details(link, None))
            .transpose()
    }

    pub fn skill_installer(&self, id: &str, root: Option<&str>) -> anyhow::Result<InstallerInfo> {
        validate_skill_id(id)?;
        let link = self
            .list_skill_installers()?
            .into_iter()
            .find(|link| link.id == id)
            .context("没有匹配的联合安装器")?;
        self.installer_details(link, root)
    }

    fn installer_details(
        &self,
        link: InstallerLink,
        root: Option<&str>,
    ) -> anyhow::Result<InstallerInfo> {
        if let Some(issue) = link.issue {
            anyhow::bail!(issue);
        }
        let id = link.id.as_str();
        validate_skill_id(id)?;
        let mcp_id = link.mcp_id;
        let state = self.load_state_checked_unlocked()?;
        let versions = self.collect_local_versions(id, &state, false)?;
        let root = root.unwrap_or_else(|| {
            if mcp_id.is_none() && versions.iter().any(|v| v.root == "shared") {
                "shared"
            } else if versions.iter().any(|v| v.root == "codex") {
                "codex"
            } else if mcp_id.is_some() {
                "shared"
            } else {
                "claude"
            }
        });
        anyhow::ensure!(
            matches!(root, "codex" | "shared") || mcp_id.is_none() && root == "claude",
            "此安装位置没有配套安装器"
        );
        let original = versions
            .iter()
            .find(|v| v.root == root)
            .context("未找到配套的 Skill 安装")?;
        let skill_version =
            skill_declared_version(&original.path).context("Skill 未声明版本，无法核对安装器")?;
        anyhow::ensure!(
            read_native_skill_name(&original.path.join(SKILL_MANIFEST_FILE))? == id,
            "Skill 清单与安装器不匹配"
        );
        let mut node_command = None;
        let (version, engine_version, entry, enabled, aligned) =
            if let Some(mcp_id) = mcp_id.as_deref() {
                let (doc, entry, enabled) = node_config(
                    &fs::read_to_string(self.codex_home.join("config.toml"))?,
                    mcp_id,
                )?;
                node_command = doc["mcp_servers"][mcp_id]["command"]
                    .as_str()
                    .map(str::to_owned);
                let runtime = NodeRuntime::read(&entry, id, &link.package)?;
                let aligned = skill_directory_digest(&runtime.skill)? == original.digest;
                (runtime.version, None, Some(entry), enabled, aligned)
            } else {
                let (engine, digest, path) = engine_info(release(id)?, &original.path)?;
                let aligned = path.try_exists()?
                    && format!("{:x}", Sha256::digest(fs::read(&path)?)) == digest;
                (skill_version.clone(), Some(engine), None, true, aligned)
            };
        let unified = state.unified_baselines.contains_key(id);
        let receipt = state.installer_receipts.get(id);
        // 独立副本可能恰好与新版相同。仅在自动推断统一管理时，以本次安装的收据限制范围。
        let original_identity = skill_path_identity(&original.path.canonicalize()?)?;
        let scope = receipt.filter(|r| {
            original.default_unified
                && r.mcp_id == mcp_id
                && r.published_entry == entry
                && r.published.iter().any(|p| p.identity == original_identity)
        });
        let mut targets = BTreeMap::new();
        let mut digests = BTreeMap::new();
        let mut independent = Vec::new();
        let mut revisions = Vec::new();
        let mut actual_targets = BTreeMap::new();
        for v in versions.iter().filter(|v| !v.linked) {
            let follows = unified
                || v.root == root
                || v.default_unified
                    && v.digest == original.digest
                    && scope.is_none_or(|r| r.published.iter().any(|p| p.path == v.path));
            if !follows {
                continue;
            }
            anyhow::ensure!(!v.path.join(".git").try_exists()?, "不能覆盖 Git 工作树");
            let digest = v.digest.context("无法确认本地版本")?;
            anyhow::ensure!(
                actual_targets.insert(v.path.canonicalize()?, digest).is_none(),
                "多个安装位置指向同一目录，请先核对配置"
            );
            targets.insert(v.root.clone(), v.path.clone());
            digests.insert(v.root.clone(), digest);
        }
        anyhow::ensure!(!targets.is_empty(), "没有可更新的安装位置");
        // 所有位置都要核对真实路径，避免把随目标变动的链接列为独立副本。
        for v in &versions {
            let actual = v.path.canonicalize()?;
            let follows = if v.linked {
                unified
                    || v.root == root
                    || v.default_unified
                        && v.digest == original.digest
                        && (scope.is_none() || actual_targets.contains_key(&actual))
            } else {
                targets.contains_key(&v.root)
            };
            if !follows {
                anyhow::ensure!(
                    !actual_targets.keys().any(|target| {
                        coordination_path_starts_with(&actual, target)
                            || coordination_path_starts_with(target, &actual)
                    }),
                    "独立副本与联合更新位置重叠，请先核对链接或统一管理"
                );
                independent.push(v.path.clone());
                continue;
            }
            anyhow::ensure!(
                !unified || v.baseline,
                "统一管理的副本已有改动，请先在本地版本中选择要保留的内容"
            );
            revisions.push((
                &v.root,
                v.revision.as_ref().context("无法确认安装位置的版本")?,
            ));
            if v.linked {
                anyhow::ensure!(
                    actual_targets.get(&actual) == v.digest.as_ref(),
                    "不能更新指向外部目录的链接"
                );
            }
        }
        let previous_version = receipt
            .filter(|r| {
                r.published.len() == targets.len()
                    && r.backups.len() == targets.len()
                    && (if let Some(mcp) = &mcp_id {
                        let legacy = id == REA
                            && mcp == "rea"
                            && r.mcp_id.is_none()
                            && r.published_entry.is_none();
                        (legacy || r.mcp_id == mcp_id && r.published_entry == entry)
                            && r.entry.as_ref().is_some_and(|path| path.is_file())
                    } else {
                        r.entry.is_none()
                    })
                    && r.published.iter().all(|p| {
                        versions.iter().any(|v| {
                            targets.contains_key(&v.root)
                                && v.path == p.path
                                && v.digest == Some(p.digest)
                        }) && skill_path_identity(&p.path).ok() == Some(p.identity)
                    })
                    && r.backups.iter().all(|(root, (key, _))| {
                        state.backup_origins.get(key).is_some_and(|origin| {
                            origin.purpose == "installer" && targets.get(root) == Some(&origin.path)
                        }) && self.resolve_backup(key).is_ok_and(|(backup, _)| {
                            fs::symlink_metadata(&backup)
                                .is_ok_and(|m| m.is_dir() && !metadata_is_link(&m))
                                && fs::symlink_metadata(backup.join(SKILL_MANIFEST_FILE))
                                    .is_ok_and(|m| m.is_file() && !metadata_is_link(&m))
                        })
                    })
            })
            .map(|r| r.version.clone());
        let revision = serde_json::to_string(&(
            &revisions,
            &targets,
            &version,
            &entry,
            &previous_version,
            &mcp_id,
            &node_command,
            &link.package,
            enabled,
            aligned,
        ))?;
        Ok(InstallerInfo {
            id: id.into(),
            mcp_id,
            kind: link.kind,
            auto_check: link.auto_check,
            root: root.into(),
            package: link.package,
            version,
            digests,
            skill_version,
            engine_version,
            entry,
            enabled,
            targets,
            independent,
            revision,
            previous_version,
            aligned,
        })
    }
}
