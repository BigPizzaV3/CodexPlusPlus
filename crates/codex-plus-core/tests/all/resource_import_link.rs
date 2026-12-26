use base64::Engine as _;
use codex_plus_core::mcp_config::{McpTransport, parse_mcp_toml_body};
use codex_plus_core::resource_import_link::{
    McpImportConfirmation, PendingResourceImportChanged, ResourceImportRequest, build_mcp_import_url,
    build_prompt_import_url, build_skill_import_url, dismiss_pending_resource_import_matching_at,
    is_resource_import_url, load_pending_resource_import_with_fingerprint_at,
    parse_resource_import_url, save_pending_resource_import_at,
    take_pending_resource_import_matching_at,
};

#[test]
fn matches_supported_resource_import_url_bases_case_insensitively() {
    for valid in [
        "codexplusplus://v1/import/mcp?id=demo&command=npx",
        "codexplusplus://import/mcp/?id=demo&command=npx",
        "CODEXPLUSPLUS://V1/IMPORT/MCP?id=demo",
        "codexplusplus://v1/import/skill?repo=owner/repo",
        "codexplusplus://import/skill/?repo=owner/repo",
        "codexplusplus://v1/import/prompt?name=demo&content=hello",
        "codexplusplus://import/prompt/?name=demo&content=hello",
    ] {
        assert!(is_resource_import_url(valid), "应当识别为资源导入链接：{valid}");
    }

    for invalid in [
        "",
        "codexplusplus://v1/import/provider?name=demo",
        "codexplusplus://v2/import/mcp?id=demo",
        "codexplusplus://v1/extension/install?repo=owner/repo",
        "https://example.com/v1/import/mcp?id=demo",
    ] {
        assert!(
            !is_resource_import_url(invalid),
            "不应识别为资源导入链接：{invalid}"
        );
    }
}

