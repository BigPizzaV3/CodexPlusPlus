//! 自动接管官方 App：守护线程与状态快照。
//!
//! 用户自己双击 / Dock / `open -a` 启动官方 App 时，App 不带
//! `--remote-debugging-port`，Codex++ 接不上去。本模块起一个探针线程，发现
//! 「官方 App 在跑 + 没有我们的调试端口」就调用既有 launcher 会话把它接管过来
//! （已在跑的实例由 launcher 负责优雅退出后带参重开）。
//!
//! 判据全部在 `codex_plus_core::auto_takeover`，本模块只负责：
//! **采集输入 → 调判据 → 执行动作 → 维护状态**。所有可能阻塞的操作（`ps`、
//! 进程退出、launcher 启动）都不在探针线程里做决策等待。
//!
//! 安全边界（每一条都对应一个实测出来的坑）：
//! - 宽限期：`open` 返回到页面可注入之间有 2.5~3.4 秒空窗，没有宽限期会自杀式重启。
//! - 串行化：复用管理器进程内的 `LAUNCH_IN_PROGRESS`，不与用户点「启动」抢跑。
//! - 多开：跳过并行实例，退出前复核主进程代际。
//! - 平台：macOS、Linux、Windows（`PLATFORM_SUPPORTED`）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use codex_plus_core::auto_takeover::{
    ActivePolicy, AppProbe, InstanceKey, SessionSnapshot, TakeoverDecision, TakeoverInputs,
    backoff_delay_ms, push_restart, restarts_in_window,
};
use codex_plus_core::diagnostic_log::append_diagnostic_log;
use codex_plus_core::settings::SettingsStore;
use codex_plus_core::status::StatusStore;
use serde::Serialize;
use serde_json::json;

/// 线程 tick 上限：实际间隔由判据给出（活跃 2s / 静默 10s），这里只做心跳。
const TICK_CAP: Duration = Duration::from_millis(2_000);
/// 刚接管后的强制静默期：launcher 会话启动期间不再做任何判定。
const POST_TAKEOVER_QUIET: Duration = Duration::from_secs(10);
/// 管理器启动后的静默期。
///
/// 管理器自己的启动流程会先跑 `resume_existing_codex_background`（恢复已有 Codex 的
/// helper / 代理 / 注入），这段要几秒到几十秒。守护线程若同时开探，会看到
/// 「App 在跑 + 会话还没就绪」而误判成「需要接管」，撞上启动互斥锁后把自己写成
/// degraded —— 实测过一次（2026-10-13 14:08 本机日志），所以必须等启动流程走完。
const STARTUP_QUIET: Duration = Duration::from_secs(20);
/// 请求官方 App 退出后等它自己退出的预算。
///
/// macOS 侧实测：能退成功的样本耗时 752–3422ms，而原先 5 秒的预算有 7/25 次失败
/// （全部卡在 5175–5293ms），所以这里给到 15 秒。
const EXIT_GRACE: Duration = Duration::from_secs(15);
/// 退出轮询间隔（macOS 实测 100ms 足够）。
const EXIT_POLL: Duration = Duration::from_millis(100);

/// 支持自动接管的平台。状态快照、判据输入、日志都只读这一个，
/// 各写各的曾经让 Windows 上「界面说不支持、后台却在接管」（#2573）。
const PLATFORM_SUPPORTED: bool = cfg!(any(target_os = "macos", windows, target_os = "linux"));

/// 「疑似有人在用」的会话事件流新鲜度阈值。
const USER_ACTIVE_WINDOW: Duration = Duration::from_secs(20);

/// 给前端的只读状态。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoTakeoverPayload {
    /// disabled | idle | probing | taking_over | degraded | paused
    pub state: &'static str,
    pub enabled: bool,
    pub platform_supported: bool,
    pub active_policy: &'static str,
    pub last_takeover_at_ms: Option<u64>,
    pub last_reason: Option<String>,
    pub last_error: Option<String>,
    pub actual_debug_port: Option<u16>,
    pub app_running: Option<bool>,
    pub session_owned: bool,
    pub session_status: Option<String>,
    pub restarts_last_hour: u32,
    pub restarts_total: u32,
    pub paused_instance: Option<String>,
    pub running: bool,
}

#[derive(Default)]
struct Inner {
    state: &'static str,
    last_takeover_at_ms: Option<u64>,
    last_reason: Option<String>,
    last_error: Option<String>,
    actual_debug_port: Option<u16>,
    app_running: Option<bool>,
    session_owned: bool,
    session_status: Option<String>,
    restart_history_ms: Vec<u64>,
    restarts_total: u32,
    paused_instance: Option<InstanceKey>,
    // 即使退出后的探测已清掉暂停标记，正在等待本轮退出的任务也必须取消。
    pause_revision: u64,
    last_attempt: Option<Instant>,
    last_success: Option<Instant>,
    last_failure: Option<Instant>,
    /// 已经创建接管任务但任务尚未结束。探针 tick 可能在任务拿到启动锁前再次到达，
    /// 这个标志必须早于创建线程设置，避免重复最小化并反复启动官方 App。
    takeover_in_flight: bool,
    consecutive_failures: u32,
    /// 上一次重启之后，还没有哪次探测确认「已接管」。重启命令返回成功不等于接管成功：
    /// 没确认就又要重启时，按一次失败计入退避（#3188）。
    restart_unconfirmed: bool,
    /// App 在跑但 CDP 探测失败的连续次数。
    cdp_miss_streak: u32,
    /// 我们自己刚发起启动的时刻（宽限期起点，必须在调用 start() **之前**打点）。
    our_launch_at: Option<Instant>,
    /// 最近一次系统唤醒（睡眠/唤醒后给 CDP 恢复宽限）。
    last_wake_at: Option<Instant>,
    /// 上一次 tick 的单调时钟：在睡眠期间也走字的平台上，唤醒后会留下间隙。
    last_tick: Option<Instant>,
    /// 上一次 tick 的墙钟：macOS 的 `Instant` 睡眠期间不走字（#3188），
    /// 长睡眠后唤醒留不下单调间隙，必须靠墙钟补检。
    last_tick_wall: Option<std::time::SystemTime>,
    /// 守护线程启动时刻，用于启动静默期。
    started_at: Option<Instant>,
    platform_supported: bool,
}

