//! 虚拟账号的「只在本次运行里登录」：不写 `auth.json` / `config.toml`。
//!
//! Codex++ 启动 Codex 时把 `CODEX_CLI_PATH` 指向状态目录里的代理入口（本程序的链接）。Codex 拉起
//! 内核时实际拉起的是代理，代理再拉起真正的内核，做三件事：
//! - 给内核加临时配置（后端地址、供应商认登录），只对这个进程有效；
//! - 握手成功后、把握手应答交给界面之前，用内存登录（`chatgptAuthTokens`）登上虚拟账号，
//!   界面第一次查登录状态时就已经是登录的；
//! - 其余内容原样转发。
//!
//! 直接打开 Codex 时没有这个环境变量，用的是用户原来的配置，所以不需要任何「退出时还原」。

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::chatgpt_compat::{self, Profile};

/// 代理入口所在的目录名。本程序从这个目录里被拉起时就是代理。
const PROXY_DIR: &str = "codex-login-proxy";
const CONFIG_FILE: &str = "proxy.json";
const LOG_FILE: &str = "proxy.log";
pub const CLI_PATH_ENV: &str = "CODEX_CLI_PATH";
/// 桌面端告诉内核「内核自己在哪」的变量；经过代理时要改回真正的内核。
const RUNTIME_CLI_PATH_ENV: &str = "CODEX_APP_RUNTIME_CLI_PATH";
const LOGIN_REQUEST_ID: &str = "codex-plus-virtual-login";
const REFRESH_METHOD: &str = "account/chatgptAuthTokens/refresh";
const LOGOUT_METHOD: &str = "account/logout";
const MANAGED_LOGOUT_MESSAGE: &str =
    "当前账号由 Codex++「解锁更多入口」托管，请前往 Codex++「连接与供应商 → Codex 登录身份」切换账号";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ProxyConfig {
    /// 关掉后代理只转发，不登录。
    active: bool,
    /// 对哪个 Codex 目录生效。
    home: PathBuf,
    /// 真正的内核。
    real_cli: Option<PathBuf>,
    name: String,
    username: String,
    email: String,
}

/// 这个平台是否用内存登录。macOS 和 Windows（商店版）验证过，其余平台仍走写文件的老办法；
/// `CODEX_PLUS_MEMORY_LOGIN=1/0` 可强制打开 / 关闭，供在其它平台上验证。
pub fn supported() -> bool {
    match std::env::var("CODEX_PLUS_MEMORY_LOGIN").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => cfg!(any(target_os = "macos", windows)),
    }
}

fn proxy_dir() -> PathBuf {
    crate::paths::default_app_state_dir().join(PROXY_DIR)
}

fn entry_name() -> &'static str {
    if cfg!(windows) { "codex.exe" } else { "codex" }
}

fn load_config(dir: &Path) -> Option<ProxyConfig> {
    serde_json::from_slice(&std::fs::read(dir.join(CONFIG_FILE)).ok()?).ok()
}

fn save_config(dir: &Path, config: &ProxyConfig) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    crate::settings::atomic_write_secret(&dir.join(CONFIG_FILE), &serde_json::to_vec_pretty(config)?)
}

/// 内存登录是否开着（下次由 Codex++ 启动 Codex 时生效）。
pub fn active() -> bool {
    load_config(&proxy_dir()).is_some_and(|config| config.active)
}

/// 内存登录是否对这个 Codex 目录开着。
pub fn active_for(home: &Path) -> bool {
    load_config(&proxy_dir()).is_some_and(|config| config.active && config.home == home)
}

pub fn activate(home: &Path) -> anyhow::Result<()> {
    let dir = proxy_dir();
    let profile = chatgpt_compat::profile();
    let previous = load_config(&dir).unwrap_or_default();
    let next = ProxyConfig {
        active: true,
        home: home.to_path_buf(),
        name: profile.name,
        username: profile.username,
        email: profile.email,
        ..previous.clone()
    };
    if next != previous { save_config(&dir, &next) } else { Ok(()) }
}

/// 只关开关，保留真正内核的位置：Codex 可能把代理入口记进了工具的环境变量，经它启动时仍要能转发。
pub fn deactivate() -> anyhow::Result<()> {
    let dir = proxy_dir();
    match load_config(&dir) {
        Some(config) if config.active => save_config(&dir, &ProxyConfig { active: false, ..config }),
        _ => Ok(()),
    }
}

/// 启动 Codex 前准备好代理入口，返回要带的环境变量。
pub fn launch_env(app_dir: &Path) -> anyhow::Result<(&'static str, String)> {
    let dir = proxy_dir();
    let mut config = load_config(&dir).filter(|config| config.active).context("虚拟账号没有打开")?;
    let entry = dir.join(entry_name());
    // 用户自己指定过内核就用那个，否则用应用自带的。
    let real_cli = std::env::var_os(CLI_PATH_ENV)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file() && *path != entry)
        .or_else(|| app_kernel(app_dir))
        .context("没有找到 Codex 自带的内核程序")?;
    config.real_cli = Some(real_cli);
    save_config(&dir, &config)?;
    install_entry(&std::env::current_exe()?, &entry)?;
    Ok((CLI_PATH_ENV, entry.to_string_lossy().into_owned()))
}

