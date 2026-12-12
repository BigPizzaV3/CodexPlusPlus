use std::time::Duration;

use futures_util::{Stream, StreamExt};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use super::{
    observe_protocol_proxy_output, record_chat_converter_usage, write_http_stream_headers,
};

const WEB_SEARCH_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const WEB_SEARCH_TRANSIENT_RETRY_DELAY: Duration = Duration::from_secs(5);
const WEB_SEARCH_FOLLOWUP_BODY_LIMIT: usize = 32 * 1024 * 1024;
const WEB_SEARCH_KEEPALIVE: &[u8] = b": codex-plus-web-search-keepalive\n\n";

mod keepalive;

use keepalive::wait_with_web_search_keepalive;

fn web_search_transient_retry_delay() -> Duration {
    #[cfg(test)]
    if let Some(delay) = WEB_SEARCH_TEST_RETRY_DELAY.with(std::cell::Cell::get) {
        return delay;
    }
    WEB_SEARCH_TRANSIENT_RETRY_DELAY
}

pub(crate) async fn forward_web_search_protocol_proxy_stream(
    stream: &mut tokio::net::TcpStream,
    upstream: &mut crate::protocol_proxy::UpstreamProxyResponse,
    context: crate::protocol_proxy::WebSearchExecutionContext,
    session_headers: crate::protocol_proxy::ProxySessionHeaders<'_>,
) -> anyhow::Result<(
    Option<String>,
    Option<crate::request_log::RequestUsage>,
    Option<String>,
    Option<u64>,
)> {
    let mut first_output_at_ms = None;
    if let Some(trace) = upstream.request_trace.as_ref() {
        first_output_at_ms = trace.first_output_at_ms;
    }
    let first_response = upstream.take_response()?;
    let boundary = forward_web_search_after_headers(
        stream,
        first_output_at_ms,
        context,
        session_headers,
        first_response,
    );
    Box::pin(boundary).await
}

