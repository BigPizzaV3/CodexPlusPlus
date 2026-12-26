//! 本机 CLI 协作记录。每次状态转换均在 SQLite 写事务中完成；读取不会启动 agent。

#[cfg(windows)]
mod antigravity_windows;
pub mod discussion;
mod dsh;
pub mod executor;
pub mod integration;
pub mod mcp;
pub mod native_refresh;
mod queue_owner;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::gateway::store::{AgentRole, GatewayStore};

pub const MAX_PROMPT_BYTES: usize = 64 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_TASKS: usize = 1000;
const WORKER_LEASE_MS: u64 = 30 * 1000;
const QUEUED_LEASE_MS: u64 = 60 * 1000;
const APPROVAL_LEASE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// 排队任务由提交它的进程定期续租；间隔远小于 QUEUED_LEASE_MS，进程失联后才会过期。
const QUEUE_HEARTBEAT_MS: u64 = 10 * 1000;
/// 同一 Agent 运行中的任务达到并发上限时新任务排队，最多排这么多个（不含正在运行的，#2772）。
pub const MAX_QUEUED_PER_AGENT: usize = 8;
/// 每个 Agent 默认同时只运行一个任务，与 2.1.3 的排队行为一致（#2800）。
pub const DEFAULT_MAX_CONCURRENT_TASKS: u32 = 1;
/// 每个 Agent 同时运行的任务数上限的可选范围上界（#2800）。
pub const MAX_CONCURRENT_TASKS_LIMIT: u32 = 4;
const QUEUE_ABANDONED_PROGRESS: &str = "排队任务未启动";

/// 排队任务轮询一次的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueTurn {
    /// 已轮到并认领执行权，状态已转为 running。
    Start,
    /// 仍在排队；ahead 为还要结束几个任务才轮到本任务：更早提交的排队任务数，
    /// 加上运行中的任务超出「并发上限 - 1」的部分。并发上限为 1 时即前面的未结束任务数。
    Wait { ahead: usize },
    /// 已取消、已结束或 Agent/协作已关闭，不再启动。
    Stop,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentConfig {
    pub id: String,
    pub name: String,
    pub executable: String,
    pub enabled: bool,
    /// 空值沿用原生 CLI 的模型配置，不修改供应商配置。
    #[serde(default)]
    pub model: String,
    /// 仅 DSH 可选择由原生 CLI 复用已保存的认证，本工具不保存凭据。
    #[serde(default, skip_serializing_if = "is_false")]
    pub reuse_saved_auth: bool,
    /// 同一 Agent 最多同时运行的任务数（1–4），达到上限后新任务排队（#2800）。
    /// 旧配置没有此字段时取 1；取默认值时不写出，回退到 deny_unknown_fields 的旧版本仍能读取。
    #[serde(
        default = "default_max_concurrent_tasks",
        skip_serializing_if = "is_default_max_concurrent_tasks"
    )]
    pub max_concurrent_tasks: u32,
}

/// 用户选择角色时看到的配置及实际解析出的 CLI，自动查找的路径也可能在两次轮询间改变。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RolePreview {
    pub role: AgentRole,
    pub agent: AgentConfig,
    pub path: PathBuf,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn default_max_concurrent_tasks() -> u32 {
    DEFAULT_MAX_CONCURRENT_TASKS
}

fn is_default_max_concurrent_tasks(value: &u32) -> bool {
    *value == DEFAULT_MAX_CONCURRENT_TASKS
}

