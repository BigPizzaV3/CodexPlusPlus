//! 共享供应商模型数字指纹探测集成测试（全离线合成参考库 + 本地模拟上游）：
//! - 参考库分片下载、主备源回退、zstd 解压与 SHA-256 校验；
//! - Chat Completions / Responses / Anthropic Messages 协议多轮与单轮采样、离线打分与 token 统计；
//! - 401/403 立即熔断不浪费后续轮次、脱敏不泄露 API Key、不污染 Key 池冷却与测速。

use std::time::Instant;

use codex_plus_core::gateway::apply::{ProviderInput, create_provider};
use codex_plus_core::gateway::fingerprint::{
    FingerprintOptions, bank_status_at, fingerprint_provider_with_cache, refresh_bank_at,
};
use codex_plus_core::gateway::key_pool;
use codex_plus_core::gateway::speed;
use codex_plus_core::gateway::store::{GatewaySettings, GatewayStore};
use codex_plus_core::settings::{BackendSettings, RelayProtocol};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const KEY_SECRET: &str = "sk-fp-secret-0123456789abcdefghij-9876";

struct MockReply {
    status: u16,
    content_type: &'static str,
    extra_headers: Vec<(&'static str, &'static str)>,
    body: Vec<u8>,
}

fn text_reply(
    status: u16,
    content_type: &'static str,
    body: impl Into<String>,
) -> MockReply {
    MockReply {
        status,
        content_type,
        extra_headers: Vec::new(),
        body: body.into().into_bytes(),
    }
}

/// 构造最小但 100% 合法的 `lmfpd` `shared-detector-v2` 离线合成参考库（2 个模型）。
fn synthetic_bank_files() -> (Vec<u8>, Vec<u8>, String) {
    const HELLINGER: usize = 355;
    const ORDERED: usize = 74;
    const WIDTH: usize = HELLINGER + ORDERED;
    const POS_WIDTH: usize = HELLINGER + ORDERED + 102 + 220;

    let zeros = |n: usize| vec![0.0_f64; n];
    let ones = |n: usize| vec![1.0_f64; n];
    let pre = |sizes: &[usize]| -> Value {
        Value::Array(
            sizes
                .iter()
                .map(|&n| json!({ "mean": zeros(n), "scale": ones(n) }))
                .collect(),
        )
    };
    let feature_bank = |size: usize| -> Value {
        let mut c0 = zeros(size);
        let mut c1 = zeros(size);
        c0[0] = 1.0;
        c1[1] = 1.0;
        json!({
            "feature_mean": zeros(size),
            "feature_scale": ones(size),
            "nuisance_basis": [],
            "centroids": [c0, c1]
        })
    };

    let mut ref0 = zeros(WIDTH);
    let mut ref1 = zeros(WIDTH);
    ref0[0] = 1.0;
    ref1[1] = 1.0;

    let mut ordered_bank = feature_bank(ORDERED);
    ordered_bank["environment_centroids"] = json!([[zeros(ORDERED), zeros(ORDERED)]]);

    let header = json!({
        "schema": "shared-detector-v2",
        "bank_built_at": "2026-12-01T00:00:00Z",
        "base_sha256": "fixture-base-sha256",
        "source_reference_sha256": "fixture-ref-sha256",
        "model_ids": ["gpt-fixture-pro", "claude-fixture-sonnet"],
        "response_counts": [12.0, 12.0],
        "calibration": {
            "schema": "shared-confidence-v2",
            "method": "ranking-temperature",
            "calibration_run": "fixture-run",
            "tau": 1.0,
            "binding": {
                "base_sha256": "fixture-base-sha256",
                "reference_sha256": "fixture-ref-sha256",
                "model_ids": ["gpt-fixture-pro", "claude-fixture-sonnet"]
            }
        },
        "ranker": {
            "head_params": pre(&[HELLINGER, ORDERED]),
            "full_params": pre(&[HELLINGER, ORDERED]),
            "lda_weights": [zeros(WIDTH), zeros(WIDTH)],
            "lda_bias": [2.0, 0.2],
            "references": [[ref0], [ref1]],
            "bank": {
                "hellinger": feature_bank(HELLINGER),
                "ordered_blocks": ordered_bank
            },
            "blend": { "frequency": 0.5, "positional": 0.5 },
            "positional": {
                "params": pre(&[HELLINGER, ORDERED, 102, 220]),
                "weights": [zeros(POS_WIDTH), zeros(POS_WIDTH)],
                "bias": [1.5, 0.1]
            }
        }
    });

    let header_bytes = serde_json::to_vec(&header).unwrap();
    let mut detector = Vec::with_capacity(4 + header_bytes.len() + 4);
    detector.extend_from_slice(&(header_bytes.len() as u32).to_le_bytes());
    detector.extend_from_slice(&header_bytes);
    while detector.len() % 4 != 0 {
        detector.push(0);
    }

    let sha256 = {
        let digest = Sha256::digest(&detector);
        digest.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };

    let bundle = json!({
        "schema": "lmfpd-data-v1",
        "detector_schema": "shared-detector-v2",
        "built_at": "2026-12-01T00:00:00Z",
        "models": [
            {
                "id": "gpt-fixture-pro",
                "display_name": "GPT Fixture Pro",
                "family": "gpt",
                "family_name": "GPT",
                "response_count": 12
            },
            {
                "id": "claude-fixture-sonnet",
                "display_name": "Claude Fixture Sonnet",
                "family": "claude",
                "family_name": "Claude",
                "response_count": 12
            }
        ],
        "files": {
            "shared_detector.bin": {
                "sha256": sha256,
                "parts": ["part-0.zst"]
            }
        }
    });
    (serde_json::to_vec(&bundle).unwrap(), detector, sha256)
}

