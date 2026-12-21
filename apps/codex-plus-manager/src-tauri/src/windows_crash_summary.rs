//! 仅在用户明确要求时读取 Windows 应用程序错误。进程快速终止时自身来不及写日志，
//! 在下一次生成报告时从事件 1000 取出可用于对照时间、版本和故障位置的字段。

use serde_json::{Value, json};

// 只输出固定列，不转发事件正文、命令行、包路径、用户名、进程转储或 PowerShell 报错。
// 按字段名读取，不依赖 Windows 显示语言。ChatGPT.exe 还可能是另装的应用，需核对包名。
#[cfg(windows)]
const QUERY: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
try {
  $query = "*[System[Provider[@Name='Application Error'] and EventID=1000 and TimeCreated[timediff(@SystemTime) <= 604800000]]]"
  Get-WinEvent -LogName Application -FilterXPath $query -MaxEvents 256 | ForEach-Object {
    $data = @{}
    foreach ($field in ([xml]$_.ToXml()).Event.EventData.Data) { $data[$field.GetAttribute('Name')] = $field.InnerText }
    $app = $data['AppName']
    if ($app -in @('Codex.exe','codex-plus-plus.exe','CodexPlusPlus.exe','codex-plus-launcher.exe') -or
        ($app -eq 'ChatGPT.exe' -and $data['PackageFullName'] -like 'OpenAI.Codex_*')) {
      $time = ([DateTimeOffset]$_.TimeCreated).ToUnixTimeMilliseconds()
      $module = [System.IO.Path]::GetFileName($data['ModuleName'])
      @($time,$app,$data['AppVersion'],$module,$data['ExceptionCode'],$data['FaultingOffset'],$data['ProcessId'],$data['ModuleTimeStamp']) -join "`t"
    }
  } | Select-Object -First 8
} catch {
  if ($_.FullyQualifiedErrorId -notlike 'NoMatchingEventsFound,*') { exit 1 }
}
"#;

fn hex(value: &str, width: usize) -> Option<String> {
    let digits = value.trim_start_matches("0x").trim_start_matches("0X");
    if digits.is_empty() || digits.len() > width || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("0x{:0>width$}", digits.to_ascii_uppercase()))
}

// 仅在用户主动请求崩溃报告时读取末尾。绝不把原始诊断行、地址、用户名或请求体写进报告。
#[cfg(windows)]
fn recent_diagnostics() -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(codex_plus_core::diagnostic_log::diagnostic_log_path())?;
    let limit = 2 * 1024 * 1024;
    let start = file.metadata()?.len().saturating_sub(limit);
    file.seek(SeekFrom::Start(start.saturating_sub(1)))?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    // 只统计完整记录。截断的首行可能从 detail 内嵌的 JSON 开始。
    if start > 0 {
        let first = bytes.iter().position(|byte| *byte == b'\n').map_or(bytes.len(), |n| n + 1);
        bytes.drain(..first);
    }
    Ok(bytes)
}