impl Inner {
    fn check_pause(
        &self,
        instance: &InstanceKey,
        revision: u64,
        manual: bool,
    ) -> Result<(), &'static str> {
        if !manual
            && (self.pause_revision != revision
                || self
                    .paused_instance
                    .as_ref()
                    .is_some_and(|paused| instance.matches_pause(paused)))
        {
            return Err("paused_for_instance");
        }
        Ok(())
    }
}

static INNER: OnceLock<Mutex<Inner>> = OnceLock::new();
static STOP: AtomicBool = AtomicBool::new(true);
static RUNNING: AtomicBool = AtomicBool::new(false);

fn inner() -> &'static Mutex<Inner> {
    INNER.get_or_init(|| {
        Mutex::new(Inner {
            state: "disabled",
            platform_supported: PLATFORM_SUPPORTED,
            ..Inner::default()
        })
    })
}

fn with_inner<T>(f: impl FnOnce(&mut Inner) -> T) -> T {
    let mut guard = inner().lock().unwrap_or_else(|error| error.into_inner());
    f(&mut guard)
}

fn claim_takeover_in_state(state: &mut Inner) -> bool {
    if state.takeover_in_flight {
        return false;
    }
    state.takeover_in_flight = true;
    state.state = "taking_over";
    true
}

fn claim_takeover() -> bool {
    with_inner(claim_takeover_in_state)
}

fn release_takeover() {
    with_inner(|state| {
        state.takeover_in_flight = false;
        if state.state == "taking_over" {
            state.state = "probing";
        }
    });
}

struct TakeoverInFlightGuard;