/// 生成模拟真实 LLM 随机取数特征的 1..=355 整数序列（真实 LLM 倾向避免相邻出现相近数字，满足 `small_step_share <= 0.05`）。
fn sample_integer_sequence(seed: u32) -> String {
    let mut state = seed.wrapping_mul(1664525).wrapping_add(1013904223);
    let mut prev: u32 = 42;
    let mut out = Vec::with_capacity(320);
    for _ in 0..320 {
        let mut next;
        loop {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            next = ((state >> 16) % 355) + 1;
            if next.abs_diff(prev) > 25 {
                break;
            }
        }
        prev = next;
        out.push(next.to_string());
    }
    out.join(", ")
}

async fn listen() -> (tokio::net::TcpListener, String) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    (listener, format!("http://{addr}"))
}

async fn serve_requests(listener: tokio::net::TcpListener, replies: Vec<MockReply>) -> Vec<String> {
    let mut paths = Vec::new();
    for reply in replies {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let (end, length) = loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0);
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                break (end + 4, length);
            }
        };
        while buffer.len() < end + length {
            let read = stream.read(&mut chunk).await.unwrap();
            buffer.extend_from_slice(&chunk[..read]);
        }
        let head = String::from_utf8_lossy(&buffer[..end]);
        let req_line = head.lines().next().unwrap_or_default().to_string();
        paths.push(req_line);

        let mut header = format!(
            "HTTP/1.1 {} OK\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n",
            reply.status,
            reply.content_type,
            reply.body.len()
        );
        for (name, value) in reply.extra_headers {
            header.push_str(&format!("{name}: {value}\r\n"));
        }
        header.push_str("\r\n");
        stream.write_all(header.as_bytes()).await.unwrap();
        stream.write_all(&reply.body).await.unwrap();
        let _ = stream.shutdown().await;
    }
    paths
}

