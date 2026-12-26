//! 生图 MCP（issue #3564）：条目内容、启动参数、本地服务身份的选择、参数校验，
//! 以及接本地模拟服务的完整调用（落盘、预览、按链接下载、出错提示）。

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use codex_plus_core::gateway::store::{AgentBinding, GatewaySettings};
use codex_plus_core::image_mcp::{
    self, GatewayEndpoint, ImageMcpServer, MCP_FLAG, SERVER_ID, TOOL_NAME,
};
use codex_plus_core::mcp_config::parse_mcp_toml_body;
use codex_plus_core::tools::ToolId;
use serde_json::{Value, json};
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "cpx-gw-claude-test-token";

fn local_client() -> reqwest::Client {
    // 本地模拟服务不能经系统代理。
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn png(width: u32, height: u32, noisy: bool) -> Vec<u8> {
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        if noisy {
            // 伪随机噪点：PNG 压不小，用来触发预览缩图。
            let v = (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503)).wrapping_mul(2_246_822_519);
            image::Rgb([(v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8])
        } else {
            image::Rgb([200, 30, 30])
        }
    });
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn server_for(mock: &MockServer, dir: &Path) -> ImageMcpServer {
    ImageMcpServer::with_endpoint(
        GatewayEndpoint { base_url: format!("{}/gw/claude", mock.uri()), token: TOKEN.to_string(), agent: ToolId::Claude },
        local_client(),
        dir.to_path_buf(),
    )
}

async fn call(server: &ImageMcpServer, arguments: Value) -> Value {
    server
        .handle_request(json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": TOOL_NAME, "arguments": arguments },
        }))
        .await
        .unwrap()
}

fn text_of(response: &Value) -> &str {
    response.pointer("/result/content/0/text").and_then(Value::as_str).unwrap()
}

fn is_error(response: &Value) -> bool {
    response.pointer("/result/isError") == Some(&Value::Bool(true))
}

fn saved_paths(text: &str) -> Vec<PathBuf> {
    text.lines().filter_map(|line| line.strip_prefix("- ")).map(PathBuf::from).collect()
}

fn binding(token: &str) -> AgentBinding {
    AgentBinding { enabled: true, token: token.to_string(), ..AgentBinding::default() }
}

#[test]
fn entry_points_at_this_program_state_dir_and_agent() {
    let executable = Path::new("/Applications/Codex++.app/Contents/MacOS/CodexPlusPlus");
    let state = Path::new("/Users/me/.codex-session-delete");
    let claude = image_mcp::mcp_toml_body(executable, state, &ToolId::Claude).unwrap();
    let form = parse_mcp_toml_body(&claude).unwrap();
    assert_eq!(form.command, executable.to_string_lossy());
    assert_eq!(form.args, [MCP_FLAG, "--state-dir", "/Users/me/.codex-session-delete", "--agent", "claude"]);
    // 条目里没有任何凭据。
    assert!(form.env.is_empty() && form.bearer_token.is_empty());
    assert!(!claude.contains("tool_timeout_sec"));
    assert!(image_mcp::entry_is_current(&claude, executable, state, &ToolId::Claude));
    assert!(!image_mcp::entry_is_current(&claude, Path::new("/old/CodexPlusPlus"), state, &ToolId::Claude));
    assert!(!image_mcp::entry_is_current(&claude, executable, state, &ToolId::Grok));
    assert!(!image_mcp::entry_is_current("not toml [", executable, state, &ToolId::Claude));

    // Grok 沿用 Codex 规范，默认 60 秒工具超时不够生图用。
    let grok = image_mcp::mcp_toml_body(executable, state, &ToolId::Grok).unwrap();
    assert!(grok.contains("tool_timeout_sec = 600"));
    assert!(grok.contains("\"grok\""));
    assert_eq!(SERVER_ID, "codex_plus_image");
}

