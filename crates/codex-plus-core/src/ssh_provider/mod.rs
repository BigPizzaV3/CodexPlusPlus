//! 已登记的 SSH 远端可临时跟随本机供应商（#3770）。管理器退出即停止。
//! 只反向转发专用 Responses 入口，绝不把 helper、CDP 或管理器端口暴露给远端。
use crate::gateway::{apply, store::GatewayStore};
use crate::settings::{BackendSettings, SettingsStore};
use crate::tools::ToolId;
use serde::Serialize;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{Mutex, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

const REMOTE: &str = include_str!("remote.py");
const LINK_LOST: &str = "SSH 连接中断。远端会尝试自动还原，请检查远端配置。";
const CONFLICT: &str = "远端的受管配置已更改，未覆盖。请对照远端 config.toml.codex-plus-ssh.bak 检查并还原。";
const UNAVAILABLE: &str = "SSH 连接失败。请确认主机指纹已保存、可免交互登录、允许反向转发，并已安装 Python 3.11 或更高版本。";
const RESTORED: &str = "已断开 SSH 跟随并还原远端配置。";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Target {
    pub destination: String,
    pub port: Option<u16>,
}

#[derive(Serialize)]
pub struct Status {
    pub targets: Vec<Target>,
    pub active: Option<Target>,
    pub message: &'static str,
}

fn registered_targets(home: &Path) -> Vec<Target> {
    let path = home.join(".codex-global-state.json");
    let Some(state) = std::fs::read(path).ok().and_then(|data| {
        serde_json::from_slice::<serde_json::Value>(&data).ok()
    }) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for entry in state["codex-managed-remote-connections"].as_array().into_iter().flatten() {
        let Some(fields) = entry.as_object() else { continue };
        let (destination, port) = crate::ssh_remote_loopback::ssh_destination(fields);
        let Some(destination) = destination else { continue };
        if fields.get("sshPort").or_else(|| fields.get("port"))
            .is_some_and(|value| !value.is_null() && value.as_str() != Some("") && port.is_none())
        {
            continue;
        }
        if port == Some(0) || destination.len() > 255
            || destination.split('@').any(|part| part.is_empty() || part.starts_with('-'))
            || destination.matches('@').count() > 1
        {
            continue;
        }
        let target = Target { destination, port };
        if !result.contains(&target) {
            result.push(target);
        }
    }
    result
}

struct Session {
    target: Target,
    stop: oneshot::Sender<()>,
    task: JoinHandle<&'static str>,
}

struct Manager {
    active: Option<Session>,
    message: &'static str,
}

static MANAGER: Mutex<Manager> = Mutex::const_new(Manager { active: None, message: "" });

/// 每次用户操作都从 Codex 的登记记录重新匹配，前端不能提交命令、选项、脚本或转发地址。
pub async fn control(action: &str, destination: &str, port: Option<u16>) -> Result<Status, &'static str> {
    let mut manager = MANAGER.lock().await;
    let targets = registered_targets(&crate::relay_config::default_codex_home_dir());
    if manager.active.as_ref().is_some_and(|s| s.task.is_finished())
        && let Some(session) = manager.active.take()
    {
        manager.message = session.task.await.unwrap_or(LINK_LOST);
    }
    match action {
        "status" => {}
        "start" => {
            if manager.active.is_some() {
                return Err("已有 SSH 跟随连接，请先断开。");
            }
            let target = targets.iter().find(|entry| entry.destination == destination && entry.port == port)
                .ok_or("SSH 远端已变更，请刷新列表。")?;
            if route().is_none() {
                return Err("请先启用本机供应商配置切换并选择可用的供应商。");
            }
            let session = timeout(Duration::from_secs(22), start(target.clone())).await
                .map_err(|_| UNAVAILABLE)??;
            manager.active = Some(session);
            manager.message = "";
        }
        "stop" => {
            if let Some(session) = manager.active.take() {
                let _ = session.stop.send(());
                manager.message = session.task.await.unwrap_or(LINK_LOST);
            }
        }
        _ => return Err("未知操作"),
    }
    Ok(Status {
        targets,
        active: manager.active.as_ref().map(|s| s.target.clone()),
        message: manager.message,
    })
}

pub(crate) struct Route {
    pub opener: crate::launcher::ProxyOpener,
    pub model: Option<String>,
}

pub(crate) fn route() -> Option<Route> {
    let saved = SettingsStore::default().load().ok()?;
    if !saved.relay_profiles_enabled {
        return None;
    }
    if saved.active_relay_id == apply::CODEX_GATEWAY_RELAY_ID {
        let gateway = GatewayStore::default().load().ok()?.with_extension_providers()
            .into_agent_scope(&ToolId::Codex);
        let binding = gateway.active_binding(&ToolId::Codex)?;
        let model = apply::resolved_default_model(&gateway, binding);
        return (!model.is_empty()).then_some(Route {
            opener: crate::launcher::ProxyOpener::Gateway(ToolId::Codex),
            model: Some(model),
        });
    }
    direct_route(&saved)
}

