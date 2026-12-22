//! 常驻本地协议代理 helper 的生命周期测试。
//!
//! 只用一个测试 + 进程级状态目录覆盖：常驻 helper 是进程级单例，拆成多个
//! 测试并行跑会互相抢端口/状态。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use codex_plus_core::launcher::{DefaultLaunchHooks, LaunchHooks};
use codex_plus_core::resident_helper;
use codex_plus_core::settings::{
    BackendSettings, RelayMode, RelayProfile, RelayProtocol, SettingsStore,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// 取一个当前空闲的 loopback 端口（先 bind 再释放，测试内立即使用）。
fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.local_addr().unwrap().port()
}

/// 向 helper 发一个最小 HTTP 请求，返回完整响应文本。
fn post_status(port: u16) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let body = "{}";
    let request = format!(
        "POST /backend/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

const JSON_BYTES: usize = 525_411;
const SSE_BYTES: usize = 1_046_520;

// 原始两笔请求默认总共约 1.5 MiB。单独做内存实测时可放大 8 倍，
// 固定上界，不从外部读请求或使用任何真实账号。
fn request_size(stream: bool) -> usize {
    let bytes = if stream { SSE_BYTES } else { JSON_BYTES };
    if std::env::var("CODEX_PLUS_TEST_RESIDENT_PRESSURE").as_deref() == Ok("1") {
        bytes * 8
    } else {
        bytes
    }
}

fn large_request(stream: bool) -> Value {
    let size = request_size(stream);
    let fill = if stream { "s" } else { "j" };
    let mut request = json!({"model": "fixture", "stream": stream, "input": ""});
    request["input"] = Value::String(fill.repeat(size - request.to_string().len()));
    request
}

/// 按 Content-Length 读完一整笔，不等客户端关闭连接，也不假定 TCP 分包边界。
async fn receive_upstream(listener: &tokio::net::TcpListener) -> (tokio::net::TcpStream, bool) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert_eq!(line, "POST /fixture/v1/responses HTTP/1.1\r\n");
    let mut length = None;
    loop {
        line.clear();
        assert_ne!(
            reader.read_line(&mut line).await.unwrap(),
            0,
            "上游请求头不完整"
        );
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let length = length.expect("上游请求缺少 Content-Length");
    assert!(
        length == request_size(false) || length == request_size(true),
        "上游正文长度 {length}"
    );
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    let stream = length == request_size(true);
    let actual: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        actual == large_request(stream),
        "转发的 {length} 字节正文与原请求不符"
    );
    (reader.into_inner(), stream)
}

async fn send_large_request(client: &reqwest::Client, helper: &str, stream: bool) {
    let body = large_request(stream).to_string();
    assert_eq!(body.len(), request_size(stream));
    let response = client
        .post(format!("{helper}/v1/responses"))
        .header("content-type", "application/json")
        .header("thread-id", if stream { "sse" } else { "json" })
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let text = response.text().await.unwrap();
    if stream {
        assert!(text.contains("response.completed") && text.contains("resp_sse"));
    } else {
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["id"], "resp_json");
    }
}