/// DSH 的临时模型配置需要同时指定供应商与模型，不能推测桌面当前选中的路由。
pub(super) fn parse_deepseek_model(value: &str) -> anyhow::Result<Option<(&str, &str)>> {
    if value.is_empty() {
        return Ok(None);
    }
    let (provider, model) = value
        .split_once('/')
        .context("DeepSeek 模型路由必须为 provider/model；留空沿用 headless 默认模型")?;
    if provider.is_empty()
        || !provider
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        || model.is_empty()
        || model.starts_with('-')
        || model.chars().any(char::is_control)
    {
        bail!("DeepSeek 模型路由格式无效，需填写有效的 provider/model");
    }
    Ok(Some((provider, model)))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CollaborationConfig {
    pub enabled: bool,
    #[serde(default = "default_agent_id")]
    pub default_agent_id: String,
    /// 仅为显式提供的角色选择外部 CLI。空映射不写入旧版配置。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub role_agents: BTreeMap<String, String>,
    pub agents: Vec<AgentConfig>,
    /// 单个子 Agent 任务的运行上限（分钟）。旧配置没有此字段时取默认 10 分钟（#2618）。
    /// 取默认值时不写出：v1.10.0 的结构带 `deny_unknown_fields`，回退旧版本时
    /// 多出的字段会让整份协作记录读不出来。
    #[serde(default = "default_max_runtime_minutes", skip_serializing_if = "is_default_max_runtime_minutes")]
    pub max_runtime_minutes: u32,
}

fn default_agent_id() -> String {
    "deepseek".to_string()
}

pub const DEFAULT_MAX_RUNTIME_MINUTES: u32 = 10;
/// 上限 4 小时：足够覆盖长任务，又不至于让卡死的 CLI 永久占着工作区。
pub const MAX_RUNTIME_MINUTES_LIMIT: u32 = 240;

fn default_max_runtime_minutes() -> u32 {
    DEFAULT_MAX_RUNTIME_MINUTES
}

fn is_default_max_runtime_minutes(value: &u32) -> bool {
    *value == DEFAULT_MAX_RUNTIME_MINUTES
}

// 同一份白名单供新配置、旧库升级、任务校验和 MCP 参数声明使用。
const BUILTIN_AGENTS: [(&str, &str); 6] = [
    ("codex", "Codex"),
    ("deepseek", "DeepSeek Harness"),
    ("claude", "Claude Code"),
    ("antigravity", "Google Antigravity"),
    ("workbuddy", "WorkBuddy Code"),
    ("trae", "TRAE CLI"),
];

fn supported_agent(id: &str) -> bool {
    BUILTIN_AGENTS.iter().any(|(known, _)| *known == id)
}

impl Default for CollaborationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            default_agent_id: default_agent_id(),
            role_agents: BTreeMap::new(),
            agents: BUILTIN_AGENTS
                .into_iter()
                .map(|(id, name)| AgentConfig {
                    id: id.to_string(),
                    name: name.to_string(),
                    executable: String::new(),
                    enabled: false,
                    model: String::new(),
                    reuse_saved_auth: false,
                    max_concurrent_tasks: DEFAULT_MAX_CONCURRENT_TASKS,
                })
                .collect(),
            max_runtime_minutes: DEFAULT_MAX_RUNTIME_MINUTES,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskRequest {
    pub agent_id: String,
    pub prompt: String,
    pub cwd: String,
    #[serde(default)]
    pub continue_task_id: Option<String>,
    #[serde(default)]
    pub role: Option<AgentRole>,
    /// 可选的模型组 ID；只对显式启用 Gateway 路由的 Codex CLI 生效。
    #[serde(default)]
    pub model_group: Option<String>,
    /// 管理器显式提交时可设为 false；MCP 请求默认为需人工批准。
    #[serde(default = "default_true")]
    pub requires_approval: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TaskRecord {
    pub id: String,
    pub agent_id: String,
    pub prompt: String,
    pub cwd: String,
    pub status: String,
    pub answer: String,
    pub error: String,
    pub session_id: String,
    pub parent_task_id: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub queued_at_ms: u64,
    pub cancel_requested: bool,
    pub progress: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<AgentRole>,
    /// 与 role、agent_id 一起记录创建任务时实际命中的映射，后续改配置不改派。
    #[serde(default, skip_serializing_if = "is_false")]
    pub role_mapped: bool,
    /// 仅 ask_model 使用。按次记录目标 CLI 的模型，要求单独人工确认，不复用普通任务的授权。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_group: Option<String>,
    #[serde(default)]
    pub requires_approval: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct State {
    config: CollaborationConfig,
    tasks: Vec<TaskRecord>,
    /// 目录路径可被重新指向，另存文件系统身份用于审批、续聊和启动时核对。
    #[serde(
        default,
        rename = "cwdIdentities",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    cwd_identities: BTreeMap<String, (u64, u64)>,
    /// 排队任务的持有进程：任务 id → 持有者 id（见 [`queue_owner`]），只记录仍在排队的任务。
    /// 旧版本读取时忽略此字段，回退不受影响。
    #[serde(
        default,
        rename = "queueOwners",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    queue_owners: BTreeMap<String, String>,
    /// 运行中任务的监督者：认领任务的同一事务登记，监督任务退出后独立释放。
    /// 电脑睡眠导致心跳暂停超过租约时，只要监督任务仍存活就不把运行中的任务误判为失联。
    /// 旧版本读取时忽略此字段，回退不受影响。
    #[serde(
        default,
        rename = "runningOwners",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    running_owners: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
    owner: Arc<OnceLock<Option<queue_owner::Owner>>>,
}

struct TaskDirectory {
    path: PathBuf,
    file: std::fs::File,
}

impl TaskDirectory {
    fn open(path: &Path) -> anyhow::Result<Self> {
        if !path.is_absolute() || !path.is_dir() {
            bail!("工作目录必须是已存在的绝对目录");
        }
        let path = path.canonicalize().context("无法确认任务工作目录")?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
                FILE_SHARE_WRITE,
            };
            // 在 CreateProcess 使用目录名之前，阻止已核对的目录被重命名或删除。
            options
                .access_mode(0)
                .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
                .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0);
        }
        let file = options.open(&path).context("无法打开任务工作目录")?;
        let metadata = file.metadata()?;
        if !metadata.is_dir() || crate::session_retention_guard::metadata_is_link(&metadata) {
            bail!("任务工作目录已变化，请重新确认");
        }
        Ok(Self { path, file })
    }

    fn identity(&self) -> anyhow::Result<(u64, u64)> {
        crate::codex_sqlite::opened_file_identity(&self.file).context("无法核对任务工作目录")
    }

    fn verified(cwd: &str, expected: Option<(u64, u64)>) -> anyhow::Result<Self> {
        let directory = Self::open(Path::new(cwd))?;
        if directory.path != Path::new(cwd)
            || (expected.is_some() && Some(directory.identity()?) != expected)
        {
            bail!(
                "任务工作目录已变化，当前解析为 {}。请重新确认目录后提交。",
                directory.path.display()
            );
        }
        Ok(directory)
    }
}

impl Default for Store {
    fn default() -> Self {
        Self::new(crate::paths::default_app_state_dir().join("agent-collaboration.sqlite3"))
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

pub fn is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

// 选择方式由入口决定，MCP 调用者不能传入或伪造。
enum AgentSelection {
    Explicit,
    Delegate,
    RolePreview(Option<RolePreview>),
    ModelQuestion(String),
}

fn validate_cli_model(agent: &str, model: &str) -> anyhow::Result<()> {
    if !matches!(agent, "workbuddy" | "trae") {
        bail!("单次模型问答仅支持 WorkBuddy Code 和 TRAE CLI");
    }
    // 作为单个 --model 值传入；Windows 上 CLI 也可能由 .cmd 启动。
    if model.len() > 128
        || model.trim() != model
        || !model.starts_with(char::is_alphanumeric)
        || !model.chars().all(|ch| ch.is_alphanumeric() || " _-.:/+@".contains(ch))
    {
        bail!("请提供有效的目标 CLI 模型 ID（最多 128 字节）");
    }
    Ok(())
}

impl Store {
    /// path 是独立的协作 SQLite 文件，不是 Codex 的会话或凭据数据库。
    pub fn new(path: PathBuf) -> Self {
        Self { path, owner: Arc::default() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn owners_dir(&self) -> PathBuf {
        queue_owner::owners_dir(&self.path)
    }

    fn owner_token(&self) -> Option<&str> {
        // 标记文件不可用时沿用超时租约。只读查询和直接 claim 不需要创建标记。
        self.owner.get_or_init(|| queue_owner::Owner::acquire(&self.owners_dir()).ok())
            .as_ref().map(queue_owner::Owner::token)
    }

    fn connect(&self) -> anyhow::Result<Connection> {
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).context("无法创建协作记录目录")?;
        }
        if std::fs::symlink_metadata(&self.path)
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            bail!("协作状态文件不能是符号链接");
        }
        // 首次创建即使用私有权限，避免任务提示词短暂暴露在默认可读文件中。
        let mut options = std::fs::OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        drop(options.open(&self.path).context("无法打开协作记录")?);
        let connection = Connection::open(&self.path).context("无法连接协作数据库")?;
        connection.busy_timeout(Duration::from_secs(10))?;
        // 启用 WAL 模式允许并发读写；已在 WAL 模式时跳过 pragma 写入，避免只读路径争用写锁。
        let journal_mode: String = connection
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap_or_default();
        if !journal_mode.eq_ignore_ascii_case("wal") {
            let _ = connection.pragma_update(None, "journal_mode", "WAL");
        }
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS collaboration_state (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 payload TEXT NOT NULL
             );",
        )?;
        Ok(connection)
    }