fn setup_provider(
    name: &str,
    base_url: String,
    protocol: RelayProtocol,
    model: &str,
) -> (tempfile::TempDir, GatewayStore, String) {
    let temp = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(temp.path().join("gateway.json"));
    let input = ProviderInput {
        name: name.into(),
        base_url,
        protocol,
        keys: vec![KEY_SECRET.into()],
        model: model.into(),
        model_list: model.into(),
        proxy: Some("direct".into()),
        ..ProviderInput::default()
    };
    let (_, id) = create_provider(&store, &input, "custom", None).unwrap();
    (temp, store, id)
}

fn chat_sse(text: &str, model: &str, prompt_tokens: u64, completion_tokens: u64) -> String {
    let chunk = json!({
        "model": model,
        "choices": [{ "index": 0, "delta": { "content": text } }]
    });
    let stop = json!({
        "model": model,
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens }
    });
    format!("data: {chunk}\n\ndata: {stop}\n\ndata: [DONE]\n\n")
}

fn responses_sse(text: &str, model: &str) -> String {
    let delta = json!({ "type": "response.output_text.delta", "delta": text });
    let done = json!({
        "type": "response.completed",
        "response": {
            "status": "completed",
            "model": model,
            "usage": { "input_tokens": 110, "output_tokens": 620 }
        }
    });
    format!("data: {delta}\n\ndata: {done}\n\n")
}

fn anthropic_sse(text: &str, model: &str) -> String {
    let start = json!({
        "type": "message_start",
        "message": { "model": model, "usage": { "input_tokens": 95 } }
    });
    let delta = json!({
        "type": "content_block_delta",
        "delta": { "type": "text_delta", "text": text }
    });
    let end_delta = json!({
        "type": "message_delta",
        "usage": { "output_tokens": 580 }
    });
    let stop = json!({ "type": "message_stop" });
    format!("data: {start}\n\ndata: {delta}\n\ndata: {end_delta}\n\ndata: {stop}\n\n")
}

fn write_cache_dir(dir: &std::path::Path) {
    let (bundle, detector, _) = synthetic_bank_files();
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("unified_bank.json"), bundle).unwrap();
    std::fs::write(dir.join("shared_detector.bin"), detector).unwrap();
}

#[tokio::test]
async fn refresh_bank_falls_back_to_mirror_and_rejects_bad_sha256() {
    let (bundle, detector, expected_sha) = synthetic_bank_files();
    let compressed = zstd::stream::encode_all(detector.as_slice(), 1).unwrap();

    // 1. 主源返回 500，备源返回合法 bundle + zstd 分片，成功落盘。
    let (bad_listener, bad_base) = listen().await;
    let (ok_listener, ok_base) = listen().await;
    let bad_task = tokio::spawn(serve_requests(
        bad_listener,
        vec![text_reply(500, "text/plain", "upstream mirror down")],
    ));
    let ok_task = tokio::spawn(serve_requests(
        ok_listener,
        vec![
            MockReply {
                status: 200,
                content_type: "application/json",
                extra_headers: vec![],
                body: bundle.clone(),
            },
            MockReply {
                status: 200,
                content_type: "application/octet-stream",
                extra_headers: vec![],
                body: compressed,
            },
        ],
    ));

    let cache = tempfile::tempdir().unwrap();
    let status = refresh_bank_at(cache.path(), &[&bad_base, &ok_base])
        .await
        .expect("备源应成功下载并校验通过");
    assert!(status.ready);
    assert_eq!(status.model_count, 2);
    assert_eq!(status.built_at, "2026-12-01T00:00:00Z");
    assert_eq!(status.detector_sha256, expected_sha);
    assert_eq!(bank_status_at(cache.path()).model_count, 2);
    let _ = bad_task.await.unwrap();
    let _ = ok_task.await.unwrap();

    // 2. 分片被篡改（SHA-256 不匹配）：拒绝写入且报错。
    let mut tampered_detector = detector;
    tampered_detector[0] ^= 0xff;
    let tampered_zst = zstd::stream::encode_all(tampered_detector.as_slice(), 1).unwrap();
    let (tamper_listener, tamper_base) = listen().await;
    let tamper_task = tokio::spawn(serve_requests(
        tamper_listener,
        vec![
            MockReply {
                status: 200,
                content_type: "application/json",
                extra_headers: vec![],
                body: bundle,
            },
            MockReply {
                status: 200,
                content_type: "application/octet-stream",
                extra_headers: vec![],
                body: tampered_zst,
            },
        ],
    ));
    let clean_dir = tempfile::tempdir().unwrap();
    let err = refresh_bank_at(clean_dir.path(), &[&tamper_base])
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("SHA-256"), "unexpected err: {err:#}");
    assert!(!bank_status_at(clean_dir.path()).ready);
    let _ = tamper_task.await.unwrap();
}

