use std::fs::File;
use std::net::{TcpListener, ToSocketAddrs};
use std::path::{Path, PathBuf};

use fs2::FileExt;

pub const LAUNCHER_GUARD_PORT_BASE: u16 = 57320;
pub const MANAGER_GUARD_PORT_BASE: u16 = 57319;

/// Offset applied to guard port base to avoid conflicts in multi-user
/// environments (Windows RDP, shared servers, etc.).
///
/// 角色端口、通用端口、显式偏移都缺省时，Windows 按用户名隔离。
fn guard_port_offset() -> u16 {
    // env var exact port takes priority (caller handles it via override functions below)
    #[cfg(windows)]
    {
        if let Ok(user) = std::env::var("USERNAME") {
            let hash: u16 = user.bytes().fold(0u16, |acc, b| acc.wrapping_add(b as u16));
            return hash % 1000;
        }
    }
    0
}

fn guard_port(role_env: &str, base: u16) -> u16 {
    let read = |name: &str| std::env::var(name).ok()?.trim().parse::<u16>().ok();
    read(role_env)
        .or_else(|| read("CODEX_PLUS_GUARD_PORT"))
        .or_else(|| base.checked_add(read("CODEX_PLUS_GUARD_PORT_OFFSET")?))
        .unwrap_or_else(|| base + guard_port_offset())
}

/// 保留通用覆盖作为 launcher 的端口。多开 worker 的专属值优先。
pub fn launcher_guard_port() -> u16 {
    guard_port("CODEX_PLUS_LAUNCHER_GUARD_PORT", LAUNCHER_GUARD_PORT_BASE)
}

/// 锁文件和监听地址都按端口区分。两个角色同时指定同一端口时，
/// 管理器使用相邻端口，保持同角色互斥和原有锁文件布局。0 沿用无锁语义。
pub fn manager_guard_port() -> u16 {
    let port = guard_port("CODEX_PLUS_MANAGER_GUARD_PORT", MANAGER_GUARD_PORT_BASE);
    if port == 0 || port != launcher_guard_port() {
        return port;
    }
    if port == 1 { 2 } else { port - 1 }
}

pub fn select_platform_loopback_port(requested: u16) -> u16 {
    select_platform_loopback_port_with(
        requested,
        cfg!(windows),
        can_bind_loopback_port,
        find_available_loopback_port,
    )
}

pub fn select_packaged_codex_debug_port(requested: u16) -> u16 {
    select_packaged_codex_debug_port_with(
        requested,
        can_bind_loopback_port,
        crate::cdp::endpoint_available,
        find_available_loopback_port,
    )
}

/// 挑选调试端口：能绑定就用请求值；已被占用但确实是 Codex 自己的 CDP 端点也沿用
/// （避免把正在运行的实例判成冲突而重复拉起）；被别的进程占用时改用空闲端口。
///
/// 早期实现只在 Windows 做占用检测（`!is_windows` 直接短路），macOS 无条件把请求
/// 端口交给 Codex。于是 9229 被第三方进程（如 SkyComputerUseService）占用时，
/// 新实例拿不到该端口、注入永久失败（issue #247）。
pub fn select_packaged_codex_debug_port_with(
    requested: u16,
    can_bind: impl Fn(u16) -> bool,
    is_existing_cdp: impl Fn(u16) -> bool,
    find_available: impl Fn() -> u16,
) -> u16 {
    if can_bind(requested) || is_existing_cdp(requested) {
        requested
    } else {
        find_available()
    }
}

pub fn select_platform_loopback_port_with(
    requested: u16,
    is_windows: bool,
    can_bind: impl Fn(u16) -> bool,
    find_available: impl Fn() -> u16,
) -> u16 {
    if !is_windows || can_bind(requested) {
        requested
    } else {
        find_available()
    }
}

pub fn can_bind_loopback_port(port: u16) -> bool {
    if port == 0 {
        return true;
    }
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

pub fn find_available_loopback_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .unwrap_or(0)
}

pub fn can_connect_loopback_port(port: u16) -> bool {
    ("127.0.0.1", port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addresses| addresses.next())
        .and_then(|address| {
            std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_millis(200))
                .ok()
        })
        .is_some()
}

pub fn acquire_loopback_port_guard(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(("127.0.0.1", port))
}

#[derive(Debug)]
pub struct LoopbackPortGuard {
    _lock_file: Option<File>,
    lock_path: Option<PathBuf>,
    _listener: Option<TcpListener>,
    using_fallback_lock: bool,
}

impl LoopbackPortGuard {
    pub fn listener(listener: TcpListener) -> Self {
        Self {
            _lock_file: None,
            lock_path: None,
            _listener: Some(listener),
            using_fallback_lock: false,
        }
    }

    fn locked_listener(file: File, path: PathBuf, listener: TcpListener) -> Self {
        Self {
            _lock_file: Some(file),
            lock_path: Some(path),
            _listener: Some(listener),
            using_fallback_lock: false,
        }
    }

    fn fallback_lock(file: File, path: PathBuf) -> Self {
        Self {
            _lock_file: Some(file),
            lock_path: Some(path),
            _listener: None,
            using_fallback_lock: true,
        }
    }