    fn with_state<T>(
        &self,
        change: impl FnOnce(&mut State) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let payload: Option<String> = transaction
            .query_row(
                "SELECT payload FROM collaboration_state WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let mut state = parse_state(payload.as_deref())?;
        expire_abandoned_tasks(&self.owners_dir(), &mut state);
        let result = change(&mut state)?;
        let updated = serde_json::to_string(&state)?;
        // 状态轮询仍经同一事务读取，但内容未变时不反复重写完整任务记录。
        if payload.as_deref() != Some(updated.as_str()) {
            transaction.execute(
                "INSERT INTO collaboration_state(id, payload) VALUES(1, ?1)
                 ON CONFLICT(id) DO UPDATE SET payload = excluded.payload",
                params![updated],
            )?;
        }
        transaction.commit()?;
        Ok(result)
    }

    /// 只读取一份状态（不开写事务、不落盘）。租约过期只在这份内存视图里计算，
    /// 由之后的写事务落盘。
    fn read_state(&self) -> anyhow::Result<State> {
        let connection = self.connect()?;
        let payload: Option<String> = connection
            .query_row(
                "SELECT payload FROM collaboration_state WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let mut state = parse_state(payload.as_deref())?;
        expire_abandoned_tasks(&self.owners_dir(), &mut state);
        Ok(state)
    }

    /// 只读查询：不开启 IMMEDIATE 写事务、不竞争全局写锁，适用于纯读路径。
    fn with_state_readonly<T>(
        &self,
        read: impl FnOnce(&State) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let state = self.read_state()?;
        read(&state)
    }

    /// 拓展可见的本地只读快照：仅输出白名单字段，不检查 CLI、不刷新租约或过期状态。
    /// 缺失数据库、状态表或记录时返回默认值；只读取主数据库已落盘的快照，
    /// 不合并尚未 checkpoint 的 WAL，也不创建数据库、日志、共享内存文件或迁移 schema。
    pub fn extension_summary(&self, limit: usize) -> anyhow::Result<Value> {
        let payload: Option<String> = match std::fs::symlink_metadata(&self.path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("无法检查协作状态文件"),
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    bail!("协作状态文件不能是符号链接");
                }
                if !metadata.is_file() {
                    bail!("协作状态文件不是普通文件");
                }
                let path = self.path.canonicalize().context("无法定位协作状态文件")?;
                let mut uri = reqwest::Url::from_file_path(path)
                    .map_err(|_| anyhow::anyhow!("无法生成协作数据库只读地址"))?;
                // 仅 READ_ONLY 在 WAL 模式仍可能创建 -shm；immutable 禁止这类磁盘副作用。
                uri.set_query(Some("mode=ro&immutable=1"));
                let connection = Connection::open_with_flags(
                    uri.as_str(),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                        | rusqlite::OpenFlags::SQLITE_OPEN_URI
                        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .context("无法只读连接协作数据库")?;
                let has_state: bool = connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master \
                     WHERE type = 'table' AND name = 'collaboration_state')",
                    [],
                    |row| row.get(0),
                )?;
                if has_state {
                    connection
                        .query_row(
                            "SELECT payload FROM collaboration_state WHERE id = 1",
                            [],
                            |row| row.get(0),
                        )
                        .optional()?
                } else {
                    None
                }
            }
        };
        let mut state = parse_state(payload.as_deref())?;
        let total = state.tasks.len();
        // 更新时间相同用 id 排序，避免不同页限额下顺序漂移。
        state.tasks.sort_by(|left, right| {
            right
                .updated_at_ms
                .cmp(&left.updated_at_ms)
                .then_with(|| left.id.cmp(&right.id))
        });
        let agents: Vec<Value> = state
            .config
            .agents
            .iter()
            .map(|agent| {
                json!({
                    "id": agent.id,
                    "name": agent.name,
                    "enabled": agent.enabled,
                    "model": agent.model,
                    "maxConcurrentTasks": agent.max_concurrent_tasks,
                })
            })
            .collect();
        let tasks: Vec<Value> = state
            .tasks
            .iter()
            .take(limit.clamp(1, 200))
            .map(|task| {
                json!({
                    "id": task.id,
                    "agentId": task.agent_id,
                    "status": task.status,
                    "createdAtMs": task.created_at_ms,
                    "updatedAtMs": task.updated_at_ms,
                    "cancelRequested": task.cancel_requested,
                })
            })
            .collect();
        Ok(json!({ "enabled": state.config.enabled, "agents": agents, "tasks": tasks, "total": total }))
    }

    pub fn config(&self) -> anyhow::Result<CollaborationConfig> {
        self.with_state_readonly(|state| Ok(state.config.clone()))
    }

    pub fn save_config(&self, config: CollaborationConfig) -> anyhow::Result<CollaborationConfig> {
        let config = normalize_config(config)?;
        self.with_state(|state| {
            for task in &mut state.tasks {
                if !is_terminal(&task.status)
                    && (!config.enabled
                        || !config
                            .agents
                            .iter()
                            .any(|agent| agent.id == task.agent_id && agent.enabled))
                {
                    task.cancel_requested = true;
                    task.updated_at_ms = now_ms();
                    if matches!(task.status.as_str(), "queued" | "awaiting_approval") {
                        task.status = "cancelled".to_string();
                        task.progress = "协作已关闭，任务未启动".to_string();
                    }
                }
            }
            state.config = config;
            Ok(state.config.clone())
        })
    }

    pub fn snapshot(&self) -> anyhow::Result<Value> {
        self.snapshot_with_task(None)
    }

    /// 续聊中的父任务即使离开最近记录，也按 ID 从同一份状态取回。
    pub fn snapshot_with_task(&self, pinned_id: Option<&str>) -> anyhow::Result<Value> {
        self.with_state_readonly(|state| {
            let availability: Vec<Value> = state
                .config
                .agents
                .iter()
                .map(|agent| {
                    let resolution = executor::resolve_executable_detailed(agent);
                    // configuredMissing / recovered：已保存路径失效、以及是否已自动改用当前 CLI（#2751）。
                    json!({"id": agent.id, "available": resolution.path.is_some(),
                    "configuredMissing": resolution.configured_missing,
                    "recovered": resolution.recovered(),
                    "path": resolution.path.map(|path| path.to_string_lossy().into_owned())})
                })
                .collect();
            let mut tasks = state.tasks.clone();
            tasks.sort_by(|left, right| {
                is_terminal(&left.status)
                    .cmp(&is_terminal(&right.status))
                    .then_with(|| right.created_at_ms.cmp(&left.created_at_ms))
                    .then_with(|| right.id.cmp(&left.id))
            });
            let active_count = tasks
                .iter()
                .filter(|task| !is_terminal(&task.status))
                .count();
            tasks.truncate(50.max(active_count));
            if let Some(id) = pinned_id
                && !tasks.iter().any(|task| task.id == id)
                && let Some(parent) = state.tasks.iter().find(|task| task.id == id)
            {
                tasks.push(parent.clone());
            }
            Ok(
                json!({"config": state.config, "availability": availability, "tasks": tasks,
                "capabilities": {"cliTasks": true, "desktopSessionWake": false,
                    "maxQueuedPerAgent": MAX_QUEUED_PER_AGENT,
                    "maxConcurrentTasksLimit": MAX_CONCURRENT_TASKS_LIMIT}}),
            )
        })
    }

    pub fn submit(&self, request: TaskRequest) -> anyhow::Result<TaskRecord> {
        self.submit_inner(request, AgentSelection::Explicit)
    }

    /// 管理器按角色提交时携带预览的目标，配置变化时请用户重新确认。
    pub fn submit_by_role(&self, request: TaskRequest) -> anyhow::Result<TaskRecord> {
        self.submit_by_role_with_preview(request, None)
    }

    pub fn submit_by_role_with_preview(
        &self,
        request: TaskRequest,
        preview: Option<RolePreview>,
    ) -> anyhow::Result<TaskRecord> {
        self.submit_inner(request, AgentSelection::RolePreview(preview))
    }

    fn submit_model_question(
        &self,
        agent_id: String,
        model: String,
        prompt: String,
    ) -> anyhow::Result<TaskRecord> {
        validate_cli_model(&agent_id, &model)?;
        self.submit_inner(
            TaskRequest {
                agent_id,
                prompt,
                cwd: String::new(),
                continue_task_id: None,
                role: None,
                model_group: None,
                requires_approval: true,
            },
            AgentSelection::ModelQuestion(model),
        )
    }

    fn submit_inner(
        &self,
        mut request: TaskRequest,
        selection: AgentSelection,
    ) -> anyhow::Result<TaskRecord> {
        if request.prompt.trim().is_empty()
            || request.prompt.len() > MAX_PROMPT_BYTES
            || request.prompt.contains('\0')
        {
            bail!("任务内容不能为空，且不能超过 64 KiB 或包含空字符");
        }
        let (cwd, cwd_identity) = if matches!(selection, AgentSelection::ModelQuestion(_)) {
            // 请求中不接受工作区。批准后由执行器为本次问答准备空目录。
            (String::new(), None)
        } else {
            let directory = TaskDirectory::open(Path::new(&request.cwd))?;
            let cwd = directory.path
                .to_str()
                .context("工作目录必须是有效 UTF-8 路径")?
                .to_string();
            (cwd, Some(directory.identity()?))
        };
        let role = request
            .role
            .unwrap_or_else(|| infer_role(&request.prompt));
        self.with_state(|state| {
            if !state.config.enabled {
                bail!("请先在 Codex++ 中开启 agent 协作");
            }
            // 推断角色仍可用于模型组，但不能据此更换执行器。选择与入队共用配置快照。
            let routes = &state.config.role_agents;
            let mapped = request.role.and_then(|role| routes.get(role.as_str()));
            let role_mapped = match &selection {
                AgentSelection::Explicit | AgentSelection::ModelQuestion(_) => false,
                AgentSelection::Delegate => {
                    if request.role.is_none() && !routes.is_empty() {
                        bail!("已配置角色执行器，请明确指定 role 或 agentId");
                    }
                    request.agent_id.clone_from(mapped.unwrap_or(&state.config.default_agent_id));
                    mapped.is_some()
                }
                AgentSelection::RolePreview(_) => {
                    if mapped != Some(&request.agent_id) {
                        bail!("角色执行器未设置或已变化，请刷新后重新确认");
                    }
                    true
                }
            };
            let requires_approval = role_mapped || request.requires_approval;
            if !supported_agent(&request.agent_id) {
                bail!("不支持的 agent 配置");
            }
            let agent = state
                .config
                .agents
                .iter()
                .find(|agent| agent.id == request.agent_id && agent.enabled)
                .with_context(|| format!("此 agent 尚未启用（{}）", request.agent_id))?;
            let executable = executor::resolve_executable(agent)
                .with_context(|| format!("未找到此 agent 的 CLI 可执行文件（{}）", agent.id))?;
            if let AgentSelection::RolePreview(Some(preview)) = &selection
                && (preview.role != role || preview.agent != *agent || preview.path != executable)
            {
                bail!("角色执行器未设置或已变化，请刷新后重新确认");
            }
            let model_group =
                resolve_task_model_group(agent, role, request.model_group.as_deref())?;
            if state.tasks.len() >= MAX_TASKS {
                bail!("协作记录已达到 1000 条上限，请使用新的协作状态文件");
            }
            // 同一 Agent 达到并发上限时排队而不是拒绝；排队数有上限，避免无界堆积（#2772）。
            let queued = state
                .tasks
                .iter()
                .filter(|task| {
                    task.agent_id == request.agent_id
                        && matches!(task.status.as_str(), "queued" | "awaiting_approval")
                })
                .count();
            if queued >= MAX_QUEUED_PER_AGENT {
                bail!(
                    "此 agent 已有 {queued} 个排队任务，达到每个 Agent 最多排队 {MAX_QUEUED_PER_AGENT} 个的上限；请等待前面的任务结束，或取消部分排队任务后再提交"
                );
            }
            // 新任务排在所有已有任务之后（下标即 tasks.len()）。
            let ahead = tasks_ahead(
                &state.tasks,
                &request.agent_id,
                state.tasks.len(),
                concurrency_limit(&state.config, &request.agent_id),
            );
            let (parent_task_id, session_id) =
                if let Some(parent_id) = request.continue_task_id.as_deref() {
                    let parent = state
                        .tasks
                        .iter()
                        .find(|task| task.id == parent_id)
                        .context("找不到要继续的任务")?;
                    if parent.agent_id != request.agent_id
                        || parent.cwd != cwd
                        || state.cwd_identities.get(parent_id).is_some_and(|identity| {
                            Some(*identity) != cwd_identity
                        })
                    {
                        bail!("续聊必须使用同一个 agent 和工作目录");
                    }
                    if parent.status != "completed" || parent.session_id.is_empty() {
                        bail!("只能继续有原生会话 ID 的已完成任务");
                    }
                    if state.tasks.iter().any(|task| {
                        task.agent_id == parent.agent_id
                            && task.session_id == parent.session_id
                            && !is_terminal(&task.status)
                    }) {
                        bail!("此原生会话已有待执行或运行中的任务，请等待其结束");
                    }
                    (Some(parent.id.clone()), parent.session_id.clone())
                } else {
                    (None, String::new())
                };
            let timestamp = now_ms();
            let task = TaskRecord {
                id: uuid::Uuid::new_v4().to_string(),
                agent_id: request.agent_id,
                prompt: request.prompt,
                cwd,
                status: if requires_approval {
                    "awaiting_approval".to_string()
                } else {
                    "queued".to_string()
                },
                answer: String::new(),
                error: String::new(),
                session_id,
                parent_task_id,
                created_at_ms: timestamp,
                updated_at_ms: timestamp,
                queued_at_ms: if requires_approval { 0 } else { timestamp },
                cancel_requested: false,
                progress: if requires_approval {
                    "等待用户批准后启动".to_string()
                } else {
                    queue_progress(ahead)
                },
                role: (!matches!(selection, AgentSelection::ModelQuestion(_))).then_some(role),
                role_mapped,
                cli_model: match selection {
                    AgentSelection::ModelQuestion(model) => Some(model),
                    _ => None,
                },
                model_group,
                requires_approval,
            };
            if let Some(identity) = cwd_identity {
                state.cwd_identities.insert(task.id.clone(), identity);
            }
            state.tasks.push(task.clone());
            Ok(task)
        })
    }

    pub fn task(&self, id: &str) -> anyhow::Result<TaskRecord> {
        self.task_with_directory(id).map(|(task, _)| task)
    }

    fn task_with_directory(&self, id: &str) -> anyhow::Result<(TaskRecord, Option<(u64, u64)>)> {
        self.with_state_readonly(|state| {
            let task = state
                .tasks
                .iter()
                .find(|task| task.id == id)
                .context("找不到协作任务")?;
            Ok((task.clone(), state.cwd_identities.get(id).copied()))
        })
    }

    pub fn approve(&self, id: &str) -> anyhow::Result<TaskRecord> {
        self.approve_checked(id, None)
    }

    /// 普通批准和旧版自动批准都不能启动按次指定模型的请求。
    pub fn approve_model(&self, id: &str, agent: &str, model: &str) -> anyhow::Result<TaskRecord> {
        validate_cli_model(agent, model)?;
        self.approve_checked(id, Some((agent, model)))
    }

    fn approve_checked(
        &self,
        id: &str,
        expected: Option<(&str, &str)>,
    ) -> anyhow::Result<TaskRecord> {
        self.with_state(|state| {
            let expected_cwd = state.cwd_identities.get(id).copied();
            let task = find_task(state, id)?;
            if task.status != "awaiting_approval" {
                bail!("只有等待批准的任务才能启动");
            }
            if task.cli_model.as_deref().map(|model| (task.agent_id.as_str(), model)) != expected {
                bail!("请手动核对并确认本次模型问答的 Agent 和模型");
            }
            let directory = if task.cli_model.is_none() {
                Some(TaskDirectory::verified(&task.cwd, expected_cwd)?)
            } else {
                None
            };
            task.status = "queued".to_string();
            task.progress = "用户已批准，等待启动 CLI".to_string();
            task.updated_at_ms = now_ms();
            task.queued_at_ms = task.updated_at_ms;
            let record = task.clone();
            if let Some(directory) = directory {
                // 旧版待批准记录只有规范化路径，此次批准时补齐目录身份。
                state.cwd_identities.insert(id.to_string(), directory.identity()?);
            }
            Ok(record)
        })
    }

    pub fn reject(&self, id: &str) -> anyhow::Result<TaskRecord> {
        self.with_state(|state| {
            let task = find_task(state, id)?;
            if task.status != "awaiting_approval" {
                bail!("只有等待批准的任务才能拒绝");
            }
            task.status = "cancelled".to_string();
            task.error = "用户未批准，任务没有启动".to_string();
            task.progress = "用户未批准，任务没有启动".to_string();
            task.updated_at_ms = now_ms();
            Ok(task.clone())
        })
    }

    /// 事务内竞争唯一执行权，重复 spawn 不会重复运行同一任务；未轮到时返回 false。
    pub fn claim(&self, id: &str) -> anyhow::Result<bool> {
        Ok(self.poll_queue(id)? == QueueTurn::Start)
    }

    /// 排队任务的单次轮询：轮到时认领执行权，否则刷新排队进度并续租。
    /// 同一 Agent 按提交顺序启动：运行中的任务数小于该 Agent 的并发上限、且前面没有更早的排队任务
    /// 时才轮到（#2800）；达到上限时，任一运行中的任务结束（完成、失败、取消、中断）后下一个轮到。
    /// 判断与认领在同一个 IMMEDIATE 写事务里，多个进程同时轮询也不会超过上限。
    /// 轮询的进程登记为该任务的持有者：之后租约因睡眠或卡顿过期时，只要持有进程还在就不判为失联。
    pub fn poll_queue(&self, id: &str) -> anyhow::Result<QueueTurn> {
        self.poll_queue_inner(id, false)
    }

    fn poll_queue_inner(&self, id: &str, supervised: bool) -> anyhow::Result<QueueTurn> {
        self.with_state(|state| {
            let index = state
                .tasks
                .iter()
                .position(|task| task.id == id)
                .context("找不到协作任务")?;
            let task = &state.tasks[index];
            if task.status != "queued"
                || task.cancel_requested
                || !agent_enabled(&state.config, &task.agent_id)
            {
                return Ok(QueueTurn::Stop);
            }
            let ahead = tasks_ahead(
                &state.tasks,
                &task.agent_id,
                index,
                concurrency_limit(&state.config, &task.agent_id),
            );
            let timestamp = now_ms();
            if ahead == 0 {
                state.queue_owners.remove(id);
                if supervised && let Some(owner) = self.owner_token() {
                    state.running_owners.insert(id.to_string(), owner.to_string());
                }
                let sharing = running_in_same_cwd(&state.tasks, index);
                let task = &mut state.tasks[index];
                task.status = "running".to_string();
                task.progress = if sharing == 0 {
                    "正在启动 CLI".to_string()
                } else {
                    format!("正在启动 CLI；{}", same_cwd_hint(sharing))
                };
                task.updated_at_ms = timestamp;
                return Ok(QueueTurn::Start);
            }
            if let Some(owner) = self.owner_token() {
                state.queue_owners.insert(id.to_string(), owner.to_string());
            }
            let task = &mut state.tasks[index];
            // 内容未变且租约仍新时不写库，避免排队轮询反复重写整份记录。
            if !queue_wait_is_current(task, ahead, timestamp) {
                task.progress = queue_progress(ahead);
                task.updated_at_ms = timestamp;
            }
            Ok(QueueTurn::Wait { ahead })
        })
    }

    /// 排队任务的只读检查（不开写事务）：仍要等、且进度和租约都不用更新时返回 Some(前面的任务数)；
    /// 轮到了、已不在排队、进度有变或该续租时返回 None，由调用方再走 [`Store::poll_queue`]。
    fn peek_queue(&self, id: &str) -> anyhow::Result<Option<usize>> {
        let state = self.read_state()?;
        let Some(index) = state.tasks.iter().position(|task| task.id == id) else {
            return Ok(None);
        };
        let task = &state.tasks[index];
        if task.status != "queued"
            || task.cancel_requested
            || !agent_enabled(&state.config, &task.agent_id)
        {
            return Ok(None);
        }
        let ahead = tasks_ahead(
            &state.tasks,
            &task.agent_id,
            index,
            concurrency_limit(&state.config, &task.agent_id),
        );
        Ok((ahead > 0 && queue_wait_is_current(task, ahead, now_ms())).then_some(ahead))
    }

    /// 与该任务同一工作目录、且可能与它同时运行的其他未结束任务数（只读，#2800）。
    /// 不同 Agent 的任务总可能并行；同一 Agent 只有并发上限大于 1 时才会并行。
    /// 不强制分目录，只用于给调用方一句提示。
    pub fn overlapping_cwd_tasks(&self, id: &str) -> anyhow::Result<usize> {
        let state = self.read_state()?;
        let task = state
            .tasks
            .iter()
            .find(|task| task.id == id)
            .context("找不到协作任务")?;
        if task.cli_model.is_some() {
            return Ok(0);
        }
        let same_agent_parallel = concurrency_limit(&state.config, &task.agent_id) > 1;
        Ok(state
            .tasks
            .iter()
            .filter(|other| {
                other.id != task.id
                    && other.cwd == task.cwd
                    && !is_terminal(&other.status)
                    && (other.agent_id != task.agent_id || same_agent_parallel)
            })
            .count())
    }

    /// 执行进程退出时放弃仍在排队的任务：任务从未启动，标记失败并说明可重新提交。
    /// 已不在排队（已启动或已结束）时不做改动并返回 false。
    pub fn abandon_queued(&self, id: &str, reason: &str) -> anyhow::Result<bool> {
        self.abandon_before_launch(id, reason, false)
    }

    /// 同 [`Store::abandon_queued`]；`include_claimed` 时本进程已认领（running）但确定还没启动 CLI 的
    /// 任务也按未启动处理。只有确知 CLI 未启动的调用方（认领后、启动前被中止）才能传 true。
    fn abandon_before_launch(
        &self,
        id: &str,
        reason: &str,
        include_claimed: bool,
    ) -> anyhow::Result<bool> {
        self.with_state(|state| {
            let task = find_task(state, id)?;
            if task.status != "queued" && !(include_claimed && task.status == "running") {
                return Ok(false);
            }
            task.status = if task.cancel_requested {
                "cancelled"
            } else {
                "failed"
            }
            .to_string();
            task.error = bounded_text(reason, 8192);
            task.progress = QUEUE_ABANDONED_PROGRESS.to_string();
            task.updated_at_ms = now_ms();
            state.queue_owners.remove(id);
            state.running_owners.remove(id);
            Ok(true)
        })
    }

    pub fn update_progress(&self, id: &str, text: &str) -> anyhow::Result<()> {
        self.with_state(|state| {
            let task = find_task(state, id)?;
            if !is_terminal(&task.status) {
                task.progress = bounded_text(text, 4096);
                task.updated_at_ms = now_ms();
            }
            Ok(())
        })
    }

    pub fn finish(
        &self,
        id: &str,
        status: &str,
        answer: &str,
        error: &str,
        session_id: &str,
    ) -> anyhow::Result<TaskRecord> {
        if !is_terminal(status) {
            bail!("任务结束状态无效");
        }
        if session_id.len() > 512 || session_id.chars().any(|value| value.is_control()) {
            bail!("CLI 会话 ID 格式无效");
        }
        self.with_state(|state| {
            let task = find_task(state, id)?;
            // 完成和取消并发时保留已提交的终态；取消一旦进入事务就不能被完成覆盖。
            if !is_terminal(&task.status) {
                let oversized = answer.len() > MAX_OUTPUT_BYTES;
                task.status = if task.cancel_requested {
                    "cancelled"
                } else if oversized {
                    "failed"
                } else {
                    status
                }
                .to_string();
                task.answer = if oversized {
                    String::new()
                } else {
                    answer.to_string()
                };
                task.error = if oversized {
                    "CLI 输出超过 256 KiB 上限，未保存不完整结果。".to_string()
                } else {
                    bounded_text(error, 8192)
                };
                if task.cli_model.is_none() && !session_id.is_empty() {
                    task.session_id = session_id.to_string();
                }
                task.updated_at_ms = now_ms();
                task.progress = match task.status.as_str() {
                    "completed" => "任务已完成",
                    "cancelled" => "任务已取消",
                    _ => "任务失败",
                }
                .to_string();
            }
            let record = task.clone();
            state.queue_owners.remove(id);
            state.running_owners.remove(id);
            Ok(record)
        })
    }

    pub fn cancel(&self, id: &str) -> anyhow::Result<TaskRecord> {
        self.with_state(|state| {
            let task = find_task(state, id)?;
            if !is_terminal(&task.status) {
                task.updated_at_ms = now_ms();
                if matches!(task.status.as_str(), "queued" | "awaiting_approval") {
                    task.status = "cancelled".to_string();
                    task.progress = "任务尚未启动，已取消".to_string();
                } else {
                    task.cancel_requested = true;
                    task.progress = "正在停止 CLI；已发生的操作不会撤销".to_string();
                }
            }
            Ok(task.clone())
        })
    }

    /// 批量删除已结束的历史任务记录（#3521）。仍在排队或执行中的任务不允许删除。
    pub fn delete_tasks(&self, ids: &[String]) -> anyhow::Result<usize> {
        let targets: std::collections::HashSet<&str> = ids
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .collect();
        if targets.is_empty() {
            bail!("请先选择要删除的任务记录");
        }
        self.with_state(|state| {
            let mut matched_active = false;
            let before = state.tasks.len();
            state.tasks.retain(|task| {
                if !targets.contains(task.id.as_str()) {
                    return true;
                }
                if !is_terminal(&task.status) {
                    matched_active = true;
                    return true;
                }
                state.cwd_identities.remove(&task.id);
                false
            });
            let deleted = before - state.tasks.len();
            if deleted == 0 && matched_active {
                bail!("正在执行或排队中的任务无法删除，请先取消后再删");
            }
            Ok(deleted)
        })
    }

    pub fn worker_should_stop(&self, id: &str) -> anyhow::Result<bool> {
        self.with_state_readonly(|state| {
            let task = state
                .tasks
                .iter()
                .find(|task| task.id == id)
                .context("找不到协作任务")?;
            Ok(task.cancel_requested
                || is_terminal(&task.status)
                || !state.config.enabled
                || !state
                    .config
                    .agents
                    .iter()
                    .any(|agent| agent.id == task.agent_id && agent.enabled))
        })
    }

    pub fn touch(&self, id: &str) -> anyhow::Result<()> {
        self.with_state(|state| {
            let task = find_task(state, id)?;
            if !is_terminal(&task.status) {
                task.updated_at_ms = now_ms();
            }
            Ok(())
        })
    }
}

