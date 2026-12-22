//! Windows 版 #3362 的大请求保护。只读取系统提交额度与本进程的数字，
//! 不枚举其他进程，不创建转储，也不增加空闲时的轮询。
//!
//! 一个大请求在本进程里会被放大成好几份：接收缓冲、解码后的文本、解析出的 JSON、
//! 改写后的副本、发往上游的序列化正文……多个大请求同时在途时，单看「当前余量够两份正文」
//! 会让它们各自都通过，然后一起把提交额度耗尽。这里按路由估算放大倍数，
//! 并用进程级的在途预留计数把已经放行、还没结束的请求算进去：
//!
//! - [`reserve`]：路由层（直连 Responses / Chat、网关各入口）在解析前预留，
//!   拿到的 [`MemoryReservation`] 持有到请求结束，`Drop` 时自动归还。
//! - [`admit_declared_body`]：读到请求头、还没开始收正文时按 `Content-Length` 先查一次，
//!   余量不够就不收正文、直接回 503。
//!
//! 被拒时统一回 `503`（JSON `error.code == "local_memory_pressure"`）并附带 [`PRESSURE_HEADER`]：
//! 本机双跳（直连代理 → 本机网关）的第一跳按 `503` 与 JSON `code == "local_memory_pressure"`
//! 跳过自动重试（[`PRESSURE_HEADER`] 供客户端识别请求尚未转发）。
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::LARGE_REQUEST_BYTES;

/// 直连路径（`/v1/responses`、`/v1/chat/completions`）的正文放大倍数：
/// 解码文本、请求 JSON、改写副本、序列化正文和请求日志上下文。
pub(crate) const DIRECT_BODY_MULTIPLIER: u64 = 6;
/// 网关路径还要多做一次入站协议转换（Anthropic / Chat / Gemini → Responses）和候选整理。
pub(crate) const GATEWAY_BODY_MULTIPLIER: u64 = 10;
/// 正文尚未读入时只需要容得下接收缓冲和解码后的文本。
const PRE_BODY_MULTIPLIER: u64 = 2;
/// 计数不可用或余量贴边时，用一次真实提交探测确认；探测量封顶，避免为探测本身占用大量提交。
const COMMIT_PROBE_CAP: usize = 64 * 1024 * 1024;
/// 第一次采样不够时等这么久再采一次：让并发请求先释放资源，分页文件也可能增长。
const RESAMPLE_DELAY: Duration = Duration::from_millis(80);

/// 错误体里的 `error.code`，本机双跳的第一跳按它跳过自动重试（见 protocol_proxy）。
pub(crate) const PRESSURE_CODE: &str = "local_memory_pressure";
/// 本地内存压力拒绝的响应头标记。客户端看到它就知道这次请求根本没有转发。
pub(crate) const PRESSURE_HEADER: &str = "X-Codex-Plus-Memory-Pressure";
pub(crate) const PRESSURE_MESSAGE: &str =
    "Windows 系统提交内存余量不足，本次请求尚未转发，请释放内存后重试。";
const PRESSURE_BODY: &str = r#"{"error":{"type":"server_error","code":"local_memory_pressure","message":"Windows 系统提交内存余量不足，本次请求尚未转发，请释放内存后重试。"}}"#;
const PRESSURE_STATUS: &str = "503 Service Unavailable";

/// 进程内所有在途大请求的预留字节数之和。
static IN_FLIGHT: AtomicU64 = AtomicU64::new(0);

/// 请求走哪一类路由，决定按几倍正文估算内存。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Direct,
    Gateway,
}

impl Route {
    fn multiplier(self) -> u64 {
        match self {
            Route::Direct => DIRECT_BODY_MULTIPLIER,
            Route::Gateway => GATEWAY_BODY_MULTIPLIER,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Route::Direct => "direct",
            Route::Gateway => "gateway",
        }
    }
}

/// 本机提交余量不足，请求在转发前被拒绝。也用作解码阶段分配失败的错误类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MemoryPressure;

impl std::fmt::Display for MemoryPressure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(PRESSURE_MESSAGE)
    }
}

impl std::error::Error for MemoryPressure {}

/// 一次在途请求的内存预留。持有期间计入进程级计数，`Drop` 时自动归还。
#[must_use = "预留只在持有期间生效，丢弃即归还"]
#[derive(Debug)]
pub(crate) struct MemoryReservation {
    counter: Option<&'static AtomicU64>,
    bytes: u64,
}

impl MemoryReservation {
    /// 小请求不预留，也不改计数。
    pub(crate) const fn none() -> Self {
        Self { counter: None, bytes: 0 }
    }

