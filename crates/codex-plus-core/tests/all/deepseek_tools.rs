//! DeepSeek 工具 MCP：设置文件、MCP 条目、参数校验、结果排版，以及接本地模拟接口的完整调用。

use std::path::Path;

use codex_plus_core::deepseek_tools::{
    self, DeepseekToolsConfig, DeepseekToolsServer, FETCH_TOOL, FetchArgs, FetchResponse, SEARCH_TOOL,
    SearchRequest, SearchResponse, SearchResult,
};
use serde_json::{Value, json};
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "sk-test-0123456789abcdef";

fn local_client() -> reqwest::Client {
    // 本地模拟服务不能经系统代理。
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn server_with(state: &Path, base_url: &str) -> DeepseekToolsServer {
    DeepseekToolsServer::with_client(state.to_path_buf(), base_url, local_client())
}

fn save_key(state: &Path, search: bool, fetch: bool) {
    deepseek_tools::save_config(
        state,
        &DeepseekToolsConfig { api_key: KEY.to_string(), search, fetch },
    )
    .unwrap();
}

async fn call(server: &DeepseekToolsServer, name: &str, arguments: Value) -> Value {
    server
        .handle_request(json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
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

#[test]
fn config_defaults_and_round_trip_without_exposing_key() {
    let state = tempfile::tempdir().unwrap();
    let config = deepseek_tools::load_config(state.path()).unwrap();
    assert_eq!(config, DeepseekToolsConfig::default());
    assert!(config.search && config.fetch);
    assert!(!config.view().configured);

    let saved = deepseek_tools::update_config(state.path(), Some(&format!("  {KEY}\n")), None, Some(false)).unwrap();
    assert_eq!(saved.api_key, KEY);
    assert!(saved.search);
    assert!(!saved.fetch);
    let view = saved.view();
    assert!(view.configured);
    assert_eq!(view.key_hint, "••••cdef");
    // 给界面的视图里没有 Key 本身。
    assert!(!serde_json::to_string(&view).unwrap().contains(KEY));

    // Key 为 None 时不变，Some("") 时清除。
    let kept = deepseek_tools::update_config(state.path(), None, Some(false), None).unwrap();
    assert_eq!(kept.api_key, KEY);
    assert!(!kept.search);
    let cleared = deepseek_tools::update_config(state.path(), Some(""), None, None).unwrap();
    assert!(cleared.api_key.is_empty());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(deepseek_tools::config_path(state.path())).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn config_rejects_control_characters_in_key() {
    let state = tempfile::tempdir().unwrap();
    assert!(deepseek_tools::update_config(state.path(), Some("sk-a\u{7}b"), None, None).is_err());
}

#[test]
fn mcp_entry_has_launch_args_but_no_key() {
    let state = tempfile::tempdir().unwrap();
    save_key(state.path(), true, true);
    let executable = state.path().join("Codex++ app").join("CodexPlusPlus");
    let body = deepseek_tools::mcp_toml_body(&executable, state.path()).unwrap();
    assert!(body.contains("command = "));
    assert!(body.contains(deepseek_tools::MCP_FLAG));
    assert!(body.contains("--state-dir"));
    assert!(!body.contains(KEY));
    assert!(deepseek_tools::entry_is_current(&body, &executable, state.path()));
    // 应用挪了位置、换了状态目录、或者是别的服务，都算不是当前条目。
    assert!(!deepseek_tools::entry_is_current(&body, &state.path().join("elsewhere"), state.path()));
    assert!(!deepseek_tools::entry_is_current(&body, &executable, &state.path().join("other")));
    assert!(!deepseek_tools::entry_is_current("command = \"npx\"\nargs = [\"-y\", \"x\"]\n", &executable, state.path()));
    // 停用状态（enabled = false）的条目仍然认得出来。
    assert!(deepseek_tools::entry_is_current(&format!("enabled = false\n{body}"), &executable, state.path()));
}

#[test]
fn state_dir_argument_must_be_absolute() {
    use std::ffi::OsString;
    let dir = tempfile::tempdir().unwrap();
    let ok = [OsString::from("--state-dir"), dir.path().as_os_str().to_owned()];
    assert_eq!(deepseek_tools::state_dir_from_args(&ok).unwrap(), dir.path());
    for args in [vec!["--state-dir"], vec!["--state-dir", "relative"], vec!["--key", "x"]] {
        let args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
        assert!(deepseek_tools::state_dir_from_args(&args).is_err());
    }
}

#[test]
fn search_args_follow_api_limits() {
    let request = deepseek_tools::parse_search_args(&json!({ "query": "  DeepSeek V4 " })).unwrap();
    assert_eq!(request, SearchRequest { query: "DeepSeek V4".into(), count: 10, ori_question: None, need_content: false });
    let request = deepseek_tools::parse_search_args(&json!({
        "query": "rust site:github.com", "count": 50, "need_content": true, "ori_question": "问".repeat(200),
    }))
    .unwrap();
    assert_eq!(request.count, 50);
    assert!(request.need_content);
    assert_eq!(request.ori_question.unwrap().chars().count(), 128);

    for bad in [
        json!({}),
        json!({ "query": "   " }),
        json!({ "query": "字".repeat(129) }),
        json!({ "query": "x", "count": 0 }),
        json!({ "query": "x", "count": 51 }),
        json!({ "query": "x", "count": "5" }),
        json!({ "query": "x", "need_content": "yes" }),
    ] {
        assert!(deepseek_tools::parse_search_args(&bad).is_err(), "{bad}");
    }
    // 128 个汉字刚好可以。
    assert!(deepseek_tools::parse_search_args(&json!({ "query": "字".repeat(128) })).is_ok());
}

#[test]
fn fetch_args_only_accept_public_http_urls() {
    let args = deepseek_tools::parse_fetch_args(&json!({ "url": "https://example.com/a?b=1" })).unwrap();
    assert_eq!(args, FetchArgs { url: "https://example.com/a?b=1".into(), max_length: 20_000, start_index: 0 });
    let args = deepseek_tools::parse_fetch_args(&json!({ "url": "http://example.com", "max_length": 1000, "start_index": 5 })).unwrap();
    assert_eq!((args.max_length, args.start_index), (1000, 5));
    for bad in [
        json!({}),
        json!({ "url": "example.com" }),
        json!({ "url": "file:///etc/passwd" }),
        json!({ "url": "ftp://example.com" }),
        json!({ "url": "https://user:pass@example.com" }),
        json!({ "url": format!("https://example.com/{}", "a".repeat(8200)) }),
        json!({ "url": "https://example.com", "max_length": 10 }),
        json!({ "url": "https://example.com", "start_index": -1 }),
    ] {
        assert!(deepseek_tools::parse_fetch_args(&bad).is_err(), "{bad}");
    }
}

#[test]
fn search_results_are_formatted_for_the_model() {
    let request = SearchRequest { query: "DeepSeek".into(), count: 2, ori_question: None, need_content: false };
    let response = SearchResponse {
        results: vec![
            SearchResult {
                rerank_score: Some(2.4),
                title: "DeepSeek V4 发布".into(),
                url: "https://example.com/v4".into(),
                snippet: "短摘要".into(),
                summary: "长摘要第一行\n第二行".into(),
                content: "正文不该出现".into(),
                site_name: Some("示例新闻".into()),
                date: Some("2026-06-01T00:00:00+00:00".into()),
                authority: Some(3),
            },
            SearchResult { title: String::new(), url: "https://example.com/x".into(), snippet: "只有短摘要".into(), authority: Some(-1), ..Default::default() },
        ],
    };
    let text = deepseek_tools::format_search(&request, &response);
    assert!(text.contains("共 2 条结果"));
    assert!(text.contains("1. DeepSeek V4 发布\n   https://example.com/v4"));
    assert!(text.contains("示例新闻 · 2026-06-01 · 权威度 3/4 · 相关度 2.4/3"));
    assert!(text.contains("长摘要第一行\n   第二行"));
    assert!(!text.contains("正文不该出现"));
    assert!(text.contains("2. （无标题）"));
    assert!(text.contains("只有短摘要"));
    assert!(!text.contains("权威度 -1"));

    let empty = deepseek_tools::format_search(&request, &SearchResponse::default());
    assert!(empty.contains("没有搜到结果"));
}

#[test]
fn long_pages_are_paged_by_start_index() {
    let response = FetchResponse { title: "标题".into(), content: "字".repeat(2500) };
    let first = deepseek_tools::format_fetch(&FetchArgs { url: "https://e.com".into(), max_length: 1000, start_index: 0 }, &response);
    assert!(first.starts_with("# 标题\n来源：https://e.com"));
    assert!(first.contains("正文共 2500 字，这里是第 0–1000 字"));
    assert!(first.contains("start_index=1000"));
    let last = deepseek_tools::format_fetch(&FetchArgs { url: "https://e.com".into(), max_length: 1000, start_index: 2000 }, &response);
    assert_eq!(last.matches('字').count(), 500);
    assert!(!last.contains("start_index="));
    let beyond = deepseek_tools::format_fetch(&FetchArgs { url: "https://e.com".into(), max_length: 1000, start_index: 3000 }, &response);
    assert!(beyond.contains("没有更多内容"));
}

#[tokio::test]
async fn tools_list_follows_enabled_capabilities() {
    let state = tempfile::tempdir().unwrap();
    let server = server_with(state.path(), "http://127.0.0.1:9");
    let init = server
        .handle_request(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } }))
        .await
        .unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert!(init["result"]["instructions"].as_str().unwrap().contains("deepseek_search"));
    // 通知不回。
    assert!(server.handle_request(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await.is_none());

    let names = |response: Value| -> Vec<String> {
        response["result"]["tools"].as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap().to_string()).collect()
    };
    let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
    // 还没有设置文件：两项默认都开放，Key 留到调用时再提示。
    assert_eq!(names(server.handle_request(list.clone()).await.unwrap()), [SEARCH_TOOL, FETCH_TOOL]);
    save_key(state.path(), true, false);
    assert_eq!(names(server.handle_request(list.clone()).await.unwrap()), [SEARCH_TOOL]);
    save_key(state.path(), false, false);
    assert!(names(server.handle_request(list).await.unwrap()).is_empty());

    let closed = call(&server, SEARCH_TOOL, json!({ "query": "x" })).await;
    assert!(is_error(&closed));
    assert!(text_of(&closed).contains("已在 Codex++ 里关闭"));
    let unknown = server
        .handle_request(json!({ "jsonrpc": "2.0", "id": 3, "method": "nope" }))
        .await
        .unwrap();
    assert_eq!(unknown["error"]["code"], -32601);
}

#[tokio::test]
async fn missing_key_is_reported_without_calling_the_api() {
    let state = tempfile::tempdir().unwrap();
    let mock = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).expect(0).mount(&mock).await;
    let server = server_with(state.path(), &mock.uri());
    let response = call(&server, SEARCH_TOOL, json!({ "query": "x" })).await;
    assert!(is_error(&response));
    assert!(text_of(&response).contains("还没有设置 DeepSeek Key"));
    // 参数错误先于 Key 检查。
    let response = call(&server, FETCH_TOOL, json!({ "url": "notaurl" })).await;
    assert!(text_of(&response).contains("url 不是有效的网址"));
}