/// 排在 index 处的 agent_id 任务还要等几个任务结束才轮到：更早提交的排队任务数，
/// 加上运行中的任务超出「并发上限 - 1」的部分（#2800）。为 0 即运行中的任务数小于上限、
/// 且前面没有更早的排队任务，可以启动。并发上限为 1 时等于前面的未结束任务数，与 #2772 一致。
/// 任务按提交顺序追加且不删除，向量顺序即排队顺序；index 可以等于 tasks.len()（尚未写入的新任务）。
fn tasks_ahead(tasks: &[TaskRecord], agent_id: &str, index: usize, limit: usize) -> usize {
    let (mut running, mut earlier_queued) = (0usize, 0usize);
    let target_queue_at = tasks
        .get(index)
        .map(|task| task.queued_at_ms)
        .unwrap_or_else(now_ms);
    for (position, task) in tasks.iter().enumerate() {
        if position == index || task.agent_id != agent_id || is_terminal(&task.status) {
            continue;
        }
        if task.status == "running" {
            running += 1;
        } else if task.status == "queued"
            && (task.queued_at_ms < target_queue_at
                || (task.queued_at_ms == target_queue_at && position < index))
        {
            earlier_queued += 1;
        }
    }
    earlier_queued + (running + 1).saturating_sub(limit.max(1))
}