    fn acquire(counter: &'static AtomicU64, bytes: u64) -> Self {
        counter.fetch_add(bytes, Ordering::AcqRel);
        Self { counter: Some(counter), bytes }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    /// 除自己之外，其他在途请求已经预留了多少。
    fn reserved_by_others(&self) -> u64 {
        self.counter
            .map(|counter| counter.load(Ordering::Acquire).saturating_sub(self.bytes))
            .unwrap_or(0)
    }
}

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        if let Some(counter) = self.counter.take()
            && self.bytes > 0
        {
            let bytes = self.bytes;
            let mut current = counter.load(Ordering::Acquire);
            while let Err(observed) = counter.compare_exchange_weak(
                current,
                current.saturating_sub(bytes),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                current = observed;
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    available_commit: u64,
    private_bytes: Option<u64>,
}

impl Snapshot {
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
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

    /// 扣掉其他在途请求的预留之后还剩多少。
    fn room(&self, reserved_by_others: u64) -> u64 {
        self.available_commit.saturating_sub(reserved_by_others)
    }
}

#[cfg(windows)]
fn system_snapshot() -> Option<Snapshot> {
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

/// 非 Windows 没有提交额度的概念（Linux / macOS 按需分配），不采样也不拦截。
#[cfg(not(windows))]
fn system_snapshot() -> Option<Snapshot> {
    None
}

fn snapshot() -> Option<Snapshot> {
    if let Some(fake) = fake_snapshot() {
        return fake;
    }
    system_snapshot()
}

#[cfg(not(test))]
#[inline]
fn fake_snapshot() -> Option<Option<Snapshot>> {
    None
}

#[cfg(test)]
thread_local! {
    /// 测试用：当前线程上伪造的系统提交余量（tokio 测试默认单线程运行时）。
    static FAKE_ROOM: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn fake_snapshot() -> Option<Option<Snapshot>> {
    FAKE_ROOM
        .with(std::cell::Cell::get)
        .map(|available_commit| Some(Snapshot { available_commit, private_bytes: None }))
}

/// 真实提交探测：申请一块（封顶的）堆内存后立即释放。Windows 堆的大块分配直接向系统提交，
/// 分配失败就说明提交额度确实不够。只申请不写入，不会产生物理页。
#[cfg(windows)]
fn commit_probe(bytes: usize) -> bool {
    let mut probe = Vec::<u8>::new();
    let committed = probe.try_reserve_exact(bytes.min(COMMIT_PROBE_CAP)).is_ok();
    // 防止优化器把「申请后立即释放」整个删掉。
    std::hint::black_box(probe.as_ptr());
    committed
}

#[cfg(not(windows))]
fn commit_probe(_bytes: usize) -> bool {
    true
}

fn probe_size(needed: u64) -> usize {
    usize::try_from(needed).unwrap_or(usize::MAX).min(COMMIT_PROBE_CAP)
}

/// 一次评估的结果。`reservation` 为 None 表示拒绝。
#[derive(Debug)]
struct Verdict {
    reservation: Option<MemoryReservation>,
    /// 小请求不评估，没有报告。
    report: Option<Report>,
}

#[derive(Debug)]
struct Report {
    needed: u64,
    reserved_by_others: u64,
    sample: Option<Snapshot>,
    probed: Option<bool>,
}

// 先把自己的预留记进计数再采样：同时到达的请求彼此都能看到对方，不会一起通过。
// 余量不足时先归还临时预留再等一次（让并发请求先释放，也避免多个同时等待的请求互相抬高
// reserved_by_others 导致双双被拒），复采前重新记入预留；仍不足就拒绝并归还。
// 取不到计数时用一次封顶的真实提交探测兜底；余量贴边（不足两倍所需）时同样探测确认。
// 这个门槛只处理极低余量，不保证后续所有分配都能成功。
async fn assess(
    counter: &'static AtomicU64,
    bytes: usize,
    multiplier: u64,
    mut read: impl FnMut() -> Option<Snapshot>,
    mut probe: impl FnMut(usize) -> bool,
) -> Verdict {
    if bytes < LARGE_REQUEST_BYTES {
        return Verdict { reservation: Some(MemoryReservation::none()), report: None };
    }
    let needed = (bytes as u64).saturating_mul(multiplier.max(1));
    let mut reservation = MemoryReservation::acquire(counter, needed);
    let mut sample = read();
    if sample
        .as_ref()
        .is_some_and(|sample| sample.room(reservation.reserved_by_others()) < needed)
    {
        drop(reservation);
        tokio::time::sleep(RESAMPLE_DELAY).await;
        reservation = MemoryReservation::acquire(counter, needed);
        sample = read();
    }
    let reserved_by_others = reservation.reserved_by_others();
    let (accepted, probed) = match &sample {
        None => {
            let committed = probe(probe_size(needed));
            (committed, Some(committed))
        }
        Some(sample) if sample.room(reserved_by_others) < needed => (false, None),
        Some(sample) if sample.room(reserved_by_others) < needed.saturating_mul(2) => {
            let committed = probe(probe_size(needed));
            (committed, Some(committed))
        }
        Some(_) => (true, None),
    };
    Verdict {
        reservation: accepted.then_some(reservation),
        report: Some(Report { needed, reserved_by_others, sample, probed }),
    }
}

async fn reserve_with(
    counter: &'static AtomicU64,
    bytes: usize,
    multiplier: u64,
    route: &'static str,
    read: impl FnMut() -> Option<Snapshot>,
    probe: impl FnMut(usize) -> bool,
) -> Result<MemoryReservation, MemoryPressure> {
    let verdict = assess(counter, bytes, multiplier, read, probe).await;
    let declined = verdict.reservation.is_none();
    // 非 Windows 取不到计数且放行时不记日志，免得每个大请求都写一条空数据。
    if let Some(report) = verdict.report.as_ref()
        && (declined || report.sample.is_some() || cfg!(windows))
    {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "protocol_proxy.memory",
            serde_json::json!({
                "route": route,
                "bodyBytes": bytes,
                "neededBytes": report.needed,
                "reservedByOthersBytes": report.reserved_by_others,
                "availableCommitBytes": report.sample.as_ref().map(|sample| sample.available_commit),
                "processPrivateBytes": report.sample.as_ref().and_then(|sample| sample.private_bytes),
                "commitProbe": report.probed,
                "declined": declined,
            }),
        );
    }
    verdict.reservation.ok_or(MemoryPressure)
}

/// 路由层预留：按路由的放大倍数估算，返回的预留要持有到请求结束。
/// 小于 [`LARGE_REQUEST_BYTES`] 的请求不评估，直接拿到空预留。
pub(crate) async fn reserve(bytes: usize, route: Route) -> Result<MemoryReservation, MemoryPressure> {
    reserve_with(&IN_FLIGHT, bytes, route.multiplier(), route.label(), snapshot, commit_probe).await
}

/// 读完请求头、还没开始收正文时按声明的 `Content-Length` 先查一次。
/// 只检查不持有：正文收下来以后由路由层按实际大小再预留。
pub(crate) async fn admit_declared_body(content_length: usize) -> Result<(), MemoryPressure> {
    reserve_with(&IN_FLIGHT, content_length, PRE_BODY_MULTIPLIER, "pre_body", snapshot, commit_probe)
        .await
        .map(drop)
}

/// 预留成功返回预留；余量不足时写出 503 并关闭连接，返回 None。
pub(crate) async fn reserve_or_respond(
    stream: &mut tokio::net::TcpStream,
    bytes: usize,
    route: Route,
) -> anyhow::Result<Option<MemoryReservation>> {
    match reserve(bytes, route).await {
        Ok(reservation) => Ok(Some(reservation)),
        Err(MemoryPressure) => {
            write_pressure_response(stream).await?;
            Ok(None)
        }
    }
}

/// 标准的本地内存压力答复（OpenAI 风格错误体）。
pub(crate) async fn write_pressure_response(stream: &mut tokio::net::TcpStream) -> anyhow::Result<()> {
    write_pressure_response_with_body(stream, "application/json; charset=utf-8", PRESSURE_BODY.as_bytes()).await
}

/// 按客户端自己的错误格式（Anthropic / Gemini 等）答复，状态码与标记头保持一致。
pub(crate) async fn write_pressure_response_with_body(
    stream: &mut tokio::net::TcpStream,
    content_type: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;

    let marker = format!("{PRESSURE_HEADER}: 1\r\n");
    super::write_http_response_with_usage(stream, PRESSURE_STATUS, content_type, body, &marker).await?;
    stream.shutdown().await?;
    Ok(())
}

#[cfg(test)]
async fn reserve_or_respond_with(
    counter: &'static AtomicU64,
    stream: &mut tokio::net::TcpStream,
    bytes: usize,
    multiplier: u64,
    read: impl FnMut() -> Option<Snapshot>,
    probe: impl FnMut(usize) -> bool,
) -> anyhow::Result<Option<MemoryReservation>> {
    match reserve_with(counter, bytes, multiplier, "test", read, probe).await {
        Ok(reservation) => Ok(Some(reservation)),
        Err(MemoryPressure) => {
            write_pressure_response(stream).await?;
            Ok(None)
        }
    }
}

/// 测试里每次评估用独立的计数，不受并行测试的在途预留影响。
#[cfg(test)]
fn isolated_counter() -> &'static AtomicU64 {
    Box::leak(Box::new(AtomicU64::new(0)))
}

/// 原有的「两份正文」门槛（不计其他在途预留），保留给既有用例核对采样与复采行为。
/// 返回 None 表示没有评估或取不到计数（不拦截）。
#[cfg(test)]
async fn check(bytes: usize, read: impl FnMut() -> Option<Snapshot>) -> Option<(Snapshot, bool)> {
    let verdict = assess(isolated_counter(), bytes, 2, read, |_| true).await;
    let refused = verdict.reservation.is_none();
    verdict.report?.sample.map(|sample| (sample, refused))
}

/// 原有的写响应入口（两份正文门槛）：拒绝时返回 true。
#[cfg(test)]
async fn respond_with_counters(
    stream: &mut tokio::net::TcpStream,
    bytes: usize,
    read: impl FnMut() -> Option<Snapshot>,
) -> anyhow::Result<bool> {
    reserve_or_respond_with(isolated_counter(), stream, bytes, 2, read, |_| true)
        .await
        .map(|reservation| reservation.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_room(available_commit: u64) -> Option<Snapshot> {
        Some(Snapshot { available_commit, private_bytes: None })
    }

    /// 在当前线程上伪造系统提交余量，离开作用域时恢复。
    struct FakeRoom;

    impl FakeRoom {
        fn set(room: u64) -> Self {
            FAKE_ROOM.with(|cell| cell.set(Some(room)));
            Self
        }
    }

    impl Drop for FakeRoom {
        fn drop(&mut self) {
            FAKE_ROOM.with(|cell| cell.set(None));
        }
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

    #[tokio::test]
    async fn concurrent_reservations_share_one_commit_budget() {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let body = LARGE_REQUEST_BYTES;
        let multiplier = GATEWAY_BODY_MULTIPLIER;
        let needed = multiplier * body as u64;
        // 余量只够 1.5 份放大后的正文：一个请求能过，两个同时在途就不行。
        let room = needed + needed / 2;
        let read = || with_room(room);

        let first = reserve_with(&COUNTER, body, multiplier, "test", read, |_| true)
            .await
            .expect("第一个请求拿到预留");
        assert_eq!(first.bytes(), needed);
        assert_eq!(COUNTER.load(Ordering::Acquire), needed);

        let started = std::time::Instant::now();
        let second = reserve_with(&COUNTER, body, multiplier, "test", read, |_| true).await;
        assert_eq!(second.err(), Some(MemoryPressure), "第一个还在途时第二个要被拒绝");
        assert!(started.elapsed() >= RESAMPLE_DELAY, "拒绝前要复采一次");
        assert_eq!(COUNTER.load(Ordering::Acquire), needed, "被拒的请求要归还临时预留");

        drop(first);
        assert_eq!(COUNTER.load(Ordering::Acquire), 0, "预留在 Drop 时归还");
        let third = reserve_with(&COUNTER, body, multiplier, "test", read, |_| true)
            .await
            .expect("第一个结束后下一个请求可以通过");
        drop(third);
        assert_eq!(COUNTER.load(Ordering::Acquire), 0);

        // 真正同时发起：两个里恰好一个通过，结束后计数归零。
        let (a, b) = tokio::join!(
            reserve_with(&COUNTER, body, multiplier, "test", read, |_| true),
            reserve_with(&COUNTER, body, multiplier, "test", read, |_| true),
        );
        assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
        drop((a, b));
        assert_eq!(COUNTER.load(Ordering::Acquire), 0);

        // 小请求不评估、不预留。
        let small = reserve_with(&COUNTER, body - 1, multiplier, "test", || panic!("小请求不采样"), |_| {
            panic!("小请求不探测")
        })
        .await
        .unwrap();
        assert_eq!(small.bytes(), 0);
        assert_eq!(COUNTER.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn concurrent_waiters_do_not_mutually_reject_each_other_during_resample() {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let body = LARGE_REQUEST_BYTES;
        let multiplier = GATEWAY_BODY_MULTIPLIER;
        let needed = multiplier * body as u64;
        // 首次采样都吃紧（进入等待），复采时系统余量恢复到够放行 1 个请求（1.5x）。
        let recovered = needed + needed / 2;
        let mut samples_a = [with_room(0), with_room(recovered)].into_iter();
        let mut samples_b = [with_room(0), with_room(recovered)].into_iter();

        let (a, b, during_sleep) = tokio::join!(
            reserve_with(&COUNTER, body, multiplier, "test", || samples_a.next().unwrap(), |_| true),
            reserve_with(&COUNTER, body, multiplier, "test", || samples_b.next().unwrap(), |_| true),
            async {
                tokio::task::yield_now().await;
                COUNTER.load(Ordering::Acquire)
            },
        );
        assert_eq!(during_sleep, 0, "等待复采期间应先归还临时预留，避免互相抬高在途计数");
        assert_eq!(
            usize::from(a.is_ok()) + usize::from(b.is_ok()),
            1,
            "余量恢复到 1.5x 时两个等待者应恰好放行一个，而不是互相拒绝"
        );
        drop((a, b));
        assert_eq!(COUNTER.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn commit_probe_backs_up_missing_or_borderline_counters() {
        let body = 200 * LARGE_REQUEST_BYTES;
        let needed = DIRECT_BODY_MULTIPLIER * body as u64;
        // 计数不可用：探测量封顶，探测失败就拒绝。
        let mut probed = Vec::new();
        let refused = reserve_with(isolated_counter(), body, DIRECT_BODY_MULTIPLIER, "test", || None, |size| {
            probed.push(size);
            false
        })
        .await;
        assert_eq!(refused.err(), Some(MemoryPressure));
        assert_eq!(probed, [COMMIT_PROBE_CAP]);
        assert!(reserve_with(isolated_counter(), body, DIRECT_BODY_MULTIPLIER, "test", || None, |_| true)
            .await
            .is_ok());
        // 余量贴边（够一份、不到两份）：探测确认；余量充足时不探测。
        let borderline = reserve_with(isolated_counter(), body, DIRECT_BODY_MULTIPLIER, "test", || {
            with_room(needed + 1)
        }, |_| false)
        .await;
        assert_eq!(borderline.err(), Some(MemoryPressure));
        assert!(reserve_with(isolated_counter(), body, DIRECT_BODY_MULTIPLIER, "test", || {
            with_room(needed * 2)
        }, |_| panic!("余量充足时不探测"))
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn pre_body_check_rejects_large_content_length_without_reading_the_body() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let declared = 4 * LARGE_REQUEST_BYTES;
        let head = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {declared}\r\n\r\n"
        );
        let limits = super::super::http_body_limits_from(64 * 1024 * 1024);

        // 余量为零：只发请求头、不发正文。若先读正文这里会一直等到超时；
        // 实际在收到请求头后就回绝，不会为正文分配接收缓冲。
        {
            let _fake = FakeRoom::set(0);
            let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            client.write_all(head.as_bytes()).await.unwrap();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                super::super::read_http_request_with_limits(&mut server, limits),
            )
            .await
            .expect("不应等待正文");
            let error = result.err().expect("余量不足时拒绝");
            assert!(error.is_memory_pressure(), "{error}");
            assert!(error.status().starts_with("503"));
        }

        // 余量充足：照常收完正文。
        {
            let _fake = FakeRoom::set(u64::MAX / 4);
            let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            let writer = async move {
                client.write_all(head.as_bytes()).await.unwrap();
                client.write_all(&vec![b'x'; declared]).await.unwrap();
                client
            };
            let (request, _client) = tokio::join!(
                super::super::read_http_request_with_limits(&mut server, limits),
                writer,
            );
            let request = request.ok().expect("余量充足时照常读取");
            assert_eq!(request.body.len(), declared);
        }
    }

    #[tokio::test]
    async fn pressure_response_carries_no_retry_marker() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let reservation = reserve_or_respond_with(
            isolated_counter(),
            &mut server,
            LARGE_REQUEST_BYTES,
            DIRECT_BODY_MULTIPLIER,
            || with_room(0),
            |_| true,
        )
        .await
        .unwrap();
        assert!(reservation.is_none());
        let mut text = String::new();
        tokio::time::timeout(std::time::Duration::from_secs(3), client.read_to_string(&mut text))
            .await
            .unwrap()
            .unwrap();
        let (headers, body) = text.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 503 Service Unavailable"));
        assert!(headers.contains(&format!("{PRESSURE_HEADER}: 1")), "{headers}");
        let error: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(error["error"]["code"], PRESSURE_CODE);
    }

    #[cfg(windows)]
    #[test]
    fn reads_current_process_and_system_counters() {
        let sample = snapshot().expect("Windows 系统提交额度");
        assert!(sample.private_bytes.is_some_and(|bytes| bytes > 0));
    }
}