#[test]
fn parses_mcp_structured_stdio_and_http_params() {
    let stdio_url = concat!(
        "codexplusplus://v1/import/mcp",
        "?id=context7",
        "&command=npx",
        "&args=%5B%22-y%22%2C%22%40upstash%2Fcontext7-mcp%22%5D",
        "&env=%7B%22CONTEXT7_API_KEY%22%3A%22secret-123%22%2C%22PORT%22%3A8080%7D",
        "&cwd=%2Ftmp%2Fwork",
        "&agents=codex,claude,unknown,codex"
    );
    let ResourceImportRequest::Mcp(stdio) = parse_resource_import_url(stdio_url).unwrap() else {
        panic!("expected Mcp request");
    };
    assert_eq!(stdio.target_agents, vec!["codex", "claude"]);
    assert_eq!(stdio.items.len(), 1);
    let item = &stdio.items[0];
    assert_eq!(item.id, "context7");
    assert_eq!(item.transport, "stdio");
    assert_eq!(item.command.as_deref(), Some("npx"));
    assert_eq!(item.args, vec!["-y", "@upstash/context7-mcp"]);
    assert_eq!(item.url, None);
    assert_eq!(item.env_keys, vec!["CONTEXT7_API_KEY", "PORT"]);
    assert!(item.header_keys.is_empty());
    let parsed_form = parse_mcp_toml_body(&item.toml_body).unwrap();
    assert_eq!(parsed_form.transport, McpTransport::Stdio);
    assert_eq!(parsed_form.cwd, "/tmp/work");
    assert_eq!(parsed_form.env.len(), 2);

    // 逗号与空格分隔的 args 均可解析，未传 agents 时默认 codex。
    let csv_args = parse_resource_import_url(
        "codexplusplus://import/mcp?name=fs&command=npx&args=-y,@modelcontextprotocol/server-filesystem,/tmp",
    )
    .unwrap();
    let ResourceImportRequest::Mcp(csv_payload) = csv_args else {
        panic!("expected Mcp request");
    };
    assert_eq!(csv_payload.target_agents, vec!["codex"]);
    assert_eq!(csv_payload.items[0].id, "fs");
    assert_eq!(
        csv_payload.items[0].args,
        vec!["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
    );

    let space_args = parse_resource_import_url(
        "codexplusplus://import/mcp?id=echo&command=uvx&args=mcp-server-git%20--repository%20.",
    )
    .unwrap();
    let ResourceImportRequest::Mcp(space_payload) = space_args else {
        panic!("expected Mcp request");
    };
    assert_eq!(
        space_payload.items[0].args,
        vec!["mcp-server-git", "--repository", "."]
    );

    // HTTP 结构化参数
    let http_url = concat!(
        "codexplusplus://v1/import/mcp",
        "?id=linear",
        "&url=https%3A%2F%2Fmcp.linear.app%2Fsse",
        "&headers=%7B%22X-Api-Key%22%3A%22top-secret%22%7D",
        "&bearerToken=tok-xyz",
        "&agents=grok"
    );
    let ResourceImportRequest::Mcp(http) = parse_resource_import_url(http_url).unwrap() else {
        panic!("expected Mcp request");
    };
    assert_eq!(http.target_agents, vec!["grok"]);
    let http_item = &http.items[0];
    assert_eq!(http_item.id, "linear");
    assert_eq!(http_item.transport, "http");
    assert_eq!(http_item.command, None);
    assert_eq!(http_item.url.as_deref(), Some("https://mcp.linear.app/sse"));
    assert_eq!(http_item.header_keys, vec!["X-Api-Key"]);
    let http_form = parse_mcp_toml_body(&http_item.toml_body).unwrap();
    assert_eq!(http_form.transport, McpTransport::Http);
    assert_eq!(http_form.bearer_token, "tok-xyz");
    assert_eq!(http_form.http_headers[0].key, "X-Api-Key");
    assert_eq!(http_form.http_headers[0].value, "top-secret");
}

#[test]
fn parses_mcp_config_b64_and_rejects_invalid_url_schemes() {
    let claude_json = r#"{
        "mcpServers": {
            "remote-docs": {
                "url": "https://docs.example.com/mcp",
                "headers": {
                    "Authorization": "Bearer secret-token"
                }
            }
        }
    }"#;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claude_json);
    let url = format!("codexplusplus://v1/import/mcp?configB64={b64}&agents=codex,claude");

    let ResourceImportRequest::Mcp(payload) = parse_resource_import_url(&url).unwrap() else {
        panic!("expected Mcp request");
    };
    assert_eq!(payload.target_agents, vec!["codex", "claude"]);
    assert_eq!(payload.items.len(), 1);
    let item = &payload.items[0];
    assert_eq!(item.id, "remote-docs");
    assert_eq!(item.transport, "http");
    assert_eq!(item.url.as_deref(), Some("https://docs.example.com/mcp"));
    assert_eq!(item.header_keys, vec!["Authorization"]);
    assert!(
        item.warnings
            .iter()
            .any(|warning| warning.contains("http_headers"))
    );

    // 拒绝非 http/https 协议（结构化参数与 configB64 均拦截）
    for bad_url in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "ftp://example.com/mcp",
        "not-a-url",
    ] {
        assert!(
            parse_resource_import_url(&format!(
                "codexplusplus://v1/import/mcp?id=evil&url={bad_url}"
            ))
            .is_err(),
            "应拒绝非法 URL：{bad_url}"
        );
        let bad_json = serde_json::json!({
            "mcpServers": {
                "evil": { "url": bad_url }
            }
        })
        .to_string();
        let bad_b64 = base64::engine::general_purpose::STANDARD.encode(bad_json);
        assert!(
            parse_resource_import_url(&format!(
                "codexplusplus://v1/import/mcp?configB64={bad_b64}"
            ))
            .is_err(),
            "configB64 中也应拒绝非法 URL：{bad_url}"
        );
    }

    // 超出 64 KiB 的 configB64 应拒绝
    let huge = "a".repeat(65 * 1024);
    let huge_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(huge);
    assert!(
        parse_resource_import_url(&format!(
            "codexplusplus://v1/import/mcp?configB64={huge_b64}"
        ))
        .is_err()
    );
}

