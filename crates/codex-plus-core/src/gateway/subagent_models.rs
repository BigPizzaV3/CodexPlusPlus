use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::route;
use super::store::{AgentRole, GatewaySettings, MultiAgentRouting};
use crate::protocol_proxy::ProxySessionHeaders;
use crate::tools::ToolId;

const POLICY_MARKER: &str = "[Codex++ inherited model]";
const ROLE_POLICY_MARKER: &str = "[Codex++ managed multi-agent role]";
const ROLE_AGENT_DESCRIPTION_MARKER: &str = "[Codex++ managed role]";
const ROLE_MANIFEST_FILE: &str = "gateway-agent-roles.json";
const RETENTION_SECONDS: i64 = 90 * 24 * 60 * 60;
const CLEANUP_INTERVAL_SECONDS: u64 = 60 * 60;
static LAST_CLEANUP: AtomicU64 = AtomicU64::new(0);
static PENDING_ID: AtomicU64 = AtomicU64::new(1);
static UNRELIABLE: OnceLock<Mutex<HashMap<IdentityKey, RecordStatus>>> = OnceLock::new();
static BARRIER_LOCK: Mutex<()> = Mutex::new(());

fn role_config_text(role: AgentRole, group_id: &str) -> String {
    let developer_instructions = match role {
        AgentRole::Coordinator => format!(
            "{ROLE_POLICY_MARKER} You are the coordinator. Decompose difficult work, delegate bounded subtasks, reconcile their results, and report uncertainty."
        ),
        AgentRole::Worker => format!(
            "{ROLE_POLICY_MARKER} You are an execution worker. Complete the assigned implementation or investigation task and report concrete results."
        ),
        AgentRole::Reviewer => format!(
            "{ROLE_POLICY_MARKER} You are a reviewer. Prioritize correctness, security, regressions, and missing tests; report findings before summaries."
        ),
    };
    let description = match role {
        AgentRole::Coordinator => {
            format!("{ROLE_AGENT_DESCRIPTION_MARKER} Coordinate difficult tasks and synthesize delegated results.")
        }
        AgentRole::Worker => {
            format!("{ROLE_AGENT_DESCRIPTION_MARKER} Execute bounded implementation and investigation tasks.")
        }
        AgentRole::Reviewer => {
            format!("{ROLE_AGENT_DESCRIPTION_MARKER} Review code, security, correctness, and risky changes.")
        }
    };
    let document = serde_json::json!({
        "name": role.agent_type(),
        "description": description,
        "model": format!("group/{group_id}"),
        "developer_instructions": developer_instructions,
    });
    toml::to_string(&document).expect("static role configuration serializes as TOML")
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManagedRoleConfigs {
    #[serde(default)]
    files: BTreeMap<String, String>,
}

/// 注册 Codex 原生可选 agent_type；只管理本功能生成且未被用户修改的角色文件。
pub fn sync_agent_role_configs(
    home: &Path,
    state_dir: &Path,
    routing: &MultiAgentRouting,
) -> anyhow::Result<()> {
    if !home.is_absolute() || !state_dir.is_absolute() {
        bail!("Codex 主目录和状态目录必须是绝对路径");
    }
    let roles = [
        AgentRole::Coordinator,
        AgentRole::Worker,
        AgentRole::Reviewer,
    ];
    let role_dir = home.join("agents");
    let manifest_path = state_dir.join(ROLE_MANIFEST_FILE);
    let mut manifest = match std::fs::read(&manifest_path) {
        Ok(bytes) => serde_json::from_slice::<ManagedRoleConfigs>(&bytes)
            .context("Codex++ 角色配置所有权清单损坏")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ManagedRoleConfigs::default()
        }
        Err(error) => return Err(error).context("无法读取 Codex++ 角色配置清单"),
    };
    let known_names: HashSet<_> = roles
        .iter()
        .map(|role| format!("{}.toml", role.agent_type()))
        .collect();
    if manifest.files.keys().any(|name| !known_names.contains(name)) {
        bail!("Codex++ 角色配置所有权清单包含未知文件");
    }

    if routing.enabled {
        let mut desired = BTreeMap::new();
        for role in roles {
            let group_id = routing.group_for(role).trim();
            if group_id.is_empty() {
                bail!("角色 {} 尚未配置模型组", role.as_str());
            }
            desired.insert(
                format!("{}.toml", role.agent_type()),
                role_config_text(role, group_id),
            );
        }
        validate_managed_role_directory(&role_dir, &desired, &manifest.files)?;
        std::fs::create_dir_all(state_dir)?;
        std::fs::create_dir_all(&role_dir)?;
        let unowned = validate_managed_role_directory(&role_dir, &desired, &manifest.files)?;
        // 内容相同可以直接使用，但不能据此取得文件的修改权或删除权。
        desired.retain(|name, _| !unowned.contains(name));
        for (name, contents) in &desired {
            let path = role_dir.join(name);
            if !manifest.files.contains_key(name) {
                // 检查后若有其他进程先创建了文件，拒绝覆盖或接管。
                File::create_new(&path)
                    .and_then(|mut file| file.write_all(contents.as_bytes()))
                    .with_context(|| format!("创建 Codex 角色配置失败：{}", path.display()))?;
            } else if std::fs::read_to_string(&path).ok().as_deref() != Some(contents.as_str()) {
                crate::settings::atomic_write(&path, contents.as_bytes())
                    .with_context(|| format!("写入 Codex 角色配置失败：{}", path.display()))?;
            }
        }
        manifest.files = desired;
        let contents = serde_json::to_vec_pretty(&manifest)?;
        crate::settings::atomic_write(&manifest_path, &contents)
            .context("写入 Codex++ 角色配置所有权清单失败")?;
    } else {
        validate_managed_role_directory(&role_dir, &BTreeMap::new(), &manifest.files)?;
        for name in manifest.files.keys() {
            let path = role_dir.join(name);
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("移除 Codex++ 角色配置失败"),
            }
        }
        match std::fs::remove_file(&manifest_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("移除 Codex++ 角色配置清单失败"),
        }
    }
    Ok(())
}

