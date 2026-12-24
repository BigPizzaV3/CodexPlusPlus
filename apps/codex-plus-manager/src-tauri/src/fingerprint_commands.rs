//! 共享供应商模型数字指纹探测命令：查看/更新参考库缓存、运行/取消模型数字指纹测试。
//!
//! 凭据读取、协议转换与出站请求全部复用 `codex_plus_core::gateway::fingerprint`，
//! API Key 与账号凭据原文绝不透传给前端；模型回复仅在本地离线打分。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use codex_plus_core::gateway::fingerprint::{
    self, FingerprintBankStatus, FingerprintOptions, FingerprintReport,
};
use codex_plus_core::gateway::store::GatewayStore;
use codex_plus_core::settings::SettingsStore;

use crate::commands::{CommandResult, failed, ok};

/// 进行中的指纹探测任务：(序号, 中止函数)。同一时间只留一个，开始新测试时自动中止上一个。
static FINGERPRINT_TASK: Mutex<Option<(u64, Box<dyn FnOnce() + Send>)>> = Mutex::new(None);
static FINGERPRINT_SEQ: AtomicU64 = AtomicU64::new(0);
/// 测试被用户取消时的提示；前端按 status `cancelled` 识别。
const FINGERPRINT_CANCELLED: &str = "指纹测试已取消。";

fn fingerprint_slot() -> std::sync::MutexGuard<'static, Option<(u64, Box<dyn FnOnce() + Send>)>> {
    FINGERPRINT_TASK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 读取本地模型指纹参考库缓存状态（是否已下载、构建时间、收录模型数）。
#[tauri::command]
pub fn get_fingerprint_bank_status() -> CommandResult<FingerprintBankStatus> {
    ok("已读取指纹参考库状态。", fingerprint::bank_status())
}

/// 显式从上游公开源下载或更新模型指纹参考库（不发送任何用户凭据或模型信息）。
#[tauri::command]
pub async fn refresh_fingerprint_bank() -> CommandResult<Option<FingerprintBankStatus>> {
    match fingerprint::refresh_bank().await {
        Ok(status) => ok("指纹参考库已更新。", Some(status)),
        Err(error) => failed(&format!("更新指纹参考库失败：{error:#}"), None),
    }
}

/// 运行指定共享供应商与模型的数字指纹测试（1..=3 轮，默认 3 轮）。
///
/// 仅在用户显式点击时调用；不占限速名额、不写冷却/熔断/测速/请求日志与用量统计。
/// 可随时通过 [`cancel_gateway_model_fingerprint`] 取消。
#[tauri::command]
pub async fn run_gateway_model_fingerprint(
    id: String,
    model: Option<String>,
    key_id: Option<String>,
    account_id: Option<String>,
    rounds: Option<usize>,
    reasoning_effort: Option<String>,
    auto_download: Option<bool>,
) -> CommandResult<Option<FingerprintReport>> {
    let handle = tauri::async_runtime::spawn(async move {
        let settings = SettingsStore::default().load().unwrap_or_default();
        let gateway = GatewayStore::default().load()?;
        fingerprint::fingerprint_provider(
            &settings,
            &gateway,
            &id,
            model.as_deref().unwrap_or_default(),
            FingerprintOptions {
                key_id: key_id.as_deref(),
                account_id: account_id.as_deref(),
                rounds,
                reasoning_effort: reasoning_effort.as_deref(),
                auto_download: auto_download.unwrap_or(true),
            },
        )
        .await
    });

    let seq = FINGERPRINT_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let abort = handle.inner().abort_handle();
    if let Some((_, previous)) = fingerprint_slot().replace((seq, Box::new(move || abort.abort())))
    {
        previous();
    }
    let joined = handle.await;
    {
        let mut slot = fingerprint_slot();
        if slot.as_ref().is_some_and(|(current, _)| *current == seq) {
            *slot = None;
        }
    }

    match joined {
        Ok(Ok(report)) => ok(
            if report.ok {
                "指纹测试完成。"
            } else {
                "指纹测试未完成。"
            },
            Some(report),
        ),
        Ok(Err(error)) => failed(&format!("指纹测试失败：{error:#}"), None),
        Err(tauri::Error::JoinError(error)) if error.is_cancelled() => CommandResult {
            status: "cancelled".to_string(),
            message: FINGERPRINT_CANCELLED.to_string(),
            payload: None,
        },
        Err(error) => failed(&format!("指纹测试失败：测试任务异常退出：{error}"), None),
    }
}

/// 取消进行中的指纹测试（关掉弹窗或点「取消」时调用）。
#[tauri::command]
pub fn cancel_gateway_model_fingerprint() -> CommandResult<()> {
    let cancelled = fingerprint_slot().take().map(|(_, abort)| abort()).is_some();
    ok(
        if cancelled {
            FINGERPRINT_CANCELLED
        } else {
            "没有进行中的指纹测试。"
        },
        (),
    )
}
