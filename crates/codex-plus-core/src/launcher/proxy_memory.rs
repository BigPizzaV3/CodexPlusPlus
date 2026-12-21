//! Windows 版 #3362 的大请求保护。只读取系统提交额度与本进程的数字，
//! 不枚举其他进程，不创建转储，也不增加空闲时的轮询。
use super::LARGE_REQUEST_BYTES;

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    available_commit: u64,
    private_bytes: Option<u64>,
}

impl Snapshot {
    fn from_pages(total: usize, limit: usize, page_size: usize, private_bytes: Option<u64>) -> Option<Self> {
        if limit == 0 || page_size == 0 {
            return None;
        }
        // 页面文件大小可能变化。非零额度已用尽或暂时低于提交量时按零余量复采，
        // 不把最紧张时的样本当成“计数器不可用”而直接放行。
        let remaining = limit.saturating_sub(total);
        let available_commit = (remaining as u64).checked_mul(page_size as u64)?;
        Some(Self { available_commit, private_bytes })
    }
}

#[cfg(windows)]
fn snapshot() -> Option<Snapshot> {
    use std::mem::size_of;
    use windows::Win32::System::ProcessStatus::{
        GetPerformanceInfo, GetProcessMemoryInfo, PERFORMANCE_INFORMATION,
        PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut system = PERFORMANCE_INFORMATION::default();
    let mut own = PROCESS_MEMORY_COUNTERS_EX::default();
    let system_size = size_of::<PERFORMANCE_INFORMATION>() as u32;
    let own_size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    // SAFETY: 两个输出缓冲都是本栈上完整的 SDK 结构体。GetProcessMemoryInfo
    // 按 cb 区分扩展结构体，GetCurrentProcess 的伪句柄不需要关闭。
    let private_bytes = unsafe {
        GetPerformanceInfo(&mut system, system_size).ok()?;
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut own).cast::<PROCESS_MEMORY_COUNTERS>(),
            own_size,
        )
        .ok()
        .map(|()| own.PrivateUsage as u64)
    };
    Snapshot::from_pages(system.CommitTotal, system.CommitLimit, system.PageSize, private_bytes)
}

// 仅在已经解码的长正文上做检查。原文之外，解析和上游编码会同时占用内存。
// 当前额度不足两份正文时让并发请求先释放资源，再查一次（分页文件也可能增长）。
// 取不到可靠数据不拦截；这个门槛只处理极低余量，不保证后续所有分配都能成功。
async fn check(bytes: usize, mut read: impl FnMut() -> Option<Snapshot>) -> Option<(Snapshot, bool)> {
    if bytes < LARGE_REQUEST_BYTES {
        return None;
    }
    let needed = (bytes as u64).saturating_mul(2);
    let mut sample = read()?;
    if sample.available_commit < needed {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        sample = read()?;
    }
    let refuse = sample.available_commit < needed;
    Some((sample, refuse))
}

#[cfg(windows)]
pub(super) async fn respond_if_exhausted(
    stream: &mut tokio::net::TcpStream,
    bytes: usize,
) -> anyhow::Result<bool> {
    respond_with_counters(stream, bytes, snapshot).await
}