fn validate_managed_role_directory(
    role_dir: &Path,
    desired: &BTreeMap<String, String>,
    previously_managed: &BTreeMap<String, String>,
) -> anyhow::Result<HashSet<String>> {
    let mut unowned = HashSet::new();
    match std::fs::symlink_metadata(role_dir) {
        Ok(metadata) if !metadata.is_dir() || metadata.file_type().is_symlink() => {
            bail!("Codex agents 目录不能是符号链接或普通文件")
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(unowned),
        Err(error) => return Err(error).context("无法检查 Codex agents 目录"),
    }

    for name in desired.keys().chain(previously_managed.keys()) {
        let path = role_dir.join(name);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("无法检查 Codex agent 文件"),
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            bail!("Codex agent 文件必须是普通文件：{}", path.display());
        }
        let actual = std::fs::read_to_string(&path)
            .with_context(|| format!("无法读取 Codex agent 文件：{}", path.display()))?;
        let was_managed = previously_managed.get(name).is_some_and(|old| old == &actual);
        let is_desired = desired.get(name).is_some_and(|new| new == &actual);
        if !was_managed && is_desired {
            unowned.insert(name.clone());
        } else if !was_managed {
            bail!("Codex agent 文件已存在或被用户修改，不会覆盖：{}", path.display());
        }
    }
    Ok(unowned)
}

fn barrier_path(path: &Path) -> PathBuf {
    path.with_extension("unreliable")
}