#[test]
fn launch_arguments_are_validated() {
    let args = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
    // 必须是真正的绝对路径：Windows 上 `/tmp/state` 没有盘符，`Path::is_absolute()` 为假。
    let state = std::env::temp_dir().join("cpx-state");
    let state_text = state.to_string_lossy().into_owned();
    let argv = args(&["--agent", "grok", "--state-dir", state_text.as_str()]);
    let parsed = image_mcp::parse_args(&argv).unwrap();
    assert_eq!(parsed.agent, ToolId::Grok);
    assert_eq!(parsed.state_dir, state);
    assert_eq!(image_mcp::parse_args(&[]).unwrap().agent, ToolId::Claude);
    for bad in [
        &["--state-dir"][..],
        &["--state-dir", "relative"],
        &["--agent", "../x"],
        &["--agent", ""],
        &["--other", "x"],
        &["--agent", "claude", "--agent", "grok"],
    ] {
        assert!(image_mcp::parse_args(&args(bad)).is_err(), "{bad:?}");
    }
}

#[test]
fn endpoint_prefers_own_binding_then_borrows_an_enabled_one() {
    let mut gateway = GatewaySettings::default();
    let error = image_mcp::resolve_endpoint(&gateway, &ToolId::Claude, 15721).unwrap_err();
    assert!(format!("{error:#}").contains("本地服务模式还没有开启"));

    // Claude Code 直连（没开本地服务模式）：借 Codex 的身份。
    gateway.bindings.insert("claude".into(), AgentBinding { enabled: false, ..binding("cpx-gw-claude-off") });
    gateway.bindings.insert("codex".into(), binding("cpx-gw-codex-1"));
    let borrowed = image_mcp::resolve_endpoint(&gateway, &ToolId::Claude, 15721).unwrap();
    assert_eq!(borrowed.agent, ToolId::Codex);
    assert_eq!(borrowed.token, "cpx-gw-codex-1");
    assert_eq!(borrowed.base_url, "http://127.0.0.1:15721/gw/codex");

    // 自己开着就用自己的。
    gateway.bindings.insert("claude".into(), binding("cpx-gw-claude-1"));
    let own = image_mcp::resolve_endpoint(&gateway, &ToolId::Claude, 15721).unwrap();
    assert_eq!((own.agent, own.token.as_str()), (ToolId::Claude, "cpx-gw-claude-1"));

    // 开着但还没签发 token 的不算。
    gateway.bindings.insert("grok".into(), binding(""));
    let grok = image_mcp::resolve_endpoint(&gateway, &ToolId::Grok, 1).unwrap();
    assert_eq!(grok.agent, ToolId::Claude);
}

#[test]
fn tool_arguments_are_validated() {
    let args = image_mcp::parse_generate_args(&json!({
        "prompt": "  一只橘猫  ", "size": "1536x1024", "model": "qwen-image", "n": 2,
        "output_dir": "assets/img", "file_name": "cat/../橘猫.png",
    }))
    .unwrap();
    assert_eq!(args.prompt, "一只橘猫");
    assert_eq!(args.size.as_deref(), Some("1536x1024"));
    assert_eq!(args.n, 2);
    assert_eq!(args.file_name.as_deref(), Some("橘猫"));
    assert_eq!(args.output_dir, Some(PathBuf::from("assets/img")));
    assert_eq!(
        image_mcp::request_body(&args),
        json!({ "model": "qwen-image", "prompt": "一只橘猫", "size": "1536x1024", "n": 2 })
    );

    // 没写模型时带 Codex 内置生图的模型名，n=1 不写。
    let minimal = image_mcp::parse_generate_args(&json!({ "prompt": "logo" })).unwrap();
    assert_eq!(image_mcp::request_body(&minimal), json!({ "model": "gpt-image-2", "prompt": "logo" }));

    for bad in [
        json!({}),
        json!({ "prompt": "  " }),
        json!({ "prompt": "x", "n": 0 }),
        json!({ "prompt": "x", "n": 5 }),
        json!({ "prompt": "x", "size": "big size" }),
        json!({ "prompt": "x", "quality": "high" }),
        json!({ "prompt": 3 }),
        json!("prompt"),
    ] {
        assert!(image_mcp::parse_generate_args(&bad).is_err(), "{bad}");
    }
}

