use serde_json::Value;
use tokio::io::AsyncWriteExt;

use super::{ExtensionResponseSink, ProxyRequestLog, SseSink, observe_protocol_proxy_output};
use crate::protocol_proxy::{ProxySessionHeaders, UpstreamProxyResponse};
use crate::request_log::FinalResponseUsage;

pub(crate) fn is_benign_shutdown_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::ConnectionAborted
    )
}

/// HTTP 头已写出。只有中间件和末尾事件都正常写出后，才确认交付；
/// 客户端收到完成事件后立即关闭 TCP（Windows 上 `shutdown()` 可能报 WSAECONNRESET）
/// 不应把已完成的 200 流误记为「响应流未完成」（#3952）。
pub(super) async fn deliver_http_stream(
    stream: &mut tokio::net::TcpStream,
    upstream: &mut UpstreamProxyResponse,
    path: &str,
    request: Option<&Value>,
    session_headers: ProxySessionHeaders<'_>,
    foreign_client: bool,
    log: &mut ProxyRequestLog,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    let id = log.entry.id.clone();
    let redaction = log.redaction.take().filter(|session| session.has_replacements());
    let mut capture = super::DownstreamCaptureSink {
        inner: stream,
        live_request_id: &id,
        restorer: redaction.as_ref().map(|session| session.stream_restorer(true)),
        utf8_pending: Vec::new(),
    };
    let mut sink = ExtensionResponseSink::new(&mut capture, path, request).await;
    let mut terminal = None;
    let result = forward_upstream_stream(
        &mut sink, upstream, request, session_headers, session_headers.thread_id,
        foreign_client, &mut terminal, log,
    ).await?;
    log.deliver(sink.finish()).await?;
    log.deliver(sink.inner.finish()).await?;
    if result.0.is_none() {
        log.record_stream(None, None, None);
        if sink.is_unmodified() {
            log.record_final_response(terminal);
        }
    }
    if let Err(error) = sink.inner.inner.shutdown().await
        && !(result.0.is_none() && is_benign_shutdown_error(&error))
    {
        return Err(error.into());
    }
    Ok(result)
}

/// 普通、缓冲和搜索流共享同一条 Responses 输出链。用量一经观察就保留在日志里，
/// 这样即使下游中断，也不会丢失上游已计费的用量。
pub(crate) async fn forward_upstream_stream<S: SseSink>(
    sink: &mut S,
    upstream: &mut UpstreamProxyResponse,
    request: Option<&Value>,
    session_headers: ProxySessionHeaders<'_>,
    thread_id: Option<&str>,
    foreign_client: bool,
    terminal: &mut Option<FinalResponseUsage>,
    log: &mut ProxyRequestLog,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    let id = log.entry.id.clone();
    let (failure, detail, first_output) = if let Some(body) = upstream.buffered_body.take() {
        let mut first_output = None;
        observe_protocol_proxy_output(&body, &mut first_output, Some(&id));
        let mut transformer = crate::protocol_proxy::ResponsesSseTransformer::for_request(request)
            .filling_message_phase(crate::protocol_proxy::message_phase_fill_enabled())
            .stripping_backend_events(foreign_client);
        let mut output = transformer.push_bytes(&body);
        output.extend(transformer.flush_eof());
        let chat = upstream.request_trace.as_ref().and_then(|trace| trace.buffered_chat_usage.as_deref());
        if let Some(chat) = chat {
            *terminal = None;
            log.entry.usage = chat.request.clone();
        } else {
            *terminal = transformer.final_response_usage();
            // JSON 重放前已按原上游协议记账，优先保留其缓存计量和服务等级。
            log.entry.usage = log.entry.usage.take().or_else(|| transformer.take_usage());
        }
        let detail = transformer.take_failure_detail();
        let failure = transformer.finish();
        if let Some(reason) = failure.as_deref() {
            log.record_stream(Some(reason), None, detail.clone());
        }
        super::send_downstream_chunk(sink, &output, log).await?;
        if let Some(chat) = chat && failure.is_none() {
            *terminal = chat.terminal.clone();
            if let Some(usage) = &chat.context {
                crate::context_usage::record_usage(thread_id, &chat.model, usage);
            }
        }
        (failure, detail, first_output)
    } else if let Some(context) = upstream.web_search_context.take() {
        let wait = super::UpstreamWait::new(Some(&id), &context.settings);
        super::web_search_stream::forward_web_search_protocol_proxy_stream(
            sink, upstream, context, session_headers, wait, terminal, log,
        ).await?
    } else {
        let prefix = std::mem::take(&mut upstream.stream_prefix);
        super::forward_protocol_proxy_stream_for_client_with_live_request(
            sink, &prefix, upstream.take_response()?, upstream.wire_api, request,
            thread_id, foreign_client, Some(&id), terminal, log,
        ).await?
    };
    if let Some(at) = first_output {
        log.mark_first_token_at(at);
    }
    Ok((failure, detail))
}
