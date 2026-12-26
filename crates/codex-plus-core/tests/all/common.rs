//! 各测试模块共享的辅助。

use std::sync::{Mutex, MutexGuard};

static GLOBAL_STATE: Mutex<()> = Mutex::new(());

/// 先停测试所属目录的后台，再重新抛出断言失败，避免 Windows 运行时退出时等住子进程管道。
/// future 若启动了连接等任务，必须先等待那些任务退出，不能在清理之后又启动后台。
pub async fn with_extension_backend_cleanup<T>(
    managers: &[&codex_plus_core::user_scripts::UserScriptManager],
    future: impl std::future::Future<Output = T>,
) -> T {
    use futures_util::FutureExt;

    let outcome = std::panic::AssertUnwindSafe(future).catch_unwind().await;
    for manager in managers {
        codex_plus_core::extension_backend::stop_all(manager).await;
    }
    match outcome {
        Ok(value) => value,
        Err(failure) => std::panic::resume_unwind(failure),
    }
}

/// 串行化会改进程级状态的用例：设置路径覆盖、诊断日志路径、环境变量等。
///
/// 合并前这些用例分散在不同测试程序里，靠进程隔离互不干扰；合并后同一进程内并行，
/// 各文件必须共用这一把锁。锁不可重入，同一用例里不要嵌套获取。
/// 中毒容忍：一个用例失败不应把后续用例一起带崩。
pub fn global_state_lock() -> MutexGuard<'static, ()> {
    GLOBAL_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 在订阅路由测试里同时隔离请求和刷新端点，即使断言失败也恢复环境。
pub struct OfficialLoopback {
    previous: [(&'static str, Option<std::ffi::OsString>); 2],
    _lock: MutexGuard<'static, ()>,
}

impl OfficialLoopback {
    pub fn new(url: &str) -> Self {
        assert!(url.starts_with("http://127.0.0.1:"));
        let lock = global_state_lock();
        let previous = [
            "CODEX_PLUS_OFFICIAL_BASE_URL",
            "CODEX_PLUS_OFFICIAL_TOKEN_URL",
        ]
        .map(|name| (name, std::env::var_os(name)));
        for (name, _) in &previous {
            unsafe { std::env::set_var(name, url) };
        }
        Self {
            previous,
            _lock: lock,
        }
    }

    pub fn provider(
        &self,
        id: &str,
        model: &str,
        on_limit: codex_plus_core::gateway::store::SubscriptionLimitAction,
    ) -> codex_plus_core::gateway::store::GatewayProvider {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        use codex_plus_core::gateway::store::{GatewayProvider, SubscriptionPolicy};
        use codex_plus_core::settings::{RelayMode, RelayProfile, RelayProtocol};
        use serde_json::json;

        let claims = URL_SAFE_NO_PAD.encode(json!({"sub": id}).to_string());
        let relay = RelayProfile {
            id: id.into(),
            name: id.into(),
            model: model.into(),
            model_list: model.into(),
            relay_mode: RelayMode::Official,
            protocol: RelayProtocol::Responses,
            auth_contents: json!({
                "auth_mode": "chatgpt", "codex_plus_gateway": true,
                "tokens": {
                    "id_token": format!("header.{claims}.signature"),
                    "access_token": "fixture", "account_id": id,
                }
            })
            .to_string(),
            ..Default::default()
        };
        let mut provider = GatewayProvider::new(relay, "login:chatgpt");
        provider.subscription_policy = Some(SubscriptionPolicy {
            on_limit,
            ..Default::default()
        });
        provider.proxy = "direct".into();
        provider
    }
}

impl Drop for OfficialLoopback {
    fn drop(&mut self) {
        for (name, value) in &self.previous {
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

pub struct IsolatedTestState {
    _paths: IsolatedTestPaths,
    _lock: MutexGuard<'static, ()>,
}

impl IsolatedTestState {
    pub fn new() -> Self {
        let lock = global_state_lock();
        Self {
            _paths: IsolatedTestPaths::new(),
            _lock: lock,
        }
    }
}

struct IsolatedTestPaths {
    previous_settings: Option<std::path::PathBuf>,
    previous_log: Option<std::path::PathBuf>,
    _directory: tempfile::TempDir,
}

impl IsolatedTestPaths {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let previous_settings = codex_plus_core::paths::set_settings_path_for_tests(Some(
            directory.path().join("settings.json"),
        ));
        let previous_log = codex_plus_core::diagnostic_log::swap_diagnostic_log_path_for_tests(
            Some(directory.path().join("codex-plus.log")),
        );
        Self {
            previous_settings,
            previous_log,
            _directory: directory,
        }
    }
}

impl Drop for IsolatedTestPaths {
    fn drop(&mut self) {
        codex_plus_core::paths::set_settings_path_for_tests(self.previous_settings.take());
        codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(
            self.previous_log.take(),
        );
    }
}

#[test]
fn isolated_paths_restore_default_log_resolution() {
    let _lock = global_state_lock();
    let _outer = IsolatedTestPaths::new();
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(None);
    {
        let isolated = IsolatedTestPaths::new();
        assert_eq!(
            codex_plus_core::diagnostic_log::diagnostic_log_path(),
            isolated._directory.path().join("codex-plus.log")
        );
    }
    assert_eq!(
        codex_plus_core::diagnostic_log::swap_diagnostic_log_path_for_tests(None),
        None
    );
    assert_eq!(
        codex_plus_core::diagnostic_log::diagnostic_log_path(),
        codex_plus_core::paths::default_diagnostic_log_path()
    );
}

#[test]
fn isolated_paths_restore_explicit_log_path() {
    let _lock = global_state_lock();
    let outer = IsolatedTestPaths::new();
    let previous_settings = codex_plus_core::paths::default_settings_path();
    let previous_log = codex_plus_core::diagnostic_log::diagnostic_log_path();
    {
        let isolated = IsolatedTestPaths::new();
        assert_ne!(
            codex_plus_core::diagnostic_log::diagnostic_log_path(),
            previous_log
        );
        assert_eq!(
            codex_plus_core::paths::default_settings_path(),
            isolated._directory.path().join("settings.json")
        );
    }
    assert_eq!(
        codex_plus_core::paths::default_settings_path(),
        previous_settings
    );
    assert_eq!(
        codex_plus_core::diagnostic_log::diagnostic_log_path(),
        previous_log
    );
    drop(outer);
}
