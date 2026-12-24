//! Windows 上「以 MSIX 包上下文启动一个新的 Codex 桌面实例」的启动机制。
//!
//! # 为什么必须留在包上下文里
//!
//! 官方 Windows 版 Codex / ChatGPT 桌面是 MSIX 打包应用，可执行文件位于
//! `…\WindowsApps\OpenAI.Codex_<版本>_x64__<publisher>\app\ChatGPT.exe`。这类进程的
//! 可用性依赖「包身份（package identity）」：包目录 ACL、虚拟化文件/注册表视图，以及
//! 运行时 `GetCurrentPackageFullName` 的返回，都要求进程属于某个已注册包。绕过 AUMID
//! 激活、直接 `CreateProcess` 包内 exe（launcher 现有按路径启动分支）时，新进程没有包
//! 身份：`GetCurrentPackageFullName` 返回 `APPMODEL_ERROR_NO_PACKAGE`(15700)，包目录读取
//! 被 ACL 拒绝（Access denied），实例根本起不来。
//!
//! 多开又不能直接用「AUMID 激活」：`ActivateApplication` 只会把已经存在（或共享用户数据）
//! 的主实例拉到前台，起不出彼此隔离的第二份。所以这里走「包上下文里先起 cmd.exe，再由它
//! 拉起 exe」：`Invoke-CommandInDesktopPackage -PreventBreakaway` 让被创建进程**及其所有
//! 子进程**都带上该 AppId 的包身份，`cmd.exe` 里 `start` 出来的 Codex 因而仍有包身份。
//!
//! # 依赖的是非契约接口
//!
//! `Invoke-CommandInDesktopPackage` 属于 Appx 模块（<https://learn.microsoft.com/powershell/module/appx/invoke-commandindesktoppackage>），
//! 微软文档把它定义为**调试工具**，并列了三条限制：
//! - 新进程**不会**被放进 AppContainer；
//! - 它的令牌「similar to, but not identical to, a real AppId process」；
//! - 「No guarantees are made about the behavior of the created process」「You shouldn't rely
//!   on any specific side-effects of using this command, as they're undefined and subject to
//!   change」。
//!
//! 也就是说它不是受支持的启动契约，Windows 更新后参数或行为都可能变；这条路径只能在实机上
//! 验证，不能当成「确定可用」。因此本模块的定位是：**只负责包上下文这一条路径**，并把
//! 「失败怎么办」交给调用方，形成明确的 fallback 策略：
//! - [`activate_in_package_context`] 失败（命令报错 / 超时 / 非 Windows）→ 调用方退回
//!   [`fallback_direct_launch`]，保留现有按路径启动行为，至少不比现状更差；
//! - 激活成功但 [`wait_for_instance_ready`] 超时 → 同样允许退回按路径启动，但调用方必须先
//!   确认没有别的实例已经占住该调试端口，否则会双开。
//!
//! # 平台约定
//!
//! 包上下文是 MSIX 专有机制，因此 [`activate_in_package_context`] 在非 Windows 平台**返回
//! Err**（而不是等价 no-op）。no-op 会让调用方误判「包上下文激活成功」，把失败推迟到就绪
//! 探测超时之后才暴露。其余函数（wrapper 拼装、就绪探测、按路径兜底启动）都是平台无关的。
//!
//! # 必须实机确认的点（本机 macOS 无法验证）
//!
//! 1. `Invoke-CommandInDesktopPackage` 在目标 Windows 版本上是否存在、是否需要显式导入
//!    Appx 模块、是否要求非提权上下文（文档提到提权时行为不符合预期）；
//! 2. `-Args '/d /c "<wrapper>"'` 里的引号能否被 cmd.exe 逐字收到（尤其路径含空格时）；
//! 3. cmdlet 是否返回带 `Id` 的对象——决定 [`activate_in_package_context`] 返回的 PID 是否
//!    可用；返回 [`UNKNOWN_PROCESS_ID`] 说明没报回；
//! 4. `start /b` 出来的子进程在 cmd.exe 退出后是否继续存活（控制台生命周期）；
//! 5. 含非 ASCII 的路径（中文用户名）在 cmd 按 OEM 代码页解析 .cmd 时会乱码（issue #3709）；
//!    wrapper 现已在首行之后显式执行 `chcp 65001 >nul 2>&1` 切到 UTF-8 代码页，仍需在中文
//!    Windows 实机确认包上下文下的控制台代码页切换生效；
//! 6. 包上下文里拉起的 Codex 是否依赖发起激活的 PowerShell 宿主存活（issue #2764：宿主一直
//!    存活的交互式 shell 能拉起，宿主立刻退出的 Codex++ 拉不起）。主实例兜底因此让宿主活到
//!    调试端口可连，再看 Codex 在宿主退出后是否仍在（诊断日志的 `codex_pids_after`）。
//!    2.1.1 的日志表明另一类失败与宿主无关：主 Codex 已经开着但没带调试端口（回退前后同一批
//!    进程原样存在），新进程拿不到单实例锁直接退出。launcher 现在启动前先识别这种情况
//!    （`main_instances_blocking_debug_launch`）；其余失败靠 wrapper 轨迹与宿主内的
//!    `SEEN_PIDS` 区分「wrapper 没执行 / Codex 没起来 / 起来又退了」。
//! 7. Codex++ 以管理员身份运行时，Codex 继承提权令牌，会被 Chromium 经 explorer 降权重启而
//!    脱离包上下文（issue #2789 的 `elevated:true` + 「出现过 1 个进程、随后 0 个」）。现在提权
//!    时带上 [`DO_NOT_DE_ELEVATE_SWITCH`]；这一推断同样只能靠实机日志确认。
//!
//! 以上任何一条都不要当成已验证；`cargo test` 只覆盖纯函数与 CDP 探测这两块。

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::paths::STATE_DIR_ENV;

/// 包上下文 wrapper 的文件名（写在实例状态目录里）。
pub const WRAPPER_FILE_NAME: &str = "packaged-launch.cmd";

/// 无控制台包上下文启动 helper 的命令行开关（issue #3948）。
///
/// 由 `Invoke-CommandInDesktopPackage` 以 `Codex++` 自身 GUI 子系统二进制拉起，避免
/// `cmd.exe` 在任务栏弹出黑框闪烁；进程读取 UTF-8 JSON 规格并拉起目标后立即退出。
pub const PACKAGED_EXEC_FLAG: &str = "--codex-plus-packaged-exec";

/// 包上下文 helper JSON 规格文件后缀：`packaged-launch-main.cmd` → `packaged-launch-main.exec.json`。
const PACKAGED_EXEC_SPEC_SUFFIX: &str = "exec.json";

/// `Invoke-CommandInDesktopPackage` 没有报回进程 PID 时的返回值。
///
/// 该 cmdlet 的返回值不是文档化契约（见模块头），调用方不能把它当成 Codex 应用进程：
/// 真正的应用进程要用「谁在监听调试端口」去发现（launcher 已有 `capture_debug_listener`）。
pub const UNKNOWN_PROCESS_ID: u32 = 0;

/// 激活命令的整体超时。powershell 正常是秒级返回；卡死说明环境异常，交给 fallback。
///
/// 必须大于 [`HOST_PORT_WAIT_SECS`]：要求 PowerShell 宿主等端口时，它最多多活这么久。
#[cfg(windows)]
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(30);

/// 要求 PowerShell 宿主等待调试端口时的上限（秒），见 [`activation_script`]。
pub const HOST_PORT_WAIT_SECS: u64 = 20;

/// 不能从 Codex++ 进程一路继承给 Codex 的环境变量（issue #2764）。
///
/// AUMID 激活（开始菜单同款）由系统代为创建进程，拿的是用户默认环境；包上下文兜底则是
/// Codex++ → powershell → cmd → Codex 逐级继承，Codex++ 进程环境里的东西会被带进 Codex。
/// 这里只列「会让 Electron 不按桌面应用启动」的运行时开关：
/// - `ELECTRON_RUN_AS_NODE`：exe 退化成 Node，遇到 `--remote-debugging-port` 直接报错退出；
/// - `ELECTRON_NO_ASAR`：关掉 asar 支持，应用包读不出来；
/// - `NODE_OPTIONS`：主进程按它预加载脚本 / 解析 Node 参数，非法值直接退出。
///
/// `CODEX_HOME` / `CODEX_PLUS_STATE_DIR` 等**不**在此列：用户有意设置时，开始菜单启动的
/// Codex 同样看得到它们，清掉反而让两条启动路径不一致。
pub const SCRUBBED_CODEX_ENV_VARS: [&str; 3] =
    ["ELECTRON_RUN_AS_NODE", "ELECTRON_NO_ASAR", "NODE_OPTIONS"];

/// 当前环境里出现了哪些需要清掉的变量。只返回变量名、不读值，供诊断日志使用。
pub fn present_scrubbed_env_vars(is_set: impl Fn(&str) -> bool) -> Vec<&'static str> {
    SCRUBBED_CODEX_ENV_VARS
        .iter()
        .copied()
        .filter(|name| is_set(name))
        .collect()
}

/// wrapper 里清掉 [`SCRUBBED_CODEX_ENV_VARS`]：不管 cmd 从哪条链继承了环境，
/// `start` 出来的 Codex 都拿不到这些开关。`set "X="` 在 cmd 里就是删除变量。
fn push_env_scrub_lines(script: &mut String) {
    for name in SCRUBBED_CODEX_ENV_VARS {
        script.push_str(&format!("set \"{name}=\"\r\n"));
    }
}

/// wrapper 里给 Codex 设 `NO_PROXY`（issue #3131）：包上下文里的 Codex 读的是 MSIX 包视图的
/// WinINET 代理，那里残留的失效代理会把发往本地网关的请求也拦走。值见
/// [`crate::proxy::codex_launch_no_proxy`]（保留用户原有排除项，补上回环地址）。
///
/// cmd 的环境变量名不分大小写，`NO_PROXY` 与 `no_proxy` 是同一个，设一次即可。`%` 写成
/// `%%`；带双引号或换行的条目没法安全放进 `set "..."`，直接丢掉（正常的主机名 / 网段不会有）。
fn sanitize_no_proxy_value(no_proxy: &str) -> String {
    no_proxy
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty() && !entry.contains(['"', '\r', '\n', '\0']))
        .collect::<Vec<_>>()
        .join(",")
}

fn push_no_proxy_line(script: &mut String, no_proxy: &str) {
    let value = sanitize_no_proxy_value(no_proxy).replace('%', "%%");
    if !value.is_empty() {
        script.push_str(&format!("set \"NO_PROXY={value}\"\r\n"));
    }
}

/// 将额外启动环境变量（例如 `CODEX_APP_SERVER_FORCE_CLI=1`，#3435）安全写入 `.cmd` wrapper。
fn push_extra_env_lines(script: &mut String, extra_env: &[(&str, String)]) -> anyhow::Result<()> {
    for (key, value) in extra_env {
        let valid_key = !key.is_empty()
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if !valid_key {
            bail!("非法启动环境变量名：{key}");
        }
        if value.contains(['"', '\r', '\n', '\0']) {
            bail!("启动环境变量 {key} 的值包含无法写入脚本的字符");
        }
        let escaped = value.replace('%', "%%");
        script.push_str(&format!("set \"{key}={escaped}\"\r\n"));
    }
    Ok(())
}

/// Chromium「提权启动时自动降权重启」的豁免开关（issue #2789 #2764）。
///
/// Chromium 在 Windows 上发现浏览器进程以「拆分令牌的提权部分」运行（UAC 开启、管理员
/// 「以管理员身份运行」）时，会经 `base::win::RunDeElevated` 由 explorer 以普通权限重新
/// 拉起自己并让当前进程退出，重启出来的进程带上本开关防止循环（`chrome_main_delegate.cc`
/// 的 `MaybeAutoDeElevate`，开关定义在 `chrome/common/chrome_switches.h` 的
/// `kDoNotDeElevateOnLaunch`）。Codex 的 Windows 版基于含 chrome 层的 Chromium 外壳，
/// 主进程 JS 也在读这个开关（`hasDoNotDeElevateSwitch`），说明这条逻辑在 Codex 里生效。
///
/// 对 Codex++ 的影响：Codex++ 被以管理员身份运行时，包上下文 wrapper 拉起的 Codex 继承
/// 提权令牌，Chromium 随即经 explorer 降权重启——重启出来的进程不再处于 MSIX 包上下文
/// （没有包身份），也拿不到 wrapper 设置的环境；表现就是「出现过 1 个 Codex 进程，随后
/// 一个不剩、调试端口始终不监听」。所以 Codex++ 提权时显式带上本开关，让 Codex 留在
/// 包上下文里启动（与 Codex++ 同权限）。未提权时 Chromium 本来就不会降权，不加。
pub const DO_NOT_DE_ELEVATE_SWITCH: &str = "--do-not-de-elevate";

/// 打包版主实例的启动附加参数：Codex++ 提权运行时补上 [`DO_NOT_DE_ELEVATE_SWITCH`]
/// （纯函数）。用户自己已经写了该开关时不重复添加；未提权时原样返回。
pub fn packaged_launch_extra_args(extra_args: &[String], elevated: bool) -> Vec<String> {
    let mut args = extra_args.to_vec();
    let already_present = args.iter().any(|arg| {
        arg.trim()
            .split('=')
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(DO_NOT_DE_ELEVATE_SWITCH))
    });
    if elevated && !already_present {
        args.push(DO_NOT_DE_ELEVATE_SWITCH.to_string());
    }
    args
}

/// `IApplicationActivationManager::ActivateApplication` 的调用上限（issue #2795）。
///
/// 正常几秒内返回。#2795 的日志停在 `launch_codex` 阶段十几分钟没有下文，同时任务管理器里
/// 有一个「已挂起」、内存 0.1 MB 的 Codex 进程——激活调用原先没有超时，一旦卡住 Codex++
/// 就一直停在「启动 Codex」、没有任何报错。超过上限即放弃本次激活并给出提示。
pub const AUMID_ACTIVATION_CALL_TIMEOUT: Duration = Duration::from_secs(20);

/// AUMID 激活调用超时（见 [`AUMID_ACTIVATION_CALL_TIMEOUT`]），供调用方 `downcast_ref` 区分。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AumidActivationTimedOut {
    pub seconds: u64,
}

impl std::fmt::Display for AumidActivationTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Windows 激活 Codex（ActivateApplication）{} 秒内没有返回",
            self.seconds
        )
    }
}

impl std::error::Error for AumidActivationTimedOut {}

/// AUMID 激活调用超时后给用户看的提示（纯函数）。
pub fn aumid_activation_timed_out_message(seconds: u64, executable_name: &str) -> String {
    format!(
        "启动 Codex 失败：Windows 激活 Codex {seconds} 秒内没有返回。\
         可能是系统里残留了「已挂起」的 Codex 进程（任务管理器「进程」页里 ChatGPT / Codex \
         状态显示为已挂起、内存只有零点几 MB）。请在任务管理器「详细信息」页结束所有 \
         {executable_name} 进程（或注销 / 重启电脑）后，再点「启动 Codex」。"
    )
}

/// CDP 就绪轮询间隔。
const READY_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// 包上下文启动的结果。
///
/// 本模块不持有全局状态，字段由调用方组装/读取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagedContextLaunch {
    /// 实际使用的 AUMID（`<PackageFamilyName>!<AppId>`）。
    pub app_user_model_id: String,
    /// 写在实例目录里的 wrapper 脚本路径。
    pub wrapper_path: PathBuf,
    /// 激活时 cmdlet 报回的 PID；报不回来时是 `Some`/`None` 由调用方决定如何填，
    /// 见 [`PackagedContextLaunch::known_process_id`] 与 [`UNKNOWN_PROCESS_ID`]。
    pub process_id: Option<u32>,
}

impl PackagedContextLaunch {
    /// 只有拿到真实 PID 时才返回 `Some`：用于过滤 cmdlet 未报回时的哨兵值。
    pub fn known_process_id(&self) -> Option<u32> {
        self.process_id.filter(|id| *id != UNKNOWN_PROCESS_ID)
    }
}

/// 拆出 AUMID 里的 PackageFamilyName 与 Application Id。
///
/// AUMID 的形状是 `<PackageFamilyName>!<AppId>`（见 `app_paths::packaged_app_user_model_id`）。
/// 这里只做形状校验，不查系统里的注册状态——「包是否已注册」由调用方在解析 AUMID 时确认
/// （`app_paths::packaged_app_user_model_id` 会查 `GetPackagesByPackageFamily`，拿未注册包的
/// AUMID 去激活会报 0x80073CF1，见 issue #2140）。
pub fn split_app_user_model_id(app_user_model_id: &str) -> anyhow::Result<(String, String)> {
    let trimmed = app_user_model_id.trim();
    let Some((package_family_name, app_id)) = trimmed.split_once('!') else {
        bail!("AUMID 缺少 `!` 分隔符（期望 `<PackageFamilyName>!<AppId>`）：{trimmed}");
    };
    if package_family_name.is_empty() || app_id.is_empty() || app_id.contains('!') {
        bail!("AUMID 形状不合法（期望 `<PackageFamilyName>!<AppId>`）：{trimmed}");
    }
    Ok((package_family_name.to_string(), app_id.to_string()))
}

/// 挑选 wrapper 要用的回环调试端口。
///
/// 顺序（与 `ports::select_packaged_codex_debug_port` 的判据一致：能绑定，或该端口上已经是
/// Codex 自己的 CDP 端点）：
/// 1. `preferred` 非 0 且可用 → 用它。调用方的选择是权威的，脚本端口必须与调用方注入的端口
///    一致，否则注入会打到别的端口上；
/// 2. 否则按 `known_ports` 顺序取第一个可用端口；
/// 3. 再否则让系统分配一个空闲回环端口。
///
/// 返回 `None` 只代表连系统分配都失败（正常情况下不会发生）。
pub fn select_debug_port(preferred: u16, known_ports: &[u16]) -> Option<u16> {
    select_debug_port_with(
        preferred,
        known_ports,
        crate::ports::can_bind_loopback_port,
        crate::cdp::endpoint_available,
        crate::ports::find_available_loopback_port,
    )
}

/// [`select_debug_port`] 的核心。探测函数以闭包注入，便于在 macOS 上确定性地单测
/// （与 `ports::select_packaged_codex_debug_port_with` 同一风格），也避免测试真的占端口。
fn select_debug_port_with(
    preferred: u16,
    known_ports: &[u16],
    can_bind: impl Fn(u16) -> bool,
    is_existing_cdp: impl Fn(u16) -> bool,
    find_available: impl Fn() -> u16,
) -> Option<u16> {
    if preferred != 0 && (can_bind(preferred) || is_existing_cdp(preferred)) {
        return Some(preferred);
    }
    for port in known_ports.iter().copied() {
        if port == 0 || port == preferred {
            continue;
        }
        if can_bind(port) {
            return Some(port);
        }
    }
    let fallback = find_available();
    (fallback != 0).then_some(fallback)
}

/// 生成包上下文 wrapper 脚本内容（纯函数，可在 macOS 上单测）。
///
/// 脚本由 `cmd.exe /d /c "<wrapper>"` 在包上下文里执行，负责：
/// 1. 设置实例环境变量 `CODEX_HOME` / `CODEX_SQLITE_HOME` / `CODEX_PLUS_STATE_DIR` /
///    `CODEX_PLUS_MULTI_INSTANCE=1`（与多开 worker 的实例身份一致，见 `paths::STATE_DIR_ENV`）；
/// 2. `start "" /b "<exe>"` 拉起包内 exe，并带上调试端口与实例用户数据目录。
///
/// 只有路径与端口会进脚本，不放任何凭据；脚本一律 CRLF——`.cmd` 用 LF 时 cmd.exe 的行为
/// 不可靠（尤其 `start` 一行）。
///
/// `known_ports` 的语义见 [`select_debug_port`]。注意调用方若需要知道实际端口，应先用
/// [`select_debug_port`] 算好再传进来（本函数内部会重新校验一次，极端竞争下可能改选，
/// 那时脚本内的端口才是权威）。
pub fn build_wrapper_script(
    state_dir: &Path,
    executable: &Path,
    codex_home: &Path,
    sqlite_home: &Path,
    user_data_dir: &Path,
    debug_port: u16,
    known_ports: &[u16],
) -> anyhow::Result<String> {
    let port = select_debug_port(debug_port, known_ports).ok_or_else(|| {
        anyhow::anyhow!("找不到可用的回环调试端口（请求 {debug_port}，候选 {known_ports:?}）")
    })?;

    build_wrapper_script_for_port(
        state_dir,
        executable,
        codex_home,
        sqlite_home,
        user_data_dir,
        port,
    )
}

fn build_wrapper_script_for_port(
    state_dir: &Path,
    executable: &Path,
    codex_home: &Path,
    sqlite_home: &Path,
    user_data_dir: &Path,
    port: u16,
) -> anyhow::Result<String> {
    build_wrapper_script_for_port_with_env(
        state_dir,
        executable,
        codex_home,
        sqlite_home,
        user_data_dir,
        port,
        &[],
    )
}

fn build_wrapper_script_for_port_with_env(
    state_dir: &Path,
    executable: &Path,
    codex_home: &Path,
    sqlite_home: &Path,
    user_data_dir: &Path,
    port: u16,
    extra_env: &[(&str, String)],
) -> anyhow::Result<String> {
    build_wrapper_script_for_port_with_args_and_env(
        state_dir,
        executable,
        codex_home,
        sqlite_home,
        user_data_dir,
        port,
        &[],
        extra_env,
    )
}

fn is_wrapper_managed_flag(arg: &str) -> bool {
    let trimmed = arg.trim();
    trimmed.starts_with("--remote-debugging-port")
        || trimmed.starts_with("--remote-allow-origins")
        || trimmed.starts_with("--user-data-dir")
}

