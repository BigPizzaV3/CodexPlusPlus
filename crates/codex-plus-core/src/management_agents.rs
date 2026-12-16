//! MCP 与 Skills 共用网关的完整 Agent 名单。接入供应商并不代表支持某种 MCP / Skills 格式。
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{RwLock, RwLockReadGuard};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::computer_use::{claude_code_config_path, parse_json_object, read_text};
use crate::gateway::agents::{self, AgentEnv};
use crate::{paths, settings};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagementAgent {
    pub id: &'static str,
    pub name: &'static str,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp: Option<PathBuf>,
    pub custom_skills: bool,
    pub custom_mcp: bool,
    pub local_only: bool,
    pub skills_error: Option<String>,
    pub mcp_error: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPaths {
    id: String,
    skills: Option<PathBuf>,
    mcp: Option<PathBuf>,
}

fn native(env: &AgentEnv) -> Vec<ManagementAgent> {
    let builtin = [
        ("codex", "Codex"),
        ("claude", "Claude Code"),
        ("grok", "Grok"),
    ];
    builtin
        .into_iter()
        .chain(agents::all().iter().map(|spec| (spec.id, spec.name)))
        .chain([("cursor", "Cursor"), ("windsurf", "Windsurf")])
        .map(|(id, name)| {
            let config = || (agents::spec(id).unwrap().config_path)(env);
            let copilot = || env.dir_or(&["COPILOT_HOME"], || env.home_path(".copilot"));
            let skills = match id {
                "codex" => Some(crate::codex_home::default_codex_home_dir().join("skills")),
                "claude" => Some(crate::tools::default_claude_home_dir().join("skills")),
                "grok" => Some(crate::grok_config::default_grok_home_dir().join("skills")),
                "dsh" => Some(config().with_file_name("skills")),
                "cursor" => Some(env.home_path(".cursor/skills")),
                "windsurf" => Some(env.home_path(".codeium/windsurf/skills")),
                "copilot-cli" => Some(copilot().join("skills")),
                "opencode" | "pi" | "gemini-cli" | "qwen-code" | "droid" | "kimi-code" => {
                    Some(config().with_file_name("skills"))
                }
                "openclaw" if env.var("OPENCLAW_CONFIG_PATH").is_none() => {
                    Some(config().with_file_name("skills"))
                }
                _ => None,
            };
            let mcp = match id {
                "codex" => Some(crate::codex_home::default_codex_home_dir().join("config.toml")),
                "claude" => Some(claude_code_config_path()),
                "grok" => Some(crate::grok_config::default_grok_home_dir().join("config.toml")),
                "cursor" => Some(env.home_path(".cursor/mcp.json")),
                "windsurf" => Some(env.home_path(".codeium/windsurf/mcp_config.json")),
                "copilot-cli" => Some(copilot().join("mcp-config.json")),
                "opencode" | "gemini-cli" | "qwen-code" | "zed" => Some(config()),
                "claude-desktop" => Some(
                    env.dir_or(&["CLAUDE_USER_DATA_DIR"], || {
                        env.app_config().join("Claude")
                    })
                    .join("claude_desktop_config.json"),
                ),
                "workbuddy" | "workbuddy-ai" | "vscode" | "vscode-insiders" | "vscodium"
                | "droid" | "kimi-code" => Some(config().with_file_name("mcp.json")),
                "zcode" => Some(env.home_path(".zcode/cli/config.json")),
                _ => None,
            };
            ManagementAgent {
                id,
                name,
                installed: false,
                skills,
                mcp,
                custom_skills: false,
                custom_mcp: false,
                local_only: matches!(
                    id,
                    "claude-desktop" | "workbuddy" | "workbuddy-ai" | "zcode"
                ),
                skills_error: None,
                mcp_error: None,
            }
        })
        .collect()
}

pub fn shared_skills_dir() -> Option<PathBuf> {
    std::env::var_os("CODEX_PLUS_SHARED_SKILLS_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            crate::user_dirs::BaseDirs::new()
                .map(|dirs| dirs.home_dir().join(".agents").join("skills"))
        })
}

fn bindings_path() -> PathBuf {
    paths::default_app_state_dir().join("management-agent-paths.json")
}