#[test]
fn image_formats_are_sniffed() {
    assert_eq!(image_mcp::sniff_image(&png(1, 1, false)), Some(("image/png", "png")));
    assert_eq!(image_mcp::sniff_image(&[0xFF, 0xD8, 0xFF, 0xE0]), Some(("image/jpeg", "jpg")));
    assert_eq!(image_mcp::sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some(("image/webp", "webp")));
    assert_eq!(image_mcp::sniff_image(b"{\"error\":1}"), None);
}

#[tokio::test]
async fn generates_through_the_gateway_and_saves_the_image() {
    let mock = MockServer::start().await;
    let image = png(4, 3, false);
    Mock::given(method("POST"))
        .and(path("/gw/claude/v1/images/generations"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .and(body_json(json!({ "model": "gpt-image-2", "prompt": "红色方块", "size": "1024x1024" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created": 1, "data": [{ "b64_json": b64(&image), "revised_prompt": "a red square" }],
        })))
        .expect(1)
        .mount(&mock)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let server = server_for(&mock, dir.path());

    let listed = server
        .handle_request(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .await
        .unwrap();
    assert_eq!(listed.pointer("/result/tools/0/name").and_then(Value::as_str), Some(TOOL_NAME));
    assert_eq!(listed.pointer("/result/tools/0/inputSchema/required/0").and_then(Value::as_str), Some("prompt"));

    let response = call(&server, json!({ "prompt": "红色方块", "size": "1024x1024", "file_name": "square" })).await;
    assert!(!is_error(&response), "{response}");
    let text = text_of(&response);
    assert!(text.contains("已生成 1 张图片"), "{text}");
    assert!(text.contains("a red square"));
    let paths = saved_paths(text);
    assert_eq!(paths, [dir.path().join("square.png")]);
    assert_eq!(std::fs::read(&paths[0]).unwrap(), image);
    // 小图原样附上预览。
    assert_eq!(response.pointer("/result/content/1/type").and_then(Value::as_str), Some("image"));
    assert_eq!(response.pointer("/result/content/1/mimeType").and_then(Value::as_str), Some("image/png"));
    assert_eq!(response.pointer("/result/content/1/data").and_then(Value::as_str), Some(b64(&image).as_str()));

    // 再生成一次同名的：不覆盖，另存为 square-2.png；相对目录按工作目录解析。
    let mock_again = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/gw/claude/v1/images/generations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [{ "b64_json": b64(&image) }] })))
        .mount(&mock_again)
        .await;
    let server = server_for(&mock_again, dir.path());
    let again = call(&server, json!({ "prompt": "红色方块", "file_name": "square" })).await;
    assert_eq!(saved_paths(text_of(&again)), [dir.path().join("square-2.png")]);
    let nested = call(&server, json!({ "prompt": "红色方块", "output_dir": "assets/gen" })).await;
    let nested_paths = saved_paths(text_of(&nested));
    assert_eq!(nested_paths.len(), 1);
    assert!(nested_paths[0].starts_with(dir.path().join("assets/gen")));
    assert!(nested_paths[0].file_name().unwrap().to_string_lossy().starts_with("image-"));
}

