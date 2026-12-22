//! 仅在用户明确要求时读取 Windows 应用程序错误。进程快速终止时自身来不及写日志，
//! 在下一次生成报告时从事件 1000 取出可用于对照时间、版本和故障位置的字段。

use serde_json::{Value, json};

// 只输出固定列，不转发事件正文、命令行、包路径、用户名、进程转储或 PowerShell 报错。
// 优先按字段名读取（Windows 11），无 Name 属性时回退到 Windows 10 事件 1000 固定位置索引，不依赖显示语言。
// 管理器与客户端分桶限量，避免单侧崩溃循环挤掉另一侧记录。ChatGPT.exe 还可能是另装的应用，需核对包名。
const MAX_EVENTS_PER_BUCKET: usize = 8;

#[cfg(any(windows, test))]
const QUERY_TIMEOUT_SECS: u64 = 12;

#[cfg(windows)]
const MAX_QUERY_STDOUT_BYTES: usize = 16 * 1024;

#[cfg(any(windows, test))]
const QUERY: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
try {
  $query = "*[System[Provider[@Name='Application Error'] and EventID=1000 and TimeCreated[timediff(@SystemTime) <= 604800000]]]"
  $positional = @(
    'AppName','AppVersion','AppTimeStamp','ModuleName','ModuleVersion',
    'ModuleTimeStamp','ExceptionCode','FaultingOffset','ProcessId',
    'ProcessCreationTime','AppPath','ModulePath','IntegratorReportId',
    'PackageFullName','PackageRelativeAppId'
  )
  $managerCount = 0
  $clientCount = 0
  foreach ($ev in @(Get-WinEvent -LogName Application -FilterXPath $query -MaxEvents 256)) {
    $data = @{}
    $nodes = ([xml]$ev.ToXml()).SelectNodes('//*[local-name()="EventData"]/*[local-name()="Data"]')
    $idx = 0
    foreach ($field in $nodes) {
      $val = $field.InnerText
      $name = $field.GetAttribute('Name')
      if (-not [string]::IsNullOrEmpty($name)) {
        $data[$name] = $val
      } elseif ($idx -lt $positional.Length) {
        $data[$positional[$idx]] = $val
      }
      $idx++
    }
    if ($ev.Properties) {
      for ($i = 0; $i -lt $positional.Length -and $i -lt $ev.Properties.Count; $i++) {
        $key = $positional[$i]
        if ([string]::IsNullOrEmpty($data[$key]) -and $null -ne $ev.Properties[$i].Value) {
          $data[$key] = [string]$ev.Properties[$i].Value
        }
      }
    }
    if ([string]::IsNullOrEmpty($data['FaultingOffset']) -and -not [string]::IsNullOrEmpty($data['FaultOffset'])) {
      $data['FaultingOffset'] = $data['FaultOffset']
    }
    $app = [string]$data['AppName']
    $isManager = $app -in @('codex-plus-plus.exe','CodexPlusPlus.exe','codex-plus-launcher.exe')
    $isClient = ($app -eq 'Codex.exe') -or ($app -eq 'ChatGPT.exe' -and [string]$data['PackageFullName'] -like 'OpenAI.Codex_*')
    if (-not $isManager -and -not $isClient) { continue }
    if ($isManager) {
      if ($managerCount -ge 8) { continue }
      $managerCount++
    } else {
      if ($clientCount -ge 8) { continue }
      $clientCount++
    }
    $time = ([DateTimeOffset]$ev.TimeCreated).ToUnixTimeMilliseconds()
    $rawModule = [string]$data['ModuleName']
    if ([string]::IsNullOrEmpty($rawModule)) { $rawModule = [string]$data['ModulePath'] }
    $module = if ([string]::IsNullOrEmpty($rawModule)) { '' } else { ($rawModule -split '[\\/]')[-1] }
    $rawPid = ([string]$data['ProcessId']).Trim()
    $pidHex = if ($rawPid -match '^(?:0[xX])?([0-9a-fA-F]+)$') { '0x' + $Matches[1] } else { '' }
    @($time,$app,$data['AppVersion'],$module,$data['ExceptionCode'],$data['FaultingOffset'],$pidHex,$data['ModuleTimeStamp']) -join "`t"
    if ($managerCount -ge 8 -and $clientCount -ge 8) { break }
  }
} catch {
  if ($_.FullyQualifiedErrorId -notlike 'NoMatchingEventsFound,*') { exit 1 }
}
"#;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CrashBucket {
    Manager,
    Client,
}