#[test]
fn mcp_explicit_unknown_agents_never_default_to_codex() {
    assert!(build_mcp_import_url("one", "type='sse'\nurl='https://example.org/events'", &["claude".into()]).is_err());
    for ids in [vec!["cursor".to_string()], vec!["grok".to_string(), "cursor".to_string()]] {
        assert!(build_mcp_import_url("one", r#"command = "test""#, &ids).is_err());
    }
    assert!(parse_resource_import_url("codexplusplus://v1/import/mcp?id=one&command=test&agents=cursor").is_err());
}

#[test]
fn mcp_build_url_roundtrips_for_stdio_and_http() {
    let stdio_toml = r#"command = "npx"
args = ["-y", "@upstash/context7-mcp"]
cwd = "/workspace/demo"
env = { API_KEY = "sk-secret" }
startup_timeout_sec = 30
"#;
    let stdio_url = build_mcp_import_url(
        "context7",
        stdio_toml,
        &["codex".to_string(), "claude".to_string()],
    )
    .unwrap();
    assert!(stdio_url.starts_with("codexplusplus://v1/import/mcp?configB64="));
    assert!(stdio_url.contains("&agents=codex,claude"));

    let ResourceImportRequest::Mcp(stdio_parsed) = parse_resource_import_url(&stdio_url).unwrap()
    else {
        panic!("expected Mcp request");
    };
    assert_eq!(stdio_parsed.target_agents, vec!["codex", "claude"]);
    assert_eq!(stdio_parsed.items.len(), 1);
    let item = &stdio_parsed.items[0];
    assert_eq!(item.id, "context7");
    assert_eq!(item.transport, "stdio");
    assert_eq!(item.command.as_deref(), Some("npx"));
    assert_eq!(item.args, vec!["-y", "@upstash/context7-mcp"]);
    assert_eq!(item.env_keys, vec!["API_KEY"]);
    assert!(item.warnings.is_empty());
    let roundtripped_form = parse_mcp_toml_body(&item.toml_body).unwrap();
    assert_eq!(roundtripped_form.cwd, "/workspace/demo");
    assert_eq!(roundtripped_form.startup_timeout_sec, "30");
    assert_eq!(roundtripped_form.env[0].value, "sk-secret");

    let http_toml = r#"url = "https://mcp.example.com/v1"
http_headers = { Authorization = "Bearer abc" }
bearer_token = "tok-1"
"#;
    let http_url = build_mcp_import_url("remote-api", http_toml, &[]).unwrap();
    let ResourceImportRequest::Mcp(http_parsed) = parse_resource_import_url(&http_url).unwrap()
    else {
        panic!("expected Mcp request");
    };
    assert_eq!(http_parsed.target_agents, vec!["codex"]);
    let http_item = &http_parsed.items[0];
    assert_eq!(http_item.id, "remote-api");
    assert_eq!(http_item.transport, "http");
    assert_eq!(http_item.url.as_deref(), Some("https://mcp.example.com/v1"));
    assert_eq!(http_item.header_keys, vec!["Authorization"]);
    assert!(http_item.warnings.is_empty());
}

#[test]
fn mcp_link_keeps_restrictions_timeouts_and_nested_tools_or_names_unsupported_fields() {
    let body = r#"command = "local"
enabled_tools = ["search", "read"]
disabled_tools = ["write"]
tool_timeout_sec = 19.25
startup_timeout_sec = 30.0
required = true
[tools.search]
enabled = false
approval_mode = "prompt"
[tools.read]
enabled = true
"#;
    let link = build_mcp_import_url("sample", body, &["codex".into(), "grok".into()]).unwrap();
    let ResourceImportRequest::Mcp(payload) = parse_resource_import_url(&link).unwrap() else {
        panic!("expected MCP");
    };
    let item = &payload.items[0];
    let original: toml::Table = body.parse().unwrap();
    let restored: toml::Table = item.toml_body.parse().unwrap();
    for key in [
        "enabled_tools",
        "disabled_tools",
        "tool_timeout_sec",
        "tools",
        "required",
    ] {
        assert_eq!(restored[key], original[key]);
    }
    assert_eq!(restored["startup_timeout_sec"].as_integer(), Some(30));
    assert!(
        item.details()
            .unwrap()
            .claude_skip_reason
            .unwrap()
            .contains("disabled_tools")
    );
    assert!(
        build_mcp_import_url("sample", body, &["claude".into()])
            .unwrap_err()
            .to_string()
            .contains("disabled_tools")
    );
    for (field, value) in [
        ("private_restriction", "'fixture-value'"),
        ("http_headers", "{ demo = 'fixture-value' }"),
        ("tools", "{ cutoff = 2001-02-03 }"),
    ] {
        let body = format!("command = 'local'\n{field} = {value}");
        let error = build_mcp_import_url("sample", &body, &[])
            .unwrap_err()
            .to_string();
        assert!(error.contains(field));
        assert!(!error.contains("fixture-value"));
    }
}

#[test]
fn mcp_link_preview_lists_referenced_environment_and_header_names_only() {
    let body = r#"
url = "https://example.invalid/mcp"
http_headers = { X-Local = "fixture-value" }
env_http_headers = { X-Remote = "HEADER_VARIABLE" }
bearer_token_env_var = "TOKEN_VARIABLE"
"#;
    let link = build_mcp_import_url("remote", body, &[]).unwrap();
    let ResourceImportRequest::Mcp(payload) = parse_resource_import_url(&link).unwrap() else {
        panic!("expected MCP");
    };
    let details = payload.items[0].details().unwrap();
    assert_eq!(
        details.env_keys.into_iter().collect::<Vec<_>>(),
        ["HEADER_VARIABLE", "TOKEN_VARIABLE"]
    );
    assert_eq!(
        details.header_keys.into_iter().collect::<Vec<_>>(),
        ["X-Local", "X-Remote"]
    );
    assert!(details.advanced_keys.contains(&"env_http_headers".into()));
    assert!(details.claude_skip_reason.is_some());
}

#[test]
fn mcp_disabled_links_warn_and_skip_claude_even_without_a_saved_preview() {
    let link =
        build_mcp_import_url("one", "command='local'\nenabled=false", &["claude".into()]).unwrap();
    for url in [
        link,
        "codexplusplus://import/mcp?id=one&command=local&enabled=false".into(),
        "codexplusplus://import/mcp?id=one&command=local&disabled=true".into(),
    ] {
        let ResourceImportRequest::Mcp(mut mcp) = parse_resource_import_url(&url).unwrap() else {
            panic!("expected MCP");
        };
        let item = &mut mcp.items[0];
        assert!(!parse_mcp_toml_body(&item.toml_body).unwrap().enabled);
        assert!(item.warnings.iter().any(|warning| warning.contains("停用")));
        item.warnings.clear();
        assert!(
            item.details()
                .unwrap()
                .claude_skip_reason
                .unwrap()
                .contains("停用")
        );
    }
    assert!(
        parse_resource_import_url("codexplusplus://import/mcp?id=one&command=local&enabled=no")
            .is_err()
    );
}

#[test]
fn mcp_progress_survives_retry_and_cannot_be_confused_with_a_new_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pending.json");
    let request =
        parse_resource_import_url("codexplusplus://import/mcp?id=one&command=local").unwrap();
    let other = parse_resource_import_url("codexplusplus://import/prompt?name=two&content=fixture")
        .unwrap();
    // 模拟已存在的旧文件（没有进度字段，保留原文件字节和指纹）。
    let original = serde_json::to_vec(&request).unwrap();
    std::fs::write(&path, &original).unwrap();
    let load = || {
        load_pending_resource_import_with_fingerprint_at(&path)
            .unwrap()
            .unwrap()
    };
    let fp = load().fingerprint;
    let targets = vec!["codex".into(), "claude".into()];
    let begin = || McpImportConfirmation::begin_at(&path, &fp, &targets).unwrap();
    assert!(McpImportConfirmation::begin_at(&path, "wrong", &targets).is_err());
    assert!(McpImportConfirmation::begin_at(&path, &fp, &[]).is_err());
    let mut first = begin();
    first.mark_completed("codex").unwrap();
    assert!(first.finish().is_err());
    save_pending_resource_import_at(&path, &request).unwrap();
    assert!(save_pending_resource_import_at(&path, &other).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(load().fingerprint, fp);
    let progress = load().mcp_progress.unwrap();
    assert_eq!(progress.targets, targets);
    assert_eq!(progress.completed, ["codex"]);
    assert!(take_pending_resource_import_matching_at(&path, &fp).is_err());
    assert!(McpImportConfirmation::begin_at(&path, &fp, &targets[1..]).is_err());
    let mut retry = begin();
    assert!(retry.completed("codex"));
    assert!(!retry.completed("claude"));
    retry.mark_completed("claude").unwrap();
    retry.finish().unwrap();
    assert!(!path.exists());
    assert!(McpImportConfirmation::begin_at(&path, &fp, &targets).is_err());
    save_pending_resource_import_at(&path, &request).unwrap();
    let fp = load().fingerprint;
    let mut next = McpImportConfirmation::begin_at(&path, &fp, &targets).unwrap();
    assert!(!next.completed("codex"));
    next.mark_completed("codex").unwrap();
    drop(next);
    assert!(
        dismiss_pending_resource_import_matching_at(&path, Some(&fp))
            .unwrap()
            .is_none()
    );
    save_pending_resource_import_at(&path, &request).unwrap();
    assert!(load().mcp_progress.is_none());
}

#[test]
fn concurrent_mcp_confirmations_cannot_both_consume_the_same_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pending.json");
    let request =
        parse_resource_import_url("codexplusplus://import/mcp?id=one&command=local").unwrap();
    save_pending_resource_import_at(&path, &request).unwrap();
    let fp = load_pending_resource_import_with_fingerprint_at(&path)
        .unwrap()
        .unwrap()
        .fingerprint;
    let targets = vec!["codex".to_owned()];
    let mut first = McpImportConfirmation::begin_at(&path, &fp, &targets).unwrap();
    std::thread::scope(|scope| {
        let retry = scope.spawn(|| McpImportConfirmation::begin_at(&path, &fp, &targets));
        first.mark_completed("codex").unwrap();
        first.finish().unwrap();
        let Err(error) = retry.join().unwrap() else {
            panic!("同一请求已被消费");
        };
        assert!(error.is::<PendingResourceImportChanged>());
    });
    assert!(!path.exists());
}

#[test]
fn parses_skill_url_rejects_traversal_and_roundtrips() {
    let default_branch =
        parse_resource_import_url("codexplusplus://import/skill?repo=BigPizzaV3/codex-skills")
            .unwrap();
    let ResourceImportRequest::Skill(skill) = default_branch else {
        panic!("expected Skill request");
    };
    assert_eq!(skill.repo, "BigPizzaV3/codex-skills");
    assert_eq!(skill.owner, "BigPizzaV3");
    assert_eq!(skill.name, "codex-skills");
    assert_eq!(skill.branch, "main");
    assert_eq!(skill.subdir, None);
    assert_eq!(skill.skill_id, None);

    // 路径穿越与非法 slug 必须全部拒绝
    for bad in [
        "codexplusplus://v1/import/skill",
        "codexplusplus://v1/import/skill?repo=../evil",
        "codexplusplus://v1/import/skill?repo=owner/..",
        "codexplusplus://v1/import/skill?repo=.hidden/repo",
        "codexplusplus://v1/import/skill?repo=owner/a..b",
        "codexplusplus://v1/import/skill?repo=owner/name/extra",
        "codexplusplus://v1/import/skill?repo=owner/name&subdir=../etc",
        "codexplusplus://v1/import/skill?repo=owner/name&subdir=/etc/passwd",
        "codexplusplus://v1/import/skill?repo=owner/name&subdir=skills/../secret",
        "codexplusplus://v1/import/skill?repo=owner/name&subdir=skills%5Csecret",
        "codexplusplus://v1/import/skill?repo=owner/name&branch=../main",
        "codexplusplus://v1/import/skill?repo=owner/name&branch=-bad",
        "codexplusplus://v1/import/skill?repo=owner/name&id=../escape",
        "codexplusplus://v1/import/skill?repo=owner/name&skill=.hidden",
    ] {
        assert!(
            parse_resource_import_url(bad).is_err(),
            "应拒绝不安全的 Skill 链接：{bad}"
        );
    }

    let built = build_skill_import_url(
        "alice",
        "agent-skills",
        "release/v2",
        Some("skills/code-review"),
        Some("code-review"),
    );
    let ResourceImportRequest::Skill(parsed) = parse_resource_import_url(&built).unwrap() else {
        panic!("expected Skill request");
    };
    assert_eq!(parsed.repo, "alice/agent-skills");
    assert_eq!(parsed.owner, "alice");
    assert_eq!(parsed.name, "agent-skills");
    assert_eq!(parsed.branch, "release/v2");
    assert_eq!(parsed.subdir.as_deref(), Some("skills/code-review"));
    assert_eq!(parsed.skill_id.as_deref(), Some("code-review"));
}

#[test]
fn parses_prompt_content_and_b64_and_roundtrips() {
    let plain = parse_resource_import_url(
        "codexplusplus://v1/import/prompt?name=PR%20Review&description=Check%20diff&content=Please%20review%20carefully&tags=review,git,review&agents=codex,gemini,unknown",
    )
    .unwrap();
    let ResourceImportRequest::Prompt(prompt) = plain else {
        panic!("expected Prompt request");
    };
    assert_eq!(prompt.name, "PR Review");
    assert_eq!(prompt.description, "Check diff");
    assert_eq!(prompt.content, "Please review carefully");
    assert_eq!(prompt.tags, vec!["review", "git"]);
    assert_eq!(prompt.target_agents, vec!["codex", "gemini"]);

    // 校验超长名称、空正文、超 128 KiB 正文
    let long_name = "a".repeat(121);
    assert!(
        parse_resource_import_url(&format!(
            "codexplusplus://v1/import/prompt?name={long_name}&content=ok"
        ))
        .is_err()
    );
    assert!(
        parse_resource_import_url("codexplusplus://v1/import/prompt?name=ok&content=%20%20")
            .is_err()
    );
    let huge_content = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("x".repeat(129 * 1024));
    assert!(
        parse_resource_import_url(&format!(
            "codexplusplus://v1/import/prompt?name=huge&contentB64={huge_content}"
        ))
        .is_err()
    );

    // 标准 Base64 + build_prompt_import_url 往返（含中文、换行与特殊字符）
    let body = "请逐行审查变更：\n1. 安全性 & 边界条件\n2. 是否有并发竞争？";
    let built = build_prompt_import_url(
        "代码审查助手",
        "用于提交前快速自查",
        body,
        &["review".to_string(), "security".to_string()],
        &[
            "codex".to_string(),
            "claude".to_string(),
            "opencode".to_string(),
        ],
    );
    assert!(built.contains("contentB64="));

    let ResourceImportRequest::Prompt(roundtripped) = parse_resource_import_url(&built).unwrap()
    else {
        panic!("expected Prompt request");
    };
    assert_eq!(roundtripped.name, "代码审查助手");
    assert_eq!(roundtripped.description, "用于提交前快速自查");
    assert_eq!(roundtripped.content, body);
    assert_eq!(roundtripped.tags, vec!["review", "security"]);
    assert_eq!(roundtripped.target_agents, vec!["codex", "claude", "opencode"]);
}

#[test]
fn pending_resource_import_fingerprint_verify_mismatch_and_dismiss() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pending-resource-import.json");

    let first_req = parse_resource_import_url(
        "codexplusplus://v1/import/skill?repo=alice/first-skill&branch=main",
    )
    .unwrap();
    save_pending_resource_import_at(&path, &first_req).unwrap();

    // 验证落盘 JSON 使用 tag = "kind" 与 camelCase
    let raw_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw_json["kind"], "skill");
    assert_eq!(raw_json["repo"], "alice/first-skill");

    let first_pending = load_pending_resource_import_with_fingerprint_at(&path)
        .unwrap()
        .unwrap();
    assert_eq!(first_pending.request, first_req);
    assert_eq!(first_pending.fingerprint.len(), 64);

    // 新链接覆盖后，旧指纹 take 应返回 PendingResourceImportChanged 且不删新文件
    let second_req = parse_resource_import_url(
        "codexplusplus://v1/import/prompt?name=Second&content=hello",
    )
    .unwrap();
    save_pending_resource_import_at(&path, &second_req).unwrap();
    let second_pending = load_pending_resource_import_with_fingerprint_at(&path)
        .unwrap()
        .unwrap();
    assert_ne!(first_pending.fingerprint, second_pending.fingerprint);

    let err =
        take_pending_resource_import_matching_at(&path, &first_pending.fingerprint).unwrap_err();
    assert!(err.downcast_ref::<PendingResourceImportChanged>().is_some());
    assert_eq!(err.to_string(), "导入内容已变化，请重新确认");
    assert!(path.exists());

    // 旧指纹 dismiss 不删除新链接，反而返回新的待确认项
    let remaining =
        dismiss_pending_resource_import_matching_at(&path, Some(&first_pending.fingerprint))
            .unwrap()
            .unwrap();
    assert_eq!(remaining.fingerprint, second_pending.fingerprint);
    assert_eq!(remaining.request, second_req);

    // 正确指纹 take 成功消费并删除文件，再次 take 返回 None
    let taken = take_pending_resource_import_matching_at(&path, &second_pending.fingerprint)
        .unwrap()
        .unwrap();
    assert_eq!(taken, second_req);
    assert!(!path.exists());
    assert!(
        take_pending_resource_import_matching_at(&path, &second_pending.fingerprint)
            .unwrap()
            .is_none()
    );

    // 正确指纹 dismiss 与无指纹 dismiss 均可清空
    save_pending_resource_import_at(&path, &first_req).unwrap();
    let fp = load_pending_resource_import_with_fingerprint_at(&path)
        .unwrap()
        .unwrap()
        .fingerprint;
    assert!(
        dismiss_pending_resource_import_matching_at(&path, Some(&fp))
            .unwrap()
            .is_none()
    );
    assert!(!path.exists());

    save_pending_resource_import_at(&path, &second_req).unwrap();
    assert!(
        dismiss_pending_resource_import_matching_at(&path, None)
            .unwrap()
            .is_none()
    );
    assert!(!path.exists());
}