fn preceding_activity(bytes: &[u8], pid: u32, time: u64) -> Option<Value> {
    let (mut requests, mut largest, mut dispatched, mut failures) = (0, 0, 0, 0);
    let (mut samples, mut declined) = (0, 0);
    let mut min_available = u64::MAX;
    let mut max_private = None;
    // 仅关联同一管理器进程在故障前 30 秒的有限计数，不将时间相近解释为因果关系。
    for raw in bytes.split(|byte| *byte == b'\n').filter(|line| !line.is_empty() && line.len() <= 65536) {
        let Ok(value) = serde_json::from_slice::<Value>(raw) else { continue };
        if value["pid"].as_u64() != Some(u64::from(pid)) { continue; }
        let Some(stamp) = value["timestamp_ms"].as_u64() else { continue };
        if stamp > time || time - stamp > 30_000 { continue; }
        match value["event"].as_str() {
            Some("helper.request") if value["detail"]["method"] == "POST" => {
                requests += 1;
                largest = largest.max(value["detail"]["body_bytes"].as_u64().unwrap_or_default());
            }
            Some("protocol_proxy.memory") => {
                let detail = &value["detail"];
                let Some(available) = detail["availableCommitBytes"].as_u64() else { continue };
                min_available = min_available.min(available);
                max_private = max_private.max(detail["processPrivateBytes"].as_u64());
                samples += 1;
                if detail["declined"].as_bool() == Some(true) {
                    declined += 1;
                }
            }
            Some("protocol_proxy.upstream_request") => dispatched += 1,
            Some("protocol_proxy.upstream_request_failed" | "protocol_proxy.upstream_stream_failed") => failures += 1,
            _ => {}
        }
    }
    if requests + dispatched + failures + samples == 0 {
        return None;
    }
    let mut activity = json!({
        "windowSecs":30, "postRequests": requests, "maxPostBytes": largest,
        "upstreamStarts": dispatched, "upstreamFailures": failures,
    });
    if samples > 0 {
        activity["memory"] = json!({
            "samples": samples, "declined": declined,
            "minAvailableCommitBytes": min_available, "maxProcessPrivateBytes": max_private,
        });
    }
    Some(activity)
}

fn summarize(text: &str, diagnostics: &[u8]) -> Value {
    let mut events = Vec::new();
    for line in text.lines().take(8) {
        let fields: Vec<_> = line.split('\t').collect();
        if !(6..=8).contains(&fields.len()) { continue; }
        let [time, app, version, module, exception, offset] = &fields[..6] else { continue };
        let app = app.to_ascii_lowercase();
        if !matches!(app.as_str(), "codex.exe" | "codex-plus-plus.exe" | "codexplusplus.exe" | "codex-plus-launcher.exe" | "chatgpt.exe") {
            continue;
        }
        let (Ok(time), Some(code)) = (time.parse::<u64>(), hex(exception, 8)) else {
            continue;
        };
        let version = (!version.is_empty() && version.len() <= 32
            && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')).then_some(version);
        let module = (module.len() <= 96 && module.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b))
            && matches!(module.to_ascii_lowercase().rsplit('.').next(), Some("exe" | "dll")))
            .then_some(module);
        let offset = hex(offset, 16);
        let timestamp = fields.get(7).and_then(|value| hex(value, 8));
        let mut event = json!({
            "timeMs": time, "app": app, "version": version, "module": module,
            "exceptionCode": code, "offset": offset,
        });
        // 有些 codex.exe 在事件中版本为 0.0.0.0。保留经过格式校验的 PE 标记，
        // 以便以后与相应构建比对，不记录模块路径或机器上的进程 ID。
        if let (Some(_), Some(stamp)) = (module, timestamp.as_deref()) {
            event["moduleTimestamp"] = json!(stamp);
        }
        // 仅标明对照过官方 x64 包的终止位置。别的版本、重编译、其他进程或
        // 同异常码的其他偏移不能套用；这个位置也不说明是哪一笔分配失败。
        if app == "codex-plus-plus.exe"
            && module.is_some_and(|m| m.eq_ignore_ascii_case(&app))
            && code == "0xC0000409"
            && matches!((version.copied(), timestamp.as_deref(), offset.as_deref()),
                (Some("2.9.5.0"), Some("0x6B12C8C7"), Some("0x000000000435A3F1"))
                | (Some("2.9.7.0"), Some("0x6B1477F2"), Some("0x0000000004498461")))
        {
            event["knownLocation"] = json!("rust_allocation_failure_x64");
        }
        if matches!(app.as_str(), "codex-plus-plus.exe" | "codexplusplus.exe")
            && let Some(raw) = fields.get(6)
            && let Some(pid) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X"))
                .map_or_else(|| raw.parse::<u32>().ok(), |hex| u32::from_str_radix(hex, 16).ok())
            && pid != 0
            && let Some(activity) = preceding_activity(diagnostics, pid, time)
        {
            event["precedingActivity"] = activity;
        }
        events.push(event);
    }
    if events.is_empty() && !text.trim().is_empty() {
        return json!({"status": "unavailable"});
    }
    json!({"status": "ok", "events": events})
}