fn classify_app(app: &str) -> Option<CrashBucket> {
    match app {
        "codex-plus-plus.exe" | "codexplusplus.exe" | "codex-plus-launcher.exe" => {
            Some(CrashBucket::Manager)
        }
        "codex.exe" | "chatgpt.exe" => Some(CrashBucket::Client),
        _ => None,
    }
}

fn hex(value: &str, width: usize) -> Option<String> {
    let digits = value.trim_start_matches("0x").trim_start_matches("0X");
    if digits.is_empty() || digits.len() > width || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("0x{:0>width$}", digits.to_ascii_uppercase()))
}

fn parse_iso8601_utc_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim().strip_suffix('Z')?;
    let (date, time) = trimmed.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some()
        || !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
    {
        return None;
    }
    let (hms, frac) = match time.split_once('.') {
        Some((hms, frac)) => (hms, Some(frac)),
        None => (time, None),
    };
    let mut time_parts = hms.split(':');
    let hour: u64 = time_parts.next()?.parse().ok()?;
    let minute: u64 = time_parts.next()?.parse().ok()?;
    let second: u64 = time_parts.next()?.parse().ok()?;
    if time_parts.next().is_some() || hour >= 24 || minute >= 60 || second >= 60 {
        return None;
    }
    let millis: u64 = match frac {
        None => 0,
        Some(f) if !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => {
            let mut digits = [b'0'; 3];
            for (dst, src) in digits.iter_mut().zip(f.bytes()) {
                *dst = src;
            }
            std::str::from_utf8(&digits).ok()?.parse().ok()?
        }
        Some(_) => return None,
    };
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = u64::try_from(days).ok()?.checked_mul(86_400)? + hour * 3600 + minute * 60 + second;
    secs.checked_mul(1000)?.checked_add(millis)
}

fn extract_xml_attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    for quote in ['"', '\''] {
        let needle = format!("{attr}={quote}");
        let mut search_from = 0;
        while let Some(offset) = tag[search_from..].find(&needle) {
            let start = search_from + offset;
            let boundary_ok = start == 0
                || tag.as_bytes()[start - 1].is_ascii_whitespace();
            let value_start = start + needle.len();
            if boundary_ok {
                let rest = &tag[value_start..];
                if let Some(end) = rest.find(quote) {
                    return Some(&rest[..end]);
                }
                break;
            }
            search_from = value_start;
        }
    }
    None
}

fn unescape_xml(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    raw.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// 将 Windows 事件 1000 XML 中的十六进制 ProcessId（兼容 Win10 裸十六进制与 Win11 `0x` 前缀）
/// 统一规范成 `0x...`，避免后续按十进制误解析（如 Win10 `2408` 实际为 `0x2408 = 9224`）。
fn normalize_hex_pid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let digits = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if digits.is_empty() {
        return None;
    }
    let pid = u32::from_str_radix(digits, 16).ok()?;
    Some(format!("0x{pid:x}"))
}

struct CrashRow {
    time_ms: u64,
    app: String,
    version: String,
    module: String,
    exception: String,
    offset: String,
    pid: Option<String>,
    module_timestamp: Option<String>,
}