fn filtered_wrapper_extra_args(extra_args: &[String]) -> Vec<String> {
    let mut forwarded = Vec::new();
    let mut skip_next = false;
    for arg in extra_args {
        if skip_next {
            skip_next = false;
            continue;
        }
        let trimmed = arg.trim();
        if trimmed == "--user-data-dir"
            || trimmed == "--remote-debugging-port"
            || trimmed == "--remote-allow-origins"
        {
            skip_next = true;
            continue;
        }
        if is_wrapper_managed_flag(trimmed) {
            continue;
        }
        forwarded.push(trimmed.to_string());
    }
    forwarded
}

/// 供 `--codex-plus-packaged-exec <spec.json>` 读取的包上下文启动规格（issue #3948）。
///
/// 只含路径、参数与非凭据启动环境变量，UTF-8 编码，彻底绕开 `cmd.exe` 控制台弹窗与
/// OEM 代码页转码问题。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackagedExecSpec {
    /// 要在 MSIX 包上下文中拉起的目标可执行文件（例如 `ChatGPT.exe`）。
    pub executable: PathBuf,
    /// 传给目标进程的命令行参数（原样直传，不经 `cmd.exe` 二次解析）。
    #[serde(default)]
    pub args: Vec<String>,
    /// 可选工作目录；不存在或无权限时忽略，不阻断启动（与 `.cmd` 的 `cd /d` 一致）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// 启动前从继承环境中清除的变量名（例如 [`SCRUBBED_CODEX_ENV_VARS`]）。
    #[serde(default)]
    pub scrub_env: Vec<String>,
    /// 启动前设置的环境变量（包含 `NO_PROXY`、实例身份变量与 `extra_env`）。
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// 可选诊断轨迹文件路径（如 `packaged-launch-main.trace.log`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_path: Option<PathBuf>,
    /// 执行完毕后是否删除该规格文件。
    #[serde(default)]
    pub cleanup_spec: bool,
}

/// 给定 wrapper 路径对应的无控制台 helper 规格文件路径。
pub fn packaged_exec_spec_path(wrapper_path: &Path) -> PathBuf {
    wrapper_path.with_extension(PACKAGED_EXEC_SPEC_SUFFIX)
}

/// 判断给定路径是否是支持 `--codex-plus-packaged-exec` 的 Codex++ GUI 管理器二进制。
///
/// 单测二进制（`deps/codex_plus_core-<hash>.exe`）或非管理器可执行文件返回 `false`，
/// 以便自动回退到 `cmd.exe` wrapper。
pub fn is_packaged_exec_manager_executable(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let file_name = text.rsplit(['\\', '/']).next().unwrap_or("");
    file_name.eq_ignore_ascii_case("codex-plus-plus.exe")
        || file_name.eq_ignore_ascii_case("codexplusplus.exe")
        || file_name.eq_ignore_ascii_case("codex++.exe")
}

/// 构造多开实例的包上下文 helper 启动规格（纯函数）。
#[allow(clippy::too_many_arguments)]
pub fn build_multi_instance_exec_spec(
    state_dir: &Path,
    executable: &Path,
    codex_home: &Path,
    sqlite_home: &Path,
    user_data_dir: &Path,
    port: u16,
    extra_args: &[String],
    extra_env: &[(&str, String)],
) -> PackagedExecSpec {
    let mut args = vec![
        format!("--remote-debugging-port={port}"),
        format!("--remote-allow-origins=http://127.0.0.1:{port}"),
        format!("--user-data-dir={}", user_data_dir.to_string_lossy()),
    ];
    args.extend(filtered_wrapper_extra_args(extra_args));

    let mut env = Vec::new();
    for (key, value) in crate::proxy::codex_launch_no_proxy_env() {
        let cleaned = sanitize_no_proxy_value(&value);
        if !cleaned.is_empty() {
            env.push((key.to_string(), cleaned));
        }
    }
    for (key, value) in extra_env {
        env.push(((*key).to_string(), value.clone()));
    }
    env.push((
        "CODEX_HOME".to_string(),
        codex_home.to_string_lossy().into_owned(),
    ));
    env.push((
        "CODEX_SQLITE_HOME".to_string(),
        sqlite_home.to_string_lossy().into_owned(),
    ));
    env.push((
        "CODEX_ELECTRON_USER_DATA_PATH".to_string(),
        user_data_dir.to_string_lossy().into_owned(),
    ));
    env.push((
        STATE_DIR_ENV.to_string(),
        state_dir.to_string_lossy().into_owned(),
    ));
    env.push(("CODEX_PLUS_MULTI_INSTANCE".to_string(), "1".to_string()));

    PackagedExecSpec {
        executable: executable.to_path_buf(),
        args,
        cwd: executable
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(Path::to_path_buf),
        scrub_env: SCRUBBED_CODEX_ENV_VARS
            .iter()
            .map(|name| (*name).to_string())
            .collect(),
        env,
        trace_path: None,
        cleanup_spec: true,
    }
}

/// 构造主实例的包上下文 helper 启动规格（纯函数）。
pub fn build_main_instance_exec_spec(
    executable: &Path,
    args: &[String],
    extra_env: &[(&str, String)],
    trace_path: Option<PathBuf>,
) -> PackagedExecSpec {
    let mut env = Vec::new();
    for (key, value) in crate::proxy::codex_launch_no_proxy_env() {
        let cleaned = sanitize_no_proxy_value(&value);
        if !cleaned.is_empty() {
            env.push((key.to_string(), cleaned));
        }
    }
    for (key, value) in extra_env {
        env.push(((*key).to_string(), value.clone()));
    }
    PackagedExecSpec {
        executable: executable.to_path_buf(),
        args: args.to_vec(),
        cwd: executable
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(Path::to_path_buf),
        scrub_env: SCRUBBED_CODEX_ENV_VARS
            .iter()
            .map(|name| (*name).to_string())
            .collect(),
        env,
        trace_path,
        cleanup_spec: true,
    }
}

/// 将包上下文 helper 规格以 UTF-8 JSON 落盘。
pub fn write_packaged_exec_spec(spec_path: &Path, spec: &PackagedExecSpec) -> anyhow::Result<()> {
    if let Some(parent) = spec_path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建包上下文启动规格目录失败：{}", parent.display()))?;
    }
    let json = serde_json::to_vec_pretty(spec).context("序列化包上下文启动规格失败")?;
    std::fs::write(spec_path, json)
        .with_context(|| format!("写入包上下文启动规格失败：{}", spec_path.display()))
}

/// 读取并校验 UTF-8 JSON 包上下文启动规格。
pub fn read_packaged_exec_spec(spec_path: &Path) -> anyhow::Result<PackagedExecSpec> {
    let bytes = std::fs::read(spec_path)
        .with_context(|| format!("读取包上下文启动规格失败：{}", spec_path.display()))?;
    let spec: PackagedExecSpec = serde_json::from_slice(&bytes)
        .with_context(|| format!("解析包上下文启动规格失败：{}", spec_path.display()))?;
    validate_packaged_exec_spec(&spec)?;
    Ok(spec)
}

fn validate_packaged_exec_spec(spec: &PackagedExecSpec) -> anyhow::Result<()> {
    let exe = spec.executable.to_string_lossy();
    if exe.is_empty() || exe.contains('\0') {
        bail!("包上下文启动规格缺少有效的可执行文件路径");
    }
    if spec.args.iter().any(|arg| arg.contains('\0')) {
        bail!("包上下文启动规格的参数包含空字符");
    }
    for name in &spec.scrub_env {
        if name.is_empty() || name.contains(['=', '\0']) {
            bail!("包上下文启动规格包含非法的待清除环境变量名：{name}");
        }
    }
    for (key, value) in &spec.env {
        if key.is_empty() || key.contains(['=', '\0']) {
            bail!("包上下文启动规格包含非法的环境变量名：{key}");
        }
        if value.contains('\0') {
            bail!("包上下文启动规格的环境变量 {key} 值包含空字符");
        }
    }
    Ok(())
}

/// 按规格构造不带控制台窗口的目标启动 [`Command`]（可在任意平台单测）。
pub fn build_packaged_exec_command(spec: &PackagedExecSpec, apply_cwd: bool) -> Command {
    let mut command = Command::new(&spec.executable);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
    }
    command
        .args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in &spec.scrub_env {
        command.env_remove(name);
    }
    for (key, value) in &spec.env {
        command.env(key, value);
    }
    if apply_cwd
        && let Some(cwd) = spec.cwd.as_deref().filter(|dir| !dir.as_os_str().is_empty())
        && cwd.is_dir()
    {
        command.current_dir(cwd);
    }
    command
}

fn packaged_exec_timestamp_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}

fn write_packaged_exec_trace(trace_path: Option<&Path>, truncate: bool, message: &str) {
    let Some(path) = trace_path else {
        return;
    };
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(truncate)
        .append(!truncate)
        .open(path);
    if let Ok(mut file) = file {
        let _ = writeln!(file, "[{}] {message}", packaged_exec_timestamp_ms());
    }
}

/// 执行已解析的包上下文启动规格：写轨迹、清理并覆盖环境变量、无控制台拉起目标进程后立刻返回 PID。
pub fn execute_packaged_exec_spec(spec: &PackagedExecSpec) -> anyhow::Result<u32> {
    validate_packaged_exec_spec(spec)?;
    let trace_path = spec.trace_path.as_deref();
    write_packaged_exec_trace(trace_path, true, "wrapper started (packaged-exec)");

    let want_cwd = spec
        .cwd
        .as_deref()
        .is_some_and(|dir| !dir.as_os_str().is_empty() && dir.is_dir());
    let spawned = match build_packaged_exec_command(spec, want_cwd).spawn() {
        Ok(child) => Ok(child),
        Err(_error) if want_cwd && spec.executable.is_file() => {
            // 与 .cmd wrapper 的 `cd /d` 一致：切目录失败时退回默认工作目录再试一次。
            build_packaged_exec_command(spec, false).spawn()
        }
        Err(error) => Err(error),
    };

    match spawned {
        Ok(child) => {
            let pid = child.id();
            write_packaged_exec_trace(
                trace_path,
                false,
                &format!("start errorlevel=0 pid={pid}"),
            );
            Ok(pid)
        }
        Err(error) => {
            write_packaged_exec_trace(
                trace_path,
                false,
                &format!("start error={error}"),
            );
            Err(error).with_context(|| {
                format!(
                    "包上下文 helper 启动目标失败：{}",
                    spec.executable.display()
                )
            })
        }
    }
}

/// 从 JSON 文件加载并执行包上下文启动规格；若 `cleanup_spec` 为 true，则在读取后清理该文件。
pub fn execute_packaged_exec_spec_file(spec_path: &Path) -> anyhow::Result<u32> {
    let spec = read_packaged_exec_spec(spec_path)?;
    let result = execute_packaged_exec_spec(&spec);
    if spec.cleanup_spec {
        let _ = std::fs::remove_file(spec_path);
    }
    result
}

/// 若本进程是以 `--codex-plus-packaged-exec <spec.json>` 启动的，则执行目标拉起并返回退出码；
/// 否则返回 `None` 交由主程序继续正常初始化。
pub fn run_packaged_exec_if_invoked() -> Option<i32> {
    run_packaged_exec_from_args(std::env::args_os())
}

fn run_packaged_exec_from_args(args: impl IntoIterator<Item = OsString>) -> Option<i32> {
    let args: Vec<OsString> = args.into_iter().collect();
    if !args.get(1).is_some_and(|arg| arg == PACKAGED_EXEC_FLAG) {
        return None;
    }
    if args.len() != 3 || args[2].is_empty() {
        eprintln!("Codex++ 包上下文启动 helper 用法：{PACKAGED_EXEC_FLAG} <spec.json>");
        return Some(1);
    }
    match execute_packaged_exec_spec_file(Path::new(&args[2])) {
        Ok(_) => Some(0),
        Err(error) => {
            eprintln!("Codex++ 包上下文启动 helper 失败：{error:#}");
            Some(1)
        }
    }
}

fn build_wrapper_script_for_port_with_args_and_env(
    state_dir: &Path,
    executable: &Path,
    codex_home: &Path,
    sqlite_home: &Path,
    user_data_dir: &Path,
    port: u16,
    extra_args: &[String],
    extra_env: &[(&str, String)],
) -> anyhow::Result<String> {
    let state_dir_literal = batch_path_literal(state_dir)?;
    let executable_literal = batch_path_literal(executable)?;
    let codex_home_literal = batch_path_literal(codex_home)?;
    let sqlite_home_literal = batch_path_literal(sqlite_home)?;
    let user_data_dir_literal = batch_path_literal(user_data_dir)?;
    let executable_dir = executable
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(batch_path_literal)
        .transpose()?;
    // 透传附加参数（例如虚拟账号自签证书白名单 `--ignore-certificate-errors-spki-list=...`），
    // 跳过 wrapper 自己负责的调试端口与隔离目录参数，避免重复传入冲突值。
    let forwarded_args = filtered_wrapper_extra_args(extra_args)
        .iter()
        .map(|arg| batch_argument_literal(arg))
        .collect::<anyhow::Result<Vec<_>>>()?;

    let mut script = String::new();
    script.push_str("@echo off\r\n");
    // .cmd 按 UTF-8（无 BOM）落盘，必须在任何可能含中文等非 ASCII 路径的行之前
    // 显式切到 UTF-8 代码页（65001），否则 cmd.exe 会按系统 OEM 代码页（如 CP936）
    // 解码后续行，导致 --user-data-dir 与环境变量路径乱码（issue #3709）。
    script.push_str("chcp 65001 >nul 2>&1\r\n");
    // 只 setlocal，不开 delayedexpansion：路径里的 `!` 在 delayedexpansion 下会被吃掉。
    script.push_str("setlocal\r\n");
    push_env_scrub_lines(&mut script);
    push_no_proxy_line(&mut script, &crate::proxy::codex_launch_no_proxy());
    push_extra_env_lines(&mut script, extra_env)?;
    script.push_str(&format!("set \"CODEX_HOME={codex_home_literal}\"\r\n"));
    script.push_str(&format!(
        "set \"CODEX_SQLITE_HOME={sqlite_home_literal}\"\r\n"
    ));
    // Electron 自身也会读取此变量，须与 Chromium 参数使用同一隔离目录。
    script.push_str(&format!(
        "set \"CODEX_ELECTRON_USER_DATA_PATH={user_data_dir_literal}\"\r\n"
    ));
    script.push_str(&format!("set \"{STATE_DIR_ENV}={state_dir_literal}\"\r\n"));
    script.push_str("set \"CODEX_PLUS_MULTI_INSTANCE=1\"\r\n");
    if let Some(dir) = executable_dir {
        // 尽力把工作目录设到包内 exe 所在目录：Electron 会用相对 cwd 找资源。
        // 失败（ACL 拒绝）时 cmd 只打印错误并继续下一行，不影响启动。
        script.push_str(&format!("cd /d \"{dir}\"\r\n"));
    }
    // `start` 的第一个参数是窗口标题，必须是空标题，否则含空格的 exe 路径会被当成标题。
    // `/b` 不新建控制台窗口；`start` 立即返回，cmd 退出后应用继续跑。
    let mut start_line = format!(
        "start \"\" /b \"{executable_literal}\" --remote-debugging-port={port} \
         --remote-allow-origins=http://127.0.0.1:{port} --user-data-dir=\"{user_data_dir_literal}\""
    );
    for arg in &forwarded_args {
        start_line.push(' ');
        start_line.push_str(arg);
    }
    start_line.push_str("\r\n");
    script.push_str(&start_line);
    script.push_str("endlocal\r\n");
    Ok(script)
}

/// 把 wrapper 内容写进 `<state_dir>/packaged-launch.cmd`，返回脚本路径。
pub fn write_wrapper_script(state_dir: &Path, script: &str) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("创建实例状态目录失败：{}", state_dir.display()))?;
    let path = state_dir.join(WRAPPER_FILE_NAME);
    std::fs::write(&path, script.as_bytes())
        .with_context(|| format!("写入包上下文 wrapper 失败：{}", path.display()))?;
    Ok(path)
}