pub fn list() -> Result<Vec<ManagementAgent>> {
    let bindings: Vec<AgentPaths> = match read_text(&bindings_path())? {
        Some(text) => serde_json::from_str(&text).context("读取 Agent 路径绑定失败")?,
        None => Vec::new(),
    };
    resolve(native(&AgentEnv::current()), &bindings, false)
}

/// 只在展示管理清单时补充安装状态，避免每次读写 MCP 或 Skills 都探测一遍。
pub fn with_detection(
    mut catalog: Vec<ManagementAgent>,
    installed: &[&str],
) -> Vec<ManagementAgent> {
    for agent in &mut catalog {
        agent.installed = installed.contains(&agent.id)
            || (!agent.custom_mcp && agent.mcp.as_deref().is_some_and(Path::is_file))
            || (matches!(
                agent.id,
                "codex" | "claude" | "grok" | "cursor" | "windsurf"
            ) && agent
                .skills
                .as_deref()
                .and_then(Path::parent)
                .is_some_and(agents::agent_dir));
    }
    catalog
}

// 下载时只记版本，落盘时持读锁复核，防止解绑再绑回同一路径也被旧请求接受。
static PATH_REVISION: RwLock<u64> = RwLock::new(0);

pub fn lock_paths() -> Result<RwLockReadGuard<'static, u64>> {
    PATH_REVISION.read().map_err(|_| anyhow::anyhow!("Agent 路径锁不可用"))
}