#[tokio::test]
async fn fingerprint_chat_3_rounds_scores_and_redacts_key_and_keeps_pool_clean() {
    let cache = tempfile::tempdir().unwrap();
    write_cache_dir(cache.path());

    let (listener, base) = listen().await;
    let replies = (1..=3)
        .map(|round| {
            let mut r = text_reply(
                200,
                "text/event-stream",
                chat_sse(&sample_integer_sequence(round * 37), "gpt-fixture-pro", 100, 600),
            );
            r.extra_headers.push(("openai-model", "gpt-fixture-pro-2026"));
            r
        })
        .collect();
    let server = tokio::spawn(serve_requests(listener, replies));

    let (_dir, store, relay_id) = setup_provider(
        "fp-chat-provider",
        format!("{base}/v1"),
        RelayProtocol::ChatCompletions,
        "gpt-fixture-pro",
    );
    let gateway: GatewaySettings = store.load().unwrap();
    let report = fingerprint_provider_with_cache(
        &BackendSettings::default(),
        &gateway,
        &relay_id,
        "gpt-fixture-pro",
        FingerprintOptions {
            rounds: Some(3),
            ..Default::default()
        },
        cache.path(),
        &[],
    )
    .await
    .unwrap();

    let paths = server.await.unwrap();
    assert_eq!(paths.len(), 3);
    assert!(report.ok, "report failed: {:?}", report);
    assert_eq!(report.decision, "scored");
    assert_eq!(report.wire_api, "chat");
    assert_eq!(report.prediction, "gpt-fixture-pro");
    assert_eq!(report.used_outputs, 3);
    assert_eq!(report.rounds.len(), 3);
    assert!(report.rounds.iter().all(|r| r.accepted && r.parsed_numbers >= 292));
    assert_eq!(report.sequence_model_like, Some(true));
    assert_eq!(report.total_input_tokens, 300);
    assert_eq!(report.total_output_tokens, 1800);
    assert_eq!(report.key_tail, "9876");
    assert!(
        report
            .reported_models
            .iter()
            .any(|m| m.model == "gpt-fixture-pro-2026")
    );

    // 脱敏：序列化后的整份报告绝对不能出现 API Key 原文。
    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains(KEY_SECRET), "API Key 原文不应出现在报告中");

    // 零副作用：不污染 Key 池冷却 / 熔断 / 测速。
    let snapshot = key_pool::snapshot(Instant::now());
    assert!(snapshot.keys.iter().all(|k| k.relay_id != relay_id));
    assert!(snapshot.providers.iter().all(|p| p.relay_id != relay_id));
    assert!(speed::rank(&relay_id, "gpt-fixture-pro").is_none());
}