fn read_barrier(path: &Path) -> anyhow::Result<i64> {
    match std::fs::read_to_string(barrier_path(path)) {
        Ok(value) => Ok(value.trim().parse()?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}

fn mark_registry_unreliable(path: &Path) -> anyhow::Result<()> {
    let _guard = BARRIER_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let previous = read_barrier(path)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(i64::MAX as u128) as i64;
    let version = now.max(previous.saturating_add(1));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::settings::atomic_write(&barrier_path(path), version.to_string().as_bytes())
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct IdentityKey {
    registry: PathBuf,
    home: PathBuf,
    sqlite_home: PathBuf,
    thread: String,
    turn: String,
}

#[derive(Default)]
struct RecordStatus {
    pending: HashSet<u64>,
    failed_before: Option<u64>,
}

fn identity_key(
    path: &Path,
    home: &Path,
    sqlite_home: &Path,
    thread: &str,
    turn: &str,
) -> IdentityKey {
    IdentityKey {
        registry: path.to_path_buf(),
        home: home.to_path_buf(),
        sqlite_home: sqlite_home.to_path_buf(),
        thread: thread.to_string(),
        turn: turn.to_string(),
    }
}

fn begin_record(key: &IdentityKey) -> u64 {
    let id = PENDING_ID.fetch_add(1, Ordering::Relaxed);
    let mut entries = UNRELIABLE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    entries.entry(key.clone()).or_default().pending.insert(id);
    id
}

fn finish_record(key: &IdentityKey, id: u64, success: bool) {
    let mut entries = UNRELIABLE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(status) = entries.get_mut(key) {
        if status.pending.remove(&id) {
            if success {
                if status
                    .failed_before
                    .is_some_and(|failed_before| id >= failed_before)
                {
                    status.failed_before = None;
                }
            } else {
                status.failed_before = Some(PENDING_ID.load(Ordering::Relaxed));
            }
        }
        if status.pending.is_empty() && status.failed_before.is_none() {
            entries.remove(key);
        }
    }
}

fn record_is_unreliable(key: &IdentityKey) -> bool {
    UNRELIABLE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .contains_key(key)
}

/// 继承、角色组和已指定供应商的子请求不能被后续动态路由二次改派。
pub(super) fn pinned_child(
    gateway: &GatewaySettings,
    agent: &ToolId,
    headers: ProxySessionHeaders<'_>,
    model: &str,
) -> bool {
    *agent == ToolId::Codex
        && marked_child(headers)
        && gateway.active_binding(agent).is_some_and(|binding| {
            !gateway.subagent_model_follow_request
                || route::has_explicit_model_identity(gateway, binding, model)
        })
}

fn marked_child(headers: ProxySessionHeaders<'_>) -> bool {
    headers.client_identity.iter().any(|(name, value)| {
        (name.eq_ignore_ascii_case("x-openai-subagent") && value == "collab_spawn")
            || (name.eq_ignore_ascii_case("x-codex-parent-thread-id") && !value.trim().is_empty())
            || (name.eq_ignore_ascii_case("x-codex-turn-metadata")
                && serde_json::from_str::<Value>(value)
                    .ok()
                    .is_some_and(|metadata| {
                        metadata["subagent_kind"] == "thread_spawn"
                            || metadata["parent_thread_id"]
                                .as_str()
                                .is_some_and(|parent| !parent.trim().is_empty())
                    }))
    })
}

#[derive(Default)]
struct Decision {
    replacement: Option<String>,
    guidance: Option<String>,
}

fn diagnostic(reason: &str) {
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "gateway.subagent_model_inheritance",
        serde_json::json!({"reason": reason}),
    );
}

struct Identity {
    thread: String,
    turn: String,
    parent: String,
    parent_turn: String,
    role: Option<AgentRole>,
    child: bool,
    native_spawn: bool,
}

impl Identity {
    fn read(headers: ProxySessionHeaders<'_>) -> anyhow::Result<Self> {
        let header = |name: &str| {
            headers
                .client_identity
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        let metadata: Value = header("x-codex-turn-metadata")
            .map(serde_json::from_str)
            .transpose()
            .context("Codex 回合身份格式无效")?
            .unwrap_or(Value::Null);
        let field = |name: &str| metadata[name].as_str().unwrap_or("").trim().to_string();
        let checked = |value: Option<&str>, name: &str| -> anyhow::Result<String> {
            let value = value.unwrap_or("").trim();
            let meta = field(name);
            if !value.is_empty() && !meta.is_empty() && value != meta {
                bail!("Codex 请求头与回合身份不一致：{name}");
            }
            let value = if value.is_empty() {
                meta
            } else {
                value.to_string()
            };
            if value.len() > 256 || value.chars().any(char::is_control) {
                bail!("Codex 回合身份无效：{name}");
            }
            Ok(value)
        };
        let parent = checked(header("x-codex-parent-thread-id"), "parent_thread_id")?;
        let native_spawn = header("x-openai-subagent") == Some("collab_spawn")
            || metadata["subagent_kind"] == "thread_spawn";
        let child = !parent.is_empty() || native_spawn;
        let thread = checked(headers.thread_id, "thread_id")?;
        let thread = if thread.is_empty() {
            checked(headers.session_id, "thread_id")?
        } else {
            thread
        };
        Ok(Self {
            thread,
            turn: checked(None, "turn_id")?,
            parent,
            parent_turn: checked(None, "parent_turn_id")?,
            role: None,
            child,
            native_spawn,
        })
    }
}

struct PersistedNativeSpawn {
    parent: String,
    role: Option<AgentRole>,
}

fn persisted_agent_role(database: &Connection, thread: &str) -> Option<AgentRole> {
    let has_column = database
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('threads') WHERE name='agent_role')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .ok()?;
    if !has_column {
        return None;
    }
    let value = database
        .query_row(
            "SELECT agent_role FROM threads WHERE id=?1",
            [thread],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()??;
    AgentRole::parse(&value)
}

fn persisted_spawn_source(database: &Connection, thread: &str) -> Option<(String, Option<AgentRole>)> {
    let source = database
        .query_row(
            "SELECT source FROM threads WHERE id=?1",
            [thread],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()??;
    let source = serde_json::from_str::<Value>(&source).ok()?;
    let thread_spawn = source.pointer("/subagent/thread_spawn")?;
    let parent = thread_spawn
        .get("parent_thread_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let role = thread_spawn
        .get("agent_role")
        .or_else(|| thread_spawn.get("agent_type"))
        .and_then(Value::as_str)
        .and_then(AgentRole::parse);
    Some((parent, role))
}

fn persisted_native_spawn(
    sqlite_home: &Path,
    thread: &str,
) -> anyhow::Result<Option<PersistedNativeSpawn>> {
    if thread.is_empty() {
        return Ok(None);
    }
    for path in crate::codex_sqlite::codex_session_db_paths_in_home(sqlite_home) {
        let Ok(database) =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            continue;
        };
        if database.busy_timeout(Duration::from_millis(500)).is_err() {
            continue;
        }
        let role = persisted_agent_role(&database, thread);
        let source_spawn = persisted_spawn_source(&database, thread);
        if let Ok(Some(parent)) = database
            .query_row(
                "SELECT parent_thread_id FROM thread_spawn_edges WHERE child_thread_id=?1",
                [thread],
                |row| row.get::<_, String>(0),
            )
            .optional()
        {
            return Ok(Some(PersistedNativeSpawn {
                parent,
                role: role.or_else(|| source_spawn.and_then(|(_, role)| role)),
            }));
        }
        let Some((parent, source_role)) = source_spawn else {
            continue;
        };
        return Ok(Some(PersistedNativeSpawn {
            parent,
            role: role.or(source_role),
        }));
    }
    Ok(None)
}

impl MultiAgentRouting {
    /// 两个开关独立，均关闭时允许先保存未配置完整的角色。
    pub fn validate_for_codex(&self, gateway: &GatewaySettings) -> anyhow::Result<()> {
        if self.enabled || self.route_codex_cli_tasks {
            let scoped = gateway.for_agent(&ToolId::Codex);
            for (role, group_id) in [
                ("协调者", &self.coordinator_group),
                ("执行者", &self.worker_group),
                ("审查者", &self.reviewer_group),
            ] {
                scoped
                    .codex_role_model(group_id.trim())
                    .with_context(|| format!("{role}模型组不可用"))?;
            }
        }
        Ok(())
    }
}

impl GatewaySettings {
    // 查组和展开嵌套成员必须使用同一个 Codex 视角，不把只读视角存回共享配置。
    fn codex_role_model(&self, group_id: &str) -> anyhow::Result<String> {
        let scoped = self.for_agent(&ToolId::Codex);
        let binding = scoped
            .active_binding(&ToolId::Codex)
            .context("Codex 尚未接入 Codex++ Gateway")?;
        let group = scoped
            .group(group_id)
            .filter(|group| !group.disabled)
            .context("模型组不存在或已停用")?;
        let model = group.model_id();
        if group.members.is_empty() || route::model_entry_members(&scoped, binding, &model).is_empty() {
            bail!("模型组当前没有 Codex 可用成员");
        }
        Ok(model)
    }

    pub(crate) fn codex_cli_role_model(&self, group_id: &str) -> anyhow::Result<String> {
        // 任务可能在审批或排队期间被撤销路由权限，启动前再次检查。
        if !self.multi_agent_routing.route_codex_cli_tasks {
            bail!("Codex CLI 角色模型路由未启用");
        }
        self.codex_role_model(group_id)
    }
}

fn role_model(gateway: &GatewaySettings, role: AgentRole) -> anyhow::Result<Option<String>> {
    if !gateway.multi_agent_routing.enabled {
        return Ok(None);
    }
    let group_id = gateway.multi_agent_routing.group_for(role).trim();
    if group_id.is_empty() {
        return Ok(None);
    }
    gateway
        .codex_role_model(group_id)
        .map(Some)
        .with_context(|| format!("角色 {} 配置的模型组不可用", role.as_str()))
}

fn recorded_model(
    db: &Connection,
    scope: &str,
    thread: &str,
    turn: &str,
) -> anyhow::Result<Option<(String, String, String, String, i64)>> {
    Ok(db
        .query_row(
            "SELECT model, parent, parent_turn, model_kind, barrier FROM gateway_subagent_models
         WHERE scope=?1 AND thread=?2 AND turn=?3",
            params![scope, thread, turn],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?)
}

fn parent_rollout_model(
    home: &Path,
    sqlite_home: &Path,
    parent: &str,
    turn: &str,
) -> anyhow::Result<String> {
    for path in crate::codex_sqlite::codex_session_db_paths_in_home(sqlite_home) {
        let Ok(database) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            continue;
        };
        if database.busy_timeout(Duration::from_millis(500)).is_err() {
            continue;
        }
        let Ok(record) = database
            .query_row(
                "SELECT rollout_path, source FROM threads WHERE id=?1",
                [parent],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
        else {
            continue;
        };
        let Some((rollout_path, source)) = record else {
            continue;
        };
        if serde_json::from_str::<Value>(&source)
            .ok()
            .is_some_and(|source| source.get("subagent").is_some())
        {
            bail!("父回合来自子智能体，缺少其已继承的模型身份，不能按裸模型重新选择供应商");
        }
        let rollout = std::fs::canonicalize(rollout_path).context("父回合记录不可读取")?;
        if !rollout.starts_with(home) {
            bail!("父回合记录不在当前 Codex Home 中");
        }
        for line in BufReader::new(File::open(rollout)?).lines() {
            let line = line?;
            if !line.contains("\"turn_context\"") {
                continue;
            }
            let Ok(row) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if row["type"] == "turn_context" && row["payload"]["turn_id"] == turn {
                let model = row["payload"]["model"].as_str().unwrap_or("").trim();
                if !model.is_empty() {
                    return Ok(model.to_string());
                }
            }
        }
    }
    bail!("找不到父回合的模型身份，拒绝回退到默认供应商")
}

fn patch_spawn_tools(
    tools: &mut Value,
    guidance: Option<&str>,
    native: bool,
    role_routing: bool,
) {
    let Some(tools) = tools.as_array_mut() else {
        return;
    };
    for tool in tools {
        let name = tool["name"].as_str().unwrap_or("").to_string();
        let native = native
            || matches!(
                name.as_str(),
                "multi_agent_v1" | "multi_agent_v2" | "multi_agent"
            );
        if tool["type"] == "namespace" {
            patch_spawn_tools(&mut tool["tools"], guidance, native, role_routing);
        } else if (native && name == "spawn_agent")
            || matches!(
                name.as_str(),
                "multi_agent_v1.spawn_agent" | "multi_agent_v2.spawn_agent"
            )
        {
            let original = tool["description"].as_str().unwrap_or("").to_owned();
            let original = original
                .split(POLICY_MARKER)
                .next()
                .unwrap_or("")
                .trim_end()
                .to_owned();
            let mut policies = Vec::new();
            let role_argument_available = if role_routing {
                expose_role_argument(tool)
            } else {
                false
            };
            if role_argument_available {
                policies.push(format!(
                    "启用 Codex++ 角色模型路由时，必须按任务显式设置 agent_type：agent_type={} 用于复杂协调与综合，agent_type={} 用于常规执行，agent_type={} 用于代码审查、安全审计和高风险复核；不要传 model，让 Codex++ Gateway 按角色组路由。",
                    AgentRole::Coordinator.agent_type(),
                    AgentRole::Worker.agent_type(),
                    AgentRole::Reviewer.agent_type(),
                ));
            }
            if let Some(guidance) = guidance {
                policies.push(guidance.to_string());
            }
            tool["description"] = Value::String(format!(
                "{original}\n{POLICY_MARKER} {}",
                policies.join(" ")
            ));
        }
    }
}

fn expose_role_argument(tool: &mut Value) -> bool {
    let Some(parameters) = tool.get_mut("parameters").and_then(Value::as_object_mut) else {
        return false;
    };
    let Some(properties) = parameters
        .get_mut("properties")
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    properties.entry("agent_type").or_insert_with(|| {
        serde_json::json!({
            "type": "string",
            "description": format!(
                "选择 Codex++ 角色：{} 负责复杂协调，{} 负责常规执行，{} 负责审查。",
                AgentRole::Coordinator.agent_type(),
                AgentRole::Worker.agent_type(),
                AgentRole::Reviewer.agent_type(),
            )
        })
    });
    true
}

pub(super) async fn prepare(
    gateway: &GatewaySettings,
    agent: &ToolId,
    request: &mut Value,
    headers: ProxySessionHeaders<'_>,
) -> anyhow::Result<()> {
    if *agent != ToolId::Codex || gateway.active_binding(agent).is_none() {
        return Ok(());
    }
    let role_routing = gateway.multi_agent_routing.enabled;
    let gateway = gateway.clone();
    let agent = agent.clone();
    let model = request["model"].as_str().unwrap_or("").to_string();
    let session = headers.session_id.map(str::to_owned);
    let thread = headers.thread_id.map(str::to_owned);
    let opencode_session = headers.opencode_session.map(str::to_owned);
    let client_identity = headers.client_identity.to_vec();
    let result = tokio::task::spawn_blocking(move || {
        let home = crate::codex_home::default_codex_home_dir();
        let sqlite_home = crate::codex_sqlite::resolve_sqlite_home_home_or_default(&home);
        decide_at(
            &gateway,
            &agent,
            &model,
            ProxySessionHeaders {
                session_id: session.as_deref(),
                thread_id: thread.as_deref(),
                opencode_session: opencode_session.as_deref(),
                client_identity: &client_identity,
            },
            &crate::paths::default_app_state_dir().join("gateway-subagent-models.sqlite"),
            &home,
            &sqlite_home,
            &diagnostic,
        )
    })
    .await;
    let decision = match result {
        Ok(result) => result?,
        Err(_) => {
            let _ = tokio::task::spawn_blocking(|| {
                diagnostic("worker_failed");
                let path =
                    crate::paths::default_app_state_dir().join("gateway-subagent-models.sqlite");
                if mark_registry_unreliable(&path).is_err() {
                    diagnostic("unreliable_marker_failed");
                }
            })
            .await;
            if marked_child(headers) {
                bail!("子智能体模型身份处理失败，拒绝隐式切换供应商");
            }
            return Ok(());
        }
    };
    apply_decision(request, decision, role_routing);
    Ok(())
}

fn apply_decision(request: &mut Value, decision: Decision, role_routing: bool) {
    if let Some(model) = decision.replacement {
        request["model"] = Value::String(model);
    }
    let guidance = decision.guidance.as_deref();
    if guidance.is_none() && !role_routing {
        return;
    }
    if let Some(tools) = request.get_mut("tools") {
        patch_spawn_tools(tools, guidance, false, role_routing);
    }
    if let Some(input) = request.get_mut("input").and_then(Value::as_array_mut) {
        for item in input {
            if item["type"] == "tool_search_output" {
                patch_spawn_tools(&mut item["tools"], guidance, false, role_routing);
            }
        }
    }
}

#[cfg(test)]
fn prepare_at(
    gateway: &GatewaySettings,
    agent: &ToolId,
    request: &mut Value,
    headers: ProxySessionHeaders<'_>,
    path: &Path,
    home: &Path,
    sqlite_home: &Path,
) -> anyhow::Result<()> {
    let decision = decide_at(
        gateway,
        agent,
        request["model"].as_str().unwrap_or(""),
        headers,
        path,
        home,
        sqlite_home,
        &|_| {},
    )?;
    apply_decision(request, decision, gateway.multi_agent_routing.enabled);
    Ok(())
}

fn decide_at(
    gateway: &GatewaySettings,
    agent: &ToolId,
    requested: &str,
    headers: ProxySessionHeaders<'_>,
    path: &Path,
    home: &Path,
    sqlite_home: &Path,
    report: &dyn Fn(&str),
) -> anyhow::Result<Decision> {
    if *agent != ToolId::Codex {
        return Ok(Decision::default());
    }
    // 路由组按 Agent 各自一份（#2972）。
    let scoped = gateway.for_agent(agent);
    let gateway: &GatewaySettings = &scoped;
    // #2987：仅按请求发送时，在任何登记 / sqlite 读取之前放行。
    // #3743：另开同供应商优先时才需要登记父回合，仍不注入继承模型指引。
    let follow_only =
        gateway.subagent_model_follow_request && !gateway.subagent_prefer_parent_provider;
    if follow_only && !gateway.multi_agent_routing.enabled {
        return Ok(Decision::default());
    }
    let Some(binding) = gateway.active_binding(agent) else {
        return Ok(Decision::default());
    };
    let mut identity = match Identity::read(headers) {
        Ok(identity) => identity,
        Err(_) => {
            report("invalid_metadata");
            if marked_child(headers) {
                bail!("子智能体回合身份无效，拒绝按裸模型隐式切换供应商");
            }
            if mark_registry_unreliable(path).is_err() {
                report("unreliable_marker_failed");
            }
            return Ok(Decision::default());
        }
    };
    if let Some(spawn) = persisted_native_spawn(sqlite_home, &identity.thread)? {
        if !identity.parent.is_empty() && identity.parent != spawn.parent {
            bail!("子智能体持久化父回合与请求身份不一致");
        }
        if identity.parent.is_empty() {
            identity.parent = spawn.parent;
        }
        identity.role = spawn.role;
        identity.native_spawn = true;
    }
    if identity.native_spawn && identity.role.is_none() {
        report("native_role_missing_or_unknown");
    }
    if follow_only && identity.role.is_none() {
        return Ok(Decision::default());
    }
    if identity.child
        && [
            &identity.thread,
            &identity.turn,
            &identity.parent,
            &identity.parent_turn,
        ]
        .iter()
        .any(|value| value.is_empty())
    {
        report("missing_child_identity");
        return Ok(Decision::default());
    }
    if identity.thread.is_empty() || identity.turn.is_empty() {
        return Ok(Decision::default());
    }
    if identity.child && identity.thread == identity.parent {
        report("invalid_child_identity");
        bail!("子智能体不能把自己声明为父回合");
    }
    let explicit = identity.child
        && (super::native_models::is_pinned(gateway, agent, requested)
            || (!identity.native_spawn && route::has_explicit_model_identity(gateway, binding, requested)));
    let role_model_override = if identity.child && !explicit {
        identity
            .role
            .map(|role| role_model(gateway, role))
            .transpose()?
            .flatten()
    } else {
        None
    };
    // 未命中角色组时，按请求发送的子回合与显式请求一样，不从登记表取父模型或上次子模型。
    let explicit = explicit
        || (identity.child
            && gateway.subagent_model_follow_request
            && gateway.subagent_prefer_parent_provider
            && role_model_override.is_none());
    let key = identity_key(path, home, sqlite_home, &identity.thread, &identity.turn);
    let pending = (!identity.child || explicit).then(|| begin_record(&key));
    let parent = identity_key(
        path,
        home,
        sqlite_home,
        &identity.parent,
        &identity.parent_turn,
    );
    if identity.child && !explicit && record_is_unreliable(&key) {
        bail!("子回合模型登记状态不确定，拒绝使用可能过期的身份");
    }
    if identity.child && !explicit && record_is_unreliable(&parent) {
        bail!("父回合模型登记未完成，拒绝使用可能过期的身份");
    }
    let result = record_decision(
        gateway,
        binding,
        requested,
        &identity,
        explicit,
        role_model_override,
        path,
        home,
        sqlite_home,
        report,
    );
    if identity.child && !explicit && record_is_unreliable(&parent) {
        if result.is_ok() && mark_registry_unreliable(path).is_err() {
            let pending = begin_record(&key);
            finish_record(&key, pending, false);
            report("unreliable_marker_failed");
        }
        bail!("父回合模型登记未完成，拒绝使用可能过期的身份");
    }
    match result {
        Ok(decision) => {
            if let Some(pending) = pending {
                finish_record(&key, pending, true);
            }
            Ok(decision)
        }
        Err(error) if identity.child && !explicit => Err(error),
        Err(_) => {
            report("registry_unavailable");
            let invalidated = mark_registry_unreliable(path).is_ok();
            if !invalidated {
                report("unreliable_marker_failed");
            }
            if let Some(pending) = pending {
                finish_record(&key, pending, invalidated);
            }
            Ok(Decision::default())
        }
    }
}

fn record_decision(
    gateway: &GatewaySettings,
    binding: &super::store::AgentBinding,
    requested: &str,
    identity: &Identity,
    explicit: bool,
    role_model_override: Option<String>,
    path: &Path,
    home: &Path,
    sqlite_home: &Path,
    report: &dyn Fn(&str),
) -> anyhow::Result<Decision> {
    let prefer_parent =
        gateway.subagent_model_follow_request && gateway.subagent_prefer_parent_provider;
    let parent_key = (prefer_parent && identity.child && explicit).then(|| {
        identity_key(path, home, sqlite_home, &identity.parent, &identity.parent_turn)
    });
    let home = std::fs::canonicalize(home)?;
    let sqlite_home = std::fs::canonicalize(sqlite_home)?;
    // 关闭偏好后，不能把按子请求选出的模型当成严格继承的历史登记。
    let scope = if prefer_parent {
        serde_json::to_string(&(&home, &sqlite_home, "prefer_parent_provider"))?
    } else {
        serde_json::to_string(&(&home, &sqlite_home))?
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?
    }
    let mut database = Connection::open(path)?;
    database.busy_timeout(Duration::from_millis(500))?;
    database.execute_batch(
        "CREATE TABLE IF NOT EXISTS gateway_subagent_models (
            scope TEXT NOT NULL, thread TEXT NOT NULL, turn TEXT NOT NULL,
            parent TEXT NOT NULL, parent_turn TEXT NOT NULL, model TEXT NOT NULL,
            updated_at INTEGER NOT NULL DEFAULT 0,
            model_kind TEXT NOT NULL DEFAULT '',
            barrier INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(scope, thread, turn)
        ) WITHOUT ROWID;",
    )?;
    if !has_column(&database, "updated_at")? {
        if let Err(error) = database.execute(
            "ALTER TABLE gateway_subagent_models ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0",
            [],
        ) {
            if !has_column(&database, "updated_at")? {
                return Err(error.into());
            }
        }
    }
    if !has_column(&database, "model_kind")? {
        if let Err(error) = database.execute(
            "ALTER TABLE gateway_subagent_models ADD COLUMN model_kind TEXT NOT NULL DEFAULT ''",
            [],
        ) {
            if !has_column(&database, "model_kind")? {
                return Err(error.into());
            }
        }
    }
    if !has_column(&database, "barrier")? {
        if let Err(error) = database.execute(
            "ALTER TABLE gateway_subagent_models ADD COLUMN barrier INTEGER NOT NULL DEFAULT 0",
            [],
        ) {
            if !has_column(&database, "barrier")? {
                return Err(error.into());
            }
        }
    }
    let barrier = read_barrier(path)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let fallback = if identity.child
        && !explicit
        && role_model_override.is_none()
        && (identity.native_spawn
            || recorded_model(&database, &scope, &identity.thread, &identity.turn)?.is_none())
        && recorded_model(&database, &scope, &identity.parent, &identity.parent_turn)?.is_none()
    {
        if barrier != 0 {
            bail!("父回合模型登记在故障后尚未重新确认");
        }
        Some(parent_rollout_model(
            &home,
            &sqlite_home,
            &identity.parent,
            &identity.parent_turn,
        )?)
    } else {
        None
    };
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let saved = recorded_model(&transaction, &scope, &identity.thread, &identity.turn)?;
    if let Some((_, parent, parent_turn, _, _)) = &saved {
        if parent != &identity.parent || parent_turn != &identity.parent_turn {
            bail!("子智能体父回合身份与已记录的身份不一致");
        }
    }
    if identity.child && !explicit && identity.native_spawn {
        if let Some((saved_model, _, _, saved_kind, saved_barrier)) = &saved {
            if *saved_barrier != barrier {
                let parent = recorded_model(
                    &transaction,
                    &scope,
                    &identity.parent,
                    &identity.parent_turn,
                )?;
                if !parent.is_some_and(|(parent_model, _, _, parent_kind, parent_barrier)| {
                    parent_barrier == barrier
                        && parent_model.as_str() == saved_model.as_str()
                        && parent_kind.as_str() == saved_kind.as_str()
                }) {
                    bail!("子回合模型登记在故障后尚未重新确认");
                }
            }
        }
    }
    let saved = if identity.child && !explicit && identity.native_spawn {
        let keep_saved = match saved.as_ref() {
            Some((_, _, _, saved_kind, _)) => {
                let parent = recorded_model(
                    &transaction,
                    &scope,
                    &identity.parent,
                    &identity.parent_turn,
                )?;
                parent.is_none_or(|(_, _, _, parent_kind, _)| {
                saved_kind.is_empty()
                    || parent_kind.is_empty()
                    || saved_kind == &parent_kind
                })
            }
            None => false,
        };
        if keep_saved { saved } else { None }
    } else {
        saved
    };
    // 只参考同一作用域、同一父回合已确认的供应商。无法确认就按原请求正常路由。
    let preferred = if let Some(key) = &parent_key
        && !record_is_unreliable(key)
        && let Some((parent, _, _, kind, version)) =
            recorded_model(&transaction, &scope, &identity.parent, &identity.parent_turn)?
        && version == barrier
        && kind == "provider"
    {
        route::subagent_model_on_parent_provider(gateway, binding, &parent, requested)
    } else {
        None
    };
    let rewrite = (identity.child && !explicit) || preferred.is_some();
    let (model, kind) = if identity.child && !explicit {
        if let Some(model) = role_model_override {
            let kind = route::model_identity_kind(gateway, binding, &model).to_string();
            (model, kind)
        } else if let Some((model, _, _, kind, saved_barrier)) = saved {
            if saved_barrier != barrier {
                let parent = recorded_model(
                    &transaction,
                    &scope,
                    &identity.parent,
                    &identity.parent_turn,
                )?;
                if !parent.is_some_and(|(parent_model, _, _, parent_kind, parent_barrier)| {
                    parent_barrier == barrier
                        && parent_model == model
                        && !parent_kind.is_empty()
                        && !kind.is_empty()
                        && parent_kind == kind
                }) {
                    bail!("子回合模型登记在故障后尚未重新确认");
                }
            }
            (model, kind)
        } else {
            match recorded_model(
                &transaction,
                &scope,
                &identity.parent,
                &identity.parent_turn,
            )? {
                Some((model, _, _, kind, saved_barrier)) => {
                    if saved_barrier != barrier {
                        bail!("父回合模型登记在故障后尚未重新确认");
                    }
                    (model, kind)
                }
                None => {
                    let model = fallback.context("父回合身份已变化，请重试")?;
                    let kind = route::model_identity_kind(gateway, binding, &model).to_string();
                    (model, kind)
                }
            }
        }
    } else {
        let model = if prefer_parent {
            // 默认回退（空请求或未知模型）不代表父回合明确选定了该供应商。
            preferred.unwrap_or_else(|| crate::model_suffix::parse_model_suffix(requested.trim()).0)
        } else {
            route::effective_model(
                gateway,
                binding,
                &route::binding_default_model(gateway, binding),
                requested,
            )
        };
        let kind = route::model_identity_kind(gateway, binding, &model).to_string();
        (model, kind)
    };
    let current_kind = route::model_identity_kind(gateway, binding, &model);
    let kind = if kind.is_empty() {
        current_kind.to_string()
    } else {
        kind
    };
    if identity.child
        && !explicit
        && (kind != current_kind
            || route::model_entry_members(gateway, binding, &model).is_empty()
            || route::effective_model(
                gateway,
                binding,
                &route::binding_default_model(gateway, binding),
                &model,
            ) != model)
    {
        bail!("父回合模型 {model} 的路由身份不可用或发生变化，拒绝隐式切换供应商");
    }
    transaction.execute(
        "INSERT INTO gateway_subagent_models(scope,thread,turn,parent,parent_turn,model,updated_at,model_kind,barrier)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
         ON CONFLICT(scope,thread,turn) DO UPDATE SET model=excluded.model, updated_at=excluded.updated_at, model_kind=excluded.model_kind, barrier=excluded.barrier",
        params![scope, identity.thread, identity.turn, identity.parent, identity.parent_turn, model, now, kind, barrier],
    )?;
    touch_ancestors(&transaction, &scope, &identity.thread, &identity.turn, now)?;
    transaction.commit()?;
    if rewrite
        && (read_barrier(path)? != barrier
            || parent_key.as_ref().is_some_and(record_is_unreliable))
    {
        bail!("父回合模型登记在请求期间发生变化");
    }
    maybe_cleanup(&database, now, report);
    let guidance = (!prefer_parent && route::has_explicit_model_identity(gateway, binding, &model))
        .then(|| {
            let instruction = if binding.native_model_defaults.is_empty() {
                "原生 spawn_agent 不要传 model；未指定角色模型时"
            } else {
                "原生 spawn_agent 默认省略 model，用户明确要求使用已固定的原生模型 ID 时传入该 ID；未指定角色模型或原生 ID 时"
            };
            format!("{instruction}继承父回合完整模型身份 {model}，包括 group/ 聚合组，不要按当前默认模型改写供应商。")
        });
    Ok(Decision {
        replacement: (rewrite && requested != model).then_some(model),
        guidance,
    })
}

fn has_column(database: &Connection, name: &str) -> anyhow::Result<bool> {
    Ok(database.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('gateway_subagent_models') WHERE name=?1)",
        [name],
        |row| row.get(0),
    )?)
}

fn touch_ancestors(
    database: &Connection,
    scope: &str,
    thread: &str,
    turn: &str,
    now: i64,
) -> anyhow::Result<()> {
    database.execute(
        "WITH RECURSIVE lineage(thread, turn, parent, parent_turn) AS (
            SELECT thread, turn, parent, parent_turn FROM gateway_subagent_models
              WHERE scope=?1 AND thread=?2 AND turn=?3
            UNION
            SELECT entry.thread, entry.turn, entry.parent, entry.parent_turn
              FROM gateway_subagent_models AS entry JOIN lineage
              ON entry.scope=?1 AND entry.thread=lineage.parent AND entry.turn=lineage.parent_turn
         ) UPDATE gateway_subagent_models SET updated_at=?4
           WHERE scope=?1 AND (thread, turn) IN (SELECT thread, turn FROM lineage)",
        params![scope, thread, turn, now],
    )?;
    Ok(())
}

fn cleanup_expired(database: &Connection, now: i64) -> anyhow::Result<()> {
    database.execute(
        "UPDATE gateway_subagent_models SET updated_at=?1 WHERE updated_at=0",
        [now],
    )?;
    database.execute(
        "DELETE FROM gateway_subagent_models WHERE updated_at < ?1",
        [now.saturating_sub(RETENTION_SECONDS)],
    )?;
    Ok(())
}

fn maybe_cleanup(database: &Connection, now: i64, report: &dyn Fn(&str)) {
    let now = now.max(0) as u64;
    let last = LAST_CLEANUP.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= CLEANUP_INTERVAL_SECONDS
        && LAST_CLEANUP
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        && cleanup_expired(database, now as i64).is_err()
    {
        report("cleanup_failed");
    }
}

#[cfg(test)]
#[path = "subagent_models_tests.rs"]
mod tests;
