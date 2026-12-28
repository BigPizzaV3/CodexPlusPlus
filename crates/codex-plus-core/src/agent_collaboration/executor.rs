//! 将协作任务交给原生 CLI；这里只管理我们启动的进程和明确的会话身份。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

#[cfg(windows)]
use super::antigravity_windows;

use super::{AgentConfig, MAX_OUTPUT_BYTES, MAX_PROMPT_BYTES, QueueTurn, Store, TaskDirectory, TaskRecord};
use crate::gateway::store::GatewayStore;

/// 排在队首（前面只剩正在运行的那个）时检查是否轮到的间隔；本进程内任务结束时会立即唤醒，不必等满。
const QUEUE_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// 前面还有别的排队任务时的检查间隔：一时轮不到，放慢以减少对协作数据库的读取。
const QUEUE_BACKOFF_INTERVAL: Duration = Duration::from_secs(5);
/// 连续读取队列失败这么多次才放弃，避免偶发的 SQLite 忙碌让排队任务直接失败。
const MAX_QUEUE_POLL_FAILURES: u32 = 5;
const MAX_LINE_BYTES: usize = 1024 * 1024;
const MAX_STDOUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 2 * 1024 * 1024;
const MAX_ANSWER_BYTES: usize = MAX_OUTPUT_BYTES;
const STDERR_TAIL_BYTES: usize = 8192;
const MAX_PROGRESS_CHARS: usize = 1200;

struct OwnedTask {
    handle: tokio::task::JoinHandle<()>,
    store: Store,
    id: String,
    /// 已开始启动 CLI；为 false 时确定什么都没执行过。
    launched: Arc<AtomicBool>,
}

#[derive(Default)]
struct OwnedTasks {
    shutting_down: bool,
    tasks: Vec<OwnedTask>,
}

fn owned_tasks() -> &'static Mutex<OwnedTasks> {
    static OWNED: OnceLock<Mutex<OwnedTasks>> = OnceLock::new();
    OWNED.get_or_init(|| Mutex::new(OwnedTasks::default()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Provider {
    Codex,
    Claude,
    DeepSeek,
    Antigravity,
    WorkBuddy,
    Trae,
}

impl Provider {
    fn from_id(id: &str) -> anyhow::Result<Self> {
        match id {
            "codex" => Ok(Self::Codex),
            "claude" => Ok(Self::Claude),
            "deepseek" => Ok(Self::DeepSeek),
            "antigravity" => Ok(Self::Antigravity),
            "workbuddy" => Ok(Self::WorkBuddy),
            "trae" => Ok(Self::Trae),
            _ => bail!("不支持的协作 Agent：{id}"),
        }
    }

    fn delegated_client(self) -> Option<&'static str> {
        match self {
            Self::WorkBuddy => Some("WorkBuddy Code"),
            Self::Trae => Some("TRAE CLI"),
            _ => None,
        }
    }

    fn failure_text(self, value: &Value, fallback: &str) -> String {
        if self.delegated_client().is_some() {
            // 这些客户端的诊断可能含登录链接、请求头和原始请求，不能回传给调用方。
            fallback.to_owned()
        } else {
            error_text(value, fallback)
        }
    }
}

/// 可执行文件的定位结果，附带「已保存路径失效」的诊断信息。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecutableResolution {
    pub path: Option<PathBuf>,
    /// 用户保存了一个看起来是路径的值，但该文件已不存在。
    pub configured_missing: bool,
}

impl ExecutableResolution {
    /// 已保存路径失效，本次改用自动查找到的 CLI（不回写用户设置）。
    pub fn recovered(&self) -> bool {
        self.configured_missing && self.path.is_some()
    }
}

/// 只定位可执行文件，不读取登录状态，也不运行检测命令。
pub fn resolve_executable(agent: &AgentConfig) -> Option<PathBuf> {
    resolve_executable_detailed(agent).path
}

/// 同 [`resolve_executable`]，额外返回已保存路径是否失效、是否发生了回退。
pub fn resolve_executable_detailed(agent: &AgentConfig) -> ExecutableResolution {
    let local_appdata = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    resolve_executable_with(agent, local_appdata.as_deref(), |provider| {
        auto_detect_executable(provider, local_appdata.as_deref())
    })
}

/// 解析逻辑本体；托管目录根与自动查找由调用方注入，便于用临时目录测试。
fn resolve_executable_with(
    agent: &AgentConfig,
    local_appdata: Option<&Path>,
    auto_detect: impl FnOnce(Provider) -> Option<PathBuf>,
) -> ExecutableResolution {
    let Ok(provider) = Provider::from_id(&agent.id) else {
        return ExecutableResolution::default();
    };
    let configured = agent.executable.trim();
    if configured.is_empty() {
        return ExecutableResolution {
            path: auto_detect(provider),
            configured_missing: false,
        };
    }
    if let Some(path) = resolve_command(configured) {
        return ExecutableResolution {
            path: Some(path),
            configured_missing: false,
        };
    }
    let looks_like_path = Path::new(configured).is_absolute()
        || configured.contains('/')
        || configured.contains('\\');
    if !looks_like_path || Path::new(configured).exists() {
        // 裸命令名找不到、或文件存在但不可执行：保持原样报错，不替用户换 CLI。
        return ExecutableResolution::default();
    }
    // 已保存的文件不存在。桌面版更新会换掉 bin\<哈希>\ 目录（#2751），
    // 这里只在运行时改用当前安装的 CLI，不覆盖用户保存的路径。
    let path = if provider == Provider::Codex {
        local_appdata
            .filter(|local| crate::app_paths::is_desktop_managed_codex_cli_path(configured, local))
            .and_then(|local| {
                crate::app_paths::find_desktop_managed_codex_cli_from_var(Some(local))
            })
            // 原来指向的就是 codex 本体（如包管理器升级后旧版本目录被删）时，
            // 再按留空时的顺序自动查找：桌面版托管 CLI → 用户目录 → PATH。
            .or_else(|| {
                is_codex_file_name(configured)
                    .then(|| auto_detect(provider))
                    .flatten()
            })
    } else {
        None
    };
    ExecutableResolution {
        path,
        configured_missing: true,
    }
}

/// 路径最后一段是否是 codex 本体；Windows 风格的反斜杠在其他平台上也要能拆开。
fn is_codex_file_name(configured: &str) -> bool {
    configured.rsplit(['/', '\\']).next().is_some_and(|name| {
        name.eq_ignore_ascii_case("codex") || name.eq_ignore_ascii_case("codex.exe")
    })
}

/// 本机的 Antigravity 命令行工具 `agy`（订阅接入也用它）。
pub(crate) fn find_antigravity() -> Option<PathBuf> {
    let local_appdata = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    auto_detect_executable(Provider::Antigravity, local_appdata.as_deref())
}

/// 未填写路径时的自动查找顺序。
fn auto_detect_executable(provider: Provider, local_appdata: Option<&Path>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if cfg!(windows) && provider == Provider::Codex {
        // Windows 桌面版把可独立运行的 CLI 维护在 %LOCALAPPDATA%\OpenAI\Codex\bin\<哈希>\ 下。
        candidates.extend(crate::app_paths::find_desktop_managed_codex_cli_from_var(
            local_appdata,
        ));
    }
    if cfg!(windows) && provider == Provider::Antigravity {
        if let Some(local) = local_appdata {
            candidates.push(local.join("agy/bin/agy.exe"));
        }
    }
    if cfg!(target_os = "macos") {
        match provider {
            Provider::Codex => {
                for app in ["ChatGPT.app", "Codex.app"] {
                    let resources = PathBuf::from("/Applications")
                        .join(app)
                        .join("Contents/Resources");
                    candidates.push(resources.join("codex-cli/bin/codex"));
                    candidates.push(resources.join("codex-cli/CodexCLI.app/Contents/MacOS/codex"));
                    candidates.push(resources.join("codex"));
                }
            }
            Provider::DeepSeek => candidates.push(PathBuf::from(
                "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh",
            )),
            Provider::Claude | Provider::Antigravity | Provider::WorkBuddy | Provider::Trae => {}
        }
    }
    let command = match provider {
        Provider::Codex => "codex",
        Provider::Claude => "claude",
        Provider::DeepSeek => "dsh",
        Provider::Antigravity => "agy",
        Provider::WorkBuddy => "codebuddy",
        Provider::Trae => "traecli",
    };
    if let Some(home) = crate::user_dirs::BaseDirs::new() {
        candidates.push(home.home_dir().join(".local/bin").join(command));
        candidates.push(home.home_dir().join(".cargo/bin").join(command));
    }
    candidates
        .into_iter()
        .find(|path| is_executable(path))
        .or_else(|| resolve_command(command))
}

fn resolve_command(command: &str) -> Option<PathBuf> {
    if command.contains('\0') {
        return None;
    }
    let path = Path::new(command);
    if path.is_absolute() || command.contains('/') || command.contains('\\') {
        return is_executable(path)
            .then(|| std::fs::canonicalize(path).ok())
            .flatten();
    }
    let search_path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&search_path) {
        // 桌面进程不能通过空 PATH 项误启动工作目录中的同名文件。
        if !directory.is_absolute() {
            continue;
        }
        let candidate = directory.join(command);
        if is_executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let candidate = directory.join(format!("{command}.exe"));
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// submit 的调用方在持久化成功后调用；claim 避免多个入口重复执行同一任务。
pub fn spawn_task(store: Store, id: String) {
    // 登记和关闭入口共用一个锁，防止 shutdown 取走列表后又启动漏管的 CLI。
    let mut owned = owned_tasks()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if owned.shutting_down {
        drop(owned);
        refuse_during_shutdown(&store, &id);
        return;
    }
    owned.tasks.retain(|task| !task.handle.is_finished());
    let retained_store = store.clone();
    let retained_id = id.clone();
    let launched = Arc::new(AtomicBool::new(false));
    let retained_launched = launched.clone();
    let handle = tokio::spawn(async move {
        // 只让本监督任务及其在途数据库操作持有存活标记。宿主和历史 JoinHandle 不占用它。
        let store = Store::new(store.path().to_path_buf());
        if !wait_for_turn(&store, &id).await {
            return;
        }
        launched.store(true, Ordering::SeqCst);
        let outcome = match run_task(&store, &id).await {
            Ok(outcome) => outcome,
            Err(error) => Outcome {
                status: "failed",
                answer: String::new(),
                error: safe_text(&error.to_string(), 1600),
                session_id: String::new(),
            },
        };
        persist_outcome(&store, &id, outcome).await;
        drop(store);
        // 本进程排在后面的任务立即重新检查，不必等到下一次轮询。
        queue_wakeup().notify_waiters();
    });
    owned.tasks.push(OwnedTask {
        handle,
        store: retained_store,
        id: retained_id,
        launched: retained_launched,
    });
}

/// 终态写入可以重试，已经运行过的 CLI 不能重试。保留原答复和会话直到提交或报告失败。
async fn persist_outcome(store: &Store, id: &str, outcome: Outcome) {
    let outcome = Arc::new(outcome);
    for delay_ms in [0, 100, 300, 900, 2700, 5000] {
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        let task_id = id.to_owned();
        let result = outcome.clone();
        let saved = on_store(store, move |store| {
            store.finish(&task_id, result.status, &result.answer, &result.error, &result.session_id)
        }).await;
        if saved.is_ok() {
            return;
        }
    }
    let task_id = id.to_owned();
    let fallback = on_store(store, move |store| {
        store.finish(
            &task_id, "interrupted", "",
            "CLI 已退出，但多次保存结果失败。请检查工作区中已经完成的操作，任务不会自动重跑。",
            "",
        )
    }).await;
    // 若连失败记录也写不进，监督者退出时仍会释放锁，队列可按租约恢复。
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "agent_collaboration.finish_failed",
        json!({"taskId": id, "status": outcome.status, "interruptedSaved": fallback.is_ok()}),
    );
}

/// 进程正在退出时提交的任务从未启动：与排队中被放弃的任务一样标记为未启动、可重新提交，
/// 而不是「结果不确定」的中断。
fn refuse_during_shutdown(store: &Store, id: &str) {
    let _ = store.abandon_queued(
        id,
        "协作执行进程正在退出，任务未启动，没有执行任何操作；可以重新提交",
    );
}

fn queue_wakeup() -> &'static tokio::sync::Notify {
    static WAKEUP: OnceLock<tokio::sync::Notify> = OnceLock::new();
    WAKEUP.get_or_init(tokio::sync::Notify::new)
}