#[cfg(windows)]
pub(crate) async fn collect() -> Value {
    use std::{path::PathBuf, process::Stdio, time::Duration};
    let unavailable = || json!({"status": "unavailable"});
    let Some(root) = std::env::var_os("SystemRoot").map(PathBuf::from).filter(|p| p.is_absolute()) else {
        return unavailable();
    };
    let mut command = tokio::process::Command::new(root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
    command
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", QUERY])
        .stdin(Stdio::null())
        .creation_flags(codex_plus_core::windows_create_no_window())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(6), command.output()).await {
        Ok(Ok(output)) if output.status.success() && output.stdout.len() <= 8192 => {
            tokio::task::spawn_blocking(move || {
                std::str::from_utf8(&output.stdout)
                    .map(|text| summarize(text, &recent_diagnostics().unwrap_or_default()))
                    .unwrap_or_else(|_| json!({"status":"unavailable"}))
            }).await.unwrap_or_else(|_| unavailable())
        }
        _ => unavailable(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_two_processes_and_fault_location_without_inferring_a_cause() {
        let data = summarize(concat!(
            "1797000000456\tCodex.exe\t26.1.2.3\tKERNELBASE.dll\tc0000409\t00000abc\r\n",
            "1797000000123\tcodex-plus-plus.exe\t2.9.12.0\tcodex-plus-plus.exe\t0xC0000409\t103d\r\n",
        ), &[]);
        assert_eq!(data["events"].as_array().unwrap().len(), 2);
        assert_eq!(data["events"][0]["exceptionCode"], "0xC0000409");
        assert_eq!(data["events"][1]["offset"], "0x000000000000103D");
        assert_eq!(data["events"][1]["timeMs"], 1797000000123u64);
    }

    #[test]
    fn crash_activity_only_counts_matching_manager_without_leaking_payloads() {
        assert_eq!(preceding_activity(b"not json", 42, 40_000), None);
        let cut = br#"{"pid":42,"timestamp_ms":40000,"event":"protocol_proxy.upstream_stream_failed"}"#;
        assert_eq!(preceding_activity(cut, 42, 40_000).unwrap()["upstreamFailures"], 1);

        let records = br#"{"pid":42,"timestamp_ms":11000,"event":"helper.request","detail":{"method":"POST","body_bytes":999,"path":"private"}}
{"pid":42,"timestamp_ms":10500,"event":"protocol_proxy.upstream_request","detail":{"relayName":"private"}}
{"pid":43,"timestamp_ms":10500,"event":"protocol_proxy.upstream_request_failed"}
{"pid":42,"timestamp_ms":9999,"event":"protocol_proxy.upstream_request_failed"}
{"pid":42,"timestamp_ms":40001,"event":"protocol_proxy.upstream_request_failed"}"#;
        let data = summarize("40000\tcodex-plus-plus.exe\t2.9.0\tapp.dll\tc0000409\t12\t0x2A", records);
        assert_eq!(data["events"][0]["precedingActivity"], json!({
            "windowSecs":30, "postRequests":1, "maxPostBytes":999, "upstreamStarts":1, "upstreamFailures":0,
        }));
        assert!(!data.to_string().contains("private"));
        assert!(!data.to_string().contains("pid"));
        let other = summarize("40000\tcodex.exe\t2.9.0\tapp.dll\tc0000409\t12\t42", records);
        assert!(other["events"][0].get("precedingActivity").is_none());
    }

    #[test]
    fn a_versionless_client_can_be_matched_by_a_validated_module_stamp() {
        let data = summarize(concat!(
            "42\tcodex.exe\t0.0.0.0\tcodex.exe\tc0000409\t115d70e1\t82\t0x0abc4567\n",
            "43\tcodex.exe\t0.0.0.0\tcodex.exe\tc0000409\t115d70e1\t83\tprivate\n",
            "44\tcodex.exe\t0.0.0.0\tC:\\private\\module.dll\tc0000409\t12\t84\t0x0abc4567\n",
        ), &[]);
        let events = data["events"].as_array().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["moduleTimestamp"], "0x0ABC4567");
        assert!(!data.to_string().contains("private"));
        assert!(events.iter().all(|event| event.get("knownLocation").is_none()));
        assert!(events[1..].iter().all(|event| event.get("moduleTimestamp").is_none()));
    }

    #[test]
    fn labels_only_verified_release_images_and_offsets() {
        let first = "42\tcodex-plus-plus.exe\t2.9.5.0\tcodex-plus-plus.exe\tc0000409\t435a3f1\t1\t6b12c8c7";
        let second = "43\tcodex-plus-plus.exe\t2.9.7.0\tCodex-Plus-Plus.exe\t0xC0000409\t0x4498461\t1\t6b1477f2";
        for raw in [first, second] {
            let result = summarize(raw, &[]);
            assert_eq!(result["events"][0]["knownLocation"], "rust_allocation_failure_x64");
        }
        for raw in [
            second.replace("2.9.7.0", "2.9.8.0"),
            second.replace("codex-plus-plus.exe", "codex.exe"),
            second.replace("Codex-Plus-Plus.exe", "other.dll"),
            second.replace("6b1477f2", "6b1477f3"),
            second.replace("\t6b1477f2", ""),
            second.replace("4498461", "4498462"),
            second.replace("C0000409", "C0000005"),
        ] {
            let result = summarize(&raw, &[]);
            assert_eq!(result["events"].as_array().unwrap().len(), 1);
            assert!(result["events"][0].get("knownLocation").is_none());
        }
    }

    #[test]
    fn reports_only_same_process_memory_aggregates_in_the_preceding_window() {
        let lines = br#"{"pid":42,"timestamp_ms":10000,"event":"protocol_proxy.memory","detail":{"availableCommitBytes":814,"processPrivateBytes":2000,"declined":false,"model":"private"}}
{"pid":42,"timestamp_ms":39999,"event":"protocol_proxy.memory","detail":{"availableCommitBytes":12,"processPrivateBytes":1800,"declined":true}}
{"pid":42,"timestamp_ms":9999,"event":"protocol_proxy.memory","detail":{"availableCommitBytes":0,"processPrivateBytes":9999}}
{"pid":43,"timestamp_ms":39999,"event":"protocol_proxy.memory","detail":{"availableCommitBytes":1,"processPrivateBytes":9999}}
{"pid":42,"timestamp_ms":40000,"event":"protocol_proxy.memory","detail":{"availableCommitBytes":"private","declined":true}}"#;
        let activity = preceding_activity(lines, 42, 40_000).unwrap();
        assert_eq!(activity["memory"], json!({
            "samples": 2, "declined": 1, "minAvailableCommitBytes": 12, "maxProcessPrivateBytes": 2000,
        }));
        assert!(!activity.to_string().contains("private"));
    }

    #[test]
    fn drops_unrelated_processes_paths_and_malformed_fields() {
        let data = summarize(concat!(
            "100\tprivate.exe\t2.0\tprivate.dll\tC0000005\t11\n",
            "101\tCodex.exe\tprivate\tC:\\private\\module.dll\tC0000005\tprivate\n",
            "102\tCodex.exe\t1\tprivate.dll\tinvalid\t12\n",
        ), &[]);
        assert_eq!(data["events"].as_array().unwrap().len(), 1);
        assert!(!data.to_string().contains("private"));
        assert_eq!(summarize("", &[])["events"], json!([]));
        assert_eq!(summarize("unrecognized output", &[])["status"], "unavailable");
    }
}