    pub fn fallback_path(&self) -> Option<&Path> {
        self.using_fallback_lock
            .then_some(())
            .and_then(|_| self.lock_path.as_deref())
    }
}

pub fn acquire_resilient_loopback_port_guard(port: u16) -> std::io::Result<LoopbackPortGuard> {
    acquire_resilient_loopback_port_guard_at(port, &crate::paths::default_app_state_dir())
}

fn acquire_resilient_loopback_port_guard_at(
    port: u16,
    state_dir: &Path,
) -> std::io::Result<LoopbackPortGuard> {
    acquire_resilient_loopback_port_guard_with(port, state_dir, acquire_loopback_port_guard)
}

fn acquire_resilient_loopback_port_guard_with(
    port: u16,
    state_dir: &Path,
    bind: impl Fn(u16) -> std::io::Result<TcpListener>,
) -> std::io::Result<LoopbackPortGuard> {
    if port == 0 {
        return bind(port).map(LoopbackPortGuard::listener);
    }

    // 走到这里说明本进程拿到了排他锁，即「没有别的 Codex++ 实例正持有该守卫」。
    // 这一点必须作为唯一判据：端口能 connect 只说明那个端口上有东西在监听，
    // 说明不了监听者是本产品。端口被无关进程（或已退出实例留下的僵尸监听）
    // 占着时仍可 connect，若据此返回 AddrInUse，调用方会判定「已有实例在跑」
    // 并静默退出，用户侧就是「退出后不重启系统就打不开」（issue #1083）。
    // 因此端口占用一律降级成锁文件守卫：单实例语义由锁保证，端口只是加速项。
    let (file, path) = acquire_lock_guard(port, state_dir)?;
    match bind(port) {
        Ok(listener) => Ok(LoopbackPortGuard::locked_listener(file, path, listener)),
        Err(error)
            if error.kind() == std::io::ErrorKind::AddrInUse || port_bind_forbidden(&error) =>
        {
            Ok(LoopbackPortGuard::fallback_lock(file, path))
        }
        Err(error) => Err(error),
    }
}

/// 端口被系统禁止绑定（Windows 保留端口区间返回 os error 10013），
/// 与「端口被占用」（AddrInUse）不同，这类失败重试也不会好。
pub(crate) fn port_bind_forbidden(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(10013))
}

fn acquire_lock_guard(port: u16, state_dir: &Path) -> std::io::Result<(File, PathBuf)> {
    let dir = state_dir.join("locks");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("loopback-port-{port}.lock"));
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    file.try_lock_exclusive().map_err(normalize_lock_error)?;
    Ok((file, path))
}