/// 该 Agent 的并发上限；未知 Agent 按 1 处理。
fn concurrency_limit(config: &CollaborationConfig, agent_id: &str) -> usize {
    config
        .agents
        .iter()
        .find(|agent| agent.id == agent_id)
        .map_or(DEFAULT_MAX_CONCURRENT_TASKS, |agent| agent.max_concurrent_tasks)
        .max(1) as usize
}

/// 与 index 处任务同一工作目录、正在运行的其他任务数（任意 Agent）。
fn running_in_same_cwd(tasks: &[TaskRecord], index: usize) -> usize {
    let cwd = &tasks[index].cwd;
    tasks
        .iter()
        .enumerate()
        .filter(|(position, task)| {
            *position != index
                && task.cwd == *cwd
                && !is_terminal(&task.status)
                && task.status == "running"
        })
        .count()
}

/// 并发任务共用工作目录时的提示：不阻止执行，只提醒调用方分目录。
pub fn same_cwd_hint(count: usize) -> String {
    format!(
        "提示：同一工作目录还有 {count} 个任务可能同时运行，可能互相修改相同文件；并发任务建议使用不同的工作目录（例如各自的 git worktree）"
    )
}

fn agent_enabled(config: &CollaborationConfig, agent_id: &str) -> bool {
    config.enabled
        && config
            .agents
            .iter()
            .any(|agent| agent.enabled && agent.id == agent_id)
}