pub fn save(bindings: Vec<AgentPaths>) -> Result<Vec<ManagementAgent>> {
    let mut revision = PATH_REVISION.try_write()
        .map_err(|_| anyhow::anyhow!("Agent 路径正在使用，请稍后重试"))?;
    let agents = resolve(native(&AgentEnv::current()), &bindings, true)?;
    settings::atomic_write(&bindings_path(), &serde_json::to_vec_pretty(&bindings)?)?;
    *revision += 1;
    Ok(agents)
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

// 内置路径也会受环境变量、目录别名影响。冲突两侧都禁写，不按注册顺序决定归属。
fn check_native_paths(agents: &mut [ManagementAgent], occupied: &mut Vec<PathBuf>) {
    let mut owners = Vec::new();
    for (index, agent) in agents.iter().enumerate() {
        for (skills, path) in [(true, &agent.skills), (false, &agent.mcp)] {
            if let Some(path) = path {
                owners.push((index, skills, path_key(path)));
            }
        }
    }
    for (index, skills, key) in &owners {
        let conflict = owners.iter().find(|(other, kind, path)| {
            (other != index || kind != skills) && overlaps(key, path)
        });
        let reason = if let Some((other, _, _)) = conflict {
            format!("路径与 {} 重叠，已禁止写入", agents[*other].name)
        } else if occupied.iter().any(|path| overlaps(key, path)) {
            "路径与共享目录或应用数据重叠，已禁止写入".to_owned()
        } else {
            continue;
        };
        let agent = &mut agents[*index];
        if *skills {
            agent.skills_error = Some(reason);
        } else {
            agent.mcp_error = Some(reason);
        }
    }
    occupied.extend(owners.into_iter().map(|(_, _, path)| path));
}

fn resolve(
    mut agents: Vec<ManagementAgent>,
    bindings: &[AgentPaths],
    saving: bool,
) -> Result<Vec<ManagementAgent>> {
    let mut occupied = vec![path_key(&paths::default_app_state_dir())];
    occupied.extend(shared_skills_dir().as_deref().map(path_key));
    check_native_paths(&mut agents, &mut occupied);
    let mut seen = HashSet::new();
    for binding in bindings {
        ensure!(seen.insert(&binding.id), "Agent 路径重复：{}", binding.id);
        let agent = agents
            .iter_mut()
            .find(|agent| agent.id == binding.id)
            .with_context(|| format!("未知 Agent：{}", binding.id))?;
        for (path, skills) in [(&binding.skills, true), (&binding.mcp, false)] {
            let Some(path) = path else { continue };
            let (target, custom, issue) = if skills {
                (
                    &mut agent.skills,
                    &mut agent.custom_skills,
                    &mut agent.skills_error,
                )
            } else {
                (&mut agent.mcp, &mut agent.custom_mcp, &mut agent.mcp_error)
            };
            let validation = if target.is_some() {
                Err(anyhow::anyhow!("不允许替换内置路径，请解除旧绑定"))
            } else {
                validate_path(path, skills, &occupied, saving)
            };
            if let Err(error) = validation {
                let message = format!("{}：{error:#}", agent.name);
                ensure!(!saving, "{message}");
                // 已绑定的目录可能移动或变成链接。保留路径供解除绑定，不能注册为可写位置。
                *issue = Some(message);
            }
            *target = Some(path.clone());
            *custom = true;
            occupied.push(path_key(path));
        }
    }
    Ok(agents)
}

fn path_key(path: &Path) -> PathBuf {
    let normalized = crate::codex_home::normalize_for_comparison(path);
    if cfg!(any(windows, target_os = "macos")) {
        PathBuf::from(normalized.to_string_lossy().to_lowercase())
    } else {
        normalized
    }
}

fn validate_path(path: &Path, skills: bool, occupied: &[PathBuf], saving: bool) -> Result<()> {
    ensure!(
        path.is_absolute() && !path.components().any(|part| part == Component::ParentDir),
        "请选择绝对路径"
    );
    for part in path.ancestors() {
        let metadata = part
            .symlink_metadata()
            .with_context(|| format!("无法访问 {}", part.display()))?;
        ensure!(!metadata.is_symlink(), "不能绑定链接：{}", part.display());
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                metadata.file_attributes() & 0x400 == 0,
                "不能绑定重解析点：{}",
                part.display()
            );
        }
    }
    let candidate = path_key(path);
    for existing in occupied {
        ensure!(
            !candidate.starts_with(existing) && !existing.starts_with(&candidate),
            "路径与已管理位置重叠：{}",
            existing.display()
        );
    }
    if skills {
        ensure!(
            path.is_dir()
                && path
                    .file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case("skills")),
            "请选择已有的 skills 目录"
        );
        ensure!(
            !path.join("SKILL.md").try_exists()?,
            "请选择 Skills 根目录，不是单个 Skill"
        );
    } else {
        ensure!(
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("json")),
            "请选择已有的 MCP JSON 文件"
        );
        if saving {
            let text = read_text(path)?.context("配置文件已移动")?;
            let root = parse_json_object(&text, path)?;
            ensure!(
                root.get("mcpServers")
                    .is_some_and(serde_json::Value::is_object),
                "请选择包含 mcpServers 对象的配置文件"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn includes_every_gateway_agent_without_installation_or_side_effects() {
        let temp = tempfile::tempdir().unwrap();
        let env = AgentEnv::at(temp.path())
            .with_var("DSH_HOME", temp.path().join("custom-dsh").to_str().unwrap())
            .with_var("QWEN_HOME", temp.path().join("qwen").to_str().unwrap())
            .with_var(
                "COPILOT_HOME",
                temp.path().join("copilot").to_str().unwrap(),
            );
        let catalog = native(&env);
        let ids: HashSet<_> = catalog.iter().map(|agent| agent.id).collect();
        assert_eq!(ids.len(), catalog.len());
        assert!(agents::all().iter().all(|spec| ids.contains(spec.id)));
        for id in ["codex", "claude", "grok", "cursor", "windsurf"] {
            assert!(ids.contains(id));
        }
        let find = |id: &str| catalog.iter().find(|agent| agent.id == id).unwrap();
        assert_eq!(
            find("qwen-code").skills,
            Some(temp.path().join("qwen/skills"))
        );
        assert_eq!(
            find("copilot-cli").mcp,
            Some(temp.path().join("copilot/mcp-config.json"))
        );
        assert_eq!(find("dsh").skills, Some(temp.path().join("custom-dsh/skills")));
        assert!(find("pencil").mcp.is_none() && find("pencil").skills.is_none());
        assert!(fs::read_dir(temp.path()).unwrap().next().is_none());
    }

    #[test]
    fn conflicting_native_paths_are_blocked_even_without_bindings() {
        let temp = tempfile::tempdir().unwrap();
        let env = AgentEnv::at(temp.path())
            .with_var("QWEN_HOME", temp.path().join(".gemini").to_str().unwrap());
        let agents = resolve(native(&env), &[], false).unwrap();
        for id in ["gemini-cli", "qwen-code"] {
            let agent = agents.iter().find(|a| a.id == id).unwrap();
            assert!(agent.mcp_error.is_some() && agent.skills_error.is_some());
        }
        let cursor = agents.iter().find(|a| a.id == "cursor").unwrap();
        assert!(cursor.skills_error.is_none() && cursor.mcp_error.is_none());
    }

    #[test]
    fn stale_binding_cannot_replace_a_native_path_or_break_the_catalog() {
        let temp = tempfile::tempdir().unwrap();
        let env = AgentEnv::at(temp.path());
        let bindings = [AgentPaths {
            id: "openclaw".into(), skills: Some(temp.path().join("other/skills")), mcp: None,
        }];
        assert!(resolve(native(&env), &bindings, true).is_err());
        let agents = resolve(native(&env), &bindings, false).unwrap();
        let agent = agents.iter().find(|a| a.id == "openclaw").unwrap();
        assert!(agent.custom_skills && agent.skills_error.is_some());
        assert_eq!(agent.skills, bindings[0].skills);
    }

    #[test]
    fn detects_actual_installs_instead_of_assuming_native_paths_exist() {
        let temp = tempfile::tempdir().unwrap();
        let env = AgentEnv::at(temp.path());
        let mut catalog = native(&env);
        catalog.retain(|agent| matches!(agent.id, "cursor" | "windsurf" | "opencode" | "pencil"));
        fs::create_dir_all(temp.path().join(".cursor/skills")).unwrap();
        fs::create_dir_all(temp.path().join(".codeium/windsurf/logs")).unwrap();
        let catalog = with_detection(catalog, &["opencode"]);
        assert_eq!(
            catalog
                .iter()
                .filter(|a| a.installed)
                .map(|a| a.id)
                .collect::<Vec<_>>(),
            ["opencode"]
        );
        fs::write(temp.path().join(".cursor/mcp.json"), "{}").unwrap();
        fs::write(temp.path().join(".codeium/windsurf/settings.json"), "{}").unwrap();
        let catalog = with_detection(catalog, &["pencil"]);
        let installed: HashSet<_> = catalog
            .iter()
            .filter(|a| a.installed)
            .map(|a| a.id)
            .collect();
        assert_eq!(installed, HashSet::from(["cursor", "windsurf", "pencil"]));
    }

    #[test]
    fn bindings_require_a_known_agent_and_dedicated_non_overlapping_locations() {
        let temp = tempfile::tempdir().unwrap();
        let env = AgentEnv::at(temp.path());
        let skills = temp.path().join("project/skills");
        let json = temp.path().join("project/mcp.json");
        fs::create_dir_all(&skills).unwrap();
        fs::write(&json, r#"{"mcpServers":{}}"#).unwrap();
        let bind = |id: &str| AgentPaths {
            id: id.into(),
            skills: Some(skills.clone()),
            mcp: Some(json.clone()),
        };
        let mut catalog = resolve(native(&env), &[bind("pencil")], true).unwrap();
        catalog.retain(|agent| agent.id == "pencil");
        let catalog = with_detection(catalog, &[]);
        let pencil = catalog.iter().find(|agent| agent.id == "pencil").unwrap();
        assert!(pencil.custom_mcp && pencil.custom_skills);
        assert!(!pencil.installed);
        assert!(resolve(native(&env), &[bind("unknown")], true).is_err());
        assert!(resolve(native(&env), &[bind("codex")], true).is_err());
        assert!(resolve(native(&env), &[bind("pencil"), bind("zed")], true).is_err());
        assert!(validate_path(&skills, true, &[path_key(temp.path())], true).is_err());
        assert!(
            validate_path(
                &skills,
                true,
                &[path_key(&skills.join("not-yet-created"))],
                true
            )
            .is_err()
        );
        assert!(validate_path(temp.path(), true, &[], true).is_err());
        fs::write(&json, r#"{"other":{}}"#).unwrap();
        assert!(resolve(native(&env), &[bind("pencil")], true).is_err());
        fs::write(skills.join("SKILL.md"), "single skill").unwrap();
        let catalog = resolve(native(&env), &[bind("pencil")], false).unwrap();
        assert!(
            catalog
                .iter()
                .find(|agent| agent.id == "pencil")
                .unwrap()
                .skills_error
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn cannot_bind_skills_through_a_linked_parent() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("real");
        fs::create_dir_all(root.join("skills")).unwrap();
        std::os::unix::fs::symlink(&root, temp.path().join("alias")).unwrap();
        assert!(validate_path(&temp.path().join("alias/skills"), true, &[], true).is_err());
    }
}
