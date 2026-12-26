//! 多开实例只共享拓展目录。通过文件锁识别仍在运行的宿主，只传变更通知和回执；
//! 每个宿主自行读取开关、撤销后台、写入自己的 Codex home，绝不采用来信提供的路径。
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;
use fs2::FileExt;
use serde_json::{Value, json};

use crate::settings::atomic_write_secret;
use crate::user_scripts::{UserScriptManager, package::lock_file};

fn directory(manager: &UserScriptManager) -> PathBuf {
    manager
        .tool_exec_dir()
        .with_file_name(".codex-sync")
        .join("hosts")
}

pub(super) fn register(manager: &UserScriptManager) -> anyhow::Result<()> {
    static REGISTERED: std::sync::Mutex<std::collections::BTreeSet<PathBuf>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut registered = REGISTERED.lock().unwrap_or_else(|e| e.into_inner());
    let dir = directory(manager);
    if registered.contains(&dir) {
        return Ok(());
    }
    let _guard = lock_file(&dir.join("notify.lock"))?;
    let host = dir.join(std::process::id().to_string());
    let lease = lock_file(&host.with_extension("active"))?;
    let request = host.with_extension("request");
    let processing = host.with_extension("processing");
    let receipt = host.with_extension("receipt");
    let _ = fs::remove_file(&request);
    let _ = fs::remove_file(&processing);
    let _ = fs::remove_file(&receipt);
    let manager = manager.clone();
    let home = crate::codex_home::default_codex_home_dir();
    std::thread::Builder::new()
        .name("extension-sync".into())
        .spawn(move || {
            let _lease = lease;
            loop {
                // 空闲时只检查本进程的通知文件，不扫描包、不读取配置。
                std::thread::sleep(Duration::from_millis(150));
                // 先认领再读取，上一轮超时后迟到的接收方不能删掉下一轮的通知。
                if !request.is_file() || fs::rename(&request, &processing).is_err() {
                    continue;
                }
                let token = fs::read_to_string(&processing);
                let _ = fs::remove_file(&processing);
                let Ok(token) = token else { continue };
                if uuid::Uuid::parse_str(&token).is_err() {
                    continue;
                }
                let report = super::sync_local(&manager, &home);
                let reply = json!({"token": token, "error": report["error"]});
                if let Err(error) = atomic_write_secret(&receipt, reply.to_string().as_bytes()) {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "extension_hooks.receipt_failed",
                        json!({"error": format!("{error:#}")}),
                    );
                }
                crate::user_scripts::notify_user_scripts_changed(false);
            }
        })?;
    registered.insert(dir);
    Ok(())
}

fn active(host: &Path) -> anyhow::Result<bool> {
    let lease = fs::OpenOptions::new().read(true).write(true).open(host)?;
    match FileExt::try_lock_exclusive(&lease) {
        Ok(()) => Ok(false),
        Err(error) if error.kind() == fs2::lock_contended_error().kind() => Ok(true),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn notify(manager: &UserScriptManager) -> anyhow::Result<()> {
    let dir = directory(manager);
    // 通知发送者串行；接收线程只调用 sync_local，不会回发通知或递归等待。
    let _guard = lock_file(&dir.join("notify.lock"))?;
    let token = uuid::Uuid::new_v4().to_string();
    let mut waiting = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let host = entry?.path();
        if host.extension().is_none_or(|ext| ext != "active") {
            continue;
        }
        let Some(pid) = host
            .file_stem()
            .and_then(|name| name.to_str()?.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        if !active(&host)? {
            for ext in ["request", "processing", "receipt", "active"] {
                let _ = fs::remove_file(host.with_extension(ext));
            }
            continue;
        }
        atomic_write_secret(&host.with_extension("request"), token.as_bytes())?;
        waiting.push(host);
    }
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut errors = Vec::new();
    while !waiting.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        waiting.retain(|host| {
            let receipt = host.with_extension("receipt");
            let Some(reply) = fs::read(&receipt)
                .ok()
                .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
            else {
                return true;
            };
            if reply["token"] != token {
                return true;
            }
            let _ = fs::remove_file(receipt);
            if let Some(error) = reply["error"].as_str() {
                errors.push(error.to_owned());
            }
            false
        });
    }
    if !waiting.is_empty() {
        errors.push(format!(
            "{} 个实例尚未确认，稍后请热重载重试",
            waiting.len()
        ));
    }
    errors
        .is_empty()
        .then_some(())
        .with_context(|| errors.join("；"))
}