async fn forward_web_search_after_headers(
    stream: &mut tokio::net::TcpStream,
    mut first_output_at_ms: Option<u64>,
    context: crate::protocol_proxy::WebSearchExecutionContext,
    session_headers: crate::protocol_proxy::ProxySessionHeaders<'_>,
    first_response: reqwest::Response,
) -> anyhow::Result<(
    Option<String>,
    Option<crate::request_log::RequestUsage>,
    Option<String>,
    Option<u64>,
)> {
    write_http_stream_headers(stream, "200 OK", "text/event-stream; charset=utf-8").await?;
    let mut converter =
        crate::protocol_proxy::ChatSseToResponsesConverter::with_web_search_orchestration(
            &context.original_request,
        );
    let first_stream = forward_web_search_chat_stream(
        stream,
        &mut converter,
        Some(&mut first_output_at_ms),
        session_headers.thread_id,
        first_response.bytes_stream(),
    );
    let first_failure = match Box::pin(first_stream).await {
        Ok(failure) => failure,
        Err(error) => {
            return Ok((
                Some(error.to_string()),
                converter.request_usage(),
                Some(error.to_string()),
                first_output_at_ms,
            ));
        }
    };
    if let Some(reason) = first_failure {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "web_search.failed",
            serde_json::json!({ "stage": "first_response" }),
        );
        return Ok((
            Some(reason.clone()),
            converter.request_usage(),
            Some(reason),
            first_output_at_ms,
        ));
    }
    if !converter.saw_done() {
        let failed = converter.fail(
            "上游在完成事件前结束了响应流".to_string(),
            Some("stream_incomplete".to_string()),
        );
        stream.write_all(&failed).await?;
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "web_search.failed",
            serde_json::json!({
                "stage": "first_response",
                "reasonKind": "stream_incomplete"
            }),
        );
        return Ok((
            Some("上游缺少完成事件".to_string()),
            converter.request_usage(),
            None,
            first_output_at_ms,
        ));
    }

    let pause_output = converter.pause_for_web_search();
    stream.write_all(&pause_output).await?;
    let first_parsed = converter.parsed_chat_response();
    if first_parsed.finish_reason.is_none() {
        let failed = converter.fail(
            "上游响应缺少 finish_reason".to_string(),
            Some("stream_incomplete".to_string()),
        );
        stream.write_all(&failed).await?;
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "web_search.failed",
            serde_json::json!({
                "stage": "first_response",
                "reasonKind": "missing_finish_reason"
            }),
        );
        return Ok((
            Some("第一轮响应缺少 finish_reason".to_string()),
            converter.request_usage(),
            None,
            first_output_at_ms,
        ));
    }
    let (search_calls, first_has_client_tool) =
        match first_parsed.web_search_calls_with_client_tools() {
            Ok(calls) => calls,
            Err(error) => {
                let failed = converter.fail(
                    error.to_string(),
                    Some("web_search_call_invalid".to_string()),
                );
                stream.write_all(&failed).await?;
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "web_search.failed",
                    serde_json::json!({
                        "stage": "parse_first_response",
                        "argumentsValid": false
                    }),
                );
                return Ok((
                    Some(error.to_string()),
                    converter.request_usage(),
                    Some(error.to_string()),
                    first_output_at_ms,
                ));
            }
        };

    if search_calls.is_empty() {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "web_search.no_call_passthrough",
            serde_json::json!({ "callCount": 0 }),
        );
        let completed = converter.finish();
        stream.write_all(&completed).await?;
        let usage = converter.request_usage();
        record_chat_converter_usage(session_headers.thread_id, &converter);
        return Ok((None, usage, None, first_output_at_ms));
    }

    let mut current_chat_request = context.chat_request.clone();
    let mut current_parsed = first_parsed;
    let mut current_search_calls = search_calls;
    let mut current_has_client_tool = first_has_client_tool;
    let mut accumulated_search_outputs = Vec::new();
    let mut search_round = 1usize;
    // 上限限制的是单次用户请求内的 web_search 执行次数，可由前端设置调整。
    let max_rounds = usize::from(context.settings.web_search.max_rounds);

    loop {
        if search_round > 1 {
            let pause_output = converter.pause_for_web_search();
            stream.write_all(&pause_output).await?;
        }
        let query_count: usize = current_search_calls
            .iter()
            .map(|call| call.queries.len())
            .sum();
        let query_lengths = current_search_calls
            .iter()
            .flat_map(|call| call.queries.iter())
            .map(|query| query.chars().count())
            .collect::<Vec<_>>();
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "web_search.call_detected",
            serde_json::json!({
                "callCount": current_search_calls.len(),
                "queryCount": query_count,
                "searchRound": search_round,
                "argumentsValid": true,
                "queryLengths": query_lengths
            }),
        );
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "web_search.call_count",
            serde_json::json!({ "callCount": current_search_calls.len() }),
        );

        let search = crate::web_search::execute_web_search_calls_at(
            &context.settings.web_search,
            &current_search_calls,
            context.search_endpoint.as_deref(),
        );
        let search_outputs = match wait_with_web_search_keepalive(stream, Box::pin(search)).await {
            Ok(Ok(outputs)) => outputs,
            Ok(Err(error)) => {
                // 搜索 provider 失败只降级当前轮的 call item：
                // 已流式输出的 reasoning/text 不丢，前面轮次已完成的结果
                // 照常回填，响应仍以 completed 收尾。降级之后再问模型一次，
                // 让它把失败原因和已有信息的结论讲清楚，而不是直接没下文。
                let message = error.to_string();
                let degraded = converter
                    .degrade_web_search_calls("web_search_provider_failed", message.clone());
                stream.write_all(&degraded).await?;
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "web_search.degraded",
                    serde_json::json!({
                        "stage": "provider",
                        "searchRound": search_round,
                        "maxRounds": max_rounds
                    }),
                );
                if current_has_client_tool {
                    // 混合调用时不能把带客户端 tool_call 的 assistant 消息再发给模型：
                    // 那会留下未配对的客户端调用。搜索失败项和客户端工具一起交还 Codex。
                    let client_tools_done = converter.complete_client_tool_calls();
                    stream.write_all(&client_tools_done).await?;
                    if !accumulated_search_outputs.is_empty() {
                        let search_results =
                            converter.push_web_search_results(&accumulated_search_outputs);
                        stream.write_all(&search_results).await?;
                    }
                    let completed = converter.finish();
                    stream.write_all(&completed).await?;
                    log_web_search_turn_usage(&converter, search_round);
                    let usage = converter.request_usage();
                    record_chat_converter_usage(session_headers.thread_id, &converter);
                    return Ok((None, usage, None, first_output_at_ms));
                }
                let failed_outputs = failed_web_search_outputs(&current_search_calls, &message);
                let summary = finish_web_search_with_model_summary(
                    stream,
                    &mut converter,
                    &context,
                    session_headers,
                    &current_chat_request,
                    &current_parsed,
                    &failed_outputs,
                    &accumulated_search_outputs,
                    crate::web_search::WebSearchFollowupNotice::ProviderFailed {
                        search_round,
                        reason: message,
                    },
                    search_round,
                );
                Box::pin(summary).await?;
                return Ok((None, converter.request_usage(), None, first_output_at_ms));
            }
            Err(error) => {
                return Ok((
                    Some(error.to_string()),
                    converter.request_usage(),
                    Some(error.to_string()),
                    first_output_at_ms,
                ));
            }
        };
        let completed_calls = converter.complete_web_search_calls();
        stream.write_all(&completed_calls).await?;
        accumulated_search_outputs.extend(search_outputs.iter().cloned());

        if current_has_client_tool {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.mixed_client_tools_passthrough",
                serde_json::json!({
                    "searchCallCount": current_search_calls.len(),
                    "searchRound": search_round
                }),
            );
            // web_search 已收敛成 web_search_call；剩余客户端工具按原类型
            // （custom_tool_call / function_call）收敛后再写搜索结果，
            // 保证 done 事件按 output_index 顺序发出且工具项不被丢失。
            let client_tools_done = converter.complete_client_tool_calls();
            stream.write_all(&client_tools_done).await?;
            let search_results = converter.push_web_search_results(&accumulated_search_outputs);
            stream.write_all(&search_results).await?;
            let completed = converter.finish();
            stream.write_all(&completed).await?;
            log_web_search_turn_usage(&converter, search_round);
            let usage = converter.request_usage();
            record_chat_converter_usage(session_headers.thread_id, &converter);
            return Ok((None, usage, None, first_output_at_ms));
        }

        let retain_web_search_tool = search_round < max_rounds;
        // 每个 followup 都带一条内部提示：预算内告知剩余轮数，预算用尽要求
        // 立即收尾。只进上游请求，客户端可见的响应流里看不到这段文案。
        let followup_notice = if retain_web_search_tool {
            crate::web_search::WebSearchFollowupNotice::RoundsLeft {
                completed_rounds: search_round,
                max_rounds,
            }
        } else {
            crate::web_search::WebSearchFollowupNotice::Exhausted {
                completed_rounds: search_round,
                max_rounds,
            }
        };
        let followup_request =
            match crate::web_search::build_web_search_followup_request_with_web_search_tool(
                &current_chat_request,
                &current_parsed,
                &search_outputs,
                retain_web_search_tool,
                Some(followup_notice),
            ) {
                Ok(request) => request,
                Err(error) => {
                    let failed = converter.fail(
                        error.to_string(),
                        Some("web_search_followup_invalid".to_string()),
                    );
                    stream.write_all(&failed).await?;
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "web_search.failed",
                        serde_json::json!({
                            "stage": "build_followup",
                            "searchRound": search_round
                        }),
                    );
                    return Ok((
                        Some(error.to_string()),
                        converter.request_usage(),
                        Some(error.to_string()),
                        first_output_at_ms,
                    ));
                }
            };
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "web_search.followup_request",
            serde_json::json!({
                "messageCount": followup_request
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0),
                "toolCount": followup_request
                    .get("tools")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0),
                "searchRound": search_round,
                "retainWebSearchTool": retain_web_search_tool,
                "stream": true
            }),
        );
        if let Some(messages) = followup_request.get("messages").and_then(Value::as_array) {
            crate::context_usage::remember_request_boundary(
                session_headers.thread_id,
                followup_request
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                messages,
            );
        }

        let followup_send = send_web_search_followup_with_transient_retry(
            stream,
            &context,
            &followup_request,
            session_headers,
            search_round,
        );
        let mut followup = match Box::pin(followup_send).await {
            Ok(Ok(response)) => response,
            Ok(Err(mut failure)) => {
                let upstream_message = failure.response_error_summary().await;
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "web_search.followup_fallback",
                    serde_json::json!({
                        "stage": "followup",
                        "searchRound": search_round,
                        "statusCode": failure.status_code,
                        "errorKind": failure.error_kind,
                        "searchResultCount": accumulated_search_outputs.len(),
                        "message": upstream_message
                    }),
                );
                if failure.class == WebSearchFollowupFailureClass::Permanent {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "web_search.followup_fast_fail",
                        serde_json::json!({
                            "stage": "followup",
                            "searchRound": search_round,
                            "statusCode": failure.status_code,
                            "errorKind": failure.error_kind,
                            "message": upstream_message,
                            "summarySkipped": "permanent_error"
                        }),
                    );
                    let retry_label = if failure.retried {
                        "重试后仍为永久错误"
                    } else {
                        "永久错误"
                    };
                    let status_code = failure
                        .status_code
                        .map(|code| format!("HTTP {code}"))
                        .unwrap_or_else(|| "未知状态码".to_string());
                    let reason = format!(
                        "Web 搜索已完成，但模型 followup 请求因{retry_label}返回 {status_code}：{}；已按永久错误跳过模型总结请求，请重试。",
                        upstream_message
                    );
                    let failed_outputs = failed_web_search_outputs(&current_search_calls, &reason);
                    fail_web_search_after_permanent_followup_error(
                        stream,
                        &mut converter,
                        &failed_outputs,
                        &accumulated_search_outputs,
                        reason,
                    )
                    .await?;
                    let usage = converter.request_usage();
                    record_chat_converter_usage(session_headers.thread_id, &converter);
                    return Ok((None, usage, None, first_output_at_ms));
                }
                // followup 请求发送失败（连接/超时）：搜索已成功但模型读不到，
                // 瞬时错误已重试一次仍失败，走统一降级出口让模型基于已有结果给出总结。
                let summary = finish_web_search_with_model_summary(
                    stream,
                    &mut converter,
                    &context,
                    session_headers,
                    &current_chat_request,
                    &current_parsed,
                    &search_outputs,
                    &accumulated_search_outputs,
                    crate::web_search::WebSearchFollowupNotice::UpstreamFailed {
                        reason: upstream_message,
                    },
                    search_round,
                );
                Box::pin(summary).await?;
                let usage = converter.request_usage();
                record_chat_converter_usage(session_headers.thread_id, &converter);
                return Ok((None, usage, None, first_output_at_ms));
            }
            Err(error) => {
                return Ok((
                    Some(error.to_string()),
                    converter.request_usage(),
                    Some(error.to_string()),
                    first_output_at_ms,
                ));
            }
        };

        converter.resume_after_web_search(&current_parsed.id);
        if followup.is_stream {
            let response = followup.take_response()?;
            let followup_stream = forward_web_search_chat_stream(
                stream,
                &mut converter,
                Some(&mut first_output_at_ms),
                session_headers.thread_id,
                response.bytes_stream(),
            );
            if let Some(reason) = Box::pin(followup_stream).await? {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "web_search.failed",
                    serde_json::json!({
                        "stage": "followup_response",
                        "searchRound": search_round
                    }),
                );
                return Ok((
                    Some(reason.clone()),
                    converter.request_usage(),
                    Some(reason),
                    first_output_at_ms,
                ));
            }
            if !converter.saw_done() {
                let failed = converter.fail(
                    "Web 搜索后的模型响应在完成事件前结束".to_string(),
                    Some("stream_incomplete".to_string()),
                );
                stream.write_all(&failed).await?;
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "web_search.failed",
                    serde_json::json!({
                        "stage": "followup_response",
                        "searchRound": search_round,
                        "reasonKind": "stream_incomplete"
                    }),
                );
                return Ok((
                    Some("二段响应缺少完成事件".to_string()),
                    converter.request_usage(),
                    None,
                    first_output_at_ms,
                ));
            }
        } else {
            let mut response = followup.take_response()?;
            let body = crate::protocol_proxy::read_limited_upstream_body(
                &mut response,
                WEB_SEARCH_FOLLOWUP_BODY_LIMIT,
            )
            .await?;
            let parsed = match crate::web_search::parse_chat_response(&body, &followup.content_type)
            {
                Ok(parsed) => parsed,
                Err(error) => {
                    let failed = converter.fail(
                        error.to_string(),
                        Some("web_search_followup_invalid".to_string()),
                    );
                    stream.write_all(&failed).await?;
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "web_search.failed",
                        serde_json::json!({
                            "stage": "parse_followup",
                            "searchRound": search_round
                        }),
                    );
                    return Ok((
                        Some(error.to_string()),
                        converter.request_usage(),
                        Some(error.to_string()),
                        first_output_at_ms,
                    ));
                }
            };
            let output = converter.push_parsed_chat_response(&parsed);
            stream.write_all(&output).await?;
        }

        current_parsed = converter.parsed_chat_response();
        if current_parsed.finish_reason.is_none() {
            let failed = converter.fail(
                "Web 搜索后的模型响应缺少 finish_reason".to_string(),
                Some("stream_incomplete".to_string()),
            );
            stream.write_all(&failed).await?;
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.failed",
                serde_json::json!({
                    "stage": "followup_response",
                    "searchRound": search_round,
                    "reasonKind": "missing_finish_reason"
                }),
            );
            return Ok((
                Some("二段响应缺少 finish_reason".to_string()),
                converter.request_usage(),
                None,
                first_output_at_ms,
            ));
        }

        (current_search_calls, current_has_client_tool) =
            match current_parsed.web_search_calls_with_client_tools() {
                Ok(calls) => calls,
                Err(error) => {
                    let failed = converter.fail_web_search_calls(
                        error.to_string(),
                        Some("web_search_call_invalid".to_string()),
                    );
                    stream.write_all(&failed).await?;
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "web_search.failed",
                        serde_json::json!({
                            "stage": "parse_followup_response",
                            "searchRound": search_round,
                            "argumentsValid": false
                        }),
                    );
                    return Ok((
                        Some(error.to_string()),
                        converter.request_usage(),
                        Some(error.to_string()),
                        first_output_at_ms,
                    ));
                }
            };
        if current_search_calls.is_empty() {
            if current_has_client_tool {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "web_search.client_tool_after_search_passthrough",
                    serde_json::json!({
                        "searchResultCount": accumulated_search_outputs.len(),
                        "searchRound": search_round
                    }),
                );
                // 二段只带客户端工具时，先按原类型收敛工具项，再写搜索结果
                // message，保持 done 事件按 output_index 顺序发出。
                let client_tools_done = converter.complete_client_tool_calls();
                stream.write_all(&client_tools_done).await?;
                let search_results = converter.push_web_search_results(&accumulated_search_outputs);
                stream.write_all(&search_results).await?;
            }
            break;
        }
        if !retain_web_search_tool {
            // 工具声明已移除但模型仍发起下一次 web_search：只把该次调用
            // 落成 failed item，已完成轮次的结果照常回填，响应正常收尾。
            // 之后仍走统一降级出口：模型明确知道已达上限、必须现在收尾。
            let message = format!(
                "本次用户请求内 web_search 已达上限（{max_rounds}/{max_rounds}），该次调用未执行。\
                 请基于已返回的搜索结果直接作答；信息不足时说明缺什么，\
                 本请求内不要再次调用 web_search，收到下一条用户消息后可继续搜索。"
            );
            let degraded =
                converter.degrade_web_search_calls("web_search_round_limit", message.clone());
            stream.write_all(&degraded).await?;
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.degraded",
                serde_json::json!({
                    "stage": "round_limit",
                    "searchRound": search_round,
                    "maxRounds": max_rounds
                }),
            );
            let failed_outputs = failed_web_search_outputs(&current_search_calls, &message);
            let summary = finish_web_search_with_model_summary(
                stream,
                &mut converter,
                &context,
                session_headers,
                &followup_request,
                &current_parsed,
                &failed_outputs,
                &accumulated_search_outputs,
                crate::web_search::WebSearchFollowupNotice::Exhausted {
                    completed_rounds: search_round,
                    max_rounds,
                },
                search_round,
            );
            Box::pin(summary).await?;
            return Ok((None, converter.request_usage(), None, first_output_at_ms));
        }

        // 只继承消息历史；工具集继续从原始请求构建，避免多轮请求时丢失
        // 非搜索客户端工具。
        if let Some(messages) = followup_request.get("messages") {
            current_chat_request["messages"] = messages.clone();
        }
        search_round += 1;
    }

    let completed = converter.finish();
    stream.write_all(&completed).await?;
    log_web_search_turn_usage(&converter, search_round + 1);
    record_chat_converter_usage(session_headers.thread_id, &converter);
    Ok((None, converter.request_usage(), None, first_output_at_ms))
}