/// [`build_wrapper_script`] + [`write_wrapper_script`] 的组合，调用方最常用的一步。
pub fn prepare_wrapper_script(
    state_dir: &Path,
    executable: &Path,
    codex_home: &Path,
    sqlite_home: &Path,
    user_data_dir: &Path,
    debug_port: u16,
    known_ports: &[u16],
) -> anyhow::Result<PathBuf> {
    Ok(prepare_wrapper_script_with_port(
        state_dir,
        executable,
        codex_home,
        sqlite_home,
        user_data_dir,
        debug_port,
        known_ports,
    )?
    .path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedWrapper {
    pub path: PathBuf,
    pub debug_port: u16,
}

/// 端口只选择一次，并与写入的脚本一起返回；调用方必须传播这个最终端口。
pub fn prepare_wrapper_script_with_port(
    state_dir: &Path,
    executable: &Path,
    codex_home: &Path,
    sqlite_home: &Path,
    user_data_dir: &Path,
    debug_port: u16,
    known_ports: &[u16],
) -> anyhow::Result<PreparedWrapper> {
    prepare_wrapper_script_with_port_and_env(
        state_dir,
        executable,
        codex_home,
        sqlite_home,
        user_data_dir,
        debug_port,
        known_ports,
        &[],
    )
}

pub fn prepare_wrapper_script_with_port_and_env(
    state_dir: &Path,
    executable: &Path,
    codex_home: &Path,
    sqlite_home: &Path,
    user_data_dir: &Path,
    debug_port: u16,
    known_ports: &[u16],
    extra_env: &[(&str, String)],
) -> anyhow::Result<PreparedWrapper> {
    prepare_wrapper_script_with_port_args_and_env(
        state_dir,
        executable,
        codex_home,
        sqlite_home,
        user_data_dir,
        debug_port,
        known_ports,
        &[],
        extra_env,
    )
}

pub fn prepare_wrapper_script_with_port_args_and_env(
    state_dir: &Path,
    executable: &Path,
    codex_home: &Path,
    sqlite_home: &Path,
    user_data_dir: &Path,
    debug_port: u16,
    known_ports: &[u16],
    extra_args: &[String],
    extra_env: &[(&str, String)],
) -> anyhow::Result<PreparedWrapper> {
    // 新实例不能复用一个已经监听的 CDP；那可能属于另一实例。
    let debug_port = select_debug_port_with(
        debug_port,
        known_ports,
        crate::ports::can_bind_loopback_port,
        |_| false,
        || crate::ports::find_available_loopback_port(),
    )
    .context("找不到可用的回环调试端口")?;
    let script = build_wrapper_script_for_port_with_args_and_env(
        state_dir,
        executable,
        codex_home,
        sqlite_home,
        user_data_dir,
        debug_port,
        extra_args,
        extra_env,
    )?;
    let path = write_wrapper_script(state_dir, &script)?;
    // 同步写出无控制台 helper 规格文件，供 Windows 上经 GUI 主程序直接启动（issue #3948）。
    let spec = build_multi_instance_exec_spec(
        state_dir,
        executable,
        codex_home,
        sqlite_home,
        user_data_dir,
        debug_port,
        extra_args,
        extra_env,
    );
    write_packaged_exec_spec(&packaged_exec_spec_path(&path), &spec)?;
    Ok(PreparedWrapper { path, debug_port })
}

/// 主实例包上下文 wrapper 的文件名（与多开的 [`WRAPPER_FILE_NAME`] 分开，互不覆盖）。
pub const MAIN_WRAPPER_FILE_NAME: &str = "packaged-launch-main.cmd";

/// 生成主实例的包上下文 wrapper 脚本（纯函数，可在 macOS 上单测）。
///
/// 用于 AUMID 激活失败后的兜底（issue #2700：Codex 26.1021 起，带调试参数的 AUMID
/// 激活会让进程立即退出）。与多开 wrapper 的区别：
/// - 不设置 `CODEX_HOME` / `CODEX_PLUS_STATE_DIR` / `CODEX_PLUS_MULTI_INSTANCE`，主实例沿用
///   默认数据目录与实例身份；
/// - 参数原样取自 AUMID 激活要用的那份（调试端口 + 用户附加参数），保证两条路径启动出的
///   实例一致；
/// - 只清掉 [`SCRUBBED_CODEX_ENV_VARS`]（issue #2764），并给 `NO_PROXY` 补上回环地址
///   （issue #3131，读当前进程环境与 WinINET 设置），其余环境原样保留。
pub fn build_main_instance_wrapper_script(
    executable: &Path,
    args: &[String],
) -> anyhow::Result<String> {
    build_main_instance_wrapper_script_with_env(executable, args, &[])
}

pub fn build_main_instance_wrapper_script_with_env(
    executable: &Path,
    args: &[String],
    extra_env: &[(&str, String)],
) -> anyhow::Result<String> {
    let executable_literal = batch_path_literal(executable)?;
    let executable_dir = executable
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(batch_path_literal)
        .transpose()?;
    let arguments = args
        .iter()
        .map(|arg| batch_argument_literal(arg))
        .collect::<anyhow::Result<Vec<_>>>()?;

    let mut script = String::new();
    script.push_str("@echo off\r\n");
    // 同多开 wrapper：在任何可能含非 ASCII 路径/参数或日期输出的行之前切到 UTF-8 代码页（issue #3709）。
    script.push_str("chcp 65001 >nul 2>&1\r\n");
    script.push_str("setlocal\r\n");
    // issue #2764：包上下文里的 cmd 输出拿不到，失败时分不清「wrapper 根本没执行」还是
    // 「start 执行了但 Codex 起来又退了」。这里只往 wrapper 旁写两行轨迹（时间 + start 的
    // errorlevel），不重定向 start 那一行，Codex 的标准输出/错误与原来一致。
    // `%~dpn0` 是本脚本去掉扩展名的完整路径，不用把路径（可能含中文）写进脚本。
    script.push_str(&format!(
        ">\"%~dpn0{MAIN_WRAPPER_TRACE_SUFFIX}\" echo [%DATE% %TIME%] wrapper started\r\n"
    ));
    push_env_scrub_lines(&mut script);
    push_no_proxy_line(&mut script, &crate::proxy::codex_launch_no_proxy());
    push_extra_env_lines(&mut script, extra_env)?;
    if let Some(dir) = executable_dir {
        // 与多开 wrapper 一致：尽力切到 exe 所在目录，失败时 cmd 继续执行下一行。
        script.push_str(&format!("cd /d \"{dir}\"\r\n"));
    }
    let mut start_line = format!("start \"\" /b \"{executable_literal}\"");
    for argument in &arguments {
        start_line.push(' ');
        start_line.push_str(argument);
    }
    script.push_str(&start_line);
    script.push_str("\r\n");
    script.push_str(&format!(
        ">>\"%~dpn0{MAIN_WRAPPER_TRACE_SUFFIX}\" echo [%DATE% %TIME%] start errorlevel=%ERRORLEVEL%\r\n"
    ));
    script.push_str("endlocal\r\n");
    Ok(script)
}

/// 主实例 wrapper 轨迹文件的后缀：`packaged-launch-main.cmd` → `packaged-launch-main.trace.log`。
const MAIN_WRAPPER_TRACE_SUFFIX: &str = ".trace.log";

/// 主实例 wrapper 写下的执行轨迹（见 [`build_main_instance_wrapper_script`]）。
pub fn main_wrapper_trace_path(wrapper_path: &Path) -> PathBuf {
    wrapper_path.with_extension(MAIN_WRAPPER_TRACE_SUFFIX.trim_start_matches('.'))
}

/// 读取本次启动写下的 wrapper 轨迹供诊断日志使用（只截取有限长度）。
///
/// 文件不存在、或修改时间早于 `written_since`（上一次留下的）都返回 `None`，
/// 即「这次 wrapper 没有执行到第一行」。
pub fn read_main_wrapper_trace(
    wrapper_path: &Path,
    written_since: std::time::SystemTime,
) -> Option<String> {
    let path = main_wrapper_trace_path(wrapper_path);
    let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
    // 文件系统时间精度有限（FAT 2 秒），留一点余量。
    let threshold = written_since
        .checked_sub(Duration::from_secs(2))
        .unwrap_or(written_since);
    if modified < threshold {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    Some(truncate_chars(
        String::from_utf8_lossy(&bytes).trim(),
        ACTIVATION_OUTPUT_LIMIT,
    ))
}

/// 包上下文兜底没等到端口时，把观察结果压成一句话放进报错（纯函数）。
///
/// `new_process_ids`：宿主观察期间新出现过的 Codex 进程（`None` 表示没观察到结果）；
/// `wrapper_ran`：本次 wrapper 是否写下了轨迹。
pub fn package_context_launch_observation(
    new_process_ids: Option<&[u32]>,
    wrapper_ran: bool,
) -> String {
    let wrapper = if wrapper_ran {
        "wrapper 已执行"
    } else {
        "未见 wrapper 执行轨迹"
    };
    match new_process_ids {
        Some([]) => format!("{wrapper}，期间未出现新的 Codex 进程"),
        Some(ids) => format!("{wrapper}，期间出现过 {} 个新 Codex 进程", ids.len()),
        None => wrapper.to_string(),
    }
}

/// 已在运行的同名 Codex 进程，按命令行归类（issue #2764）。
///
/// Codex（Electron）同一份用户数据目录只允许一个主进程：新启动的进程拿不到单实例锁时，
/// 会把命令行转交给已有主进程后立即退出。主 Codex 已经从开始菜单 / 托盘开着、却没带本次
/// 的调试端口时，AUMID 激活与包上下文兜底拉起的进程都会这样秒退，调试端口永远等不到。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingCodexProcess {
    /// Electron 子进程（renderer / gpu / utility / crashpad，命令行带 `--type=`）。
    Child,
    /// 带 `--user-data-dir` 的隔离实例（多开）：单实例锁各自独立，不挡主实例。
    IsolatedInstance,
    /// 主实例，且已带本次要用的调试端口：交给原有流程复用。
    MainWithDebugPort,
    /// 主实例，没带本次调试端口（没带或带的是别的端口）：新启动会被它接管后退出。
    MainWithoutDebugPort,
    /// 命令行读不到：无法判断，按不阻挡处理。
    Unknown,
}

/// 按命令行给已在运行的 Codex 进程归类（纯函数）。
#[cfg(any(windows, test))]
pub fn classify_existing_codex_process(
    command_line: Option<&str>,
    debug_port: u16,
) -> ExistingCodexProcess {
    let Some(command_line) = command_line else {
        return ExistingCodexProcess::Unknown;
    };
    let mut tokens = command_line
        .split_whitespace()
        .map(|token| token.trim_matches('"'));
    if tokens.clone().any(|token| token.starts_with("--type=")) {
        return ExistingCodexProcess::Child;
    }
    if tokens.any(|token| token.starts_with("--user-data-dir")) {
        return ExistingCodexProcess::IsolatedInstance;
    }
    if crate::watcher::debug_port_from_command_line(command_line) == Some(debug_port) {
        ExistingCodexProcess::MainWithDebugPort
    } else {
        ExistingCodexProcess::MainWithoutDebugPort
    }
}

/// 虚拟账号（ChatGPT 兼容服务）证书公钥白名单启动参数前缀（与 `launcher.rs` 共用）。
pub const CHATGPT_COMPAT_SPKI_ARG_PREFIX: &str = "--ignore-certificate-errors-spki-list=";

/// 已有同包主进程挡住本次启动的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockingMainInstanceReason {
    /// 没带本次调试端口（或带了别的端口）。
    MissingDebugPort,
    /// 虽带本次调试端口，但虚拟账号证书/启动环境参数与本次预期不一致（例如刚开启/关闭
    /// 虚拟账号或证书已更新）；直接复用旧进程无法注入新的 `CODEX_CA_CERTIFICATE` /
    /// `CODEX_API_BASE_URL` 与 SPKI 白名单（issue #3840）。
    CompatArgsMismatch,
}

/// 已识别出的挡路主进程集合及其阻挡原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockingMainInstances {
    pub process_ids: Vec<u32>,
    pub reason: BlockingMainInstanceReason,
}

/// 从本次启动附加参数中提取预期的虚拟账号 SPKI 参数（若未启用虚拟账号则为 `None`）。
pub fn expected_compat_spki_arg(launch_args: &[String]) -> Option<&str> {
    launch_args
        .iter()
        .map(|arg| arg.trim_matches('"'))
        .find(|arg| arg.starts_with(CHATGPT_COMPAT_SPKI_ARG_PREFIX))
}

/// 判断已有主进程的命令行是否与本次虚拟账号 SPKI 参数一致。
pub fn command_line_matches_compat_spki(
    command_line: &str,
    expected_spki_arg: Option<&str>,
) -> bool {
    let actual = command_line
        .split_whitespace()
        .map(|token| token.trim_matches('"'))
        .find(|token| token.starts_with(CHATGPT_COMPAT_SPKI_ARG_PREFIX));
    actual == expected_spki_arg
}

/// 会挡住本次带调试端口启动的主实例进程 PID（纯逻辑，读命令行通过参数注入）。
///
/// 识别两类挡路主进程：
/// 1. 确定没带本次调试端口的主进程（issue #2764）；
/// 2. 虽带本次调试端口，但虚拟账号 SPKI 参数与本次启动不一致的主进程（issue #3840）：
///    Electron 单实例锁会把新启动交给旧进程后立即退出，旧进程既不会获得新的
///    `CODEX_CA_CERTIFICATE` / `CODEX_API_BASE_URL`，也不会更新 SPKI 白名单。
///
/// 命令行读不到、子进程、多开实例都不算，宁漏不误——误判的代价是用户明明能启动却被拦下。
/// 本次启动自带 `--user-data-dir`（用户在附加参数里指定了数据目录）时，与默认目录的主实例
/// 不共用单实例锁，直接返回空。
#[cfg(any(windows, test))]
pub fn main_instances_blocking_debug_launch(
    candidates: impl IntoIterator<Item = u32>,
    debug_port: u16,
    launch_args: &[String],
    command_line: impl FnMut(u32) -> Option<String>,
) -> Vec<u32> {
    blocking_main_instances_for_debug_launch(candidates, debug_port, launch_args, false, command_line)
        .map(|blocking| blocking.process_ids)
        .unwrap_or_default()
}

/// 同 [`main_instances_blocking_debug_launch`]，并结合 CDP 端口探测区分阻挡原因（纯逻辑）。
///
/// - 当已有主进程虽监听了本次调试端口、但虚拟账号 SPKI 参数与预期不一致时，**即使
///   `cdp_endpoint_available` 为 true 也必须拦截**：正是旧进程在占着该调试端口，复用它
///   会导致 `codex app-server` 缺少 `CODEX_CA_CERTIFICATE` 连不上 `localhost:8000`
///   （触发 432 `Workspace routing is unavailable` / 无法加载工作空间设置，issue #3840）；
/// - 仅缺少调试端口时沿用原有行为：`cdp_endpoint_available` 为 true 时交回复用，不误拦。
#[cfg(any(windows, test))]
pub fn blocking_main_instances_for_debug_launch(
    candidates: impl IntoIterator<Item = u32>,
    debug_port: u16,
    launch_args: &[String],
    cdp_endpoint_available: bool,
    mut command_line: impl FnMut(u32) -> Option<String>,
) -> Option<BlockingMainInstances> {
    if launch_args
        .iter()
        .any(|arg| arg.trim_start_matches('"').starts_with("--user-data-dir"))
    {
        return None;
    }
    let expected_spki = expected_compat_spki_arg(launch_args);
    let mut missing_port_ids = Vec::new();
    let mut compat_mismatch_ids = Vec::new();
    for process_id in candidates {
        let Some(cmd) = command_line(process_id) else {
            continue;
        };
        match classify_existing_codex_process(Some(cmd.as_str()), debug_port) {
            ExistingCodexProcess::MainWithoutDebugPort => missing_port_ids.push(process_id),
            ExistingCodexProcess::MainWithDebugPort => {
                if !command_line_matches_compat_spki(&cmd, expected_spki) {
                    compat_mismatch_ids.push(process_id);
                }
            }
            ExistingCodexProcess::Child
            | ExistingCodexProcess::IsolatedInstance
            | ExistingCodexProcess::Unknown => {}
        }
    }
    if !compat_mismatch_ids.is_empty() {
        if !cdp_endpoint_available {
            compat_mismatch_ids.extend(missing_port_ids);
        }
        compat_mismatch_ids.sort_unstable();
        compat_mismatch_ids.dedup();
        return Some(BlockingMainInstances {
            process_ids: compat_mismatch_ids,
            reason: BlockingMainInstanceReason::CompatArgsMismatch,
        });
    }
    if !missing_port_ids.is_empty() && !cdp_endpoint_available {
        missing_port_ids.sort_unstable();
        missing_port_ids.dedup();
        return Some(BlockingMainInstances {
            process_ids: missing_port_ids,
            reason: BlockingMainInstanceReason::MissingDebugPort,
        });
    }
    None
}

/// 两个 exe 路径是否属于同一个 MSIX 包族（同名 + 同发布者，版本 / 架构可以不同）。
///
/// 只按 exe 名匹配会把另装的 ChatGPT 桌面版（同样叫 `ChatGPT.exe`、单实例锁互不相干）
/// 也当成 Codex；更新后旧版本目录里还在跑的 Codex 则应当算同一个包族。
/// 任一路径不在 `WindowsApps` 下或解析不出包全名时返回 false（宁漏不误）。
pub fn same_windows_apps_package_family(left: &str, right: &str) -> bool {
    match (
        windows_apps_package_family(left),
        windows_apps_package_family(right),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// 从 `…\WindowsApps\<Name>_<Version>_<Arch>_<ResourceId>_<PublisherId>\…` 取出
/// `(name, publisher_id)`（小写）。包名本身不含 `_`。
fn windows_apps_package_family(path: &str) -> Option<(String, String)> {
    let normalized = path.replace('/', "\\").to_ascii_lowercase();
    let (_, after) = normalized.split_once("\\windowsapps\\")?;
    let package_full_name = after.split('\\').next()?;
    let segments = package_full_name.split('_').collect::<Vec<_>>();
    if segments.len() < 5 {
        return None;
    }
    let name = segments.first()?.to_string();
    let publisher_id = segments.last()?.to_string();
    (!name.is_empty() && !publisher_id.is_empty()).then_some((name, publisher_id))
}

/// 从 `…\WindowsApps\<Name>_<Version>_<Arch>_<ResourceId>_<PublisherId>\…` 取出 `<Version>`（小写）。
#[cfg(any(windows, test))]
pub fn windows_apps_package_version(path: &str) -> Option<String> {
    let normalized = path.replace('/', "\\").to_ascii_lowercase();
    let (_, after) = normalized.split_once("\\windowsapps\\")?;
    let package_full_name = after.split('\\').next()?;
    let segments = package_full_name.split('_').collect::<Vec<_>>();
    if segments.len() < 5 {
        return None;
    }
    let version = segments.get(1)?.trim();
    (!version.is_empty()).then(|| version.to_string())
}

/// 找出受管打包版 Codex 退出后仍在运行的同包族替代主进程 PID（issue #3823）。
///
/// 用于区分「Codex 自动更新后由新版本进程正常接管」与「真正崩溃退出」：
/// - 排除刚刚退出的旧 PID；
/// - 排除 Electron 子进程（`--type=`）与带 `--user-data-dir` 的隔离多开实例；
/// - 读到命令行时，只要是同包族的主进程即视为接替（不只依赖 `--codex-update-attempt`）；
/// - 即使权限受限读不到新进程命令行，只要路径属于同包族且 MSIX 版本号已变化，也识别为更新接替。
#[cfg(any(windows, test))]
pub fn replacement_packaged_codex_main_pids(
    candidates: impl IntoIterator<Item = (u32, String)>,
    old_executable: &str,
    exited_pid: Option<u32>,
    debug_port: u16,
    mut command_line: impl FnMut(u32) -> Option<String>,
) -> Vec<u32> {
    let old_version = windows_apps_package_version(old_executable);
    let mut ids = candidates
        .into_iter()
        .filter(|(pid, _)| Some(*pid) != exited_pid)
        .filter(|(pid, path)| {
            match classify_existing_codex_process(command_line(*pid).as_deref(), debug_port) {
                ExistingCodexProcess::MainWithoutDebugPort
                | ExistingCodexProcess::MainWithDebugPort => true,
                ExistingCodexProcess::Child | ExistingCodexProcess::IsolatedInstance => false,
                ExistingCodexProcess::Unknown => {
                    let candidate_version = windows_apps_package_version(path);
                    old_version.is_some()
                        && candidate_version.is_some()
                        && candidate_version != old_version
                }
            }
        })
        .map(|(pid, _)| pid)
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// 已有主实例挡住启动时给用户看的提示。
pub fn existing_main_instance_blocks_launch_message(
    debug_port: u16,
    executable_name: &str,
    process_ids: &[u32],
) -> String {
    let ids = process_ids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "检测到同包 Codex 进程（{executable_name}，PID {ids}），其命令行未声明本次调试端口 \
         {debug_port}：可能未开启调试，也可能使用了其他端口或属于隔离实例。\
         如果它与本次启动共用用户数据目录，新进程可能将请求交给已有实例后退出，\
         导致本次端口无法注入。关闭窗口或托盘图标消失并不代表主进程已退出。\
         可以在 Codex++ 中点击「重启 Codex」尝试恢复；无法确认目标身份时会保留进程并提示原因。"
    )
}

/// 已有主实例虽带调试端口、但虚拟账号（本地账号）证书/启动环境不一致时给用户看的提示（issue #3840）。
pub fn existing_main_instance_compat_mismatch_message(
    executable_name: &str,
    process_ids: &[u32],
    compat_enabled: bool,
) -> String {
    let ids = process_ids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let state_hint = if compat_enabled {
        "未携带「解锁更多入口」所需的本地证书与启动环境变量"
    } else {
        "仍携带旧的「解锁更多入口」证书参数，而当前设置已关闭「解锁更多入口」"
    };
    format!(
        "检测到正在运行的同包 Codex 主进程（{executable_name}，PID {ids}）{state_hint}。\
         直接复用已有窗口无法更新运行中进程的证书信任与环境变量，继续使用可能出现\
         「无法加载工作空间设置 / 432 Workspace routing is unavailable」。\
         请在 Codex++ 中点击「重启 Codex」以重新启动并应用新的登录身份配置。"
    )
}

/// 挡路主进程退出后，可以顺带清理的残留进程（纯逻辑，平台调用全部注入；issue #2764 后续）。
///
/// 「重启 Codex」只结束检测认定的主进程本身，不按进程树（`taskkill /T`）结束：从 Codex
/// 里打开的 VS Code、浏览器、Agent 起的 dev server 等都挂在它的进程树下，不能一起杀掉。
/// Electron 子进程正常会随主进程退出；万一有残留，只允许清理这里返回的进程：
///
/// - 从 `target` 出发、只经过「可清理」的进程向下走：遇到不可清理的进程（终端、编辑器、
///   浏览器……）就停下，它和它的整棵子树都不碰；
/// - 每条父子边都要用创建时间证实（子进程不早于父进程创建），防 PID 复用把无关进程算进来；
/// - `may_clean` 由调用方按 [`may_clean_up_after_blocking_main_instance`] 判断。
///
/// `processes` 是进程快照里的 `(pid, 父 pid)`，`birth` 读进程创建时间（读不到返回 `None`）。
/// 返回值已排序、去重，不含 `target` 本身。
#[cfg(any(windows, test))]
pub fn blocking_main_instance_leftovers(
    target: u32,
    processes: &[(u32, u32)],
    mut birth: impl FnMut(u32) -> Option<u64>,
    mut may_clean: impl FnMut(u32) -> bool,
) -> Vec<u32> {
    if target == 0 {
        return Vec::new();
    }
    let mut visited = std::collections::HashSet::from([target]);
    let mut queue = std::collections::VecDeque::from([target]);
    let mut leftovers = Vec::new();
    while let Some(parent) = queue.pop_front() {
        let parent_birth = birth(parent);
        for &(process_id, parent_process_id) in processes {
            if parent_process_id != parent || process_id == 0 || visited.contains(&process_id) {
                continue;
            }
            let verified_child = match (parent_birth, birth(process_id)) {
                (Some(parent_birth), Some(child_birth)) => child_birth >= parent_birth,
                _ => false,
            };
            if !verified_child || !may_clean(process_id) {
                continue;
            }
            visited.insert(process_id);
            queue.push_back(process_id);
            leftovers.push(process_id);
        }
    }
    leftovers.sort_unstable();
    leftovers
}

/// 挡路主进程退出后残留的某个进程能否由 Codex++ 结束（纯函数）。
///
/// 只认同一 MSIX 包内的 Codex 自家进程：
/// - 与 Codex 同名（`ChatGPT.exe`）的 Electron 子进程（命令行带 `--type=`）；
/// - 包内自带的 `codex.exe`（Codex 拉起的 app-server）。
///
/// 路径读不到、不在同一包族（另装的 ChatGPT 桌面版、用户自己装的 codex CLI）、
/// 同名但不是子进程（多开实例、别的主进程、读不到命令行）、其他任何程序一律不碰。
#[cfg(any(windows, test))]
pub fn may_clean_up_after_blocking_main_instance(
    exe_file: &str,
    executable_path: Option<&str>,
    command_line: Option<&str>,
    codex_executable: &str,
) -> bool {
    if !executable_path.is_some_and(|path| same_windows_apps_package_family(path, codex_executable))
    {
        return false;
    }
    let codex_file_name = codex_executable
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(codex_executable);
    if exe_file.eq_ignore_ascii_case(codex_file_name) {
        return classify_existing_codex_process(command_line, 0) == ExistingCodexProcess::Child;
    }
    exe_file.eq_ignore_ascii_case("codex.exe")
}

/// 等待期过后仍需强制结束的进程（纯函数，读创建时间通过参数注入）。
///
/// `recorded` 是动手前记下的 `(pid, 创建时间)`，调用方只传仍在运行的那些。等待期间
/// 原进程可能已退出、PID 被别的进程复用：只有记录过创建时间且与现在读到的一致时才算
/// 同一个进程；当时就读不到创建时间的不能盲目强杀，避免 PID 复用误杀无关进程。
#[cfg(any(windows, test))]
pub fn processes_still_to_force_stop(
    recorded: &[(u32, Option<u64>)],
    mut birth: impl FnMut(u32) -> Option<u64>,
) -> Vec<u32> {
    recorded
        .iter()
        .filter(|(process_id, recorded_birth)| match recorded_birth {
            Some(recorded_birth) => birth(*process_id) == Some(*recorded_birth),
            None => false,
        })
        .map(|(process_id, _)| *process_id)
        .collect()
}

/// [`build_main_instance_wrapper_script`] + 写入 `<state_dir>/packaged-launch-main.cmd`。
pub fn prepare_main_instance_wrapper(
    state_dir: &Path,
    executable: &Path,
    args: &[String],
) -> anyhow::Result<PathBuf> {
    prepare_main_instance_wrapper_with_env(state_dir, executable, args, &[])
}

pub fn prepare_main_instance_wrapper_with_env(
    state_dir: &Path,
    executable: &Path,
    args: &[String],
    extra_env: &[(&str, String)],
) -> anyhow::Result<PathBuf> {
    let script = build_main_instance_wrapper_script_with_env(executable, args, extra_env)?;
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("创建状态目录失败：{}", state_dir.display()))?;
    let path = state_dir.join(MAIN_WRAPPER_FILE_NAME);
    std::fs::write(&path, script.as_bytes())
        .with_context(|| format!("写入主实例包上下文 wrapper 失败：{}", path.display()))?;
    // 同步写出无控制台 helper 规格文件（含同路径诊断轨迹），供 Windows GUI 路径优先使用（issue #3948）。
    let spec = build_main_instance_exec_spec(
        executable,
        args,
        extra_env,
        Some(main_wrapper_trace_path(&path)),
    );
    write_packaged_exec_spec(&packaged_exec_spec_path(&path), &spec)?;
    Ok(path)
}

/// 单个命令行参数写进 `.cmd` 的字面量。
///
/// `%` 写成 `%%`；含空白或 cmd 元字符（`& | < > ^ ( )`）时整体加双引号，避免被 cmd 当成
/// 管道/重定向。参数里的双引号与换行无法安全转义，直接拒绝。
fn batch_argument_literal(arg: &str) -> anyhow::Result<String> {
    if arg.contains('"') || arg.contains('\r') || arg.contains('\n') || arg.contains('\0') {
        bail!("启动参数包含无法写进启动脚本的字符（引号或换行）：{arg}");
    }
    let escaped = arg.replace('%', "%%");
    let needs_quotes = escaped.is_empty()
        || escaped
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '&' | '|' | '<' | '>' | '^' | '(' | ')'));
    Ok(if needs_quotes {
        format!("\"{escaped}\"")
    } else {
        escaped
    })
}

