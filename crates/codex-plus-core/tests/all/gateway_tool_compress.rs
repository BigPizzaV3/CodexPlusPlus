//! 网关工具输出压缩（`gateway::tool_compress`）集成测试。
//!
//! 覆盖默认配置与夹逼、白名单匹配、ANSI 与 `\r` 进度条清理、连续空行折叠、
//! unified git diff 压缩、Cargo / Node 测试日志压缩、依赖目录文件列表压缩、
//! 首尾有界截断，以及 Responses / Anthropic / Chat / Gemini 四种请求格式的端到端改写。

use codex_plus_core::gateway::tool_compress::{
    DEFAULT_ALLOW_TOOLS, ToolCompressionStats, ToolOutputCompressionSettings,
    compress_request_json, compress_tool_text,
};
use serde_json::json;

fn enabled_settings() -> ToolOutputCompressionSettings {
    ToolOutputCompressionSettings {
        enabled: true,
        min_chars: 500,
        head_lines: 10,
        tail_lines: 10,
        ..ToolOutputCompressionSettings::default()
    }
}

fn make_verbose_log(lines: usize) -> String {
    (1..=lines)
        .map(|i| {
            format!(
                "2026-12-10T10:00:{:02}Z INFO worker::task step_{:03} completed payload_checksum=abcdef0123456789",
                i % 60,
                i
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn settings_defaults_serde_and_clamping() {
    let default_cfg = ToolOutputCompressionSettings::default();
    assert!(!default_cfg.enabled);
    assert!(default_cfg.is_default());
    assert_eq!(default_cfg.min_chars, 4000);
    assert_eq!(default_cfg.head_lines, 40);
    assert_eq!(default_cfg.tail_lines, 30);
    assert!(default_cfg.strip_ansi);
    assert!(default_cfg.dedupe_blank_lines);
    assert!(default_cfg.compact_git_diff);
    assert!(default_cfg.compact_test_logs);
    assert!(default_cfg.compact_file_listings);
    assert!(!default_cfg.apply_to_all_tools);
    assert!(default_cfg.allow_tools.is_empty());
    assert!(DEFAULT_ALLOW_TOOLS.contains(&"bash"));
    assert!(DEFAULT_ALLOW_TOOLS.contains(&"run_command"));

    let from_empty: ToolOutputCompressionSettings =
        serde_json::from_str("{}").expect("empty json should deserialize to default");
    assert_eq!(from_empty, default_cfg);
    assert!(from_empty.is_default());

    let low = ToolOutputCompressionSettings {
        min_chars: 10,
        head_lines: 1,
        tail_lines: 0,
        ..ToolOutputCompressionSettings::default()
    };
    assert_eq!(low.effective_min_chars(), 500);
    assert_eq!(low.effective_head_lines(), 5);
    assert_eq!(low.effective_tail_lines(), 5);

    let high = ToolOutputCompressionSettings {
        min_chars: 999_999,
        head_lines: 999,
        tail_lines: 999,
        ..ToolOutputCompressionSettings::default()
    };
    assert_eq!(high.effective_min_chars(), 200_000);
    assert_eq!(high.effective_head_lines(), 300);
    assert_eq!(high.effective_tail_lines(), 300);

    let empty_stats = ToolCompressionStats::default();
    assert_eq!(empty_stats.note(), None);
}

#[test]
fn disabled_fast_path_makes_zero_changes() {
    let settings = ToolOutputCompressionSettings::default();
    assert!(!settings.enabled);

    let verbose = make_verbose_log(120);
    let mut request = json!({
        "model": "gpt-5",
        "input": [
            { "type": "function_call", "call_id": "call_1", "name": "bash", "arguments": "{}" },
            { "type": "function_call_output", "call_id": "call_1", "output": verbose }
        ]
    });
    let original = request.clone();

    let stats = compress_request_json(&mut request, &settings);
    assert_eq!(request, original);
    assert_eq!(stats, ToolCompressionStats::default());
    assert_eq!(stats.note(), None);
}

#[test]
fn conservative_whitelist_protects_file_reads_unless_apply_to_all() {
    let mut settings = enabled_settings();

    // 默认白名单：精确匹配、大小写不敏感、命名空间后缀匹配
    assert!(settings.tool_allowed(Some("bash")));
    assert!(settings.tool_allowed(Some("Bash")));
    assert!(settings.tool_allowed(Some("default_api:run_command")));
    assert!(settings.tool_allowed(Some("mcp__shell__bash")));
    assert!(settings.tool_allowed(Some("tools.grep")));
    assert!(settings.tool_allowed(Some("local/exec_command")));

    // 保守拒绝：无工具名、文件读取、不合规下划线拼接
    assert!(!settings.tool_allowed(None));
    assert!(!settings.tool_allowed(Some("")));
    assert!(!settings.tool_allowed(Some("read_file")));
    assert!(!settings.tool_allowed(Some("Read")));
    assert!(!settings.tool_allowed(Some("cat")));
    assert!(!settings.tool_allowed(Some("my_bash")));

    // 请求级验证：bash 压缩、read_file 保持原样
    let big_bash = make_verbose_log(120);
    let big_file = make_verbose_log(120);
    let mut req = json!({
        "input": [
            { "type": "function_call", "call_id": "c_bash", "name": "bash", "arguments": "{}" },
            { "type": "function_call_output", "call_id": "c_bash", "output": big_bash },
            { "type": "function_call", "call_id": "c_read", "name": "read_file", "arguments": "{}" },
            { "type": "function_call_output", "call_id": "c_read", "output": big_file }
        ]
    });

    let stats = compress_request_json(&mut req, &settings);
    assert_eq!(stats.compressed_items, 1);
    let bash_out = req["input"][1]["output"].as_str().unwrap();
    let read_out = req["input"][3]["output"].as_str().unwrap();
    assert!(bash_out.len() < big_bash.len());
    assert_eq!(read_out, big_file);

    // 打开 apply_to_all_tools 后，read_file 与未知工具名也会被压缩
    settings.apply_to_all_tools = true;
    assert!(settings.tool_allowed(Some("read_file")));
    assert!(settings.tool_allowed(Some("Read")));
    assert!(settings.tool_allowed(None));

    let stats_all = compress_request_json(&mut req, &settings);
    assert_eq!(stats_all.compressed_items, 1);
    assert!(req["input"][3]["output"].as_str().unwrap().len() < big_file.len());

    // 自定义 allow_tools 仅允许指定工具
    let custom = ToolOutputCompressionSettings {
        enabled: true,
        apply_to_all_tools: false,
        allow_tools: vec!["custom_runner".to_string()],
        ..ToolOutputCompressionSettings::default()
    };
    assert!(custom.tool_allowed(Some("custom_runner")));
    assert!(custom.tool_allowed(Some("mcp__ops__custom_runner")));
    assert!(!custom.tool_allowed(Some("bash")));
}

#[test]
fn strips_ansi_csi_osc_and_cr_progress_bars_safely() {
    let settings = ToolOutputCompressionSettings {
        enabled: true,
        min_chars: 4000,
        ..ToolOutputCompressionSettings::default()
    };

    // 短文本快速路径仍应剥离 ANSI 序列和 \r 进度条覆盖
    let raw = "\x1b]0;build-task\x07\x1b[32mCompiling\x1b[0m 中文模块\n\
               Downloading 10%\rDownloading 55%\r\x1b[KDownloading 100% 完成\n\
               \x1b]8;;https://example.com\x1b\\查看文档\x1b]8;;\x1b\\\n";
    let (cleaned, strategies) = compress_tool_text(raw, &settings);
    assert_eq!(strategies, vec!["strip_ansi"]);
    assert!(!cleaned.contains('\x1b'));
    assert!(!cleaned.contains("Downloading 10%"));
    assert!(!cleaned.contains("Downloading 55%"));
    assert!(cleaned.contains("Compiling 中文模块"));
    assert!(cleaned.contains("Downloading 100% 完成"));
    assert!(cleaned.contains("查看文档"));
    assert!(cleaned.len() < raw.len());

    // 普通 Windows CRLF 短文本不应被误判修改
    let normal_crlf = "line one\r\nline two\r\n";
    let (untouched, untouched_strategies) = compress_tool_text(normal_crlf, &settings);
    assert_eq!(untouched, normal_crlf);
    assert!(untouched_strategies.is_empty());
}

#[test]
fn dedupes_three_or_more_blank_lines() {
    let settings = enabled_settings();
    let padding = "x".repeat(600);
    let raw = format!("{padding}\n\n\n\n\nmiddle\n\n\nend\n");
    let (out, strategies) = compress_tool_text(&raw, &settings);

    assert!(strategies.contains(&"dedupe_blank_lines"));
    // 4 个连续空行折叠为 1 个空行（即 \n\n）
    assert!(out.contains(&format!("{padding}\n\nmiddle")));
    // 2 个连续空行保持原样（即 \n\n\n）
    assert!(out.contains("middle\n\n\nend\n"));
    assert!(out.len() < raw.len());
}

#[test]
fn compacts_unified_git_diff_preserving_headers_and_changes() {
    let settings = ToolOutputCompressionSettings {
        enabled: true,
        min_chars: 500,
        head_lines: 200,
        tail_lines: 200,
        ..ToolOutputCompressionSettings::default()
    };

    let mut diff = String::new();
    diff.push_str("diff --git a/src/lib.rs b/src/lib.rs\n");
    diff.push_str("index 1111111..2222222 100644\n");
    diff.push_str("--- a/src/lib.rs\n");
    diff.push_str("+++ b/src/lib.rs\n");
    diff.push_str("@@ -1,35 +1,36 @@ fn example() {\n");
    diff.push_str("-    let old_value = 1;\n");
    diff.push_str("+    let new_value = 2;\n");
    for i in 1..=25 {
        diff.push_str(&format!(
            "     let unchanged_context_line_{i:02} = compute_something({i});\n"
        ));
    }
    diff.push_str("-    finish_old();\n");
    diff.push_str("+    finish_new();\n");

    let (out, strategies) = compress_tool_text(&diff, &settings);
    assert!(strategies.contains(&"compact_git_diff"));
    assert!(out.len() < diff.len());

    // 所有头部与 +/- 改动行完整保留
    assert!(out.contains("diff --git a/src/lib.rs b/src/lib.rs"));
    assert!(out.contains("index 1111111..2222222 100644"));
    assert!(out.contains("--- a/src/lib.rs"));
    assert!(out.contains("+++ b/src/lib.rs"));
    assert!(out.contains("@@ -1,35 +1,36 @@ fn example() {"));
    assert!(out.contains("-    let old_value = 1;"));
    assert!(out.contains("+    let new_value = 2;"));
    assert!(out.contains("-    finish_old();"));
    assert!(out.contains("+    finish_new();"));

    // 25 行未改动上下文：保留前 3 行 + 后 3 行，中间省略 19 行
    assert!(out.contains("unchanged_context_line_01"));
    assert!(out.contains("unchanged_context_line_03"));
    assert!(!out.contains("unchanged_context_line_12"));
    assert!(out.contains(" ... (19 unchanged lines omitted) ..."));
    assert!(out.contains("unchanged_context_line_23"));
    assert!(out.contains("unchanged_context_line_25"));
}

#[test]
fn compacts_cargo_and_node_test_logs_preserving_failures_and_summary() {
    let settings = ToolOutputCompressionSettings {
        enabled: true,
        min_chars: 500,
        head_lines: 200,
        tail_lines: 200,
        ..ToolOutputCompressionSettings::default()
    };

    // 1) Cargo test 输出
    let mut cargo_log = String::from("running 30 tests\n");
    for i in 1..=15 {
        cargo_log.push_str(&format!(
            "test gateway::suite::case_pass_{i:02} ... ok\n"
        ));
    }
    cargo_log.push_str("test gateway::suite::case_broken ... FAILED\n");
    for i in 16..=29 {
        cargo_log.push_str(&format!(
            "test gateway::suite::case_pass_{i:02} ... ok\n"
        ));
    }
    cargo_log.push_str("\nfailures:\n\n");
    cargo_log.push_str("---- gateway::suite::case_broken stdout ----\n");
    cargo_log.push_str("thread 'gateway::suite::case_broken' panicked at src/lib.rs:42:9:\n");
    cargo_log.push_str("assertion `left == right` failed\n");
    cargo_log.push_str("test result: FAILED. 29 passed; 1 failed; 0 ignored; 0 measured\n");

    let (cargo_out, cargo_strategies) = compress_tool_text(&cargo_log, &settings);
    assert!(cargo_strategies.contains(&"compact_test_logs"));
    assert!(cargo_out.len() < cargo_log.len());
    assert!(cargo_out.contains("test gateway::suite::case_broken ... FAILED"));
    assert!(cargo_out.contains("failures:"));
    assert!(cargo_out.contains("panicked at src/lib.rs:42:9"));
    assert!(cargo_out.contains("test result: FAILED. 29 passed; 1 failed"));
    assert!(cargo_out.contains("passing test lines omitted"));
    assert!(!cargo_out.contains("case_pass_08"));

    // 2) Node / Vitest 输出
    let mut node_log = String::from("RUN v2.1.0 /workspace\n");
    for i in 1..=20 {
        node_log.push_str(&format!(
            "  ✔ handles request scenario number {i:02} cleanly (3ms)\n"
        ));
    }
    node_log.push_str("  ✖ rejects expired session token (5ms)\n");
    node_log.push_str("    AssertionError: expected 200 to strictly equal 401\n");
    node_log.push_str("Tests: 1 failed, 20 passed, 21 total\n");

    let (node_out, node_strategies) = compress_tool_text(&node_log, &settings);
    assert!(node_strategies.contains(&"compact_test_logs"));
    assert!(node_out.len() < node_log.len());
    assert!(node_out.contains("✖ rejects expired session token"));
    assert!(node_out.contains("AssertionError: expected 200 to strictly equal 401"));
    assert!(node_out.contains("Tests: 1 failed, 20 passed, 21 total"));
    assert!(node_out.contains("passing test lines omitted"));
    assert!(!node_out.contains("scenario number 10"));
}

#[test]
fn compacts_vendor_and_build_directory_file_listings() {
    let settings = ToolOutputCompressionSettings {
        enabled: true,
        min_chars: 500,
        head_lines: 200,
        tail_lines: 200,
        ..ToolOutputCompressionSettings::default()
    };

    let mut listing = String::from("src/main.rs\nsrc/gateway/tool_compress.rs\n");
    for i in 1..=15 {
        listing.push_str(&format!(
            "apps/web/node_modules/pkg-{i:02}/dist/index.js\n"
        ));
    }
    listing.push_str("crates/core/src/lib.rs\n");
    for i in 1..=12 {
        listing.push_str(&format!(
            "./target/debug/deps/libcrate_{i:02}-abcdef123456.rlib\n"
        ));
    }
    listing.push_str("README.md\n");

    let (out, strategies) = compress_tool_text(&listing, &settings);
    assert!(strategies.contains(&"compact_file_listings"));
    assert!(out.len() < listing.len());
    assert!(out.contains("src/main.rs"));
    assert!(out.contains("crates/core/src/lib.rs"));
    assert!(out.contains("README.md"));
    assert!(out.contains("... (15 generated/vendor paths omitted) ..."));
    assert!(out.contains("... (12 generated/vendor paths omitted) ..."));
    assert!(!out.contains("pkg-07"));
    assert!(!out.contains("libcrate_06"));
}

#[test]
fn head_tail_truncates_large_output_and_never_inflates() {
    let settings = enabled_settings();
    let raw = make_verbose_log(120);
    let (out, strategies) = compress_tool_text(&raw, &settings);

    assert!(strategies.contains(&"head_tail_truncate"));
    assert!(out.len() < raw.len());
    assert!(out.contains("step_001"));
    assert!(out.contains("step_010"));
    assert!(!out.contains("step_050"));
    assert!(out.contains("Codex++ 已压缩中间 100 行"));
    assert!(out.contains("step_111"));
    assert!(out.contains("step_120"));

    // 不可膨胀不变量：单行超长文本不触发截断，原样返回
    let single_line = "a".repeat(5000);
    let (single_out, single_strategies) = compress_tool_text(&single_line, &settings);
    assert_eq!(single_out, single_line);
    assert!(single_strategies.is_empty());
}

#[test]
fn compresses_responses_format_end_to_end() {
    let settings = enabled_settings();
    let long_cmd = make_verbose_log(90);
    let long_grep = make_verbose_log(90);
    let long_file = make_verbose_log(90);

    let mut req = json!({
        "model": "gpt-5",
        "input": [
            { "type": "function_call", "call_id": "fc_1", "name": "bash", "arguments": "{}" },
            { "type": "function_call_output", "call_id": "fc_1", "output": long_cmd },
            { "type": "custom_tool_call", "call_id": "ct_2", "name": "rg", "input": "foo" },
            {
                "type": "custom_tool_call_output",
                "call_id": "ct_2",
                "output": [
                    { "type": "input_text", "text": long_grep }
                ]
            },
            { "type": "function_call", "call_id": "fc_3", "name": "read_file", "arguments": "{}" },
            { "type": "function_call_output", "call_id": "fc_3", "output": long_file }
        ]
    });

    let stats = compress_request_json(&mut req, &settings);
    assert_eq!(stats.compressed_items, 2);
    assert_eq!(stats.chars_saved, stats.chars_before - stats.chars_after);
    assert_eq!(
        stats.estimated_tokens_saved,
        (stats.chars_saved as u64 + 3) / 4
    );
    assert_eq!(
        stats.note(),
        Some(format!("tool_compress:saved_{}tok", stats.estimated_tokens_saved))
    );
    assert!(stats.strategies.iter().any(|s| s == "head_tail_truncate"));

    assert!(req["input"][1]["output"].as_str().unwrap().len() < long_cmd.len());
    assert!(req["input"][3]["output"][0]["text"].as_str().unwrap().len() < long_grep.len());
    assert_eq!(req["input"][5]["output"].as_str().unwrap(), long_file);
}

#[test]
fn compresses_anthropic_format_end_to_end() {
    let settings = enabled_settings();
    let long_bash = make_verbose_log(90);
    let long_search = make_verbose_log(90);
    let long_read = make_verbose_log(90);

    let mut req = json!({
        "model": "claude-sonnet-4-6",
        "messages": [
            {
                "role": "assistant",
                "content": [
                    { "type": "tool_use", "id": "tu_1", "name": "Bash", "input": {} },
                    { "type": "tool_use", "id": "tu_2", "name": "mcp__tools__grep", "input": {} },
                    { "type": "tool_use", "id": "tu_3", "name": "Read", "input": {} }
                ]
            },
            {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "tu_1", "content": long_bash },
                    {
                        "type": "tool_result",
                        "tool_use_id": "tu_2",
                        "content": [{ "type": "text", "text": long_search }]
                    },
                    { "type": "tool_result", "tool_use_id": "tu_3", "content": long_read }
                ]
            }
        ]
    });

    let stats = compress_request_json(&mut req, &settings);
    assert_eq!(stats.compressed_items, 2);
    assert!(stats.chars_saved > 0);
    assert!(stats.note().is_some());

    let user_blocks = req["messages"][1]["content"].as_array().unwrap();
    assert!(user_blocks[0]["content"].as_str().unwrap().len() < long_bash.len());
    assert!(user_blocks[1]["content"][0]["text"].as_str().unwrap().len() < long_search.len());
    assert_eq!(user_blocks[2]["content"].as_str().unwrap(), long_read);
}

#[test]
fn compresses_chat_completions_format_end_to_end() {
    let settings = enabled_settings();
    let long_exec = make_verbose_log(90);
    let long_parts = make_verbose_log(90);
    let long_read = make_verbose_log(90);

    let mut req = json!({
        "model": "gpt-4o",
        "messages": [
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [
                    { "id": "tc_1", "type": "function", "function": { "name": "exec_command", "arguments": "{}" } },
                    { "id": "tc_2", "type": "function", "function": { "name": "find_by_name", "arguments": "{}" } },
                    { "id": "tc_3", "type": "function", "function": { "name": "read_file", "arguments": "{}" } }
                ]
            },
            { "role": "tool", "tool_call_id": "tc_1", "content": long_exec },
            {
                "role": "tool",
                "tool_call_id": "tc_2",
                "content": [{ "type": "text", "text": long_parts }]
            },
            { "role": "tool", "tool_call_id": "tc_3", "content": long_read }
        ]
    });

    let stats = compress_request_json(&mut req, &settings);
    assert_eq!(stats.compressed_items, 2);
    assert!(stats.chars_saved > 0);
    assert_eq!(
        stats.note(),
        Some(format!("tool_compress:saved_{}tok", stats.estimated_tokens_saved))
    );

    assert!(req["messages"][1]["content"].as_str().unwrap().len() < long_exec.len());
    assert!(req["messages"][2]["content"][0]["text"].as_str().unwrap().len() < long_parts.len());
    assert_eq!(req["messages"][3]["content"].as_str().unwrap(), long_read);
}

#[test]
fn compresses_gemini_format_end_to_end() {
    let settings = enabled_settings();
    let long_stdout = make_verbose_log(90);
    let long_result = make_verbose_log(90);
    let long_read = make_verbose_log(90);

    let mut req = json!({
        "contents": [
            {
                "role": "user",
                "parts": [
                    {
                        "functionResponse": {
                            "name": "default_api:run_command",
                            "response": {
                                "stdout": long_stdout,
                                "exitCode": 0
                            }
                        }
                    },
                    {
                        "functionResponse": {
                            "name": "grep_search",
                            "response": {
                                "result": long_result
                            }
                        }
                    },
                    {
                        "functionResponse": {
                            "name": "read_file",
                            "response": {
                                "content": long_read
                            }
                        }
                    }
                ]
            }
        ]
    });

    let stats = compress_request_json(&mut req, &settings);
    assert_eq!(stats.compressed_items, 2);
    assert!(stats.chars_saved > 0);
    assert!(stats.estimated_tokens_saved >= 1);
    assert_eq!(
        stats.note(),
        Some(format!("tool_compress:saved_{}tok", stats.estimated_tokens_saved))
    );

    let parts = req["contents"][0]["parts"].as_array().unwrap();
    assert!(
        parts[0]["functionResponse"]["response"]["stdout"]
            .as_str()
            .unwrap()
            .len()
            < long_stdout.len()
    );
    assert_eq!(parts[0]["functionResponse"]["response"]["exitCode"], 0);
    assert!(
        parts[1]["functionResponse"]["response"]["result"]
            .as_str()
            .unwrap()
            .len()
            < long_result.len()
    );
    assert_eq!(
        parts[2]["functionResponse"]["response"]["content"]
            .as_str()
            .unwrap(),
        long_read
    );
}
