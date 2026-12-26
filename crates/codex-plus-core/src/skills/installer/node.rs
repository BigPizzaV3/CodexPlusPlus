//! 只识别 Codex 已配置的 Node 入口，不执行 MCP、安装脚本或配置中的任意命令。
use super::*;
use toml_edit::{DocumentMut, Item};

pub(super) struct NodeRuntime {
    pub version: String,
    pub skill: PathBuf,
    engines: Option<String>,
}

fn server_entry(server: &Item) -> Option<&Path> {
    let command = Path::new(server.get("command")?.as_str()?);
    if !matches!(command.file_name()?.to_str()?, "node" | "node.exe")
        || !(command.is_absolute() || command.components().count() == 1)
    {
        return None;
    }
    let entry = Path::new(server.get("args")?.as_array()?.get(0)?.as_str()?);
    if !entry.is_absolute()
        || entry.components().any(|p| p == Component::ParentDir)
        || !matches!(entry.extension()?.to_str()?, "js" | "mjs" | "cjs")
    {
        return None;
    }
    #[cfg(windows)]
    for path in [entry, command] {
        if path.is_absolute()
            && !matches!(path.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
        {
            return None;
        }
    }
    Some(entry)
}

pub(super) fn node_config(
    text: &str,
    mcp_id: &str,
) -> anyhow::Result<(DocumentMut, PathBuf, bool)> {
    let doc = text
        .parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("Codex 配置格式错误"))?;
    let server = doc
        .get("mcp_servers")
        .and_then(|servers| servers.get(mcp_id))
        .context("未配置此 MCP")?;
    let entry = server_entry(server)
        .context("未识别到本地 Node 入口")?
        .to_owned();
    let enabled = crate::relay_config::context_entry_enabled(
        server.as_table_like().context("MCP 配置不是表")?,
    );
    Ok((doc, entry, enabled))
}

pub(super) fn project(entry: &Path) -> anyhow::Result<&Path> {
    entry
        .ancestors()
        .find(|p| p.ends_with("node_modules"))
        .and_then(Path::parent)
        .context("入口不在 npm 项目中")
}

fn package_name(entry: &Path) -> Option<String> {
    let project = project(entry).ok()?;
    let mut parts = entry
        .strip_prefix(project.join("node_modules"))
        .ok()?
        .iter();
    let mut next = || {
        let part = parts.next()?.to_str()?;
        let name = part.strip_prefix('@').unwrap_or(part);
        (name.as_bytes().first()?.is_ascii_alphanumeric()
            && is_safe_repo_segment(name)
            && !name.bytes().any(|ch| ch.is_ascii_uppercase()))
        .then_some(part)
    };
    let head = next()?;
    let package = if head.starts_with('@') {
        let name = next()?;
        if name.starts_with('@') {
            return None;
        }
        format!("{head}/{name}")
    } else {
        head.to_owned()
    };
    (package.len() <= 214 && parts.next().is_some()).then_some(package)
}

fn real_path(path: &Path, root: &Path) -> anyhow::Result<()> {
    for part in path.ancestors().take_while(|p| *p != root) {
        anyhow::ensure!(
            !metadata_is_link(&fs::symlink_metadata(part)?),
            "安装器目录或入口经过链接"
        );
    }
    Ok(())
}

fn manifest(path: &Path) -> anyhow::Result<Value> {
    let meta = fs::symlink_metadata(path)?;
    anyhow::ensure!(
        meta.is_file() && !metadata_is_link(&meta) && meta.len() <= 8 * 1024 * 1024,
        "npm 清单不是可核实的本地文件"
    );
    serde_json::from_slice(&fs::read(path)?).context("npm 清单格式错误")
}

pub(super) fn tarball(package: &str, version: &str) -> String {
    let name = package.rsplit('/').next().unwrap();
    format!("https://registry.npmjs.org/{package}/-/{name}-{version}.tgz")
}