/// 同一 Agent 的任务按提交顺序排队：轮询直到轮到本任务并认领执行权（#2772）。
/// 返回 false 表示任务已取消、已结束或协作已关闭，不再启动。轮询同时为排队任务续租，
/// 本进程退出或失联后租约过期，任务会被标记为未启动的失败，不会卡在 queued。
///
/// 只有排在队首的任务每秒检查，其余退避；平时只做只读查询，轮到、该续租或进度有变时才开写事务。
async fn wait_for_turn(store: &Store, id: &str) -> bool {
    let mut failures = 0;
    // 第一次直接走写事务：登记本进程为该任务的持有者。
    let mut peek = false;
    loop {
        // 先登记唤醒再检查，避免检查后、等待前恰好有任务结束而错过通知。
        let wakeup = queue_wakeup().notified();
        let interval = match check_turn(store, id, peek).await {
            Ok(QueueTurn::Start) => return true,
            Ok(QueueTurn::Stop) => return false,
            Ok(QueueTurn::Wait { ahead }) => {
                failures = 0;
                peek = true;
                if ahead <= 1 {
                    QUEUE_POLL_INTERVAL
                } else {
                    QUEUE_BACKOFF_INTERVAL
                }
            }
            Err(_) => {
                failures += 1;
                if failures >= MAX_QUEUE_POLL_FAILURES {
                    let abandon_id = id.to_owned();
                    let _ = on_store(store, move |store| {
                        store.abandon_queued(
                            &abandon_id,
                            "无法读取协作任务队列，任务未启动，没有执行任何操作；可以重新提交",
                        )
                    })
                    .await;
                    return false;
                }
                QUEUE_POLL_INTERVAL
            }
        };
        // 其他进程拥有的任务结束时不会通知这里，靠定时轮询兜底。
        let _ = tokio::time::timeout(interval, wakeup).await;
    }
}

/// 检查一次是否轮到：`peek` 时先只读查看，仍要等且不用续租就不开写事务。
async fn check_turn(store: &Store, id: &str, peek: bool) -> anyhow::Result<QueueTurn> {
    let id = id.to_owned();
    on_store(store, move |store| {
        if peek && let Some(ahead) = store.peek_queue(&id)? {
            return Ok(QueueTurn::Wait { ahead });
        }
        store.poll_queue_inner(&id, true)
    })
    .await
}

/// 协作数据库是同步 SQLite（忙时最多等 10 秒）：放到 blocking 线程执行，不占 tokio 工作线程。
async fn on_store<T: Send + 'static>(
    store: &Store,
    call: impl FnOnce(&Store) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || call(&store))
        .await
        .context("协作数据库操作意外中止")?
}

/// 只中止当前进程登记的任务；其他 manager/MCP 进程拥有的任务不受影响。
pub async fn shutdown_owned_tasks() {
    let tasks = {
        let mut owned = owned_tasks()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        owned.shutting_down = true;
        std::mem::take(&mut owned.tasks)
    };
    stop_owned_tasks(tasks).await;
}

async fn stop_owned_tasks(tasks: Vec<OwnedTask>) {
    for task in &tasks {
        task.handle.abort();
    }
    for task in tasks {
        // await 完成意味着 run_task 的 future 已析构，独立进程组 guard 已发送终止信号。
        let _ = task.handle.await;
        // 还没启动 CLI 的任务（排队中，或中止时恰好刚认领）什么都没执行，单独说明，提示可以重新提交。
        // 检查队列放在 blocking 线程里，中止时可能已认领却来不及启动，所以按 launched 判断。
        if matches!(
            task.store.abandon_before_launch(
                &task.id,
                "协作执行进程已退出，排队中的任务未启动，没有执行任何操作；可以重新提交",
                !task.launched.load(Ordering::SeqCst),
            ),
            Ok(true)
        ) {
            continue;
        }
        let _ = task.store.finish(
            &task.id,
            "interrupted",
            "",
            "协作执行进程已退出，CLI 已终止；请检查工作区中可能已发生的操作",
            "",
        );
    }
}

struct Outcome {
    status: &'static str,
    answer: String,
    error: String,
    session_id: String,
}

// 按次问答不接收 cwd。不在项目或协作状态库旁运行，也不允许把此次会话用于续聊。
struct QuestionDir(PathBuf);

impl QuestionDir {
    fn new() -> anyhow::Result<Self> {
        let path = std::env::temp_dir().join(format!("codex-plus-question-{}", uuid::Uuid::new_v4()));
        crate::paths::create_private_dir(&path)
            .context("无法创建单次问答临时目录")?;
        Ok(Self(path))
    }
}