pub(crate) async fn forward_web_search_chat_stream<S, T, E>(
    stream: &mut tokio::net::TcpStream,
    converter: &mut crate::protocol_proxy::ChatSseToResponsesConverter,
    mut first_output_at_ms: Option<&mut Option<u64>>,
    live_request_id: Option<&str>,
    mut chunks: S,
) -> anyhow::Result<Option<String>>
where
    S: Stream<Item = Result<T, E>> + Unpin,
    T: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let sleep = tokio::time::sleep(WEB_SEARCH_KEEPALIVE_INTERVAL);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            chunk = chunks.next() => {
                match chunk {
                    Some(Ok(bytes)) => {
                        if let Some(first_output_at_ms) = first_output_at_ms.as_deref_mut() {
                            observe_protocol_proxy_output(
                                bytes.as_ref(),
                                first_output_at_ms,
                                live_request_id,
                            );
                        }
                        let output = converter.push_bytes(bytes.as_ref());
                        stream.write_all(&output).await?;
                        sleep
                            .as_mut()
                            .reset(tokio::time::Instant::now() + WEB_SEARCH_KEEPALIVE_INTERVAL);
                        if converter.has_failed() {
                            return Ok(Some("上游返回错误事件".to_string()));
                        }
                    }
                    Some(Err(error)) => {
                        let failed = converter.fail(
                            format!("上游响应流读取失败: {error}"),
                            Some("stream_error".to_string()),
                        );
                        stream.write_all(&failed).await?;
                        return Ok(Some(error.to_string()));
                    }
                    None => return Ok(None),
                }
            }
            _ = &mut sleep => {
                stream.write_all(WEB_SEARCH_KEEPALIVE).await?;
                sleep
                    .as_mut()
                    .reset(tokio::time::Instant::now() + WEB_SEARCH_KEEPALIVE_INTERVAL);
            }
        }
    }
}