// 同名项目可能来自私服、Git 或本地路径。不能仅根据包名向公网查询或切换来源。
pub(super) fn verify_registry(
    root: &Path,
    package: &str,
    version: &str,
    integrity: Option<&str>,
) -> anyhow::Result<()> {
    let key = format!("node_modules/{package}");
    let expected = tarball(package, version);
    let mut found = false;
    for lock in ["node_modules/.package-lock.json", "package-lock.json"] {
        let path = root.join(lock);
        if !path.try_exists()? {
            continue;
        }
        let json = manifest(&path)?;
        let record = if json["lockfileVersion"] == 1 {
            &json["dependencies"][package]
        } else {
            &json["packages"][&key]
        };
        if record.is_null() {
            continue;
        }
        anyhow::ensure!(
            record["version"] == version && record["resolved"] == expected,
            "本地 npm 包不是可核实的 npm 公共源版本，请使用原安装器更新"
        );
        if let Some(integrity) = integrity {
            anyhow::ensure!(
                record["integrity"] == integrity,
                "npm 安装包完整性与已确认的发布记录不符"
            );
        }
        found = true;
    }
    anyhow::ensure!(found, "缺少 npm 锁文件中的公开来源记录，请使用原安装器更新");
    Ok(())
}

impl NodeRuntime {
    pub(super) fn read(entry: &Path, id: &str, package: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            entry.is_absolute() && package_name(entry).as_deref() == Some(package),
            "npm 入口与已确认的包不符"
        );
        let root = project(entry)?;
        real_path(entry, root)?;
        let dir = root.join("node_modules").join(package);
        let meta = manifest(&dir.join("package.json"))?;
        let bin_matches = |bin: &Value| {
            bin.as_str().is_some_and(|bin| {
                !bin.contains(['\\', ':'])
                    && safe_relative_path(bin).is_ok_and(|bin| dir.join(bin) == entry)
            })
        };
        let bin = &meta["bin"];
        anyhow::ensure!(
            entry.is_file()
                && meta["name"] == package
                && (bin_matches(bin)
                    || bin
                        .as_object()
                        .is_some_and(|bins| bins.values().any(bin_matches))),
            "入口与 npm 包清单中的可执行文件不匹配"
        );
        let version = meta["version"]
            .as_str()
            .context("npm 包缺少版本")?
            .to_owned();
        release_version(&version)?;
        if id == REA {
            anyhow::ensure!(
                package == "rea-agents"
                    && bin["rea"] == "scripts/rea.mjs"
                    && bin_matches(&bin["rea"]),
                "REA 运行时来源不匹配"
            );
        }
        // 预置包的名称和入口也可能来自私服，仍须由本地锁文件证明来源。
        let registry = &meta["publishConfig"]["registry"];
        anyhow::ensure!(
            meta["private"] != true
                && (registry.is_null()
                    || registry
                        .as_str()
                        .is_some_and(|s| s.trim_end_matches('/') == "https://registry.npmjs.org")),
            "此项目不使用 npm 公共源，请使用原安装器更新"
        );
        verify_registry(root, package, &version, None)?;
        let skill = dir.join("skills").join(id);
        let file = skill.join(SKILL_MANIFEST_FILE);
        real_path(&file, &dir)?;
        anyhow::ensure!(
            skill_declared_version(&skill).is_some() && read_native_skill_name(&file)? == id,
            "运行时中缺少对应名称和版本的 Skill"
        );
        Ok(Self {
            version,
            skill,
            engines: meta["engines"]["node"].as_str().map(str::to_owned),
        })
    }

    pub(super) fn check_node(&self, server: &Item) -> anyhow::Result<()> {
        let command = Path::new(server["command"].as_str().unwrap());
        let version = if let Some(dir) = command.parent().and_then(Path::parent).filter(|dir| {
            dir.ends_with("node_modules/node") && command.is_absolute() && command.is_file()
        }) {
            let node = manifest(&dir.join("package.json"))?;
            anyhow::ensure!(
                node["name"] == "node"
                    && node["bin"]["node"]
                        .as_str()
                        .is_some_and(|bin| dir.join(bin) == command),
                "Node 入口与项目包清单不符"
            );
            node["version"]
                .as_str()
                .context("Node 缺少版本号")?
                .to_owned()
        } else {
            anyhow::ensure!(
                server
                    .get("env")
                    .and_then(Item::as_table_like)
                    .is_none_or(|env| !env
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case("PATH"))),
                "此 MCP 使用自定义 PATH，无法核实系统 Node"
            );
            let node = crate::dsh_plugins::locate_program("node")
                .filter(|path| {
                    path.is_absolute()
                        && path.file_name().is_some_and(|name| {
                            name == format!("node{}", std::env::consts::EXE_SUFFIX).as_str()
                        })
                })
                .context("无法核实系统 Node")?;
            anyhow::ensure!(
                command == node
                    || command == Path::new("node")
                    || cfg!(windows) && command == Path::new("node.exe"),
                "此 MCP 未使用可核实的系统或项目 Node"
            );
            // 只运行管理器自身工具链定位的 Node，绝不采用 MCP 提供的路径、参数和环境变量。
            let mut probe = std::process::Command::new(node);
            probe
                .args(["--version"])
                .env_remove("NODE_OPTIONS")
                .env_remove("NODE_PATH")
                .stdin(std::process::Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                probe.creation_flags(crate::windows_create_no_window());
            }
            let result = probe.output()?;
            anyhow::ensure!(result.status.success(), "无法核实系统 Node 版本");
            std::str::from_utf8(&result.stdout)?
                .trim()
                .trim_start_matches('v')
                .to_owned()
        };
        release_version(&version)?;
        if let Some(range) = &self.engines {
            anyhow::ensure!(
                crate::extension_semver::satisfies(&version, range)?,
                "运行时需要 Node {range}，当前 MCP 使用 {version}，请先更新 Node"
            );
        } else {
            anyhow::ensure!(!self.skill.ends_with(REA), "REA 发布包未声明 Node 版本范围");
        }
        Ok(())
    }
}