/// 应用自带的内核。必须和界面同一个版本：旧版桌面端放在用户目录的那份副本，新版不再更新，只在别处都没有时用。
fn app_kernel(app_dir: &Path) -> Option<PathBuf> {
    // Windows 商店版传进来的可能是包的根目录，程序在下面的 `app` 里。
    let nested = app_dir.join("app");
    crate::app_paths::find_bundled_codex_cli(app_dir)
        .or_else(|| crate::app_paths::find_bundled_codex_cli(&nested))
        .or_else(|| {
            // 商店目录有系统保护，在应用外面可能看不到也执行不了；代理由桌面端在应用包里拉起，那时能执行。
            // 传入包根目录（未带 `app` 子目录）时，Windows Store 版实际结构为 `<pkg>\app\resources\codex.exe`，
            // 不能直接拼 `<pkg>\resources\codex.exe`（否则包上下文里找不到内核、登录代理启动即失败）。
            let in_app_subdir = app_dir
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("app"));
            let base = if in_app_subdir {
                app_dir.to_path_buf()
            } else if crate::app_paths::is_windows_store_cli_path(&app_dir.to_string_lossy()) {
                nested.clone()
            } else {
                crate::app_paths::build_codex_executable(app_dir)
                    .parent()?
                    .to_path_buf()
            };
            let kernel = base.join("resources").join("codex.exe");
            crate::app_paths::is_windows_store_cli_path(&kernel.to_string_lossy()).then_some(kernel)
        })
        .or_else(|| crate::remote_control::sidecar::resolve_codex_cli(Some(app_dir)))
}

/// 代理入口就是本程序的另一个名字：Unix 用软链接；Windows 建软链接要管理员权限，用硬链接，跨盘时复制。
pub(crate) fn install_entry(program: &Path, entry: &Path) -> anyhow::Result<()> {
    let program = program.canonicalize().unwrap_or_else(|_| program.to_path_buf());
    #[cfg(unix)]
    {
        if std::fs::read_link(entry).is_ok_and(|target| target == program) {
            return Ok(());
        }
        // 先建临时链接再改名，任何时刻入口都是完整可用的。
        let temp = entry.with_extension(format!("tmp-{}", std::process::id()));
        let _ = std::fs::remove_file(&temp);
        std::os::unix::fs::symlink(&program, &temp)?;
        std::fs::rename(&temp, entry).context("更新登录代理入口失败")
    }
    #[cfg(not(unix))]
    {
        install_entry_by_replace(&program, entry)
    }
}

