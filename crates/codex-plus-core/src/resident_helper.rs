//! 进程内常驻的本地协议代理 helper。
//!
//! 背景：协议转换 / 聚合 / 请求避震等能力依赖 `config.toml` 里写死的本地代理
//! 地址（默认 `http://127.0.0.1:57321/v1`）。helper 过去只在
//! `launch_and_inject` 里随 Codex 会话启动，Codex 一退出就关闭；于是「不从
//! Codex++ 启动 Codex」（终端 CLI、IDE 插件、直接双击官方 App）时，config 指向
//! 的端口没人监听，请求直接连不上。
//!
//! 本模块让管理器在运行期托管一个常驻 helper：
//! - Codex++ 启动 / 恢复 / 供应商切换后，只要 live `config.toml` 指向本地代理，
//!   就把 helper 拉起来（端口取 `protocol_proxy::protocol_proxy_port()`）；
//! - Codex 会话结束不关闭，只有 Codex++ 退出时才停止；
//! - 启动链路里的 `DefaultLaunchHooks::start_helper` 会识别常驻 helper 并复用，
//!   避免二次 bind 同一个端口失败。
//!
//! 因此只要 Codex++ 在跑，config.toml 里的本地代理地址就是可用的，与 Codex
//! 由谁启动无关。

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context;

use crate::launcher::{DefaultLaunchHooks, LaunchHooks};

/// 等待常驻 helper 线程确认「已绑定（或绑定失败）」的上限。
///
/// bind 本身是立即返回的，这里只防线程调度极端卡死，不作为端口等待逻辑。
const START_TIMEOUT: Duration = Duration::from_secs(10);

const RESIDENT_HELPER_THREAD: &str = "codex-plus-resident-helper";
const RESIDENT_HELPER_STACK_SIZE: usize = 8 * 1024 * 1024;

/// 管理器重启/更新后旧进程可能还没放开监听：短暂重试等它让位，而不是直接
/// 放弃常驻（否则这次启动会退回「会话 helper」，Codex 退出后又没人监听了）。
const ADDRESS_IN_USE_RETRY_ATTEMPTS: u32 = 5;
const ADDRESS_IN_USE_RETRY_INTERVAL: Duration = Duration::from_millis(200);

struct ResidentHelper {
    port: u16,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn resident_slot() -> &'static Mutex<Option<ResidentHelper>> {
    static SLOT: OnceLock<Mutex<Option<ResidentHelper>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// 启停共用一把锁。换端口时从取走旧实例到新实例登记之间槽位为空，
/// 此时退出必须等绑定（含重试）结束，否则停止返回后仍可能启动新实例。
// 保存当前等待端口交接的取消句柄。新配置、显式停止都会丢弃旧句柄唤醒等待线程。
type PendingHandover = Option<std::sync::mpsc::Sender<()>>;

fn lock_lifecycle() -> std::sync::MutexGuard<'static, PendingHandover> {
    static LOCK: OnceLock<Mutex<PendingHandover>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn lock_slot() -> std::sync::MutexGuard<'static, Option<ResidentHelper>> {
    resident_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// 常驻 helper 当前监听的端口；没有常驻 helper 时返回 `None`。
pub fn resident_helper_port() -> Option<u16> {
    lock_slot().as_ref().filter(|helper| {
        helper.thread.as_ref().is_some_and(|thread| !thread.is_finished())
            && helper.stop.as_ref().is_some_and(|stop| !stop.is_closed())
    }).map(|helper| helper.port)
}

/// 确保常驻 helper 监听在 `port` 上。
///
/// 幂等：已经监听同一端口时直接返回成功；已在其它端口时先停旧的再起新的。
/// 端口被「上一个 Codex++ 进程」短暂占用时会小窗口重试；被其它程序持续占用时
/// 返回错误，由调用方决定是否降级（不在这里静默换端口，因为该端口已经写进
/// `config.toml` 的 `base_url`）。
pub fn ensure_resident_helper(port: u16) -> anyhow::Result<()> {
    ensure_with_handover(port, false)
}

/// 管理器升级时旧实例可能在最初一秒之后才停止（#3625）。保留同步结果，
/// 只在固定端口被占用时限次等候，绝不改写配置或把其它服务认作我们的 helper。
pub fn ensure_resident_helper_with_handover(port: u16) -> anyhow::Result<()> {
    ensure_with_handover(port, true)
}

pub fn cancel_pending_handover() {
    lock_lifecycle().take();
}

fn ensure_with_handover(port: u16, handover: bool) -> anyhow::Result<()> {
    let mut pending = lock_lifecycle();
    pending.take();
    if resident_helper_port() == Some(port) {
        return Ok(());
    }
    let previous = lock_slot().take();
    if let Some(previous) = previous {
        stop_helper(previous, "replace");
    }
    let mut attempt = 0u32;
    loop {
        match start_helper(port) {
            Ok(()) => return Ok(()),
            Err(error)
                if attempt < ADDRESS_IN_USE_RETRY_ATTEMPTS
                    && crate::launcher::error_is_address_in_use(&error) =>
            {
                attempt += 1;
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "resident_helper.bind_retry",
                    serde_json::json!({ "port": port, "attempt": attempt }),
                );
                std::thread::sleep(ADDRESS_IN_USE_RETRY_INTERVAL);
            }
            Err(error) => {
                if handover && crate::launcher::error_is_address_in_use(&error) {
                    *pending = wait_for_handover(port);
                }
                return Err(error);
            }
        }
    }
}