const WEB_SEARCH_ERROR_MESSAGE_PREVIEW_LIMIT: usize = 1024;

fn bounded_web_search_followup_error_message(message: &str) -> String {
    let mut bounded = message
        .chars()
        .take(WEB_SEARCH_ERROR_MESSAGE_PREVIEW_LIMIT)
        .collect::<String>();
    if message.chars().count() > WEB_SEARCH_ERROR_MESSAGE_PREVIEW_LIMIT {
        bounded.push_str("...");
    }
    bounded
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static WEB_SEARCH_TEST_RETRY_DELAY: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) struct WebSearchTestRetryDelayGuard(Option<Duration>);

#[cfg(test)]
impl WebSearchTestRetryDelayGuard {
    pub(crate) fn disable() -> Self {
        Self(WEB_SEARCH_TEST_RETRY_DELAY.with(|delay| delay.replace(Some(Duration::ZERO))))
    }
}

#[cfg(test)]
impl Drop for WebSearchTestRetryDelayGuard {
    fn drop(&mut self) {
        WEB_SEARCH_TEST_RETRY_DELAY.with(|delay| delay.set(self.0));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WebSearchFollowupFailureClass {
    Transient,
    Permanent,
}

/// followup 原始请求失败。请求体由调用方保留，瞬时错误重试时原样复用。
struct WebSearchFollowupFailure {
    class: WebSearchFollowupFailureClass,
    error_kind: &'static str,
    status_code: Option<u16>,
    /// 包装响应只能取出一次。摘要单独缓存，供重试和回退共用且只读取一次。
    summary: Option<String>,
    response: Option<crate::protocol_proxy::UpstreamProxyResponse>,
    retried: bool,
}

impl WebSearchFollowupFailure {
    async fn response_error_summary(&mut self) -> String {
        if let Some(summary) = &self.summary {
            return summary.clone();
        }
        let Some(mut response) = self.response.take() else {
            return String::new();
        };
        let status_code = response.status_code;
        let content_type = response.content_type.clone();
        let error = async move {
            let body = response.read_body().await?;
            Ok::<_, anyhow::Error>(crate::protocol_proxy::upstream_error_message(
                status_code,
                &content_type,
                &body,
            ))
        }
        .await;
        let summary = match error {
            Ok(summary) => summary,
            Err(error) => format!("读取上游错误响应失败：{error}"),
        };
        self.summary = Some(summary.clone());
        summary
    }
}

fn classify_web_search_followup_send_error(send_error: &anyhow::Error) -> WebSearchFollowupFailure {
    let message = crate::protocol_proxy::error_chain(send_error);
    let error_kind = if message.contains("未返回响应头") {
        "header_timeout"
    } else {
        "network"
    };
    WebSearchFollowupFailure {
        class: WebSearchFollowupFailureClass::Transient,
        error_kind,
        status_code: None,
        summary: Some(message),
        response: None,
        retried: false,
    }
}

fn classify_web_search_followup_response(
    response: crate::protocol_proxy::UpstreamProxyResponse,
) -> Result<crate::protocol_proxy::UpstreamProxyResponse, WebSearchFollowupFailure> {
    let status_code = response.status_code;
    let class = match status_code {
        429 | 500..=599 => WebSearchFollowupFailureClass::Transient,
        400..=599 => WebSearchFollowupFailureClass::Permanent,
        _ => return Ok(response),
    };
    if response.is_success() {
        return Ok(response);
    }
    Err(WebSearchFollowupFailure {
        class,
        error_kind: "http_status",
        status_code: Some(status_code),
        summary: None,
        response: Some(response),
        retried: false,
    })
}

async fn send_web_search_followup_without_extra_retry(
    _stream: &mut tokio::net::TcpStream,
    context: &crate::protocol_proxy::WebSearchExecutionContext,
    request: &Value,
    session_headers: crate::protocol_proxy::ProxySessionHeaders<'_>,
    _search_round: usize,
) -> anyhow::Result<Result<crate::protocol_proxy::UpstreamProxyResponse, WebSearchFollowupFailure>>
{
    let send =
        crate::protocol_proxy::send_web_search_followup_request(context, request, session_headers)
            .await;
    let response = match send {
        Ok(response) => response,
        Err(error) => return Ok(Err(classify_web_search_followup_send_error(&error))),
    };
    Ok(classify_web_search_followup_response(response))
}

async fn send_web_search_followup_with_transient_retry(
    stream: &mut tokio::net::TcpStream,
    context: &crate::protocol_proxy::WebSearchExecutionContext,
    request: &Value,
    session_headers: crate::protocol_proxy::ProxySessionHeaders<'_>,
    search_round: usize,
) -> anyhow::Result<Result<crate::protocol_proxy::UpstreamProxyResponse, WebSearchFollowupFailure>>
{
    let first = send_web_search_followup_without_extra_retry(
        stream,
        context,
        request,
        session_headers,
        search_round,
    )
    .await?;
    let Err(mut failure) = first else {
        return Ok(first);
    };
    let class = failure.class;
    let upstream_error = failure.response_error_summary().await;
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "web_search.followup_retry_decision",
        serde_json::json!({
            "stage": "followup",
            "searchRound": search_round,
            "attempt": 1,
            "statusCode": failure.status_code,
            "errorKind": failure.error_kind,
            "errorClass": match class {
                WebSearchFollowupFailureClass::Transient => "transient",
                WebSearchFollowupFailureClass::Permanent => "permanent",
            },
            "retry": class == WebSearchFollowupFailureClass::Transient,
            "delaySeconds": match class {
                WebSearchFollowupFailureClass::Transient => {
                    web_search_transient_retry_delay().as_secs()
                }
                WebSearchFollowupFailureClass::Permanent => 0,
            },
            "message": bounded_web_search_followup_error_message(&upstream_error)
        }),
    );
    if class == WebSearchFollowupFailureClass::Permanent {
        return Ok(Err(failure));
    }
    wait_with_web_search_keepalive(
        stream,
        Box::pin(tokio::time::sleep(web_search_transient_retry_delay())),
    )
    .await?;
    let mut retried = send_web_search_followup_without_extra_retry(
        stream,
        context,
        request,
        session_headers,
        search_round,
    )
    .await?;
    if let Err(retry_failure) = retried.as_mut() {
        let retry_message = retry_failure.response_error_summary().await;
        failure.summary = Some(
            if failure.status_code.is_some() && retry_failure.status_code.is_some() {
                format!("{retry_message}（重试后）")
            } else {
                format!(
                    "{retry_message}（首次请求：{}）",
                    bounded_web_search_followup_error_message(&upstream_error)
                )
            },
        );
        failure.class = retry_failure.class;
        failure.retried = true;
        retried = Err(failure);
    }
    let (retry_succeeded, retry_status_code, retry_error_kind, retry_error_class) = match &retried {
        Ok(response) => (true, Some(response.status_code), None, None),
        Err(retry_failure) => (
            false,
            retry_failure.status_code,
            Some(retry_failure.error_kind),
            Some(match retry_failure.class {
                WebSearchFollowupFailureClass::Transient => "transient",
                WebSearchFollowupFailureClass::Permanent => "permanent",
            }),
        ),
    };
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "web_search.followup_retry_result",
        serde_json::json!({
            "stage": "followup",
            "searchRound": search_round,
            "attempt": 1,
            "statusCode": retry_status_code,
            "errorKind": retry_error_kind,
            "errorClass": retry_error_class,
            "succeeded": retry_succeeded
        }),
    );
    Ok(retried)
}