async fn respond_with_counters(
    stream: &mut tokio::net::TcpStream,
    bytes: usize,
    read: impl FnMut() -> Option<Snapshot>,
) -> anyhow::Result<bool> {
    use tokio::io::AsyncWriteExt;

    let Some((sample, refuse)) = check(bytes, read).await else {
        return Ok(false);
    };
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.memory",
        serde_json::json!({
            "bodyBytes": bytes,
            "availableCommitBytes": sample.available_commit,
            "processPrivateBytes": sample.private_bytes,
            "declined": refuse,
        }),
    );
    if refuse {
        let body = r#"{"error":{"type":"server_error","code":"local_memory_pressure","message":"Windows 系统提交内存余量不足，本次请求尚未转发，请释放内存后重试。"}}"#;
        super::write_http_response(
            stream,
            "503 Service Unavailable",
            "application/json; charset=utf-8",
            body.as_bytes(),
        )
        .await?;
        stream.shutdown().await?;
    }
    Ok(refuse)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_room(available_commit: u64) -> Option<Snapshot> {
        Some(Snapshot { available_commit, private_bytes: None })
    }

    #[test]
    fn converts_page_counts_and_treats_exhausted_commit_as_zero_room() {
        let sample = Snapshot::from_pages(20, 23, 4096, Some(8192)).unwrap();
        assert_eq!(sample.available_commit, 12288);
        assert_eq!(sample.private_bytes, Some(8192));
        for total in [20, 23] {
            assert_eq!(Snapshot::from_pages(total, 20, 4096, None), with_room(0));
        }
        assert_eq!(Snapshot::from_pages(0, 0, 4096, None), None);
        assert_eq!(Snapshot::from_pages(1, 2, 0, None), None);
    }

    #[tokio::test]
    async fn skips_small_requests_and_tolerates_unavailable_or_recovered_counters() {
        let len = LARGE_REQUEST_BYTES;
        assert_eq!(check(len - 1, || panic!("小请求不采样")).await, None);
        assert_eq!(check(len, || None).await, None);
        let enough = 2 * len as u64;
        let mut stable = [with_room(enough)].into_iter();
        assert!(!check(len, || stable.next().unwrap()).await.unwrap().1);
        let mut recovered = [with_room(1), with_room(enough)].into_iter();
        assert!(!check(len, || recovered.next().unwrap()).await.unwrap().1);
        let mut failed = [with_room(1), None].into_iter();
        assert_eq!(check(len, || failed.next().unwrap()).await, None);
        assert!(check(len, || with_room(enough - 1)).await.unwrap().1);
        let mut expanded = [
            Snapshot::from_pages(23, 20, 4096, None),
            Snapshot::from_pages(23, 300, 4096, None),
        ].into_iter();
        assert!(!check(len, || expanded.next().unwrap()).await.unwrap().1);
        assert!(expanded.next().is_none());
    }

    #[tokio::test]
    async fn pressure_writes_one_retryable_response_and_keeps_recovered_socket_open() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        for recovers in [false, true] {
            let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
                .await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            let second = if recovers { 2 * LARGE_REQUEST_BYTES as u64 } else { 0 };
            let mut samples = [with_room(1), with_room(second)].into_iter();
            let refused = respond_with_counters(&mut server, LARGE_REQUEST_BYTES, || {
                samples.next().unwrap()
            }).await.unwrap();
            assert_eq!(refused, !recovers);
            assert!(samples.next().is_none());
            if !refused {
                server.write_all(b"forward").await.unwrap();
                server.shutdown().await.unwrap();
            }
            let mut text = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                client.read_to_string(&mut text),
            ).await.unwrap().unwrap();
            if recovers {
                assert_eq!(text, "forward");
            } else {
                let (headers, body) = text.split_once("\r\n\r\n").unwrap();
                assert!(headers.starts_with("HTTP/1.1 503 Service Unavailable"));
                let error: serde_json::Value = serde_json::from_str(body).unwrap();
                assert_eq!(error["error"]["code"], "local_memory_pressure");
            }
        }
    }

    #[tokio::test]
    async fn local_gateway_pressure_is_returned_once_without_disabling_upstream_retries() {
        use crate::gateway::apply::CODEX_GATEWAY_RELAY_ID;
        use crate::protocol_proxy::{
            ForcedRelay, ProxySessionHeaders, open_responses_proxy_request_for_relay,
        };
        use crate::settings::{BackendSettings, RelayMode, RelayProfile, RelayProtocol};
        use tokio::net::TcpListener;

        let body = serde_json::json!({
            "model": "gpt-6.1-sol", "input": "x".repeat(LARGE_REQUEST_BYTES), "stream": true
        }).to_string();
        for (id, pressure, expected) in [
            (CODEX_GATEWAY_RELAY_ID, false, 2),
            ("other", true, 2),
            (CODEX_GATEWAY_RELAY_ID, true, 1),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let settings = BackendSettings {
                protocol_proxy_auto_retry: true,
                protocol_proxy_auto_retry_status_codes: vec![503],
                protocol_proxy_auto_retry_max_attempts: 1,
                protocol_proxy_auto_retry_interval_seconds: 0,
                ..BackendSettings::default()
            };
            let relay = RelayProfile {
                id: id.to_owned(),
                relay_mode: RelayMode::PureApi,
                protocol: RelayProtocol::Responses,
                base_url: format!("http://{}/gw/codex/v1", listener.local_addr().unwrap()),
                api_key: "fixture".into(),
                ..RelayProfile::default()
            };
            let request = open_responses_proxy_request_for_relay(
                &body,
                settings,
                ForcedRelay { relay, upstream_model: None, auto_retry: true, gateway_retry: None },
                None, "/responses", ProxySessionHeaders::default(), None,
            );
            let mut hits = 0;
            let server = async {
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let input = super::super::read_http_request(&mut socket).await.unwrap();
                    hits += 1;
                    if pressure {
                        assert!(respond_with_counters(&mut socket, input.body.len(), || {
                            with_room(0)
                        }).await.unwrap());
                    } else {
                        super::super::write_http_response(
                            &mut socket, "503 Busy", "application/json", b"{}",
                        ).await.unwrap();
                    }
                }
            };
            let mut reply = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::select! {
                    result = request => result.unwrap(),
                    _ = server => unreachable!(),
                }
            }).await.unwrap();
            assert_eq!(reply.status_code, 503);
            assert_eq!(hits, expected, "{id} pressure={pressure}");
            let json: serde_json::Value = serde_json::from_slice(&reply.read_body().await.unwrap()).unwrap();
            if pressure {
                assert_eq!(json["error"]["code"], "local_memory_pressure");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn reads_current_process_and_system_counters() {
        let sample = snapshot().expect("Windows 系统提交额度");
        assert!(sample.private_bytes.is_some_and(|bytes| bytes > 0));
    }
}