/// AUMID 激活后的验证窗口：窗口内既没开放调试端口、激活进程也一直活着，就不再判定，
/// 交回原有注入流程（保持旧行为）。
pub const AUMID_ACTIVATION_VERIFY_WINDOW: Duration = Duration::from_secs(15);

/// 激活进程退出后，再给调试端口这么久的出现时间才判定激活失败：
/// 防止「中转进程退出、真正进程稍后才监听」被误判。
pub const AUMID_ACTIVATION_EXIT_GRACE: Duration = Duration::from_secs(2);

/// AUMID 激活后单次观察的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AumidActivationVerdict {
    /// 调试端口已就绪，激活成功。
    Ready,
    /// 继续观察。
    Pending,
    /// 激活进程已退出且调试端口始终没出现：改用包上下文 wrapper 启动（issue #2700）。
    FallbackToPackageContext,
    /// 窗口耗尽但进程仍在（或无法判断）：不回退，交回原有注入流程，避免双开。
    Inconclusive,
}

/// AUMID 激活结果的判定器（纯逻辑，时间由调用方注入，可在任意平台单测）。
///
/// `process_alive` 为 `None` 表示这一轮无法判断激活进程是否存活；无法判断时绝不回退，
/// 只按窗口耗尽处理。
#[derive(Debug, Clone)]
pub struct AumidActivationWatch {
    started_at: Instant,
    exited_since: Option<Instant>,
}

impl AumidActivationWatch {
    pub fn new(started_at: Instant) -> Self {
        Self {
            started_at,
            exited_since: None,
        }
    }

    pub fn observe(
        &mut self,
        now: Instant,
        cdp_ready: bool,
        process_alive: Option<bool>,
    ) -> AumidActivationVerdict {
        if cdp_ready {
            return AumidActivationVerdict::Ready;
        }
        match process_alive {
            Some(false) => {
                let since = *self.exited_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= AUMID_ACTIVATION_EXIT_GRACE {
                    return AumidActivationVerdict::FallbackToPackageContext;
                }
                // 已确认退出时不受总窗口限制，等退出宽限走完再给结论。
                return AumidActivationVerdict::Pending;
            }
            Some(true) => self.exited_since = None,
            None => {}
        }
        if now.saturating_duration_since(self.started_at) >= AUMID_ACTIVATION_VERIFY_WINDOW {
            AumidActivationVerdict::Inconclusive
        } else {
            AumidActivationVerdict::Pending
        }
    }
}

/// `Invoke-CommandInDesktopPackage` 在包上下文中要执行的启动目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationTarget<'a> {
    /// 首选：经 GUI 子系统管理器自身 `--codex-plus-packaged-exec "<spec.json>"` 拉起目标，
    /// 避免 `cmd.exe` 在任务栏弹出黑框闪烁（issue #3948）。
    PackagedExecHelper {
        helper_exe: &'a Path,
        spec_path: &'a Path,
    },
    /// 兜底：经 `cmd.exe /d /c "<wrapper.cmd>"` 执行批处理 wrapper。
    CmdWrapper(&'a Path),
}

/// 决定包上下文激活使用 GUI helper 还是回退 `cmd.exe` wrapper（纯函数，便于单测）。
pub fn resolve_activation_target<'a>(
    wrapper_path: &'a Path,
    current_exe: Option<&'a Path>,
    spec_path: &'a Path,
    helper_exe_exists: bool,
    spec_exists: bool,
) -> ActivationTarget<'a> {
    if helper_exe_exists
        && spec_exists
        && let Some(helper_exe) =
            current_exe.filter(|exe| is_packaged_exec_manager_executable(exe))
    {
        return ActivationTarget::PackagedExecHelper {
            helper_exe,
            spec_path,
        };
    }
    ActivationTarget::CmdWrapper(wrapper_path)
}

/// 拼出在包上下文里执行 wrapper 的 PowerShell 脚本（纯函数，可在 macOS 上单测）。
///
/// 核心是
/// `Invoke-CommandInDesktopPackage -PackageFamilyName '<PFN>' -AppId '<AppId>' -Command 'cmd.exe'
/// -Args '/d /c "<wrapper>"' -PreventBreakaway`（使用 [`activation_script_for_target`] 可切换为
/// GUI helper 路径），外加：
/// - 前置 `$ErrorActionPreference = 'Stop'`：失败要变成非零退出码，否则会被当成激活成功；
/// - 输出 UTF-8 并打 `HOST=` 标记（PowerShell 版本 / 是否 64 位），cmdlet 抛错时打 `ERROR=`
///   标记（异常类型、HRESULT、消息）后 `exit 1`，下次失败能直接从日志看出原因（issue #2747）；
/// - 仅在 cmdlet 真报回 `Id` 时输出 `PID=` 标记；
/// - `wait_port` 为 `Some` 时，PowerShell 宿主激活后继续存活，直到该回环端口可连接或
///   [`HOST_PORT_WAIT_SECS`] 秒耗尽，再输出 `PORT_READY=1/0`。issue #2764 的对照实验里，
///   同一份 wrapper 在「宿主一直存活」的交互式 PowerShell 里能拉起 Codex，而 Codex++ 的宿主
///   激活后立刻退出；这里让宿主活过 Codex 的启动阶段，与可用的形态保持一致。
///
/// 所有动态值都走 PowerShell 单引号字面量，内部的 `'` 按 `''` 转义。
/// 只做形状校验与转义，不查注册表、不碰系统状态。
pub fn activation_script(
    app_user_model_id: &str,
    wrapper_path: &Path,
    wait_port: Option<u16>,
) -> anyhow::Result<String> {
    activation_script_watching(app_user_model_id, wrapper_path, wait_port, None)
}

/// 同 [`activation_script`]；`watch_process` 为进程名（不带 `.exe`）时，仅在等端口超时未就绪后
/// 采样一次同名进程并输出 `SEEN_PIDS=`（issue #2764 / #3948：保留失败诊断，同时避免每 250ms
/// 轮询 `Get-Process` 拖慢正常启动）。不等端口时忽略。
pub fn activation_script_watching(
    app_user_model_id: &str,
    wrapper_path: &Path,
    wait_port: Option<u16>,
    watch_process: Option<&str>,
) -> anyhow::Result<String> {
    activation_script_for_target(
        app_user_model_id,
        ActivationTarget::CmdWrapper(wrapper_path),
        wait_port,
        watch_process,
    )
}

/// 按指定的 [`ActivationTarget`]（GUI helper 或 `cmd.exe` wrapper）拼出包上下文激活脚本。
pub fn activation_script_for_target(
    app_user_model_id: &str,
    target: ActivationTarget<'_>,
    wait_port: Option<u16>,
    watch_process: Option<&str>,
) -> anyhow::Result<String> {
    let (package_family_name, app_id) = split_app_user_model_id(app_user_model_id)?;
    activation_script_for(
        &package_family_name,
        &app_id,
        target,
        wait_port,
        watch_process,
    )
}

fn activation_script_for(
    package_family_name: &str,
    app_id: &str,
    target: ActivationTarget<'_>,
    wait_port: Option<u16>,
    watch_process: Option<&str>,
) -> anyhow::Result<String> {
    let package_family_name = powershell_literal(package_family_name)?;
    let app_id = powershell_literal(app_id)?;
    let (command_literal, args_literal) = match target {
        ActivationTarget::PackagedExecHelper {
            helper_exe,
            spec_path,
        } => {
            let helper = powershell_literal(&path_text(helper_exe)?)?;
            let spec = powershell_literal(&path_text(spec_path)?)?;
            (helper, format!("{PACKAGED_EXEC_FLAG} \"{spec}\""))
        }
        ActivationTarget::CmdWrapper(wrapper_path) => {
            let wrapper = powershell_literal(&path_text(wrapper_path)?)?;
            ("cmd.exe".to_string(), format!("/d /c \"{wrapper}\""))
        }
    };
    let watch_process = watch_process
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(powershell_literal)
        .transpose()?;

    let mut script = String::new();
    // cmdlet 报错时让 powershell.exe 以非零码退出；否则「激活失败」会被当成成功，调用方
    // 就不会走 fallback，用户侧表现是点了没反应。
    script.push_str("$ErrorActionPreference = 'Stop'; ");
    // 输出重定向到日志文件时默认按 OEM 代码页编码，中文错误会变乱码；设置失败也不影响激活。
    script.push_str("try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch {}; ");
    script.push_str("\"HOST=$($PSVersionTable.PSVersion);X64=$([Environment]::Is64BitProcess)\"; ");
    script.push_str("try { $created = Invoke-CommandInDesktopPackage ");
    script.push_str(&format!(
        "-PackageFamilyName '{package_family_name}' -AppId '{app_id}' "
    ));
    script.push_str(&format!("-Command '{command_literal}' "));
    script.push_str(&format!("-Args '{args_literal}' "));
    script.push_str("-PreventBreakaway } ");
    script.push_str(
        "catch { \"ERROR=$($_.Exception.GetType().FullName) \
         0x$('{0:X8}' -f $_.Exception.HResult): $($_.Exception.Message)\"; exit 1 }; ",
    );
    // 返回值不是文档化契约（见模块头）：只有真报回带 Id 的对象时才输出 PID 标记，
    // 解析侧只认这个前缀，避免把无关数字当成 PID。
    script.push_str("if ($created -and $created.Id) { \"PID=$($created.Id)\" }");
    if let Some(port) = wait_port.filter(|port| *port != 0) {
        // 只看端口能否连上（Codex 是否已启动）；是不是 Codex 的 CDP 由调用方再判。
        // 正常启动期间不再每轮跑 Get-Process（issue #3948），只在超时未就绪后采一次诊断快照。
        let seen_on_timeout = match &watch_process {
            Some(name) => format!(
                "; if (-not $ready) {{ $seen = @{{}}; \
                 try {{ Get-Process -Name '{name}' -ErrorAction SilentlyContinue | \
                 ForEach-Object {{ $seen[$_.Id] = 1 }} }} catch {{}}; \
                 \"SEEN_PIDS=$(@($seen.Keys | Sort-Object) -join ',')\" }}"
            ),
            None => String::new(),
        };
        script.push_str(&format!(
            "; $ready = $false; $deadline = [DateTime]::UtcNow.AddSeconds({HOST_PORT_WAIT_SECS}); \
             while (-not $ready -and [DateTime]::UtcNow -lt $deadline) {{ \
             $client = New-Object System.Net.Sockets.TcpClient; \
             try {{ $ready = $client.ConnectAsync('127.0.0.1', {port}).Wait(500) -and $client.Connected }} \
             catch {{}} finally {{ $client.Close() }}; \
             if (-not $ready) {{ Start-Sleep -Milliseconds 250 }} }}; \
             \"PORT_READY=$([int]$ready)\"{seen_on_timeout}"
        ));
    }
    Ok(script)
}

/// `powershell.exe` 的参数（`-Command` 之后整段脚本作为一个参数传入，避免二次引用解析）。
///
/// `-ExecutionPolicy Bypass` 只作用于本进程，避免机器策略影响 Appx 模块的自动加载；
/// 与 `claude_localization` 里调用 PowerShell 的形状一致。
#[cfg(any(windows, test))]
fn activation_powershell_arguments(script: &str) -> Vec<String> {
    vec![
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-ExecutionPolicy".to_string(),
        "Bypass".to_string(),
        "-Command".to_string(),
        script.to_string(),
    ]
}

/// 系统自带 Windows PowerShell 的绝对路径；拿不到 `SystemRoot` 时退回按 PATH 查找。
///
/// 不依赖 PATH：Codex++ 进程的 PATH 可能与用户交互式 shell 不同（issue #2764 的差异排查项）。
#[cfg(any(windows, test))]
fn windows_powershell_path(system_root: Option<&std::ffi::OsStr>) -> PathBuf {
    match system_root.filter(|root| !root.is_empty()) {
        Some(root) => PathBuf::from(root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe"),
        None => PathBuf::from("powershell.exe"),
    }
}

/// 激活输出（stdout + stderr）落盘的位置：与 wrapper 同目录、同主名。
///
/// 用文件而不是管道：包上下文里的 cmd / Codex 若继承了输出句柄，管道会一直等不到 EOF，
/// 宿主进程早已退出、调用方却卡到超时；文件句柄被继承也不会阻塞任何人。
pub fn activation_log_path(wrapper_path: &Path) -> PathBuf {
    wrapper_path.with_extension("activation.log")
}

/// 包上下文激活的结果与诊断信息（只含包身份、路径、端口与 PowerShell 输出，不含凭据）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageContextActivation {
    /// cmdlet 报回的 PID；没报回时是 [`UNKNOWN_PROCESS_ID`]。
    pub process_id: u32,
    /// 要求宿主等端口时的 `PORT_READY` 标记；没要求或没输出时为 `None`。
    pub port_ready_in_host: Option<bool>,
    /// 宿主等端口期间见过的同名进程（`SEEN_PIDS=` 标记）；没要求观察或没输出时为 `None`，
    /// 观察了但一个都没见到时是空列表。
    pub seen_process_ids: Option<Vec<u32>>,
    /// `HOST=` 标记：PowerShell 版本与位数。
    pub host: Option<String>,
    /// powershell.exe 退出码。
    pub exit_code: Option<i32>,
    /// 从拉起 powershell 到它退出的耗时。
    pub elapsed_ms: u64,
    /// 截断后的 PowerShell 输出（stdout + stderr）。
    pub output: String,
    /// 实际执行的命令：PowerShell 路径 + 参数。
    pub command: Vec<String>,
}

/// 诊断日志里保留的 PowerShell 输出上限（字符）。
const ACTIVATION_OUTPUT_LIMIT: usize = 2000;

impl PackageContextActivation {
    /// 由 powershell 的退出码与输出组装结果（纯函数，可在任意平台单测）。
    pub fn from_output(
        command: Vec<String>,
        exit_code: Option<i32>,
        elapsed_ms: u64,
        output: &str,
    ) -> Self {
        // 切到 UTF-8 输出时 .NET 可能先写 BOM，不去掉的话第一行标记会认不出来。
        let output = output.trim_start_matches('\u{feff}');
        Self {
            process_id: parse_reported_process_id(output).unwrap_or(UNKNOWN_PROCESS_ID),
            port_ready_in_host: activation_marker(output, "PORT_READY=").and_then(|value| {
                match value {
                    "1" => Some(true),
                    "0" => Some(false),
                    _ => None,
                }
            }),
            seen_process_ids: parse_seen_process_ids(output),
            host: activation_marker(output, "HOST=").map(str::to_string),
            exit_code,
            elapsed_ms,
            output: truncate_chars(output.trim(), ACTIVATION_OUTPUT_LIMIT),
            command,
        }
    }