impl SkillsManager {
    pub(super) fn node_installers(&self) -> anyhow::Result<Vec<InstallerLink>> {
        let config = self.codex_home.join("config.toml");
        if !config.try_exists()? {
            return Ok(Vec::new());
        }
        let doc = fs::read_to_string(config)?
            .parse::<DocumentMut>()
            .map_err(|_| anyhow::anyhow!("Codex 配置格式错误"))?;
        self.node_installers_in(&doc)
    }

    pub(super) fn node_installers_in(
        &self,
        doc: &DocumentMut,
    ) -> anyhow::Result<Vec<InstallerLink>> {
        let mut links = Vec::new();
        let Some(servers) = doc.get("mcp_servers").and_then(Item::as_table_like) else {
            return Ok(links);
        };
        for (mcp_id, server) in servers.iter() {
            let Some(entry) = server_entry(server) else {
                continue;
            };
            let Some(package) = package_name(entry) else {
                continue;
            };
            let root = project(entry)?;
            let skills = root.join("node_modules").join(&package).join("skills");
            // pnpm 链接、工作区及已移走的目录均不属于可发布的 npm 实体安装。
            let mut path = root.to_path_buf();
            let mut local = true;
            for component in skills.strip_prefix(root)?.iter() {
                path.push(component);
                match fs::symlink_metadata(&path) {
                    Ok(meta) if meta.is_dir() && !metadata_is_link(&meta) => continue,
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(error.into());
                    }
                    _ => {
                        local = false;
                        break;
                    }
                }
            }
            if !local {
                continue;
            }
            let mut found = Vec::new();
            for child in fs::read_dir(&skills)? {
                let child = child?;
                let Some(id) = child.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if !is_safe_repo_segment(&id)
                    || id.starts_with('.')
                    || !child.file_type()?.is_dir()
                    || !child.path().join(SKILL_MANIFEST_FILE).is_file()
                {
                    continue;
                }
                let Some(installed) = [Some(self.linked_dir().as_path()), self.shared_skills_dir()]
                    .into_iter()
                    .flatten()
                    .map(|dir| dir.join(&id).join(SKILL_MANIFEST_FILE))
                    .find(|path| path.is_file())
                else {
                    continue;
                };
                let issue = if id == REA
                    && server["args"]
                        .as_array()
                        .unwrap()
                        .get(1)
                        .and_then(|v| v.as_str())
                        != Some("mcp")
                {
                    Some("未识别 REA MCP 入口".to_owned())
                } else {
                    NodeRuntime::read(entry, &id, &package)
                        .and_then(|_| {
                            anyhow::ensure!(
                                read_native_skill_name(&installed)? == id,
                                "本机 Skill 清单与安装器不匹配"
                            );
                            Ok(())
                        })
                        .err()
                        .map(|error| format!("{error:#}"))
                };
                found.push(InstallerLink {
                    mcp_id: Some(mcp_id.into()),
                    kind: "npm",
                    package: package.clone(),
                    auto_check: issue.is_none() && id == REA,
                    id,
                    issue,
                });
            }
            if found.len() > 1 {
                for row in &mut found {
                    row.issue =
                        Some("此 MCP 同时关联多个已安装的 Skill，请使用原安装器联合更新".into());
                    row.auto_check = false;
                }
            }
            links.extend(found);
        }
        Ok(links)
    }
}