#[tokio::test]
async fn fingerprint_supports_responses_1_round_and_anthropic_protocol() {
    let cache = tempfile::tempdir().unwrap();
    write_cache_dir(cache.path());

    // 1. Responses 协议 1 轮快速模式（partial，无置信度）。
    let (resp_listener, resp_base) = listen().await;
    let resp_server = tokio::spawn(serve_requests(
        resp_listener,
        vec![text_reply(
            200,
            "text/event-stream",
            responses_sse(&sample_integer_sequence(91), "gpt-fixture-pro"),
        )],
    ));
    let (_d1, store1, id1) = setup_provider(
        "fp-responses-provider",
        format!("{resp_base}/v1"),
        RelayProtocol::Responses,
        "gpt-fixture-pro",
    );
    let report1 = fingerprint_provider_with_cache(
        &BackendSettings::default(),
        &store1.load().unwrap(),
        &id1,
        "gpt-fixture-pro",
        FingerprintOptions {
            rounds: Some(1),
            ..Default::default()
        },
        cache.path(),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(resp_server.await.unwrap().len(), 1);
    assert!(report1.ok);
    assert_eq!(report1.decision, "partial");
    assert_eq!(report1.wire_api, "responses");
    assert_eq!(report1.total_input_tokens, 110);
    assert_eq!(report1.total_output_tokens, 620);

    // 2. Anthropic Messages 协议转换采样。
    let (anth_listener, anth_base) = listen().await;
    let anth_server = tokio::spawn(serve_requests(
        anth_listener,
        vec![text_reply(
            200,
            "text/event-stream",
            anthropic_sse(&sample_integer_sequence(123), "claude-fixture-sonnet"),
        )],
    ));
    let (_d2, store2, id2) = setup_provider(
        "fp-anthropic-provider",
        format!("{anth_base}/v1"),
        RelayProtocol::AnthropicMessages,
        "claude-fixture-sonnet",
    );
    let report2 = fingerprint_provider_with_cache(
        &BackendSettings::default(),
        &store2.load().unwrap(),
        &id2,
        "claude-fixture-sonnet",
        FingerprintOptions {
            rounds: Some(1),
            ..Default::default()
        },
        cache.path(),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(anth_server.await.unwrap().len(), 1);
    assert!(report2.ok);
    assert_eq!(report2.wire_api, "anthropic");
    assert!(
        report2
            .reported_models
            .iter()
            .any(|m| m.model == "claude-fixture-sonnet")
    );
}

#[tokio::test]
async fn fingerprint_breaks_immediately_on_auth_error_and_requires_cache_when_auto_download_off() {
    let cache = tempfile::tempdir().unwrap();
    write_cache_dir(cache.path());

    // 1. 收到 401 时立即熔断，仅发 1 轮就停，不浪费后续 2 轮。
    let (listener, base) = listen().await;
    let server = tokio::spawn(serve_requests(
        listener,
        vec![text_reply(
            401,
            "application/json",
            r#"{"error":{"message":"invalid api key"}}"#,
        )],
    ));
    let (_dir, store, relay_id) = setup_provider(
        "fp-auth-fail-provider",
        format!("{base}/v1"),
        RelayProtocol::ChatCompletions,
        "gpt-fixture-pro",
    );
    let report = fingerprint_provider_with_cache(
        &BackendSettings::default(),
        &store.load().unwrap(),
        &relay_id,
        "gpt-fixture-pro",
        FingerprintOptions {
            rounds: Some(3),
            ..Default::default()
        },
        cache.path(),
        &[],
    )
    .await
    .unwrap();

    assert_eq!(server.await.unwrap().len(), 1, "遇到 401 应立即熔断，只发 1 次请求");
    assert!(!report.ok);
    assert_eq!(report.category, "auth");
    assert_eq!(report.rounds.len(), 1);
    assert!(!report.stopped.is_empty());
    assert_eq!(report.key_tail, "9876");

    // 2. 未缓存且 auto_download = false 时直接提示先下载参考库。
    let empty_cache = tempfile::tempdir().unwrap();
    let err = fingerprint_provider_with_cache(
        &BackendSettings::default(),
        &store.load().unwrap(),
        &relay_id,
        "gpt-fixture-pro",
        FingerprintOptions {
            auto_download: false,
            ..Default::default()
        },
        empty_cache.path(),
        &[],
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("尚未下载指纹参考库"));
}