fn wait_for_handover(port: u16) -> PendingHandover {
    use std::sync::mpsc::{channel, RecvTimeoutError, TryRecvError};
    let (stop, cancelled) = channel();
    let task = std::thread::Builder::new()
        .name("codex-plus-helper-handover".into())
        .spawn(move || {
            for delay in [500, 1000, 2000, 4000, 8000] {
                if cancelled.recv_timeout(Duration::from_millis(delay)) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
                // 不能在等锁之前判断取消。停止、换端口恰好发生在等锁期间时，旧线程必须退出。
                let mut pending = lock_lifecycle();
                if cancelled.try_recv() != Err(TryRecvError::Empty) || lock_slot().is_some() {
                    return;
                }
                match start_helper(port) {
                    Ok(()) => {
                        pending.take();
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "resident_helper.handover_ready", serde_json::json!({ "port": port }),
                        );
                        return;
                    }
                    Err(error) if crate::launcher::error_is_address_in_use(&error) => {}
                    Err(_) => break,
                }
            }
            let mut pending = lock_lifecycle();
            if cancelled.try_recv() == Err(TryRecvError::Empty) {
                pending.take();
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "resident_helper.handover_failed", serde_json::json!({ "port": port }),
                );
            }
        });
    task.ok().map(|_| stop)
}

/// 停止常驻 helper。Codex++ 退出时调用；Codex 会话结束不应调用。
pub fn stop_resident_helper() {
    let mut pending = lock_lifecycle();
    pending.take();
    let helper = { lock_slot().take() };
    if let Some(helper) = helper {
        stop_helper(helper, "shutdown");
    }
}