impl Drop for TakeoverInFlightGuard {
    fn drop(&mut self) {
        release_takeover();
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn log_event(event: &str, detail: serde_json::Value) {
    let _ = append_diagnostic_log(event, detail);
}

/// 当前配置是否开启自动接管。
pub fn is_enabled() -> bool {
    SettingsStore::default()
        .load()
        .map(|settings| settings.codex_app_auto_takeover)
        .unwrap_or(false)
}

/// 启动守护线程（幂等）。设置里没开就什么都不做。
pub fn start_supervisor() {
    if !is_enabled() {
        with_inner(|state| state.state = "disabled");
        return;
    }
    // 先撤销停止请求：关掉又马上打开时，旧线程还在睡（最多 2 秒），让它接着跑；
    // 否则这里见 RUNNING 为真直接返回，旧线程醒来看到 STOP 就退出，开关开着却没人监听。
    STOP.store(false, Ordering::Release);
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let paused = load_paused_instance();
    with_inner(|state| {
        state.started_at = Some(Instant::now());
        state.state = "probing";
        if state.paused_instance.is_none() {
            state.paused_instance = paused;
        }
    });
    let spawned = std::thread::Builder::new()
        .name("codex-plus-auto-takeover".into())
        .spawn(supervisor_loop);
    match spawned {
        Ok(_) => log_event("takeover.supervisor_started", json!({})),
        Err(error) => {
            RUNNING.store(false, Ordering::Release);
            with_inner(|state| {
                state.state = "degraded";
                state.last_error = Some(format!("守护线程启动失败：{error}"));
            });
            log_event(
                "takeover.supervisor_start_failed",
                json!({ "message": error.to_string() }),
            );
        }
    }
}

/// 请求停止守护线程（用户关掉开关或程序退出）。线程会在下一次 tick 自行退出。
pub fn stop_supervisor() {
    STOP.store(true, Ordering::Release);
    with_inner(|state| {
        state.state = "disabled";
        state.last_reason = Some("stopped".to_string());
    });
}

/// 设置变化后同步守护线程的启停。
pub fn apply_enabled(enabled: bool) {
    if enabled {
        start_supervisor();
    } else {
        stop_supervisor();
    }
}

/// 「本次不接管」：只跳过**当前这个 App 实例**，用户重启 App 后恢复。
pub fn pause_until_next_instance() -> Result<(), String> {
    let key = current_instance().ok_or_else(|| "当前没有检测到官方 App 实例。".to_string())?;
    with_inner(|state| {
        state.pause_revision = state.pause_revision.wrapping_add(1);
        state.paused_instance = Some(key.clone());
        state.last_reason = Some("paused_for_instance".to_string());
        state.state = "paused";
        persist_paused_instance(&key);
    });
    log_event(
        "takeover.paused_for_instance",
        json!({ "pid": key.pid, "lstart": key.lstart }),
    );
    Ok(())
}

/// 「立即接管」：忽略「疑似有人在用」的等待，但仍保留宽限期与防风暴闸门。
pub fn take_over_now() -> Result<(), String> {
    let inputs = match collect_inputs() {
        Ok(inputs) => inputs,
        Err(error) => return Err(error),
    };
    if !inputs.platform_supported {
        return Err("当前系统不支持自动接管。".to_string());
    }
    if inputs.session.is_degraded() {
        return Err("当前会话注入已降级，请先重试注入。".to_string());
    }
    if inputs.multi_instance_running {
        return Err("检测到 Codex 多开实例，已跳过自动接管。".to_string());
    }
    if inputs.takeover_in_progress {
        return Err("已有启动/重启正在进行，请稍候。".to_string());
    }
    match inputs.app {
        AppProbe::NotRunning => return Err("没有检测到官方 App 正在运行。".to_string()),
        AppProbe::Unknown => return Err("无法确认官方 App 状态，已保守跳过。".to_string()),
        AppProbe::Running(_) => {}
    }
    if inputs.session.owned {
        return Err("已有 Codex 会话，请等待连接恢复或手动重启。".to_string());
    }
    if !inputs.restart_budget_left_for_manual() {
        return Err("一小时内接管次数已达上限，已停止自动重试。".to_string());
    }
    if spawn_takeover(&inputs, true) {
        Ok(())
    } else {
        Err("已有启动/重启正在进行，请稍候。".to_string())
    }
}

/// 只读状态快照，给前端。
pub fn payload() -> AutoTakeoverPayload {
    let enabled = is_enabled();
    with_inner(|state| {
        let restarts_last_hour = restarts_in_window(&state.restart_history_ms, now_ms()) as u32;
        AutoTakeoverPayload {
            state: state.state,
            enabled,
            platform_supported: state.platform_supported,
            active_policy: active_policy().as_str(),
            last_takeover_at_ms: state.last_takeover_at_ms,
            last_reason: state.last_reason.clone(),
            last_error: state.last_error.clone(),
            actual_debug_port: state.actual_debug_port,
            app_running: state.app_running,
            session_owned: state.session_owned,
            session_status: state.session_status.clone(),
            restarts_last_hour,
            restarts_total: state.restarts_total,
            paused_instance: state.paused_instance.as_ref().map(InstanceKey::storage_key),
            running: RUNNING.load(Ordering::Acquire),
        }
    })
}

fn active_policy() -> ActivePolicy {
    SettingsStore::default()
        .load()
        .map(|settings| ActivePolicy::parse(&settings.codex_app_auto_takeover_when_active))
        .unwrap_or(ActivePolicy::Defer)
}

// ---------------------------------------------------------------- 探针线程

fn supervisor_loop() {
    log_event(
        "takeover.probe_decision",
        json!({ "decision": "start", "platformSupported": PLATFORM_SUPPORTED }),
    );
    while !STOP.load(Ordering::Acquire) {
        let tick_started = Instant::now();
        let interval = tick();
        let elapsed = tick_started.elapsed();
        let sleep_for = interval.saturating_sub(elapsed).min(TICK_CAP);
        std::thread::sleep(sleep_for);
    }
    with_inner(|state| {
        state.state = "disabled";
    });
    RUNNING.store(false, Ordering::Release);
    log_event("takeover.supervisor_stopped", json!({}));
    // 退出循环后、清 RUNNING 前又被重新打开：那次 start 以为线程还在而直接返回了，这里补起。
    if !STOP.load(Ordering::Acquire) {
        start_supervisor();
    }
}

/// 一次探测 + 决策。返回下一次 tick 的间隔。
fn tick() -> Duration {
    // 睡眠/唤醒检测：两次 tick 间单调时钟或墙钟跳过阈值，就当作「刚唤醒」，
    // 给 CDP 一段恢复宽限，避免唤醒瞬间误重启。
    let now = Instant::now();
    let now_wall = std::time::SystemTime::now();
    let threshold = Duration::from_secs(90);
    let woke = with_inner(|state| {
        let mono_gap = state.last_tick.map(|last| now.duration_since(last));
        let wall_gap = state
            .last_tick_wall
            .map(|last| now_wall.duration_since(last));
        let woke = codex_plus_core::auto_takeover::is_wake_gap(mono_gap, wall_gap, threshold);
        state.last_tick = Some(now);
        state.last_tick_wall = Some(now_wall);
        if woke {
            state.last_wake_at = Some(now);
        }
        woke
    });
    if woke {
        log_event("takeover.wake_detected", json!({}));
    }

    // 刚发起接管后的静默期：launcher 会话正在启动，这期间不做任何判定，
    // 免得在它自己拉起的实例上再叠一次动作。
    let quiet = with_inner(|state| {
        state
            .last_attempt
            .is_some_and(|last| last.elapsed() < POST_TAKEOVER_QUIET)
    });
    if quiet {
        return Duration::from_millis(codex_plus_core::auto_takeover::PROBE_INTERVAL_ACTIVE_MS);
    }
    // 管理器启动静默期：让 resume_existing_codex_background 先把会话恢复好。
    let starting_up = with_inner(|state| {
        state
            .started_at
            .is_some_and(|started| started.elapsed() < STARTUP_QUIET)
    });
    if starting_up {
        return Duration::from_millis(codex_plus_core::auto_takeover::PROBE_INTERVAL_ACTIVE_MS);
    }

    let inputs = match collect_inputs() {
        Ok(inputs) => inputs,
        Err(error) => {
            with_inner(|state| {
                state.state = "degraded";
                state.last_error = Some(error.clone());
            });
            log_event("takeover.probe_failed", json!({ "message": error }));
            return Duration::from_millis(codex_plus_core::auto_takeover::PROBE_INTERVAL_IDLE_MS);
        }
    };

    let attached = inputs.cdp_ready && inputs.session.is_running();
    let cdp_misses = with_inner(|state| {
        if attached {
            // 探测确认已接管：上一次重启算成功，退避清零。
            state.restart_unconfirmed = false;
            state.consecutive_failures = 0;
        }
        if matches!(inputs.app, AppProbe::Running(_)) && !inputs.cdp_ready {
            state.cdp_miss_streak = state.cdp_miss_streak.saturating_add(1);
        } else {
            state.cdp_miss_streak = 0;
        }
        state.cdp_miss_streak
    });
    let decision = codex_plus_core::auto_takeover::decide_after_probe(&inputs, cdp_misses);
    publish(&inputs, decision);

    if decision.is_takeover() {
        let _ = spawn_takeover(&inputs, false);
    }
    inputs.probe_interval()
}

/// 把探针结果与决策写进状态，并在**决策变化时**记一条日志（避免 2 秒一条刷屏）。
fn publish(inputs: &TakeoverInputs, decision: TakeoverDecision) {
    let reason = decision.reason();
    let changed = with_inner(|state| {
        state.actual_debug_port = Some(inputs.actual_port);
        state.app_running = Some(matches!(inputs.app, AppProbe::Running(_)));
        state.session_owned = inputs.session.owned;
        state.session_status = inputs.session.status.clone();
        state.state = match decision {
            TakeoverDecision::Takeover => "taking_over",
            TakeoverDecision::Degraded(_) => "degraded",
            TakeoverDecision::Skip("disabled") => "disabled",
            _ => {
                if inputs.paused_instance.is_some() && state.state == "paused" {
                    "paused"
                } else {
                    "probing"
                }
            }
        };
        if matches!(decision, TakeoverDecision::Degraded(_)) {
            state.last_error = Some(reason.to_string());
        }
        let changed = state.last_reason.as_deref() != Some(reason);
        state.last_reason = Some(reason.to_string());
        changed
    });
    if changed {
        log_event(
            "takeover.probe_decision",
            json!({
                "decision": match decision {
                    TakeoverDecision::Takeover => "takeover",
                    TakeoverDecision::Wait(_) => "wait",
                    TakeoverDecision::Skip(_) => "skip",
                    TakeoverDecision::Degraded(_) => "degraded",
                },
                "reason": reason,
                "appRunning": matches!(inputs.app, AppProbe::Running(_)),
                "cdpReady": inputs.cdp_ready,
                "sessionOwned": inputs.session.owned,
                "sessionStatus": inputs.session.status,
                "multiInstance": inputs.multi_instance_running,
                "userActive": inputs.user_active,
                "actualPort": inputs.actual_port,
            }),
        );
    }
}

// ---------------------------------------------------------------- 输入采集

fn collect_inputs() -> Result<TakeoverInputs, String> {
    let state = with_inner(|state| {
        (
            backoff_anchor(state.last_attempt, state.last_failure),
            state.our_launch_at,
            state.last_wake_at,
            // 还没确认接管成功的那次重启，先按一次失败参与退避。
            state
                .consecutive_failures
                .saturating_add(u32::from(state.restart_unconfirmed)),
            state.restart_history_ms.clone(),
            state.pause_revision,
            state.takeover_in_flight,
        )
    });
    let platform_supported = PLATFORM_SUPPORTED;
    let enabled = is_enabled();
    let session_snapshot = codex_plus_launcher::session_snapshot();
    let latest = StatusStore::default().load_latest().ok().flatten();
    let actual_port = session_snapshot
        .debug_port
        .or_else(|| latest.as_ref().and_then(|status| status.debug_port))
        .unwrap_or_else(default_debug_port);
    let app_dir = resolve_app_dir(latest.as_ref());

    let app = match app_dir.as_deref() {
        Some(app_dir) => probe_desktop_app(app_dir),
        None => AppProbe::Unknown,
    };
    let current_pid = match &app {
        AppProbe::Running(key) => Some(key.pid),
        _ => None,
    };
    let multi_instance_running = app_dir.as_deref().is_some_and(|app_dir| {
        codex_plus_core::auto_takeover::has_other_desktop_instance(
            app_dir,
            actual_port,
            current_pid,
        )
    }) || multi_instance_running();

    let session = SessionSnapshot {
        owned: session_snapshot.owned,
        ready: session_snapshot.ready,
        // 只在本进程确实拥有会话时才认状态文件里的 status，否则会把上一代的
        // `running` 当成「已接管」，导致永远不接管。
        status: session_snapshot
            .owned
            .then(|| session_snapshot.status.clone())
            .flatten(),
        debug_port: session_snapshot.debug_port,
        started_at_ms: session_snapshot.started_at_ms,
    };
    let cdp_ready = codex_plus_core::cdp::endpoint_available(actual_port);
    // 「疑似有人在用」要把会话目录整个走一遍，只在真可能接管时才算（每 2 秒一次）。
    let user_active = matches!(app, AppProbe::Running(_))
        && !(cdp_ready && session.is_running())
        && user_seems_active();

    // 探测和扫描可能耗时很长。只能用本轮探测结果清理探测前已有的暂停。
    let paused_instance = with_inner(|live| {
        let paused = live.paused_instance.as_ref()?;
        if state.5 != live.pause_revision || matches!(app, AppProbe::Unknown) {
            return Some(paused.clone());
        }
        if let AppProbe::Running(current) = &app
            && current.matches_pause(paused)
        {
            return Some(current.clone());
        }
        live.paused_instance = None;
        if live.state == "paused" {
            live.state = "probing";
        }
        let _ = std::fs::remove_file(paused_instance_path());
        None
    });

    let now = Instant::now();
    let inputs = TakeoverInputs {
        enabled,
        platform_supported,
        session,
        app,
        cdp_ready,
        actual_port,
        multi_instance_running,
        takeover_in_progress: crate::commands::launch_in_progress() || state.6,
        ms_since_our_launch: state
            .1
            .map(|instant| now.duration_since(instant).as_millis() as u64),
        ms_since_last_attempt: state
            .0
            .map(|instant| now.duration_since(instant).as_millis() as u64),
        ms_since_wake: state
            .2
            .map(|instant| now.duration_since(instant).as_millis() as u64),
        consecutive_failures: state.3,
        user_active,
        active_policy: active_policy(),
        paused_instance,
        restart_history_ms: state.4,
        now_ms: now_ms(),
    };
    Ok(inputs)
}

/// 官方 App 主进程探测：判据在 core（macOS 与 Windows 各自实现），这里只提供
/// 解析好的 App 目录。
fn probe_desktop_app(app_dir: &Path) -> AppProbe {
    codex_plus_core::auto_takeover::probe_desktop_app(app_dir)
}

fn current_instance() -> Option<InstanceKey> {
    let latest = StatusStore::default().load_latest().ok().flatten();
    let app_dir = resolve_app_dir(latest.as_ref())?;
    match probe_desktop_app(&app_dir) {
        AppProbe::Running(key) => Some(key),
        _ => None,
    }
}

fn resolve_app_dir(latest: Option<&codex_plus_core::status::LaunchStatus>) -> Option<PathBuf> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    resolve_app_dir_for_saved(latest, Some(settings.codex_app_path.as_str()))
}

fn resolve_app_dir_for_saved(
    latest: Option<&codex_plus_core::status::LaunchStatus>,
    saved_app_path: Option<&str>,
) -> Option<PathBuf> {
    resolve_app_dir_with_fallback(
        latest.and_then(|status| status.codex_app.as_deref()),
        latest.and_then(|status| status.phase.as_deref()),
        saved_app_path,
        |saved| codex_plus_core::app_paths::resolve_codex_app_dir_with_saved(None, saved),
    )
}

fn resolve_app_dir_with_fallback(
    latest_app: Option<&str>,
    latest_phase: Option<&str>,
    saved_app_path: Option<&str>,
    resolve_fallback: impl FnOnce(Option<&str>) -> Option<PathBuf>,
) -> Option<PathBuf> {
    let latest_path = latest_app
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(Path::new);
    // Microsoft Store 自动更新后会更换 WindowsApps 版本目录，旧目录被删除或已交接给新版时，
    // 不能把 latest-status.json 里的旧路径当成强制覆盖而不回退，否则自动接管会一直停在 probe_unknown（#3940）。
    let handover = latest_phase == Some(codex_plus_core::launcher::UPDATED_HANDOVER_PHASE);
    if !handover
        && let Some(path) = latest_path
        && let Some(resolved) = codex_plus_core::app_paths::normalize_codex_app_path(path)
    {
        return Some(resolved);
    }
    if let Some(resolved) = resolve_fallback(saved_app_path) {
        return Some(resolved);
    }
    latest_path.and_then(codex_plus_core::app_paths::normalize_codex_app_path)
}

fn default_debug_port() -> u16 {
    codex_plus_core::ports::select_packaged_codex_debug_port(9229)
}

/// 多开实例在跑：多开 worker 是管理器自己拉起的进程，清单落在 app state 下。
/// 必须跳过，避免打断用户正在使用的第二实例。
fn multi_instance_running() -> bool {
    let root = codex_plus_core::paths::default_app_state_dir().join("codex-multi");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return false;
    };
    for entry in entries.flatten() {
        let manifest = entry.path().join("instance.json");
        let Ok(bytes) = std::fs::read(&manifest) else {
            continue;
        };
        let Ok(instance) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let Some(port) = instance
            .get("debugPort")
            .and_then(serde_json::Value::as_u64)
        else {
            continue;
        };
        let port = port as u16;
        if codex_plus_core::cdp::endpoint_available(port)
            || !codex_plus_core::watcher::find_codex_processes_for_debug_port(port).is_empty()
        {
            return true;
        }
    }
    false
}