#[cfg(any(not(unix), test))]
fn cleanup_stale_backup_entries(entry: &Path) {
    let Some(dir) = entry.parent() else {
        return;
    };
    let stem = entry
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("codex");
    let prefix = format!("{stem}.old");
    if let Ok(entries) = std::fs::read_dir(dir) {
        for item in entries.flatten() {
            let path = item.path();
            if path == entry {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.eq_ignore_ascii_case(&prefix)
                || name
                    .get(..prefix.len() + 1)
                    .is_some_and(|head| head.eq_ignore_ascii_case(&format!("{prefix}.")))
            {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

#[cfg(any(not(unix), test))]
fn unique_backup_entry_path(entry: &Path) -> PathBuf {
    let stem = entry
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("codex");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let dir = entry.parent().unwrap_or_else(|| Path::new("."));
    for attempt in 0u32..32 {
        let candidate = if attempt == 0 {
            dir.join(format!("{stem}.old.{pid}.{nanos}"))
        } else {
            dir.join(format!("{stem}.old.{pid}.{nanos}.{attempt}"))
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    entry.with_extension("old")
}

#[cfg(any(not(unix), test))]
fn install_entry_by_replace(program: &Path, entry: &Path) -> anyhow::Result<()> {
    let same = |a: &Path, b: &Path| -> Option<bool> {
        let (a, b) = (std::fs::metadata(a).ok()?, std::fs::metadata(b).ok()?);
        Some(a.len() == b.len() && a.modified().ok()? == b.modified().ok()?)
    };
    cleanup_stale_backup_entries(entry);
    if same(program, entry) == Some(true) {
        return Ok(());
    }
    // 旧入口可能正被还没退出的 Codex 占用：先改名到唯一备份路径让开，避免上一次残留且被占用的
    // 固定 `codex.old` 导致 rename 失败、连带丢掉全部虚拟账号启动环境变量。
    let backup = unique_backup_entry_path(entry);
    let moved_old = if entry.exists() {
        std::fs::rename(entry, &backup).context("旧的登录代理入口正在使用")?;
        true
    } else {
        false
    };
    if std::fs::hard_link(program, entry).is_err() {
        if let Err(error) = std::fs::copy(program, entry) {
            if moved_old {
                let _ = std::fs::rename(&backup, entry);
            }
            return Err(error).context("写入登录代理入口失败");
        }
    }
    if moved_old {
        // 如果没人占用就立刻清掉，占用中则留到下次启动时由 cleanup_stale_backup_entries 回收。
        let _ = std::fs::remove_file(&backup);
    }
    Ok(())
}

/// 内核是命令行程序，本程序不是：Windows 上不压住会弹出黑窗口。
fn kernel_command(cli: &Path) -> Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut command = Command::new(cli);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
    }
    command
}

/// 内核认不认 `--mcp-launch-cwd`：老版本不认，带上会直接启动失败。在代理里探测，商店版的内核在应用外面执行不了。
fn supports_launch_cwd_flags(cli: &Path) -> bool {
    let mut command = kernel_command(cli);
    command
        .args(["app-server", "--mcp-launch-cwd", "a", "b", "c", "--help"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.status().is_ok_and(|status| status.success())
}

/// 桌面端识别到自定义内核时不传这几项（工具从 Codex 目录启动，而不是从项目目录），按它原来的样子补上。
fn launch_cwd_args(real_cli: &Path, home: &Path) -> Vec<String> {
    let Some(node_repl) = real_cli
        .ancestors()
        .map(|dir| dir.join("cua_node/bin").join(if cfg!(windows) { "node_repl.exe" } else { "node_repl" }))
        .find(|path| path.is_file())
    else {
        return Vec::new();
    };
    let (node_repl, home) = (node_repl.to_string_lossy().into_owned(), home.to_string_lossy().into_owned());
    let mut args: Vec<String> =
        ["--plugin-mcp-launch-cwd", "unified-computer-use@openai-bundled", "cua_repl", &home].map(String::from).into();
    for server in ["node_repl", "artifact_session"] {
        args.extend(["--mcp-launch-cwd", server, &node_repl, &home].map(String::from));
    }
    args
}

fn proxy_dir_from_path(path: &Path) -> Option<PathBuf> {
    let dir = path.parent()?;
    let dir_name = dir.file_name()?.to_str()?;
    let stem = path.file_stem()?.to_str()?;
    (dir_name.eq_ignore_ascii_case(PROXY_DIR) && stem.eq_ignore_ascii_case("codex"))
        .then(|| dir.to_path_buf())
}

/// 从代理入口被拉起时按代理运行并返回退出码；否则返回 None，按正常程序启动。
pub fn run_if_invoked() -> Option<i32> {
    // `codex` 可能是经 PATH 找到的，argv[0] 不带目录，要看可执行文件的位置；
    // Linux 的 current_exe 会解开链接，再看 argv[0]。Windows 下路径大小写可能变化，按 ASCII 不区分大小写匹配。
    let dir = [std::env::current_exe().ok(), std::env::args_os().next().map(PathBuf::from)]
        .into_iter()
        .flatten()
        .find_map(|path| proxy_dir_from_path(&path))?;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    Some(match run(&dir, args) {
        Ok(code) => code,
        Err(error) => {
            log(&dir, &format!("代理退出：{error:#}"));
            eprintln!("Codex++ 登录代理退出：{error:#}");
            1
        }
    })
}

fn log(dir: &Path, message: &str) {
    let path = dir.join(LOG_FILE);
    // 只留最近一段，够排查就行。
    let append = std::fs::metadata(&path).is_ok_and(|meta| meta.len() < 64 * 1024);
    let file = std::fs::OpenOptions::new().create(true).write(true).append(append).truncate(!append).open(path);
    if let Ok(mut file) = file {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        let _ = writeln!(file, "{now} {} {message}", std::process::id());
    }
}

/// 经标准输入输出对话的 `app-server` 才登录；监听套接字、查询版本之类的调用只转发。
fn is_stdio_app_server(args: &[String]) -> bool {
    let Some(position) = args.iter().position(|arg| arg == "app-server") else {
        return false;
    };
    let rest = &args[position + 1..];
    let listens_elsewhere = rest.iter().enumerate().any(|(index, arg)| {
        arg.strip_prefix("--listen=")
            .or_else(|| (arg == "--listen").then(|| rest.get(index + 1).map_or("", String::as_str)))
            .is_some_and(|target| !target.starts_with("stdio"))
    });
    // 启动阶段的单次命令（读启动配置、企业登录）和 `daemon` / `proxy` 等子命令都不是正式对话。
    let one_shot = rest.iter().any(|arg| {
        arg == "--startup-oauth" || arg == "--print-startup-config" || arg == "--startup-sign-out" || arg == "--help"
    });
    let subcommand = rest.first().is_some_and(|arg| !arg.starts_with('-'));
    !listens_elsewhere && !one_shot && !subcommand
}

/// 运行期自愈内核路径：外部探测 WindowsApps 时若因 ACL 误记成 `<pkg>\resources\codex.exe`（缺少 `app`）
/// 或内核升级换了子目录，在包上下文内真正启动前自动探测正确位置。
fn resolve_runtime_cli(recorded: &Path) -> PathBuf {
    if recorded.is_file() {
        return recorded.to_path_buf();
    }
    let mut candidates = Vec::new();
    if let Some(resources_dir) = recorded.parent() {
        let exe_name = recorded
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new(entry_name()));
        candidates.push(resources_dir.join("codex-cli").join("bin").join(exe_name));
        if let Some(root) = resources_dir.parent() {
            candidates.push(root.join("app").join("resources").join(exe_name));
            candidates.push(
                root.join("app")
                    .join("resources")
                    .join("codex-cli")
                    .join("bin")
                    .join(exe_name),
            );
        }
    }
    if let Some(found) = candidates.into_iter().find(|path| path.is_file()) {
        return found;
    }
    if let Some(managed) = crate::app_paths::find_desktop_managed_codex_cli() {
        return managed;
    }
    recorded.to_path_buf()
}

fn run(dir: &Path, args: Vec<std::ffi::OsString>) -> anyhow::Result<i32> {
    let config = load_config(dir).context("读取登录代理配置失败")?;
    let recorded_cli = config.real_cli.clone().context("没有记录 Codex 内核的位置")?;
    let real_cli = resolve_runtime_cli(&recorded_cli);
    let mut command = kernel_command(&real_cli);
    restore_native_env(&mut command, dir, &real_cli);

    let text_args: Vec<String> = args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
    let home = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map_or_else(|| config.home.clone(), PathBuf::from);
    let mut child_args = Vec::new();
    let overrides = (is_stdio_app_server(&text_args) && config.active)
        .then(|| login_overrides(&std::fs::read_to_string(home.join("config.toml")).unwrap_or_default()))
        .flatten();
    if let Some(overrides) = &overrides {
        for value in overrides {
            child_args.push(std::ffi::OsString::from("-c"));
            child_args.push(std::ffi::OsString::from(value));
        }
    }
    child_args.extend(args);
    if is_stdio_app_server(&text_args)
        && !text_args.iter().any(|arg| arg == "--mcp-launch-cwd")
        && supports_launch_cwd_flags(&real_cli)
    {
        child_args.extend(launch_cwd_args(&real_cli, &home).into_iter().map(std::ffi::OsString::from));
    }
    command.args(&child_args);
    if overrides.is_none() {
        return forward(command);
    }
    chatgpt_compat::set_profile(Profile::from_settings(&config.name, &config.username, &config.email));

    #[cfg(target_os = "macos")]
    let mut child = {
        let arg_refs: Vec<&std::ffi::OsStr> = child_args.iter().map(std::ffi::OsString::as_os_str).collect();
        let mut envs = vec![
            (CLI_PATH_ENV.to_string(), String::new()),
            (
                RUNTIME_CLI_PATH_ENV.to_string(),
                real_cli.to_string_lossy().into_owned(),
            ),
        ];
        if let (Some(path), Some(real_dir)) = (std::env::var_os("PATH"), real_cli.parent())
            && let Ok(path) = std::env::join_paths(
                std::env::split_paths(&path)
                    .map(|entry| if entry == dir { real_dir.to_path_buf() } else { entry }),
            )
        {
            envs.push(("PATH".to_string(), path.to_string_lossy().into_owned()));
        }
        crate::disclaimed_spawn::spawn(
            &real_cli,
            &arg_refs,
            &envs,
        )
        .with_context(|| format!("启动 {} 失败", real_cli.display()))?
    };

    #[cfg(not(target_os = "macos"))]
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("启动 {} 失败", real_cli.display()))?;
    let input = child.stdin.take().context("内核没有标准输入")?;
    let output = child.stdout.take().context("内核没有标准输出")?;
    pump(std::io::stdin(), std::io::stdout(), input, output, |message| log(dir, message))?;
    #[cfg(target_os = "macos")]
    {
        Ok(child.wait().unwrap_or(1))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(child
            .wait()
            .context("等待 Codex 内核结束失败")?
            .code()
            .unwrap_or(1))
    }
}

/// 不需要登录时只转发。Unix 直接换成真正的内核，不多留一个进程。
fn forward(mut command: Command) -> anyhow::Result<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec()).context("启动 Codex 内核失败")
    }
    #[cfg(not(unix))]
    {
        Ok(command.status().context("启动 Codex 内核失败")?.code().unwrap_or(1))
    }
}

/// 内核看到的环境和直接启动时一样：不带代理的路径，PATH 里换成真正内核所在的目录。
fn restore_native_env(command: &mut Command, dir: &Path, real_cli: &Path) {
    command.env_remove(CLI_PATH_ENV).env(RUNTIME_CLI_PATH_ENV, real_cli);
    let (Some(path), Some(real_dir)) = (std::env::var_os("PATH"), real_cli.parent()) else {
        return;
    };
    let entries = std::env::split_paths(&path)
        .map(|entry| if entry == dir { real_dir.to_path_buf() } else { entry });
    if let Ok(path) = std::env::join_paths(entries) {
        command.env("PATH", path);
    }
}

/// 只对这次运行生效的配置：后端指到兼容服务，自带凭据的供应商声明成认登录。
/// 当前供应商要用真实登录发模型请求时返回 None，不登录。
fn login_overrides(config: &str) -> Option<Vec<String>> {
    if !crate::chatgpt_compat_apply::config_supports_local_login(config) {
        return None;
    }
    let mut overrides = vec![format!(
        "chatgpt_base_url={}",
        toml_edit::Value::from(crate::chatgpt_compat_apply::backend_url())
    )];
    let providers = crate::chatgpt_compat_apply::providers_with_own_key(config);
    if !providers.is_empty() {
        // 整张表一起给：供应商 id 里可能有点号，拆成 `a.b.c` 会认错层级。
        let mut table = toml_edit::InlineTable::new();
        for provider in providers {
            let mut entry = toml_edit::InlineTable::new();
            entry.insert("requires_openai_auth", true.into());
            table.insert(&provider, entry.into());
        }
        overrides.push(format!("model_providers={table}"));
    }
    Some(overrides)
}

fn login_request() -> Vec<u8> {
    line(&json!({
        "id": LOGIN_REQUEST_ID,
        "method": "account/login/start",
        "params": {
            "type": "chatgptAuthTokens",
            "accessToken": chatgpt_compat::access_token(),
            "chatgptAccountId": chatgpt_compat::ACCOUNT_ID,
            "chatgptPlanType": chatgpt_compat::PLAN,
        }
    }))
}

fn line(value: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(value).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// 单行缓冲超过 256 KiB 后在转发完成时释放，避免偶发大消息永久占住峰值内存。
const PUMP_MESSAGE_SHRINK_THRESHOLD: usize = 256 * 1024;

/// 在界面和内核之间转发，并在握手完成时登录。
///
/// 界面 → 内核：第一条是握手，记下它的 id，之后整块转发。
/// 内核 → 界面：扣住握手应答，先登录，等登录有了结果（成功或失败）再放行；登录请求的应答不给界面看。
/// 内核要求刷新登录时由代理回答：界面不认识这个请求，没人答会一直等。
fn pump(
    client_in: impl Read + Send + 'static,
    client_out: impl Write + Send + 'static,
    kernel_in: impl Write + Send + 'static,
    kernel_out: impl Read,
    log: impl Fn(&str),
) -> anyhow::Result<()> {
    let kernel_in = Arc::new(Mutex::new(Some(kernel_in)));
    let client_out = Arc::new(Mutex::new(client_out));
    let handshake: Arc<Mutex<Option<Value>>> = Arc::default();
    let send = |bytes: &[u8]| -> std::io::Result<()> {
        let mut kernel = kernel_in.lock().unwrap_or_else(|error| error.into_inner());
        match kernel.as_mut() {
            Some(kernel) => kernel.write_all(bytes).and_then(|()| kernel.flush()),
            None => Err(std::io::ErrorKind::BrokenPipe.into()),
        }
    };
    let send_client = {
        let client_out = client_out.clone();
        move |bytes: &[u8]| -> std::io::Result<()> {
            let mut out = client_out.lock().unwrap_or_else(|error| error.into_inner());
            out.write_all(bytes).and_then(|()| out.flush())
        }
    };

    std::thread::spawn({
        let (kernel_in, handshake, client_out) = (kernel_in.clone(), handshake.clone(), client_out.clone());
        move || {
            let mut client = BufReader::with_capacity(64 * 1024, client_in);
            let mut seen_handshake = false;
            // 一条消息写完才放开锁，代理自己发的请求不会插进别的消息中间。
            let mut message = Vec::new();
            loop {
                message.clear();
                if !matches!(client.read_until(b'\n', &mut message), Ok(read) if read > 0) {
                    break;
                }
                let maybe_logout = message.len() < 4096
                    && message.windows(LOGOUT_METHOD.len()).any(|part| part == LOGOUT_METHOD.as_bytes());
                if (!seen_handshake || maybe_logout)
                    && let Ok(value) = serde_json::from_slice::<Value>(&message)
                {
                    if !seen_handshake && value["method"] == "initialize" {
                        seen_handshake = true;
                        *handshake.lock().unwrap_or_else(|error| error.into_inner()) = value.get("id").cloned();
                    } else if value["method"] == LOGOUT_METHOD && value.get("id").is_some() {
                        // 虚拟账号由 Codex++ 内存托管：拦截原生 account/logout 并返回明确切换指引，
                        // 避免内核丢弃内存 token 后又在刷新或重启时被重新登回虚拟账号。
                        let reply = line(&json!({
                            "id": value["id"],
                            "error": {
                                "code": -32000,
                                "message": MANAGED_LOGOUT_MESSAGE,
                            }
                        }));
                        let mut out = client_out.lock().unwrap_or_else(|error| error.into_inner());
                        if out.write_all(&reply).and_then(|()| out.flush()).is_err() {
                            break;
                        }
                        continue;
                    }
                }
                let mut kernel = kernel_in.lock().unwrap_or_else(|error| error.into_inner());
                let Some(kernel) = kernel.as_mut() else { break };
                if kernel.write_all(&message).and_then(|()| kernel.flush()).is_err() {
                    break;
                }
                if message.capacity() > PUMP_MESSAGE_SHRINK_THRESHOLD {
                    message = Vec::new();
                }
            }
            // 界面关了：关掉内核的输入，内核收到后自己退出。
            kernel_in.lock().unwrap_or_else(|error| error.into_inner()).take();
        }
    });

    let mut kernel = BufReader::with_capacity(64 * 1024, kernel_out);
    let mut held: Option<Vec<u8>> = None;
    let mut finished = false;
    let mut message = Vec::new();
    loop {
        message.clear();
        if kernel.read_until(b'\n', &mut message)? == 0 {
            break;
        }
        // 登录完成后只有刷新请求要拦，它很短；长消息直接转发，不解析。
        let inspect = !finished
            || (message.len() < 4096
                && message.windows(REFRESH_METHOD.len()).any(|part| part == REFRESH_METHOD.as_bytes()));
        if inspect && let Ok(value) = serde_json::from_slice::<Value>(&message) {
            if value["method"] == REFRESH_METHOD && value.get("id").is_some() {
                send(&line(&json!({
                    "id": value["id"],
                    "result": {
                        "accessToken": chatgpt_compat::access_token(),
                        "chatgptAccountId": chatgpt_compat::ACCOUNT_ID,
                        "chatgptPlanType": chatgpt_compat::PLAN,
                    }
                })))?;
                continue;
            }
            if !finished && value.get("method").is_none() {
                if value["id"] == LOGIN_REQUEST_ID {
                    finished = true;
                    match value.get("error") {
                        Some(error) => log(&format!("登录虚拟账号失败，按不登录继续：{error}")),
                        None => log("已登录虚拟账号"),
                    }
                    if let Some(held) = held.take() {
                        send_client(&held)?;
                    }
                    continue;
                }
                let is_handshake = held.is_none()
                    && handshake
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .as_ref()
                        .is_some_and(|id| value.get("id") == Some(id));
                if is_handshake {
                    if value.get("error").is_none() && send(&login_request()).is_ok() {
                        held = Some(std::mem::take(&mut message));
                        continue;
                    }
                    finished = true;
                }
            }
        }
        send_client(&message)?;
        if message.capacity() > PUMP_MESSAGE_SHRINK_THRESHOLD {
            message = Vec::new();
        }
    }
    if let Some(held) = held {
        send_client(&held)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn only_stdio_conversations_log_in() {
        assert!(is_stdio_app_server(&args("-c features.x=true app-server --analytics-default-enabled -c a=b")));
        assert!(is_stdio_app_server(&args("app-server --listen stdio://")));
        for text in [
            "--version",
            "exec app",
            "app-server --listen unix://",
            "app-server --listen=ws://127.0.0.1:1",
            "app-server daemon version",
            "app-server --analytics-default-enabled --startup-oauth --startup-client-info {}",
            "app-server --print-startup-config",
        ] {
            assert!(!is_stdio_app_server(&args(text)), "{text}");
        }
    }

    #[test]
    fn overrides_declare_login_only_for_providers_with_their_own_key() {
        let config = r#"
model_provider = "my.relay"
[model_providers."my.relay"]
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-x"
[model_providers.other]
env_key = "OTHER_KEY"
[model_providers.borrowed]
base_url = "https://borrowed.example/v1"
"#;
        let overrides = login_overrides(config).unwrap();
        assert!(overrides[0].starts_with("chatgpt_base_url=\"https://localhost:"), "{overrides:?}");
        // 供应商 id 里的点号不能被当成层级。
        let parsed: toml::Value = toml::from_str(&overrides[1]).unwrap();
        let providers = parsed["model_providers"].as_table().unwrap();
        assert_eq!(providers.len(), 2, "{overrides:?}");
        assert_eq!(providers["my.relay"]["requires_openai_auth"].as_bool(), Some(true));
        assert!(!providers.contains_key("borrowed"));
        assert!(!overrides.join(" ").contains("sk-x"), "命令行里不能出现用户的 Key");
    }

    #[test]
    fn official_provider_is_never_logged_in_virtually() {
        assert_eq!(login_overrides(""), None);
        assert_eq!(login_overrides("model_provider = \"openai\""), None);
        assert_eq!(
            login_overrides("model_provider = \"a\"\n[model_providers.a]\nrequires_openai_auth = true\n"),
            None
        );
    }

    /// 起一个假内核跟 [`pump`] 对话。返回（界面侧写端，界面侧读端，内核侧读端，内核侧写端）。
    struct Harness {
        client_in: Option<std::io::PipeWriter>,
        client_out: BufReader<std::io::PipeReader>,
        kernel_in: BufReader<std::io::PipeReader>,
        kernel_out: Option<std::io::PipeWriter>,
        pump: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
    }

    impl Harness {
        fn start() -> Self {
            let (client_reader, client_in) = std::io::pipe().unwrap();
            let (client_out, client_writer) = std::io::pipe().unwrap();
            let (kernel_in, kernel_writer) = std::io::pipe().unwrap();
            let (kernel_reader, kernel_out) = std::io::pipe().unwrap();
            let pump = std::thread::spawn(move || {
                super::pump(client_reader, client_writer, kernel_writer, kernel_reader, |_| {})
            });
            Self {
                client_in: Some(client_in),
                client_out: BufReader::new(client_out),
                kernel_in: BufReader::new(kernel_in),
                kernel_out: Some(kernel_out),
                pump: Some(pump),
            }
        }
        fn client_sends(&mut self, value: Value) {
            self.client_in.as_mut().unwrap().write_all(&line(&value)).unwrap();
        }
        fn kernel_sends(&mut self, value: Value) {
            self.kernel_out.as_mut().unwrap().write_all(&line(&value)).unwrap();
        }
        fn kernel_gets(&mut self) -> Value {
            read_json(&mut self.kernel_in)
        }
        fn client_gets(&mut self) -> Value {
            read_json(&mut self.client_out)
        }
        fn handshake(&mut self) -> Value {
            self.client_sends(json!({"id": "init", "method": "initialize", "params": {}}));
            assert_eq!(self.kernel_gets()["method"], "initialize");
            self.kernel_sends(json!({"id": "init", "result": {"userAgent": "x"}}));
            self.kernel_gets()
        }
    }

    fn read_json(reader: &mut impl BufRead) -> Value {
        let mut text = String::new();
        reader.read_line(&mut text).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn finds_the_kernel_of_the_running_app() {
        let temp = tempfile::tempdir().unwrap();
        let kernel = temp.path().join("app/resources/codex.exe");
        std::fs::create_dir_all(kernel.parent().unwrap()).unwrap();
        std::fs::write(&kernel, "").unwrap();
        // 包的根目录和里面的 app 目录都认。
        assert_eq!(app_kernel(temp.path()), Some(kernel.clone()));
        assert_eq!(app_kernel(&temp.path().join("app")), Some(kernel));

        // 商店目录看不到文件时按固定位置给出，不当成没有。
        let store = temp.path().join("x\\WindowsApps\\OpenAI.Codex_1_x64__p/app");
        let guess = app_kernel(&store).unwrap();
        assert!(guess.ends_with("resources/codex.exe"), "{}", guess.display());
    }

    #[test]
    fn logs_in_before_the_window_sees_the_handshake() {
        let mut talk = Harness::start();
        let login = talk.handshake();
        assert_eq!(login["method"], "account/login/start");
        assert_eq!(login["params"]["type"], "chatgptAuthTokens");
        assert_eq!(login["params"]["chatgptAccountId"], chatgpt_compat::ACCOUNT_ID);
        // 登录期间内核发的通知照常给界面；握手应答排在登录之后。
        talk.kernel_sends(json!({"method": "account/updated", "params": {}}));
        assert_eq!(talk.client_gets()["method"], "account/updated");
        talk.kernel_sends(json!({"id": LOGIN_REQUEST_ID, "result": {"type": "chatgptAuthTokens"}}));
        assert_eq!(talk.client_gets()["id"], "init", "界面只该看到握手应答，看不到登录应答");
        // 之后原样转发。
        talk.client_sends(json!({"id": 1, "method": "thread/list"}));
        assert_eq!(talk.kernel_gets()["method"], "thread/list");
        talk.kernel_sends(json!({"id": 1, "result": []}));
        assert_eq!(talk.client_gets()["id"], 1);
    }

    #[test]
    fn a_kernel_that_refuses_the_login_still_starts() {
        let mut talk = Harness::start();
        talk.handshake();
        talk.kernel_sends(json!({"id": LOGIN_REQUEST_ID, "error": {"code": -32600, "message": "unknown variant"}}));
        assert_eq!(talk.client_gets()["id"], "init");
    }

    #[test]
    fn answers_token_refresh_itself_and_never_forwards_it() {
        let mut talk = Harness::start();
        talk.handshake();
        talk.kernel_sends(json!({"id": LOGIN_REQUEST_ID, "result": {}}));
        talk.client_gets();
        talk.kernel_sends(json!({"id": 7, "method": REFRESH_METHOD, "params": {"reason": "unauthorized"}}));
        let reply = talk.kernel_gets();
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["result"]["chatgptAccountId"], chatgpt_compat::ACCOUNT_ID);
        // 正文里提到这个方法名的普通消息不受影响。
        talk.kernel_sends(json!({"method": "item/completed", "params": {"text": REFRESH_METHOD}}));
        assert_eq!(talk.client_gets()["method"], "item/completed");
    }

    #[test]
    fn rejects_native_logout_with_guidance_while_virtual_login_is_active() {
        let mut talk = Harness::start();
        talk.handshake();
        talk.kernel_sends(json!({"id": LOGIN_REQUEST_ID, "result": {}}));
        talk.client_gets();
        talk.client_sends(json!({"id": 99, "method": LOGOUT_METHOD, "params": {}}));
        let reply = talk.client_gets();
        assert_eq!(reply["id"], 99);
        assert_eq!(reply["error"]["code"], -32000);
        assert!(reply["error"]["message"].as_str().unwrap_or("").contains("Codex 登录身份"));
        // 后续普通请求仍正常转发给内核。
        talk.client_sends(json!({"id": 100, "method": "thread/list"}));
        assert_eq!(talk.kernel_gets()["method"], "thread/list");
    }

    #[test]
    fn closing_the_window_closes_the_kernel_and_the_proxy() {
        let mut talk = Harness::start();
        drop(talk.client_in.take());
        let mut rest = String::new();
        talk.kernel_in.read_line(&mut rest).unwrap();
        assert!(rest.is_empty(), "界面关了，内核的输入也要关");
        drop(talk.kernel_out.take());
        talk.pump.take().unwrap().join().unwrap().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn entry_link_follows_the_program_and_is_replaced_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("first"), dir.path().join("second"));
        std::fs::write(&first, "1").unwrap();
        std::fs::write(&second, "2").unwrap();
        let entry = dir.path().join("codex");
        install_entry(&first, &entry).unwrap();
        install_entry(&first, &entry).unwrap();
        assert_eq!(std::fs::read_to_string(&entry).unwrap(), "1");
        install_entry(&second, &entry).unwrap();
        assert_eq!(std::fs::read_to_string(&entry).unwrap(), "2");
    }

    #[test]
    fn kernel_environment_looks_like_a_native_launch() {
        let dir = Path::new("/state/codex-login-proxy");
        let mut command = Command::new("x");
        restore_native_env(&mut command, dir, Path::new("/App/bin/codex"));
        let envs: std::collections::HashMap<_, _> = command.get_envs().collect();
        assert_eq!(envs[std::ffi::OsStr::new(CLI_PATH_ENV)], None);
        assert_eq!(envs[std::ffi::OsStr::new(RUNTIME_CLI_PATH_ENV)].unwrap(), "/App/bin/codex");
    }

    #[test]
    fn windows_install_entry_restores_previous_entry_when_link_and_copy_both_fail() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("codex.exe");
        let missing_program = dir.path().join("missing-program.exe");
        std::fs::write(&entry, "previous-binary").unwrap();

        let err = install_entry_by_replace(&missing_program, &entry);
        assert!(err.is_err(), "源程序不存在时应失败");
        assert_eq!(
            std::fs::read_to_string(&entry).unwrap(),
            "previous-binary",
            "硬链接和复制都失败时必须把旧入口改回来"
        );
        assert!(!entry.with_extension("old").exists(), "旧入口还原后不应残留 .old 文件");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".old"))
            .collect();
        assert!(leftovers.is_empty(), "旧入口还原后不应残留任何 .old 备份：{leftovers:?}");
    }

    #[test]
    fn windows_install_entry_replaces_even_when_stale_old_files_exist() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("codex.exe");
        let program = dir.path().join("CodexPlusPlus.exe");
        std::fs::write(&entry, "v1").unwrap();
        std::fs::write(dir.path().join("codex.old"), "stale-v0").unwrap();
        std::fs::write(&program, "v2-binary-longer").unwrap();

        install_entry_by_replace(&program, &entry).unwrap();
        assert_eq!(std::fs::read_to_string(&entry).unwrap(), "v2-binary-longer");
        assert!(!dir.path().join("codex.old").exists(), "未占用的旧 .old 应被清理");
    }

    #[test]
    fn app_kernel_resolves_windows_store_package_root_to_app_resources() {
        let temp = tempfile::tempdir().unwrap();
        let store_root = temp.path().join("x\\WindowsApps\\OpenAI.Codex_26.1219.0.0_x64__2p2nqsd0c76g0");
        let guess = app_kernel(&store_root).unwrap();
        assert!(
            guess.ends_with("app/resources/codex.exe") || guess.ends_with("app\\resources\\codex.exe"),
            "商店包根目录必须指向 app/resources/codex.exe，实际：{}",
            guess.display()
        );
    }

    #[test]
    fn resolve_runtime_cli_recovers_when_store_root_missed_app_subdir() {
        let temp = tempfile::tempdir().unwrap();
        let pkg_root = temp.path().join("OpenAI.Codex_26.1219.0.0_x64__2p2nqsd0c76g0");
        let real = pkg_root.join("app").join("resources").join("codex.exe");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "exe").unwrap();

        let broken_recorded = pkg_root.join("resources").join("codex.exe");
        assert_eq!(resolve_runtime_cli(&broken_recorded), real);
    }

    #[test]
    fn proxy_dir_from_path_matches_case_insensitively() {
        assert_eq!(
            proxy_dir_from_path(Path::new("/state/codex-login-proxy/codex")),
            Some(PathBuf::from("/state/codex-login-proxy"))
        );
        assert_eq!(
            proxy_dir_from_path(Path::new("/state/Codex-Login-Proxy/CODEX.EXE")),
            Some(PathBuf::from("/state/Codex-Login-Proxy"))
        );
        assert_eq!(proxy_dir_from_path(Path::new("/state/other/codex.exe")), None);
    }
}