impl Drop for QuestionDir {
    fn drop(&mut self) {
        // 只回收本次创建且仍为空的目录，不递归清理 CLI 可能写入的内容。
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn configure_question(command: &mut Command, provider: Provider, model: &str) {
    // 不把父终端的工作区或临时 API 覆盖交给 CLI。实际可用模型和扣费由 CLI 登录决定。
    for name in [
        "PWD", "OLDPWD", "INIT_CWD", "VSCODE_CWD", "GIT_DIR", "GIT_WORK_TREE",
        // CodeBuddy 的平台令牌比 API Key 优先，不能由父进程替换用户批准的本机登录。
        "CODEBUDDY_AUTH_TOKEN", "CODEBUDDY_API_KEY", "CODEBUDDY_BASE_URL",
        "TRAE_API_KEY", "TRAE_BASE_URL",
        "TRAECLI_API_KEY", "TRAECLI_BASE_URL",
    ] {
        command.env_remove(name);
    }
    remove_parent_credentials(command, provider);
    let mut args = cli_args(provider, "", model);
    match provider {
        Provider::WorkBuddy => args.extend(["--max-turns".into(), "1".into()]),
        // stdin 的 "-" 必须留在最后。
        Provider::Trae => args.insert(args.len() - 1, "--ephemeral".into()),
        _ => unreachable!("问答只支持已校验的两个 CLI"),
    }
    command.args(args);
}

impl TaskDirectory {
    fn bind(&self, command: &mut Command) -> anyhow::Result<()> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let directory = self.file.try_clone()?;
            // 只对已核验的描述符执行 fchdir，避免检查后到 exec 前再次按名称解析目录。
            unsafe {
                command.pre_exec(move || {
                    if libc::fchdir(directory.as_raw_fd()) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        #[cfg(not(unix))]
        {
            let cwd = self.path.to_str().context("工作目录必须是有效 UTF-8 路径")?;
            Self::verified(cwd, Some(self.identity()?))?;
            command.current_dir(&self.path);
        }
        Ok(())
    }
}

async fn run_task(store: &Store, id: &str) -> anyhow::Result<Outcome> {
    let (task, cwd_identity) = store.task_with_directory(id)?;
    if store.worker_should_stop(id)? {
        return Ok(stopped_outcome(
            &task.session_id,
            "任务已取消或协作功能已关闭",
        ));
    }
    let config = store.config()?;
    let agent = config
        .agents
        .iter()
        .find(|agent| agent.id == task.agent_id && agent.enabled)
        .context("协作 Agent 已停用或不存在")?;
    let provider = Provider::from_id(&agent.id)?;
    let resolution = resolve_executable_detailed(agent);
    let Some(executable) = resolution.path else {
        if resolution.configured_missing {
            bail!(
                "协作设置中保存的 CLI 路径已不存在：{}\n桌面版更新后版本目录可能已变化，\
                 请清空路径保存（留空自动查找）或重新填写。",
                agent.executable.trim()
            );
        }
        bail!("未找到原生 CLI，请在协作设置中填写可执行文件路径");
    };
    if task.prompt.trim().is_empty() || task.prompt.len() > MAX_PROMPT_BYTES {
        bail!("协作提示词为空或超过 64 KiB 限制");
    }
    let question_dir = if let Some(model) = &task.cli_model {
        super::validate_cli_model(&task.agent_id, model)?;
        if !task.requires_approval || !task.cwd.is_empty() || !task.session_id.is_empty()
            || task.parent_task_id.is_some() || task.model_group.is_some()
        {
            bail!("单次模型问答不能使用工作区、续聊或路由组");
        }
        Some(QuestionDir::new()?)
    } else {
        None
    };
    let cwd = match &question_dir {
        Some(directory) => TaskDirectory::open(&directory.0)?,
        None => TaskDirectory::verified(&task.cwd, cwd_identity)?,
    };
    if !task.session_id.is_empty() {
        validate_session_id(&task.session_id)?;
    }

    if provider == Provider::Antigravity {
        check_antigravity_protocol(&executable, &cwd).await?;
        if store.worker_should_stop(id)? {
            return Ok(stopped_outcome(
                &task.session_id,
                "任务在 CLI 协议检查期间已取消",
            ));
        }
    }
    let overlay = if provider == Provider::DeepSeek {
        super::dsh::prepare_overlay(store, &task, agent)?
    } else {
        None
    };
    let model = if provider == Provider::Codex {
        if let Some(group_id) = task.model_group.as_deref() {
            let gateway = GatewayStore::default()
                .load()
                .context("无法读取 Codex++ Gateway 配置，未启动 Codex CLI")?;
            gateway
                .codex_cli_role_model(group_id)
                .context("任务快照中的 Gateway 模型组不可用，未启动 Codex CLI")?
        } else {
            agent.model.clone()
        }
    } else {
        agent.model.clone()
    };
    let mut command = Command::new(executable);
    if let Some(cli_model) = &task.cli_model {
        configure_question(&mut command, provider, cli_model);
    } else {
        configure_cli(
            &mut command,
            provider,
            &task.session_id,
            &model,
            overlay.as_deref(),
        );
    }
    cwd.bind(&mut command)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
    #[cfg(unix)]
    command.process_group(0);

    let child = command
        .spawn()
        .context("无法启动原生 CLI，请检查路径和执行权限")?;
    drop(command);
    drop(cwd);
    let runtime_limit = Duration::from_secs(u64::from(config.max_runtime_minutes) * 60);
    supervise(store, &task, provider, child, runtime_limit).await
}

// 文件存在只表示可定位；发送任务前用有超时的帮助探测确认所需协议。
async fn check_antigravity_protocol(executable: &Path, cwd: &TaskDirectory) -> anyhow::Result<()> {
    let mut command = Command::new(executable);
    cwd.bind(&mut command)?;
    command
        .arg("--help")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
    let output = tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .context("Antigravity CLI 协议检查超时，未发送任务")??;
    let help = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() || !antigravity_help_compatible(&help) {
        bail!(
            "找到可执行文件，但不支持 Antigravity stream-json 协议；请填写官方 agy CLI 路径，不是 IDE 启动器。任务未发送"
        );
    }
    Ok(())
}

fn antigravity_help_compatible(help: &str) -> bool {
    [
        "--input-format",
        "--output-format",
        "stream-json",
        "--conversation",
    ]
    .iter()
    .all(|flag| help.contains(flag))
}

fn remove_parent_credentials(command: &mut Command, provider: Provider) {
    if provider.delegated_client().is_some() {
        // 用目标 CLI 自己的登录和模型，不把父 Agent 的中转凭据注入另一家客户端。
        for name in [
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "OPENAI_API_BASE",
            "CODEX_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_BASE_URL",
        ] {
            command.env_remove(name);
        }
    }
}

fn configure_cli(
    command: &mut Command,
    provider: Provider,
    session_id: &str,
    model: &str,
    overlay: Option<&Path>,
) {
    remove_parent_credentials(command, provider);
    let args = cli_args(provider, session_id, model);
    if let Some(overlay) = overlay.filter(|_| provider == Provider::DeepSeek) {
        // --patch 是 launcher 参数，必须位于 headless 的 --json 之前。
        command
            .args(&args[..2])
            .arg("--patch")
            .arg(overlay)
            .args(&args[2..]);
    } else {
        command.args(args);
    }
}

fn cli_args(provider: Provider, session_id: &str, model: &str) -> Vec<String> {
    let values: Vec<&str> = match provider {
        Provider::Codex if session_id.is_empty() => vec![
            "exec",
            "--json",
            "--color",
            "never",
            "--skip-git-repo-check",
            "-c",
            "approval_policy=\"never\"",
            "-",
        ],
        Provider::Codex => vec![
            "exec",
            "resume",
            "--json",
            "--skip-git-repo-check",
            "-c",
            "approval_policy=\"never\"",
            session_id,
            "-",
        ],
        Provider::Claude => {
            let mut args = vec![
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--permission-mode",
                "dontAsk",
            ];
            if !session_id.is_empty() {
                args.extend(["--resume", session_id]);
            }
            args
        }
        Provider::WorkBuddy => {
            // 仅做问答。禁用内置工具，不加载父项目的 MCP 服务器。
            let mut args = vec![
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--permission-mode",
                "plan",
                "--strict-mcp-config",
                "--tools",
                "",
            ];
            if !session_id.is_empty() {
                args.extend(["--resume", session_id]);
            }
            args
        }
        Provider::Trae => {
            let mut args = vec![
                "--sandbox",
                "read-only",
                "exec",
                "--json",
                "--skip-git-repo-check",
            ];
            if !session_id.is_empty() {
                args.extend(["resume", session_id]);
            }
            args.push("-");
            args
        }
        Provider::DeepSeek => {
            let mut args = vec!["--profile", "headless", "--json"];
            if !session_id.is_empty() {
                args.extend(["--session-id", session_id]);
            }
            args.push("-");
            args
        }
        Provider::Antigravity => {
            let mut args = vec![
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ];
            if !session_id.is_empty() {
                args.extend(["--conversation", session_id]);
            }
            args
        }
    };
    let mut args: Vec<String> = values.into_iter().map(str::to_owned).collect();
    if !model.is_empty() && provider != Provider::DeepSeek {
        if provider == Provider::Antigravity {
            args.extend(["--model".to_string(), model.to_string()]);
        } else {
            let position = match provider {
                Provider::Trae => 0,
                Provider::Codex if !session_id.is_empty() => 2,
                _ => 1,
            };
            args.splice(
                position..position,
                ["--model".to_string(), model.to_string()],
            );
        }
    }
    args
}

fn cli_input(provider: Provider, prompt: &str) -> anyhow::Result<Vec<u8>> {
    if provider != Provider::Antigravity {
        return Ok(prompt.as_bytes().to_vec());
    }
    let mut input = serde_json::to_vec(&json!({
        "event": "user",
        "message": {"content": prompt},
    }))?;
    input.push(b'\n');
    Ok(input)
}

fn validate_session_id(value: &str) -> anyhow::Result<()> {
    if value.is_empty()
        || value.len() > 200
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        || value.starts_with('-')
    {
        bail!("CLI 返回了无效的会话身份，不能安全续聊");
    }
    Ok(())
}

async fn supervise(
    store: &Store,
    task: &TaskRecord,
    provider: Provider,
    mut child: Child,
    runtime_limit: Duration,
) -> anyhow::Result<Outcome> {
    let mut process_group = ProcessGroup::new(&child);
    // Windows 上为所有协作 CLI 绑定 Job Object，确保终止时清理完整子进程树；
    // 若宿主已处于不可嵌套的 Job 中导致绑定失败，则优雅降级回普通进程终止。
    #[cfg(windows)]
    if let Ok(job) = antigravity_windows::OwnedJob::attach(&child) {
        process_group.antigravity_job = Some(job);
    }
    let mut stdout = child.stdout.take().context("无法读取 CLI stdout")?;
    let mut stderr = child.stderr.take().context("无法读取 CLI stderr")?;
    let mut stdin = child.stdin.take().context("无法写入 CLI stdin")?;
    let prompt = cli_input(provider, &task.prompt)?;
    let mut writer = tokio::spawn(async move {
        stdin.write_all(&prompt).await?;
        stdin.shutdown().await
    });
    let mut writer_done = false;
    let mut writer_failed = false;
    let mut state = ProtocolState::new(provider, task.session_id.clone());
    let mut pending = Vec::new();
    let mut discarding_long_line = false;
    let protocol_error: String;
    let mut stdout_buf = [0_u8; 8192];
    let mut stderr_buf = [0_u8; 4096];
    let mut stderr_tail = VecDeque::new();
    let mut stdout_size = 0_usize;
    let mut stderr_size = 0_usize;
    let mut stdout_closed = false;
    let mut stderr_closed = false;
    let mut exit_status = None;
    let mut early_exit_deadline: Option<tokio::time::Instant> = None;
    let deadline = tokio::time::Instant::now() + runtime_limit;
    let mut tick = tokio::time::interval(Duration::from_millis(300));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_touch = Instant::now();
    let mut last_progress = Instant::now() - Duration::from_secs(1);
    let mut published_progress = String::new();
    let mut control_read_failures: u32 = 0;

    let timeout_message = format!(
        "任务超过 {} 分钟上限，已终止 CLI；可在协作设置中调整运行上限，并检查工作区中可能已完成的操作",
        (runtime_limit.as_secs() / 60).max(1)
    );
    let stop_reason: Option<(&str, &'static str)> = loop {
        if exit_status.is_some() && stdout_closed && stderr_closed {
            break None;
        }
        tokio::select! {
            // 退出通知独立于 300 ms 的控制轮询。先退出时仍要读完两个管道。
            status = child.wait(), if exit_status.is_none() => {
                match status {
                    Ok(status) => exit_status = Some(status),
                    Err(_) => break Some(("无法取得 CLI 退出状态", "failed")),
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                break Some((timeout_message.as_str(), "interrupted"));
            }
            _ = async {
                if let Some(limit) = early_exit_deadline {
                    tokio::time::sleep_until(limit).await;
                }
            }, if early_exit_deadline.is_some() => {
                if exit_status.is_none() {
                    if let Ok(status) = child.try_wait() {
                        exit_status = status;
                    }
                }
                let reason = if writer_failed && !stdout_closed {
                    "无法将提示词交给 CLI；请检查原生 CLI 是否能够正常启动"
                } else {
                    "CLI 输出提前结束，未收到明确完成结果"
                };
                break Some((reason, "failed"));
            }
            _ = tick.tick() => {
                let should_stop = {
                    let store = store.clone();
                    let task_id = task.id.clone();
                    tokio::task::spawn_blocking(move || store.worker_should_stop(&task_id)).await
                };
                match should_stop {
                    Ok(Ok(true)) => break Some(("任务已取消、Agent 已停用或协作功能已关闭；CLI 已终止", "interrupted")),
                    Ok(Ok(false)) => {
                        control_read_failures = 0;
                    }
                    Ok(Err(_)) | Err(_) => {
                        // 容忍最多 3 次连续瞬时 SQLite 读取失败，避免偶发 BUSY 误杀正在运行的 CLI。
                        control_read_failures += 1;
                        if control_read_failures > 3 {
                            break Some(("无法读取协作任务控制状态，已停止 CLI", "failed"));
                        }
                    }
                }
                if last_touch.elapsed() >= Duration::from_secs(10) {
                    let touch_result = {
                        let store = store.clone();
                        let task_id = task.id.clone();
                        tokio::task::spawn_blocking(move || store.touch(&task_id)).await
                    };
                    if !matches!(touch_result, Ok(Ok(()))) {
                        break Some(("无法保存任务心跳，已停止 CLI", "failed"));
                    }
                    last_touch = Instant::now();
                }
                if !state.progress.is_empty()
                    && state.progress != published_progress
                    && last_progress.elapsed() >= Duration::from_millis(500)
                {
                    let progress_result = {
                        let store = store.clone();
                        let task_id = task.id.clone();
                        let progress = state.progress.clone();
                        tokio::task::spawn_blocking(move || store.update_progress(&task_id, &progress)).await
                    };
                    if !matches!(progress_result, Ok(Ok(()))) {
                        break Some(("无法保存任务进度，已停止 CLI", "failed"));
                    }
                    published_progress.clone_from(&state.progress);
                    last_progress = Instant::now();
                }
            }
            result = &mut writer, if !writer_done => {
                writer_done = true;
                if !matches!(result, Ok(Ok(()))) {
                    // 子进程提前失败退出时写 stdin 常会触发 BrokenPipe：保留宽限时间把 stderr 与真实退出码读完整（#3456）。
                    writer_failed = true;
                    early_exit_deadline.get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_secs(2));
                }
            }
            result = stdout.read(&mut stdout_buf), if !stdout_closed => {
                let count = match result {
                    Ok(count) => count,
                    Err(_) => break Some(("读取 CLI 输出失败", "failed")),
                };
                if count == 0 {
                    stdout_closed = true;
                    if !pending.is_empty() {
                        if let Err(error) = state.parse_line(&pending) {
                            protocol_error = protocol_failure(&error, pending.len());
                            break Some((protocol_error.as_str(), "failed"));
                        }
                        pending.clear();
                    }
                } else {
                    let mut invalid = None;
                    for byte in &stdout_buf[..count] {
                        if discarding_long_line {
                            // 正在跳过一条超长的工具事件（#3958）：不缓存、不计入总量，到换行为止。
                            discarding_long_line = *byte != b'\n';
                            continue;
                        }
                        stdout_size += 1;
                        if *byte == b'\n' {
                            if let Err(error) = state.parse_line(&pending) {
                                invalid = Some(protocol_failure(&error, pending.len()));
                                break;
                            }
                            pending.clear();
                            continue;
                        }
                        pending.push(*byte);
                        if pending.len() > MAX_LINE_BYTES {
                            if !is_oversized_tool_event(provider, &pending) {
                                invalid = Some(
                                    "CLI 单行输出超过 1 MiB 限制，且不是可以跳过的工具事件，已停止任务"
                                        .to_owned(),
                                );
                                break;
                            }
                            // 工具输出的内容本来就不使用：丢掉这一条，任务继续。
                            stdout_size -= pending.len();
                            pending.clear();
                            discarding_long_line = true;
                            state.progress = "已跳过一条超过 1 MiB 的工具输出，任务继续…".to_owned();
                        }
                    }
                    if let Some(reason) = invalid {
                        protocol_error = reason;
                        break Some((protocol_error.as_str(), "failed"));
                    }
                    if stdout_size > MAX_STDOUT_BYTES {
                        break Some(("CLI 输出超过 16 MiB 限制，已停止任务", "failed"));
                    }
                }
            }
            result = stderr.read(&mut stderr_buf), if !stderr_closed => {
                let count = match result {
                    Ok(count) => count,
                    Err(_) => break Some(("读取 CLI 诊断输出失败", "failed")),
                };
                if count == 0 {
                    stderr_closed = true;
                } else {
                    stderr_size += count;
                    if stderr_size > MAX_STDERR_BYTES {
                        break Some(("CLI 诊断输出超过 2 MiB 限制，已停止任务", "failed"));
                    }
                    if provider.delegated_client().is_none() {
                        stderr_tail.extend(&stderr_buf[..count]);
                        while stderr_tail.len() > STDERR_TAIL_BYTES {
                            stderr_tail.pop_front();
                        }
                    }
                }
            }
        }
        if stdout_closed && !state.succeeded && state.failure.is_none() {
            // stdout 关闭后给 stderr 和退出通知留出宽限时间，避免遮蔽原始诊断（#3456）。
            if !(exit_status.is_some() && stderr_closed) {
                early_exit_deadline.get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_secs(2));
            }
        }
        if stdout_closed && state.failure.is_some() && exit_status.is_none() {
            // 已无协议输出却仍等待其他交互时，不让 GUI 中的任务一直挂起。
            break Some(("CLI 已报告失败，已停止剩余进程", "failed"));
        }
    };

    writer.abort();
    if !writer_done {
        let _ = writer.await;
    }
    if let Some((reason, status)) = stop_reason {
        process_group.terminate(&mut child).await.context("终止协作 CLI 失败")?;
        let error = state.failure.unwrap_or_else(|| {
            if status == "failed" {
                format_cli_failure_error(
                    exit_status,
                    stderr_tail.make_contiguous(),
                    writer_failed,
                    Some(reason),
                )
            } else {
                reason.to_owned()
            }
        });
        return Ok(Outcome {
            status,
            answer: String::new(),
            error,
            session_id: state.session_id,
        });
    }
    // try_wait 已经回收正常退出的进程；错误路径也统一 kill + wait。
    let success_exit = exit_status.is_some_and(|status| status.success());
    if success_exit
        && state.succeeded
        && state.failure.is_none()
        && !state.answer.trim().is_empty()
        && !state.session_id.is_empty()
        // 续聊也要核对本次进程实际返回的身份，不能只看请求里带的上次 ID。
        && (provider.delegated_client().is_none() || state.session_confirmed)
    {
        process_group.disarm();
        if !state.progress.is_empty() {
            let _ = store.update_progress(&task.id, &state.progress);
        }
        return Ok(Outcome {
            status: "completed",
            answer: state.answer,
            error: String::new(),
            session_id: state.session_id,
        });
    }
    let error = state.failure.unwrap_or_else(|| {
        format_cli_failure_error(
            exit_status,
            stderr_tail.make_contiguous(),
            writer_failed,
            None,
        )
    });
    Ok(Outcome {
        status: "failed",
        answer: String::new(),
        error,
        session_id: state.session_id,
    })
}

/// 整理 CLI stderr 尾部诊断为可读单行摘要，供失败回传时透出原始报错（#3456）。
fn format_stderr_excerpt(raw: &[u8]) -> Option<String> {
    const MAX_CHARS: usize = 400;
    let text = String::from_utf8_lossy(raw);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let joined = lines.join(" | ");
    if joined.chars().count() <= MAX_CHARS {
        return Some(joined);
    }
    let truncated: String = joined.chars().take(MAX_CHARS).collect();
    Some(format!("{truncated}…"))
}

/// 生成 CLI 失败提示：始终优先透出真实退出码和原始 stderr，不再被泛化提示遮蔽（#3456）。
fn format_cli_failure_error(
    exit_status: Option<std::process::ExitStatus>,
    stderr_bytes: &[u8],
    writer_failed: bool,
    fallback_reason: Option<&str>,
) -> String {
    let excerpt = format_stderr_excerpt(stderr_bytes);
    let diagnostic = excerpt
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let exit_label = exit_status.map(|status| status.to_string());
    let success_exit = exit_status.is_some_and(|status| status.success());

    if diagnostic.contains("auth")
        || diagnostic.contains("login")
        || diagnostic.contains("api key")
        || diagnostic.contains("sign in")
    {
        let status_part = exit_label
            .as_deref()
            .map(|label| format!("（{label}）"))
            .unwrap_or_default();
        let detail = excerpt.unwrap_or_default();
        return format!(
            "CLI 未成功完成{status_part}：{detail}。请检查原生登录与模型路由；DeepSeek 账户登录可在子 Agent 设置中启用复用 DSH 已保存认证并指定 deepseek-account 模型路由。"
        );
    }
    if !success_exit && exit_label.is_some() {
        let status_part = exit_label.unwrap();
        return match excerpt {
            Some(detail) => format!(
                "CLI 异常退出（{status_part}）：{detail}；已执行的工作区操作可能仍然保留"
            ),
            None => format!(
                "CLI 异常退出（{status_part}），请检查原生登录、模型配置和权限；已执行的工作区操作可能仍然保留"
            ),
        };
    }
    if let Some(detail) = excerpt {
        let prefix = fallback_reason.unwrap_or("CLI 未返回明确成功事件和最终答案");
        return format!("{prefix}：{detail}");
    }
    if let Some(reason) = fallback_reason {
        return reason.to_owned();
    }
    if writer_failed {
        return "无法将提示词交给 CLI；请检查原生 CLI 是否能够正常启动".to_owned();
    }
    "CLI 未返回明确成功事件和最终答案，任务结果不确定".to_owned()
}

/// 只管理以 process_group(0) 创建的本次任务组，不向用户现有 CLI/桌面进程发信号。
pub(crate) struct ProcessGroup {
    #[cfg(unix)]
    id: Option<i32>,
    armed: bool,
    #[cfg(windows)]
    antigravity_job: Option<antigravity_windows::OwnedJob>,
}

impl ProcessGroup {
    fn new(child: &Child) -> Self {
        #[cfg(not(unix))]
        let _ = child;
        Self {
            #[cfg(unix)]
            id: child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .filter(|id| *id > 1),
            armed: true,
            #[cfg(windows)]
            antigravity_job: None,
        }
    }

    /// Hooks 试运行必须先取得整组的控制权，之后才允许命令开始执行。
    pub(crate) fn for_hook(child: &Child) -> anyhow::Result<Self> {
        let group = Self::new(child);
        #[cfg(unix)]
        anyhow::ensure!(group.id.is_some(), "无法确定试运行进程组");
        #[cfg(windows)]
        let group = {
            let mut group = group;
            let job = antigravity_windows::OwnedJob::attach(child)?;
            job.resume_suspended(child)?;
            group.antigravity_job = Some(job);
            group
        };
        Ok(group)
    }

    fn kill(&self) -> std::io::Result<()> {
        #[cfg(windows)]
        if let Some(job) = &self.antigravity_job {
            job.terminate()?;
        }
        #[cfg(unix)]
        if self.armed && let Some(id) = self.id {
            // SAFETY: id 来自本次已创建的独立进程组，负数只指向该组。
            if unsafe { libc::kill(-id, libc::SIGKILL) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn terminate(&mut self, child: &mut Child) -> std::io::Result<()> {
        let killed = self.kill();
        let _ = child.start_kill();
        child.wait().await?;
        if let Err(error) = killed {
            // macOS 在组中只有待回收的僵尸进程时会返回 EPERM。回收后只探测
            // 原组是否确实已经消失，仍有成员或不能确认时保留终止错误。
            #[cfg(unix)]
            if error.raw_os_error() == Some(libc::EPERM)
                && let Some(id) = self.id
                // SAFETY: 组号由本次子进程提供，信号 0 不发送实际信号。
                && unsafe { libc::kill(-id, 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                self.disarm();
                return Ok(());
            }
            return Err(error);
        }
        self.disarm();
        Ok(())
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let _ = self.kill();
    }
}

fn stopped_outcome(session_id: &str, reason: &str) -> Outcome {
    Outcome {
        status: "interrupted",
        answer: String::new(),
        error: reason.to_owned(),
        session_id: session_id.to_owned(),
    }
}

/// 协议错误的说明：保留具体原因（不是 JSON、缺字段、答案超限等）和这一行的长度，便于定位（#3958）。
fn protocol_failure(error: &anyhow::Error, line_bytes: usize) -> String {
    let reason = if error.is::<serde_json::Error>() || error.is::<std::str::Utf8Error>() {
        format!("不是有效的 NDJSON（{error}）")
    } else {
        format!("{error:#}")
    };
    format!("CLI 输出处理失败：{reason}；该行 {line_bytes} 字节")
}

/// 一条超长事件的开头（已读到的前 1 MiB）能否确认它是工具事件：工具输出只影响进度显示，可以跳过；
/// 答案、完成、失败和认不出来的事件都不能跳过，否则任务会带着缺失的结果「成功」。
fn is_oversized_tool_event(provider: Provider, head: &[u8]) -> bool {
    let (kind, item_kind) = event_kinds(head);
    match provider {
        Provider::Codex | Provider::Trae => {
            matches!(
                kind.as_deref(),
                Some("item.started" | "item.updated" | "item.completed")
            ) && item_kind.is_some_and(|item| item != "agent_message")
        }
        // Claude 协议里工具结果是 user 消息；最终答案只在 result 事件里。
        Provider::Claude | Provider::WorkBuddy => kind.as_deref() == Some("user"),
        Provider::DeepSeek | Provider::Antigravity => false,
    }
}

/// 从不完整的 JSON 对象里取顶层 `type` 和 `item.type`；读到截断处为止，已经读出的照样返回。
fn event_kinds(head: &[u8]) -> (Option<String>, Option<String>) {
    use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};

    struct Kinds<'a> {
        kind: &'a mut Option<String>,
        item: Option<&'a mut Option<String>>,
    }
    impl<'de> DeserializeSeed<'de> for Kinds<'_> {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            deserializer.deserialize_map(self)
        }
    }
    impl<'de> Visitor<'de> for Kinds<'_> {
        type Value = ();
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("CLI 事件对象")
        }
        fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
            while let Some(key) = map.next_key::<String>()? {
                match (key.as_str(), self.item.as_deref_mut()) {
                    ("type", _) => *self.kind = Some(map.next_value()?),
                    ("item", Some(item)) => {
                        map.next_value_seed(Kinds { kind: item, item: None })?
                    }
                    _ => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(())
        }
    }

    let (mut kind, mut item) = (None, None);
    let _ = Kinds { kind: &mut kind, item: Some(&mut item) }
        .deserialize(&mut serde_json::Deserializer::from_slice(head));
    (kind, item)
}

struct ProtocolState {
    provider: Provider,
    session_id: String,
    answer: String,
    progress: String,
    succeeded: bool,
    failure: Option<String>,
    antigravity_initialized: bool,
    session_confirmed: bool,
}

impl ProtocolState {
    fn new(provider: Provider, session_id: String) -> Self {
        Self {
            provider,
            session_id,
            answer: String::new(),
            progress: String::new(),
            succeeded: false,
            failure: None,
            antigravity_initialized: false,
            session_confirmed: false,
        }
    }

    fn set_session(&mut self, value: Option<&str>) -> anyhow::Result<()> {
        if let Some(value) = value {
            validate_session_id(value)?;
            if !self.session_id.is_empty() && self.session_id != value {
                bail!("CLI 返回了其他会话身份，停止本次续聊");
            }
            self.session_id = value.to_owned();
            self.session_confirmed = true;
        }
        Ok(())
    }

    fn set_answer(&mut self, answer: &str) -> anyhow::Result<()> {
        if answer.len() > MAX_ANSWER_BYTES {
            bail!("CLI 答案超过 256 KiB 限制");
        }
        self.answer = answer.to_owned();
        self.progress = safe_text(answer, MAX_PROGRESS_CHARS);
        Ok(())
    }

    fn parse_line(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        if bytes.len() > MAX_LINE_BYTES {
            bail!("CLI 协议行过长");
        }
        let text = std::str::from_utf8(bytes)?.trim();
        if text.is_empty() {
            return Ok(());
        }
        // 当前 DSH 账户适配器会把这一条模型列表诊断写入 stdout；其余内容仍须为 NDJSON。
        if self.provider == Provider::DeepSeek && is_deepseek_model_listing_diagnostic(text) {
            return Ok(());
        }
        let event: Value = serde_json::from_str(text)?;
        let kind = if self.provider == Provider::Antigravity {
            event
                .get("event")
                .and_then(Value::as_str)
                .context("Antigravity 事件缺少 event")?
        } else {
            event
                .get("type")
                .and_then(Value::as_str)
                .context("CLI 事件缺少 type")?
        };
        match self.provider {
            Provider::Codex | Provider::Trae => self.codex_event(kind, &event),
            Provider::Claude | Provider::WorkBuddy => self.claude_event(kind, &event),
            Provider::DeepSeek => self.deepseek_event(kind, &event),
            Provider::Antigravity => self.antigravity_event(kind, &event),
        }
    }

    fn codex_event(&mut self, kind: &str, event: &Value) -> anyhow::Result<()> {
        let name = self.provider.delegated_client().unwrap_or("Codex");
        match kind {
            "thread.started" => self.set_session(event.get("thread_id").and_then(Value::as_str))?,
            "item.completed" => {
                if event["item"]["type"] == "agent_message" {
                    let answer = event["item"]["text"]
                        .as_str()
                        .context("CLI 答案缺少 text")?;
                    self.set_answer(answer)?;
                }
            }
            "item.started" => self.progress = format!("{name} 正在处理工具或文件操作…"),
            "turn.completed" => self.succeeded = true,
            "turn.failed" => {
                self.failure = Some(self.provider.failure_text(&event["error"], &format!("{name} 任务失败")));
            }
            "error" => self.failure = Some(self.provider.failure_text(event, &format!("{name} 执行失败"))),
            _ => {}
        }
        Ok(())
    }

    fn claude_event(&mut self, kind: &str, event: &Value) -> anyhow::Result<()> {
        let name = self.provider.delegated_client().unwrap_or("Claude Code");
        // 子 Agent 的流式消息不能替代根会话的身份和答案。
        if event
            .get("parent_tool_use_id")
            .is_some_and(|value| !value.is_null())
        {
            return Ok(());
        }
        self.set_session(event.get("session_id").and_then(Value::as_str))?;
        match kind {
            "assistant" => {
                if let Some(blocks) = event["message"]["content"].as_array() {
                    let mut text = String::new();
                    for block in blocks {
                        if block["type"] == "text" {
                            if let Some(value) = block["text"].as_str() {
                                if text.len().saturating_add(value.len()) > MAX_ANSWER_BYTES {
                                    bail!("{name} 消息过长");
                                }
                                text.push_str(value);
                            }
                        } else if block["type"] == "tool_use" {
                            self.progress = format!("{name} 正在调用工具…");
                        }
                    }
                    if !text.is_empty() {
                        self.progress = safe_text(&text, MAX_PROGRESS_CHARS);
                    }
                }
            }
            "result" => {
                if event["subtype"] == "success" && event["is_error"] != true {
                    self.set_answer(
                        event["result"]
                            .as_str()
                            .context("CLI 完成事件缺少 result")?,
                    )?;
                    self.succeeded = true;
                } else {
                    self.failure = Some(self.provider.failure_text(
                        event,
                        &format!("{name} 任务失败；请检查原生登录、权限和模型配置"),
                    ));
                }
            }
            "error" => self.failure = Some(self.provider.failure_text(event, &format!("{name} 执行失败"))),
            _ => {}
        }
        Ok(())
    }

    fn deepseek_event(&mut self, kind: &str, event: &Value) -> anyhow::Result<()> {
        match kind {
            "session" => self.set_session(event.get("sessionId").and_then(Value::as_str))?,
            "text" => {
                if let Some(text) = event["text"].as_str() {
                    self.progress = safe_text(text, MAX_PROGRESS_CHARS);
                }
            }
            "tool_call" => self.progress = "DeepSeek Harness 正在调用工具…".to_owned(),
            "status" if event["phase"] == "turn_end" => {
                if event["reason"]["kind"] == "completed" {
                    self.succeeded = true;
                    // 一个活动区间可含子任务唤醒后的多轮；以最后一轮终态为准。
                    self.failure = None;
                } else {
                    self.succeeded = false;
                    self.failure = Some(error_text(
                        &event["reason"]["error"],
                        "DeepSeek Harness 未完成任务",
                    ));
                }
            }
            "final" => self.set_answer(event["text"].as_str().context("DSH 最终事件缺少 text")?)?,
            "error" => self.failure = Some(error_text(event, "DeepSeek Harness 执行失败")),
            _ => {}
        }
        Ok(())
    }

    fn antigravity_event(&mut self, kind: &str, event: &Value) -> anyhow::Result<()> {
        match kind {
            "init" => {
                let id = event["conversation_id"]
                    .as_str()
                    .context("Antigravity init 缺少 conversation_id")?;
                self.set_session(Some(id))?;
                self.antigravity_initialized = true;
            }
            "step_update" => {
                let step = &event["step_update"];
                let id = step["conversation_id"]
                    .as_str()
                    .context("Antigravity step_update 缺少 conversation_id")?;
                if !self.antigravity_initialized {
                    bail!("Antigravity 在 init 之前返回了进度");
                }
                // 子会话进度不是根任务的完成依据，不能覆盖根会话状态。
                if id != self.session_id {
                    return Ok(());
                }
                // 只展示公开回复；thinking 等其他步骤的文本不能进入进度或最终答案。
                if step["step_type"] == "agent_response" {
                    if let Some(delta) = step["text_delta"].as_str() {
                        self.progress = safe_text(delta, MAX_PROGRESS_CHARS);
                    }
                } else {
                    self.progress = "Antigravity 正在处理任务…".to_owned();
                }
            }
            "result" => {
                let result = &event["result"];
                let id = result["conversation_id"]
                    .as_str()
                    .context("Antigravity 结果事件缺少 conversation_id")?;
                if !self.antigravity_initialized {
                    bail!("Antigravity 在 init 之前返回了结果");
                }
                self.set_session(Some(id))?;
                if result["status"] == "SUCCESS" {
                    let answer = result["response"]
                        .as_str()
                        .filter(|text| !text.trim().is_empty())
                        .context("Antigravity 成功事件缺少非空 response")?;
                    self.set_answer(answer)?;
                    self.succeeded = true;
                } else {
                    self.succeeded = false;
                    self.failure = Some(
                        result["error"]
                            .as_str()
                            .filter(|text| !text.trim().is_empty())
                            .map(|text| safe_text(text, 1600))
                            .unwrap_or_else(|| {
                                "Antigravity 未返回 SUCCESS 结果，请检查原生登录、权限和模型配置"
                                    .to_owned()
                            }),
                    );
                }
            }
            "error" => self.failure = Some(error_text(event, "Antigravity 执行失败")),
            _ => {}
        }
        Ok(())
    }
}

fn is_deepseek_model_listing_diagnostic(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("[llm-deepseek-account] model listing from ") else {
        return false;
    };
    let Some((address, counts)) = rest.rsplit_once(" loaded ") else {
        return false;
    };
    let Ok(address) = reqwest::Url::parse(address) else {
        return false;
    };
    if !matches!(address.scheme(), "https" | "http")
        || !address.has_host()
        || !address.username().is_empty()
        || address.password().is_some()
    {
        return false;
    }
    let Some((loaded, skipped)) = counts.split_once(" model(s), skipped ") else {
        return false;
    };
    let Some(skipped) = skipped.strip_suffix(" row(s)") else {
        return false;
    };
    [loaded, skipped].iter().all(|count| {
        !count.is_empty()
            && count.bytes().all(|byte| byte.is_ascii_digit())
            && count.parse::<u64>().is_ok()
    })
}

fn error_text(value: &Value, fallback: &str) -> String {
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.get("result").and_then(Value::as_str))
        .or_else(|| {
            value
                .get("errors")
                .and_then(Value::as_array)
                .and_then(|errors| errors.first())
                .and_then(Value::as_str)
        });
    message
        .filter(|text| !text.trim().is_empty())
        .map(|text| safe_text(text, 1600))
        .unwrap_or_else(|| fallback.to_owned())
}

/// 不展示 stderr 原文；协议中的消息仍对常见凭据前缀进行脱敏。
fn safe_text(value: &str, max_chars: usize) -> String {
    let bounded: String = value.chars().take(max_chars).collect();
    let mut output = String::new();
    for piece in bounded.split_inclusive(char::is_whitespace) {
        let lower = piece.to_ascii_lowercase();
        if lower.contains("sk-")
            || lower.contains("api_key=")
            || lower.contains("api-key:")
            || lower.contains("authorization:")
            || lower.starts_with("bearer")
        {
            output.push_str("[凭据已隐藏] ");
        } else {
            output.push_str(piece);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(state: &mut ProtocolState, event: Value) {
        state
            .parse_line(serde_json::to_string(&event).unwrap().as_bytes())
            .unwrap();
    }

    #[test]
    fn each_provider_requires_its_own_explicit_terminal_contract() {
        let mut codex = ProtocolState::new(Provider::Codex, String::new());
        parse(
            &mut codex,
            serde_json::json!({"type":"thread.started","thread_id":"thread-123"}),
        );
        parse(
            &mut codex,
            serde_json::json!({"type":"item.completed","item":{"type":"agent_message","text":"done"}}),
        );
        assert!(!codex.succeeded);
        parse(
            &mut codex,
            serde_json::json!({"type":"turn.completed","usage":{}}),
        );
        assert!(codex.succeeded);
        assert_eq!(codex.session_id, "thread-123");
        assert_eq!(codex.answer, "done");

        let mut claude = ProtocolState::new(Provider::Claude, String::new());
        parse(
            &mut claude,
            serde_json::json!({"type":"result","subtype":"error_during_execution","is_error":true,"result":"partial","session_id":"claude-123"}),
        );
        assert!(!claude.succeeded);
        assert!(claude.failure.is_some());

        let mut dsh = ProtocolState::new(Provider::DeepSeek, String::new());
        parse(
            &mut dsh,
            serde_json::json!({"type":"session","sessionId":"session-123","cwd":"/tmp"}),
        );
        parse(
            &mut dsh,
            serde_json::json!({"type":"status","phase":"turn_end","reason":{"kind":"error","error":{"message":"denied"}}}),
        );
        parse(
            &mut dsh,
            serde_json::json!({"type":"final","text":"partial answer"}),
        );
        assert!(!dsh.succeeded);
        assert_eq!(dsh.failure.as_deref(), Some("denied"));
    }

    #[test]
    fn antigravity_uses_jsonl_input_and_conversation_resume() {
        let input =
            String::from_utf8(cli_input(Provider::Antigravity, "引号 \" 和换行\n任务").unwrap())
                .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(input.trim_end()).unwrap(),
            serde_json::json!({
                "event": "user",
                "message": {"content": "引号 \" 和换行\n任务"}
            })
        );
        let args = cli_args(Provider::Antigravity, "conversation-123", "gemini-test");
        assert_eq!(
            args,
            [
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--conversation",
                "conversation-123",
                "--model",
                "gemini-test"
            ]
        );
    }

    #[test]
    fn antigravity_requires_root_success_and_response() {
        let mut state = ProtocolState::new(Provider::Antigravity, String::new());
        parse(
            &mut state,
            serde_json::json!({
                "event": "init",
                "conversation_id": "conversation-123",
                "init": {"permission_mode": "request-review"}
            }),
        );
        parse(
            &mut state,
            serde_json::json!({
                "event": "step_update",
                "step_update": {"conversation_id": "conversation-123", "step_type": "agent_response", "text_delta": "working"}
            }),
        );
        assert_eq!(state.progress, "working");
        parse(
            &mut state,
            serde_json::json!({
                "event": "result",
                "result": {
                    "conversation_id": "conversation-123",
                    "status": "SUCCESS",
                    "response": "finished"
                }
            }),
        );
        assert!(state.succeeded);
        assert_eq!(state.session_id, "conversation-123");
        assert_eq!(state.answer, "finished");

        let mut failed = ProtocolState::new(Provider::Antigravity, String::new());
        parse(
            &mut failed,
            json!({"event":"init","conversation_id":"conversation-123"}),
        );
        parse(
            &mut failed,
            serde_json::json!({
                "event": "result",
                "result": {
                    "conversation_id": "conversation-123",
                    "status": "ERROR",
                    "response": "denied"
                }
            }),
        );
        assert!(!failed.succeeded);
        assert!(failed.failure.is_some());
    }

    #[test]
    fn antigravity_ignores_child_progress_but_rejects_child_results() {
        let mut state = ProtocolState::new(Provider::Antigravity, String::new());
        parse(&mut state, json!({"event":"init","conversation_id":"root"}));
        parse(
            &mut state,
            json!({"event":"step_update","step_update":{
                "conversation_id":"root","step_type":"agent_response","text_delta":"root progress"
            }}),
        );
        for step_type in ["agent_response", "thinking"] {
            parse(
                &mut state,
                json!({"event":"step_update","step_update":{
                    "conversation_id":"child","step_type":step_type,"text_delta":"child progress"
                }}),
            );
        }
        assert_eq!(state.session_id, "root");
        assert_eq!(state.progress, "root progress");
        assert!(!state.succeeded);
        assert!(state.answer.is_empty());
        assert!(state.failure.is_none());
        assert!(
            state
                .parse_line(
                    json!({"event":"result","result":{
                        "conversation_id":"child","status":"SUCCESS","response":"child answer"
                    }})
                    .to_string()
                    .as_bytes()
                )
                .is_err()
        );
        assert!(!state.succeeded);
        assert!(state.answer.is_empty());
    }

    #[test]
    fn antigravity_cannot_replace_or_omit_the_root_conversation() {
        let mut state = ProtocolState::new(Provider::Antigravity, "conversation-123".to_owned());
        assert!(
            state
                .parse_line(
                    serde_json::to_string(&serde_json::json!({
                        "event": "result",
                        "result": {
                            "conversation_id": "other-conversation",
                            "status": "SUCCESS",
                            "response": "wrong"
                        }
                    }))
                    .unwrap()
                    .as_bytes()
                )
                .is_err()
        );
        let mut missing = ProtocolState::new(Provider::Antigravity, String::new());
        assert!(
            missing
                .parse_line(
                    serde_json::to_string(&serde_json::json!({
                        "event": "result",
                        "result": {"status": "SUCCESS", "response": "missing id"}
                    }))
                    .unwrap()
                    .as_bytes()
                )
                .is_err()
        );
    }

    fn fixture_task(id: &str) -> (tempfile::TempDir, Store, TaskRecord) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path().join("fixture.sqlite3"));
        let mut config = super::super::CollaborationConfig::default();
        config.enabled = true;
        let agent = config
            .agents
            .iter_mut()
            .find(|agent| agent.id == id)
            .unwrap();
        agent.enabled = true;
        agent.executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        store.save_config(config).unwrap();
        let task = store
            .submit(super::super::TaskRequest {
                agent_id: id.to_owned(),
                prompt: "literal $(do-not-run) `no-command` \" '\n中文任务".to_owned(),
                cwd: directory.path().to_string_lossy().into_owned(),
                continue_task_id: None,
                role: None,
                model_group: None,
                requires_approval: false,
            })
            .unwrap();
        assert!(store.claim(&task.id).unwrap());
        (directory, store, task)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn approved_question_executes_the_recorded_model_outside_the_project() {
        use std::os::unix::fs::PermissionsExt;
        for id in ["workbuddy", "trae"] {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::new(directory.path().join("questions.sqlite3"));
            let script = directory.path().join("test-cli.cjs");
            let setup = format!(
                "#!/usr/bin/env node\nprocess.env.FIXTURE_MODE='question';\n\
                 process.env.FIXTURE_PROVIDER='{id}';\nprocess.env.FIXTURE_PROMPT='test question';\n"
            );
            let fixture = include_str!("../../tests/fixtures/collaboration-client.cjs");
            std::fs::write(&script, setup + fixture).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut config = super::super::CollaborationConfig::default();
            config.enabled = true;
            let agent = config.agents.iter_mut().find(|a| a.id == id).unwrap();
            agent.enabled = true;
            agent.executable = script.to_string_lossy().into_owned();
            agent.model = "configured-default".to_owned();
            store.save_config(config).unwrap();
            let task = store.submit_model_question(
                id.to_owned(), "my model".to_owned(), "test question".to_owned(),
            ).unwrap();
            store.approve_model(&task.id, id, "my model").unwrap();
            assert!(store.claim(&task.id).unwrap());
            let outcome = run_task(&store, &task.id).await.unwrap();
            assert_eq!(outcome.status, "completed", "{id}: {}", outcome.error);
            assert_eq!(outcome.answer, "根会话答案");
            let done = store.finish(
                &task.id, outcome.status, &outcome.answer, &outcome.error, &outcome.session_id,
            ).unwrap();
            assert!(done.session_id.is_empty());
            assert!(done.cwd.is_empty());
        }
    }

    #[tokio::test]
    async fn client_clis_use_stdin_and_require_the_root_session_answer_and_terminal_event() {
        for id in ["workbuddy", "trae"] {
            let provider = Provider::from_id(id).unwrap();
            for mode in ["start", "resume", "question", "truncated", "mismatch", "missing-id", "denied", "nonzero"] {
                let (directory, store, mut task) = fixture_task(id);
                if matches!(mode, "resume" | "mismatch" | "missing-id") {
                    task.session_id = "fixture-root".to_owned();
                }
                let script = directory.path().join("client.cjs");
                std::fs::write(&script, include_str!("../../tests/fixtures/collaboration-client.cjs"))
                    .unwrap();
                let mut command = Command::new("node");
                command
                    .arg(&script)
                    .env("OPENAI_API_KEY", "parent-only")
                    .env("ANTHROPIC_AUTH_TOKEN", "parent-only")
                    .env("FIXTURE_PROMPT", &task.prompt)
                    .env("FIXTURE_PROVIDER", id)
                    .env("FIXTURE_MODE", mode);
                let model = if mode == "start" { "" } else { "my model" };
                let question_dir = (mode == "question").then(|| QuestionDir::new().unwrap());
                let cwd = if let Some(folder) = &question_dir {
                    task.cli_model = Some(model.to_string());
                    command
                        .env("CODEBUDDY_API_KEY", "parent-only")
                        .env("CODEBUDDY_AUTH_TOKEN", "parent-only")
                        .env("TRAE_BASE_URL", "parent-only");
                    configure_question(&mut command, provider, model);
                    folder.0.as_path()
                } else {
                    configure_cli(&mut command, provider, &task.session_id, model, None);
                    directory.path()
                };
                command
                    .current_dir(cwd)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                #[cfg(windows)]
                command.creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
                #[cfg(unix)]
                command.process_group(0);
                let result = supervise(
                    &store,
                    &task,
                    provider,
                    command.spawn().unwrap(),
                    // 测试机起 Node 可能很慢；正常情况下进程一结束就返回，不会等满。
                    Duration::from_secs(60),
                )
                .await
                .unwrap();
                let success = matches!(mode, "start" | "resume" | "question");
                assert_eq!(
                    result.status,
                    if success { "completed" } else { "failed" },
                    "{id} {mode}: {}",
                    result.error,
                );
                assert_eq!(result.answer, if success { "根会话答案" } else { "" });
                assert!(!result.error.contains("private-diagnostic"));
                if success {
                    assert_eq!(result.session_id, "fixture-root");
                }
            }
        }
    }

    fn antigravity_fixture(mode: &str) -> (tempfile::TempDir, Store, TaskRecord, Command) {
        let (directory, store, task) = fixture_task("antigravity");
        let script = directory.path().join("fake-cli.cjs");
        std::fs::write(
            &script,
            include_str!("../../tests/fixtures/antigravity-cli.cjs"),
        )
        .unwrap();
        let mut command = Command::new("node");
        command.arg(&script);
        configure_cli(
            &mut command,
            Provider::Antigravity,
            "fixture-root",
            "fixture/model with spaces",
            None,
        );
        command
            .current_dir(directory.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("FIXTURE_MODE", mode)
            .env("FIXTURE_CWD", directory.path())
            .env("FIXTURE_PROMPT", &task.prompt)
            .env("FIXTURE_INPUT", directory.path().join("input.jsonl"))
            .env("FIXTURE_SURVIVOR", directory.path().join("survived.txt"));
        #[cfg(windows)]
        command.creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
        #[cfg(unix)]
        command.process_group(0);
        (directory, store, task, command)
    }

    #[tokio::test]
    async fn antigravity_fake_cli_covers_encoded_input_and_terminal_failures() {
        for mode in [
            "success",
            "child-progress",
            "nonzero",
            "denied",
            "wrong-root",
            "missing-root",
            "no-result",
            "missing-response",
            "empty-response",
            "invalid-json",
            "oversized",
        ] {
            let (directory, store, task, mut command) = antigravity_fixture(mode);
            let outcome = supervise(
                &store,
                &task,
                Provider::Antigravity,
                command.spawn().unwrap(),
                // 这里的超时只用来兜底挂死的假 CLI：Windows CI 起 node 加上
                // 子进程进度事件，5 秒不够时会把本应 completed 的用例判成 interrupted。
                Duration::from_secs(30),
            )
            .await
            .unwrap();
            assert_eq!(
                outcome.status,
                if matches!(mode, "success" | "child-progress") {
                    "completed"
                } else {
                    "failed"
                },
                "{mode}"
            );
            let input = std::fs::read_to_string(directory.path().join("input.jsonl")).unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&input).unwrap()["message"]["content"],
                task.prompt
            );
            if matches!(mode, "success" | "child-progress") {
                assert_eq!(outcome.answer, "完成 ✓");
                assert_eq!(outcome.session_id, "fixture-root");
            }
        }
    }