/// 「疑似有人在用」：会话事件流最近有追加。运行中的任务会持续写
/// `~/.codex/sessions/**/*.jsonl`。只读、失败向保守（当作没在用，避免永不接管）。
fn user_seems_active() -> bool {
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    let sessions = home.join("sessions");
    let Ok(entries) = std::fs::read_dir(sessions) else {
        return false;
    };
    let mut newest: Option<std::time::SystemTime> = None;
    let mut stack = entries
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    while let Some(path) = stack.pop() {
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            if let Ok(children) = std::fs::read_dir(&path) {
                stack.extend(children.flatten().map(|entry| entry.path()));
            }
            continue;
        }
        if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
            continue;
        }
        if let Ok(modified) = metadata.modified()
            && newest.is_none_or(|current| modified > current)
        {
            newest = Some(modified);
        }
    }
    newest
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|elapsed| elapsed < USER_ACTIVE_WINDOW)
}

// ---------------------------------------------------------------- 执行动作

fn check_connection(restarting: bool, owned: bool, cdp_ready: bool) -> Result<(), &'static str> {
    match (restarting, owned, cdp_ready) {
        (_, true, _) => Err("session_owned"),
        (true, _, true) => Err("cdp_recovered"),
        (false, _, false) => Err("cdp_lost"),
        _ => Ok(()),
    }
}