/// 排队任务的进度文字与 ahead 一致、且租约还新，不需要写库。
fn queue_wait_is_current(task: &TaskRecord, ahead: usize, timestamp: u64) -> bool {
    task.progress == queue_progress(ahead)
        && timestamp.saturating_sub(task.updated_at_ms) < QUEUE_HEARTBEAT_MS
}

fn parse_state(payload: Option<&str>) -> anyhow::Result<State> {
    let mut state: State = match payload {
        Some(payload) => serde_json::from_str(payload).context("协作记录损坏，未覆盖现有数据")?,
        None => State::default(),
    };
    for task in &mut state.tasks {
        if task.queued_at_ms == 0 && task.status == "queued" {
            task.queued_at_ms = task.created_at_ms;
        }
    }
    // 旧记录补入默认关闭项，保留用户原有的顺序、目标、模型和任务。
    for builtin in CollaborationConfig::default().agents {
        if !state.config.agents.iter().any(|agent| agent.id == builtin.id) {
            state.config.agents.push(builtin);
        }
    }
    Ok(state)
}

fn queue_progress(ahead: usize) -> String {
    if ahead == 0 {
        "等待启动 CLI".to_string()
    } else {
        format!("排队中：同一 Agent 前面还有 {ahead} 个任务，轮到后自动启动")
    }
}