/// web_search 多轮编排会把一次用户请求拆成多次上游调用。最终响应只上报
/// 最近一轮 usage，这里补记跨轮累计，避免真实计费消耗从诊断面消失。
fn log_web_search_turn_usage(
    converter: &crate::protocol_proxy::ChatSseToResponsesConverter,
    upstream_request_count: usize,
) {
    let (Some(turn_usage), Some(latest_round_usage)) =
        (converter.turn_usage(), converter.latest_usage())
    else {
        return;
    };
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "web_search.turn_usage",
        serde_json::json!({
            "upstreamRequestCount": upstream_request_count,
            "turnUsage": turn_usage,
            "latestRoundUsage": latest_round_usage,
        }),
    );
}

async fn fail_web_search_with_results(
    stream: &mut tokio::net::TcpStream,
    converter: &mut crate::protocol_proxy::ChatSseToResponsesConverter,
    accumulated_search_outputs: &[crate::web_search::WebSearchToolOutput],
    message: String,
) -> anyhow::Result<()> {
    // 没有任何已完成结果时（例如第一轮 provider 就失败）不回填空摘要，
    // 总结请求失败不能伪装成 completed，否则客户端只会停在前置说明。
    if !accumulated_search_outputs.is_empty() {
        let search_results = converter.push_web_search_results(accumulated_search_outputs);
        stream.write_all(&search_results).await?;
    }
    let failed = converter.fail(message, Some("web_search_summary_unavailable".to_string()));
    stream.write_all(&failed).await?;
    Ok(())
}