fn check_live_connection(port: u16, restarting: bool, manual: bool) -> Result<(), &'static str> {
    if crate::app_is_exiting() || (!manual && STOP.load(Ordering::Acquire)) {
        return Err("disabled");
    }
    check_connection(
        restarting,
        codex_plus_launcher::session_snapshot().owned,
        codex_plus_core::cdp::endpoint_available(port),
    )
}

// 拿到启动锁后按原决策复核。不能把一次附着临时升级成重启，或把换代后的窗口当成原目标。
fn recheck_takeover(
    inputs: &TakeoverInputs,
    expected: &AppProbe,
    port: u16,
    restarting: bool,
    manual: bool,
) -> Result<(), &'static str> {
    if !manual && !inputs.enabled {
        return Err("disabled");
    }
    check_connection(restarting, inputs.session.owned, inputs.cdp_ready)?;
    if inputs.actual_port != port {
        return Err("port_changed");
    }
    if &inputs.app != expected || matches!(inputs.app, AppProbe::Unknown) {
        return Err("instance_changed");
    }
    if inputs.multi_instance_running {
        return Err("multi_instance");
    }
    if !manual && inputs.paused_instance.is_some() {
        return Err("paused_for_instance");
    }
    if !manual && inputs.user_active && inputs.active_policy == ActivePolicy::Defer {
        return Err("user_active");
    }
    Ok(())
}