fn normalize_lock_error(error: std::io::Error) -> std::io::Error {
    match error.raw_os_error() {
        Some(33) => std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "loopback port guard lock is already held",
        ),
        _ => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    static GUARD_PORT_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn resilient_guard_holds_lock_and_listener_when_requested_port_is_available() {
        let temp = tempfile::tempdir().unwrap();
        let port = find_available_loopback_port();

        let guard = acquire_resilient_loopback_port_guard_at(port, temp.path()).unwrap();

        assert!(guard.lock_path.is_some());
        assert!(guard._listener.is_some());
        assert!(guard.fallback_path().is_none());
    }

    #[test]
    fn resilient_guard_reports_lock_conflict_when_instance_lock_is_held() {
        let temp = tempfile::tempdir().unwrap();
        let port = find_available_loopback_port();
        let _guard = acquire_resilient_loopback_port_guard_at(port, temp.path()).unwrap();

        let second = acquire_resilient_loopback_port_guard_at(port, temp.path()).unwrap_err();

        assert_eq!(second.kind(), std::io::ErrorKind::WouldBlock);
    }

    #[test]
    fn resilient_guard_uses_lock_fallback_when_requested_port_is_taken() {
        // 端口被占（哪怕上面还有进程能 connect）时不能再判成「已有实例」：
        // 判据只有锁，否则僵尸监听会让新实例静默退出（issue #1083）。
        let temp = tempfile::tempdir().unwrap();
        let guard = acquire_resilient_loopback_port_guard_with(57319, temp.path(), |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                "port busy",
            ))
        })
        .unwrap();

        assert!(guard._listener.is_none());
        assert!(guard.fallback_path().is_some());
    }

    #[test]
    fn resilient_guard_uses_lock_fallback_when_requested_port_is_not_connectable() {
        let temp = tempfile::tempdir().unwrap();
        let guard = acquire_resilient_loopback_port_guard_with(57319, temp.path(), |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                "stale port",
            ))
        })
        .unwrap();

        assert!(guard._listener.is_none());
        assert!(guard.fallback_path().is_some());

        let second = acquire_resilient_loopback_port_guard_with(57319, temp.path(), |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                "stale port",
            ))
        })
        .unwrap_err();
        assert_eq!(second.kind(), std::io::ErrorKind::WouldBlock);
    }

    #[test]
    fn resilient_guard_uses_lock_fallback_when_port_bind_is_forbidden() {
        let temp = tempfile::tempdir().unwrap();
        let guard = acquire_resilient_loopback_port_guard_with(57319, temp.path(), |_| {
            Err(std::io::Error::from_raw_os_error(10013))
        })
        .unwrap();

        assert!(guard._listener.is_none());
        assert!(guard.fallback_path().is_some());
    }

    #[test]
    fn launcher_guard_port_returns_base_when_no_env_override() {
        let _guard = guard_port_env_lock();
        _clear_guard_port_env_vars();
        let port = launcher_guard_port();
        // On non-Windows: LAUNCHER_GUARD_PORT_BASE + 0
        // On Windows: LAUNCHER_GUARD_PORT_BASE + USERNAME hash mod 1000
        assert!(port >= LAUNCHER_GUARD_PORT_BASE);
        assert!(port < LAUNCHER_GUARD_PORT_BASE + 1000);
    }

    #[test]
    fn manager_guard_port_returns_base_when_no_env_override() {
        let _guard = guard_port_env_lock();
        _clear_guard_port_env_vars();
        let port = manager_guard_port();
        assert!(port >= MANAGER_GUARD_PORT_BASE);
        assert!(port < MANAGER_GUARD_PORT_BASE + 1000);
    }

    #[test]
    fn launcher_guard_port_honors_env_override() {
        let _guard = guard_port_env_lock();
        _clear_guard_port_env_vars();
        unsafe { std::env::set_var("CODEX_PLUS_GUARD_PORT", "9999") };
        let port = launcher_guard_port();
        unsafe { std::env::remove_var("CODEX_PLUS_GUARD_PORT") };
        assert_eq!(port, 9999);
    }

    #[test]
    fn generic_guard_override_allows_manager_and_embedded_launcher() {
        let _guard = guard_port_env_lock();
        _clear_guard_port_env_vars();
        let root = tempfile::tempdir().unwrap();
        let busy = |_| Err(std::io::Error::from(std::io::ErrorKind::AddrInUse));
        for value in ["1", "50000", "65535"] {
            unsafe { std::env::set_var("CODEX_PLUS_GUARD_PORT", value) };
            let manager = manager_guard_port();
            let launcher = launcher_guard_port();
            assert_ne!(manager, launcher);
            let _manager =
                acquire_resilient_loopback_port_guard_with(manager, root.path(), busy).unwrap();
            let _launcher =
                acquire_resilient_loopback_port_guard_with(launcher, root.path(), busy).unwrap();
            for port in [manager, launcher] {
                assert!(
                    acquire_resilient_loopback_port_guard_with(port, root.path(), busy).is_err()
                );
            }
        }
        unsafe {
            std::env::set_var("CODEX_PLUS_LAUNCHER_GUARD_PORT", "40000");
            std::env::set_var("CODEX_PLUS_MANAGER_GUARD_PORT", "40000");
        }
        assert_eq!(launcher_guard_port(), 40000);
        assert_ne!(manager_guard_port(), launcher_guard_port());
        _clear_guard_port_env_vars();
    }

    #[test]
    fn launcher_guard_port_honors_specific_env_override() {
        let _guard = guard_port_env_lock();
        _clear_guard_port_env_vars();
        unsafe { std::env::set_var("CODEX_PLUS_LAUNCHER_GUARD_PORT", "8888") };
        let port = launcher_guard_port();
        unsafe { std::env::remove_var("CODEX_PLUS_LAUNCHER_GUARD_PORT") };
        assert_eq!(port, 8888);
    }

    #[test]
    fn manager_guard_port_honors_specific_env_override() {
        let _guard = guard_port_env_lock();
        _clear_guard_port_env_vars();
        unsafe { std::env::set_var("CODEX_PLUS_MANAGER_GUARD_PORT", "7777") };
        let port = manager_guard_port();
        unsafe { std::env::remove_var("CODEX_PLUS_MANAGER_GUARD_PORT") };
        assert_eq!(port, 7777);
    }

    #[test]
    fn launcher_guard_port_honors_offset_env() {
        let _guard = guard_port_env_lock();
        _clear_guard_port_env_vars();
        unsafe { std::env::set_var("CODEX_PLUS_GUARD_PORT_OFFSET", "50") };
        let port = launcher_guard_port();
        unsafe { std::env::remove_var("CODEX_PLUS_GUARD_PORT_OFFSET") };
        assert_eq!(port, LAUNCHER_GUARD_PORT_BASE + 50);
    }

    fn guard_port_env_lock() -> MutexGuard<'static, ()> {
        GUARD_PORT_ENV_LOCK
            .lock()
            .expect("guard port env lock should not be poisoned")
    }

    /// Clear all guard-port env vars to prevent cross-test contamination
    /// when cargo runs tests in parallel threads.
    fn _clear_guard_port_env_vars() {
        unsafe {
            let _ = std::env::remove_var("CODEX_PLUS_GUARD_PORT");
            let _ = std::env::remove_var("CODEX_PLUS_LAUNCHER_GUARD_PORT");
            let _ = std::env::remove_var("CODEX_PLUS_MANAGER_GUARD_PORT");
            let _ = std::env::remove_var("CODEX_PLUS_GUARD_PORT_OFFSET");
        }
    }
}