#[tokio::test]
async fn search_and_fetch_call_the_deepseek_api() {
    let state = tempfile::tempdir().unwrap();
    save_key(state.path(), true, true);
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/tools/search"))
        .and(header("authorization", format!("Bearer {KEY}").as_str()))
        .and(body_json(json!({ "query": "DeepSeek 发布", "count": 3, "need_content": false })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [{
                "rerank_score": 2.1, "title": "发布公告", "url": "https://example.com/news",
                "snippet": "s", "summary": "模型发布了", "content": "", "site_name": null,
                "site_icon": null, "date": null, "authority": 4, "extra_field": true
            }]
        })))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/tools/fetch"))
        .and(header("authorization", format!("Bearer {KEY}").as_str()))
        .and(body_json(json!({ "url": "https://example.com/news" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "title": "发布公告", "content": "# 发布公告\n\n正文。" })))
        .expect(1)
        .mount(&mock)
        .await;
    let server = server_with(state.path(), &mock.uri());

    let search = call(&server, SEARCH_TOOL, json!({ "query": "DeepSeek 发布", "count": 3 })).await;
    assert!(!is_error(&search), "{search}");
    assert!(text_of(&search).contains("1. 发布公告\n   https://example.com/news"));
    assert!(text_of(&search).contains("模型发布了"));

    let fetch = call(&server, FETCH_TOOL, json!({ "url": "https://example.com/news" })).await;
    assert!(!is_error(&fetch), "{fetch}");
    assert!(text_of(&fetch).contains("正文。"));
    assert_eq!(fetch["id"], 7);
}