fn wait_for_instance_exit(
    instance: &InstanceKey,
    budget: Duration,
    mut poll: impl FnMut() -> Result<AppProbe, &'static str>,
) -> Result<(), &'static str> {
    let deadline = Instant::now() + budget;
    loop {
        match poll()? {
            AppProbe::NotRunning => return Ok(()),
            AppProbe::Running(current) if &current == instance => {}
            AppProbe::Running(_) => return Err("instance_changed"),
            AppProbe::Unknown => return Err("probe_unknown"),
        }
        if Instant::now() >= deadline {
            return Err("still_running");
        }
        std::thread::sleep(EXIT_POLL);
    }
}

/// 自动接管只请求正常退出。超时、探测失败或恢复连接都不能继续到 launcher。
fn quiesce_desktop_app(
    app_dir: &Path,
    instance: &InstanceKey,
    port: u16,
    manual: bool,
    pause_revision: u64,
) -> Result<(), &'static str> {
    log_event(
        "takeover.quitting",
        json!({
            "pid": instance.pid,
            "lstart": instance.lstart,
            "graceMs": EXIT_GRACE.as_millis() as u64,
        }),
    );
    with_inner(|state| state.check_pause(instance, pause_revision, manual))?;
    if !codex_plus_core::auto_takeover::request_desktop_exit(app_dir, instance, true) {
        return Err("exit_request_failed");
    }
    let result = wait_for_instance_exit(instance, EXIT_GRACE, || {
        check_live_connection(port, true, manual)?;
        with_inner(|state| state.check_pause(instance, pause_revision, manual))?;
        Ok(probe_desktop_app(app_dir))
    });
    log_event(
        "takeover.exit_result",
        json!({
            "pid": instance.pid,
            "outcome": result.err().unwrap_or("exited"),
            "forced": false,
        }),
    );
    result
}

fn spawn_takeover(inputs: &TakeoverInputs, manual: bool) -> bool {
    let AppProbe::Running(instance) = inputs.app.clone() else {
        return false;
    };
    if !claim_takeover() {
        return false;
    }
    let actual_port = inputs.actual_port;
    let restarting = !inputs.cdp_ready;
    let pause_revision = with_inner(|state| state.pause_revision);
    // 实际启动放到独立线程：`launcher::start` 会阻塞到注入完成（冷启动可达百秒），
    // 探针线程不能卡在那里；串行锁交给启动线程持有，避免与用户点「启动」抢跑。
    let spawned = std::thread::Builder::new()
        .name("codex-plus-auto-takeover-worker".into())
        .spawn(move || {
            let _flight = TakeoverInFlightGuard;
            let launch_guard = match crate::commands::try_acquire_launch_guard_for_takeover() {
                Ok(guard) => guard,
                Err(message) => {
                    log_event(
                        "takeover.skipped",
                        json!({ "reason": "launch_in_progress", "message": message }),
                    );
                    return;
                }
            };
            let latest = StatusStore::default().load_latest().ok().flatten();
            let Some(app_dir) = resolve_app_dir(latest.as_ref()) else {
                log_event("takeover.skipped", json!({ "reason": "probe_unknown" }));
                return;
            };
            let check = |expected: &AppProbe| -> Result<(), &'static str> {
                let fresh = collect_inputs().map_err(|_| "probe_unknown")?;
                recheck_takeover(&fresh, expected, actual_port, restarting, manual)?;
                // 活动检测可能遍历大量文件，在动作前最后确认端口与内存会话。
                check_live_connection(actual_port, restarting, manual)?;
                #[cfg(windows)]
                if !codex_plus_core::auto_takeover::windows_takeover_port_matches(
                    &app_dir,
                    actual_port,
                    (!restarting).then_some(&instance),
                ) {
                    return Err("listener_changed");
                }
                Ok(())
            };
            let prepare = || -> Result<(), &'static str> {
                check(&AppProbe::Running(instance.clone()))?;
                let now = now_ms();
                let started = Instant::now();
                with_inner(|state| -> Result<(), &'static str> {
                    state.check_pause(&instance, pause_revision, manual)?;
                    if std::mem::take(&mut state.restart_unconfirmed) {
                        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                    }
                    state.cdp_miss_streak = 0;
                    state.our_launch_at = Some(started);
                    state.last_attempt = Some(started);
                    state.state = "taking_over";
                    state.last_reason = Some("takeover".to_string());
                    if restarting {
                        push_restart(&mut state.restart_history_ms, now);
                        state.restarts_total = state.restarts_total.saturating_add(1);
                    }
                    state.last_takeover_at_ms = Some(now);
                    Ok(())
                })?;
                log_event(
                    if restarting {
                        "takeover.restart_requested"
                    } else {
                        "takeover.attach_requested"
                    },
                    json!({ "debugPort": actual_port, "restarting": restarting }),
                );
                if restarting {
                    quiesce_desktop_app(&app_dir, &instance, actual_port, manual, pause_revision)?;
                    check(&AppProbe::NotRunning)?;
                }
                with_inner(|state| state.check_pause(&instance, pause_revision, manual))
            };
            if let Err(reason) = prepare() {
                with_inner(|state| {
                    state.cdp_miss_streak = 0;
                    if state.state == "taking_over" {
                        state.state = "probing";
                    }
                    state.last_reason = Some(reason.to_string());
                });
                log_event("takeover.skipped", json!({ "reason": reason, "pid": instance.pid }));
                return;
            }
            let request = crate::commands::LaunchRequest {
                app_path: app_dir.to_string_lossy().to_string(),
                debug_port: if restarting {
                    codex_plus_core::ports::select_packaged_codex_debug_port(actual_port)
                } else {
                    actual_port
                },
                helper_port: codex_plus_core::ports::select_platform_loopback_port(57321),
                sync_active_relay: true,
            };
            let debug_port = request.debug_port;
            if let Err(reason) = with_inner(|state| state.check_pause(&instance, pause_revision, manual)) {
                log_event("takeover.skipped", json!({ "reason": reason, "pid": instance.pid }));
                return;
            }
            let result = crate::commands::run_auto_takeover_launch(request, restarting);
            drop(launch_guard);
            match result {
                Ok(()) => {
                    let finished = Instant::now();
                    with_inner(|state| {
                        if restarting {
                            // 启动命令成功只说明 App 拉起来了；等探测确认已接管再清退避，
                            // 并以结束时刻重锚退避起点，避免启动本身耗时就把退避窗耗光（#3347）。
                            state.restart_unconfirmed = true;
                            state.last_attempt = Some(finished);
                        } else {
                            state.consecutive_failures = 0;
                        }
                        state.last_success = Some(finished);
                        state.our_launch_at = Some(finished);
                        state.state = "probing";
                        state.last_error = None;
                    });
                    log_event(
                        if restarting {
                            "takeover.ready"
                        } else {
                            "takeover.attached"
                        },
                        json!({ "debugPort": debug_port, "restarting": restarting }),
                    );
                }
                Err(error) => {
                    let failures = with_inner(|state| {
                        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                        state.last_failure = Some(Instant::now());
                        state.last_error = Some(error.clone());
                        state.state = "degraded";
                        state.consecutive_failures
                    });
                    log_event(
                        "takeover.degraded",
                        json!({
                            "message": error,
                            "consecutiveFailures": failures,
                            "backoffMs": backoff_delay_ms(failures),
                        }),
                    );
                }
            }
    });
    match spawned {
        Ok(_) => true,
        Err(error) => {
            release_takeover();
            log_event(
                "takeover.worker_start_failed",
                json!({ "message": error.to_string() }),
            );
            false
        }
    }
}