/// 解析 Windows 事件 1000 原始 XML（兼容 Windows 11 具名 `<Data Name="...">` 与 Windows 10 匿名位置 `<Data>`）。
fn parse_event_1000_xml(xml: &str) -> Option<CrashRow> {
    let time_tag_start = xml.find("<TimeCreated")?;
    let time_tag_end = xml[time_tag_start..].find('>')? + time_tag_start;
    let system_time = extract_xml_attr(&xml[time_tag_start..=time_tag_end], "SystemTime")?;
    let time_ms = parse_iso8601_utc_ms(system_time)?;

    let data_start = xml.find("<EventData")?;
    let data_open_end = xml[data_start..].find('>')? + data_start + 1;
    let data_end = xml[data_open_end..].find("</EventData>")? + data_open_end;
    let mut cursor = &xml[data_open_end..data_end];

    let mut named = std::collections::HashMap::<String, String>::new();
    let mut positional = Vec::<String>::new();
    while let Some(pos) = cursor.find("<Data") {
        let after = &cursor[pos + 5..];
        let Some(first) = after.as_bytes().first().copied() else { break };
        if !matches!(first, b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/') {
            cursor = after;
            continue;
        }
        let Some(tag_close) = after.find('>') else { break };
        let attrs = &after[..tag_close];
        let self_closing = attrs.trim_end().ends_with('/');
        let name = extract_xml_attr(attrs, "Name").map(unescape_xml);
        let value = if self_closing {
            cursor = &after[tag_close + 1..];
            String::new()
        } else {
            let content_start = &after[tag_close + 1..];
            let Some(close_pos) = content_start.find("</Data>") else { break };
            let text = unescape_xml(&content_start[..close_pos]);
            cursor = &content_start[close_pos + 7..];
            text
        };
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            named.insert(name, value.clone());
        }
        positional.push(value);
    }

    // Windows 10 Event 1000 固定顺序：
    // [0] AppName, [1] AppVersion, [2] AppTimeStamp, [3] ModuleName, [4] ModuleVersion,
    // [5] ModuleTimeStamp, [6] ExceptionCode, [7] FaultingOffset, [8] ProcessId,
    // [9] ProcessCreationTime, [10] AppPath, [11] ModulePath, [12] IntegratorReportId,
    // [13] PackageFullName, [14] PackageRelativeAppId
    let field = |keys: &[&str], index: usize| -> String {
        for key in keys {
            if let Some(val) = named.get(*key).filter(|v| !v.is_empty()) {
                return val.clone();
            }
        }
        positional.get(index).cloned().unwrap_or_default()
    };

    let app = field(&["AppName"], 0);
    if app.eq_ignore_ascii_case("ChatGPT.exe") {
        let package = field(&["PackageFullName"], 13);
        if !package
            .get(..13)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("OpenAI.Codex_"))
        {
            return None;
        }
    }
    let raw_module = {
        let m = field(&["ModuleName"], 3);
        if m.is_empty() {
            field(&["ModulePath"], 11)
        } else {
            m
        }
    };
    let module = raw_module
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_string();
    let pid = field(&["ProcessId"], 8);
    let module_timestamp = field(&["ModuleTimeStamp"], 5);

    Some(CrashRow {
        time_ms,
        app,
        version: field(&["AppVersion"], 1),
        module,
        exception: field(&["ExceptionCode"], 6),
        offset: field(&["FaultingOffset", "FaultOffset"], 7),
        pid: normalize_hex_pid(&pid),
        module_timestamp: (!module_timestamp.is_empty()).then_some(module_timestamp),
    })
}

fn parse_xml_rows(text: &str) -> Vec<CrashRow> {
    let mut rows = Vec::new();
    let mut cursor = text;
    while let Some(start) = cursor.find("<Event") {
        let after = &cursor[start + 6..];
        let Some(first) = after.as_bytes().first().copied() else { break };
        if !matches!(first, b' ' | b'\t' | b'\r' | b'\n' | b'>') {
            cursor = after;
            continue;
        }
        let Some(end) = after.find("</Event>") else { break };
        let block = &cursor[start..start + 6 + end + 8];
        if let Some(row) = parse_event_1000_xml(block) {
            rows.push(row);
        }
        cursor = &after[end + 8..];
    }
    rows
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
    let (mut requests, mut largest, mut dispatched, mut failures) = (0u64, 0u64, 0u64, 0u64);
    let (mut claude_events, mut ws_events) = (0u64, 0u64);
    let (mut samples, mut declined) = (0u64, 0u64);
    let mut min_available: Option<u64> = None;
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
                let is_declined = detail["declined"].as_bool() == Some(true);
                let available = &detail["availableCommitBytes"];
                if let Some(bytes) = available.as_u64() {
                    min_available = Some(min_available.map_or(bytes, |prev| prev.min(bytes)));
                } else if !(available.is_null() && is_declined) {
                    continue;
                }
                max_private = max_private.max(detail["processPrivateBytes"].as_u64());
                samples += 1;
                if is_declined {
                    declined += 1;
                }
            }
            Some("protocol_proxy.upstream_request") => dispatched += 1,
            Some("protocol_proxy.upstream_request_failed" | "protocol_proxy.upstream_stream_failed") => failures += 1,
            Some(event) if event.starts_with("gateway.claude_") => {
                claude_events += 1;
                if event.ends_with("_failed") || event.ends_with("_bad_upstream") || event.ends_with("_error") {
                    failures += 1;
                }
            }
            Some(event) if event.starts_with("helper.responses_websocket_") => {
                ws_events += 1;
                if event.ends_with("_error") || event.ends_with("_closed") || event.ends_with("_failed") {
                    failures += 1;
                }
            }
            _ => {}
        }
    }
    if requests + dispatched + failures + samples + claude_events + ws_events == 0 {
        return None;
    }
    let mut activity = json!({
        "windowSecs":30, "postRequests": requests, "maxPostBytes": largest,
        "upstreamStarts": dispatched, "upstreamFailures": failures,
    });
    if claude_events > 0 {
        activity["claudeEvents"] = json!(claude_events);
    }
    if ws_events > 0 {
        activity["websocketEvents"] = json!(ws_events);
    }
    if samples > 0 {
        activity["memory"] = json!({
            "samples": samples, "declined": declined,
            "minAvailableCommitBytes": min_available, "maxProcessPrivateBytes": max_private,
        });
    }
    Some(activity)
}