    #[tokio::test]
    async fn antigravity_cancellation_and_timeout_stop_owned_descendants() {
        for cancel in [false, true] {
            let (directory, store, task, mut command) = antigravity_fixture("wait");
            let cancel_store = store.clone();
            let id = task.id.clone();
            let cancel_job = tokio::spawn(async move {
                if cancel {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    cancel_store.cancel(&id).unwrap();
                }
            });
            let limit = if cancel {
                Duration::from_secs(4)
            } else {
                Duration::from_millis(650)
            };
            let outcome = supervise(
                &store,
                &task,
                Provider::Antigravity,
                command.spawn().unwrap(),
                limit,
            )
            .await
            .unwrap();
            cancel_job.await.unwrap();
            assert_eq!(outcome.status, "interrupted");
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert!(
                !directory.path().join("survived.txt").exists(),
                "owned child survived cancellation/timeout"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires an installed, signed-in agy CLI and consumes native account quota"]
    async fn antigravity_live_adapter_round_trip_and_continuation() {
        let executable = std::env::var("CODEX_PLUS_ANTIGRAVITY_LIVE_EXE")
            .expect("set CODEX_PLUS_ANTIGRAVITY_LIVE_EXE to the official agy executable");
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path().join("live.sqlite3"));
        let mut config = super::super::CollaborationConfig::default();
        config.enabled = true;
        config.max_runtime_minutes = 1;
        let agent = config
            .agents
            .iter_mut()
            .find(|agent| agent.id == "antigravity")
            .unwrap();
        agent.enabled = true;
        agent.executable = executable;
        store.save_config(config).unwrap();
        let marker = format!("AGY-ADAPTER-{}", uuid::Uuid::new_v4());
        let request = super::super::TaskRequest {
            agent_id: "antigravity".to_owned(),
            prompt: format!(
                "Do not use tools or access files. Remember this marker and reply with exactly it: {marker}"
            ),
            cwd: directory.path().to_string_lossy().into_owned(),
            continue_task_id: None,
            role: None,
            model_group: None,
            requires_approval: false,
        };
        let task = store.submit(request).unwrap();
        assert!(store.claim(&task.id).unwrap());
        let result = run_task(&store, &task.id).await.unwrap();
        assert_eq!(result.status, "completed", "{}", result.error);
        assert_eq!(result.answer.trim(), marker);
        store
            .finish(
                &task.id,
                result.status,
                &result.answer,
                &result.error,
                &result.session_id,
            )
            .unwrap();
        let follow_up = store.submit(super::super::TaskRequest {
            agent_id: "antigravity".to_owned(),
            prompt: "Recall the exact marker from the previous turn. Reply with only that marker. Do not use tools or access files.".to_owned(),
            cwd: directory.path().to_string_lossy().into_owned(),
            continue_task_id: Some(task.id),
            role: None,
            model_group: None,
            requires_approval: false,
        }).unwrap();
        assert!(store.claim(&follow_up.id).unwrap());
        let resumed = run_task(&store, &follow_up.id).await.unwrap();
        assert_eq!(resumed.status, "completed", "{}", resumed.error);
        assert_eq!(resumed.answer.trim(), marker);
        assert_eq!(resumed.session_id, result.session_id);
    }

    #[test]
    fn antigravity_help_and_private_progress_are_checked() {
        assert!(!antigravity_help_compatible("Antigravity IDE --help"));
        assert!(antigravity_help_compatible(
            "--input-format stream-json --output-format --conversation"
        ));
        let mut state = ProtocolState::new(Provider::Antigravity, String::new());
        parse(&mut state, json!({"event":"init","conversation_id":"root"}));
        parse(
            &mut state,
            json!({"event":"step_update","step_update":{
                "conversation_id":"root","step_type":"thinking","text_delta":"PRIVATE-THOUGHT"
            }}),
        );
        assert!(!state.progress.contains("PRIVATE-THOUGHT"));
        assert!(state.answer.is_empty());
    }

    #[test]
    fn claude_child_messages_cannot_replace_root_session_or_answer() {
        let mut state = ProtocolState::new(Provider::Claude, "root-123".to_owned());
        parse(
            &mut state,
            serde_json::json!({"type":"result","session_id":"child-123","parent_tool_use_id":"tool-123","subtype":"success","result":"child"}),
        );
        assert_eq!(state.session_id, "root-123");
        assert!(!state.succeeded);
        parse(
            &mut state,
            serde_json::json!({"type":"result","session_id":"root-123","parent_tool_use_id":null,"subtype":"success","is_error":false,"result":"root"}),
        );
        assert_eq!(state.answer, "root");
        assert!(state.succeeded);
    }

    #[test]
    fn resume_uses_the_exact_session_and_stdin_without_bypass_flags() {
        for provider in [Provider::Codex, Provider::Claude, Provider::DeepSeek] {
            let args = cli_args(provider, "session-123", "");
            assert!(args.iter().any(|arg| arg == "session-123"));
            assert!(
                !args
                    .iter()
                    .any(|arg| arg.contains("dangerous") || arg == "--last" || arg == "--continue")
            );
        }
        assert_eq!(
            cli_args(Provider::Codex, "session-123", "")[..3],
            ["exec", "resume", "--json"]
        );
        assert!(validate_session_id("--last").is_err());
        assert!(validate_session_id("session with space").is_err());
        assert!(validate_session_id("session-123").is_ok());
    }

    #[test]
    fn configured_models_are_single_arguments_and_empty_models_preserve_native_defaults() {
        for provider in [Provider::Codex, Provider::Claude] {
            for session in ["", "session-123"] {
                let original = cli_args(provider, session, "");
                assert!(!original.iter().any(|value| value == "--model"));
                let custom = cli_args(provider, session, "provider/custom model");
                let index = custom.iter().position(|value| value == "--model").unwrap();
                assert_eq!(custom[index + 1], "provider/custom model");
                let mut stripped = custom.clone();
                stripped.drain(index..index + 2);
                assert_eq!(stripped, original);
            }
        }
        assert!(
            !cli_args(Provider::DeepSeek, "", "")
                .iter()
                .any(|value| value == "--model")
        );
    }

    #[test]
    fn deepseek_overlay_is_a_single_launcher_argument_for_new_and_resumed_sessions() {
        let patch = Path::new("/private/task with spaces/overlay.json");
        for session in ["", "session-123"] {
            let mut command = Command::new("dsh");
            configure_cli(
                &mut command,
                Provider::DeepSeek,
                session,
                "deepseek-account/deepseek-flash",
                Some(patch),
            );
            let args: Vec<_> = command
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                &args[..5],
                [
                    "--profile",
                    "headless",
                    "--patch",
                    patch.to_str().unwrap(),
                    "--json"
                ]
            );
            assert_eq!(args.last().unwrap(), "-");
            assert!(!args.iter().any(|arg| arg == "--model"));
            if !session.is_empty() {
                assert_eq!(&args[5..7], ["--session-id", session]);
            }
            let mut unpatched = Command::new("dsh");
            configure_cli(&mut unpatched, Provider::DeepSeek, session, "", None);
            assert_eq!(
                unpatched
                    .as_std()
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
                cli_args(Provider::DeepSeek, session, "")
            );
        }
    }

    #[test]
    fn only_the_exact_deepseek_account_model_listing_diagnostic_can_bypass_json() {
        let diagnostic = "[llm-deepseek-account] model listing from https://api.deepseek.com/models loaded 3 model(s), skipped 0 row(s)";
        let mut dsh = ProtocolState::new(Provider::DeepSeek, "session-123".to_owned());
        dsh.parse_line(diagnostic.as_bytes()).unwrap();
        assert_eq!(dsh.session_id, "session-123");
        assert!(!dsh.succeeded);
        assert!(dsh.answer.is_empty());
        for other in [Provider::Codex, Provider::Claude] {
            assert!(
                ProtocolState::new(other, String::new())
                    .parse_line(diagnostic.as_bytes())
                    .is_err()
            );
        }
        for invalid in [
            "[llm-deepseek-account] something else",
            "[llm-deepseek-account] model listing from https://api.deepseek.com/models loaded bad model(s), skipped 0 row(s)",
            "[llm-deepseek-account] model listing from https://api.deepseek.com/models loaded 3 model(s), skipped 0 row(s) extra",
            "[llm-deepseek-account] model listing from file:///models loaded 3 model(s), skipped 0 row(s)",
            "[llm-deepseek-account] model listing from https://user:pass@example.invalid/models loaded 3 model(s), skipped 0 row(s)",
        ] {
            assert!(dsh.parse_line(invalid.as_bytes()).is_err());
        }
        parse(&mut dsh, serde_json::json!({"type":"final","text":"2"}));
        parse(
            &mut dsh,
            serde_json::json!({"type":"status","phase":"turn_end","reason":{"kind":"completed"}}),
        );
        assert!(dsh.succeeded);
        assert_eq!(dsh.answer, "2");
    }

    #[test]
    fn invalid_or_oversized_output_and_changed_identity_are_rejected() {
        let mut state = ProtocolState::new(Provider::DeepSeek, "expected-123".to_owned());
        assert!(state.parse_line(b"not json").is_err());
        assert!(state.parse_line(&vec![b'x'; MAX_LINE_BYTES + 1]).is_err());
        assert!(state.set_answer(&"x".repeat(MAX_ANSWER_BYTES + 1)).is_err());
        assert!(state.set_session(Some("other-123")).is_err());
        assert_eq!(state.session_id, "expected-123");
    }

    #[cfg(unix)]
    fn fixture(script: &str) -> (tempfile::TempDir, Store, TaskRecord, Command) {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::Builder::new()
            .prefix("collaboration fixture ")
            .tempdir()
            .unwrap();
        let executable = directory.path().join("controlled-cli");
        // 测试创建并逐字定义的可控程序，不启动真实 agent，也不读取登录状态。
        std::fs::write(&executable, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::new(directory.path().join("state.sqlite3"));
        let mut config = super::super::CollaborationConfig::default();
        config.enabled = true;
        let agent = config
            .agents
            .iter_mut()
            .find(|agent| agent.id == "codex")
            .unwrap();
        agent.enabled = true;
        agent.executable = executable.to_string_lossy().into_owned();
        store.save_config(config).unwrap();
        let task = store
            .submit(super::super::TaskRequest {
                agent_id: "codex".to_owned(),
                prompt: "literal $(do-not-run) `no-command` \" ' $HOME\n第二行".to_owned(),
                cwd: directory.path().to_string_lossy().into_owned(),
                continue_task_id: None,
                role: None,
                model_group: None,
                requires_approval: false,
            })
            .unwrap();
        assert!(store.claim(&task.id).unwrap());
        let mut command = Command::new(executable);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("COLLAB_FIXTURE_STDIN", directory.path().join("input.txt"))
            .env(
                "COLLAB_FIXTURE_MARKER",
                directory.path().join("escaped.txt"),
            )
            .current_dir(directory.path())
            .process_group(0)
            .kill_on_drop(true);
        (directory, store, task, command)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn controlled_cli_receives_literal_stdin_and_nonzero_exit_cannot_succeed() {
        for (exit, expected) in [(0, "completed"), (2, "failed")] {
            let script = format!(
                "/bin/cat > \"$COLLAB_FIXTURE_STDIN\"\nprintf '%s\\n' '{{\"type\":\"thread.started\",\"thread_id\":\"native-123\"}}' '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"done\"}}}}' '{{\"type\":\"turn.completed\",\"usage\":{{}}}}'\nexit {exit}"
            );
            let (directory, store, task, mut command) = fixture(&script);
            let result = supervise(
                &store,
                &task,
                Provider::Codex,
                command.spawn().unwrap(),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
            assert_eq!(result.status, expected, "exit={exit}, {}", result.error);
            assert_eq!(result.session_id, "native-123");
            assert_eq!(
                std::fs::read_to_string(directory.path().join("input.txt")).unwrap(),
                task.prompt
            );
            if exit == 0 {
                assert_eq!(result.answer, "done");
            } else {
                assert!(result.answer.is_empty());
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_and_cancellation_stop_the_owned_process_group() {
        for cancel in [false, true] {
            let script = "/bin/cat > /dev/null\nprintf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"native-123\"}'\n(/bin/sleep 0.8; printf survived > \"$COLLAB_FIXTURE_MARKER\") &\nwait";
            let (directory, store, task, mut command) = fixture(script);
            let cancel_job = if cancel {
                let store = store.clone();
                let id = task.id.clone();
                Some(tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    store.cancel(&id).unwrap();
                }))
            } else {
                None
            };
            let limit = if cancel {
                Duration::from_secs(3)
            } else {
                Duration::from_millis(70)
            };
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                supervise(
                    &store,
                    &task,
                    Provider::Codex,
                    command.spawn().unwrap(),
                    limit,
                ),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(result.status, "interrupted");
            if let Some(job) = cancel_job {
                job.await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(900)).await;
            assert!(
                !directory.path().join("escaped.txt").exists(),
                "已取消的后代不应继续写工作区"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_kills_owned_group_and_marks_only_its_record_interrupted() {
        let script = "/bin/cat > /dev/null\n(/bin/sleep 0.8; printf survived > \"$COLLAB_FIXTURE_MARKER\") &\nprintf ready > \"$COLLAB_FIXTURE_STDIN\"\nwait";
        let (directory, store, task, mut command) = fixture(script);
        // 另一个执行进程的记录即使在相同测试中存在，也不属于本进程的登记列表。
        let (_other_directory, other_store, other_task, _other_command) = fixture(":");
        let child = command.spawn().unwrap();
        let worker_store = store.clone();
        let worker_task = task.clone();
        let handle = tokio::spawn(async move {
            let outcome = supervise(
                &worker_store,
                &worker_task,
                Provider::Codex,
                child,
                Duration::from_secs(10),
            )
            .await
            .expect("受控 CLI 应持续运行直到退出测试取消它");
            panic!("受控 CLI 提前结束：{}（{}）", outcome.status, outcome.error);
        });
        // 等待 CLI 启动就绪，不把高负载下的进程调度延迟误判为退出清理失败。
        tokio::time::timeout(Duration::from_secs(5), async {
            while !directory.path().join("input.txt").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        // 不触碰全局注册表，避免同进程并行测试彼此取消。
        stop_owned_tasks(vec![OwnedTask {
            handle,
            store: store.clone(),
            id: task.id.clone(),
            launched: Arc::new(AtomicBool::new(true)),
        }])
        .await;
        assert_eq!(store.task(&task.id).unwrap().status, "interrupted");
        assert_eq!(other_store.task(&other_task.id).unwrap().status, "running");
        assert!(store.config().unwrap().enabled);
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(
            !directory.path().join("escaped.txt").exists(),
            "退出后登记的子进程组不能继续写文件"
        );
    }

    /// 退出时仍在排队的任务从未启动，标记为失败并说明可重新提交，而不是「结果不确定」的中断。
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_marks_owned_queued_task_as_not_started() {
        let (directory, store, running, _command) = fixture(":");
        let queued = store
            .submit(super::super::TaskRequest {
                agent_id: "codex".to_owned(),
                prompt: "排在后面".to_owned(),
                cwd: directory.path().to_string_lossy().into_owned(),
                continue_task_id: None,
                role: None,
                model_group: None,
                requires_approval: false,
            })
            .unwrap();
        let waiter_store = store.clone();
        let waiter_id = queued.id.clone();
        let handle = tokio::spawn(async move {
            assert!(
                !wait_for_turn(&waiter_store, &waiter_id).await,
                "前一个任务仍在运行，不应轮到"
            );
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(store.task(&queued.id).unwrap().status, "queued");
        stop_owned_tasks(vec![OwnedTask {
            handle,
            store: store.clone(),
            id: queued.id.clone(),
            launched: Arc::new(AtomicBool::new(false)),
        }])
        .await;
        let abandoned = store.task(&queued.id).unwrap();
        assert_eq!(abandoned.status, "failed");
        assert!(abandoned.error.contains("未启动"), "{}", abandoned.error);
        assert_eq!(store.task(&running.id).unwrap().status, "running");
    }

    fn queued_task(store: &Store, directory: &Path, prompt: &str) -> TaskRecord {
        store
            .submit(super::super::TaskRequest {
                agent_id: "codex".to_owned(),
                prompt: prompt.to_owned(),
                cwd: directory.to_string_lossy().into_owned(),
                continue_task_id: None,
            role: None,
            model_group: None,
            requires_approval: false,
            })
            .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_write_retries_keep_the_answer_without_relaunching_the_cli() {
        let (directory, store, running, _) = fixture(
            r#"/bin/cat > /dev/null
echo started >> runs
printf '%s\n' '{"type":"thread.started","thread_id":"session-1"}' '{"type":"item.completed","item":{"type":"agent_message","text":"saved answer"}}' '{"type":"turn.completed"}'"#,
        );
        store.finish(&running.id, "failed", "", "fixture", "").unwrap();
        let task = queued_task(&store, directory.path(), "临时写入失败");
        let next = queued_task(&store, directory.path(), "下一个");
        let db = rusqlite::Connection::open(store.path()).unwrap();
        db.execute_batch(
            r#"CREATE TRIGGER block_result BEFORE UPDATE ON collaboration_state
               WHEN instr(NEW.payload, '"status":"completed"') > 0
               BEGIN SELECT RAISE(ABORT, 'fixture'); END;"#,
        ).unwrap();
        spawn_task(store.clone(), task.id.clone());
        let runs = directory.path().join("runs");
        tokio::time::timeout(Duration::from_secs(10), async {
            while !runs.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(store.task(&task.id).unwrap().status, "running");
        assert!(!store.claim(&next.id).unwrap());
        db.execute_batch("DROP TRIGGER block_result").unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while store.task(&task.id).unwrap().status == "running" {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        let done = store.task(&task.id).unwrap();
        assert_eq!(done.status, "completed", "{}", done.error);
        assert_eq!(done.answer, "saved answer");
        assert_eq!(done.session_id, "session-1");
        assert_eq!(std::fs::read_to_string(runs).unwrap(), "started\n");
        assert!(store.claim(&next.id).unwrap());
    }

    #[test]
    fn lost_supervisors_release_only_their_own_queue_slots_in_a_live_host() {
        let (directory, store, initial) = fixture_task("codex");
        store.finish(&initial.id, "completed", "", "", "").unwrap();
        let running = queued_task(&store, directory.path(), "监督者已退出");
        let waiting = queued_task(&store, directory.path(), "排队者已退出");
        let next = queued_task(&store, directory.path(), "存活");
        let worker = Store::new(store.path().to_owned());
        let queued = Store::new(store.path().to_owned());
        assert_eq!(worker.poll_queue_inner(&running.id, true).unwrap(), QueueTurn::Start);
        assert_eq!(queued.poll_queue(&waiting.id).unwrap(), QueueTurn::Wait { ahead: 1 });
        assert_eq!(store.poll_queue(&next.id).unwrap(), QueueTurn::Wait { ahead: 2 });
        store.with_state(|state| {
            for task in &mut state.tasks {
                task.updated_at_ms = 1;
            }
            Ok(())
        }).unwrap();
        assert_eq!(store.task(&running.id).unwrap().status, "running");
        assert_eq!(store.task(&waiting.id).unwrap().status, "queued");
        drop(worker);
        drop(queued);
        assert_eq!(store.task(&running.id).unwrap().status, "interrupted");
        assert_eq!(store.task(&waiting.id).unwrap().status, "failed");
        assert!(store.claim(&next.id).unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replaced_directories_are_rejected_at_approval_and_launch() {
        let (directory, store, running, _) = fixture("echo started > ran");
        store.finish(&running.id, "completed", "", "", "").unwrap();
        for link in [false, true] {
            let path = directory.path().join(format!("project-{link}"));
            let other = directory.path().join(format!("other-{link}"));
            std::fs::create_dir(&path).unwrap();
            let request = super::super::TaskRequest {
                agent_id: "codex".into(),
                prompt: "仅允许原项目".into(),
                cwd: path.to_string_lossy().into_owned(),
                continue_task_id: None,
                role: None,
                model_group: None,
                requires_approval: true,
            };
            let approved = store.submit(request.clone()).unwrap();
            let pending = store.submit(request.clone()).unwrap();
            let parent = store.submit(request.clone()).unwrap();
            store.finish(&parent.id, "completed", "done", "", "session-1").unwrap();
            if !link {
                // 旧记录没有目录身份，审批时要补齐，否则同名替换仍能绕过启动检查。
                store.with_state(|state| {
                    state.cwd_identities.remove(&approved.id);
                    Ok(())
                }).unwrap();
            }
            store.approve(&approved.id).unwrap();
            std::fs::rename(&path, path.with_extension("moved")).unwrap();
            if link {
                std::fs::create_dir(&other).unwrap();
                std::os::unix::fs::symlink(&other, &path).unwrap();
            } else {
                std::fs::create_dir(&path).unwrap();
            }
            let error = store.approve(&pending.id).unwrap_err();
            assert!(error.to_string().contains("工作目录已变化"));
            assert_eq!(store.task(&pending.id).unwrap().status, "awaiting_approval");
            let mut continuation = request;
            continuation.continue_task_id = Some(parent.id);
            assert!(store.submit(continuation).unwrap_err().to_string().contains("工作目录"));
            assert!(store.claim(&approved.id).unwrap());
            let error = run_task(&store, &approved.id).await.err().unwrap();
            assert!(error.to_string().contains("工作目录已变化"));
            assert!(!path.join("ran").exists());
            store.finish(&approved.id, "failed", "", "fixture", "").unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replaced_directories_cannot_redirect_an_already_verified_launch() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let original = temp.path().join("moved-project");
        let other = temp.path().join("other");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&other).unwrap();
        let directory = TaskDirectory::open(&project).unwrap();
        let mut command = Command::new("/bin/sh");
        directory.bind(&mut command).unwrap();
        std::fs::rename(&project, &original).unwrap();
        std::os::unix::fs::symlink(&other, &project).unwrap();
        let result = command.args(["-c", "echo ran > marker"]).status().await.unwrap();
        assert!(result.success());
        assert!(original.join("marker").is_file());
        assert!(!other.join("marker").exists());
    }

    /// 进程正在退出时提交的任务没有启动：标记为未启动、可重新提交，而不是结果不确定的 interrupted。
    #[cfg(unix)]
    #[test]
    fn task_submitted_during_shutdown_is_marked_not_started() {
        let (directory, store, _running, _command) = fixture(":");
        let task = queued_task(&store, directory.path(), "退出时提交");
        refuse_during_shutdown(&store, &task.id);
        let refused = store.task(&task.id).unwrap();
        assert_eq!(refused.status, "failed");
        assert!(refused.error.contains("未启动"), "{}", refused.error);
        assert!(refused.error.contains("重新提交"), "{}", refused.error);
    }

    /// 排队检查的只读路径：别的连接正占着写锁时照样能读，轮到时才交给写事务认领。
    #[cfg(unix)]
    #[tokio::test]
    async fn queue_peek_is_read_only_and_defers_the_turn_to_the_write_path() {
        let (directory, store, running, _command) = fixture(":");
        let first = queued_task(&store, directory.path(), "排第一");
        let second = queued_task(&store, directory.path(), "排第二");
        assert_eq!(
            check_turn(&store, &first.id, false).await.unwrap(),
            QueueTurn::Wait { ahead: 1 }
        );
        assert_eq!(
            check_turn(&store, &second.id, false).await.unwrap(),
            QueueTurn::Wait { ahead: 2 }
        );

        let mut writer = rusqlite::Connection::open(store.path()).unwrap();
        let held = writer
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(store.peek_queue(&first.id).unwrap(), Some(1));
        assert_eq!(store.peek_queue(&second.id).unwrap(), Some(2));
        drop(held);

        store
            .finish(&running.id, "completed", "done", "", "native-1")
            .unwrap();
        assert_eq!(
            store.peek_queue(&first.id).unwrap(),
            None,
            "轮到时交给写事务"
        );
        assert_eq!(
            check_turn(&store, &first.id, true).await.unwrap(),
            QueueTurn::Start
        );
        // 前面的任务数变了，进度文字要更新，也交给写事务。
        assert_eq!(store.peek_queue(&second.id).unwrap(), None);
        assert_eq!(
            check_turn(&store, &second.id, true).await.unwrap(),
            QueueTurn::Wait { ahead: 1 }
        );
        assert_eq!(store.peek_queue(&second.id).unwrap(), Some(1));
    }

    /// 中止时检查恰好已认领、CLI 还没启动的任务，同样按未启动处理。
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_marks_a_claimed_but_unlaunched_task_as_not_started() {
        let (directory, store, running, _command) = fixture(":");
        store
            .finish(&running.id, "completed", "done", "", "native-1")
            .unwrap();
        let claimed = queued_task(&store, directory.path(), "刚认领");
        assert!(store.claim(&claimed.id).unwrap());
        stop_owned_tasks(vec![OwnedTask {
            handle: tokio::spawn(async {}),
            store: store.clone(),
            id: claimed.id.clone(),
            launched: Arc::new(AtomicBool::new(false)),
        }])
        .await;
        let abandoned = store.task(&claimed.id).unwrap();
        assert_eq!(abandoned.status, "failed");
        assert!(abandoned.error.contains("未启动"), "{}", abandoned.error);
    }

    fn codex_agent(executable: &str) -> AgentConfig {
        AgentConfig {
            id: "codex".to_owned(),
            name: "Codex".to_owned(),
            executable: executable.to_owned(),
            enabled: true,
            model: String::new(),
            reuse_saved_auth: false,
            max_concurrent_tasks: 1,
        }
    }

    /// 模拟桌面版更新：旧哈希目录被删除，新哈希目录里放着当前 CLI。
    fn managed_bin_with_updated_hash() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("OpenAI").join("Codex").join("bin");
        let old = bin.join("08d187884f2330d1").join("codex.exe");
        let new = bin.join("0ab0e7a8f3779036").join("codex.exe");
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::write(&new, "new").unwrap();
        (temp, old, new)
    }

    /// #2751：保存的 bin\<旧哈希>\codex.exe 失效后，运行时改用当前哈希目录里的 CLI，
    /// 并标记为回退，便于界面提示；不需要再走自动查找。
    #[test]
    fn stale_managed_codex_path_recovers_to_current_hash_dir() {
        let (temp, old, new) = managed_bin_with_updated_hash();
        let agent = codex_agent(&old.to_string_lossy());
        let resolution = resolve_executable_with(&agent, Some(temp.path()), |_| {
            panic!("托管路径能直接恢复时不应再走自动查找")
        });
        assert_eq!(resolution.path.as_deref(), Some(new.as_path()));
        assert!(resolution.configured_missing);
        assert!(resolution.recovered());
        // 用户保存的路径保持原样，不被静默覆盖。
        assert_eq!(agent.executable, old.to_string_lossy());
    }

    /// Windows 风格的反斜杠路径（大小写不同）同样识别为托管路径。
    #[test]
    fn stale_managed_codex_path_matches_windows_separators() {
        let (temp, _old, new) = managed_bin_with_updated_hash();
        let configured = format!(
            "{}\\OPENAI\\Codex\\bin\\08D187884F2330D1\\codex.exe",
            temp.path().to_string_lossy()
        );
        let resolution =
            resolve_executable_with(&codex_agent(&configured), Some(temp.path()), |_| None);
        assert_eq!(resolution.path.as_deref(), Some(new.as_path()));
        assert!(resolution.recovered());
    }

    /// 已保存的路径仍存在时照常使用，即使托管目录里有更新的 CLI。
    #[cfg(unix)]
    #[test]
    fn existing_configured_path_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let (temp, _old, _new) = managed_bin_with_updated_hash();
        let custom = temp.path().join("custom").join("codex");
        std::fs::create_dir_all(custom.parent().unwrap()).unwrap();
        std::fs::write(&custom, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&custom, std::fs::Permissions::from_mode(0o755)).unwrap();
        let resolution = resolve_executable_with(
            &codex_agent(&custom.to_string_lossy()),
            Some(temp.path()),
            |_| panic!("路径有效时不应自动查找"),
        );
        assert_eq!(
            resolution.path,
            Some(std::fs::canonicalize(&custom).unwrap())
        );
        assert!(!resolution.configured_missing);
    }

    /// 失效的非托管 codex 路径（如包管理器升级删掉旧版本目录）回退到自动查找（含 PATH）。
    #[test]
    fn stale_non_managed_codex_path_falls_back_to_auto_detect() {
        let temp = tempfile::tempdir().unwrap();
        let stale = temp
            .path()
            .join("cellar")
            .join("0.1.0")
            .join("bin")
            .join("codex");
        let on_path = temp.path().join("path-bin").join("codex");
        let expected = on_path.clone();
        let resolution = resolve_executable_with(
            &codex_agent(&stale.to_string_lossy()),
            None,
            move |provider| {
                assert_eq!(provider, Provider::Codex);
                Some(on_path)
            },
        );
        assert_eq!(resolution.path, Some(expected));
        assert!(resolution.recovered());
    }

    /// 失效的自定义文件名不替用户换 CLI，只报告路径失效；其他 Agent 也不回退。
    #[test]
    fn stale_custom_or_non_codex_paths_report_missing_without_fallback() {
        let (temp, _old, _new) = managed_bin_with_updated_hash();
        let custom = temp.path().join("tools").join("codex-nightly");
        let resolution = resolve_executable_with(
            &codex_agent(&custom.to_string_lossy()),
            Some(temp.path()),
            |_| panic!("自定义文件名失效时不应回退"),
        );
        assert_eq!(resolution.path, None);
        assert!(resolution.configured_missing);
        assert!(!resolution.recovered());

        let mut claude = codex_agent(&temp.path().join("old").join("claude").to_string_lossy());
        claude.id = "claude".to_owned();
        let resolution = resolve_executable_with(&claude, Some(temp.path()), |_| {
            panic!("非 Codex Agent 不做回退")
        });
        assert_eq!(resolution.path, None);
        assert!(resolution.configured_missing);
    }

    /// 托管目录里已经没有任何 CLI 时，再按自动查找顺序兜底。
    #[test]
    fn stale_managed_path_without_new_install_uses_auto_detect() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp
            .path()
            .join("OpenAI")
            .join("Codex")
            .join("bin")
            .join("08d187884f2330d1")
            .join("codex.exe");
        let fallback = temp.path().join("npm").join("codex.exe");
        let expected = fallback.clone();
        let resolution = resolve_executable_with(
            &codex_agent(&old.to_string_lossy()),
            Some(temp.path()),
            move |_| Some(fallback),
        );
        assert_eq!(resolution.path, Some(expected));
        assert!(resolution.recovered());

        let none = resolve_executable_with(
            &codex_agent(&old.to_string_lossy()),
            Some(temp.path()),
            |_| None,
        );
        assert_eq!(none.path, None);
        assert!(none.configured_missing);
    }

    #[test]
    fn codex_cli_args_include_skip_git_repo_check() {
        // #3456：非 Git 目录下运行 Codex 子 Agent 必须带 --skip-git-repo-check。
        let fresh = cli_args(Provider::Codex, "", "deepseek-flash");
        assert_eq!(fresh[0], "exec");
        assert_eq!(&fresh[1..3], ["--model", "deepseek-flash"]);
        assert!(fresh.iter().any(|arg| arg == "--skip-git-repo-check"), "{fresh:?}");

        let resumed = cli_args(Provider::Codex, "sess-123", "deepseek-flash");
        assert_eq!(&resumed[0..2], ["exec", "resume"]);
        assert_eq!(&resumed[2..4], ["--model", "deepseek-flash"]);
        assert!(resumed.iter().any(|arg| arg == "--skip-git-repo-check"), "{resumed:?}");
        assert!(resumed.iter().any(|arg| arg == "sess-123"), "{resumed:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn supervise_preserves_exit_code_and_stderr_when_stdout_closes_early() {
        // #3456：stdout 为空且子进程非零退出时，真实退出码与原始 stderr 不能被通用提示遮蔽。
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("collab.sqlite3"));
        let mut config = store.config().unwrap();
        config.enabled = true;
        if let Some(codex) = config.agents.iter_mut().find(|agent| agent.id == "codex") {
            codex.enabled = true;
            codex.executable = "/bin/sh".to_owned();
        }
        store.save_config(config).unwrap();
        let task = store
            .submit(super::super::TaskRequest {
                agent_id: "codex".to_owned(),
                prompt: "Reply only OK.".to_owned(),
                cwd: temp.path().to_string_lossy().to_string(),
                continue_task_id: None,
                role: None,
                model_group: None,
                requires_approval: false,
            })
            .unwrap();

        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args([
                "-c",
                "echo 'Not inside a trusted directory and --skip-git-repo-check was not specified.' >&2; exit 1",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let child = command.spawn().unwrap();
        let outcome = supervise(&store, &task, Provider::Codex, child, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(outcome.status, "failed");
        assert!(
            outcome.error.contains("Not inside a trusted directory"),
            "原始 stderr 被遮蔽：{}",
            outcome.error
        );
        assert!(
            outcome.error.contains("1"),
            "未包含真实退出码：{}",
            outcome.error
        );
    }

    /// 用 Node 假 CLI 逐条输出事件：Windows 没有 /bin/sh。
    async fn run_event_script(id: &str, script: &str) -> Outcome {
        let (directory, store, task) = fixture_task(id);
        let path = directory.path().join("events.cjs");
        std::fs::write(&path, script).unwrap();
        let mut command = Command::new("node");
        command
            .arg(&path)
            .current_dir(directory.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
        #[cfg(unix)]
        command.process_group(0);
        supervise(
            &store,
            &task,
            Provider::from_id(id).unwrap(),
            command.spawn().unwrap(),
            Duration::from_secs(60),
        )
        .await
        .unwrap()
    }

    const EVENT_SCRIPT_HEAD: &str = r#"
process.stdin.resume();
const big = (size) => "x".repeat(size);
const lines = [];
const emit = (event) => lines.push(typeof event === "string" ? event : JSON.stringify(event));
const done = () => process.stdout.write(lines.join("\n") + "\n", () => process.exit(0));
"#;

    /// 超过 1 MiB 的工具事件跳过后继续（#3958）。紧跟在它后面的事件常与它落在同一次读取里，不能一起丢掉；
    /// 跳过的内容也不占 16 MiB 总量。
    #[tokio::test]
    async fn supervise_skips_oversized_tool_event_and_keeps_task_running() {
        let codex = format!(
            r#"{EVENT_SCRIPT_HEAD}
emit({{ type: "thread.started", thread_id: "sess-test" }});
for (let index = 0; index < 9; index += 1) {{
  emit({{ type: "item.completed", item: {{ id: `item_${{index}}`, type: "command_execution", aggregated_output: big(2 * 1024 * 1024 + index) }} }});
}}
// 只比上限多几个字节：越过上限、换行和后面的事件落在同一次读取里。
const barely = (text) => JSON.stringify({{ type: "item.completed", item: {{ id: "barely", type: "command_execution", aggregated_output: text }} }});
emit(barely(big(1024 * 1024 + 8 - barely("").length)));
emit({{ type: "item.completed", item: {{ id: "last", type: "agent_message", text: "done" }} }});
emit({{ type: "turn.completed" }});
done();"#
        );
        let outcome = run_event_script("codex", &codex).await;
        assert_eq!(outcome.status, "completed", "{}", outcome.error);
        assert_eq!(outcome.answer, "done");

        let claude = format!(
            r#"{EVENT_SCRIPT_HEAD}
emit({{ type: "system", session_id: "sess-test" }});
emit({{ type: "user", message: {{ role: "user", content: [{{ type: "tool_result", content: big(1200000) }}] }}, session_id: "sess-test" }});
emit({{ type: "result", subtype: "success", is_error: false, result: "done", session_id: "sess-test" }});
done();"#
        );
        let outcome = run_event_script("claude", &claude).await;
        assert_eq!(outcome.status, "completed", "{}", outcome.error);
        assert_eq!(outcome.answer, "done");
    }

    /// 答案本身超长、不是 JSON、缺 type：任务仍失败，并各自说明原因（#3958）。
    #[tokio::test]
    async fn supervise_reports_distinct_protocol_failures() {
        for (event, expected) in [
            (r#"{ type: "item.completed", item: { type: "agent_message", text: big(1200000) } }"#, "单行输出超过 1 MiB"),
            (r#"{ type: "item.completed", item: { type: "agent_message", text: big(300 * 1024) } }"#, "CLI 答案超过 256 KiB 限制"),
            (r#""not json""#, "不是有效的 NDJSON"),
            (r#"{ item: {} }"#, "CLI 事件缺少 type"),
        ] {
            let script = format!(
                r#"{EVENT_SCRIPT_HEAD}
emit({{ type: "thread.started", thread_id: "sess-test" }});
emit({event});
emit({{ type: "item.completed", item: {{ type: "agent_message", text: "later" }} }});
emit({{ type: "turn.completed" }});
done();"#
            );
            let outcome = run_event_script("codex", &script).await;
            assert_eq!(outcome.status, "failed", "{expected}");
            assert!(outcome.error.contains(expected), "{expected}：{}", outcome.error);
        }
    }

    #[test]
    fn oversized_event_is_only_skippable_when_its_kind_is_known() {
        let codex = |head: &str| is_oversized_tool_event(Provider::Codex, head.as_bytes());
        assert!(codex(r#"{"type":"item.completed","item":{"id":"1","type":"command_execution","aggregated_output":"xx"#));
        assert!(!codex(r#"{"type":"item.completed","item":{"id":"1","type":"agent_message","text":"xx"#));
        assert!(!codex(r#"{"type":"item.completed","item":{"aggregated_output":"xx"#), "类型在截断之后，认不出来");
        assert!(!codex(r#"{"type":"turn.failed","error":{"message":"xx"#));
        assert!(!is_oversized_tool_event(Provider::Claude, br#"{"type":"result","result":"xx"#));
    }
}