    /// 激活失败时给用户看的一句话：优先 `ERROR=` 标记，其次第一行非标记的非空输出。
    pub fn failure_detail(&self) -> String {
        activation_marker(&self.output, "ERROR=")
            .map(str::to_string)
            .or_else(|| {
                let unmarked = self
                    .output
                    .lines()
                    .filter(|line| {
                        let line = line.trim_start();
                        !["HOST=", "PID=", "PORT_READY=", "SEEN_PIDS="]
                            .iter()
                            .any(|marker| line.starts_with(marker))
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                first_non_empty_line(&unmarked)
            })
            .unwrap_or_else(|| "（无错误输出）".to_string())
    }
}

/// 在 MSIX 包上下文里执行 wrapper，返回激活时拿到的进程 PID。
///
/// Windows 实现调用
/// `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "Invoke-CommandInDesktopPackage …"`；
/// 非 Windows 平台返回 Err（原因见模块头的「平台约定」）。
///
/// 返回值：cmdlet 报回了 `Id` 时是它的 PID，否则是 [`UNKNOWN_PROCESS_ID`]。**不要**把它当成
/// Codex 应用进程：cmdlet 创建的是包上下文里的 `cmd.exe`，它启动应用后很快退出，应用进程要
/// 按调试端口归属去发现。也不要因为它不可用就判激活失败——真正的判据是
/// [`wait_for_instance_ready`]。
pub async fn activate_in_package_context(
    app_user_model_id: &str,
    wrapper_path: &Path,
) -> anyhow::Result<u32> {
    activate_in_package_context_with_report(app_user_model_id, wrapper_path, None, None)
        .await
        .map(|activation| activation.process_id)
}

/// 同 [`activate_in_package_context`]，但返回完整诊断，并可要求 PowerShell 宿主等待
/// `wait_port` 可连接后再退出，并在等待期间观察名为 `watch_process` 的进程
/// （见 [`activation_script_watching`]）。
pub async fn activate_in_package_context_with_report(
    app_user_model_id: &str,
    wrapper_path: &Path,
    wait_port: Option<u16>,
    watch_process: Option<&str>,
) -> anyhow::Result<PackageContextActivation> {
    activate_in_package_context_impl(app_user_model_id, wrapper_path, wait_port, watch_process)
        .await
}

#[cfg(windows)]
async fn activate_in_package_context_impl(
    app_user_model_id: &str,
    wrapper_path: &Path,
    wait_port: Option<u16>,
    watch_process: Option<&str>,
) -> anyhow::Result<PackageContextActivation> {
    let (package_family_name, app_id) = split_app_user_model_id(app_user_model_id)?;
    let wrapper_path = wrapper_path.to_path_buf();
    let watch_process = watch_process.map(str::to_string);
    if !wrapper_path.is_file() {
        bail!(
            "包上下文 wrapper 不存在，无法激活：{}",
            wrapper_path.display()
        );
    }

    let activation = tokio::task::spawn_blocking(move || {
        activate_in_package_context_blocking(
            &package_family_name,
            &app_id,
            &wrapper_path,
            wait_port,
            watch_process.as_deref(),
        )
    });
    tokio::time::timeout(ACTIVATION_TIMEOUT, activation)
        .await
        .with_context(|| {
            format!(
                "包上下文激活超时（{} 秒），已放弃本次激活",
                ACTIVATION_TIMEOUT.as_secs()
            )
        })?
        .context("包上下文激活任务异常退出")?
}

#[cfg(not(windows))]
async fn activate_in_package_context_impl(
    _app_user_model_id: &str,
    _wrapper_path: &Path,
    _wait_port: Option<u16>,
    _watch_process: Option<&str>,
) -> anyhow::Result<PackageContextActivation> {
    bail!("包上下文激活仅在 Windows 上可用（MSIX 包身份是 Windows 专有机制）")
}

#[cfg(windows)]
fn activate_in_package_context_blocking(
    package_family_name: &str,
    app_id: &str,
    wrapper_path: &Path,
    wait_port: Option<u16>,
    watch_process: Option<&str>,
) -> anyhow::Result<PackageContextActivation> {
    let current_exe = std::env::current_exe().ok();
    let spec_path = packaged_exec_spec_path(wrapper_path);
    let primary_target = resolve_activation_target(
        wrapper_path,
        current_exe.as_deref(),
        &spec_path,
        current_exe.as_deref().is_some_and(Path::is_file),
        spec_path.is_file(),
    );
    match run_activation_for_target_blocking(
        package_family_name,
        app_id,
        wrapper_path,
        primary_target,
        wait_port,
        watch_process,
    ) {
        Ok(activation) => Ok(activation),
        Err(primary_error)
            if matches!(primary_target, ActivationTarget::PackagedExecHelper { .. })
                && wrapper_path.is_file() =>
        {
            // 若包上下文下无法直接拉起 GUI helper（例如特殊目录 ACL），自动退回 cmd.exe wrapper。
            run_activation_for_target_blocking(
                package_family_name,
                app_id,
                wrapper_path,
                ActivationTarget::CmdWrapper(wrapper_path),
                wait_port,
                watch_process,
            )
            .with_context(|| format!("无控制台 helper 激活失败（{primary_error:#}），回退 cmd.exe 也失败"))
        }
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn run_activation_for_target_blocking(
    package_family_name: &str,
    app_id: &str,
    wrapper_path: &Path,
    target: ActivationTarget<'_>,
    wait_port: Option<u16>,
    watch_process: Option<&str>,
) -> anyhow::Result<PackageContextActivation> {
    use std::os::windows::process::CommandExt;

    let script = activation_script_for(
        package_family_name,
        app_id,
        target,
        wait_port,
        watch_process,
    )?;
    let powershell = windows_powershell_path(std::env::var_os("SystemRoot").as_deref());
    let arguments = activation_powershell_arguments(&script);
    let log_path = activation_log_path(wrapper_path);
    // 日志只是诊断：建不出来（例如被上一次的进程占着）就丢弃输出，不影响激活本身。
    let (stdout, stderr) = match std::fs::File::create(&log_path)
        .and_then(|log| log.try_clone().map(|log_for_stderr| (log, log_for_stderr)))
    {
        Ok((log, log_for_stderr)) => (Stdio::from(log), Stdio::from(log_for_stderr)),
        Err(_) => (Stdio::null(), Stdio::null()),
    };

    let mut command = Command::new(&powershell);
    command
        .args(&arguments)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
    // issue #2764：这些开关会经 powershell → cmd/helper 一路传给 Codex，先在源头去掉。
    for name in SCRUBBED_CODEX_ENV_VARS {
        command.env_remove(name);
    }

    let started_at = Instant::now();
    let status = command
        .spawn()
        .with_context(|| format!("启动 {} 执行包上下文激活失败", powershell.display()))?
        .wait()
        .context("等待 powershell.exe 执行包上下文激活失败")?;
    let elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let output = std::fs::read(&log_path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();

    let mut command_shape = vec![powershell.to_string_lossy().into_owned()];
    command_shape.extend(arguments);
    let activation =
        PackageContextActivation::from_output(command_shape, status.code(), elapsed_ms, &output);
    if !status.success() {
        bail!(
            "Invoke-CommandInDesktopPackage 激活失败（退出码 {}，{} ms）：{}；完整输出见 {}",
            activation
                .exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            activation.elapsed_ms,
            activation.failure_detail(),
            log_path.display()
        );
    }
    Ok(activation)
}

/// 该实例是否已就绪：CDP 端口能连上并返回 Codex 页面 == 启动成功。
///
/// 判据用 `cdp::endpoint_available_with_timeout(port, 1s)`（要求 `/json` 里确实有 Codex 的页面目标），
/// 不是「端口被占用」——端口被无关进程占着不算就绪；单次探测放宽至 1 秒，避免 Windows 冷启动
/// 期间 `/json` 响应略慢于 300ms 被反复误判超时（#3504）。`timeout` 为 0 表示只探一次。
pub fn wait_for_instance_ready(debug_port: u16, timeout: Duration) -> bool {
    wait_for_instance_ready_with(
        debug_port,
        timeout,
        |port| crate::cdp::endpoint_available_with_timeout(port, Duration::from_secs(1)),
        READY_POLL_INTERVAL,
    )
}

/// [`wait_for_instance_ready`] 的核心。探测与轮询间隔以参数注入，便于确定性地单测。
fn wait_for_instance_ready_with(
    debug_port: u16,
    timeout: Duration,
    is_ready: impl Fn(u16) -> bool,
    poll_interval: Duration,
) -> bool {
    if debug_port == 0 {
        return false;
    }
    let now = Instant::now();
    let Some(deadline) = now.checked_add(timeout) else {
        return is_ready(debug_port);
    };
    loop {
        if is_ready(debug_port) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(poll_interval.min(deadline.saturating_duration_since(now)));
    }
}

/// 兜底：包上下文激活失败或就绪超时后，退回按路径直接启动（保留 launcher 现有行为）。
///
/// 返回子进程 PID；`Err` 表示连兜底都起不来，调用方必须如实报错，不能静默成功。
///
/// 环境变量与 wrapper 保持一致（`CODEX_PLUS_STATE_DIR` + `CODEX_PLUS_MULTI_INSTANCE=1`）：
/// 两条路径如果实例身份不一致，兜底会落到主实例的状态目录上——正是 `paths::STATE_DIR_ENV`
/// 文档里记录过的坑。注意按路径启动的进程没有 MSIX 包身份，在打包版上它很可能立刻退出，
/// 所以这只是「至少不比现状更差」的兜底，不是等价替代。
pub fn fallback_direct_launch(
    executable: &Path,
    args: &[String],
    state_dir: &Path,
) -> anyhow::Result<u32> {
    fallback_direct_launch_with_env(executable, args, state_dir, &[])
}

pub fn fallback_direct_launch_with_env(
    executable: &Path,
    args: &[String],
    state_dir: &Path,
    extra_env: &[(&str, String)],
) -> anyhow::Result<u32> {
    let child = direct_launch_command_with_env(executable, args, state_dir, extra_env)
        .spawn()
        .with_context(|| format!("按路径启动 Codex 失败：{}", executable.display()))?;
    // 句柄直接丢弃：子进程继续跑（std 的 Child drop 不会杀进程），调用方按 PID 跟踪。
    Ok(child.id())
}

#[allow(dead_code)]
fn direct_launch_command(executable: &Path, args: &[String], state_dir: &Path) -> Command {
    direct_launch_command_with_env(executable, args, state_dir, &[])
}

fn direct_launch_command_with_env(
    executable: &Path,
    args: &[String],
    state_dir: &Path,
    extra_env: &[(&str, String)],
) -> Command {
    let mut command = Command::new(executable);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // 与 wrapper / PowerShell 激活保持一致：清掉会干扰 Codex 正常启动的环境变量。
    for name in SCRUBBED_CODEX_ENV_VARS {
        command.env_remove(name);
    }
    command
        .env(STATE_DIR_ENV, state_dir)
        .env("CODEX_PLUS_MULTI_INSTANCE", "1")
        // 与 wrapper 一致：回环地址不走系统代理（issue #3131）。
        .envs(crate::proxy::codex_launch_no_proxy_env())
        .envs(extra_env.iter().map(|(k, v)| (*k, v.as_str())));
    if let Some(user_data_dir) = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--user-data-dir="))
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        command.env("CODEX_ELECTRON_USER_DATA_PATH", user_data_dir);
    } else {
        command.env_remove("CODEX_ELECTRON_USER_DATA_PATH");
    }
    if let Some(dir) = executable
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
    {
        command.current_dir(dir);
    }
    command
}

/// 路径写进 `.cmd` 的字面量：`%` 必须写成 `%%`，否则 cmd 会当变量展开。
///
/// 双引号/换行是 Windows 路径的非法字符，出现即拒绝，避免脚本被注入（也避免赋值的引号
/// 被提前闭合）。`!` 不需要转义：脚本只 `setlocal`，没开 delayedexpansion。
fn batch_path_literal(path: &Path) -> anyhow::Result<String> {
    Ok(path_text(path)?.replace('%', "%%"))
}

/// 路径 → 字符串，并挡掉无法安全拼进脚本的字符。
fn path_text(path: &Path) -> anyhow::Result<String> {
    let text = path.to_string_lossy();
    if text.is_empty() {
        bail!("路径不能为空");
    }
    if text.contains('"') || text.contains('\r') || text.contains('\n') {
        bail!("路径包含无法写进启动脚本的字符（引号或换行）：{text}");
    }
    Ok(text.into_owned())
}

/// PowerShell 单引号字符串字面量：内部的 `'` 用 `''` 转义。
///
/// PowerShell 词法分析器会把 Unicode 弯单引号（U+2018..=U+201B）当作单引号边界解析，
/// 可能导致字符串提前闭合引发命令注入，因此直接拒绝。
fn powershell_literal(value: &str) -> anyhow::Result<String> {
    if value.is_empty() {
        bail!("PowerShell 参数不能为空");
    }
    if value.contains('\r') || value.contains('\n') || value.contains('\0') {
        bail!("PowerShell 参数包含不可见控制字符，拒绝拼进命令：{value}");
    }
    if value
        .chars()
        .any(|ch| matches!(ch, '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}'))
    {
        bail!("PowerShell 参数包含 Unicode 单引号字符，拒绝拼进命令：{value}");
    }
    Ok(value.replace('\'', "''"))
}

/// 只认 `PID=<数字>` 这一种输出，避免把 cmdlet 的其它数字输出误当成进程号。
fn parse_reported_process_id(stdout: &str) -> Option<u32> {
    stdout.lines().find_map(|line| {
        line.trim()
            .strip_prefix("PID=")
            .and_then(|value| value.trim().parse::<u32>().ok())
            .filter(|id| *id != UNKNOWN_PROCESS_ID)
    })
}

/// 解析 `SEEN_PIDS=1,2,3`。标记存在但为空表示「观察了、没见到」，返回空列表；
/// 无法解析的片段跳过。
fn parse_seen_process_ids(output: &str) -> Option<Vec<u32>> {
    let value = output
        .lines()
        .find_map(|line| line.trim().strip_prefix("SEEN_PIDS="))?;
    let mut ids = value
        .split(',')
        .filter_map(|part| part.trim().parse::<u32>().ok())
        .filter(|id| *id != UNKNOWN_PROCESS_ID)
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    Some(ids)
}

/// 取第一行以 `key` 开头的标记值（去掉首尾空白）；值为空视为没有。
fn activation_marker<'a>(output: &'a str, key: &str) -> Option<&'a str> {
    output.lines().find_map(|line| {
        line.trim()
            .strip_prefix(key)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

fn first_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// 按字符截断（不切坏多字节字符），超出时以 `…` 结尾。
fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(limit).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::thread;

    #[test]
    fn prepared_wrapper_receipt_matches_reselected_script_port() {
        let temp = tempfile::tempdir().unwrap();
        let busy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let preferred = busy.local_addr().unwrap().port();
        let wrapper = prepare_wrapper_script_with_port(
            temp.path(),
            Path::new("/app/ChatGPT.exe"),
            &temp.path().join("home"),
            &temp.path().join("sqlite"),
            &temp.path().join("user data"),
            preferred,
            &[],
        )
        .unwrap();
        assert_ne!(wrapper.debug_port, preferred);
        let script = std::fs::read_to_string(wrapper.path).unwrap();
        assert!(script.contains(&format!("--remote-debugging-port={}", wrapper.debug_port)));
        assert!(script.contains(&format!(
            "--remote-allow-origins=http://127.0.0.1:{}",
            wrapper.debug_port
        )));
        assert!(!script.contains(&format!("--remote-debugging-port={preferred}")));
    }

    const AUMID: &str = "OpenAI.Codex_2p2nqsd0c76g0!App";
    /// Windows 形式的路径只在字面量断言里用：macOS 上 `Path::parent()` 按 `/` 切分，
    /// 对 `C:\a\b.exe` 取不到目录，所以涉及 `cd /d` 的用例一律用 `/` 分隔的路径。
    const WINDOWS_EXE: &str =
        r"C:\Program Files\WindowsApps\OpenAI.Codex_1.2.3_x64__2p2nqsd0c76g0\app\ChatGPT.exe";

    /// 写死端口号会让测试在「该端口恰好被并行跑的其它测试/进程占着」时假失败，
    /// 所以每次现取一个空闲回环端口。
    fn free_port() -> u16 {
        let port = crate::ports::find_available_loopback_port();
        assert!(port > 0, "测试环境应能分配空闲回环端口");
        port
    }

    #[test]
    fn wrapper_script_carries_instance_identity_ports_and_user_data_dir() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("instance 1").join(".codex-session-delete");
        let executable = Path::new("/Applications/Codex App/Contents/app/ChatGPT.exe");
        let codex_home = Path::new("/Users/a b/.codex");
        let sqlite_home = Path::new("/Users/a b/.codex-sqlite");
        let user_data_dir = Path::new("/Users/a b/Codex++/instance 1/user-data");
        let port = free_port();

        let script = build_wrapper_script(
            &state_dir,
            executable,
            codex_home,
            sqlite_home,
            user_data_dir,
            port,
            &[],
        )
        .unwrap();

        assert!(script.starts_with("@echo off\r\n"));
        assert!(script.ends_with("endlocal\r\n"));
        assert!(script.contains("setlocal\r\n"));
        assert!(script.contains("set \"CODEX_HOME=/Users/a b/.codex\"\r\n"));
        assert!(script.contains("set \"CODEX_SQLITE_HOME=/Users/a b/.codex-sqlite\"\r\n"));
        assert!(script.contains(
            "set \"CODEX_ELECTRON_USER_DATA_PATH=/Users/a b/Codex++/instance 1/user-data\"\r\n"
        ));
        assert!(script.contains(&format!(
            "set \"CODEX_PLUS_STATE_DIR={}\"\r\n",
            state_dir.display()
        )));
        assert!(script.contains("set \"CODEX_PLUS_MULTI_INSTANCE=1\"\r\n"));
        assert!(script.contains(&format!("--remote-debugging-port={port}")));
        assert!(script.contains(&format!("--remote-allow-origins=http://127.0.0.1:{port}")));
        assert!(script.contains("--user-data-dir=\"/Users/a b/Codex++/instance 1/user-data\""));
        // start 的第一个参数必须是空标题，否则含空格的 exe 路径会被当成窗口标题。
        assert!(script.contains(&format!(
            "start \"\" /b \"/Applications/Codex App/Contents/app/ChatGPT.exe\" \
             --remote-debugging-port={port}"
        )));
        assert!(script.contains("cd /d \"/Applications/Codex App/Contents/app\"\r\n"));
        // .cmd 一律 CRLF：LF 的批处理在 cmd.exe 上行为不可靠。
        // （不能用 `str::lines()`：它会顺手把 `\r` 吃掉。）
        assert!(
            script
                .split('\n')
                .all(|line| line.is_empty() || line.ends_with('\r'))
        );
    }

    #[test]
    fn wrapper_script_quotes_windows_style_paths_with_spaces() {
        let script = build_wrapper_script(
            Path::new(r"C:\Users\a b\.codex-session-delete"),
            Path::new(WINDOWS_EXE),
            Path::new(r"C:\Users\a b\.codex"),
            Path::new(r"C:\Users\a b\.codex-sqlite"),
            Path::new(r"C:\Users\a b\AppData\Local\Codex++\instance 1\user data"),
            free_port(),
            &[],
        )
        .unwrap();

        assert!(script.contains(&format!("start \"\" /b \"{WINDOWS_EXE}\"")));
        assert!(script.contains(
            "--user-data-dir=\"C:\\Users\\a b\\AppData\\Local\\Codex++\\instance 1\\user data\""
        ));
        assert!(script.contains("set \"CODEX_HOME=C:\\Users\\a b\\.codex\""));
        assert!(script.contains(
            "set \"CODEX_ELECTRON_USER_DATA_PATH=C:\\Users\\a b\\AppData\\Local\\Codex++\\instance 1\\user data\""
        ));
    }

    #[test]
    fn wrapper_script_escapes_percent_signs_for_batch() {
        let script = build_wrapper_script(
            Path::new(r"C:\state\%TEMP%\1"),
            Path::new(r"C:\app\ChatGPT.exe"),
            Path::new(r"C:\codex 100%"),
            Path::new(r"C:\sqlite"),
            Path::new(r"C:\user data"),
            9401,
            &[],
        )
        .unwrap();
        assert!(script.contains("set \"CODEX_ELECTRON_USER_DATA_PATH=C:\\user data\"\r\n"));

        // `%` 不转义会被 cmd 当成变量展开，实例路径就被改写了。
        assert!(script.contains("set \"CODEX_HOME=C:\\codex 100%%\""));
        assert!(script.contains("set \"CODEX_PLUS_STATE_DIR=C:\\state\\%%TEMP%%\\1\""));
    }

    #[test]
    fn wrapper_script_rejects_paths_that_would_break_out_of_quotes() {
        let error = build_wrapper_script(
            Path::new("C:\\state\" & calc & \""),
            Path::new(r"C:\app\ChatGPT.exe"),
            Path::new(r"C:\codex"),
            Path::new(r"C:\sqlite"),
            Path::new(r"C:\user data"),
            9401,
            &[],
        )
        .unwrap_err();

        assert!(error.to_string().contains("无法写进启动脚本"));
    }

    #[test]
    fn wrapper_script_omits_working_directory_when_executable_has_no_parent() {
        let script = build_wrapper_script(
            Path::new("state"),
            Path::new("ChatGPT.exe"),
            Path::new("codex"),
            Path::new("sqlite"),
            Path::new("user-data"),
            9401,
            &[],
        )
        .unwrap();

        assert!(!script.contains("cd /d"));
    }

    #[test]
    fn wrapper_script_uses_available_port_from_the_known_pool() {
        // 请求的端口被真实占用（且不是 Codex CDP 端点）时，退回候选池里的可用端口。
        let busy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let busy_port = busy.local_addr().unwrap().port();
        let free_port = crate::ports::find_available_loopback_port();
        assert_ne!(busy_port, free_port);

        let script = build_wrapper_script(
            Path::new("/state"),
            Path::new("/app/ChatGPT.exe"),
            Path::new("/codex"),
            Path::new("/sqlite"),
            Path::new("/user-data"),
            busy_port,
            &[free_port],
        )
        .unwrap();

        assert!(script.contains(&format!("--remote-debugging-port={free_port}")));
        assert!(script.contains(&format!(
            "--remote-allow-origins=http://127.0.0.1:{free_port}"
        )));
    }

    #[test]
    fn debug_port_prefers_the_requested_port_when_usable() {
        // 能绑定 → 直接用。
        assert_eq!(
            select_debug_port_with(9229, &[9301], |port| port == 9229, |_| false, || 9400),
            Some(9229)
        );
        // 已被 Codex 自己的 CDP 端点占用 → 也沿用（否则注入会打到另一个端口）。
        assert_eq!(
            select_debug_port_with(9229, &[9301], |_| false, |port| port == 9229, || 9400),
            Some(9229)
        );
    }

    #[test]
    fn debug_port_falls_back_to_known_pool_then_to_system_choice() {
        assert_eq!(
            select_debug_port_with(
                9229,
                &[0, 9229, 9301, 9302],
                |port| port == 9302,
                |_| false,
                || 9400
            ),
            Some(9302)
        );
        assert_eq!(
            select_debug_port_with(0, &[], |_| false, |_| false, || 9400),
            Some(9400)
        );
        // 连系统分配都拿不到端口时如实返回 None，让调用方报错而不是拿 0 去启动。
        assert_eq!(
            select_debug_port_with(0, &[0], |_| false, |_| false, || 0),
            None
        );
    }

    #[test]
    fn write_wrapper_script_uses_a_fixed_name_inside_the_state_dir() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("instance").join("state");

        let path = write_wrapper_script(&state_dir, "@echo off\r\nendlocal\r\n").unwrap();

        assert_eq!(path, state_dir.join(WRAPPER_FILE_NAME));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "@echo off\r\nendlocal\r\n"
        );
    }

    #[test]
    fn prepare_wrapper_script_builds_and_writes_in_one_step() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("instance state");
        let port = free_port();

        let path = prepare_wrapper_script(
            &state_dir,
            Path::new("/app dir/ChatGPT.exe"),
            Path::new("/codex"),
            Path::new("/sqlite"),
            Path::new("/user data"),
            port,
            &[],
        )
        .unwrap();

        assert_eq!(path, state_dir.join(WRAPPER_FILE_NAME));
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains(&format!("--remote-debugging-port={port}")));
        assert!(content.contains("--user-data-dir=\"/user data\""));
    }

    #[test]
    fn activation_script_targets_the_package_family_name_and_app_id() {
        let script =
            activation_script(AUMID, Path::new(r"C:\state dir\packaged-launch.cmd"), None).unwrap();

        assert!(script.contains("-PackageFamilyName 'OpenAI.Codex_2p2nqsd0c76g0'"));
        assert!(script.contains("-AppId 'App'"));
        assert!(script.contains("-Command 'cmd.exe'"));
        assert!(script.contains(r#"-Args '/d /c "C:\state dir\packaged-launch.cmd"'"#));
        assert!(script.contains("-PreventBreakaway"));
        assert!(script.contains("$ErrorActionPreference = 'Stop'"));
        // 脚本里只允许出现包身份、路径与 PID 标记：不能带凭据。
        let lowered = script.to_ascii_lowercase();
        assert!(!lowered.contains("auth.json"));
        assert!(!lowered.contains("token"));
        assert!(!lowered.contains("api_key"));
    }

    #[test]
    fn activation_script_escapes_single_quotes_in_the_wrapper_path() {
        let script = activation_script(AUMID, Path::new(r"C:\Users\O'Brien\w.cmd"), None).unwrap();

        assert!(script.contains(r#"-Args '/d /c "C:\Users\O''Brien\w.cmd"'"#));
    }

    #[test]
    fn activation_script_rejects_unicode_smart_single_quotes() {
        for quote in ['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'] {
            let wrapper = format!(r"C:\Users\bad{quote};calc\w.cmd");
            assert!(
                activation_script(AUMID, Path::new(&wrapper), None).is_err(),
                "Unicode smart quote {quote:?} must be rejected in wrapper path"
            );
            let watch = format!("ChatGPT{quote};calc");
            assert!(
                activation_script_watching(
                    AUMID,
                    Path::new(r"C:\s\w.cmd"),
                    Some(9229),
                    Some(&watch),
                )
                .is_err(),
                "Unicode smart quote {quote:?} must be rejected in watch_process"
            );
        }
    }

    #[test]
    fn activation_script_rejects_malformed_aumids() {
        let wrapper = Path::new("w.cmd");
        for aumid in [
            "",
            "OpenAI.Codex_2p2nqsd0c76g0",
            "!App",
            "OpenAI.Codex_2p2nqsd0c76g0!",
            "OpenAI.Codex_2p2nqsd0c76g0!App!Extra",
        ] {
            assert!(
                activation_script(aumid, wrapper, None).is_err(),
                "AUMID 应当被拒绝：{aumid}"
            );
        }
    }

    #[test]
    fn activation_powershell_arguments_match_the_non_interactive_form() {
        assert_eq!(
            activation_powershell_arguments("Get-Date"),
            vec![
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                "Get-Date"
            ]
        );
    }

    #[test]
    fn activation_script_reports_host_and_cmdlet_errors_without_waiting_by_default() {
        let script = activation_script(AUMID, Path::new(r"C:\s\w.cmd"), None).unwrap();

        assert!(script.contains("\"HOST=$($PSVersionTable.PSVersion);X64="));
        // cmdlet 抛错要带上异常类型 / HRESULT / 消息，并以非零码退出（issue #2747 丢了原因）。
        assert!(script.contains("try { $created = Invoke-CommandInDesktopPackage "));
        assert!(script.contains("\"ERROR=$($_.Exception.GetType().FullName) 0x$('{0:X8}' -f"));
        assert!(script.contains("exit 1 }"));
        assert!(script.contains("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8"));
        // 多开路径不要求宿主等端口：激活后立即退出，保持原行为。
        assert!(!script.contains("PORT_READY"));
        assert!(!script.contains("TcpClient"));
        assert!(script.ends_with("if ($created -and $created.Id) { \"PID=$($created.Id)\" }"));
    }

    #[test]
    fn activation_script_keeps_the_host_alive_until_the_debug_port_listens() {
        let script = activation_script(AUMID, Path::new(r"C:\s\w.cmd"), Some(9229)).unwrap();

        let pid_marker = script.find("\"PID=$($created.Id)\"").unwrap();
        let wait = script
            .find("ConnectAsync('127.0.0.1', 9229).Wait(500)")
            .unwrap();
        assert!(pid_marker < wait, "先报 PID，再在宿主里等端口");
        assert!(script.contains(&format!(
            "[DateTime]::UtcNow.AddSeconds({HOST_PORT_WAIT_SECS})"
        )));
        assert!(script.ends_with("\"PORT_READY=$([int]$ready)\""));
        // 端口 0 没有意义，不生成等待段。
        let no_wait = activation_script(AUMID, Path::new(r"C:\s\w.cmd"), Some(0)).unwrap();
        assert!(!no_wait.contains("PORT_READY"));
    }

    #[test]
    fn host_port_wait_fits_inside_the_activation_timeout() {
        // 宿主等端口的时长必须留出 PowerShell 启动的余量，否则正常启动也会被判超时。
        const { assert!(HOST_PORT_WAIT_SECS + 5 <= 30) };
    }

    #[test]
    fn powershell_path_prefers_the_system_copy_over_path_lookup() {
        let path = windows_powershell_path(Some(std::ffi::OsStr::new(r"C:\Windows")));
        let components: Vec<_> = path
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect();
        assert!(components.ends_with(&[
            "System32".to_string(),
            "WindowsPowerShell".to_string(),
            "v1.0".to_string(),
            "powershell.exe".to_string(),
        ]));
        assert_eq!(
            windows_powershell_path(None),
            PathBuf::from("powershell.exe")
        );
        assert_eq!(
            windows_powershell_path(Some(std::ffi::OsStr::new(""))),
            PathBuf::from("powershell.exe")
        );
    }

    #[test]
    fn activation_log_sits_next_to_the_wrapper() {
        let wrapper = Path::new("state").join(MAIN_WRAPPER_FILE_NAME);
        assert_eq!(
            activation_log_path(&wrapper),
            Path::new("state").join("packaged-launch-main.activation.log")
        );
        assert_eq!(
            activation_log_path(&Path::new("state").join(WRAPPER_FILE_NAME)),
            Path::new("state").join("packaged-launch.activation.log")
        );
    }

    #[test]
    fn activation_report_parses_markers_from_the_host_output() {
        let output = "HOST=5.1.26100.1;X64=True\r\nPID=111628\r\nPORT_READY=0\r\n";
        let report = PackageContextActivation::from_output(
            vec!["powershell.exe".to_string()],
            Some(0),
            1234,
            output,
        );
        assert_eq!(report.process_id, 111628);
        assert_eq!(report.host.as_deref(), Some("5.1.26100.1;X64=True"));
        assert_eq!(report.port_ready_in_host, Some(false));
        assert_eq!(report.exit_code, Some(0));
        assert_eq!(report.elapsed_ms, 1234);

        let ready = PackageContextActivation::from_output(Vec::new(), Some(0), 0, "PORT_READY=1");
        assert_eq!(ready.port_ready_in_host, Some(true));
        assert_eq!(ready.process_id, UNKNOWN_PROCESS_ID);
        let silent = PackageContextActivation::from_output(Vec::new(), Some(0), 0, "");
        assert_eq!(silent.port_ready_in_host, None);
        assert_eq!(silent.host, None);
        // UTF-8 输出可能带 BOM：第一行的标记照样要认出来。
        let with_bom = PackageContextActivation::from_output(
            Vec::new(),
            Some(0),
            0,
            "\u{feff}HOST=5.1;X64=True",
        );
        assert_eq!(with_bom.host.as_deref(), Some("5.1;X64=True"));
    }

    #[test]
    fn activation_failure_detail_prefers_the_error_marker_over_other_lines() {
        let report = PackageContextActivation::from_output(
            Vec::new(),
            Some(1),
            10,
            "HOST=5.1;X64=True\r\nERROR=System.UnauthorizedAccessException 0x80070005: 拒绝访问。\r\n",
        );
        assert_eq!(
            report.failure_detail(),
            "System.UnauthorizedAccessException 0x80070005: 拒绝访问。"
        );

        // 没有 ERROR 标记时跳过 HOST 等标记行，取真正的错误输出。
        let stderr_only = PackageContextActivation::from_output(
            Vec::new(),
            Some(1),
            10,
            "HOST=5.1;X64=True\r\n\r\nInvoke-CommandInDesktopPackage : 无法识别\r\n",
        );
        assert_eq!(
            stderr_only.failure_detail(),
            "Invoke-CommandInDesktopPackage : 无法识别"
        );
        let empty = PackageContextActivation::from_output(Vec::new(), Some(1), 10, "HOST=5.1");
        assert_eq!(empty.failure_detail(), "（无错误输出）");
    }

    #[test]
    fn activation_report_truncates_long_output_on_char_boundaries() {
        let long = "错".repeat(ACTIVATION_OUTPUT_LIMIT + 10);
        let report = PackageContextActivation::from_output(Vec::new(), Some(1), 0, &long);
        assert_eq!(report.output.chars().count(), ACTIVATION_OUTPUT_LIMIT + 1);
        assert!(report.output.ends_with('…'));
        assert_eq!(truncate_chars("短", 5), "短");
    }

    #[test]
    fn scrubbed_env_vars_cover_electron_node_mode_and_keep_codex_identity() {
        for name in ["ELECTRON_RUN_AS_NODE", "ELECTRON_NO_ASAR", "NODE_OPTIONS"] {
            assert!(SCRUBBED_CODEX_ENV_VARS.contains(&name), "{name}");
        }
        // 用户有意设置的 Codex 数据目录 / Codex++ 状态目录不能被清掉。
        for name in ["CODEX_HOME", "CODEX_SQLITE_HOME", STATE_DIR_ENV, "PATH"] {
            assert!(!SCRUBBED_CODEX_ENV_VARS.contains(&name), "{name}");
        }
        assert_eq!(
            present_scrubbed_env_vars(|name| name == "NODE_OPTIONS" || name == "PATH"),
            vec!["NODE_OPTIONS"]
        );
        assert!(present_scrubbed_env_vars(|_| false).is_empty());
    }

    #[test]
    fn elevated_packaged_launch_keeps_codex_from_de_elevating() {
        let extra = vec!["--lang=zh-CN".to_string()];
        // 未提权：参数原样不变。
        assert_eq!(packaged_launch_extra_args(&extra, false), extra);
        // 提权：补上 Chromium 的降权豁免开关（issue #2789）。
        assert_eq!(
            packaged_launch_extra_args(&extra, true),
            vec!["--lang=zh-CN".to_string(), "--do-not-de-elevate".to_string()]
        );
        // 用户已写过（大小写、首尾空白不同）时不重复添加。
        let user = vec![" --Do-Not-De-Elevate ".to_string()];
        assert_eq!(packaged_launch_extra_args(&user, true), user);
        // 只认完整开关名，前缀相同的别的开关不算。
        let similar = vec!["--do-not-de-elevate-later".to_string()];
        assert_eq!(packaged_launch_extra_args(&similar, true).len(), 2);
    }

    #[test]
    fn elevated_main_wrapper_passes_do_not_de_elevate_to_codex() {
        let args = packaged_launch_extra_args(&[], true);
        let mut launch_args = vec!["--remote-debugging-port=9229".to_string()];
        launch_args.extend(args);
        let script =
            build_main_instance_wrapper_script(Path::new(r"C:\app\ChatGPT.exe"), &launch_args)
                .unwrap();
        assert!(script.contains(
            "start \"\" /b \"C:\\app\\ChatGPT.exe\" --remote-debugging-port=9229 --do-not-de-elevate\r\n"
        ));
    }

    #[test]
    fn aumid_activation_timeout_is_typed_and_actionable() {
        let error = anyhow::Error::new(AumidActivationTimedOut { seconds: 20 });
        assert_eq!(
            error.downcast_ref::<AumidActivationTimedOut>(),
            Some(&AumidActivationTimedOut { seconds: 20 })
        );
        assert!(error.to_string().contains("20 秒内没有返回"));
        let message = aumid_activation_timed_out_message(20, "ChatGPT.exe");
        assert!(message.contains("20 秒"));
        assert!(message.contains("已挂起"));
        assert!(message.contains("ChatGPT.exe"));
        assert!(AUMID_ACTIVATION_CALL_TIMEOUT >= Duration::from_secs(10));
    }

    #[test]
    fn both_wrappers_clear_the_scrubbed_env_vars_before_starting_codex() {
        let main = build_main_instance_wrapper_script(
            Path::new(r"C:\app\ChatGPT.exe"),
            &["--remote-debugging-port=9229".to_string()],
        )
        .unwrap();
        let multi = build_wrapper_script_for_port(
            Path::new(r"C:\state"),
            Path::new(r"C:\app\ChatGPT.exe"),
            Path::new(r"C:\home"),
            Path::new(r"C:\home"),
            Path::new(r"C:\user-data"),
            9333,
        )
        .unwrap();
        for script in [&main, &multi] {
            let start = script.find("start \"\" /b").unwrap();
            for name in SCRUBBED_CODEX_ENV_VARS {
                let clear = script
                    .find(&format!("set \"{name}=\"\r\n"))
                    .unwrap_or_else(|| panic!("缺少清除 {name}：{script}"));
                assert!(clear < start, "{name} 必须在 start 之前清掉");
            }
        }
    }

    #[test]
    fn both_wrappers_bypass_proxies_for_loopback_before_starting_codex() {
        // issue #3131：包视图里的失效系统代理不能拦走发往本地网关的请求。
        let main = build_main_instance_wrapper_script(
            Path::new(r"C:\app\ChatGPT.exe"),
            &["--remote-debugging-port=9229".to_string()],
        )
        .unwrap();
        let multi = build_wrapper_script_for_port(
            Path::new(r"C:\state"),
            Path::new(r"C:\app\ChatGPT.exe"),
            Path::new(r"C:\home"),
            Path::new(r"C:\home"),
            Path::new(r"C:\user-data"),
            9333,
        )
        .unwrap();
        for script in [&main, &multi] {
            let start = script.find("start \"\" /b").unwrap();
            let set = script
                .find("set \"NO_PROXY=")
                .unwrap_or_else(|| panic!("缺少 NO_PROXY：{script}"));
            assert!(set < start, "NO_PROXY 必须在 start 之前设置");
            let line = script[set..].lines().next().unwrap();
            // 继承的 NO_PROXY 因测试环境而异，只要求回环三项都在。
            for host in ["localhost", "127.0.0.1", "::1"] {
                assert!(line.split(['=', ',', '"']).any(|entry| entry == host), "{line}");
            }
        }
    }

    #[test]
    fn no_proxy_line_escapes_percent_and_drops_unsafe_entries() {
        let mut script = String::new();
        push_no_proxy_line(&mut script, "a%b, bad\"entry ,10.0.0.0/8,localhost,127.0.0.1,::1");
        assert_eq!(script, "set \"NO_PROXY=a%%b,10.0.0.0/8,localhost,127.0.0.1,::1\"\r\n");
        let mut empty = String::new();
        push_no_proxy_line(&mut empty, " , ");
        assert!(empty.is_empty());
    }

    #[test]
    fn reported_process_id_requires_the_explicit_pid_marker() {
        assert_eq!(parse_reported_process_id("PID=4321\r\n"), Some(4321));
        assert_eq!(
            parse_reported_process_id("noise\r\n  PID=77  \r\n"),
            Some(77)
        );
        // 没有标记的裸数字、非数字、哨兵 0 都不算 PID。
        assert_eq!(parse_reported_process_id("4321"), None);
        assert_eq!(parse_reported_process_id("PID=abc"), None);
        assert_eq!(parse_reported_process_id("PID=0"), None);
        assert_eq!(parse_reported_process_id(""), None);
    }

    #[test]
    fn first_non_empty_line_skips_blank_lines() {
        assert_eq!(
            first_non_empty_line("\r\n  \r\n激活失败\r\n"),
            Some("激活失败".to_string())
        );
        assert_eq!(first_non_empty_line("   \r\n"), None);
    }

    #[test]
    fn known_process_id_filters_the_unknown_sentinel() {
        let launch = PackagedContextLaunch {
            app_user_model_id: AUMID.to_string(),
            wrapper_path: PathBuf::from("w.cmd"),
            process_id: Some(UNKNOWN_PROCESS_ID),
        };
        assert_eq!(launch.known_process_id(), None);

        let launch = PackagedContextLaunch {
            process_id: Some(4242),
            ..launch
        };
        assert_eq!(launch.known_process_id(), Some(4242));
    }

    #[test]
    fn instance_ready_polls_until_the_endpoint_answers() {
        let probes = Cell::new(0);

        let ready = wait_for_instance_ready_with(
            9229,
            Duration::from_millis(500),
            |_| {
                probes.set(probes.get() + 1);
                probes.get() >= 3
            },
            Duration::from_millis(1),
        );

        assert!(ready);
        assert_eq!(probes.get(), 3);
    }

    #[test]
    fn instance_ready_keeps_probing_until_the_deadline() {
        let probes = Cell::new(0);

        let ready = wait_for_instance_ready_with(
            9229,
            Duration::from_millis(30),
            |_| {
                probes.set(probes.get() + 1);
                false
            },
            Duration::from_millis(1),
        );

        assert!(!ready);
        assert!(probes.get() > 1);
    }

    #[test]
    fn instance_ready_probes_exactly_once_when_timeout_is_zero() {
        for answer in [false, true] {
            let probes = Cell::new(0);
            let ready = wait_for_instance_ready_with(
                9229,
                Duration::ZERO,
                |_| {
                    probes.set(probes.get() + 1);
                    answer
                },
                Duration::from_millis(1),
            );
            assert_eq!(ready, answer);
            assert_eq!(probes.get(), 1);
        }
    }

    #[test]
    fn instance_ready_rejects_a_zero_port() {
        assert!(!wait_for_instance_ready(0, Duration::from_millis(10)));
    }

    fn serve_cdp_once(build_body: impl FnOnce(u16) -> String) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = build_body(port);
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (port, handle)
    }

    #[test]
    fn instance_ready_accepts_a_real_codex_cdp_endpoint() {
        let (port, server) = serve_cdp_once(|port| {
            format!(
                r#"[{{"id":"codex","type":"page","title":"Codex","url":"app://-/index.html","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/1"}}]"#
            )
        });

        assert!(wait_for_instance_ready(port, Duration::from_secs(2)));
        server.join().unwrap();
    }

    #[test]
    fn instance_ready_rejects_an_ordinary_http_endpoint() {
        // 端口上确实有 HTTP 服务、但不是 Codex 的 CDP：不能判成就绪。
        let (port, server) = serve_cdp_once(|_| r#"{"status":"ok"}"#.to_string());

        assert!(!wait_for_instance_ready(port, Duration::from_millis(300)));
        server.join().unwrap();
    }

    #[test]
    fn direct_launch_command_carries_the_instance_identity() {
        let state_dir = Path::new("/state/instance 1");
        let args = vec![
            "--remote-debugging-port=9401".to_string(),
            "--user-data-dir=/user data".to_string(),
        ];

        let command = direct_launch_command(
            Path::new("/Applications/Codex App/ChatGPT.exe"),
            &args,
            state_dir,
        );

        assert_eq!(
            command.get_program(),
            std::ffi::OsStr::new("/Applications/Codex App/ChatGPT.exe")
        );
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            args.iter().map(std::ffi::OsStr::new).collect::<Vec<_>>()
        );
        assert_eq!(
            command.get_current_dir(),
            Some(Path::new("/Applications/Codex App"))
        );
        let envs = command.get_envs().collect::<Vec<_>>();
        assert!(envs.contains(&(
            std::ffi::OsStr::new("CODEX_PLUS_STATE_DIR"),
            Some(std::ffi::OsStr::new("/state/instance 1"))
        )));
        assert!(envs.contains(&(
            std::ffi::OsStr::new("CODEX_PLUS_MULTI_INSTANCE"),
            Some(std::ffi::OsStr::new("1"))
        )));
        assert!(envs.contains(&(
            std::ffi::OsStr::new("CODEX_ELECTRON_USER_DATA_PATH"),
            Some(std::ffi::OsStr::new("/user data"))
        )));
    }

    #[test]
    fn direct_launch_command_clears_inherited_electron_user_data_without_an_override() {
        let command = direct_launch_command(
            Path::new("/Applications/Codex App/ChatGPT.exe"),
            &[],
            Path::new("/state/instance 1"),
        );

        let envs = command.get_envs().collect::<Vec<_>>();
        assert!(envs.contains(&(
            std::ffi::OsStr::new("CODEX_ELECTRON_USER_DATA_PATH"),
            None
        )));
        for name in SCRUBBED_CODEX_ENV_VARS {
            assert!(
                envs.contains(&(std::ffi::OsStr::new(name), None)),
                "direct_launch_command 必须清除 {name}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn fallback_direct_launch_spawns_the_executable_and_reports_its_pid() {
        let executable = Path::new("/usr/bin/true");
        if !executable.exists() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();

        let pid = fallback_direct_launch(executable, &[], temp.path()).unwrap();

        assert!(pid > 0);
    }

    #[test]
    fn main_instance_wrapper_starts_exe_with_debug_args_and_no_instance_env() {
        let script = build_main_instance_wrapper_script(
            Path::new(r"C:\Program Files\WindowsApps\OpenAI.Codex_1_x64__p\app\ChatGPT.exe"),
            &[
                "--remote-debugging-port=9229".to_string(),
                "--remote-allow-origins=http://127.0.0.1:9229".to_string(),
                r"--user-data-dir=C:\Users\a b\100%\x&y".to_string(),
            ],
        )
        .unwrap();

        assert!(script.contains("\r\n"));
        assert!(!script.contains("CODEX_PLUS_MULTI_INSTANCE"));
        assert!(!script.contains("CODEX_HOME"));
        assert!(!script.contains(STATE_DIR_ENV));
        assert!(script.contains(
            "start \"\" /b \"C:\\Program Files\\WindowsApps\\OpenAI.Codex_1_x64__p\\app\\ChatGPT.exe\" \
             --remote-debugging-port=9229 --remote-allow-origins=http://127.0.0.1:9229 \
             \"--user-data-dir=C:\\Users\\a b\\100%%\\x&y\"\r\n"
        ));
    }

    #[test]
    fn main_instance_wrapper_rejects_quotes_in_arguments() {
        let error = build_main_instance_wrapper_script(
            Path::new(r"C:\app\ChatGPT.exe"),
            &["--flag=\"x\" & calc".to_string()],
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("引号"));
    }

    #[test]
    fn prepare_main_instance_wrapper_writes_separate_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = prepare_main_instance_wrapper(
            temp.path(),
            Path::new(r"C:\app\ChatGPT.exe"),
            &["--remote-debugging-port=9229".to_string()],
        )
        .unwrap();
        assert_eq!(path, temp.path().join(MAIN_WRAPPER_FILE_NAME));
        assert_ne!(MAIN_WRAPPER_FILE_NAME, WRAPPER_FILE_NAME);
        assert!(
            std::fs::read_to_string(path)
                .unwrap()
                .contains("--remote-debugging-port=9229")
        );
    }

    #[test]
    fn aumid_watch_reports_ready_as_soon_as_cdp_is_available() {
        let start = Instant::now();
        let mut watch = AumidActivationWatch::new(start);
        assert_eq!(
            watch.observe(start, true, Some(false)),
            AumidActivationVerdict::Ready
        );
    }

    #[test]
    fn aumid_watch_falls_back_after_activation_process_exits_without_cdp() {
        // issue #2700：激活进程秒退、9229 不监听 → 退出宽限后改走包上下文。
        let start = Instant::now();
        let mut watch = AumidActivationWatch::new(start);
        let exited = start + Duration::from_millis(500);
        assert_eq!(
            watch.observe(exited, false, Some(false)),
            AumidActivationVerdict::Pending
        );
        assert_eq!(
            watch.observe(exited + Duration::from_secs(1), false, Some(false)),
            AumidActivationVerdict::Pending
        );
        assert_eq!(
            watch.observe(exited + AUMID_ACTIVATION_EXIT_GRACE, false, Some(false)),
            AumidActivationVerdict::FallbackToPackageContext
        );
    }

    #[test]
    fn aumid_watch_does_not_fall_back_when_cdp_appears_during_exit_grace() {
        // 中转进程退出、真正进程稍后监听：不能误判为激活失败。
        let start = Instant::now();
        let mut watch = AumidActivationWatch::new(start);
        assert_eq!(
            watch.observe(start, false, Some(false)),
            AumidActivationVerdict::Pending
        );
        assert_eq!(
            watch.observe(start + Duration::from_secs(1), true, Some(false)),
            AumidActivationVerdict::Ready
        );
    }

    #[test]
    fn aumid_watch_keeps_old_behavior_when_process_stays_alive() {
        let start = Instant::now();
        let mut watch = AumidActivationWatch::new(start);
        assert_eq!(
            watch.observe(start + Duration::from_secs(5), false, Some(true)),
            AumidActivationVerdict::Pending
        );
        assert_eq!(
            watch.observe(start + AUMID_ACTIVATION_VERIFY_WINDOW, false, Some(true)),
            AumidActivationVerdict::Inconclusive
        );
    }

    #[test]
    fn aumid_watch_never_falls_back_when_liveness_is_unknown() {
        let start = Instant::now();
        let mut watch = AumidActivationWatch::new(start);
        assert_eq!(
            watch.observe(start + Duration::from_secs(1), false, None),
            AumidActivationVerdict::Pending
        );
        assert_eq!(
            watch.observe(start + AUMID_ACTIVATION_VERIFY_WINDOW, false, None),
            AumidActivationVerdict::Inconclusive
        );
    }

    #[test]
    fn aumid_watch_resets_exit_grace_when_process_is_seen_alive_again() {
        let start = Instant::now();
        let mut watch = AumidActivationWatch::new(start);
        watch.observe(start, false, Some(false));
        watch.observe(start + Duration::from_secs(1), false, Some(true));
        assert_eq!(
            watch.observe(start + Duration::from_secs(3), false, Some(false)),
            AumidActivationVerdict::Pending
        );
    }

    const STORE_EXE: &str =
        r#""C:\Program Files\WindowsApps\OpenAI.Codex_26.1023.6621.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe""#;

    #[test]
    fn existing_codex_processes_are_classified_by_command_line() {
        // 开始菜单 / 托盘里开着的主进程：没有任何调试参数。
        assert_eq!(
            classify_existing_codex_process(Some(STORE_EXE), 9229),
            ExistingCodexProcess::MainWithoutDebugPort
        );
        // 带的是别的端口，同样占着单实例锁。
        assert_eq!(
            classify_existing_codex_process(
                Some(&format!("{STORE_EXE} --remote-debugging-port=9333")),
                9229
            ),
            ExistingCodexProcess::MainWithoutDebugPort
        );
        assert_eq!(
            classify_existing_codex_process(
                Some(&format!(
                    "{STORE_EXE} --remote-debugging-port=9229 --remote-allow-origins=http://127.0.0.1:9229"
                )),
                9229
            ),
            ExistingCodexProcess::MainWithDebugPort
        );
        assert_eq!(
            classify_existing_codex_process(
                Some(&format!(
                    "{STORE_EXE} --type=renderer --user-data-dir=\"C:\\x\" --remote-debugging-port=9333"
                )),
                9229
            ),
            ExistingCodexProcess::Child
        );
        assert_eq!(
            classify_existing_codex_process(
                Some(&format!(
                    "{STORE_EXE} --remote-debugging-port=9442 \"--user-data-dir=C:\\Users\\a b\\multi\""
                )),
                9229
            ),
            ExistingCodexProcess::IsolatedInstance
        );
        assert_eq!(
            classify_existing_codex_process(None, 9229),
            ExistingCodexProcess::Unknown
        );
    }

    #[test]
    fn only_main_processes_without_the_debug_port_block_the_launch() {
        let command_lines = |pid: u32| -> Option<String> {
            match pid {
                // 主进程（无调试端口）
                28480 => Some(STORE_EXE.to_string()),
                // 它的子进程
                28524 => Some(format!("{STORE_EXE} --type=gpu-process")),
                28568 => Some(format!("{STORE_EXE} --type=renderer")),
                // 多开实例
                30000 => Some(format!(
                    "{STORE_EXE} --remote-debugging-port=9442 --user-data-dir=C:\\m"
                )),
                // 读不到命令行
                _ => None,
            }
        };
        assert_eq!(
            main_instances_blocking_debug_launch(
                [28568, 28480, 28524, 30000, 31144, 28480],
                9229,
                &[],
                command_lines
            ),
            vec![28480]
        );
        // 本次启动自带数据目录时，与默认目录的主实例互不影响。
        assert!(
            main_instances_blocking_debug_launch(
                [28480],
                9229,
                &["--user-data-dir=C:\\custom".to_string()],
                command_lines
            )
            .is_empty()
        );
        // 已带本次端口的主实例交给原有流程复用，不拦。
        assert!(
            main_instances_blocking_debug_launch([1], 9229, &[], |_| Some(format!(
                "{STORE_EXE} --remote-debugging-port=9229"
            )))
            .is_empty()
        );
        // 命令行全都读不到：宁漏不误。
        assert!(main_instances_blocking_debug_launch([1, 2], 9229, &[], |_| None).is_empty());
    }

    #[test]
    fn main_instances_blocking_debug_launch_detects_compat_spki_mismatch_on_same_debug_port() {
        let spki = "--ignore-certificate-errors-spki-list=abc123==".to_string();
        let old_spki = "--ignore-certificate-errors-spki-list=old999==";
        // 已有主进程开了本次调试端口，但未带虚拟账号 SPKI 参数（切换虚拟账号前已启动）→ 必须拦截。
        assert_eq!(
            main_instances_blocking_debug_launch(
                [101],
                9229,
                std::slice::from_ref(&spki),
                |_| Some(format!("{STORE_EXE} --remote-debugging-port=9229")),
            ),
            vec![101]
        );
        // 证书指纹变化导致 SPKI 不一致 → 必须拦截。
        assert_eq!(
            main_instances_blocking_debug_launch(
                [102],
                9229,
                std::slice::from_ref(&spki),
                |_| Some(format!("{STORE_EXE} --remote-debugging-port=9229 {old_spki}")),
            ),
            vec![102]
        );
        // 虚拟账号已关闭，但旧主进程仍带着旧 SPKI 参数 → 必须拦截。
        assert_eq!(
            main_instances_blocking_debug_launch(
                [103],
                9229,
                &[],
                |_| Some(format!("{STORE_EXE} --remote-debugging-port=9229 {spki}")),
            ),
            vec![103]
        );
        // 端口与 SPKI 完全一致 → 允许复用。
        assert!(
            main_instances_blocking_debug_launch(
                [104],
                9229,
                std::slice::from_ref(&spki),
                |_| Some(format!("{STORE_EXE} --remote-debugging-port=9229 {spki}")),
            )
            .is_empty()
        );
    }

    #[test]
    fn blocking_main_instances_still_flags_compat_mismatch_when_cdp_endpoint_is_available() {
        let spki = "--ignore-certificate-errors-spki-list=abc123==".to_string();
        // 旧进程就在监听 9229（cdp_endpoint_available = true），但缺虚拟账号 SPKI：
        // 必须仍返回 CompatArgsMismatch，不能因端口可连而静默复用旧进程（issue #3840）。
        assert_eq!(
            blocking_main_instances_for_debug_launch(
                [201],
                9229,
                std::slice::from_ref(&spki),
                true,
                |_| Some(format!("{STORE_EXE} --remote-debugging-port=9229")),
            ),
            Some(BlockingMainInstances {
                process_ids: vec![201],
                reason: BlockingMainInstanceReason::CompatArgsMismatch,
            })
        );
        // 缺少调试端口时保持既有语义：cdp_endpoint_available = true 时不拦，false 时拦。
        assert_eq!(
            blocking_main_instances_for_debug_launch(
                [202],
                9229,
                &[],
                true,
                |_| Some(STORE_EXE.to_string()),
            ),
            None
        );
        assert_eq!(
            blocking_main_instances_for_debug_launch(
                [202],
                9229,
                &[],
                false,
                |_| Some(STORE_EXE.to_string()),
            ),
            Some(BlockingMainInstances {
                process_ids: vec![202],
                reason: BlockingMainInstanceReason::MissingDebugPort,
            })
        );
        // 带 --user-data-dir 的隔离启动不受主进程 SPKI 状态影响。
        assert_eq!(
            blocking_main_instances_for_debug_launch(
                [201],
                9229,
                &[spki, "--user-data-dir=C:\\custom".to_string()],
                true,
                |_| Some(format!("{STORE_EXE} --remote-debugging-port=9229")),
            ),
            None
        );
    }

    #[test]
    fn compat_mismatch_message_guides_user_to_restart_codex() {
        let enabled_msg =
            existing_main_instance_compat_mismatch_message("ChatGPT.exe", &[28480], true);
        assert!(enabled_msg.contains("ChatGPT.exe"));
        assert!(enabled_msg.contains("28480"));
        assert!(enabled_msg.contains("解锁更多入口"));
        assert!(!enabled_msg.contains("虚拟账号"));
        assert!(enabled_msg.contains("重启 Codex"));
        assert!(enabled_msg.contains("432"));

        let disabled_msg =
            existing_main_instance_compat_mismatch_message("ChatGPT.exe", &[28480], false);
        assert!(disabled_msg.contains("已关闭「解锁更多入口」"));
        assert!(!disabled_msg.contains("虚拟账号"));
        assert!(disabled_msg.contains("重启 Codex"));
    }

    #[test]
    fn package_family_match_ignores_version_but_not_other_packages() {
        let ours = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1023.6621.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe";
        // 更新后旧版本目录里还在跑的 Codex：同一包族。
        assert!(same_windows_apps_package_family(
            r"c:\program files\windowsapps\openai.codex_26.1021.3705.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe",
            ours
        ));
        // 另装的 ChatGPT 桌面版同样叫 ChatGPT.exe，但不是同一个包。
        assert!(!same_windows_apps_package_family(
            r"C:\Program Files\WindowsApps\OpenAI.ChatGPT-Desktop_1.2025.1.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe",
            ours
        ));
        // 不在 WindowsApps 下、或包全名不完整：不认。
        assert!(!same_windows_apps_package_family(r"D:\Codex\ChatGPT.exe", ours));
        assert!(!same_windows_apps_package_family(
            r"C:\Program Files\WindowsApps\OpenAI.Codex\app\ChatGPT.exe",
            ours
        ));
    }

    #[test]
    fn blocking_instance_message_distinguishes_the_requested_port_from_other_debug_ports() {
        let message = existing_main_instance_blocks_launch_message(9229, "ChatGPT.exe", &[28480, 31144]);
        assert!(message.contains("9229"));
        assert!(message.contains("28480, 31144"));
        assert!(message.contains("ChatGPT.exe"));
        assert!(message.contains("命令行未声明本次调试端口"));
        assert!(message.contains("可能未开启调试"));
        assert!(message.contains("也可能使用了其他端口"));
        assert!(!message.contains("没有开启调试端口"));
    }

    #[test]
    fn blocking_instance_message_recommends_a_verified_restart_instead_of_bulk_process_termination() {
        let message = existing_main_instance_blocks_launch_message(52106, "ChatGPT.exe", &[32424]);
        assert!(message.contains("如果它与本次启动共用用户数据目录"));
        assert!(message.contains("可能将请求交给已有实例"));
        assert!(message.contains("托盘图标消失并不代表主进程已退出"));
        assert!(message.contains("重启 Codex"));
        assert!(message.contains("无法确认目标身份时会保留进程"));
        assert!(!message.contains("结束所有"));
        assert!(!message.contains("任务管理器"));
    }

    #[test]
    fn leftovers_after_blocking_main_instance_never_include_foreign_subtrees() {
        // 28480：挡路主进程；28524 / 28568：Electron 子进程；29000：包内 codex.exe；
        // 31000：从 Codex 里打开的 VS Code；31100：VS Code 起的 node（dev server）；
        // 32000：Codex 终端里的 pwsh，32100：pwsh 里跑的同包 codex.exe（用户自己起的）。
        let processes = [
            (28480, 4000),
            (28524, 28480),
            (28568, 28480),
            (29000, 28524),
            (31000, 28480),
            (31100, 31000),
            (32000, 28480),
            (32100, 32000),
            (50000, 1),
        ];
        let birth = |pid: u32| -> Option<u64> {
            match pid {
                28480 => Some(100),
                4000 | 1 | 50000 => Some(1),
                _ => Some(pid as u64),
            }
        };
        let cleanable = |pid: u32| matches!(pid, 28524 | 28568 | 29000 | 32100);
        // 只沿可清理的进程向下走：VS Code / pwsh 及其子树一个都不碰，主进程本身也不在里面。
        assert_eq!(
            blocking_main_instance_leftovers(28480, &processes, birth, cleanable),
            vec![28524, 28568, 29000]
        );
        // PID 复用：父 PID 指向主进程、却比它更早创建的无关进程，不算残留。
        let reused = [(28480, 4000), (777, 28480)];
        assert!(
            blocking_main_instance_leftovers(
                28480,
                &reused,
                |pid| Some(if pid == 777 { 5 } else { 100 }),
                |_| true
            )
            .is_empty()
        );
        // 创建时间读不到：父子关系无法证实，同样不算。
        assert!(
            blocking_main_instance_leftovers(
                28480,
                &reused,
                |pid| (pid == 28480).then_some(100),
                |_| true
            )
            .is_empty()
        );
        // 目标是 0、父子关系成环（快照里 PID 复用造成）：都能正常结束。
        assert!(blocking_main_instance_leftovers(0, &processes, birth, |_| true).is_empty());
        assert_eq!(
            blocking_main_instance_leftovers(
                1,
                &[(1, 2), (2, 1)],
                |pid| Some(pid as u64),
                |_| true
            ),
            vec![2]
        );
    }

    #[test]
    fn only_codex_processes_of_the_same_package_may_be_cleaned_up() {
        let codex = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1023.6621.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe";
        let bundled_cli = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1023.6621.0_x64__2p2nqsd0c76g0\app\resources\codex.exe";
        let other_package = r"C:\Program Files\WindowsApps\OpenAI.ChatGPT-Desktop_1.2025.1.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe";
        let allowed = |exe: &str, path: Option<&str>, command_line: Option<&str>| {
            may_clean_up_after_blocking_main_instance(exe, path, command_line, codex)
        };
        // 同包族的 Electron 子进程、包内 codex.exe：可以清理。
        assert!(allowed(
            "ChatGPT.exe",
            Some(codex),
            Some(&format!("{STORE_EXE} --type=renderer"))
        ));
        assert!(allowed(
            "codex.exe",
            Some(bundled_cli),
            Some("codex.exe app-server")
        ));
        // 多开实例、另一个主进程、读不到命令行：都不能动。
        assert!(!allowed(
            "ChatGPT.exe",
            Some(codex),
            Some(&format!(
                "{STORE_EXE} --remote-debugging-port=9442 --user-data-dir=C:\\m"
            ))
        ));
        assert!(!allowed("ChatGPT.exe", Some(codex), Some(STORE_EXE)));
        assert!(!allowed("chatgpt.exe", Some(codex), None));
        // 另装的 ChatGPT 桌面版、路径读不到：不能动。
        assert!(!allowed(
            "ChatGPT.exe",
            Some(other_package),
            Some("ChatGPT.exe --type=renderer")
        ));
        assert!(!allowed(
            "ChatGPT.exe",
            None,
            Some(&format!("{STORE_EXE} --type=gpu-process"))
        ));
        // 包外的程序（用户装的 codex CLI、VS Code、node、浏览器、Codex++ 自身）：一律不碰。
        assert!(!allowed(
            "codex.exe",
            Some(r"C:\Users\me\AppData\Roaming\npm\node_modules\@openai\codex\codex.exe"),
            None
        ));
        assert!(!allowed("codex.exe", None, None));
        assert!(!allowed(
            "Code.exe",
            Some(r"C:\Users\me\AppData\Local\Programs\Microsoft VS Code\Code.exe"),
            None
        ));
        assert!(!allowed(
            "node.exe",
            Some(r"C:\Program Files\nodejs\node.exe"),
            None
        ));
        assert!(!allowed(
            "CodexPlusPlus.exe",
            Some(r"C:\Program Files\Codex++\CodexPlusPlus.exe"),
            None
        ));
    }

    #[test]
    fn force_stop_skips_processes_whose_pid_was_reused_while_waiting() {
        let recorded = [(100, Some(10)), (200, Some(20)), (300, None)];
        // 100 未变；200 已退出、PID 被创建时间不同的进程复用；300 当时读不到创建时间，同样不强杀以防 PID 复用误伤。
        let birth = |pid: u32| match pid {
            100 => Some(10),
            200 => Some(99),
            _ => None,
        };
        assert_eq!(
            processes_still_to_force_stop(&recorded, birth),
            vec![100]
        );
        // 现在读不到创建时间（进程刚退出）：记录过的就不再强杀。
        assert_eq!(
            processes_still_to_force_stop(&[(100, Some(10))], |_| None),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn main_instance_wrapper_traces_start_and_errorlevel_next_to_itself() {
        let script = build_main_instance_wrapper_script(
            Path::new(r"C:\app\ChatGPT.exe"),
            &["--remote-debugging-port=9229".to_string()],
        )
        .unwrap();
        let started = script
            .find(">\"%~dpn0.trace.log\" echo [%DATE% %TIME%] wrapper started\r\n")
            .unwrap();
        let start = script.find("start \"\" /b ").unwrap();
        let errorlevel = script
            .find(">>\"%~dpn0.trace.log\" echo [%DATE% %TIME%] start errorlevel=%ERRORLEVEL%\r\n")
            .unwrap();
        assert!(started < start && start < errorlevel);
        // start 那一行不重定向：Codex 的标准输出 / 错误保持原样。
        let start_line = script[start..].lines().next().unwrap();
        assert!(!start_line.contains('>'));
        assert!(script.ends_with("endlocal\r\n"));
    }

    #[test]
    fn wrapper_trace_is_only_read_when_written_by_this_launch() {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = temp.path().join(MAIN_WRAPPER_FILE_NAME);
        let trace = main_wrapper_trace_path(&wrapper);
        assert_eq!(trace, temp.path().join("packaged-launch-main.trace.log"));

        let before = std::time::SystemTime::now();
        assert_eq!(read_main_wrapper_trace(&wrapper, before), None);
        std::fs::write(&trace, "[x] wrapper started\r\n[x] start errorlevel=0\r\n").unwrap();
        assert_eq!(
            read_main_wrapper_trace(&wrapper, before).as_deref(),
            Some("[x] wrapper started\r\n[x] start errorlevel=0")
        );
        // 上一次留下的轨迹不算这次执行过。
        let later = std::time::SystemTime::now() + Duration::from_secs(60);
        assert_eq!(read_main_wrapper_trace(&wrapper, later), None);
    }

    #[test]
    fn activation_script_can_watch_codex_processes_only_after_port_wait_times_out() {
        let script =
            activation_script_watching(AUMID, Path::new(r"C:\s\w.cmd"), Some(9229), Some("ChatGPT"))
                .unwrap();
        let while_start = script.find("while (-not $ready").unwrap();
        let port_ready = script.find("\"PORT_READY=$([int]$ready)\"").unwrap();
        let wait_loop = &script[while_start..port_ready];
        // issue #3948：正常等待端口期间每 250ms 轮询不得再调用 Get-Process，避免拖慢启动。
        assert!(wait_loop.contains("ConnectAsync('127.0.0.1', 9229)"));
        assert!(
            !wait_loop.contains("Get-Process"),
            "等待端口的 while 循环内不应调用 Get-Process：{wait_loop}"
        );
        let sample = script
            .find("if (-not $ready) { $seen = @{}; try { Get-Process -Name 'ChatGPT' -ErrorAction SilentlyContinue")
            .unwrap();
        assert!(port_ready < sample, "仅在等待端口超时后采样一次同名进程");
        assert!(script.ends_with(
            "\"SEEN_PIDS=$(@($seen.Keys | Sort-Object) -join ',')\" }"
        ));
        // 进程名同样走单引号字面量转义。
        let quoted =
            activation_script_watching(AUMID, Path::new(r"C:\s\w.cmd"), Some(9229), Some("a'b"))
                .unwrap();
        assert!(quoted.contains("Get-Process -Name 'a''b'"));
        // 不等端口（多开）时不观察。
        let no_wait =
            activation_script_watching(AUMID, Path::new(r"C:\s\w.cmd"), None, Some("ChatGPT"))
                .unwrap();
        assert!(!no_wait.contains("SEEN_PIDS"));
        assert!(!no_wait.contains("Get-Process"));
        // 原入口保持原样。
        let plain = activation_script(AUMID, Path::new(r"C:\s\w.cmd"), Some(9229)).unwrap();
        assert!(!plain.contains("SEEN_PIDS"));
        assert!(!plain.contains("Get-Process"));
    }

    #[test]
    fn packaged_exec_spec_roundtrips_json_and_validates_fields() {
        let temp = tempfile::tempdir().unwrap();
        let spec_path = temp.path().join("packaged-launch-main.exec.json");
        let spec = PackagedExecSpec {
            executable: PathBuf::from(WINDOWS_EXE),
            args: vec![
                "--remote-debugging-port=9229".to_string(),
                r"--user-data-dir=C:\Users\力作02\user data".to_string(),
            ],
            cwd: Some(PathBuf::from(r"C:\Program Files\WindowsApps\OpenAI.Codex\app")),
            scrub_env: SCRUBBED_CODEX_ENV_VARS
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            env: vec![
                ("NO_PROXY".to_string(), "localhost,127.0.0.1,::1".to_string()),
                ("CODEX_API_BASE_URL".to_string(), "http://127.0.0.1:8000".to_string()),
            ],
            trace_path: Some(temp.path().join("packaged-launch-main.trace.log")),
            cleanup_spec: true,
        };
        write_packaged_exec_spec(&spec_path, &spec).unwrap();
        let loaded = read_packaged_exec_spec(&spec_path).unwrap();
        assert_eq!(loaded, spec);

        // 拒绝非法规格：空 exe 或带 '=' 的环境变量名。
        let bad_env = PackagedExecSpec {
            env: vec![("BAD=KEY".to_string(), "1".to_string())],
            ..spec.clone()
        };
        write_packaged_exec_spec(&spec_path, &bad_env).unwrap();
        assert!(read_packaged_exec_spec(&spec_path).is_err());

        let bad_exe = PackagedExecSpec {
            executable: PathBuf::new(),
            ..spec
        };
        write_packaged_exec_spec(&spec_path, &bad_exe).unwrap();
        assert!(read_packaged_exec_spec(&spec_path).is_err());
    }

    #[test]
    fn prepare_wrappers_emit_matching_packaged_exec_specs() {
        let temp = tempfile::tempdir().unwrap();
        let extra_env = [
            ("CODEX_API_BASE_URL", "http://127.0.0.1:8000".to_string()),
            ("CODEX_CA_CERTIFICATE", r"C:\Users\力作02\ca.pem".to_string()),
        ];

        // 主实例
        let main_wrapper = prepare_main_instance_wrapper_with_env(
            temp.path(),
            Path::new("/app/ChatGPT.exe"),
            &[
                "--remote-debugging-port=9229".to_string(),
                "--do-not-de-elevate".to_string(),
            ],
            &extra_env,
        )
        .unwrap();
        let main_spec = read_packaged_exec_spec(&packaged_exec_spec_path(&main_wrapper)).unwrap();
        assert_eq!(main_spec.executable, PathBuf::from("/app/ChatGPT.exe"));
        assert_eq!(
            main_spec.args,
            vec!["--remote-debugging-port=9229", "--do-not-de-elevate"]
        );
        assert_eq!(main_spec.cwd, Some(PathBuf::from("/app")));
        assert_eq!(
            main_spec.trace_path,
            Some(main_wrapper_trace_path(&main_wrapper))
        );
        assert!(main_spec.cleanup_spec);
        for name in SCRUBBED_CODEX_ENV_VARS {
            assert!(main_spec.scrub_env.iter().any(|entry| entry == name));
        }
        assert!(main_spec.env.iter().any(|(k, _)| k == "NO_PROXY"));
        assert!(main_spec.env.contains(&(
            "CODEX_API_BASE_URL".to_string(),
            "http://127.0.0.1:8000".to_string()
        )));
        assert!(main_spec.env.contains(&(
            "CODEX_CA_CERTIFICATE".to_string(),
            r"C:\Users\力作02\ca.pem".to_string()
        )));

        // 多开实例
        let multi_state = temp.path().join("multi-state");
        let port = free_port();
        let prepared = prepare_wrapper_script_with_port_args_and_env(
            &multi_state,
            Path::new("/app/ChatGPT.exe"),
            Path::new("/home/codex"),
            Path::new("/home/sqlite"),
            Path::new("/home/user data"),
            port,
            &[],
            &[
                "--remote-debugging-port=1111".to_string(),
                "--user-data-dir".to_string(),
                "/ignored".to_string(),
                "--ignore-certificate-errors-spki-list=abc==".to_string(),
            ],
            &extra_env,
        )
        .unwrap();
        let multi_spec =
            read_packaged_exec_spec(&packaged_exec_spec_path(&prepared.path)).unwrap();
        assert_eq!(
            multi_spec.args,
            vec![
                format!("--remote-debugging-port={}", prepared.debug_port),
                format!("--remote-allow-origins=http://127.0.0.1:{}", prepared.debug_port),
                "--user-data-dir=/home/user data".to_string(),
                "--ignore-certificate-errors-spki-list=abc==".to_string(),
            ]
        );
        assert!(multi_spec.env.contains(&(
            "CODEX_PLUS_MULTI_INSTANCE".to_string(),
            "1".to_string()
        )));
        assert!(multi_spec.env.contains(&(
            "CODEX_ELECTRON_USER_DATA_PATH".to_string(),
            "/home/user data".to_string()
        )));
        assert!(multi_spec.env.contains(&(
            STATE_DIR_ENV.to_string(),
            multi_state.to_string_lossy().into_owned()
        )));
        assert_eq!(multi_spec.trace_path, None);
        assert!(multi_spec.cleanup_spec);
    }

    #[test]
    fn packaged_exec_command_applies_env_scrubbing_overrides_and_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let spec = PackagedExecSpec {
            executable: PathBuf::from("/app/ChatGPT.exe"),
            args: vec!["--remote-debugging-port=9229".to_string()],
            cwd: Some(temp.path().to_path_buf()),
            scrub_env: SCRUBBED_CODEX_ENV_VARS
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            env: vec![
                ("NO_PROXY".to_string(), "localhost,127.0.0.1,::1".to_string()),
                ("CODEX_API_BASE_URL".to_string(), "http://127.0.0.1:8000".to_string()),
            ],
            trace_path: None,
            cleanup_spec: false,
        };
        let command = build_packaged_exec_command(&spec, true);
        assert_eq!(command.get_program(), std::ffi::OsStr::new("/app/ChatGPT.exe"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![std::ffi::OsStr::new("--remote-debugging-port=9229")]
        );
        assert_eq!(command.get_current_dir(), Some(temp.path()));
        let envs = command.get_envs().collect::<Vec<_>>();
        for name in SCRUBBED_CODEX_ENV_VARS {
            assert!(
                envs.contains(&(std::ffi::OsStr::new(name), None)),
                "必须清除 {name}"
            );
        }
        assert!(envs.contains(&(
            std::ffi::OsStr::new("NO_PROXY"),
            Some(std::ffi::OsStr::new("localhost,127.0.0.1,::1"))
        )));
        assert!(envs.contains(&(
            std::ffi::OsStr::new("CODEX_API_BASE_URL"),
            Some(std::ffi::OsStr::new("http://127.0.0.1:8000"))
        )));
    }

    #[cfg(unix)]
    #[test]
    fn packaged_exec_helper_spawns_target_scrubs_env_writes_trace_and_cleans_spec() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("spawned.txt");
        let trace = temp.path().join("packaged-launch-main.trace.log");
        let spec_path = temp.path().join("packaged-launch-main.exec.json");
        let script = temp.path().join("probe.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$ELECTRON_RUN_AS_NODE\" \"$CARGO_MANIFEST_DIR\" \"$CODEX_TEST_FLAG\" \"$1\" > \"{}\"\n",
                marker.display()
            ),
        )
        .unwrap();
        let before = std::time::SystemTime::now();
        // CARGO_MANIFEST_DIR 在 cargo test 下一定存在，把它放进 scrub_env 可以端到端验证继承清除。
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let spec = PackagedExecSpec {
            executable: PathBuf::from("/bin/sh"),
            args: vec![script.to_string_lossy().into_owned(), "arg-ok".to_string()],
            cwd: Some(temp.path().to_path_buf()),
            scrub_env: vec![
                "ELECTRON_RUN_AS_NODE".to_string(),
                "CARGO_MANIFEST_DIR".to_string(),
            ],
            env: vec![("CODEX_TEST_FLAG".to_string(), "yes".to_string())],
            trace_path: Some(trace.clone()),
            cleanup_spec: true,
        };
        write_packaged_exec_spec(&spec_path, &spec).unwrap();

        // 非 helper 参数返回 None；正确参数返回 Some(0) 并删除临时 spec。
        assert_eq!(
            run_packaged_exec_from_args([OsString::from("codex-plus-plus")]),
            None
        );
        assert_eq!(
            run_packaged_exec_from_args([
                OsString::from("codex-plus-plus"),
                OsString::from(PACKAGED_EXEC_FLAG),
            ]),
            Some(1)
        );
        assert_eq!(
            run_packaged_exec_from_args([
                OsString::from("codex-plus-plus"),
                OsString::from(PACKAGED_EXEC_FLAG),
                spec_path.as_os_str().to_owned(),
            ]),
            Some(0)
        );
        assert!(!spec_path.exists(), "cleanup_spec=true 应在执行后清理临时规格文件");

        // 等待短生命周期的 /bin/sh 写完标记文件。
        let deadline = Instant::now() + Duration::from_secs(3);
        while !marker.is_file() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "||yes|arg-ok"
        );
        let wrapper_path = temp.path().join(MAIN_WRAPPER_FILE_NAME);
        let trace_text = read_main_wrapper_trace(&wrapper_path, before).unwrap();
        assert!(trace_text.contains("wrapper started (packaged-exec)"));
        assert!(trace_text.contains("start errorlevel=0 pid="));
    }

    #[test]
    fn activation_target_prefers_gui_manager_helper_and_falls_back_to_cmd_wrapper() {
        let wrapper = Path::new(r"C:\Users\O'Brien\state\packaged-launch-main.cmd");
        let spec = packaged_exec_spec_path(wrapper);
        assert_eq!(
            spec,
            PathBuf::from(r"C:\Users\O'Brien\state\packaged-launch-main.exec.json")
        );

        let manager_exe = Path::new(r"C:\Program Files\Codex++\codex-plus-plus.exe");
        let branded_exe = Path::new(r"C:\Program Files\Codex++\Codex++.exe");
        let test_exe = Path::new(r"C:\repo\target\debug\deps\codex_plus_core-1234abcd.exe");

        assert!(is_packaged_exec_manager_executable(manager_exe));
        assert!(is_packaged_exec_manager_executable(branded_exe));
        assert!(is_packaged_exec_manager_executable(Path::new(
            r"C:\Program Files\Codex++\CodexPlusPlus.exe"
        )));
        assert!(!is_packaged_exec_manager_executable(test_exe));

        // GUI 管理器 + 规格文件存在 → 走无控制台 helper。
        let helper_target =
            resolve_activation_target(wrapper, Some(manager_exe), &spec, true, true);
        assert_eq!(
            helper_target,
            ActivationTarget::PackagedExecHelper {
                helper_exe: manager_exe,
                spec_path: &spec,
            }
        );

        // 非管理器二进制（如测试程序）、缺少 current_exe、或缺少规格文件 → 自动回退 cmd.exe。
        assert_eq!(
            resolve_activation_target(wrapper, Some(test_exe), &spec, true, true),
            ActivationTarget::CmdWrapper(wrapper)
        );
        assert_eq!(
            resolve_activation_target(wrapper, None, &spec, true, true),
            ActivationTarget::CmdWrapper(wrapper)
        );
        assert_eq!(
            resolve_activation_target(wrapper, Some(manager_exe), &spec, false, true),
            ActivationTarget::CmdWrapper(wrapper)
        );
        assert_eq!(
            resolve_activation_target(wrapper, Some(manager_exe), &spec, true, false),
            ActivationTarget::CmdWrapper(wrapper)
        );

        // 验证 GUI helper 模式的 PowerShell 脚本生成与单引号转义。
        let script = activation_script_for_target(
            AUMID,
            ActivationTarget::PackagedExecHelper {
                helper_exe: Path::new(r"C:\Program Files\O'Brien\codex-plus-plus.exe"),
                spec_path: &spec,
            },
            Some(9229),
            Some("ChatGPT"),
        )
        .unwrap();
        assert!(script.contains(r"-Command 'C:\Program Files\O''Brien\codex-plus-plus.exe'"));
        assert!(script.contains(
            r#"-Args '--codex-plus-packaged-exec "C:\Users\O''Brien\state\packaged-launch-main.exec.json"'"#
        ));
        assert!(!script.contains("-Command 'cmd.exe'"));
        assert!(script.contains("-PreventBreakaway"));
        // 拒绝 Unicode 弯单引号注入。
        assert!(
            activation_script_for_target(
                AUMID,
                ActivationTarget::PackagedExecHelper {
                    helper_exe: Path::new("C:\\bad\u{2019};calc\\codex-plus-plus.exe"),
                    spec_path: &spec,
                },
                None,
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn activation_report_parses_seen_process_ids() {
        let report = PackageContextActivation::from_output(
            Vec::new(),
            Some(0),
            0,
            "HOST=5.1;X64=True\r\nPORT_READY=0\r\nSEEN_PIDS=31144,x,28480,0\r\n",
        );
        assert_eq!(report.seen_process_ids, Some(vec![28480, 31144]));
        let none_seen =
            PackageContextActivation::from_output(Vec::new(), Some(0), 0, "PORT_READY=0\r\nSEEN_PIDS=");
        assert_eq!(none_seen.seen_process_ids, Some(Vec::new()));
        // 标记行不算错误输出。
        assert_eq!(none_seen.failure_detail(), "（无错误输出）");
        let not_watched = PackageContextActivation::from_output(Vec::new(), Some(0), 0, "PORT_READY=1");
        assert_eq!(not_watched.seen_process_ids, None);
    }

    #[test]
    fn package_context_observation_summarizes_wrapper_and_new_processes() {
        assert_eq!(
            package_context_launch_observation(Some(&[]), false),
            "未见 wrapper 执行轨迹，期间未出现新的 Codex 进程"
        );
        assert_eq!(
            package_context_launch_observation(Some(&[1, 2, 3]), true),
            "wrapper 已执行，期间出现过 3 个新 Codex 进程"
        );
        assert_eq!(
            package_context_launch_observation(None, true),
            "wrapper 已执行"
        );
    }

    #[test]
    fn wrapper_scripts_emit_extra_launch_env_vars_safely() {
        let env = [("CODEX_APP_SERVER_FORCE_CLI", "1".to_string())];
        let main_script = build_main_instance_wrapper_script_with_env(
            Path::new(r"C:\app\ChatGPT.exe"),
            &["--remote-debugging-port=9229".to_string()],
            &env,
        )
        .unwrap();
        assert!(main_script.contains("set \"CODEX_APP_SERVER_FORCE_CLI=1\"\r\n"));

        let multi_script = build_wrapper_script_for_port_with_env(
            Path::new(r"C:\state"),
            Path::new(r"C:\app\ChatGPT.exe"),
            Path::new(r"C:\codex"),
            Path::new(r"C:\codex"),
            Path::new(r"C:\userdata"),
            9230,
            &env,
        )
        .unwrap();
        assert!(multi_script.contains("set \"CODEX_APP_SERVER_FORCE_CLI=1\"\r\n"));

        assert!(build_main_instance_wrapper_script_with_env(
            Path::new(r"C:\app\ChatGPT.exe"),
            &[],
            &[("BAD\"KEY", "1".to_string())],
        )
        .is_err());
    }

    #[test]
    fn both_wrappers_switch_to_utf8_code_page_before_non_ascii_paths() {
        // issue #3709：中文用户名路径写入 UTF-8 .cmd 时，未切换 UTF-8 代码页会被 cmd.exe
        // 按系统 OEM 代码页（如简体中文 CP936）错误解码（“力作” → “鍔涗綔”）。
        let user_data_dir =
            Path::new(r"C:\Users\力作02\AppData\Local\CodexPlusPlus\multi\relay-mxmrgu53");
        let state_dir =
            Path::new(r"C:\Users\力作02\AppData\Local\CodexPlusPlus\multi\relay-mxmrgu53\state");
        let codex_home =
            Path::new(r"C:\Users\力作02\AppData\Local\CodexPlusPlus\multi\relay-mxmrgu53\codex");
        let sqlite_home =
            Path::new(r"C:\Users\力作02\AppData\Local\CodexPlusPlus\multi\relay-mxmrgu53\sqlite");
        let extra_env = [(
            "CODEX_TEST_NON_ASCII",
            r"C:\Users\力作02\extra".to_string(),
        )];

        let multi = build_wrapper_script_for_port_with_env(
            state_dir,
            Path::new(WINDOWS_EXE),
            codex_home,
            sqlite_home,
            user_data_dir,
            9333,
            &extra_env,
        )
        .unwrap();
        let main = build_main_instance_wrapper_script_with_env(
            Path::new(WINDOWS_EXE),
            &[
                "--remote-debugging-port=9229".to_string(),
                format!("--user-data-dir={}", user_data_dir.display()),
            ],
            &extra_env,
        )
        .unwrap();

        for script in [&multi, &main] {
            // 不得带 UTF-8 BOM：带 BOM 会让 cmd.exe 在第一行解析报错。
            assert!(!script.starts_with('\u{feff}'));
            assert!(script.starts_with("@echo off\r\n"));
            let chcp_pos = script
                .find("chcp 65001 >nul 2>&1\r\n")
                .unwrap_or_else(|| panic!("wrapper 缺少 UTF-8 代码页切换：{script}"));
            let first_non_ascii = script
                .char_indices()
                .find_map(|(idx, ch)| (!ch.is_ascii()).then_some(idx))
                .expect("测试用例应包含中文路径");
            assert!(
                chcp_pos < first_non_ascii,
                "chcp 65001 必须出现在任何非 ASCII 路径/参数之前"
            );
            assert!(
                script[..chcp_pos].is_ascii(),
                "chcp 65001 之前的所有行必须是纯 ASCII，避免 OEM 代码页下偏移错位"
            );
            assert!(
                script
                    .split('\n')
                    .all(|line| line.is_empty() || line.ends_with('\r')),
                ".cmd 必须全部使用 CRLF"
            );
        }

        assert!(multi.contains(
            r#"set "CODEX_ELECTRON_USER_DATA_PATH=C:\Users\力作02\AppData\Local\CodexPlusPlus\multi\relay-mxmrgu53""#
        ));
        assert!(multi.contains(
            r#"--user-data-dir="C:\Users\力作02\AppData\Local\CodexPlusPlus\multi\relay-mxmrgu53""#
        ));
        assert!(main.contains(
            r#"--user-data-dir=C:\Users\力作02\AppData\Local\CodexPlusPlus\multi\relay-mxmrgu53"#
        ));
    }

    #[cfg(windows)]
    #[test]
    fn windows_wrapper_script_preserves_chinese_user_data_dir_through_cmd_exe() {
        use std::os::windows::process::CommandExt;

        let temp = tempfile::tempdir().unwrap();
        let chinese_root = temp.path().join("力作02").join("relay-mxmrgu53");
        let state_dir = chinese_root.join("state");
        let codex_home = chinese_root.join("codex");
        let sqlite_home = chinese_root.join("sqlite");
        let user_data_dir = chinese_root.join("user-data");
        std::fs::create_dir_all(&user_data_dir).unwrap();

        // start 遇到 .cmd 会再启动一层命令解释器；用和正式启动一样的 .exe
        // 接收 Unicode 环境和 argv，避免用第二次批处理解码来验证第一次解码。
        let probe_out = temp.path().join("probe.json");
        std::fs::write(
            temp.path().join("probe.cjs"),
            r#"require('node:fs').writeFileSync('probe.json', JSON.stringify({
                userData: process.env.CODEX_ELECTRON_USER_DATA_PATH,
                home: process.env.CODEX_HOME,
                state: process.env.CODEX_PLUS_STATE_DIR,
                sqlite: process.env.CODEX_SQLITE_HOME,
                args: process.argv.slice(2)
            }));"#,
        )
        .unwrap();
        let script = build_wrapper_script_for_port_with_env(
            &state_dir,
            Path::new("node.exe"),
            &codex_home,
            &sqlite_home,
            &user_data_dir,
            9333,
            &[],
        )
        .unwrap();
        // 仅插入探针入口和同步等待，生产脚本生成的环境赋值及所有参数原样交给 cmd。
        let launch = r#"start "" /b "node.exe" "#;
        assert_eq!(script.matches(launch).count(), 1);
        let script = script.replacen(launch, r#"start "" /b /wait "node.exe" probe.cjs "#, 1);
        let wrapper = write_wrapper_script(&state_dir, &script).unwrap();
        let output = Command::new("cmd.exe")
            .current_dir(temp.path())
            .args(["/d", "/c"])
            .arg(&wrapper)
            .creation_flags(crate::windows_integration::CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(output.status.success() && probe_out.is_file(), "探针失败：{output:?}");
        let captured: serde_json::Value =
            serde_json::from_slice(&std::fs::read(probe_out).unwrap()).unwrap();
        assert_eq!(captured, serde_json::json!({
            "userData": user_data_dir,
            "home": codex_home,
            "state": state_dir,
            "sqlite": sqlite_home,
            "args": [
                "--remote-debugging-port=9333",
                "--remote-allow-origins=http://127.0.0.1:9333",
                format!("--user-data-dir={}", user_data_dir.display()),
            ]
        }));
    }

    #[test]
    fn replacement_packaged_codex_detects_updated_main_process_and_filters_children_and_isolated() {
        let old_exe = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1212.5555.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe";
        let new_exe = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1215.2850.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe";
        assert_eq!(
            windows_apps_package_version(old_exe).as_deref(),
            Some("26.1212.5555.0")
        );
        assert_eq!(
            windows_apps_package_version(new_exe).as_deref(),
            Some("26.1215.2850.0")
        );
        assert!(same_windows_apps_package_family(old_exe, new_exe));

        let candidates = vec![
            (41692, old_exe.to_string()),
            (9236, new_exe.to_string()),
            (9237, new_exe.to_string()),
            (9238, new_exe.to_string()),
            (9239, new_exe.to_string()),
            (9240, old_exe.to_string()),
        ];
        let pids = replacement_packaged_codex_main_pids(
            candidates,
            old_exe,
            Some(41692),
            9229,
            |pid| match pid {
                // 新版本带 --codex-update-attempt 启动的主进程（#3823 真实命令行）
                9236 => Some(format!(
                    r#""{new_exe}" --codex-update-attempt=b9a731a3-c0db-40e9-9d40-a9af24dbbfb5"#
                )),
                // Electron renderer 子进程，必须排除
                9237 => Some(format!(r#""{new_exe}" --type=renderer"#)),
                // 多开隔离实例，必须排除
                9238 => Some(format!(
                    r#""{new_exe}" --user-data-dir=C:\Users\demo\alt --remote-debugging-port=9330"#
                )),
                // 权限受限读不到命令行，但路径版本已切换为新版本，应识别
                9239 => None,
                // 读不到命令行且仍是旧版本路径，宁漏不误，不视为更新接替
                9240 => None,
                _ => None,
            },
        );
        assert_eq!(pids, vec![9236, 9239]);
    }
}
