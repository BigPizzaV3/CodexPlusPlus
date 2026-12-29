//! Codex 的浏览器插件和普通 MCP 共用 CODEX_NODE_REPL_PATH。仅在浏览器子进程
//! 上设置代理，保留官方命令参数、授权管道和运行时，不向 config.toml 注册同名 MCP。
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

const ENV: &str = "CODEX_NODE_REPL_PATH";
const ENTRY: &str = "codex-plus-browser-repl.exe";
const DIR: &str = "browser-repl";

#[derive(Serialize, Deserialize)]
struct Proxy {
    endpoint: String,
    no_proxy: String,
}

fn select_proxy(
    configured: &str,
    inherited: Option<String>,
    system: impl FnOnce() -> Option<String>,
) -> anyhow::Result<Option<String>> {
    let endpoint = if configured.trim().is_empty() {
        inherited.or_else(system).unwrap_or_default()
    } else {
        configured.to_owned()
    };
    // 沿用启动代理的限制，拒绝将带凭据的环境变量写入本地文件。
    let valid = crate::proxy::codex_launch_proxy(&endpoint)?;
    Ok((!valid.is_empty()).then(|| valid.to_owned()))
}

pub(crate) fn launch_env(configured: &str) -> anyhow::Result<Option<(&'static str, String)>> {
    for key in [ENV, "CODEX_BROWSER_USE_NODE_PATH"] {
        if std::env::var_os(key).is_some_and(|s| !s.is_empty()) {
            anyhow::bail!("已指定自定义 {key}，保留原运行时");
        }
    }
    let inherited = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|v| !v.trim().is_empty());
    let Some(endpoint) = select_proxy(configured, inherited, crate::proxy::detect_system_proxy)?
    else {
        return Ok(None);
    };
    let dir = crate::paths::default_app_state_dir().join(DIR);
    let entry = dir.join(ENTRY);
    std::fs::create_dir_all(&dir)?;
    let config = Proxy {
        endpoint,
        no_proxy: crate::proxy::codex_launch_no_proxy(),
    };
    crate::settings::atomic_write_secret(&dir.join("proxy.json"), &serde_json::to_vec(&config)?)?;
    crate::codex_login_proxy::install_entry(&std::env::current_exe()?, &entry)?;
    Ok(Some((ENV, entry.to_string_lossy().into_owned())))
}

fn repl_command(node: &Path, args: &[OsString], dir: &Path) -> anyhow::Result<Command> {
    use std::os::windows::process::CommandExt;
    anyhow::ensure!(
        node.is_absolute() && node.ends_with("node.exe"),
        "无效的 Codex Node 路径"
    );
    let mut cmd = Command::new(node.with_file_name("node_repl.exe"));
    cmd.args(args)
        .env_remove(ENV)
        .creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
    // 指定 REPL 路径后桌面端不再补 --plugin-mcp-launch-cwd，保持与原生相同的家目录。
    if let Some(dirs) = crate::user_dirs::BaseDirs::new() {
        cmd.current_dir(dirs.home_dir());
    }
    if args.iter().any(|arg| arg == "--require-browser-access") {
        let proxy: Proxy = serde_json::from_slice(&std::fs::read(dir.join("proxy.json"))?)?;
        let endpoint = crate::proxy::codex_launch_proxy(&proxy.endpoint)?;
        cmd.env("HTTPS_PROXY", endpoint)
            .env("HTTP_PROXY", endpoint)
            .env("NODE_USE_ENV_PROXY", "1")
            .env("NO_PROXY", proxy.no_proxy);
    }
    Ok(cmd)
}

pub fn run_if_invoked() -> Option<i32> {
    let exe = std::env::current_exe().ok()?;
    if !exe.ends_with(Path::new(DIR).join(ENTRY)) {
        return None;
    }
    let dir = exe.parent()?;
    let result = (|| -> anyhow::Result<i32> {
        let node = std::env::var_os("NODE_REPL_NODE_PATH").context("缺少 Codex Node 路径")?;
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        let status = repl_command(Path::new(&node), &args, dir)?.status()?;
        Ok(status.code().unwrap_or(1))
    })();
    Some(result.unwrap_or_else(|err| {
        eprintln!("Codex++ 浏览器工具启动失败：{err:#}");
        1
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_proxy_priority_and_rejects_credentials() {
        let p = "http://127.0.0.1:7890";
        assert_eq!(
            select_proxy(p, Some("other".into()), || panic!())
                .unwrap()
                .as_deref(),
            Some(p)
        );
        assert_eq!(
            select_proxy("", Some(p.into()), || panic!())
                .unwrap()
                .as_deref(),
            Some(p)
        );
        assert_eq!(
            select_proxy("", None, || Some(p.into()))
                .unwrap()
                .as_deref(),
            Some(p)
        );
        assert!(select_proxy("", None, || None).unwrap().is_none());
        assert!(select_proxy("", Some("http://user:pass@localhost:80".into()), || None).is_err());
    }

    #[test]
    fn only_browser_gets_proxy_and_preserves_authorization() {
        let tmp = tempfile::tempdir().unwrap();
        let node = tmp.path().join("node.exe");
        let plain = repl_command(&node, &[], tmp.path()).unwrap();
        assert!(!plain.get_envs().any(|(_, value)| value.is_some()));
        let no_proxy = crate::proxy::codex_launch_no_proxy_from("intranet", None);
        let proxy = Proxy {
            endpoint: "http://127.0.0.1:7890".into(),
            no_proxy,
        };
        std::fs::write(
            tmp.path().join("proxy.json"),
            serde_json::to_vec(&proxy).unwrap(),
        )
        .unwrap();
        let args = [OsString::from("--require-browser-access")];
        let cmd = repl_command(&node, &args, tmp.path()).unwrap();
        assert_eq!(cmd.get_program(), node.with_file_name("node_repl.exe"));
        assert!(cmd.get_args().eq(args.iter().map(|a| a.as_os_str())));
        let vars: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?)))
            .collect();
        assert_eq!(vars["HTTP_PROXY"], proxy.endpoint);
        assert_eq!(vars["HTTPS_PROXY"], proxy.endpoint);
        assert_eq!(vars["NODE_USE_ENV_PROXY"], "1");
        assert_eq!(vars["NO_PROXY"], "intranet,localhost,127.0.0.1,::1");
    }
}