pub(crate) fn mark_web_search_summary_fallback(
    converter: &mut crate::protocol_proxy::ChatSseToResponsesConverter,
    search_round: usize,
) {
    converter.set_final_response_metadata(serde_json::json!({
        "codex_plus_web_search": { "answer_source": "summary_fallback" }
    }));
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "web_search.summary_fallback_answer",
        serde_json::json!({
            "stage": "summary",
            "searchRound": search_round,
            "answerSource": "summary_fallback"
        }),
    );
}

async fn fail_web_search_after_permanent_followup_error(
    stream: &mut tokio::net::TcpStream,
    converter: &mut crate::protocol_proxy::ChatSseToResponsesConverter,
    failed_outputs: &[crate::web_search::WebSearchToolOutput],
    accumulated_search_outputs: &[crate::web_search::WebSearchToolOutput],
    reason: String,
) -> anyhow::Result<()> {
    let failure_outputs = if accumulated_search_outputs.is_empty() {
        failed_outputs
    } else {
        accumulated_search_outputs
    };
    fail_web_search_with_results(stream, converter, failure_outputs, reason).await
}

fn failed_web_search_outputs(
    calls: &[crate::web_search::WebSearchToolCall],
    message: &str,
) -> Vec<crate::web_search::WebSearchToolOutput> {
    calls
        .iter()
        .map(|call| {
            let mut content = String::new();
            for query in &call.queries {
                if !content.is_empty() {
                    content.push_str("\n\n");
                }
                content.push_str(&format!(
                    "Web search failed for query: {query}\nError: {message}"
                ));
            }
            if content.is_empty() {
                content.push_str(&format!("Web search failed.\nError: {message}"));
            }
            crate::web_search::WebSearchToolOutput {
                call_id: call.call_id.clone(),
                queries: call.queries.clone(),
                content: content.clone(),
                summary: content,
            }
        })
        .collect()
}

