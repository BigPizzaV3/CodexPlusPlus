use serde_json::Value;

use super::{SseSink, observe_protocol_proxy_output};

pub(crate) async fn forward_buffered_protocol_proxy_stream<S: SseSink>(
    stream: &mut S,
    body: &[u8],
    wire_api: crate::protocol_proxy::UpstreamWireApi,
    request: Option<&Value>,
    _thread_id: Option<&str>,
    foreign_client: bool,
    live_request_id: Option<&str>,
    final_response_usage: &mut Option<crate::request_log::FinalResponseUsage>,
) -> anyhow::Result<(
    Option<String>,
    Option<crate::request_log::RequestUsage>,
    Option<String>,
    Option<u64>,
)> {
    if wire_api != crate::protocol_proxy::UpstreamWireApi::Responses {
        stream.send(body).await?;
        return Ok((None, None, None, None));
    }
    let mut first_output_at_ms = None;
    observe_protocol_proxy_output(body, &mut first_output_at_ms, live_request_id);
    let mut transformer = crate::protocol_proxy::ResponsesSseTransformer::for_request(request)
        .filling_message_phase(crate::protocol_proxy::message_phase_fill_enabled())
        .stripping_backend_events(foreign_client);
    let mut output = transformer.push_bytes(body);
    output.extend(transformer.flush_pending());
    if !output.is_empty() {
        stream.send(&output).await?;
    }
    let usage = transformer.take_usage();
    let detail = transformer.take_failure_detail();
    *final_response_usage = transformer.final_response_usage();
    Ok((None, usage, detail, first_output_at_ms))
}