/// 针对客户端进程（如 `codex.exe`）崩溃，按 30 秒时间窗关联本地代理记录的内存压力采样，
/// 即使两者 PID 不同也能看出崩溃前后系统可用提交内存是否吃紧。
fn preceding_proxy_memory_activity(bytes: &[u8], time: u64) -> Option<Value> {
    let (mut samples, mut declined) = (0u64, 0u64);
    let mut min_available: Option<u64> = None;
    let mut max_private = None;
    for raw in bytes.split(|byte| *byte == b'\n').filter(|line| !line.is_empty() && line.len() <= 65536) {
        let Ok(value) = serde_json::from_slice::<Value>(raw) else { continue };
        if value["event"].as_str() != Some("protocol_proxy.memory") {
            continue;
        }
        let Some(stamp) = value["timestamp_ms"].as_u64() else { continue };
        if time.abs_diff(stamp) > 30_000 {
            continue;
        }
        let detail = &value["detail"];
        let is_declined = detail["declined"].as_bool() == Some(true);
        let available = &detail["availableCommitBytes"];
        if let Some(bytes) = available.as_u64() {
            min_available = Some(min_available.map_or(bytes, |prev| prev.min(bytes)));
        } else if !(available.is_null() && is_declined) {
            continue;
        }
        max_private = max_private.max(detail["processPrivateBytes"].as_u64());
        samples += 1;
        if is_declined {
            declined += 1;
        }
    }
    if samples == 0 {
        return None;
    }
    Some(json!({
        "windowSecs": 30,
        "scope": "proxy_time_window",
        "memory": {
            "samples": samples,
            "declined": declined,
            "minAvailableCommitBytes": min_available,
            "maxProcessPrivateBytes": max_private,
        },
    }))
}

fn validate_module(module: &str) -> Option<&str> {
    if module.eq_ignore_ascii_case("unknown") {
        return Some("unknown");
    }
    (module.len() <= 96
        && module
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b))
        && matches!(
            module.to_ascii_lowercase().rsplit('.').next(),
            Some("exe" | "dll")
        ))
    .then_some(module)
}