#[tokio::test]
async fn api_errors_become_tool_errors_without_the_key() {
    let state = tempfile::tempdir().unwrap();
    save_key(state.path(), true, true);
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/tools/search"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": { "message": format!("Authentication Fails, your api key: {KEY} is invalid"), "type": "authentication_error", "param": null, "code": "invalid_request_error" }
        })))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/tools/fetch"))
        .respond_with(ResponseTemplate::new(402).set_body_string("not json"))
        .mount(&mock)
        .await;
    let server = server_with(state.path(), &mock.uri());

    let search = call(&server, SEARCH_TOOL, json!({ "query": "x" })).await;
    assert!(is_error(&search));
    let text = text_of(&search);
    assert!(text.contains("DeepSeek 返回 401"), "{text}");
    assert!(text.contains("更新 Key"));
    assert!(!text.contains(KEY), "{text}");
    assert!(text.contains("[已隐藏]"));

    let fetch = call(&server, FETCH_TOOL, json!({ "url": "https://example.com" })).await;
    assert!(is_error(&fetch));
    assert!(text_of(&fetch).contains("余额不足"));
}

#[tokio::test]
async fn successful_http_status_does_not_hide_search_or_fetch_errors() {
    let state = tempfile::tempdir().unwrap();
    save_key(state.path(), true, true);
    for (error, expected) in [
        (json!({"code":"busy"}), "busy"),
        (json!("quota"), "quota"),
        (json!({"message":" ", "code":429}), "429"),
        (json!({"type":"failure"}), "服务暂时不可用"),
    ] {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"error":error})))
            .expect(2)
            .mount(&mock)
            .await;
        let server = server_with(state.path(), &mock.uri());
        for response in [
            call(&server, SEARCH_TOOL, json!({"query":"x"})).await,
            call(
                &server,
                FETCH_TOOL,
                json!({"url":"https://example.invalid"}),
            )
            .await,
        ] {
            assert!(is_error(&response));
            assert!(text_of(&response).contains(expected));
        }
    }
}

#[tokio::test]
async fn unreachable_api_is_a_tool_error() {
    let state = tempfile::tempdir().unwrap();
    save_key(state.path(), true, true);
    // 9 端口（discard）通常没有服务监听，连接会被拒绝。
    let server = server_with(state.path(), "http://127.0.0.1:9");
    let response = call(&server, SEARCH_TOOL, json!({ "query": "x" })).await;
    assert!(is_error(&response));
    assert!(text_of(&response).contains("无法连接 DeepSeek"));
    assert!(!text_of(&response).contains(KEY));
}