fn find_task<'a>(state: &'a mut State, id: &str) -> anyhow::Result<&'a mut TaskRecord> {
    state
        .tasks
        .iter_mut()
        .find(|task| task.id == id)
        .context("找不到协作任务")
}

fn normalize_config(config: CollaborationConfig) -> anyhow::Result<CollaborationConfig> {
    let mut normalized = CollaborationConfig::default();
    normalized.enabled = config.enabled;
    normalized.default_agent_id = config.default_agent_id.trim().to_string();
    if !supported_agent(&normalized.default_agent_id) {
        bail!("默认子 Agent 必须是支持的协作执行器");
    }
    if !(1..=MAX_RUNTIME_MINUTES_LIMIT).contains(&config.max_runtime_minutes) {
        bail!("子 Agent 运行上限必须在 1 到 {MAX_RUNTIME_MINUTES_LIMIT} 分钟之间");
    }
    normalized.max_runtime_minutes = config.max_runtime_minutes;
    let mut seen = std::collections::HashSet::new();
    for mut agent in config.agents {
        if !seen.insert(agent.id.clone()) {
            bail!("agent 配置不能重复");
        }
        let target = normalized
            .agents
            .iter_mut()
            .find(|value| value.id == agent.id)
            .context("不支持的 agent 配置")?;
        agent.name = agent.name.trim().to_string();
        agent.executable = agent.executable.trim().to_string();
        agent.model = agent.model.trim().to_string();
        if agent.id != "deepseek" && agent.reuse_saved_auth {
            bail!("仅 DeepSeek Harness 支持复用 DSH 已保存的认证");
        }
        if agent.name.len() > 160 || agent.name.chars().any(|value| value.is_control()) {
            bail!("agent 名称格式无效");
        }
        if agent.executable.len() > 4096 || agent.executable.chars().any(|value| value.is_control())
        {
            bail!("CLI 路径格式无效");
        }
        if !agent.executable.is_empty() && !Path::new(&agent.executable).is_absolute() {
            bail!("CLI 只能填写绝对可执行文件路径；留空自动探测，不能包含参数或 shell 表达式");
        }
        if agent.model.len() > 256
            || agent.model.starts_with('-')
            || agent.model.chars().any(char::is_control)
        {
            bail!("模型名称格式无效，不能超过 256 字节或包含控制字符");
        }
        if agent.id == "deepseek" {
            parse_deepseek_model(&agent.model)?;
        }
        if !(1..=MAX_CONCURRENT_TASKS_LIMIT).contains(&agent.max_concurrent_tasks) {
            bail!("同一 Agent 同时执行的任务数必须在 1 到 {MAX_CONCURRENT_TASKS_LIMIT} 之间");
        }
        if agent.name.is_empty() {
            agent.name.clone_from(&target.name);
        }
        *target = agent;
    }
    for (role, id) in &config.role_agents {
        if !matches!(role.as_str(), "coordinator" | "worker" | "reviewer") {
            bail!("执行器角色仅支持 coordinator、worker、reviewer");
        }
        if !normalized.agents.iter().any(|agent| agent.enabled && agent.id == *id) {
            bail!("{role} 只能选择已启用的执行器，请先调整角色映射");
        }
    }
    normalized.role_agents = config.role_agents;
    Ok(normalized)
}

