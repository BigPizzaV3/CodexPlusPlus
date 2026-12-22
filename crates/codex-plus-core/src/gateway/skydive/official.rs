//! 官方应用由 ChatGPT 负责安装、更新、登录和首次授权。只向验过签的宿主
//! 发送固定深链，不直接执行内嵌程序，不传递中转地址、密钥或账号信息。
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Target {
    Launch,
    Settings,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub host: String,
    pub version: Option<String>,
    pub running: bool,
    pub setup_complete: bool,
}

#[cfg(not(target_os = "macos"))]
pub fn is_macos_26_or_newer() -> bool {
    false
}

#[cfg(not(target_os = "macos"))]
pub fn quit_running_skydive() -> bool {
    true
}

#[cfg(not(target_os = "macos"))]
pub fn inspect_or_open(_target: Option<Target>) -> Result<Status, &'static str> {
    Err("official_unsupported")
}

#[cfg(not(target_os = "macos"))]
pub fn is_running() -> bool {
    false
}

#[cfg(not(target_os = "macos"))]
pub fn verify_executable(_exe_path: &str) -> bool {
    false
}

#[cfg(target_os = "macos")]
pub use macos::{
    inspect_or_open, is_macos_26_or_newer, is_running, quit_running_skydive, verify_executable,
};