#[tokio::test]
async fn downloads_url_results_and_shrinks_large_previews() {
    let mock = MockServer::start().await;
    let large = png(900, 900, true);
    assert!(large.len() > 256 * 1024, "测试图应当足够大：{}", large.len());
    let small = png(2, 2, false);
    Mock::given(method("GET"))
        .and(path("/files/large.png"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(large.clone()))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/gw/claude/v1/images/generations"))
        .and(body_json(json!({ "model": "gpt-image-2", "prompt": "两张图", "n": 2 })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                { "url": format!("{}/files/large.png", mock.uri()) },
                { "b64_json": format!("data:image/png;base64,{}", b64(&small)) },
            ],
        })))
        .mount(&mock)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let server = server_for(&mock, dir.path());
    let response = call(&server, json!({ "prompt": "两张图", "n": 2, "file_name": "pair" })).await;
    assert!(!is_error(&response), "{response}");
    let paths = saved_paths(text_of(&response));
    assert_eq!(paths, [dir.path().join("pair-1.png"), dir.path().join("pair-2.png")]);
    // 文件是原图，预览才缩。
    assert_eq!(std::fs::read(&paths[0]).unwrap(), large);
    assert_eq!(std::fs::read(&paths[1]).unwrap(), small);
    assert_eq!(response.pointer("/result/content/1/mimeType").and_then(Value::as_str), Some("image/jpeg"));
    let preview = response.pointer("/result/content/1/data").and_then(Value::as_str).unwrap();
    assert!(preview.len() < b64(&large).len());
    assert_eq!(response.pointer("/result/content/2/mimeType").and_then(Value::as_str), Some("image/png"));
}