fn infer_role(prompt: &str) -> AgentRole {
    let prompt = prompt.to_lowercase();
    if [
        "review",
        "审查",
        "审核",
        "安全检查",
        "漏洞",
        "风险评估",
    ]
    .iter()
    .any(|word| prompt.contains(word))
    {
        AgentRole::Reviewer
    } else if [
        "planning",
        "complex",
        "design",
        "architecture",
        "architect",
        "decompose",
        "coordinate",
        "synthesize",
        "plan ",
        "high-level plan",
        "复杂",
        "规划",
        "架构",
        "设计",
        "整体设计",
        "技术方案",
        "方案设计",
        "架构设计",
        "拆解",
        "任务分解",
        "协调",
        "综合分析",
    ]
    .iter()
    .any(|word| prompt.contains(word))
    {
        AgentRole::Coordinator
    } else {
        AgentRole::Worker
    }
}

fn resolve_task_model_group(
    agent: &AgentConfig,
    role: AgentRole,
    override_group: Option<&str>,
) -> anyhow::Result<Option<String>> {
    if agent.id != "codex" {
        if override_group.is_some() {
            bail!("模型组路由只允许显式启用 Codex++ Gateway 的 Codex CLI");
        }
        return Ok(None);
    }
    let gateway_store = GatewayStore::default();
    let gateway_json = match std::fs::read_to_string(&gateway_store.path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && override_group.is_none() => {
            return Ok(None);
        }
        Err(error) => return Err(error).context("无法读取 Codex++ Gateway 模型组配置"),
    };
    let route_codex_cli_tasks = serde_json::from_str::<Value>(&gateway_json)
        .ok()
        .and_then(|value| {
            value
                .pointer("/multiAgentRouting/routeCodexCliTasks")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);
    if !route_codex_cli_tasks {
        if override_group.is_some() {
            bail!("请先在 Codex++ 中启用 Codex CLI 角色模型路由");
        }
        return Ok(None);
    }
    let gateway = gateway_store
        .load()
        .context("无法读取 Codex++ Gateway 模型组配置")?;
    let group_id = match override_group {
        Some(group_id) => group_id.trim(),
        None => gateway.multi_agent_routing.group_for(role).trim(),
    };
    if group_id.is_empty() {
        bail!("此角色尚未配置 Gateway 模型组");
    }
    gateway.codex_cli_role_model(group_id)?;
    Ok(Some(group_id.to_string()))
}

fn bounded_text(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn expire_abandoned_tasks(owners_dir: &Path, state: &mut State) {
    let timestamp = now_ms();
    let State {
        tasks,
        queue_owners,
        running_owners,
        ..
    } = state;
    // 持有者记录只对仍在排队或运行中的任务有意义。
    queue_owners.retain(|id, _| {
        tasks
            .iter()
            .any(|task| task.id == *id && task.status == "queued")
    });
    running_owners.retain(|id, _| {
        tasks
            .iter()
            .any(|task| task.id == *id && task.status == "running")
    });
    for task in tasks.iter_mut() {
        let lease = match task.status.as_str() {
            "queued" => QUEUED_LEASE_MS,
            "awaiting_approval" => APPROVAL_LEASE_MS,
            _ => WORKER_LEASE_MS,
        };
        if !is_terminal(&task.status) && timestamp.saturating_sub(task.updated_at_ms) > lease {
            if task.status == "awaiting_approval" {
                task.status = "failed".to_string();
                task.error = "待批准任务超过 7 天未处理，已过期且没有启动。".to_string();
                task.progress = "批准请求已过期".to_string();
                task.updated_at_ms = timestamp;
                continue;
            }
            if task.status == "queued" {
                // 租约过期不一定是进程没了：电脑睡眠或进程卡顿也会让续租停下。持有进程还在
                // 就继续等它下一次轮询续租，不能把它的任务判成失联（#2772）。
                if queue_owners
                    .get(&task.id)
                    .is_some_and(|owner| queue_owner::is_alive(owners_dir, owner))
                {
                    continue;
                }
                queue_owners.remove(&task.id);
                // 排队任务从未启动 CLI，结果是确定的：没有执行任何操作，可以放心重新提交。
                task.status = if task.cancel_requested {
                    "cancelled"
                } else {
                    "failed"
                }
                .to_string();
                task.error = "排队期间提交此任务的执行进程（Codex++ 或 MCP）已退出或失联，任务未启动，没有执行任何操作；可以重新提交。".to_string();
                task.progress = QUEUE_ABANDONED_PROGRESS.to_string();
                task.updated_at_ms = timestamp;
                continue;
            }
            if task.status == "running"
                && running_owners
                    .get(&task.id)
                    .is_some_and(|owner| queue_owner::is_alive(owners_dir, owner))
            {
                // 电脑睡眠会导致心跳暂停超过租约；监督进程持有锁仍存活时保留运行态，待唤醒后继续续租。
                continue;
            }
            running_owners.remove(&task.id);
            task.status = if task.cancel_requested {
                "cancelled"
            } else {
                "interrupted"
            }
            .to_string();
            task.error =
                "执行进程已失联；任务结果不确定，请先检查工作目录，不会自动重试。".to_string();
            task.progress = "执行进程已失联".to_string();
            task.updated_at_ms = timestamp;
        }
    }
}

#[cfg(test)]
mod delete_tasks_tests {
    use super::*;

    #[test]
    fn delete_tasks_removes_only_terminal_records() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("collab.json"));
        let mut cfg = store.config().unwrap();
        cfg.enabled = true;
        for agent in &mut cfg.agents {
            agent.enabled = true;
        }
        // 本用例只验证删除规则，不应依赖 CI 上是否装了 codex CLI：把可执行文件指向测试进程本身。
        if let Some(agent) = cfg.agents.iter_mut().find(|agent| agent.id == "codex") {
            agent.executable = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        }
        store.save_config(cfg).unwrap();

        let dir = temp.path().to_string_lossy().to_string();
        let finished = store
            .submit(TaskRequest {
                agent_id: "codex".into(),
                prompt: "done task".into(),
                cwd: dir.clone(),
                continue_task_id: None,
                role: None,
                model_group: None,
                requires_approval: false,
            })
            .unwrap();
        store
            .finish(&finished.id, "completed", "ok", "", "sess-1")
            .unwrap();

        let running = store
            .submit(TaskRequest {
                agent_id: "codex".into(),
                prompt: "still running".into(),
                cwd: dir,
                continue_task_id: None,
                role: None,
                model_group: None,
                requires_approval: false,
            })
            .unwrap();

        // 只选运行中任务时应拒绝删除。
        assert!(store.delete_tasks(&[running.id.clone()]).is_err());

        // 混合选择时仅删已结束任务，保留运行中任务。
        let deleted = store
            .delete_tasks(&[finished.id.clone(), running.id.clone()])
            .unwrap();
        assert_eq!(deleted, 1);
        let remaining = store.snapshot().unwrap()["tasks"].as_array().unwrap().clone();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["id"], running.id);
    }
}