// ---------------------------------------------------------------- 跳过标记

fn paused_instance_path() -> PathBuf {
    codex_plus_core::paths::default_app_state_dir().join("auto-takeover-skip.json")
}

fn persist_paused_instance(key: &InstanceKey) {
    let bytes = serde_json::to_vec_pretty(&json!({
        "pid": key.pid,
        "lstart": key.lstart,
        "atMs": now_ms(),
    }))
    .unwrap_or_default();
    let _ = codex_plus_core::settings::atomic_write(&paused_instance_path(), &bytes);
}

/// 读回上次的「本次不接管」：管理器重开后，用户跳过的那个实例仍要跳过。
fn load_paused_instance() -> Option<InstanceKey> {
    let bytes = std::fs::read(paused_instance_path()).ok()?;
    let value = serde_json::from_slice::<serde_json::Value>(&bytes).ok()?;
    Some(InstanceKey::from_pause_record(
        u32::try_from(value.get("pid")?.as_u64()?).ok()?,
        value.get("lstart")?.as_str()?,
    ))
}

/// 退避计时锚点：取上次发起尝试与上次失败结束中更晚的那个。
///
/// `launcher` 一次失败常耗时 20~35 秒（超过 30 秒的首档退避），若只按发起时刻算，
/// 刚报 `takeover.degraded` 后 0.3 秒就会再次触发接管重启（#3347）。
fn backoff_anchor(
    last_attempt: Option<Instant>,
    last_failure: Option<Instant>,
) -> Option<Instant> {
    match (last_attempt, last_failure) {
        (Some(attempt), Some(failure)) => Some(attempt.max(failure)),
        (Some(attempt), None) => Some(attempt),
        (None, Some(failure)) => Some(failure),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_during_probe_or_exit_cancels_only_the_pending_automatic_attempt() {
        let instance = InstanceKey::new(42, "100");
        let mut state = Inner::default();
        let revision = state.pause_revision;
        assert!(state.check_pause(&instance, revision, false).is_ok());
        state.paused_instance = Some(instance.clone());
        state.pause_revision += 1;
        let paused = Err("paused_for_instance");
        assert_eq!(state.check_pause(&instance, revision, false), paused);
        assert_eq!(state.check_pause(&instance, state.pause_revision, false), paused);
        assert!(state.check_pause(&instance, revision, true).is_ok());
        state.paused_instance = None;
        assert_eq!(state.check_pause(&instance, revision, false), paused);
        let next = InstanceKey::new(42, "101");
        assert!(state.check_pause(&next, state.pause_revision, false).is_ok());
    }

    #[test]
    fn takeover_rechecks_original_instance_connection_and_activity_under_launch_guard() {
        let expected = AppProbe::Running(InstanceKey::new(42, "100"));
        let mut inputs = TakeoverInputs {
            enabled: true,
            app: expected.clone(),
            actual_port: 9231,
            takeover_in_progress: true,
            ..Default::default()
        };
        let check = |fresh: &TakeoverInputs| recheck_takeover(fresh, &expected, 9231, true, false);
        assert_eq!(check(&inputs), Ok(()));
        inputs.cdp_ready = true;
        assert_eq!(check(&inputs), Err("cdp_recovered"));
        assert_eq!(recheck_takeover(&inputs, &expected, 9231, false, false), Ok(()));
        inputs.cdp_ready = false;
        assert_eq!(
            recheck_takeover(&inputs, &expected, 9231, false, false),
            Err("cdp_lost")
        );
        inputs.session.owned = true;
        assert_eq!(check(&inputs), Err("session_owned"));
        inputs.session.owned = false;
        inputs.user_active = true;
        assert_eq!(check(&inputs), Err("user_active"));
        inputs.user_active = false;
        inputs.multi_instance_running = true;
        assert_eq!(check(&inputs), Err("multi_instance"));
        inputs.multi_instance_running = false;
        inputs.actual_port = 9229;
        assert_eq!(check(&inputs), Err("port_changed"));
        inputs.actual_port = 9231;
        inputs.app = AppProbe::Running(InstanceKey::new(42, "101"));
        assert_eq!(check(&inputs), Err("instance_changed"));
    }

    #[test]
    fn exit_wait_only_succeeds_on_confirmed_exit_without_recovery() {
        let instance = InstanceKey::new(42, "100");
        let wait = |probe: AppProbe, owned, ready| {
            wait_for_instance_exit(&instance, Duration::ZERO, || {
                check_connection(true, owned, ready)?;
                Ok(probe.clone())
            })
        };
        let running = AppProbe::Running(instance.clone());
        assert_eq!(wait(running.clone(), false, true), Err("cdp_recovered"));
        assert_eq!(wait(running.clone(), true, false), Err("session_owned"));
        assert_eq!(wait(running, false, false), Err("still_running"));
        assert_eq!(wait(AppProbe::Unknown, false, false), Err("probe_unknown"));
        let replacement = AppProbe::Running(InstanceKey::new(42, "101"));
        assert_eq!(wait(replacement, false, false), Err("instance_changed"));
        assert_eq!(wait(AppProbe::NotRunning, false, false), Ok(()));
    }

    #[test]
    fn backoff_anchor_uses_later_failure_finish_time() {
        let now = Instant::now();
        let started = now.checked_sub(Duration::from_secs(35)).unwrap_or(now);
        let anchor = backoff_anchor(Some(started), Some(now)).unwrap();
        assert_eq!(anchor, now);
        assert_eq!(backoff_anchor(Some(started), None), Some(started));
        assert_eq!(backoff_anchor(None, Some(now)), Some(now));
        assert_eq!(backoff_anchor(None, None), None);
    }

    #[test]
    fn takeover_claim_is_exclusive_until_the_worker_releases_it() {
        let mut state = Inner::default();
        assert!(claim_takeover_in_state(&mut state));
        assert!(!claim_takeover_in_state(&mut state));
        assert!(state.takeover_in_flight);
        state.takeover_in_flight = false;
        assert!(claim_takeover_in_state(&mut state));
    }

    #[test]
    fn default_debug_port_is_a_loopback_port() {
        assert!(default_debug_port() >= 1024);
    }

    #[test]
    fn platform_support_matches_the_build_target() {
        let payload = payload();
        assert_eq!(
            payload.platform_supported,
            cfg!(any(target_os = "macos", windows, target_os = "linux"))
        );
    }

    #[test]
    fn pause_without_a_running_app_reports_a_readable_error() {
        // 没有可探测的实例时不应静默成功。
        let result = pause_until_next_instance();
        assert!(result.is_err() || current_instance().is_some());
    }

    fn make_fake_store_app_dir(root: &Path, version: &str) -> PathBuf {
        let app_dir = root
            .join(format!("OpenAI.Codex_{version}_x64__2p2nqsd0c76g0"))
            .join("app");
        std::fs::create_dir_all(app_dir.join("resources")).unwrap();
        std::fs::write(app_dir.join("Codex.exe"), b"fake").unwrap();
        std::fs::write(app_dir.join("resources").join("app.asar"), b"fake").unwrap();
        app_dir
    }

    #[test]
    fn resolve_app_dir_falls_back_after_store_update_and_handover() {
        let temp = tempfile::tempdir().unwrap();
        let new_dir = make_fake_store_app_dir(temp.path(), "26.1218.6710.0");
        let missing_old_dir = temp
            .path()
            .join("OpenAI.Codex_26.1218.5643.0_x64__2p2nqsd0c76g0")
            .join("app");
        let saved = new_dir.to_string_lossy().to_string();

        // 1a. 更新切换瞬间旧目录已删、尚未写入 updated_handover 时，也必须回退到有效路径。
        let stale_running = codex_plus_core::status::LaunchStatus {
            status: "running".to_string(),
            phase: None,
            codex_app: Some(missing_old_dir.to_string_lossy().to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_app_dir_for_saved(Some(&stale_running), Some(&saved)),
            Some(new_dir.clone())
        );

        // 1b. Store 自动更新完成并写入 updated_handover、旧目录已删时，回退到最新有效路径。
        let stale_handover = codex_plus_core::status::LaunchStatus {
            status: "stopped".to_string(),
            phase: Some(codex_plus_core::launcher::UPDATED_HANDOVER_PHASE.to_string()),
            codex_app: Some(missing_old_dir.to_string_lossy().to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_app_dir_for_saved(Some(&stale_handover), Some(&saved)),
            Some(new_dir.clone())
        );

        // 2. 即便旧 Store 目录在 updated_handover 后尚未被回收，也应优先重新解析最新有效目录。
        let existing_old_dir = make_fake_store_app_dir(temp.path(), "26.1218.5643.0");
        let handover_latest = codex_plus_core::status::LaunchStatus {
            status: "stopped".to_string(),
            phase: Some(codex_plus_core::launcher::UPDATED_HANDOVER_PHASE.to_string()),
            codex_app: Some(existing_old_dir.to_string_lossy().to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_app_dir_for_saved(Some(&handover_latest), Some(&saved)),
            Some(new_dir.clone())
        );

        // 3. 常规运行期（非 updated_handover）且上次启动目录仍存在时，继续沿用上次启动目录。
        let normal_latest = codex_plus_core::status::LaunchStatus {
            status: "running".to_string(),
            phase: None,
            codex_app: Some(existing_old_dir.to_string_lossy().to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_app_dir_for_saved(Some(&normal_latest), Some(&saved)),
            Some(existing_old_dir.clone())
        );

        // 4. updated_handover 且默认/保存目录均无结果时，仍允许兜底回退到依然存在的原目录（原地更新的独立版）。
        assert_eq!(
            resolve_app_dir_with_fallback(
                Some(&existing_old_dir.to_string_lossy()),
                Some(codex_plus_core::launcher::UPDATED_HANDOVER_PHASE),
                None,
                |_| None,
            ),
            Some(existing_old_dir)
        );
    }
}
