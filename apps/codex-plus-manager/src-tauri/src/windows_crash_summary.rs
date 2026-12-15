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
      @($time,$app,$data['AppVersion'],$module,$data['ExceptionCode'],$data['FaultingOffset']) -join "`t"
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

fn summarize(text: &str) -> Value {
    let mut events = Vec::new();
    for line in text.lines().take(8) {
        let fields: Vec<_> = line.split('\t').collect();
        let [time, app, version, module, exception, offset] = fields.as_slice() else {
            continue;
        };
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
        events.push(json!({
            "timeMs": time, "app": app, "version": version, "module": module,
            "exceptionCode": code, "offset": hex(offset, 16),
        }));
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
            std::str::from_utf8(&output.stdout).map(summarize).unwrap_or_else(|_| unavailable())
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
        ));
        assert_eq!(data["events"].as_array().unwrap().len(), 2);
        assert_eq!(data["events"][0]["exceptionCode"], "0xC0000409");
        assert_eq!(data["events"][1]["offset"], "0x000000000000103D");
        assert_eq!(data["events"][1]["timeMs"], 1797000000123u64);
    }

    #[test]
    fn drops_unrelated_processes_paths_and_malformed_fields() {
        let data = summarize(concat!(
            "100\tprivate.exe\t2.0\tprivate.dll\tC0000005\t11\n",
            "101\tCodex.exe\tprivate\tC:\\private\\module.dll\tC0000005\tprivate\n",
            "102\tCodex.exe\t1\tprivate.dll\tinvalid\t12\n",
        ));
        assert_eq!(data["events"].as_array().unwrap().len(), 1);
        assert!(!data.to_string().contains("private"));
        assert_eq!(summarize("")["events"], json!([]));
        assert_eq!(summarize("unrecognized output")["status"], "unavailable");
    }
}