/// 三类降级的统一出口：把失败原因与已取得的搜索结果一起交给模型，
/// 让它产出最终总结，而不是只回填摘要后直接 `response.completed`。
///
/// 旧行为（`complete_web_search_with_results`）只把摘要写给客户端，模型侧
/// 对失败与结果都一无所知，用户看到的就是「工具调用完突然没下文」。这里
/// 在降级之后再发一次**去掉 web_search 工具**的收尾请求，让模型把
/// 「出了什么事 + 基于已有信息能答什么」讲清楚。
///
/// 收尾请求本身失败时保留已取得的搜索摘要，并显式返回 response.failed，
/// 避免模型没有生成最终回答却被客户端当成正常完成。
async fn finish_web_search_with_model_summary(
    stream: &mut tokio::net::TcpStream,
    converter: &mut crate::protocol_proxy::ChatSseToResponsesConverter,
    context: &crate::protocol_proxy::WebSearchExecutionContext,
    session_headers: crate::protocol_proxy::ProxySessionHeaders<'_>,
    chat_request: &Value,
    parsed: &crate::web_search::ParsedChatResponse,
    request_search_outputs: &[crate::web_search::WebSearchToolOutput],
    client_search_outputs: &[crate::web_search::WebSearchToolOutput],
    notice: crate::web_search::WebSearchFollowupNotice,
    search_round: usize,
) -> anyhow::Result<()> {
    let max_rounds = usize::from(context.settings.web_search.max_rounds);
    let summary_is_fallback = matches!(
        &notice,
        crate::web_search::WebSearchFollowupNotice::UpstreamFailed { .. }
    );
    let summary_request =
        match crate::web_search::build_web_search_followup_request_with_web_search_tool(
            chat_request,
            parsed,
            request_search_outputs,
            false,
            Some(notice.clone()),
        ) {
            Ok(request) => request,
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "web_search.summary_fallback",
                    serde_json::json!({
                        "stage": "build_summary",
                        "searchRound": search_round,
                        "maxRounds": max_rounds,
                        "message": error.to_string()
                    }),
                );
                return fail_web_search_with_results(
                    stream,
                    converter,
                    client_search_outputs,
                    format!("Web 搜索后的模型总结请求构造失败：{error}，请重试。"),
                )
                .await;
            }
        };
    if let Some(messages) = summary_request.get("messages").and_then(Value::as_array) {
        crate::context_usage::remember_request_boundary(
            session_headers.thread_id,
            summary_request
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(""),
            messages,
        );
    }
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "web_search.summary_request",
        serde_json::json!({
            "messageCount": summary_request
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0),
            "searchRound": search_round,
            "maxRounds": max_rounds,
            "resultCount": request_search_outputs.len()
        }),
    );

    let mut summary = match wait_with_web_search_keepalive(
        stream,
        Box::pin(crate::protocol_proxy::send_web_search_followup_request(
            context,
            &summary_request,
            session_headers,
        )),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.summary_fallback",
                serde_json::json!({
                    "stage": "send_summary",
                    "searchRound": search_round,
                    "maxRounds": max_rounds,
                    "message": error.to_string()
                }),
            );
            return fail_web_search_with_results(
                stream,
                converter,
                client_search_outputs,
                format!("Web 搜索已完成，但模型总结请求发送失败：{error}，请重试。"),
            )
            .await;
        }
        Err(error) => return Err(error),
    };
    if !summary.is_success() {
        let status_code = summary.status_code;
        let mut response = summary.take_response()?;
        let body = match crate::protocol_proxy::read_limited_upstream_body(
            &mut response,
            WEB_SEARCH_FOLLOWUP_BODY_LIMIT,
        )
        .await
        {
            Ok(body) => body,
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "web_search.summary_fallback",
                    serde_json::json!({
                        "stage": "read_summary_error",
                        "searchRound": search_round,
                        "maxRounds": max_rounds,
                        "message": error.to_string()
                    }),
                );
                return fail_web_search_with_results(
                    stream,
                    converter,
                    client_search_outputs,
                    format!("Web 搜索已完成，但读取上游错误响应失败：{error}，请重试。"),
                )
                .await;
            }
        };
        let upstream_message = crate::protocol_proxy::upstream_error_message(
            status_code,
            &summary.content_type,
            &body,
        );
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "web_search.summary_fallback",
            serde_json::json!({
                "stage": "send_summary",
                "searchRound": search_round,
                "maxRounds": max_rounds,
                "statusCode": status_code,
                "message": upstream_message
            }),
        );
        return fail_web_search_with_results(
            stream,
            converter,
            client_search_outputs,
            format!(
                "Web 搜索已完成，但模型总结请求返回 HTTP {status_code}：{upstream_message}，请重试。"
            ),
        )
        .await;
    }

    // 总结响应先完整解析再下发，避免转发部分内容后才发现总结无效。
    let mut response = summary.take_response()?;
    let body = match crate::protocol_proxy::read_limited_upstream_body(
        &mut response,
        WEB_SEARCH_FOLLOWUP_BODY_LIMIT,
    )
    .await
    {
        Ok(body) => body,
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.summary_fallback",
                serde_json::json!({
                    "stage": "read_summary",
                    "searchRound": search_round,
                    "maxRounds": max_rounds,
                    "message": error.to_string()
                }),
            );
            return fail_web_search_with_results(
                stream,
                converter,
                client_search_outputs,
                format!("Web 搜索已完成，但模型总结响应读取失败：{error}，请重试。"),
            )
            .await;
        }
    };
    let summary_parsed = match crate::web_search::parse_chat_response(&body, &summary.content_type)
    {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.summary_fallback",
                serde_json::json!({
                    "stage": "parse_summary",
                    "searchRound": search_round,
                    "maxRounds": max_rounds,
                    "message": error.to_string()
                }),
            );
            return fail_web_search_with_results(
                stream,
                converter,
                client_search_outputs,
                format!("Web 搜索已完成，但模型总结响应解析失败：{error}，请重试。"),
            )
            .await;
        }
    };
    let (summary_search_calls, summary_has_client_tool) =
        match summary_parsed.web_search_calls_with_client_tools() {
            Ok(calls) => calls,
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "web_search.summary_fallback",
                    serde_json::json!({
                        "stage": "parse_summary_calls",
                        "searchRound": search_round,
                        "maxRounds": max_rounds,
                        "message": error.to_string()
                    }),
                );
                return fail_web_search_with_results(
                    stream,
                    converter,
                    client_search_outputs,
                    format!("Web 搜索已完成，但模型总结中的工具调用无效：{error}，请重试。"),
                )
                .await;
            }
        };
    let has_summary_text = summary_parsed
        .message
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty());
    if summary_parsed.finish_reason.is_none() || !summary_search_calls.is_empty() {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "web_search.summary_fallback",
            serde_json::json!({
                "stage": "invalid_summary",
                "searchRound": search_round,
                "maxRounds": max_rounds,
                "finishReason": summary_parsed.finish_reason,
                "searchCallCount": summary_search_calls.len()
            }),
        );
        return fail_web_search_with_results(
            stream,
            converter,
            client_search_outputs,
            "Web 搜索已完成，但模型总结响应不完整或仍要求搜索，请重试。".to_string(),
        )
        .await;
    }
    if !has_summary_text && !summary_has_client_tool {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "web_search.summary_fallback",
            serde_json::json!({
                "stage": "empty_summary",
                "searchRound": search_round,
                "maxRounds": max_rounds
            }),
        );
        return fail_web_search_with_results(
            stream,
            converter,
            client_search_outputs,
            "Web 搜索已完成，但模型返回了空总结，请重试。".to_string(),
        )
        .await;
    }

    if !client_search_outputs.is_empty() {
        let search_results = converter.push_web_search_results(client_search_outputs);
        stream.write_all(&search_results).await?;
    }
    // 收尾请求成功：模型的总结按普通二段响应转发，客户端能看到最终答案。
    converter.resume_after_web_search(&parsed.id);
    if summary_is_fallback {
        mark_web_search_summary_fallback(converter, search_round);
    }
    let output = converter.push_parsed_chat_response(&summary_parsed);
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "web_search.summary_response",
        serde_json::json!({
            "searchRound": search_round,
            "maxRounds": max_rounds,
            "finishReason": summary_parsed.finish_reason,
            "contentLength": summary_parsed
                .message
                .get("content")
                .and_then(Value::as_str)
                .map(str::len)
                .unwrap_or(0),
            "outputLength": output.len()
        }),
    );
    stream.write_all(&output).await?;
    let completed = converter.finish();
    stream.write_all(&completed).await?;
    record_chat_converter_usage(session_headers.thread_id, converter);
    Ok(())
}