fn direct_route(saved: &BackendSettings) -> Option<Route> {
    if !saved.relay_profiles_enabled || saved.active_relay_id == apply::CODEX_GATEWAY_RELAY_ID {
        return None;
    }
    let profile = saved.relay_profiles.iter().find(|p| p.id == saved.active_relay_id)?;
    let model = crate::relay_config::relay_profile_model(profile);
    Some(Route {
        opener: crate::launcher::ProxyOpener::Legacy,
        model: if !model.is_empty() {
            Some(model)
        } else if !profile.model_list.trim().is_empty() {
            Some(crate::relay_config::relay_profile_test_model(profile))
        } else {
            // 无显式模型的官方或自定义供应商沿用远端请求的模型。
            None
        },
    })
}

fn ssh_command(target: &Target, port: u16) -> Command {
    #[cfg(windows)]
    let program = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
        .join("System32").join("OpenSSH").join("ssh.exe");
    #[cfg(not(windows))]
    let program = "/usr/bin/ssh";
    let mut command = Command::new(program);
    command.env_clear();
    for name in [
        "PATH", "HOME", "USER", "LOGNAME", "USERPROFILE", "SystemRoot", "WINDIR",
        "TMP", "TEMP", "TMPDIR", "LOCALAPPDATA", "APPDATA", "SSH_AUTH_SOCK", "LANG",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.args(["-T", "-a", "-x"]);
    for option in [
        "BatchMode=yes", "StrictHostKeyChecking=yes", "UpdateHostKeys=no",
        "ControlMaster=no", "ControlPath=none", "PermitLocalCommand=no",
        "ExitOnForwardFailure=yes", "ConnectTimeout=10", "ConnectionAttempts=1",
        "ServerAliveInterval=10", "ServerAliveCountMax=2", "LogLevel=ERROR",
    ] {
        command.args(["-o", option]);
    }
    if let Some(port) = target.port {
        command.arg("-p").arg(port.to_string());
    }
    // 单独的 argv 参数且先过登记白名单。远端 shell 只解析仓库中固定的脚本。
    let remote = format!("python3 -I -B -u -c '{}'", REMOTE.replace('\'', "'\"'\"'"));
    command.arg("-R").arg(format!("127.0.0.1:{port}:127.0.0.1:{port}"))
        .arg("--").arg(&target.destination).arg(remote)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::windows_create_no_window());
    command
}

async fn reply(reader: &mut BufReader<ChildStdout>) -> String {
    let mut line = String::new();
    if reader.take(64).read_line(&mut line).await.is_err() || !line.ends_with('\n') {
        return String::new();
    }
    line.trim().to_string()
}

async fn start(target: Target) -> Result<Session, &'static str> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|_| UNAVAILABLE)?;
    let port = listener.local_addr().map_err(|_| UNAVAILABLE)?.port();
    let mut child = ssh_command(&target, port).spawn().map_err(|_| UNAVAILABLE)?;
    let mut output = BufReader::new(child.stdout.take().ok_or(UNAVAILABLE)?);
    let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let input = child.stdin.as_mut().ok_or(UNAVAILABLE)?;
    input.write_all(format!("{port} {token}\n").as_bytes()).await.map_err(|_| UNAVAILABLE)?;
    match reply(&mut output).await.as_str() {
        "ready" => {}
        "binding" => return Err("无法确认反向转发仅监听远端回环地址，未写入配置。"),
        "busy" => return Err("远端已有 SSH 跟随连接，请先断开。"),
        "invalid" => return Err("远端配置无效、不可安全改写或使用了 profile，未接入。"),
        "conflict" => return Err(CONFLICT),
        _ => return Err(UNAVAILABLE),
    }
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(serve(child, output, listener, token, stopped));
    Ok(Session { target, stop, task })
}

async fn serve(
    mut child: Child,
    mut output: BufReader<ChildStdout>,
    listener: TcpListener,
    token: String,
    mut stopped: oneshot::Receiver<()>,
) -> &'static str {
    let mut clients = JoinSet::new();
    let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut input = child.stdin.take().expect("SSH stdin 已打开");
    loop {
        tokio::select! {
            biased;
            _ = &mut stopped => break,
            _ = child.wait() => return LINK_LOST,
            _ = heartbeat.tick() => {
                if !matches!(timeout(Duration::from_secs(2), input.write_all(b"ping\n")).await, Ok(Ok(()))) {
                    break;
                }
            }
            _ = clients.join_next(), if !clients.is_empty() => {}
            accepted = listener.accept() => {
                let Ok((socket, addr)) = accepted else { break };
                if !addr.ip().is_loopback() || clients.len() >= 8 {
                    continue;
                }
                clients.spawn(Box::pin(crate::launcher::ssh_relay::handle(socket, token.clone())));
            }
        }
    }
    drop(listener);
    drop(clients);
    drop(input);
    let answer = timeout(Duration::from_secs(8), reply(&mut output)).await.unwrap_or_default();
    let _ = timeout(Duration::from_secs(1), child.wait()).await;
    match answer.as_str() {
        "restored" => RESTORED,
        "conflict" => CONFLICT,
        _ => LINK_LOST,
    }
}

#[cfg(test)]
mod tests;