#[cfg(target_os = "macos")]
mod macos {
    use super::{Status, Target};
    use crate::{app_paths, settings::SettingsStore};
    use objc2_app_kit::NSRunningApplication;
    use objc2_foundation::{NSProcessInfo, NSString};
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant, UNIX_EPOCH};

    const BUNDLE_ID: &str = "com.openai.sky.dive";
    const EMBEDDED: &str = "Contents/Resources/Skydive.app";
    const HOST: &str = r#"(identifier "com.openai.codex" or identifier "com.openai.chat" or identifier "com.openai.chatgpt")"#;
    const NATIVE: &str = r#"identifier "com.openai.sky.dive""#;
    const VERIFY_CACHE_TTL: Duration = Duration::from_secs(60);

    pub fn is_macos_26_or_newer() -> bool {
        NSProcessInfo::processInfo()
            .operatingSystemVersion()
            .majorVersion
            >= 26
    }

    fn mtime_key(path: &Path) -> Option<(u64, u32)> {
        let modified = std::fs::metadata(path).ok()?.modified().ok()?;
        let dur = modified.duration_since(UNIX_EPOCH).ok()?;
        Some((dur.as_secs(), dur.subsec_nanos()))
    }

    fn verified(bundle: &Path, identity: &str) -> bool {
        let requirement = format!(
            r#"-R=anchor apple generic and {identity} and certificate leaf[subject.OU] = "2DC432GLL2" and certificate leaf[field.1.2.840.113635.100.6.1.13] exists"#
        );
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict", &requirement])
            .arg(bundle)
            .output()
            .is_ok_and(|out| out.status.success())
    }

    /// 按 `(bundle_path, identity, exe_mtime)` 缓存验签结果 60 秒，
    /// 避免高频轮询反复 fork `codesign`，同时文件被更新/替换时 mtime 变化立即失效。
    fn verified_cached(bundle: &Path, identity: &str) -> bool {
        type CacheKey = (PathBuf, &'static str, Option<(u64, u32)>);
        static CACHE: OnceLock<Mutex<HashMap<CacheKey, (bool, Instant)>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let probe_file = bundle.join("Contents/MacOS/Skydive");
        let mtime = mtime_key(&probe_file).or_else(|| mtime_key(bundle));
        let id_static: &'static str = if identity == NATIVE { NATIVE } else { HOST };
        let key = (bundle.to_path_buf(), id_static, mtime);
        if let Some((ok, exp)) = cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .copied()
            && Instant::now() < exp
        {
            return ok;
        }
        let ok = verified(bundle, identity);
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, (ok, Instant::now() + VERIFY_CACHE_TTL));
        ok
    }

    fn select_host(
        candidates: impl IntoIterator<Item = PathBuf>,
        verify: impl Fn(&Path, &str) -> bool,
    ) -> Result<PathBuf, &'static str> {
        let mut seen = HashSet::new();
        let mut error = "official_missing";
        for candidate in candidates {
            let Ok(host) = candidate.canonicalize() else { continue };
            if !seen.insert(host.clone()) {
                continue;
            }
            let native = host.join(EMBEDDED);
            if !native.join("Contents/MacOS/Skydive").is_file() {
                continue;
            }
            if native.canonicalize().as_deref().ok() == Some(native.as_path())
                && verify(&host, HOST)
                && verify(&native, NATIVE)
            {
                return Ok(host);
            }
            error = "official_unverified";
        }
        Err(error)
    }

    fn find_host() -> Result<PathBuf, &'static str> {
        let saved = SettingsStore::default().load().ok().map(|s| s.codex_app_path);
        let preferred = app_paths::resolve_codex_app_dir_with_saved(None, saved.as_deref());
        // 兼顾另装的 ChatGPT 和旧版 Codex 同时存在、保存路径仍指向旧版的情况。
        let standard = app_paths::macos_default_search_roots().into_iter().flat_map(|root| {
            [root.join("ChatGPT.app"), root.join("Codex.app")]
        });
        select_host(preferred.into_iter().chain(standard), verified)
    }

    fn launch_command(host: &Path, target: Target) -> Command {
        let url = match target {
            Target::Launch => "codex://skydive",
            Target::Settings => "codex://settings/native-companion",
        };
        let mut command = Command::new("/usr/bin/open");
        // 显式指定应用，避免把深链交给系统中另一个注册了 codex: 的程序。
        command.arg("-a").arg(host).arg(url);
        command
    }

    fn running_bundle() -> Option<PathBuf> {
        // ChatGPT 可能把嵌入包同步到当前工作区再运行。按 bundle id 查找并
        // 验证运行中的副本，不能用内嵌路径或进程名推测，也不计快捷键助手。
        objc2::rc::autoreleasepool(|_| {
            NSRunningApplication::runningApplicationsWithBundleIdentifier(
                &NSString::from_str(BUNDLE_ID),
            )
            .iter()
            .filter(|app| !app.isTerminated())
            .filter_map(|app| app.bundleURL()?.to_file_path())
            .find(|path| verified_cached(path, NATIVE))
        })
    }

    /// 优雅退出当前运行中且通过 OpenAI 签名的官方 `Skydive.app`，最多等待 4 秒确认完全退出。
    /// 不使用强制强杀（`forceTerminate`），避免损坏正在写入的 SQLite WAL/SHM。
    pub fn quit_running_skydive() -> bool {
        let terminated_any = objc2::rc::autoreleasepool(|_| {
            let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(
                &NSString::from_str(BUNDLE_ID),
            );
            let mut found = false;
            for app in apps.iter() {
                if app.isTerminated() {
                    continue;
                }
                let Some(path) = app.bundleURL().and_then(|u| u.to_file_path()) else {
                    continue;
                };
                if verified_cached(&path, NATIVE) {
                    found = true;
                    let _ = app.terminate();
                }
            }
            found
        });
        if !terminated_any {
            return true;
        }
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if running_bundle().is_none() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        running_bundle().is_none()
    }

    fn setup_complete() -> bool {
        // 与 ChatGPT 判断首次设置是否完成的方式一致。只读这一项，不读账号。
        Command::new("/usr/bin/defaults")
            .args(["read", BUNDLE_ID, "skydive.onboardingStep"])
            .output()
            .is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"complete")
    }

    pub fn is_running() -> bool {
        running_bundle().is_some()
    }

    /// 校验可执行文件路径所属 bundle 确为 OpenAI 签名的官方 `com.openai.sky.dive`，
    /// 按 `(path, mtime)` 缓存结果，防止本机未授权程序改名为 `Skydive` 绕过鉴权。
    pub fn verify_executable(exe_path: &str) -> bool {
        let path = Path::new(exe_path);
        // 路径形如 `.../Skydive.app/Contents/MacOS/Skydive` -> 回溯三级得到 `.app` bundle
        let bundle = path
            .parent()
            .filter(|p| p.file_name().is_some_and(|n| n == "MacOS"))
            .and_then(|p| p.parent())
            .filter(|p| p.file_name().is_some_and(|n| n == "Contents"))
            .and_then(|p| p.parent());
        bundle.is_some_and(|app| verified_cached(app, NATIVE))
    }

    pub fn inspect_or_open(target: Option<Target>) -> Result<Status, &'static str> {
        if !is_macos_26_or_newer() {
            return Err("official_unsupported");
        }
        let host = find_host()?;
        if let Some(target) = target {
            let sent = launch_command(&host, target)
                .output()
                .is_ok_and(|out| out.status.success());
            if !sent {
                return Err("official_open_failed");
            }
        }
        // LaunchServices 接受 URL 时，ChatGPT 可能仍在检查账号或复制应用。
        // 只有显式启动才等进程出现。超时仍报告实际状态，不把投递成功视为会话可用。
        let until = Instant::now() + Duration::from_secs(6);
        let mut running = running_bundle();
        while matches!(target, Some(Target::Launch)) && running.is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(250));
            running = running_bundle();
        }
        let embedded = host.join(EMBEDDED);
        Ok(Status {
            host: host.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            version: app_paths::codex_app_version(running.as_deref().unwrap_or(&embedded)),
            running: running.is_some(),
            setup_complete: setup_complete(),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;
        use std::os::unix::fs::symlink;

        fn bundle(root: &Path, name: &str) -> PathBuf {
            let host = root.join(name);
            let macos = host.join(EMBEDDED).join("Contents/MacOS");
            fs::create_dir_all(&macos).unwrap();
            fs::write(macos.join("Skydive"), b"test fixture").unwrap();
            host.canonicalize().unwrap()
        }

        #[test]
        fn only_a_host_and_companion_that_both_verify_can_be_selected() {
            let dir = tempfile::tempdir().unwrap();
            let old = dir.path().join("Codex.app");
            fs::create_dir(&old).unwrap();
            assert_eq!(select_host([old.clone()], |_, _| true), Err("official_missing"));
            let host = bundle(dir.path(), "ChatGPT.app");
            for accepted in [HOST, NATIVE] {
                assert_eq!(
                    select_host([host.clone()], |_, id| id == accepted),
                    Err("official_unverified")
                );
            }
            assert_eq!(select_host([host.clone()], verified), Err("official_unverified"));
            let other = bundle(dir.path(), "Other.app");
            let selected = select_host([old, other, host.clone()], |path, id| {
                (path == host && id == HOST) || (path == host.join(EMBEDDED) && id == NATIVE)
            });
            assert_eq!(selected, Ok(host));
        }

        #[test]
        fn rejects_a_companion_symlink_outside_the_host() {
            let dir = tempfile::tempdir().unwrap();
            let other = bundle(dir.path(), "Other.app");
            let host = dir.path().join("ChatGPT.app");
            fs::create_dir_all(host.join("Contents/Resources")).unwrap();
            symlink(other.join(EMBEDDED), host.join(EMBEDDED)).unwrap();
            assert_eq!(select_host([host], |_, _| true), Err("official_unverified"));
        }

        #[test]
        fn open_only_accepts_fixed_destinations_and_targets_the_verified_host() {
            let host = Path::new("/Test Folder/ChatGPT.app");
            for (target, url) in [
                ("launch", "codex://skydive"),
                ("settings", "codex://settings/native-companion"),
            ] {
                let target = serde_json::from_value(serde_json::json!(target)).unwrap();
                let cmd = launch_command(host, target);
                assert_eq!(cmd.get_program(), "/usr/bin/open");
                assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["-a", host.to_str().unwrap(), url]);
                assert_eq!(cmd.get_envs().count(), 0);
            }
            for input in ["codex://skydive", "--args", "launch?token=x", ""] {
                assert!(serde_json::from_value::<Target>(serde_json::json!(input)).is_err());
            }
        }
    }
}