#[tokio::test]
async fn truncated_images_fail_before_saving_or_previewing_any_result() {
    let image = png(4, 3, false);
    for len in [8, 48] {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{ "b64_json": b64(&image) }, { "b64_json": b64(&image[..len]) }]
            })))
            .mount(&mock)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let response = call(
            &server_for(&mock, dir.path()),
            json!({ "prompt": "x", "n": 2 }),
        )
        .await;
        assert!(is_error(&response));
        assert!(text_of(&response).contains("不完整"));
        assert_eq!(response["result"]["content"].as_array().unwrap().len(), 1);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn gateway_errors_are_reported_to_the_agent() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/gw/claude/v1/images/generations"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "type": "error",
            "error": { "type": "invalid_request_error", "message": "Codex++ 本地服务里这个 Agent 的生图已关闭" },
        })))
        .mount(&mock)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let server = server_for(&mock, dir.path());
    let response = call(&server, json!({ "prompt": "x" })).await;
    assert!(is_error(&response));
    assert!(text_of(&response).contains("HTTP 400"), "{response}");
    assert!(text_of(&response).contains("生图已关闭"));

    // 答复里不是图片。
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/gw/claude/v1/images/generations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [{ "b64_json": b64(b"<html>") }] })))
        .mount(&mock)
        .await;
    let response = call(&server_for(&mock, dir.path()), json!({ "prompt": "x" })).await;
    assert!(is_error(&response));
    assert!(text_of(&response).contains("不是可识别的图片"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "失败时不留文件");

    // 未知工具、参数错误都走 isError，不打本地服务。
    let unknown = server
        .handle_request(json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": { "name": "nope", "arguments": {} } }))
        .await
        .unwrap();
    assert!(is_error(&unknown));
    assert!(is_error(&call(&server, json!({ "prompt": "" })).await));

    // 连不上本地服务。
    let closed = ImageMcpServer::with_endpoint(
        GatewayEndpoint { base_url: "http://127.0.0.1:9/gw/claude".into(), token: TOKEN.into(), agent: ToolId::Claude },
        local_client(),
        dir.path().to_path_buf(),
    );
    let response = call(&closed, json!({ "prompt": "x" })).await;
    assert!(is_error(&response));
    assert!(text_of(&response).contains("连不上 Codex++ 本地服务"), "{response}");
}

#[tokio::test]
async fn cancellation_stops_waiting_generation_and_download_by_request_id() {
    use std::time::Duration;
    for downloading in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mock = MockServer::start().await;
        let server = server_for(&mock, dir.path());
        let image = png(1, 1, false);
        let post = Mock::given(method("POST"))
            .and(body_json(json!({ "model": "gpt-image-2", "prompt": "wait" })));
        let delay = Duration::from_secs(10);
        let waiting = if downloading {
            post.respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{ "url": format!("{}/pending.png", mock.uri()) }]
            }))).mount(&mock).await;
            Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_bytes(image.clone()).set_delay(delay))
        } else {
            post.respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{ "b64_json": b64(&image) }]
            })).set_delay(delay))
        };
        let guard = waiting.expect(1).mount_as_scoped(&mock).await;
        Mock::given(method("POST"))
            .and(body_json(json!({ "model": "gpt-image-2", "prompt": "ready" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [{ "b64_json": b64(&image) }] })))
            .mount(&mock)
            .await;
        let request = |id: Value, prompt: &str| json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": TOOL_NAME, "arguments": { "prompt": prompt, "file_name": prompt } },
        });
        let pending = server.handle_request(request(json!(17), "wait"));
        tokio::pin!(pending);
        tokio::select! {
            _ = &mut pending => panic!("调用应仍在等待"),
            result = tokio::time::timeout(Duration::from_secs(3), guard.wait_until_satisfied()) => result.unwrap(),
        }
        let duplicate = server.handle_request(request(json!(17), "ready")).await.unwrap();
        assert_eq!(duplicate["error"]["code"], -32600);
        let cancel = json!({ "jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":17} });
        assert!(server.handle_request(cancel).await.is_none());
        let next = server.handle_request(request(json!(17), "ready"));
        let (cancelled, next) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(pending, next) }).await.unwrap();
        assert!(cancelled.is_none());
        assert!(!is_error(&next.unwrap()));
        assert_eq!(std::fs::read(dir.path().join("ready.png")).unwrap(), image);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn partial_batch_reports_completed_paths_and_removes_staging_files() {
    let dir = tempfile::tempdir().unwrap();
    let image = image_mcp::GeneratedImage {
        bytes: png(1, 1, false), mime: "image/png", extension: "png", revised_prompt: None,
    };
    // 第二张在发布阶段触发文件系统错误，第一张及调用前已有的文件均应保留。
    std::fs::write(dir.path().join("pair-1.png"), b"original").unwrap();
    let invalid = image_mcp::GeneratedImage { extension: "bad/path", ..image.clone() };
    let error = image_mcp::save_images(&[image.clone(), invalid], dir.path(), Some("pair")).unwrap_err();
    let completed = dir.path().join("pair-1-2.png");
    assert_eq!(saved_paths(&format!("{error:#}")), [completed.clone()]);
    assert_eq!(std::fs::read(completed).unwrap(), image.bytes);
    assert_eq!(std::fs::read(dir.path().join("pair-1.png")).unwrap(), b"original");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn protocol_basics() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockServer::start().await;
    let server = server_for(&mock, dir.path());
    let init = server
        .handle_request(json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } }))
        .await
        .unwrap();
    assert_eq!(init.pointer("/result/protocolVersion").and_then(Value::as_str), Some("2025-06-18"));
    assert_eq!(init.pointer("/result/serverInfo/name").and_then(Value::as_str), Some("codex-plus-image"));
    assert!(server.handle_request(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await.is_none());
    let missing = server.handle_request(json!({ "jsonrpc": "2.0", "id": 1, "method": "nope" })).await.unwrap();
    assert_eq!(missing.pointer("/error/code").and_then(Value::as_i64), Some(-32601));
}

#[test]
fn aspect_ratio_and_configured_output_dir_work() {
    let args = codex_plus_core::image_mcp::parse_generate_args(&json!({
        "prompt": "mountains at dusk",
        "size": "2K",
        "aspect_ratio": "16:9",
    }))
    .unwrap();
    let body = codex_plus_core::image_mcp::request_body(&args);
    assert_eq!(body["size"], "2K");
    assert_eq!(body["aspect_ratio"], "16:9");

    assert!(codex_plus_core::image_mcp::parse_generate_args(&json!({ "prompt": "x", "aspect_ratio": "bad ratio" })).is_err());

    let mut gateway = GatewaySettings::default();
    assert_eq!(
        codex_plus_core::image_mcp::configured_output_dir(&gateway),
        codex_plus_core::image_mcp::default_output_dir()
    );
    gateway.image_config.output_dir = "/tmp/custom-codex-images".into();
    assert_eq!(
        codex_plus_core::image_mcp::configured_output_dir(&gateway),
        std::path::PathBuf::from("/tmp/custom-codex-images")
    );
}