fn start_helper(port: u16) -> anyhow::Result<()> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<anyhow::Result<()>>();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::Builder::new()
        .name(RESIDENT_HELPER_THREAD.to_string())
        .stack_size(RESIDENT_HELPER_STACK_SIZE)
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .thread_stack_size(RESIDENT_HELPER_STACK_SIZE)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = ready_tx.send(Err(error.into()));
                    return;
                }
            };
            runtime.block_on(async move {
                let hooks = std::sync::Arc::new(DefaultLaunchHooks::default());
                if let Err(error) = hooks.start_helper(port).await {
                    let _ = ready_tx.send(Err(error));
                    return;
                }
                let scripts_config = crate::user_scripts::default_user_scripts_config_dir().join("user_scripts.json");
                let mut scripts_cache = ScriptsConfigCache::new(scripts_config);
                let mut scripts_revision = scripts_cache.revision().await;
                let mut models_revision = crate::gateway::store::discovered_models_revision();
                let _ = ready_tx.send(Ok(()));
                // 启动时先记录拓展基线，不主动改写 Agent 配置；
                // 仅在运行期拓展脚本或发现模型实际变化时再刷新已接入且未漂移的 Agent。
                let mut providers = None;
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                tokio::pin!(stop_rx);
                loop {
                    tokio::select! {
                        _ = &mut stop_rx => break,
                        _ = interval.tick() => {
                            let next_scripts = scripts_cache.revision().await;
                            let next_models = crate::gateway::store::discovered_models_revision();
                            if next_scripts != scripts_revision || next_models != models_revision || providers.is_none() {
                                let previous = providers.clone();
                                let result = tokio::task::spawn_blocking(move || {
                                    let current = crate::gateway::store::GatewaySettings::default()
                                        .with_extension_providers().providers;
                                    if let Some(prev) = previous.as_ref()
                                        && prev != &current
                                    {
                                        let context = crate::gateway::apply::ApplyContext::default_paths(port);
                                        crate::gateway::apply::refresh_enabled_coalesced(&context)?;
                                    }
                                    anyhow::Ok(current)
                                }).await;
                                match result {
                                    Ok(Ok(current)) => {
                                        providers = Some(current);
                                        scripts_revision = next_scripts;
                                        models_revision = next_models;
                                    }
                                    Ok(Err(error)) => {
                                        let _ = crate::diagnostic_log::append_diagnostic_log(
                                            "gateway.extension_catalog_refresh_failed",
                                            serde_json::json!({ "message": format!("{error:#}") }),
                                        );
                                    }
                                    Err(error) => {
                                        let _ = crate::diagnostic_log::append_diagnostic_log(
                                            "gateway.extension_catalog_refresh_failed",
                                            serde_json::json!({ "message": error.to_string() }),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                crate::gateway::skydive::shutdown().await;
                hooks.shutdown_helper(port).await;
            });
        })
        .context("启动常驻 helper 线程失败")?;

    match ready_rx.recv_timeout(START_TIMEOUT) {
        Ok(Ok(())) => {
            let mut slot = lock_slot();
            if slot.is_some() {
                // 正常不会发生（ensure 已串行化），防御性收尾避免泄漏线程。
                drop(slot);
                let _ = stop_tx.send(());
                let _ = thread.join();
                anyhow::bail!("常驻 helper 已被其他线程占用");
            }
            *slot = Some(ResidentHelper {
                port,
                stop: Some(stop_tx),
                thread: Some(thread),
            });
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "resident_helper.listening",
                serde_json::json!({ "port": port }),
            );
            Ok(())
        }
        Ok(Err(error)) => {
            let _ = thread.join();
            Err(error)
        }
        Err(_) => {
            let _ = stop_tx.send(());
            let _ = thread.join();
            anyhow::bail!("等待常驻 helper 绑定端口 {port} 超时")
        }
    }
}

fn stop_helper(mut helper: ResidentHelper, reason: &str) {
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "resident_helper.stopping",
        serde_json::json!({ "port": helper.port, "reason": reason }),
    );
    if let Some(stop) = helper.stop.take() {
        let _ = stop.send(());
    }
    if let Some(thread) = helper.thread.take() {
        let _ = thread.join();
    }
}

struct ScriptsConfigCache {
    path: std::path::PathBuf,
}

impl ScriptsConfigCache {
    fn new(path: std::path::PathBuf) -> Self {
        Self { path }
    }

    /// 异步读取配置摘要，避免阻塞常驻单线程 Tokio 循环，同时能识别等长且 mtime 相同的原地改写。
    async fn revision(&mut self) -> Option<[u8; 32]> {
        let bytes = tokio::fs::read(&self.path).await.ok()?;
        use sha2::Digest;
        let hash: [u8; 32] = sha2::Sha256::digest(&bytes).into();
        Some(hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scripts_config_cache_detects_equal_length_same_mtime_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("user_scripts.json");
        let mut cache = ScriptsConfigCache::new(path.clone());

        assert_eq!(cache.revision().await, None);

        let a = br#"{"enabled":true }"#;
        let b = br#"{"enabled":false}"#;
        assert_eq!(a.len(), b.len());
        tokio::fs::write(&path, a).await.unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let first = cache.revision().await;
        assert!(first.is_some());
        assert_eq!(cache.revision().await, first);

        // 等长且修改时间相同的原地改写也必须立即察觉。
        tokio::fs::write(&path, b).await.unwrap();
        std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_modified(modified).unwrap();
        let second = cache.revision().await;
        assert!(second.is_some());
        assert_ne!(second, first);

        tokio::fs::remove_file(&path).await.unwrap();
        assert_eq!(cache.revision().await, None);
    }
}