/// #3362：两笔合成请求走常驻线程上的真实 HTTP 解析、选路、上游发送和响应转发。
/// 复用下面的单例生命周期，避免并行用例抢占同一个 helper。
async fn concurrent_large_responses_wait_for_headers(port: u16) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    // 使用不同的路径前缀，即使随机端口恰好是默认代理端口也不会认作托管地址。
    let base_url = format!("http://{}/fixture/v1", listener.local_addr().unwrap());
    let relay = RelayProfile {
        id: "loopback".into(),
        name: "loopback".into(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        model: "fixture".into(),
        base_url: base_url.clone(),
        upstream_base_url: base_url.clone(),
        no_auth: true,
        ..RelayProfile::default()
    };
    SettingsStore::default()
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            active_relay_id: relay.id.clone(),
            relay_profiles: vec![relay],
            ..BackendSettings::default()
        })
        .unwrap();
    let active = SettingsStore::default().load().unwrap().active_relay_profile();
    assert_eq!(active.base_url, base_url);
    assert!(active.no_auth);
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let helper = format!("http://127.0.0.1:{port}");
    let pressure = request_size(true) > SSE_BYTES;
    if pressure {
        eprintln!("resident pressure ready pid={} bytes={}", std::process::id(),
            request_size(true) + request_size(false));
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let upstream = async {
        let (a, b) = tokio::join!(receive_upstream(&listener), receive_upstream(&listener));
        assert_ne!(a.1, b.1, "应收到一笔流式和一笔非流式请求");

        // 两笔正文均收齐后才开始计时，覆盖反馈中约 200 ms 的等待窗口。
        // 在发回任何响应头之前，第三条连接仍要能查到两笔独立的进行中请求。
        if pressure {
            eprintln!("resident pressure waiting");
            tokio::time::sleep(Duration::from_millis(1000)).await;
        } else {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let status: Value = client
            .get(format!("{helper}/proxy-status"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let requests = status["requests"].as_array().unwrap();
        assert_eq!(requests.len(), 2);
        for thread in ["json", "sse"] {
            assert!(requests.iter().any(|r| {
                r["threadId"] == thread && r["relayName"] == "loopback" && r["firstTokenMs"].is_null()
            }));
        }
        for (mut socket, stream) in [a, b] {
            let result = json!({
                "id": if stream { "resp_sse" } else { "resp_json" },
                "object": "response", "status": "completed", "output": []
            });
            let (content_type, body) = if stream {
                let event = json!({"type": "response.completed", "response": result});
                ("text/event-stream", format!("data: {event}\n\n"))
            } else {
                ("application/json", result.to_string())
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(
            upstream,
            send_large_request(&client, &helper, false),
            send_large_request(&client, &helper, true)
        );
    })
    .await
    .expect("常驻 helper 应能并发转发两笔大请求并在等待响应头时继续服务");
}

#[test]
fn resident_helper_stays_up_across_codex_session_lifecycle() {
    // 听写凭据与诊断日志会写进状态目录；测试里整体挪到临时目录，避免影响本机实例。
    let state_dir = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var(
            codex_plus_core::paths::STATE_DIR_ENV,
            state_dir.path().to_str().unwrap(),
        );
    }

    let port = free_loopback_port();
    resident_helper::ensure_resident_helper(port).unwrap();
    assert_eq!(resident_helper::resident_helper_port(), Some(port));

    // 常驻 helper 直接可服务，不依赖任何 Codex 会话。
    let response = post_status(port);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("\"status\":\"ok\""), "{response}");
    assert!(
        response.contains("\"transport\":\"http-helper\""),
        "{response}"
    );

    // 幂等：重复 ensure 不会重启或换端口。
    resident_helper::ensure_resident_helper(port).unwrap();
    assert_eq!(resident_helper::resident_helper_port(), Some(port));

    // 模拟一次 Codex++ 启动会话：start_helper 复用常驻实例；会话收尾时
    // shutdown_helper 不能把常驻 helper 或它的听写凭据带走。
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let session_hooks = DefaultLaunchHooks::default();
        session_hooks.start_helper(port).await.unwrap();
        session_hooks.shutdown_helper(port).await;
    });
    assert_eq!(
        resident_helper::resident_helper_port(),
        Some(port),
        "Codex 会话结束不能停止常驻 helper"
    );
    let receipt_path = state_dir.path().join("dictation-helper.json");
    let receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&receipt_path).unwrap()).unwrap();
    assert_eq!(
        receipt["port"],
        serde_json::json!(port),
        "复用常驻 helper 的会话收尾不能删除常驻 helper 的听写凭据"
    );
    assert!(post_status(port).starts_with("HTTP/1.1 200"));

    // 会话 helper 用了另一个端口（例如协议转换暂时关闭、增强 helper 换端口）：
    // 会话收尾后凭据要回到仍在监听的常驻端口，而不是指向已关闭的会话端口。
    let session_port = free_loopback_port();
    runtime.block_on(async {
        let session_hooks = DefaultLaunchHooks::default();
        session_hooks.start_helper(session_port).await.unwrap();
        session_hooks.shutdown_helper(session_port).await;
    });
    assert_eq!(
        resident_helper::resident_helper_port(),
        Some(port),
        "另一个端口的会话 helper 收尾也不能影响常驻实例"
    );
    let receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&receipt_path).unwrap()).unwrap();
    assert_eq!(
        receipt["port"],
        serde_json::json!(port),
        "会话 helper 收尾后听写凭据应回到常驻端口"
    );
    assert!(post_status(port).starts_with("HTTP/1.1 200"));

    runtime.block_on(concurrent_large_responses_wait_for_headers(port));
    assert_eq!(resident_helper::resident_helper_port(), Some(port));
    assert!(post_status(port).starts_with("HTTP/1.1 200"));

    // 端口被其它进程占用时 ensure 必须报错而不是假装成功。
    resident_helper::stop_resident_helper();
    assert_eq!(resident_helper::resident_helper_port(), None);
    assert!(!receipt_path.exists(), "常驻 helper 停止后应清理听写凭据");

    let occupied_port = free_loopback_port();
    let occupied = TcpListener::bind(("127.0.0.1", occupied_port)).unwrap();
    assert!(
        resident_helper::ensure_resident_helper(occupied_port).is_err(),
        "端口被占用时应返回错误"
    );
    assert_eq!(resident_helper::resident_helper_port(), None);
    drop(occupied);

    // 占用解除后可以正常再起，确认失败路径没有卡住状态。
    resident_helper::ensure_resident_helper(occupied_port).unwrap();
    assert_eq!(resident_helper::resident_helper_port(), Some(occupied_port));
    resident_helper::stop_resident_helper();
    assert_eq!(resident_helper::resident_helper_port(), None);
    TcpListener::bind(("127.0.0.1", occupied_port)).unwrap();

    // #3625：模拟更新时端口被旧实例一直占到同步重试结束。不能假报就绪，释放后应自动恢复。
    let old = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let delayed_port = old.local_addr().unwrap().port();
    assert!(resident_helper::ensure_resident_helper_with_handover(delayed_port).is_err());
    assert_eq!(resident_helper::resident_helper_port(), None);
    drop(old);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while resident_helper::resident_helper_port().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(resident_helper::resident_helper_port(), Some(delayed_port));
    assert!(post_status(delayed_port).starts_with("HTTP/1.1 200"));
    resident_helper::stop_resident_helper();

    // 等待期间退出不能稍后复活旧端口。
    let occupied = TcpListener::bind(("127.0.0.1",0)).unwrap();
    let port = occupied.local_addr().unwrap().port();
    assert!(resident_helper::ensure_resident_helper_with_handover(port).is_err());
    resident_helper::stop_resident_helper();
    drop(occupied);
    std::thread::sleep(Duration::from_millis(650));
    assert_eq!(resident_helper::resident_helper_port(), None);
    TcpListener::bind(("127.0.0.1",port)).unwrap();
}

/// 测试不许碰用户的真实目录：main 之前进家目录沙箱（见 `codex_plus_core::test_sandbox`）。
#[ctor::ctor]
fn enter_test_sandbox() {
    codex_plus_core::test_sandbox::enter();
    // SAFETY: main 之前单线程设置。测试进程只监听回环，不读取外部指定的证书文件。
    unsafe {
        std::env::set_var("CODEX_PLUS_HELPER_BIND", "127.0.0.1");
        std::env::set_var("NO_PROXY", "localhost,127.0.0.1,::1");
        std::env::set_var("no_proxy", "localhost,127.0.0.1,::1");
        for key in ["CODEX_CA_CERTIFICATE", "SSL_CERT_FILE", "SSL_CERT_DIR"] {
            std::env::remove_var(key);
        }
    }
}