fn summarize_rows(rows: Vec<CrashRow>, diagnostics: &[u8]) -> Vec<Value> {
    let mut events = Vec::new();
    let mut manager_count = 0usize;
    let mut client_count = 0usize;
    for row in rows {
        let app = row.app.to_ascii_lowercase();
        let Some(bucket) = classify_app(&app) else {
            continue;
        };
        let Some(code) = hex(&row.exception, 8) else {
            continue;
        };
        let bucket_count = match bucket {
            CrashBucket::Manager => &mut manager_count,
            CrashBucket::Client => &mut client_count,
        };
        if *bucket_count >= MAX_EVENTS_PER_BUCKET {
            continue;
        }
        *bucket_count += 1;
        let version = (!row.version.is_empty()
            && row.version.len() <= 32
            && row.version.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
        .then_some(row.version.as_str());
        let module = validate_module(&row.module);
        let offset = hex(&row.offset, 16);
        let timestamp = row.module_timestamp.as_deref().and_then(|value| hex(value, 8));
        let mut event = json!({
            "timeMs": row.time_ms, "app": app, "version": version, "module": module,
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
            && matches!(
                (version, timestamp.as_deref(), offset.as_deref()),
                (Some("2.9.5.0"), Some("0x6B12C8C7"), Some("0x000000000435A3F1"))
                    | (Some("2.9.7.0"), Some("0x6B1477F2"), Some("0x0000000004498461"))
            )
        {
            event["knownLocation"] = json!("rust_allocation_failure_x64");
        }
        if bucket == CrashBucket::Manager {
            if let Some(raw) = row.pid.as_deref()
                && let Some(pid) = raw
                    .strip_prefix("0x")
                    .or_else(|| raw.strip_prefix("0X"))
                    .map_or_else(|| raw.parse::<u32>().ok(), |hex| u32::from_str_radix(hex, 16).ok())
                && pid != 0
                && let Some(activity) = preceding_activity(diagnostics, pid, row.time_ms)
            {
                event["precedingActivity"] = activity;
            }
        } else if bucket == CrashBucket::Client
            && let Some(activity) = preceding_proxy_memory_activity(diagnostics, row.time_ms)
        {
            event["precedingActivity"] = activity;
        }
        events.push(event);
        if manager_count >= MAX_EVENTS_PER_BUCKET && client_count >= MAX_EVENTS_PER_BUCKET {
            break;
        }
    }
    events
}

fn summarize(text: &str, diagnostics: &[u8]) -> Value {
    let rows = if text.trim_start().starts_with('<') {
        parse_xml_rows(text)
    } else {
        text.lines()
            .take(256)
            .filter_map(|line| {
                let fields: Vec<_> = line.split('\t').collect();
                if !(6..=8).contains(&fields.len()) {
                    return None;
                }
                let time_ms = fields[0].parse::<u64>().ok()?;
                Some(CrashRow {
                    time_ms,
                    app: fields[1].to_string(),
                    version: fields[2].to_string(),
                    module: fields[3].to_string(),
                    exception: fields[4].to_string(),
                    offset: fields[5].to_string(),
                    pid: fields.get(6).map(|v| (*v).to_string()),
                    module_timestamp: fields.get(7).map(|v| (*v).to_string()),
                })
            })
            .collect()
    };
    let events = summarize_rows(rows, diagnostics);
    if events.is_empty() && !text.trim().is_empty() {
        return json!({"status": "unavailable"});
    }
    json!({"status": "ok", "events": events})
}

#[cfg(windows)]
fn log_query_failure(detail: Value) {
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "windows_crash_summary.query_failed",
        detail,
    );
}

#[cfg(windows)]
pub(crate) async fn collect() -> Value {
    use std::{path::PathBuf, process::Stdio, time::Duration};
    let unavailable = || json!({"status": "unavailable"});
    let Some(root) = std::env::var_os("SystemRoot").map(PathBuf::from).filter(|p| p.is_absolute()) else {
        log_query_failure(json!({ "reason": "missing_system_root" }));
        return unavailable();
    };
    let mut command = tokio::process::Command::new(root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
    command
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", QUERY])
        .stdin(Stdio::null())
        .creation_flags(codex_plus_core::windows_create_no_window())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(QUERY_TIMEOUT_SECS), command.output()).await {
        Ok(Ok(output)) if output.status.success() && output.stdout.len() <= MAX_QUERY_STDOUT_BYTES => {
            match tokio::task::spawn_blocking(move || {
                match std::str::from_utf8(&output.stdout) {
                    Ok(text) => summarize(text, &recent_diagnostics().unwrap_or_default()),
                    Err(_) => {
                        log_query_failure(json!({ "reason": "invalid_utf8", "stdoutBytes": output.stdout.len() }));
                        json!({"status": "unavailable"})
                    }
                }
            }).await {
                Ok(value) => value,
                Err(_) => {
                    log_query_failure(json!({ "reason": "summarize_join_failed" }));
                    unavailable()
                }
            }
        }
        Ok(Ok(output)) if !output.status.success() => {
            log_query_failure(json!({
                "reason": "exit_status",
                "exitCode": output.status.code(),
                "stdoutBytes": output.stdout.len(),
                "stderrBytes": output.stderr.len(),
            }));
            unavailable()
        }
        Ok(Ok(output)) => {
            log_query_failure(json!({
                "reason": "stdout_too_large",
                "stdoutBytes": output.stdout.len(),
                "limitBytes": MAX_QUERY_STDOUT_BYTES,
            }));
            unavailable()
        }
        Ok(Err(error)) => {
            log_query_failure(json!({
                "reason": "io_error",
                "ioKind": format!("{:?}", error.kind()),
            }));
            unavailable()
        }
        Err(_) => {
            log_query_failure(json!({
                "reason": "timeout",
                "timeoutSecs": QUERY_TIMEOUT_SECS,
            }));
            unavailable()
        }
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

    #[test]
    fn parses_windows_10_positional_event_1000_xml_and_unknown_module() {
        let win10_xml = r#"
<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'>
  <System>
    <Provider Name='Application Error'/>
    <EventID Qualifiers='0'>1000</EventID>
    <TimeCreated SystemTime='2026-04-01T12:34:56.7890000Z'/>
  </System>
  <EventData>
    <Data>codex-plus-plus.exe</Data>
    <Data>2.9.7.0</Data>
    <Data>6b1477f2</Data>
    <Data>unknown</Data>
    <Data>0.0.0.0</Data>
    <Data>6b1477f2</Data>
    <Data>c0000409</Data>
    <Data>0000000004498461</Data>
    <Data>0x2a</Data>
    <Data>01db000000000000</Data>
    <Data>C:\Users\private\codex-plus-plus.exe</Data>
    <Data>unknown</Data>
    <Data>11111111-2222-3333-4444-555555555555</Data>
    <Data/>
    <Data/>
  </EventData>
</Event>
<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'>
  <System>
    <Provider Name='Application Error'/>
    <EventID Qualifiers='0'>1000</EventID>
    <TimeCreated SystemTime='2026-04-01T12:35:00.000Z'/>
  </System>
  <EventData>
    <Data>ChatGPT.exe</Data>
    <Data>26.1.0.0</Data>
    <Data>6b1477f2</Data>
    <Data/>
    <Data>10.0.19041.1</Data>
    <Data>12345678</Data>
    <Data>c0000005</Data>
    <Data>0000abcd</Data>
    <Data>100</Data>
    <Data>01db000000000000</Data>
    <Data>C:\Program Files\WindowsApps\OpenAI.Codex_1.0\ChatGPT.exe</Data>
    <Data>C:\Windows\System32\ntdll.dll</Data>
    <Data>22222222-3333-4444-5555-666666666666</Data>
    <Data>OpenAI.Codex_1.0.0.0_x64__abc</Data>
    <Data>App</Data>
  </EventData>
</Event>
<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'>
  <System>
    <Provider Name='Application Error'/>
    <EventID Qualifiers='0'>1000</EventID>
    <TimeCreated SystemTime='2026-04-01T12:35:05.000Z'/>
  </System>
  <EventData>
    <Data>ChatGPT.exe</Data>
    <Data>1.0.0.0</Data>
    <Data>6b1477f2</Data>
    <Data>ntdll.dll</Data>
    <Data>10.0.19041.1</Data>
    <Data>12345678</Data>
    <Data>c0000005</Data>
    <Data>0000abcd</Data>
    <Data>101</Data>
    <Data>01db000000000000</Data>
    <Data>C:\Other\ChatGPT.exe</Data>
    <Data>C:\Windows\System32\ntdll.dll</Data>
    <Data>33333333-4444-5555-6666-777777777777</Data>
    <Data>OtherVendor.ChatGPT_1.0</Data>
    <Data>App</Data>
  </EventData>
</Event>
"#;
        let data = summarize(win10_xml, &[]);
        assert_eq!(data["status"], "ok");
        let events = data["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["app"], "codex-plus-plus.exe");
        assert_eq!(events[0]["module"], "unknown");
        assert_eq!(events[0]["exceptionCode"], "0xC0000409");
        assert_eq!(events[0]["offset"], "0x0000000004498461");
        assert_eq!(events[0]["moduleTimestamp"], "0x6B1477F2");
        assert_eq!(events[0]["timeMs"], parse_iso8601_utc_ms("2026-04-01T12:34:56.7890000Z").unwrap());
        // ModuleName 为空时回退到 [11] ModulePath 并仅保留文件名，且仅接受 OpenAI.Codex_* 的 ChatGPT.exe。
        assert_eq!(events[1]["app"], "chatgpt.exe");
        assert_eq!(events[1]["module"], "ntdll.dll");
        assert_eq!(events[1]["exceptionCode"], "0xC0000005");
        assert!(!data.to_string().contains("private"));
        assert!(!data.to_string().contains("OtherVendor"));

        // 校验 PowerShell 脚本包含无 Name 位置回退、双桶限流与适度超时配置。
        assert!(QUERY.contains("SelectNodes"));
        assert!(QUERY.contains("$ev.Properties"));
        assert!(QUERY.contains("$managerCount"));
        assert!(QUERY.contains("$clientCount"));
        assert!((10..=15).contains(&QUERY_TIMEOUT_SECS));
    }

    #[test]
    fn keeps_manager_and_client_crashes_in_separate_bounded_buckets() {
        let mut lines = String::new();
        for i in 0..12u64 {
            lines.push_str(&format!(
                "{}\tCodex.exe\t26.1.0.0\tunknown\tc0000409\t{:08x}\t{}\t6b1477f2\n",
                100_000 - i,
                i + 1,
                1000 + i
            ));
        }
        for i in 0..2u64 {
            lines.push_str(&format!(
                "{}\tcodex-plus-plus.exe\t2.9.12.0\tcodex-plus-plus.exe\tc0000409\t{:08x}\t{}\t6b1477f2\n",
                50_000 - i,
                i + 100,
                2000 + i
            ));
        }
        let data = summarize(&lines, &[]);
        let events = data["events"].as_array().unwrap();
        let client_events: Vec<_> = events.iter().filter(|e| e["app"] == "codex.exe").collect();
        let manager_events: Vec<_> = events.iter().filter(|e| e["app"] == "codex-plus-plus.exe").collect();
        assert_eq!(client_events.len(), MAX_EVENTS_PER_BUCKET);
        assert_eq!(manager_events.len(), 2);
        assert_eq!(client_events[0]["module"], "unknown");
    }

    #[test]
    fn recognizes_claude_and_websocket_events_and_correlates_codex_memory_across_pids() {
        let diagnostics = br#"{"pid":42,"timestamp_ms":20000,"event":"gateway.claude_stream_failed","detail":{"account":"private"}}
{"pid":42,"timestamp_ms":25000,"event":"helper.responses_websocket_read_error","detail":{"path":"private"}}
{"pid":42,"timestamp_ms":26000,"event":"helper.responses_websocket_http_fallback","detail":{"reason":"private"}}
{"pid":42,"timestamp_ms":35000,"event":"protocol_proxy.memory","detail":{"availableCommitBytes":128000,"processPrivateBytes":512000,"declined":true,"model":"private"}}
{"pid":99,"timestamp_ms":42000,"event":"protocol_proxy.memory","detail":{"availableCommitBytes":64000,"processPrivateBytes":600000,"declined":false}}
{"pid":99,"timestamp_ms":75000,"event":"protocol_proxy.memory","detail":{"availableCommitBytes":1,"processPrivateBytes":999999,"declined":true}}"#;

        let manager = summarize(
            "40000\tcodex-plus-plus.exe\t2.9.12.0\tunknown\tc0000409\t12\t42",
            diagnostics,
        );
        let mgr_activity = &manager["events"][0]["precedingActivity"];
        assert_eq!(mgr_activity["claudeEvents"], 1);
        assert_eq!(mgr_activity["websocketEvents"], 2);
        assert_eq!(mgr_activity["upstreamFailures"], 2);
        assert_eq!(mgr_activity["memory"]["samples"], 1);
        assert_eq!(mgr_activity["memory"]["minAvailableCommitBytes"], 128000);
        assert!(!manager.to_string().contains("private"));

        // codex.exe 进程 PID (777) 与本地代理 PID (42 / 99) 不同，仍按 30 秒时间窗关联附近内存压力采样。
        let client = summarize(
            "40000\tCodex.exe\t26.1.0.0\tunknown\tc0000409\t12\t777",
            diagnostics,
        );
        assert_eq!(client["events"][0]["module"], "unknown");
        assert_eq!(
            client["events"][0]["precedingActivity"],
            json!({
                "windowSecs": 30,
                "scope": "proxy_time_window",
                "memory": {
                    "samples": 2,
                    "declined": 1,
                    "minAvailableCommitBytes": 64000,
                    "maxProcessPrivateBytes": 600000,
                },
            })
        );
        assert!(!client.to_string().contains("private"));
        assert!(!client.to_string().contains("pid"));
    }

    #[test]
    fn normalizes_win10_bare_hex_pid_and_correlates_launcher_and_commit_probe_rejections() {
        let stamp_ms = parse_iso8601_utc_ms("2026-04-01T12:34:56.7890000Z").unwrap();
        let win10_xml = r#"
<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'>
  <System>
    <Provider Name='Application Error'/>
    <EventID Qualifiers='0'>1000</EventID>
    <TimeCreated SystemTime='2026-04-01T12:34:56.7890000Z'/>
  </System>
  <EventData>
    <Data>codex-plus-plus.exe</Data>
    <Data>2.9.12.0</Data>
    <Data>6b1477f2</Data>
    <Data>codex-plus-plus.exe</Data>
    <Data>2.9.12.0</Data>
    <Data>6b1477f2</Data>
    <Data>c0000409</Data>
    <Data>0000000004498461</Data>
    <Data>2408</Data>
    <Data>01db000000000000</Data>
    <Data/>
    <Data/>
    <Data/>
    <Data/>
    <Data/>
  </EventData>
</Event>
<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'>
  <System>
    <Provider Name='Application Error'/>
    <EventID Qualifiers='0'>1000</EventID>
    <TimeCreated SystemTime='2026-04-01T12:34:56.7890000Z'/>
  </System>
  <EventData>
    <Data>codex-plus-launcher.exe</Data>
    <Data>2.9.12.0</Data>
    <Data>6b1477f2</Data>
    <Data>codex-plus-launcher.exe</Data>
    <Data>2.9.12.0</Data>
    <Data>6b1477f2</Data>
    <Data>c0000409</Data>
    <Data>0000000000001234</Data>
    <Data>1a2b</Data>
    <Data>01db000000000000</Data>
    <Data/>
    <Data/>
    <Data/>
    <Data/>
    <Data/>
  </EventData>
</Event>
"#;
        // 0x2408 = 9224, 0x1a2b = 6699；包含 availableCommitBytes 为 null 的提交探测拒绝事件。
        let diagnostics = format!(
            concat!(
                "{{\"pid\":9224,\"timestamp_ms\":{t1},\"event\":\"protocol_proxy.memory\",\"detail\":{{\"availableCommitBytes\":null,\"processPrivateBytes\":null,\"commitProbe\":false,\"declined\":true}}}}\n",
                "{{\"pid\":6699,\"timestamp_ms\":{t2},\"event\":\"helper.request\",\"detail\":{{\"method\":\"POST\",\"body_bytes\":4096}}}}\n",
                "{{\"pid\":6699,\"timestamp_ms\":{t2},\"event\":\"protocol_proxy.memory\",\"detail\":{{\"availableCommitBytes\":null,\"processPrivateBytes\":2048,\"commitProbe\":false,\"declined\":true}}}}\n",
            ),
            t1 = stamp_ms - 5_000,
            t2 = stamp_ms - 3_000,
        );
        let data = summarize(win10_xml, diagnostics.as_bytes());
        let events = data["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);

        // Win10 裸十六进制 <Data>2408</Data> -> 9224，计数 availableCommitBytes=null 的 declined 拒绝。
        assert_eq!(events[0]["app"], "codex-plus-plus.exe");
        assert_eq!(
            events[0]["precedingActivity"]["memory"],
            json!({
                "samples": 1,
                "declined": 1,
                "minAvailableCommitBytes": null,
                "maxProcessPrivateBytes": null,
            })
        );

        // Win10 裸十六进制 <Data>1a2b</Data> -> 6699，且 codex-plus-launcher.exe 参与管理器 PID 关联。
        assert_eq!(events[1]["app"], "codex-plus-launcher.exe");
        assert_eq!(events[1]["precedingActivity"]["postRequests"], 1);
        assert_eq!(events[1]["precedingActivity"]["maxPostBytes"], 4096);
        assert_eq!(
            events[1]["precedingActivity"]["memory"],
            json!({
                "samples": 1,
                "declined": 1,
                "minAvailableCommitBytes": null,
                "maxProcessPrivateBytes": 2048,
            })
        );

        // 客户端时间窗关联同样计数 availableCommitBytes=null 的提交探测拒绝。
        let client_activity = preceding_proxy_memory_activity(diagnostics.as_bytes(), stamp_ms).unwrap();
        assert_eq!(
            client_activity["memory"],
            json!({
                "samples": 2,
                "declined": 2,
                "minAvailableCommitBytes": null,
                "maxProcessPrivateBytes": 2048,
            })
        );

        // PowerShell QUERY 同样把裸十六进制 ProcessId 规范成 0x 前缀。
        assert!(QUERY.contains("$pidHex"));
        assert!(QUERY.contains("'0x' + $Matches[1]"));
    }

    #[test]
    fn unescape_xml_decodes_amp_last_without_double_unescaping() {
        assert_eq!(
            unescape_xml("&amp;lt;tag&amp;gt;&quot;v&apos;&amp;"),
            "&lt;tag&gt;\"v'&"
        );
        assert_eq!(unescape_xml("&lt;a&gt; &amp; &lt;b&gt;"), "<a> & <b>");
    }
}
