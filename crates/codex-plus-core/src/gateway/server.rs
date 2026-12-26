//! 网关的 HTTP 入口：`/gw/<agent>/...`。
//!
//! | 路径 | Agent | 说明 |
//! |---|---|---|
//! | `POST /gw/claude/v1/messages` | Claude Code | Anthropic Messages |
//! | `POST /gw/claude/v1/messages/count_tokens` | Claude Code | token 计数 |
//! | `GET /gw/claude/v1/models` | Claude Code | 模型列表（Anthropic 格式） |
//! | `POST /gw/grok/v1/responses` | Grok | Responses，复用 Codex 代理的输出链路 |
//! | `GET /gw/grok/v1/models` | Grok | 模型列表（OpenAI 格式） |
//! | `POST /gw/codex/v1/responses` | Codex | Responses，同上（保留 ChatGPT 订阅后端的私有事件） |
//! | `POST /gw/codex/v1/files`、`DELETE /gw/codex/v1/files/{id}` | Codex | 供应商开启 `responsesFiles` 后，显式指定上传供应商或单独确认默认上传目标 |
//! | `POST /gw/<agent>/v1/images/generations`、`/images/edits` | 任意 | 生图，发给这个 Agent 的「生图模型」（见 [`crate::gateway::images`]） |
//!
//! 身份靠路径，鉴权靠网关签发给该 Agent 的本地 token（`x-api-key` 或 `Authorization: Bearer`）。

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::gateway::agents;
use crate::gateway::anthropic_inbound;
use crate::gateway::anthropic_outbound::{
    ResponsesSseToAnthropicSse, anthropic_error_body, anthropic_message_to_sse,
    responses_json_to_anthropic,
};
use crate::gateway::key_pool::{self, KeySlot};
use crate::gateway::pipeline::{
    self, AnthropicPassthrough, GatewayRequest, GatewayUpstream, NativeAnthropicResponse,
};
use crate::gateway::route;
use crate::gateway::store::{GatewaySettings, GatewayStore, token_matches};
use crate::launcher::{
    ProxyOpener, ProxyRequestLog, SseSink, current_time_ms,
    decode_protocol_proxy_request_body_owned, handle_protocol_proxy_connection,
    header_value_from_headers, log_helper_response, non_stream_body_to_responses, proxy_memory,
    write_http_response,
};
use crate::protocol_proxy::{ProxySessionHeaders, UpstreamProxyResponse, UpstreamWireApi};
use crate::settings::SettingsStore;
use crate::tools::ToolId;

const JSON: &str = "application/json; charset=utf-8";
/// 上游错误体最多读这么多（#3362）：上游异常时可能回一整页 HTML 或超长原文，不必整段收进内存。
const ERROR_BODY_READ_LIMIT: usize = 4 * 1024 * 1024;
/// 与 protocol_proxy 里压缩触发项的类型一致：裁剪流式上下文时要保留它。
const COMPACTION_TRIGGER_TYPE: &str = "compaction_trigger";

/// 按上限读取响应体。返回的布尔值表示是否因超限被截断（此时不再继续读剩余部分）。
async fn read_capped(
    mut response: reqwest::Response,
    limit: usize,
) -> reqwest::Result<(Vec<u8>, bool)> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let room = limit - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            return Ok((body, true));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, false))
}

/// 流式回调（响应中间件、工具还原、非流式转换）用的请求上下文。
///
/// 长请求不再整份克隆 Responses 正文：只复制裁剪后留得下的部分（顶层字段、最后一条用户消息、
/// 工具搜索输出和压缩触发项），其余 input 项保留占位。与直连代理对长请求的裁剪口径一致
/// （见 `crate::protocol_proxy::trim_response_context`）。
fn stream_context(responses_body: &Value, raw_body_len: usize) -> Value {
    if raw_body_len < crate::launcher::LARGE_REQUEST_BYTES {
        return responses_body.clone();
    }
    let Some(map) = responses_body.as_object() else {
        return responses_body.clone();
    };
    let mut slim = serde_json::Map::with_capacity(map.len());
    for (key, value) in map {
        let value = if key == "input" {
            match value.as_array() {
                Some(items) => {
                    let last_user = items.iter().rposition(|item| {
                        item.get("role").and_then(Value::as_str) == Some("user")
                    });
                    Value::Array(
                        items
                            .iter()
                            .enumerate()
                            .map(|(index, item)| {
                                let keep = Some(index) == last_user
                                    || matches!(
                                        item.get("type").and_then(Value::as_str),
                                        Some("tool_search_output" | COMPACTION_TRIGGER_TYPE)
                                    );
                                if keep { item.clone() } else { Value::Null }
                            })
                            .collect(),
                    )
                }
                None => Value::Null,
            }
        } else {
            value.clone()
        };
        slim.insert(key.clone(), value);
    }
    let mut slim = Value::Object(slim);
    crate::protocol_proxy::trim_response_context(&mut slim);
    slim
}

/// 本机提交余量不足：按客户端的错误格式回 503，带 local_memory_pressure 标记（#3362）。
async fn write_memory_pressure(
    stream: &mut tokio::net::TcpStream,
    dialect: &Dialect,
) -> anyhow::Result<()> {
    let mut body = dialect.error_body(503, proxy_memory::PRESSURE_MESSAGE);
    // Gemini 的 error.code 是数字状态码，不改写；其余格式补上字符串 code。
    if !matches!(dialect, Dialect::Gemini { .. })
        && let Some(error) = body.get_mut("error").and_then(Value::as_object_mut)
    {
        error.insert(
            "code".to_string(),
            Value::String(proxy_memory::PRESSURE_CODE.to_string()),
        );
    }
    proxy_memory::write_pressure_response_with_body(stream, JSON, &serde_json::to_vec(&body)?).await
}

/// #3839：同一绑定也供 Copilot 使用，只有独立 Claude 窗口请求另一套发现列表。
pub const VSCODE_CLAUDE_HEADER: &str = "x-codex-plus-vscode-claude";
const VSCODE_CLAUDE_PREFIX: &str = "claude-cpx-vscode-";

/// SDK 只发现名称中带 claude 或 anthropic 的模型；VS Code 还会去掉 Claude 版本的
/// 日期并替换点号。传输名按原始 ID 生成，组改名、列表换序、重启均不受影响。
pub fn vscode_claude_model(model: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{VSCODE_CLAUDE_PREFIX}{:x}", Sha256::digest(model.as_bytes()))
}

fn is_vscode(agent: &ToolId) -> bool {
    matches!(agent.as_str(), "vscode" | "vscode-insiders")
}

fn restore_vscode_claude_model(
    gateway: &GatewaySettings,
    agent: &ToolId,
    request: &mut Value,
) -> Result<(), &'static str> {
    if is_vscode(agent)
        && let Some(Value::String(id)) = request.get_mut("model")
        && id.trim_start().starts_with(VSCODE_CLAUDE_PREFIX)
    {
        let (alias, _) = crate::model_suffix::parse_model_suffix(id);
        // 仅处理本机生成的完整传输名，供应商模型也可能恰好以同一前缀开头。
        let suffix = &alias[VSCODE_CLAUDE_PREFIX.len()..];
        if suffix.len() != 64 || !suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(());
        }
        // SDK 会缓存发现结果。已移除的别名不能按未知模型策略偷偷落到默认模型。
        *id = exposed_models(gateway, agent)
            .into_iter()
            .find(|model| vscode_claude_model(model).eq_ignore_ascii_case(&alias))
            .ok_or("VS Code 的网关模型已不可用，请刷新列表后重新选择")?;
    }
    Ok(())
}

/// 把 `/gw/claude/v1/messages` 拆成 (Agent, `/messages`)：去掉 `/v1` 前缀，兼容不带版本的写法。
pub fn split_gateway_path(path: &str) -> Option<(ToolId, String)> {
    let rest = path.strip_prefix("/gw/")?;
    let (agent, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let agent = ToolId::parse(agent);
    if matches!(agent, ToolId::Unknown(_)) && !crate::gateway::agents::is_generic(&agent) {
        return None;
    }
    let tail = format!("/{tail}");
    // 只去掉完整的 `/v1` 段：Gemini 的 `/v1beta/...` 原样保留。
    let tail = match tail.strip_prefix("/v1") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') || rest.starts_with('?') => rest,
        _ => &tail,
    };
    let tail = if tail.is_empty() { "/" } else { tail };
    Some((agent, tail.trim_end_matches('/').to_string()))
}

/// 查询串里的参数（不解码，token 只有 URL 安全字符）。
fn query_param(path: &str, name: &str) -> Option<String> {
    let (_, query) = path.split_once('?')?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name && !value.is_empty()).then(|| value.to_string())
    })
}

/// Anthropic 官方客户端（Claude Desktop）的连通性探针：`HEAD|GET /api/hello`。
/// 这类请求不带认证头，按 liveness 放行（见 `handle` 里的 #3096 注释）。
fn is_unauthenticated_health_probe(method: &str, tail: &str) -> bool {
    matches!(method, "HEAD" | "GET") && tail == "/api/hello"
}

fn client_token(headers: &str) -> Option<String> {
    if let Some(key) = header_value_from_headers(headers, "x-api-key")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        return Some(key);
    }
    header_value_from_headers(headers, "authorization").and_then(|value| {
        let value = value.trim();
        value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
            .map(|token| token.trim().to_string())
    })
}

async fn write_error(
    stream: &mut tokio::net::TcpStream,
    agent: &ToolId,
    status: u16,
    message: &str,
) -> anyhow::Result<()> {
    let body = match agent {
        ToolId::Claude => anthropic_error_body(status, message),
        _ => json!({ "error": { "message": message, "type": "gateway_error", "code": status } }),
    };
    write_http_response(
        stream,
        &crate::protocol_proxy::http_status_line(status),
        JSON,
        &serde_json::to_vec(&body)?,
    )
    .await?;
    stream.shutdown().await?;
    Ok(())
}

async fn write_files_response(
    stream: &mut tokio::net::TcpStream,
    result: Result<(u16, Value), (u16, &'static str)>,
) -> anyhow::Result<()> {
    let (status, reply) = match result {
        Ok(reply) => reply,
        Err((status, message)) => return write_error(stream, &ToolId::Codex, status, message).await,
    };
    write_http_response(
        stream,
        &crate::protocol_proxy::http_status_line(status),
        JSON,
        &serde_json::to_vec(&reply)?,
    )
    .await?;
    stream.shutdown().await?;
    Ok(())
}

/// `/gw/*` 的总入口，由 helper 连接处理函数调用。
///
/// 正文按值传入：helper 把已经收完的缓冲整份移交进来，解码时直接变成 String，
/// 不再在整个流式响应期间另外保留一份原文（#3362）。
pub(crate) async fn handle(
    stream: &mut tokio::net::TcpStream,
    method: &str,
    path: &str,
    headers: &str,
    body: impl Into<Vec<u8>>,
    read_ahead: Vec<u8>,
    remote_addr_text: Option<String>,
) -> anyhow::Result<()> {
    let body: Vec<u8> = body.into();
    // `path` 带查询串：取出 Gemini 的 `?key=` 后去掉，后面的日志、路由都只用路径。
    let query_key = query_param(path, "key");
    let path = path.split('?').next().unwrap_or(path);
    let Some((agent, tail)) = split_gateway_path(path) else {
        return write_error(stream, &ToolId::Claude, 404, "未知的本地服务路径").await;
    };
    if method == "OPTIONS" {
        write_http_response(stream, "204 No Content", JSON, &[]).await?;
        stream.shutdown().await?;
        return Ok(());
    }
    // 路由组按 Agent 各自一份（#2972）：这次请求从头到尾只看这个 Agent 的那份。
    let gateway = GatewayStore::default()
        .load()
        .unwrap_or_default()
        .with_extension_providers()
        .into_agent_scope(&agent);
    let Some(binding) = gateway.active_binding(&agent) else {
        let message = format!(
            "Codex++ 本地服务模式没有为 {} 开启，请在 Codex++ 里打开本地服务模式或切回直连供应商",
            crate::tools::tool_display_name(&agent)
        );
        return write_error(stream, &agent, 503, &message).await;
    };
    // Anthropic 官方客户端（Claude Desktop）的连通性探针：`HEAD|GET /api/hello`
    // 不带任何认证。它在真实推理请求之前发出，回 401 会被客户端当成「网关不可达」，
    // 造成明明 POST /v1/messages 正常、连接状态却偶发显示断线的误报（#3096）。
    // 按 liveness 处理：直接回 200 空响应，不泄露任何配置或 token 信息。
    if is_unauthenticated_health_probe(method, &tail) {
        log_helper_response(
            "gateway.health_probe",
            method,
            path,
            "200 OK",
            remote_addr_text,
        );
        write_http_response(stream, "200 OK", JSON, &[]).await?;
        stream.shutdown().await?;
        return Ok(());
    }
    // Gemini 客户端把 Key 放在 `x-goog-api-key` 或查询串 `?key=` 里。
    let provided = client_token(headers)
        .or_else(|| header_value_from_headers(headers, "x-goog-api-key"))
        .or(query_key)
        .unwrap_or_default();
    if !token_matches(&binding.token, provided.trim()) {
        log_helper_response(
            "gateway.unauthorized",
            method,
            path,
            "401 Unauthorized",
            remote_addr_text,
        );
        return write_error(
            stream,
            &agent,
            401,
            "本地服务 token 无效，请在 Codex++ 里重新应用本地服务模式",
        )
        .await;
    }
    // 查询串（Gemini 的 `?alt=sse`、`?key=`）不参与路由。
    let tail = tail.split('?').next().unwrap_or_default().to_string();
    if matches!(agent, ToolId::Unknown(_))
        && let Some((model, action)) = crate::gateway::gemini_inbound::parse_gemini_path(&tail)
    {
        return handle_gemini(
            stream,
            &gateway,
            agent,
            (model, action),
            method,
            path,
            headers,
            body,
            remote_addr_text,
        )
        .await;
    }
    match (&agent, method, tail.as_str()) {
        (ToolId::Grok | ToolId::Codex | ToolId::Unknown(_), "GET", "/responses") => {
            Box::pin(crate::responses_websocket::handle(
                stream, headers, read_ahead, path, ProxyOpener::Gateway(agent),
            )).await
        }
        (ToolId::Unknown(_), "POST", "/chat/completions") => {
            // 装箱：对话入口的 future 很大，内联会把整个分派 future 撑大（#3362）。
            Box::pin(handle_claude_messages(
                stream,
                &gateway,
                agent.clone(),
                // 要不要单独的 usage 块按请求里的 stream_options 定，解析请求体后再改。
                Dialect::Chat {
                    include_usage: false,
                },
                method,
                path,
                headers,
                body,
                remote_addr_text,
            ))
            .await
        }
        (ToolId::Unknown(_), "GET", "/v1beta/models") => {
            handle_gemini_models(stream, &gateway, &agent).await
        }
        (ToolId::Claude | ToolId::Unknown(_), "POST", "/messages") => {
            Box::pin(handle_claude_messages(
                stream,
                &gateway,
                agent.clone(),
                Dialect::Anthropic,
                method,
                path,
                headers,
                body,
                remote_addr_text,
            ))
            .await
        }
        (ToolId::Claude | ToolId::Unknown(_), "POST", "/messages/count_tokens") => {
            handle_claude_count_tokens(stream, &gateway, &agent, headers, body).await
        }
        (_, "GET", "/models") => handle_models(stream, &gateway, &agent, headers).await,
        (ToolId::Codex, "POST", "/files") => {
            let result = super::responses_files::upload(&gateway, headers, &body).await;
            write_files_response(stream, result).await
        }
        (ToolId::Codex, "DELETE", file) if file.starts_with("/files/") => {
            let id = &file["/files/".len()..];
            let result = super::responses_files::delete(&gateway, headers, id).await;
            write_files_response(stream, result).await
        }
        // 旧版 Codex 以 ChatGPT 身份接入时远程压缩发 `/responses/compact`，原路径一路带给上游。
        (ToolId::Grok | ToolId::Codex | ToolId::Unknown(_), "POST", "/responses")
        | (ToolId::Codex, "POST", "/responses/compact") => {
            let request_body = match decode_protocol_proxy_request_body_owned(
                body,
                header_value_from_headers(headers, "content-encoding").as_deref(),
            ) {
                Ok(body) => body,
                Err(error) if error.is::<proxy_memory::MemoryPressure>() => {
                    return proxy_memory::write_pressure_response(stream).await;
                }
                Err(error) => return write_error(stream, &agent, 400, &error.to_string()).await,
            };
            let user_agent = header_value_from_headers(headers, "user-agent");
            let session_id = header_value_from_headers(headers, "session-id")
                .or_else(|| header_value_from_headers(headers, "x-grok-conv-id"))
                .or_else(|| header_value_from_headers(headers, "x-conversation-id"));
            // Codex 带自己的会话头和实验特性头，照旧传给上游。
            let thread_id = header_value_from_headers(headers, "thread-id");
            let opencode_session = header_value_from_headers(headers, "x-opencode-session")
                .or_else(|| header_value_from_headers(headers, "x-opencode-session-id"));
            let beta_features = header_value_from_headers(headers, "x-codex-beta-features");
            // Codex 的客户端身份头（originator、x-codex-* 等）照原样带给上游（#2783）。
            let client_identity = client_identity_headers(&agent, headers);
            handle_protocol_proxy_connection(
                stream,
                &request_body,
                user_agent.as_deref(),
                beta_features.as_deref(),
                ProxySessionHeaders {
                    session_id: session_id.as_deref(),
                    thread_id: thread_id.as_deref(),
                    opencode_session: opencode_session.as_deref(),
                    client_identity: &client_identity,
                },
                method,
                path,
                remote_addr_text,
                ProxyOpener::Gateway(agent),
            )
            .await
        }
        (_, "POST", "/images/generations" | "/images/edits") => {
            let content_type =
                header_value_from_headers(headers, "content-type").unwrap_or_default();
            let user_agent = header_value_from_headers(headers, "user-agent");
            handle_images(
                stream,
                &gateway,
                &agent,
                ImageRequest {
                    edits: tail == "/images/edits",
                    body: &body,
                    content_type: &content_type,
                    user_agent: user_agent.as_deref(),
                },
                method,
                path,
                remote_addr_text,
            )
            .await
        }
        _ => write_error(stream, &agent, 404, &format!("本地服务不支持 {method} {tail}")).await,
    }
}

/// 网关转发给上游的客户端身份头（#2783）：只有 Codex 的请求才带，
/// 其它 Agent（Claude Code、Grok 等）按原有逻辑，一个都不透传。
pub fn client_identity_headers(agent: &ToolId, raw_headers: &str) -> Vec<(String, String)> {
    if *agent != ToolId::Codex {
        return Vec::new();
    }
    crate::protocol_proxy::codex_client_identity_headers(raw_headers)
}

/// 一个生图请求：`/images/edits`（multipart）或 `/images/generations`（JSON）。
pub(crate) struct ImageRequest<'a> {
    pub edits: bool,
    pub body: &'a [u8],
    pub content_type: &'a str,
    pub user_agent: Option<&'a str>,
}

/// Codex 以 ChatGPT 官方身份接入网关时，它的生图请求发到本地代理的 `/v1/images/...`
/// （`openai_base_url`），不经过 `/gw/codex/...`。这时 Codex 的供应商是网关托管的那一个，
/// 按直连模式转发会指回本地代理自己；改由网关按 Codex 的生图模型处理。
pub(crate) async fn handle_codex_images_from_helper(
    stream: &mut tokio::net::TcpStream,
    request: ImageRequest<'_>,
    method: &str,
    path: &str,
    remote_addr_text: Option<String>,
) -> anyhow::Result<()> {
    let gateway = GatewayStore::default()
        .load()
        .unwrap_or_default()
        .with_extension_providers()
        .into_agent_scope(&ToolId::Codex);
    handle_images(
        stream,
        &gateway,
        &ToolId::Codex,
        request,
        method,
        path,
        remote_addr_text,
    )
    .await
}

/// 生图：按「生图模型」排出上游依次试，鉴权失败、限流、上游出错时换下一家；最后一家的答复原样返回。
async fn handle_images(
    stream: &mut tokio::net::TcpStream,
    gateway: &GatewaySettings,
    agent: &ToolId,
    request: ImageRequest<'_>,
    method: &str,
    path: &str,
    remote_addr_text: Option<String>,
) -> anyhow::Result<()> {
    let ImageRequest {
        edits,
        body,
        content_type,
        user_agent,
    } = request;
    let requested = crate::gateway::images::requested_model(body, content_type);
    // 每次生图记一条请求日志（用量也从这里汇总）：类型记成 imageGenerations / imageEdits。
    let mut log = ProxyRequestLog::begin(method, path, None, None);
    log.set_agent(agent);
    log.entry.model = requested.clone().unwrap_or_default();
    log.entry.wire_api = if edits {
        "imageEdits"
    } else {
        "imageGenerations"
    }
    .to_string();
    let targets = match crate::gateway::images::targets(gateway, agent, requested.as_deref()) {
        Ok(targets) => targets,
        Err(message) => {
            log.record_error("400", message.clone());
            return write_error(stream, agent, 400, &message).await;
        }
    };
    let count = targets.len();
    let mut last_error = String::new();
    for (index, target) in targets.into_iter().enumerate() {
        let has_more = index + 1 < count;
        let no_credentials = crate::gateway::store::ProviderCredentials::default();
        let keys = crate::gateway::key_pool::order_credentials(
            &target.relay,
            "",
            gateway
                .provider(&target.relay.id)
                .map_or(&no_credentials, |provider| &provider.credentials),
            gateway.key_policy.mode,
            None,
            std::time::Instant::now(),
            true,
        )
        .available;
        // 主动限速：跳过名额满了的 Key（不排队），占到的名额持有到这一家的答复读完。
        let limits = gateway
            .provider(&target.relay.id)
            .map(crate::gateway::store::GatewayProvider::key_limits)
            .unwrap_or_default();
        let Some((key, _slot)) = keys.into_iter().find_map(|key| {
            key_pool::try_acquire(&key.key, limits, std::time::Instant::now())
                .map(|slot| (key, slot))
        }) else {
            last_error = format!(
                "{} 的 Key 都在冷却、熔断中或达到了 Codex++ 本地限速上限",
                target.relay.name
            );
            continue;
        };
        let relay = match crate::gateway::accounts::prepare_relay(&key.relay).await {
            Ok(relay) => relay,
            Err(error) => {
                last_error = format!("{}：{error:#}", target.relay.name);
                continue;
            }
        };
        let request = crate::gateway::images::prepare_request_body_with_config(
            body,
            content_type,
            &relay,
            target.model.as_deref(),
            &gateway.image_config,
        );
        log.entry.attempts += 1;
        log.entry.relay_id = target.relay.id.clone();
        log.entry.relay_name = target.relay.name.clone();
        log.entry.upstream_model = target
            .model
            .clone()
            .or_else(|| requested.clone())
            .unwrap_or_default();
        let mut upstream = match crate::protocol_proxy::open_gateway_image_request(
            &relay,
            edits,
            &request,
            content_type,
            user_agent,
        )
        .await
        {
            Ok(upstream) => upstream,
            Err(error) => {
                last_error = format!("{}：{error:#}", target.relay.name);
                continue;
            }
        };
        if has_more && crate::gateway::images::should_try_next(upstream.status_code) {
            last_error = format!("{} 返回 {}", target.relay.name, upstream.status_code);
            continue;
        }
        let mut status = upstream.status();
        let mut resp_content_type = if upstream.content_type.is_empty() {
            JSON.to_string()
        } else {
            upstream.content_type.clone()
        };
        let mut answer = match upstream.read_body().await {
            Ok(answer) => answer,
            // 读答复时断了：和连不上一样，换下一家。
            Err(error) => {
                last_error = format!("{}：{error:#}", target.relay.name);
                continue;
            }
        };
        // 若上游仍因可选扩展参数 400/422 拒收，剥离非通用字段后对同一上游重试一次（#3503）。
        if !upstream.is_success()
            && crate::gateway::images::looks_like_unsupported_param_error(
                upstream.status_code,
                &answer,
            )
            && let Some(minimal_request) =
                crate::gateway::images::strip_optional_fields_for_target(&request, content_type, Some(&relay))
            && let Ok(mut retry_upstream) = crate::protocol_proxy::open_gateway_image_request(
                &relay,
                edits,
                &minimal_request,
                content_type,
                user_agent,
            )
            .await
        {
            log.entry.auto_retries += 1;
            if let Ok(retry_answer) = retry_upstream.read_body().await {
                upstream = retry_upstream;
                status = upstream.status();
                resp_content_type = if upstream.content_type.is_empty() {
                    JSON.to_string()
                } else {
                    upstream.content_type.clone()
                };
                answer = retry_answer;
            }
        }
        if upstream.is_success() {
            if gateway.inline_image_urls_for(agent)
                && let Ok(client) =
                    crate::gateway::images::image_download_client_for_relay(&relay)
            {
                // 只给了图片链接的，下载下来补成 b64_json（Codex 只认它）；走这家自己的代理且禁用重定向。
                answer = crate::gateway::images::inline_image_urls(answer, &client).await;
            }
            // OpenAI Images 兼容：Grok Imagine 等上游成功 JSON 响应缺少 created 时补齐 Unix 秒整数（#3907）。
            answer = crate::gateway::images::ensure_openai_image_created(answer);
        }
        log.entry.status_code = upstream.status_code;
        log.entry.success = upstream.is_success();
        if upstream.is_success() {
            log.record_usage_json(&answer);
        } else {
            let preview: String = String::from_utf8_lossy(&answer).chars().take(460).collect();
            log.entry.error = Some(format!(
                "上游「{}」返回 HTTP {}：{}",
                target.relay.name, upstream.status_code, preview
            ));
        }
        write_http_response(stream, &status, &resp_content_type, &answer).await?;
        log_helper_response(
            if upstream.is_success() {
                "gateway.image_ok"
            } else {
                "gateway.image_upstream_error"
            },
            method,
            path,
            &status,
            remote_addr_text,
        );
        stream.shutdown().await?;
        return Ok(());
    }
    let message = format!("生图失败：{last_error}");
    log.record_error("502", message.clone());
    write_error(stream, agent, 502, &message).await
}

#[derive(Debug, thiserror::Error)]
#[error("所选本地服务模型 {0} 已不可用，请重新选择模型")]
pub(crate) struct RetiredCodexModel(pub String);

/// Grok 等 Responses 客户端：按 Agent 绑定选上游，返回值交给 Codex 代理的输出链路。
///
/// 第二项是成功时占着的限速名额：调用方要持有到响应转发完（流式读完、出错或客户端断开）再放掉。
pub(crate) async fn open_responses_for_agent(
    agent: &ToolId,
    request_path: &str,
    request_body: &str,
    user_agent: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    live_request_id: Option<&str>,
    client: Option<&tokio::net::TcpStream>,
) -> anyhow::Result<(UpstreamProxyResponse, Option<KeySlot>)> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    let gateway = GatewayStore::default()
        .load()
        .unwrap_or_default()
        .with_extension_providers()
        .into_agent_scope(agent);
    let mut request: Value = serde_json::from_str(request_body)?;
    // 文件在改派、压缩回退、协议转换之前固定到上传账号。失效的本地 id 也不能回落到普通路由。
    if let Some(opened) = super::responses_files::open_if_bound(&gateway, agent, request_path, &mut request).await {
        return Ok(opened);
    }
    // 起名模型：Codex 给会话起名的请求改发到绑定指定的模型，不落到订阅额度上。
    // 记忆托管请求（cpx-memory/extract / cpx-memory/consolidation，#3718）由路由层按阶段严格解析，
    // 不参与起名改写、子代理继承或已退役模型拦截。
    // 非 ASCII 供应商/模型组在 Codex 传输层使用纯 ASCII 路由别名（#3830），入站先还原为逻辑模型名，
    // 使子代理继承、停用/退役拦截、动态路由、普通/预热/压缩转发与请求日志都看到一致的逻辑身份。
    if *agent == ToolId::Codex
        && let Some(binding) = gateway.active_binding(agent)
        && let Some(raw_model) = request.get("model").and_then(Value::as_str)
        && let Some(logical) = route::codex_alias_target(&gateway, binding, raw_model)
    {
        request["model"] = Value::String(logical);
    }
    let requested_model = request.get("model").and_then(Value::as_str).unwrap_or("");
    let is_memory_request = crate::aggregate_catalog::is_aggregate_memory_model(requested_model);
    let title_model = if is_memory_request {
        None
    } else {
        route::title_model_override(&gateway, agent, &request)
    };
    let conversation_request = title_model.is_none()
        && !route::is_codex_title_request(&request)
        && requested_model != crate::aggregate_catalog::CODEX_AUTO_REVIEW_MODEL
        && !is_memory_request;
    if conversation_request {
        super::subagent_models::prepare(&gateway, agent, &mut request, session_headers).await?;
    }
    let model = title_model
        .as_deref()
        .unwrap_or_else(|| request.get("model").and_then(Value::as_str).unwrap_or(""));
    if super::capture::is_enabled()
        && let Some(id) = live_request_id
    {
        let mut capture_headers = Vec::new();
        if let Some(ua) = user_agent {
            capture_headers.push(("user-agent".to_string(), ua.to_string()));
        }
        let is_stream = request
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        super::capture::begin_capture(
            id,
            agent.as_str(),
            "POST",
            request_path,
            model,
            is_stream,
            &capture_headers,
            request_body.as_bytes(),
        );
    }
    let native_pinned = super::native_models::is_pinned(&gateway, agent, model);
    if *agent == ToolId::Codex && conversation_request && !native_pinned
        && let Some(binding) = gateway.active_binding(agent)
    {
        let (slug, _) = crate::model_suffix::parse_model_suffix(model.trim());
        if route::retired_codex_model(&gateway, binding, &slug) || route::is_disabled_group_model(&gateway, &slug) {
            if let Some(id) = live_request_id {
                crate::request_log::mark_local_rejection(id);
            }
            return Err(RetiredCodexModel(slug).into());
        }
    }
    let conversation = session_headers.session_id.map(str::to_string).or_else(|| {
        request
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let mut dynamic_notes = Vec::new();
    let mut effective_target_model: Option<String> = None;
    if gateway.dynamic_routing.enabled
        && !route::is_claude_review(agent, model)
        && conversation_request
        && !native_pinned
        && !super::subagent_models::pinned_child(&gateway, agent, session_headers, model)
        && !super::dynamic_route::is_websocket_continuation(&request)
    {
        let signals = super::dynamic_route::RequestSignals::extract(&request, request_path, model);
        let matched = match super::dynamic_route::evaluate_rules(
            &gateway.dynamic_routing,
            agent.as_str(),
            model,
            &signals,
        ) {
            Some(found) => Some(found),
            None if gateway.dynamic_routing.intent.enabled => {
                super::dynamic_route::classify_intent(
                    &settings,
                    &gateway,
                    &gateway.dynamic_routing,
                    agent.as_str(),
                    model,
                    &signals,
                )
                .await
            }
            None => None,
        };
        if let Some(m) = matched {
            if route::preview_plan_for_request(
                &gateway,
                agent,
                &m.target_model,
                conversation.as_deref(),
                &request,
            )
            .is_ok()
            {
                dynamic_notes.push(m.reason);
                effective_target_model = Some(m.target_model);
            }
        }
    }
    let mut plan = route::resolve_plan_for_request(
        &gateway,
        agent,
        effective_target_model.as_deref().unwrap_or(model),
        conversation.as_deref(),
        &request,
    ).inspect_err(|_| {
        // 托管记忆请求不走意图分类，此处失败时还没有向上游发过请求。
        if is_memory_request && let Some(id) = live_request_id {
            crate::request_log::mark_local_rejection(id);
        }
    })?;
    if effective_target_model.is_some() {
        // 动态规则改派时不覆盖原模型组的会话粘滞记录。
        plan.sticky_ttl = None;
    }
    // 工具输出省 Token 压缩（默认关闭，保守白名单仅压缩 CLI 工具输出）。
    if gateway.tool_output_compression.enabled {
        let stats = super::tool_compress::compress_request_json(
            &mut request,
            &gateway.tool_output_compression,
        );
        if let Some(note) = stats.note() {
            dynamic_notes.push(note);
        }
    }
    crate::responses_websocket::restrict_plan(&mut plan)?;
    // 压缩模型（#3142）：压缩请求先改发到绑定里的压缩模型，失败回退原模型；没配置时照原样走。
    let (outcome, compaction_notes) = Box::pin(super::compaction_model::open(
        &settings,
        &gateway,
        agent,
        &plan,
        GatewayRequest {
            responses_body: request,
            anthropic: None,
            user_agent,
            session_headers,
            live_request_id,
            auto_retry: true,
            is_stream: false,
            upstream_path: if request_path.ends_with("/responses/compact") {
                "/responses/compact"
            } else {
                "/responses"
            },
            client,
            queue_timeout: key_pool::LIMIT_QUEUE_TIMEOUT,
        },
        conversation.as_deref(),
    ))
    .await?;
    let trace = outcome.trace;
    let slot = outcome.slot;
    match outcome.upstream {
        GatewayUpstream::Pipeline(mut response) => {
            let mut merged = response.request_trace.take().unwrap_or_default();
            merged.model = trace.model;
            merged.attempts = trace.attempts.max(merged.attempts);
            // 上游真正发出的时刻在网关这层记的，内层协议代理的痕迹里没有时，带过去：
            // 否则 Codex（Responses）请求的日志详情里没有「转发前耗时」（#3318）。
            if merged.attempt_started_at_ms.is_none() {
                merged.attempt_started_at_ms = trace.attempt_started_at_ms;
            }
            if merged.relay_id.is_empty() {
                merged.relay_id = trace.relay_id;
                merged.relay_name = trace.relay_name;
                merged.upstream_model = trace.upstream_model;
            }
            // 请求日志标出这次压缩或动态路由用了哪个模型、有没有回退（只是说明，不算重试）。
            merged.retry_reasons.extend(dynamic_notes);
            merged.retry_reasons.extend(compaction_notes);
            response.request_trace = Some(merged);
            Ok((response, slot))
        }
        GatewayUpstream::Cooling(wait) => {
            if crate::responses_websocket::active()
                && crate::responses_websocket::pinned_key().is_some()
            {
                return Err(crate::responses_websocket::ContinuationLost(
                    "WS 续接的原供应商或 Key 正在冷却（额度耗尽或限流）；请使用完整上下文开始新响应",
                )
                .into());
            }
            Ok((cooling_response(wait, trace), None))
        }
        GatewayUpstream::Native(_) => anyhow::bail!("Responses 客户端不会走 Anthropic 原样转发"),
    }
}

fn cooling_message(wait: std::time::Duration, trace: &crate::request_log::RequestTrace) -> String {
    let target = if super::route::is_codex_review(&trace.model) {
        "自动审批通道"
    } else {
        "当前模型"
    };
    // 只返回目标模型，不暴露账号名、凭据、供应商内网地址。
    let model: String = trace.upstream_model.chars().filter(|c| !c.is_control()).take(96).collect();
    let label = if model.is_empty() { String::new() } else { format!("「{model}」") };
    format!("{target}{label}的可用凭据正在冷却，约 {} 秒后恢复", wait.as_secs().max(1))
}

/// 本地回的 429：带上候选循环的 trace，请求日志才看得出本来要发给哪家、哪个模型（#3229）。
fn cooling_response(
    wait: std::time::Duration,
    trace: crate::request_log::RequestTrace,
) -> UpstreamProxyResponse {
    UpstreamProxyResponse {
        web_search_context: None,
        status_code: 429,
        content_type: JSON.to_string(),
        is_stream: false,
        wire_api: UpstreamWireApi::Responses,
        compaction: false,
        native_compaction_passthrough: false,
        upstream_reasoning_included: false,
        buffered_body: Some(
            serde_json::to_vec(&json!({
                "error": { "type": "rate_limit_error", "code": "gateway_keys_cooling", "message": cooling_message(wait, &trace) }
            }))
            .unwrap_or_default(),
        ),
        stream_prefix: Vec::new(),
        request_trace: Some(trace),
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
        response: None,
    }
}

/// 入站协议：Anthropic Messages（Claude Code 等）、OpenAI Chat Completions、Gemini generateContent。
/// 三种都先转成 Responses 走同一条管道，回来时再转回客户端的格式。
#[derive(Debug, Clone)]
enum Dialect {
    Anthropic,
    Chat { include_usage: bool },
    Gemini {
        model: String,
        stream: bool,
        include_thoughts: bool,
    },
}

impl Dialect {
    fn error_body(&self, status: u16, message: &str) -> Value {
        match self {
            Dialect::Anthropic => anthropic_error_body(status, message),
            Dialect::Chat { .. } => crate::gateway::chat_outbound::chat_error_body(status, message),
            Dialect::Gemini { .. } => {
                crate::gateway::gemini_outbound::gemini_error_body(status, message)
            }
        }
    }

    fn to_responses(&self, request: &Value) -> anyhow::Result<Value> {
        match self {
            Dialect::Anthropic => anthropic_inbound::anthropic_to_responses(request),
            Dialect::Chat { .. } => crate::gateway::chat_inbound::chat_to_responses(request),
            Dialect::Gemini { model, stream, .. } => {
                crate::gateway::gemini_inbound::gemini_to_responses(model, request, *stream)
            }
        }
    }

    fn estimate_input_tokens(&self, request: &Value) -> u64 {
        match self {
            Dialect::Anthropic => anthropic_inbound::estimate_input_tokens(request),
            Dialect::Chat { .. } => crate::gateway::chat_inbound::estimate_input_tokens(request),
            Dialect::Gemini { .. } => {
                crate::gateway::gemini_inbound::estimate_input_tokens(request)
            }
        }
    }

    /// 完整的 Responses 答复 → 客户端格式的完整答复。
    fn json_reply(&self, responses_json: &Value, model: &str) -> Value {
        match self {
            Dialect::Anthropic => responses_json_to_anthropic(responses_json, model),
            Dialect::Chat { .. } => {
                crate::gateway::chat_outbound::responses_json_to_chat(responses_json, model)
            }
            Dialect::Gemini {
                include_thoughts, ..
            } => crate::gateway::gemini_outbound::responses_json_to_gemini_with_options(
                responses_json,
                model,
                *include_thoughts,
            ),
        }
    }

    /// 客户端要流式、上游给了整段：把完整答复拆成客户端格式的事件流。
    fn reply_to_sse(&self, reply: &Value) -> Vec<u8> {
        match self {
            Dialect::Anthropic => anthropic_message_to_sse(reply),
            Dialect::Chat { .. } => crate::gateway::chat_outbound::chat_completion_to_sse(reply),
            Dialect::Gemini { .. } => crate::gateway::gemini_outbound::gemini_response_to_sse(reply),
        }
    }

    fn converter(&self, model: &str, input_estimate: u64) -> StreamConverter {
        match self {
            Dialect::Anthropic => {
                StreamConverter::Anthropic(ResponsesSseToAnthropicSse::new(model, input_estimate))
            }
            Dialect::Chat { include_usage } => StreamConverter::Chat(
                crate::gateway::chat_outbound::ResponsesSseToChatSse::new(model, *include_usage),
            ),
            Dialect::Gemini {
                include_thoughts, ..
            } => StreamConverter::Gemini(
                crate::gateway::gemini_outbound::ResponsesSseToGeminiSse::new(model)
                    .with_include_thoughts(*include_thoughts),
            ),
        }
    }
}

/// Responses SSE → 客户端格式的增量转换器。
enum StreamConverter {
    Anthropic(ResponsesSseToAnthropicSse),
    Chat(crate::gateway::chat_outbound::ResponsesSseToChatSse),
    Gemini(crate::gateway::gemini_outbound::ResponsesSseToGeminiSse),
}

impl StreamConverter {
    fn push_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        match self {
            StreamConverter::Anthropic(inner) => inner.push_bytes(bytes),
            StreamConverter::Chat(inner) => inner.push_bytes(bytes),
            StreamConverter::Gemini(inner) => inner.push_bytes(bytes),
        }
    }

    fn finish(&mut self) -> Vec<u8> {
        match self {
            StreamConverter::Anthropic(inner) => inner.finish(),
            StreamConverter::Chat(inner) => inner.finish(),
            StreamConverter::Gemini(inner) => inner.finish(),
        }
    }

    fn failure(&self) -> Option<&str> {
        match self {
            StreamConverter::Anthropic(inner) => inner.failure(),
            StreamConverter::Chat(inner) => inner.failure(),
            StreamConverter::Gemini(inner) => inner.failure(),
        }
    }

    fn usage(&self) -> Option<crate::request_log::RequestUsage> {
        match self {
            StreamConverter::Anthropic(inner) => inner.usage(),
            StreamConverter::Chat(inner) => inner.usage(),
            StreamConverter::Gemini(inner) => inner.usage(),
        }
    }
}

async fn write_dialect_error(
    stream: &mut tokio::net::TcpStream,
    dialect: &Dialect,
    status: u16,
    message: &str,
) -> anyhow::Result<()> {
    write_http_response(
        stream,
        &crate::protocol_proxy::http_status_line(status),
        JSON,
        &serde_json::to_vec(&dialect.error_body(status, message))?,
    )
    .await?;
    stream.shutdown().await?;
    Ok(())
}

/// 写出客户端格式的 SSE：Responses SSE 先过转换器，再按脱敏会话还原占位符后落到 TCP 连接。
struct DialectSink<'a> {
    inner: &'a mut tokio::net::TcpStream,
    converter: StreamConverter,
    restorer: Option<crate::gateway::redaction::StreamRestorer<'a>>,
    live_request_id: Option<&'a str>,
}

impl SseSink for DialectSink<'_> {
    async fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let converted = self.converter.push_bytes(bytes);
        if converted.is_empty() {
            return Ok(());
        }
        if let Some(restorer) = self.restorer.as_mut()
            && let Ok(text) = std::str::from_utf8(&converted)
        {
            let restored = restorer.push(text);
            if !restored.is_empty() {
                if super::capture::is_enabled()
                    && let Some(id) = self.live_request_id
                {
                    super::capture::append_downstream_response(id, Some(200), restored.as_bytes());
                }
                self.inner.write_all(restored.as_bytes()).await?;
            }
            return Ok(());
        }
        if super::capture::is_enabled()
            && let Some(id) = self.live_request_id
        {
            super::capture::append_downstream_response(id, Some(200), &converted);
        }
        self.inner.write_all(&converted).await
    }
}

fn parse_raw_header_pairs(headers: &str) -> Vec<(String, String)> {
    headers
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            let name = name.trim();
            if name.is_empty() {
                return None;
            }
            Some((name.to_string(), value.trim().to_string()))
        })
        .collect()
}

async fn write_stream_headers(stream: &mut tokio::net::TcpStream) -> anyhow::Result<()> {
    let response = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
    stream.write_all(response.as_bytes()).await?;
    Ok(())
}

async fn write_with_retry_after(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    content_type: &str,
    retry_after: Option<&str>,
    body: &[u8],
) -> anyhow::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        crate::protocol_proxy::http_status_line(status),
        body.len()
    );
    if let Some(retry_after) = retry_after.map(str::trim).filter(|value| !value.is_empty()) {
        head.push_str(&format!("Retry-After: {retry_after}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    Ok(())
}

/// Gemini 入口：`/v1beta/models/<模型>:generateContent`、`:streamGenerateContent`、`:countTokens`。
#[allow(clippy::too_many_arguments)]
async fn handle_gemini(
    stream: &mut tokio::net::TcpStream,
    gateway: &GatewaySettings,
    agent: ToolId,
    (model, action): (String, crate::gateway::gemini_inbound::GeminiAction),
    method: &str,
    path: &str,
    headers: &str,
    body: Vec<u8>,
    remote_addr_text: Option<String>,
) -> anyhow::Result<()> {
    use crate::gateway::gemini_inbound::GeminiAction;
    let dialect = Dialect::Gemini {
        model: model.clone(),
        stream: matches!(action, GeminiAction::StreamGenerate),
        include_thoughts: false,
    };
    if method != "POST" {
        return write_dialect_error(stream, &dialect, 405, "只支持 POST").await;
    }
    if matches!(action, GeminiAction::CountTokens) {
        let _memory = match proxy_memory::reserve(body.len(), proxy_memory::Route::Gateway).await {
            Ok(reservation) => reservation,
            Err(proxy_memory::MemoryPressure) => {
                return write_memory_pressure(stream, &dialect).await;
            }
        };
        // 本地粗估，不发上游。
        let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        drop(body);
        let total = crate::gateway::gemini_inbound::estimate_input_tokens(&request);
        let reply = json!({ "totalTokens": total });
        write_http_response(stream, "200 OK", JSON, &serde_json::to_vec(&reply)?).await?;
        stream.shutdown().await?;
        return Ok(());
    }
    Box::pin(handle_claude_messages(
        stream,
        gateway,
        agent,
        dialect,
        method,
        path,
        headers,
        body,
        remote_addr_text,
    ))
    .await
}

/// Gemini 格式的模型列表。
async fn handle_gemini_models(
    stream: &mut tokio::net::TcpStream,
    gateway: &GatewaySettings,
    agent: &ToolId,
) -> anyhow::Result<()> {
    let models = exposed_models(gateway, agent);
    let body = json!({
        "models": models.iter().map(|model| json!({
            "name": format!("models/{model}"),
            "displayName": route::model_display_name(gateway, model),
            "supportedGenerationMethods": ["generateContent", "streamGenerateContent", "countTokens"],
        })).collect::<Vec<_>>(),
    });
    write_http_response(stream, "200 OK", JSON, &serde_json::to_vec(&body)?).await?;
    stream.shutdown().await?;
    Ok(())
}

/// 正文标识可能包含敏感信息。用原值的摘要区分会话，不能依赖每次请求重新编号的脱敏占位符。
fn dsh_cache_digest(id: &str) -> String {
    use sha2::{Digest, Sha256};

    let digest = Sha256::new()
        .chain_update(b"dsh:session:")
        .chain_update(id.as_bytes())
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Uuid::from_bytes(bytes).to_string()
}

/// DSH 的 Chat 请求不一定带会话 ID。只用到第一条用户消息为止的前缀做缓存路由，
/// 后续追加的工具结果和追问不影响它。没有用户消息时不能把公共系统提示当作会话。
fn dsh_chat_cache_session(
    agent: &ToolId,
    dialect: &Dialect,
    mut header: impl FnMut(&str) -> Option<String>,
    request: &Value,
    session: Option<&str>,
) -> Option<String> {
    if agent.as_str() != "dsh" || !matches!(dialect, Dialect::Chat { .. }) {
        return None;
    }
    for name in ["thread-id", "session-id", "x-dsh-session-id", "x-thread-id"] {
        if let Some(id) = header(name) {
            return Some(id);
        }
    }
    for object in [request, &request["metadata"]] {
        for key in [
            "thread_id", "threadId", "session_id", "sessionId", "conversation_id", "conversationId",
        ] {
            if let Some(id) = object[key]
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                return Some(dsh_cache_digest(id));
            }
        }
    }
    if let Some(id) = session.map(str::trim).filter(|id| !id.is_empty()) {
        return Some(id.to_string());
    }
    let messages = request.get("messages")?.as_array()?;
    crate::gateway::chatgpt_backend::conversation_key("dsh:chat:", messages)
}

/// 对话入口：Claude Code 与通用 Agent 的 Anthropic Messages、通用 Agent 的 Chat Completions 和 Gemini。
#[allow(clippy::too_many_arguments)]
async fn handle_claude_messages(
    stream: &mut tokio::net::TcpStream,
    gateway: &GatewaySettings,
    agent: ToolId,
    dialect: Dialect,
    method: &str,
    path: &str,
    headers: &str,
    body: Vec<u8>,
    remote_addr_text: Option<String>,
) -> anyhow::Result<()> {
    let request_text = match decode_protocol_proxy_request_body_owned(
        body,
        header_value_from_headers(headers, "content-encoding").as_deref(),
    ) {
        Ok(text) => text,
        Err(error) if error.is::<proxy_memory::MemoryPressure>() => {
            return write_memory_pressure(stream, &dialect).await;
        }
        Err(error) => return write_dialect_error(stream, &dialect, 400, &error.to_string()).await,
    };
    let raw_body_len = request_text.len();
    // 在解析、入站转换和转发上游之前做网关预留，持有到响应结束（#3362）。
    let _memory = match proxy_memory::reserve(raw_body_len, proxy_memory::Route::Gateway).await {
        Ok(reservation) => reservation,
        Err(proxy_memory::MemoryPressure) => {
            return write_memory_pressure(stream, &dialect).await;
        }
    };
    let mut request: Value = match serde_json::from_str(&request_text) {
        Ok(value) => value,
        Err(error) => {
            return write_dialect_error(
                stream,
                &dialect,
                400,
                &format!("请求体不是有效的 JSON：{error}"),
            )
            .await;
        }
    };
    // 解析完立刻释放原文；只有开了请求检查器才保留到 begin_capture（仍在首个 .await 之前释放，#3362）。
    let capture_text = super::capture::is_enabled().then_some(request_text);
    if matches!(dialect, Dialect::Anthropic)
        && let Err(reason) = restore_vscode_claude_model(gateway, &agent, &mut request)
    {
        return write_dialect_error(stream, &dialect, 400, reason).await;
    }
    // Gemini 的模型名和是否流式在路径里，不在请求体里。
    let (client_model, wants_stream) = match &dialect {
        Dialect::Gemini { model, stream, .. } => (model.clone(), *stream),
        _ => (
            request
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            request
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
    };
    let mut dialect = dialect;
    if let Dialect::Chat { include_usage } = &mut dialect {
        *include_usage = request
            .pointer("/stream_options/include_usage")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    } else if let Dialect::Gemini {
        include_thoughts, ..
    } = &mut dialect
    {
        *include_thoughts = crate::gateway::gemini_inbound::wants_thoughts(&request);
    }
    // DSH 会将会话头补进已脱敏的正文，所有来源都要先检查。单独匹配，避免把
    // 只存在于请求头的原值加入模型回复的占位符还原表。
    let mut cache_redaction = if agent.as_str() == "dsh" && matches!(dialect, Dialect::Chat { .. }) {
        crate::gateway::redaction::RedactionSession::from_settings(&gateway.redaction)
    } else {
        None
    };
    let mut protect = |key: &mut String| {
        if let Some(redaction) = cache_redaction.as_mut()
            && redaction.redact_str(key) != *key
        {
            *key = dsh_cache_digest(key);
        }
    };
    if let Some(Value::String(key)) = request.get_mut("prompt_cache_key") {
        protect(key);
    }
    let mut session_header = |name: &str| {
        let mut value = header_value_from_headers(headers, name)?;
        protect(&mut value);
        Some(value)
    };
    let session = session_header("x-claude-code-session-id")
        .or_else(|| session_header("session_id"))
        .or_else(|| session_header("x-session-id"))
        .or_else(|| {
            request
                .get("prompt_cache_key")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let user_agent = header_value_from_headers(headers, "user-agent");
    let beta = header_value_from_headers(headers, "anthropic-beta");
    let settings = SettingsStore::default().load().unwrap_or_default();

    let mut request_log = ProxyRequestLog::begin(
        method,
        path,
        Some(&json!({ "model": client_model })),
        session.clone(),
    );
    request_log.set_agent(&agent);
    let live_request_id = request_log.entry.id.clone();
    if let Some(capture_text) = capture_text {
        let header_pairs = parse_raw_header_pairs(headers);
        super::capture::begin_capture(
            &live_request_id,
            agent.as_str(),
            method,
            path,
            &client_model,
            wants_stream,
            &header_pairs,
            capture_text.as_bytes(),
        );
    }

    let cache_session =
        dsh_chat_cache_session(&agent, &dialect, session_header, &request, session.as_deref());
    let mut routed_model: Option<String> = None;
    if gateway.dynamic_routing.enabled
        && !route::is_claude_review(&agent, &client_model)
        && !super::native_models::is_pinned(&gateway, &agent, &client_model)
    {
        let signals = super::dynamic_route::RequestSignals::extract(&request, path, &client_model);
        let matched = match super::dynamic_route::evaluate_rules(
            &gateway.dynamic_routing,
            agent.as_str(),
            &client_model,
            &signals,
        ) {
            Some(found) => Some(found),
            None if gateway.dynamic_routing.intent.enabled => {
                super::dynamic_route::classify_intent(
                    &settings,
                    gateway,
                    &gateway.dynamic_routing,
                    agent.as_str(),
                    &client_model,
                    &signals,
                )
                .await
            }
            None => None,
        };
        if let Some(m) = matched {
            if route::preview_plan_for_request(
                gateway,
                &agent,
                &m.target_model,
                cache_session.as_deref().or(session.as_deref()),
                &request,
            )
            .is_ok()
            {
                request_log.entry.retry_reasons.push(m.reason);
                routed_model = Some(m.target_model);
            }
        }
    }

    let mut plan = match route::resolve_plan_for_request(
        gateway,
        &agent,
        routed_model.as_deref().unwrap_or(&client_model),
        cache_session.as_deref().or(session.as_deref()),
        &request,
    ) {
        Ok(plan) => plan,
        Err(error) => {
            let message = crate::protocol_proxy::error_chain(&error);
            request_log.record_error("503 Service Unavailable", message.clone());
            return write_dialect_error(stream, &dialect, 503, &message).await;
        }
    };
    if routed_model.is_some() {
        plan.sticky_ttl = None;
    }
    let mut redaction_session = crate::gateway::redaction::RedactionSession::from_settings(&gateway.redaction);
    if gateway.tool_output_compression.enabled {
        let stats = super::tool_compress::compress_request_json(
            &mut request,
            &gateway.tool_output_compression,
        );
        if let Some(note) = stats.note() {
            request_log.entry.retry_reasons.push(note);
        }
    }
    if let Some(session) = redaction_session.as_mut() {
        session.redact_json_value(&mut request);
    }
    let responses_body = match dialect.to_responses(&request) {
        Ok(body) => body,
        Err(error) => {
            let message = error.to_string();
            request_log.record_error("400 Bad Request", message.clone());
            return write_dialect_error(stream, &dialect, 400, &message).await;
        }
    };
    let input_estimate = dialect.estimate_input_tokens(&request);
    // 流式回调只留裁剪后的轻量上下文，整份 Responses 正文直接移交给上游管道，不再克隆（#3362）。
    let response_context = stream_context(&responses_body, raw_body_len);
    // 非 Anthropic 入站（Chat / Gemini）不需要原样透传，立刻释放入站 JSON（#3362）。
    let passthrough_request = matches!(dialect, Dialect::Anthropic).then_some(request);
    let opencode_session = header_value_from_headers(headers, "x-opencode-session")
        .or_else(|| header_value_from_headers(headers, "x-opencode-session-id"));
    let session_headers = ProxySessionHeaders {
        session_id: session.as_deref(),
        thread_id: None,
        opencode_session: opencode_session.as_deref(),
        client_identity: &[],
    };
    let outcome = pipeline::open_with_cache_session(
        &settings,
        &plan,
        GatewayRequest {
            responses_body,
            // 只有 Anthropic 入站能原样转发给 Anthropic 上游。
            anthropic: passthrough_request.as_ref().map(|body| AnthropicPassthrough {
                body,
                beta: beta.as_deref(),
            }),
            user_agent: user_agent.as_deref(),
            session_headers,
            live_request_id: Some(live_request_id.as_str()),
            // 「请求避震」对新旧两套同时生效（只在用户打开时起作用）。
            auto_retry: true,
            is_stream: wants_stream,
            upstream_path: "/responses",
            client: Some(&*stream),
            queue_timeout: key_pool::LIMIT_QUEUE_TIMEOUT,
        },
        cache_session.as_deref(),
    )
    .await;
    // 上游请求已结束握手或失败，不再把整份 Anthropic 原始请求留到流式转发阶段（#3362）。
    drop(passthrough_request);
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            if error
                .downcast_ref::<crate::protocol_proxy::LocalMemoryPressure>()
                .is_some()
                || error.downcast_ref::<proxy_memory::MemoryPressure>().is_some()
            {
                let message = crate::protocol_proxy::error_chain(&error);
                request_log.entry.locally_rejected = true;
                request_log.record_error("503 Service Unavailable", message);
                log_helper_response(
                    "gateway.claude_memory_pressure",
                    method,
                    path,
                    "503",
                    remote_addr_text,
                );
                return write_memory_pressure(stream, &dialect).await;
            }
            let message = crate::protocol_proxy::error_chain(&error);
            let status = if is_client_rejection(&error) {
                400
            } else if error.downcast_ref::<pipeline::LocalRateLimited>().is_some() {
                request_log.entry.locally_rejected = true;
                // 本地限速排队超时：不是上游坏了，按限流回给客户端。
                429
            } else {
                502
            };
            request_log.record_error(
                &crate::protocol_proxy::http_status_line(status),
                message.clone(),
            );
            log_helper_response(
                "gateway.claude_failed",
                method,
                path,
                &status.to_string(),
                remote_addr_text,
            );
            return write_dialect_error(stream, &dialect, status, &message).await;
        }
    };
    let trace = outcome.trace;
    // 持有到响应转发完：路由页据此显示「正在回答」。
    let _busy = outcome.busy;
    // 限速名额同样持有到响应转发完（流式读完、出错或客户端断开时随函数返回释放）。
    let _slot = outcome.slot;
    match outcome.upstream {
        GatewayUpstream::Cooling(wait) => {
            request_log.record_trace(&trace, 429, false);
            request_log.record_error("429 Too Many Requests", cooling_message(wait, &trace));
            let body = serde_json::to_vec(&dialect.error_body(429, &cooling_message(wait, &trace)))?;
            write_with_retry_after(
                stream,
                429,
                JSON,
                Some(&wait.as_secs().max(1).to_string()),
                &body,
            )
            .await?;
            stream.shutdown().await?;
            Ok(())
        }
        GatewayUpstream::Native(response) => {
            write_native(
                stream,
                &mut request_log,
                &trace,
                response,
                wants_stream,
                redaction_session.as_ref(),
                remote_addr_text.as_deref(),
            )
            .await
        }
        GatewayUpstream::Pipeline(mut response) => {
            request_log.record_trace(&trace, response.status_code, wants_stream);
            if !response.is_success() {
                let content_type = response.content_type.clone();
                let retry_after = response.response.as_ref()
                    .and_then(|upstream| upstream.headers().get(reqwest::header::RETRY_AFTER))
                    .and_then(|header| header.to_str().ok())
                    .map(str::to_owned);
                let raw_body = if response.buffered_body.is_none()
                    && let Some(inner) = response.response.take()
                {
                    let mut bytes = std::mem::take(&mut response.stream_prefix);
                    if let Ok((chunk, _)) = read_capped(
                        inner,
                        ERROR_BODY_READ_LIMIT.saturating_sub(bytes.len()),
                    )
                    .await
                    {
                        bytes.extend_from_slice(&chunk);
                    }
                    bytes
                } else {
                    response.read_body().await.unwrap_or_default()
                };
                if super::capture::is_enabled() {
                    super::capture::set_upstream_response(
                        &live_request_id,
                        response.status_code,
                        &raw_body,
                    );
                }
                let (message, _, _, _) = crate::protocol_proxy::upstream_error_parts(
                    response.status_code,
                    &content_type,
                    &raw_body,
                );
                request_log.record_error(&response.status(), message.clone());
                let body = serde_json::to_vec(&dialect.error_body(response.status_code, &message))?;
                if super::capture::is_enabled() {
                    super::capture::set_downstream_response(
                        &live_request_id,
                        response.status_code,
                        &body,
                    );
                }
                write_with_retry_after(
                    stream, response.status_code, JSON, retry_after.as_deref(), &body,
                ).await?;
                stream.shutdown().await?;
                return Ok(());
            }
            let upstream_json = response.content_type.to_ascii_lowercase().contains("json");
            if wants_stream && upstream_json {
                // 上游没理会 stream:true、回了整段 JSON：转成完整消息后再拆成事件流。
                let (responses_json, usage) = match read_pipeline_json(&mut response, &response_context, Some(live_request_id.as_str())).await {
                    Ok(json) => json,
                    Err(error) => {
                        return write_bad_upstream(
                            stream,
                            &dialect,
                            &mut request_log,
                            &error,
                            remote_addr_text.as_deref(),
                        )
                        .await;
                    }
                };
                request_log.entry.stream = true;
                request_log.entry.usage = usage;
                let message = dialect.json_reply(&responses_json, &client_model);
                write_stream_headers(stream).await?;
                let sse = dialect.reply_to_sse(&message);
                if let Some(session) = redaction_session.as_ref().filter(|s| s.has_replacements())
                    && let Ok(text) = std::str::from_utf8(&sse)
                {
                    let restored = session.restore_json_encoded_bytes(text);
                    if super::capture::is_enabled() {
                        super::capture::set_downstream_response(&live_request_id, 200, restored.as_bytes());
                    }
                    write_downstream_stream_bytes(stream, restored.as_bytes(), &mut request_log).await?;
                } else {
                    if super::capture::is_enabled() {
                        super::capture::set_downstream_response(&live_request_id, 200, &sse);
                    }
                    write_downstream_stream_bytes(stream, &sse, &mut request_log).await?;
                }
                request_log.record_stream(None, None, None);
                shutdown_downstream_after_delivery(stream, true).await?;
                return Ok(());
            }
            if wants_stream {
                request_log.entry.stream = true;
                write_stream_headers(stream).await?;
                let mut sink = DialectSink {
                    inner: stream,
                    converter: dialect.converter(&client_model, input_estimate),
                    restorer: redaction_session
                        .as_ref()
                        .filter(|s| s.has_replacements())
                        .map(|s| s.stream_restorer(true)),
                    live_request_id: Some(live_request_id.as_str()),
                };
                // 与直连共用搜索编排和用量记录，在转换成客户端格式前应用响应中间件。
                let mut filtered = crate::launcher::ExtensionResponseSink::new(&mut sink, "/responses", Some(&response_context)).await;
                let (upstream_failure, upstream_detail) = crate::launcher::forward_upstream_stream(
                    &mut filtered, &mut response, Some(&response_context), session_headers,
                    session.as_deref(), false, &mut None, &mut request_log,
                ).await?;
                let explicit_chat_zero = filtered.is_unmodified()
                    && (response.wire_api == UpstreamWireApi::ChatCompletions
                        || response.request_trace.as_ref().is_some_and(|trace| trace.buffered_chat_usage.is_some()))
                    && request_log.entry.usage.as_ref().is_some_and(|usage| usage.cached_tokens_known && usage.cached_tokens == 0);
                let delivery = filtered.finish().await;
                drop(filtered);
                let tail = sink.converter.finish();
                let converter_failure = sink.converter.failure().map(str::to_string);
                if let Some(mut usage) = sink.converter.usage() {
                    if explicit_chat_zero && usage.cached_tokens == 0 {
                        usage.cached_tokens_known = true;
                    }
                    request_log.entry.usage = Some(usage);
                }
                let failure = upstream_failure.as_deref().or(converter_failure.as_deref());
                if let Some(error) = failure {
                    request_log.record_stream(Some(error), None, upstream_detail.clone());
                    // 回执保留上游原因，诊断的 error 仍对应客户端收到的错误。
                    log_gateway_failure(
                        "gateway.claude_stream_failed",
                        &request_log,
                        converter_failure.as_deref().unwrap_or(error),
                        upstream_failure.as_deref(),
                        upstream_detail.as_deref(),
                        remote_addr_text.as_deref(),
                    );
                }
                if let Err(error) = delivery {
                    if request_log.entry.stream_outcome.is_none() {
                        request_log.record_stream(Some("客户端提前断开"), None, Some(error.to_string()));
                    }
                    return Err(error.into());
                }
                if !tail.is_empty() {
                    if let Some(restorer) = sink.restorer.as_mut()
                        && let Ok(text) = std::str::from_utf8(&tail)
                    {
                        let restored = restorer.push(text);
                        if !restored.is_empty() {
                            if super::capture::is_enabled() {
                                super::capture::append_downstream_response(&live_request_id, Some(200), restored.as_bytes());
                            }
                            write_downstream_stream_bytes(sink.inner, restored.as_bytes(), &mut request_log).await?;
                        }
                    } else {
                        if super::capture::is_enabled() {
                            super::capture::append_downstream_response(&live_request_id, Some(200), &tail);
                        }
                        write_downstream_stream_bytes(sink.inner, &tail, &mut request_log).await?;
                    }
                }
                if let Some(restorer) = sink.restorer.as_mut() {
                    let flushed = restorer.finish();
                    if !flushed.is_empty() {
                        if super::capture::is_enabled() {
                            super::capture::append_downstream_response(&live_request_id, Some(200), flushed.as_bytes());
                        }
                        write_downstream_stream_bytes(sink.inner, flushed.as_bytes(), &mut request_log).await?;
                    }
                }
                if failure.is_none() {
                    request_log.record_stream(None, None, None);
                }
                shutdown_downstream_after_delivery(stream, failure.is_none()).await?;
                return Ok(());
            }
            let (responses_json, usage) = match read_pipeline_json(&mut response, &response_context, Some(live_request_id.as_str())).await {
                Ok(json) => json,
                Err(error) => {
                    return write_bad_upstream(
                        stream,
                        &dialect,
                        &mut request_log,
                        &error,
                        remote_addr_text.as_deref(),
                    )
                    .await;
                }
            };
            request_log.record_stream(None, usage, None);
            let message = dialect.json_reply(&responses_json, &client_model);
            let mut body_bytes = serde_json::to_vec(&message)?;
            if let Some(session) = redaction_session.as_ref().filter(|s| s.has_replacements())
                && let Ok(text) = std::str::from_utf8(&body_bytes)
            {
                body_bytes = session.restore_json_encoded_bytes(text).into_bytes();
            }
            if super::capture::is_enabled() {
                super::capture::set_downstream_response(&live_request_id, 200, &body_bytes);
            }
            write_http_response(stream, "200 OK", JSON, &body_bytes).await?;
            shutdown_downstream_after_delivery(stream, true).await?;
            Ok(())
        }
    }
}

/// 读完上游的整段答复并转成 Responses JSON。
async fn read_pipeline_json(
    response: &mut crate::protocol_proxy::UpstreamProxyResponse,
    responses_body: &Value,
    live_request_id: Option<&str>,
) -> anyhow::Result<(Value, Option<crate::request_log::RequestUsage>)> {
    let body = response.read_body().await?;
    if super::capture::is_enabled()
        && let Some(id) = live_request_id
    {
        super::capture::set_upstream_response(id, response.status_code, &body);
    }
    non_stream_body_to_responses(response.wire_api, &body, Some(responses_body))
}

/// 上游答了 200 但读不出来或不是预期的格式（例如一段 HTML）：给客户端回 502 和原因，
/// 请求日志记成失败，而不是直接断开连接、日志里还是 200。
async fn write_bad_upstream(
    stream: &mut tokio::net::TcpStream,
    dialect: &Dialect,
    request_log: &mut ProxyRequestLog,
    error: &anyhow::Error,
    remote_addr_text: Option<&str>,
) -> anyhow::Result<()> {
    let message = format!("上游答复无法解析：{error:#}");
    request_log.record_error("502 Bad Gateway", message.clone());
    log_gateway_failure(
        "gateway.claude_bad_upstream",
        request_log,
        &message,
        None,
        None,
        remote_addr_text,
    );
    let body = serde_json::to_vec(&dialect.error_body(502, &message))?;
    write_http_response(stream, "502 Bad Gateway", JSON, &body).await?;
    stream.shutdown().await?;
    Ok(())
}

fn is_client_rejection(error: &anyhow::Error) -> bool {
    error.is::<crate::protocol_proxy::UnsupportedInputFile>()
        || error.is::<crate::protocol_proxy::UnsupportedNativeWebSearch>()
        || error.is::<crate::protocol_proxy::UnsupportedEncryptedAgentContent>()
        || error
            .downcast_ref::<crate::vision::VlmPreprocessError>()
            .is_some_and(crate::vision::VlmPreprocessError::is_client_rejection)
}

/// Anthropic 上游原样转发：失败响应体本来就是 Anthropic 格式，原样回给客户端；
/// 成功响应按本次请求的脱敏会话还原 `{{redact-XXXX}}` 占位符。
async fn write_native(
    stream: &mut tokio::net::TcpStream,
    request_log: &mut ProxyRequestLog,
    trace: &crate::request_log::RequestTrace,
    mut response: NativeAnthropicResponse,
    wants_stream: bool,
    redaction_session: Option<&crate::gateway::redaction::RedactionSession>,
    remote_addr_text: Option<&str>,
) -> anyhow::Result<()> {
    let active_redaction = redaction_session.filter(|s| s.has_replacements());
    request_log.record_trace(trace, response.status_code, response.is_stream);
    if let Some(mut body) = response.buffered_body.take() {
        if super::capture::is_enabled() {
            super::capture::set_upstream_response(&request_log.entry.id, response.status_code, &body);
        }
        if !(200..300).contains(&response.status_code) {
            let (message, _, _, _) = crate::protocol_proxy::upstream_error_parts(
                response.status_code,
                &response.content_type,
                &body,
            );
            request_log.record_error(
                &crate::protocol_proxy::http_status_line(response.status_code),
                message,
            );
        } else if let Some(session) = active_redaction
            && let Ok(text) = std::str::from_utf8(&body)
        {
            body = session.restore_json_encoded_bytes(text).into_bytes();
        }
        if super::capture::is_enabled() {
            super::capture::set_downstream_response(&request_log.entry.id, response.status_code, &body);
        }
        write_with_retry_after(
            stream,
            response.status_code,
            &response.content_type,
            response.retry_after.as_deref(),
            &body,
        )
        .await?;
        stream.shutdown().await?;
        return Ok(());
    }
    let Some(upstream) = response.response.take() else {
        anyhow::bail!("缺少上游响应");
    };
    if !response.is_stream {
        let body = if (200..300).contains(&response.status_code) {
            upstream.bytes().await?.to_vec()
        } else {
            read_capped(upstream, ERROR_BODY_READ_LIMIT).await?.0
        };
        if super::capture::is_enabled() {
            super::capture::set_upstream_response(&request_log.entry.id, response.status_code, &body);
        }
        request_log.entry.usage = anthropic_usage(&body);
        request_log.record_usage_json(&body);
        // 客户端要流式、上游没理会 stream:true 回了整段 JSON：拆成事件流再给，Claude Code 只认流。
        if wants_stream
            && let Ok(message) = serde_json::from_slice::<Value>(&body)
            && message.get("type").and_then(Value::as_str) == Some("message")
        {
            request_log.entry.stream = true;
            write_stream_headers(stream).await?;
            let mut sse = anthropic_message_to_sse(&message);
            if let Some(session) = active_redaction
                && let Ok(text) = std::str::from_utf8(&sse)
            {
                sse = session.restore_json_encoded_bytes(text).into_bytes();
            }
            if super::capture::is_enabled() {
                super::capture::set_downstream_response(&request_log.entry.id, 200, &sse);
            }
            write_downstream_stream_bytes(stream, &sse, request_log).await?;
            request_log.record_stream(None, None, None);
            shutdown_downstream_after_delivery(stream, true).await?;
            return Ok(());
        }
        let mut out_body = body;
        if let Some(session) = active_redaction
            && let Ok(text) = std::str::from_utf8(&out_body)
        {
            out_body = session.restore_json_encoded_bytes(text).into_bytes();
        }
        if super::capture::is_enabled() {
            super::capture::set_downstream_response(&request_log.entry.id, 200, &out_body);
        }
        write_http_response(stream, "200 OK", &response.content_type, &out_body).await?;
        request_log.record_stream(None, None, None);
        shutdown_downstream_after_delivery(stream, true).await?;
        return Ok(());
    }
    write_stream_headers(stream).await?;
    let mut observer = AnthropicSseObserver::default();
    let mut restorer = active_redaction.map(|s| s.stream_restorer(true));
    let mut utf8_pending: Vec<u8> = Vec::new();
    let mut chunks = upstream.bytes_stream();
    let mut failure = None;
    let idle_timeout = crate::launcher::upstream_stream_idle_timeout();
    use futures_util::StreamExt;
    while let Some(next) = tokio::select! {
        chunk = chunks.next() => chunk.map(|result| result.map_err(|error| error.without_url().to_string())),
        _ = tokio::time::sleep(idle_timeout) => {
            Some(Err(format!(
                "上游响应流空闲超时（{} 秒没有任何数据），放弃这次转发",
                idle_timeout.as_secs()
            )))
        }
        // 客户端已经断开：别再等上游，否则这次请求的 future 挂住不结束，
        // InFlight 标记和本地限速名额一起泄漏（#3265）。
        _ = pipeline::client_gone(Some(&*stream)) => {
            request_log.record_stream(Some("客户端提前断开"), None, None);
            return Ok(());
        },
        _ = crate::request_log::wait_cancelled(Some(&request_log.entry.id)) => {
            Some(Err("请求已在请求日志中手动取消".to_string()))
        }
    } {
        match next {
            Ok(bytes) => {
                if !bytes.is_empty() {
                    if !observer.started {
                        observer.started = true;
                        request_log.mark_first_token_at(current_time_ms());
                    }
                    observer.push(&bytes);
                    request_log.entry.usage = observer.usage();
                    if super::capture::is_enabled() {
                        super::capture::append_upstream_response(&request_log.entry.id, Some(200), &bytes);
                    }
                    if let Some(restorer) = restorer.as_mut() {
                        let out = restore_stream_chunk(restorer, &mut utf8_pending, &bytes);
                        if !out.is_empty() {
                            if super::capture::is_enabled() {
                                super::capture::append_downstream_response(&request_log.entry.id, Some(200), &out);
                            }
                            write_downstream_stream_bytes(stream, &out, request_log).await?;
                        }
                    } else {
                        if super::capture::is_enabled() {
                            super::capture::append_downstream_response(&request_log.entry.id, Some(200), &bytes);
                        }
                        write_downstream_stream_bytes(stream, &bytes, request_log).await?;
                    }
                }
            }
            Err(reason) => {
                failure = Some(reason);
                break;
            }
        }
    }
    if let Some(restorer) = restorer.as_mut() {
        let mut flushed = restorer.finish().into_bytes();
        if !utf8_pending.is_empty() {
            flushed.extend_from_slice(&utf8_pending);
            utf8_pending.clear();
        }
        if !flushed.is_empty() {
            if super::capture::is_enabled() {
                super::capture::append_downstream_response(&request_log.entry.id, Some(200), &flushed);
            }
            write_downstream_stream_bytes(stream, &flushed, request_log).await?;
        }
    }
    if failure.is_none() && !observer.stopped {
        failure = Some("上游在 message_stop 之前结束了响应流".to_string());
    }
    if let Some(error) = failure.as_deref() {
        request_log.record_stream(Some(error), observer.usage(), None);
        log_gateway_failure(
            "gateway.claude_stream_failed",
            request_log,
            error,
            None,
            None,
            remote_addr_text,
        );
    } else {
        request_log.record_stream(None, observer.usage(), None);
    }
    shutdown_downstream_after_delivery(stream, failure.is_none()).await?;
    Ok(())
}

async fn write_downstream_stream_bytes(
    stream: &mut tokio::net::TcpStream,
    bytes: &[u8],
    request_log: &mut ProxyRequestLog,
) -> std::io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    stream.write_all(bytes).await.inspect_err(|error| {
        if request_log.entry.stream_outcome.is_none() {
            request_log.record_stream(Some("客户端提前断开"), None, Some(error.to_string()));
        }
    })
}

async fn shutdown_downstream_after_delivery(
    stream: &mut tokio::net::TcpStream,
    succeeded: bool,
) -> std::io::Result<()> {
    if let Err(error) = stream.shutdown().await
        && !(succeeded && crate::launcher::is_benign_shutdown_error(&error))
    {
        return Err(error);
    }
    Ok(())
}

/// 网关转发失败时写一条诊断日志（#3164）。
///
/// 这些失败原因原来只进请求日志，诊断日志里查不到，用户导出诊断日志排查时就缺了这一环。
/// 字段对齐 Codex 代理的 `helper.protocol_proxy_stream_failed`，再带上路由（供应商、上游模型、
/// 协议），方便判断是哪家上游掐断的。不带 Key / token；账号类供应商的名字里带邮箱，
/// 和 `gateway.upstream_failed` 一样只留打码后的。
fn log_gateway_failure(
    event: &str,
    request_log: &ProxyRequestLog,
    error: &str,
    upstream_error: Option<&str>,
    detail: Option<&str>,
    remote_addr_text: Option<&str>,
) {
    let entry = &request_log.entry;
    let _ = crate::diagnostic_log::append_diagnostic_log(
        event,
        json!({
            "method": entry.method,
            "path": entry.path,
            "status": crate::protocol_proxy::http_status_line(entry.status_code),
            "stream": entry.stream,
            "agent": entry.agent,
            "relayId": entry.relay_id,
            "relayName": crate::gateway::accounts::mask_account_name(&entry.relay_name),
            "model": entry.model,
            "upstreamModel": entry.upstream_model,
            "wireApi": entry.wire_api,
            "error": error,
            "upstreamError": upstream_error,
            "detail": detail,
            "remote_addr": remote_addr_text,
        }),
    );
}

/// 非流式 Anthropic 响应里的 usage。
fn anthropic_usage(body: &[u8]) -> Option<crate::request_log::RequestUsage> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let usage = value.get("usage")?;
    let number = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let cached = number("cache_read_input_tokens");
    Some(crate::request_log::RequestUsage {
        input_tokens: number("input_tokens") + cached + number("cache_creation_input_tokens"),
        output_tokens: number("output_tokens"),
        cached_tokens: cached,
        cached_tokens_known: usage
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .is_some(),
        reasoning_tokens: 0,
        service_tier: value
            .get("service_tier")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// 处理原生 SSE 流分片还原，兼容跨 TCP 包切分的多字节 UTF-8 序列。
fn restore_stream_chunk(
    restorer: &mut crate::gateway::redaction::StreamRestorer<'_>,
    utf8_pending: &mut Vec<u8>,
    bytes: &[u8],
) -> Vec<u8> {
    if utf8_pending.is_empty()
        && let Ok(text) = std::str::from_utf8(bytes)
    {
        return restorer.push(text).into_bytes();
    }
    utf8_pending.extend_from_slice(bytes);
    let mut out = Vec::new();
    let mut offset = 0usize;
    while offset < utf8_pending.len() {
        match std::str::from_utf8(&utf8_pending[offset..]) {
            Ok(valid) => {
                out.extend_from_slice(restorer.push(valid).as_bytes());
                offset = utf8_pending.len();
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    if let Ok(valid) = std::str::from_utf8(&utf8_pending[offset..offset + valid_len])
                    {
                        out.extend_from_slice(restorer.push(valid).as_bytes());
                    }
                    offset += valid_len;
                }
                if let Some(invalid_len) = err.error_len() {
                    out.extend_from_slice(restorer.finish().as_bytes());
                    out.extend_from_slice(&utf8_pending[offset..offset + invalid_len]);
                    offset += invalid_len;
                } else {
                    break;
                }
            }
        }
    }
    utf8_pending.drain(..offset);
    out
}

/// 旁路观察原样转发的 Anthropic 事件流：只取 usage 和是否收到 message_stop。
const MAX_ANTHROPIC_OBSERVER_BUFFER_BYTES: usize = 512 * 1024;

#[derive(Default)]
struct AnthropicSseObserver {
    buffer: String,
    started: bool,
    stopped: bool,
    input_tokens: u64,
    cached_tokens: u64,
    cached_tokens_known: bool,
    output_tokens: u64,
}

impl AnthropicSseObserver {
    fn process_event_block(&mut self, block: &str) {
        let Some(data) = block.lines().find_map(|line| line.strip_prefix("data:")) else {
            return;
        };
        let Ok(event) = serde_json::from_str::<Value>(data.trim()) else {
            return;
        };
        let usage = match event.get("type").and_then(Value::as_str) {
            Some("message_start") => event.pointer("/message/usage"),
            Some("message_delta") => event.get("usage"),
            Some("message_stop") => {
                self.stopped = true;
                None
            }
            _ => None,
        };
        if let Some(usage) = usage {
            let number = |key: &str| usage.get(key).and_then(Value::as_u64);
            if let Some(input) = number("input_tokens") {
                self.input_tokens = input
                    + number("cache_read_input_tokens").unwrap_or(0)
                    + number("cache_creation_input_tokens").unwrap_or(0);
            }
            if let Some(cached) = number("cache_read_input_tokens") {
                self.cached_tokens = cached;
                self.cached_tokens_known = true;
            }
            if let Some(output) = number("output_tokens") {
                self.output_tokens = output;
            }
        }
    }

    fn trim_oversized_buffer(&mut self) {
        if self.buffer.len() > MAX_ANTHROPIC_OBSERVER_BUFFER_BYTES {
            let keep_nl = self.buffer.ends_with('\n');
            self.buffer.clear();
            if keep_nl {
                self.buffer.push('\n');
            }
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.len() > MAX_ANTHROPIC_OBSERVER_BUFFER_BYTES {
            self.buffer.clear();
            let text = String::from_utf8_lossy(bytes);
            let normalized = if text.contains('\r') {
                std::borrow::Cow::Owned(text.replace("\r\n", "\n"))
            } else {
                text
            };
            let mut rest = normalized.as_ref();
            while let Some(index) = rest.find("\n\n") {
                let block = &rest[..index];
                if block.len() <= MAX_ANTHROPIC_OBSERVER_BUFFER_BYTES {
                    self.process_event_block(block);
                }
                rest = &rest[index + 2..];
            }
            if rest.len() <= MAX_ANTHROPIC_OBSERVER_BUFFER_BYTES {
                self.buffer.push_str(rest);
            } else if rest.ends_with('\n') {
                self.buffer.push('\n');
            }
            return;
        }
        if self.buffer.len().saturating_add(bytes.len()) > MAX_ANTHROPIC_OBSERVER_BUFFER_BYTES {
            let keep_nl = self.buffer.ends_with('\n');
            self.buffer.clear();
            if keep_nl {
                self.buffer.push('\n');
            }
        }
        self.buffer.push_str(&String::from_utf8_lossy(bytes));
        // 有的上游用 CRLF 分隔事件；缓冲里只留着没切完的尾巴，统一换成 LF 再切。
        if self.buffer.contains('\r') {
            self.buffer = self.buffer.replace("\r\n", "\n");
        }
        while let Some(index) = self.buffer.find("\n\n") {
            let block = self.buffer[..index].to_string();
            self.buffer.drain(..index + 2);
            self.process_event_block(&block);
        }
        self.trim_oversized_buffer();
    }

    fn usage(&self) -> Option<crate::request_log::RequestUsage> {
        (self.input_tokens > 0 || self.output_tokens > 0).then(|| {
            crate::request_log::RequestUsage {
                input_tokens: self.input_tokens,
                output_tokens: self.output_tokens,
                cached_tokens: self.cached_tokens,
                cached_tokens_known: self.cached_tokens_known,
                reasoning_tokens: 0,
                service_tier: None,
            }
        })
    }
}

/// count_tokens 也包含完整上下文，只能使用当前已鉴权的 Agent 绑定。
/// 第一个候选是 Anthropic 上游时按相同的脱敏策略询问，否则本地估算。
async fn handle_claude_count_tokens(
    stream: &mut tokio::net::TcpStream,
    gateway: &GatewaySettings,
    agent: &ToolId,
    headers: &str,
    body: Vec<u8>,
) -> anyhow::Result<()> {
    use crate::vision::ImageHandling;

    let text = match decode_protocol_proxy_request_body_owned(
        body,
        header_value_from_headers(headers, "content-encoding").as_deref(),
    ) {
        Ok(text) => text,
        Err(error) if error.is::<proxy_memory::MemoryPressure>() => {
            return write_memory_pressure(stream, &Dialect::Anthropic).await;
        }
        Err(error) => return write_dialect_error(stream, &Dialect::Anthropic, 400, &error.to_string()).await,
    };
    let _memory = match proxy_memory::reserve(text.len(), proxy_memory::Route::Gateway).await {
        Ok(reservation) => reservation,
        Err(proxy_memory::MemoryPressure) => {
            return write_memory_pressure(stream, &Dialect::Anthropic).await;
        }
    };
    let mut request: Value = match serde_json::from_str(&text) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(_) => {
            return write_dialect_error(stream, &Dialect::Anthropic, 400, "请求体必须是 JSON 对象").await;
        }
        Err(error) => {
            return write_dialect_error(
                stream,
                &Dialect::Anthropic,
                400,
                &format!("请求体不是有效的 JSON：{error}"),
            )
            .await;
        }
    };
    // 解析完立刻释放原文（#3362）。
    drop(text);
    if let Err(reason) = restore_vscode_claude_model(gateway, agent, &mut request) {
        return write_dialect_error(stream, &Dialect::Anthropic, 400, reason).await;
    }
    let model = request
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // 只是数 token，不真正发请求：用预览，别推进模型组轮换和 Key 轮询的进度。
    if let Ok(plan) = route::preview_plan_for_request(gateway, agent, &model, None, &request)
        && let Some(candidate) = plan.candidates.first()
        && candidate.relay.protocol == crate::settings::RelayProtocol::AnthropicMessages
    {
        if let Some(mut session) = super::redaction::RedactionSession::from_settings(&gateway.redaction) {
            session.redact_json_value(&mut request);
        }
        request["model"] = Value::String(candidate.upstream_model.clone());
        anthropic_inbound::sanitize_for_native_anthropic(&mut request);
        let relay = &candidate.relay;
        let mode = crate::vision::image_handling_mode(&candidate.upstream_model, &relay.model_vlm);
        if mode != ImageHandling::SendAsIs && route::request_has_images(&request) {
            // 计数不触发识图，先换成文本占位符，避免把 base64 当作正文估算。
            let stripped = request
                .get_mut("messages")
                .and_then(Value::as_array_mut)
                .is_some_and(|messages| crate::vision::strip_images_only(messages).is_ok());
            // VLM 描述尚未生成，或还有无法剥离的嵌套图片时，仅在本地估算。
            if !stripped || mode == ImageHandling::Vlm || route::request_has_images(&request) {
                return write_claude_count_estimate(stream, &request).await;
            }
        }
        let endpoint = format!(
            "{}/count_tokens",
            crate::anthropic_bridge::anthropic_messages_url(relay.base_url.trim())
        );
        let user_agent = header_value_from_headers(headers, "user-agent").unwrap_or_default();
        if let Ok(client) = crate::http_client::proxied_client_for_relay(&user_agent, &relay) {
            let mut builder = client.post(&endpoint).json(&request);
            builder = crate::relay_headers::apply_for_protocol(builder, relay);
            if let Some(beta) = header_value_from_headers(headers, "anthropic-beta") {
                builder = builder.header("anthropic-beta", beta);
            }
            if let Ok(response) = pipeline::with_preview_dispatch(
                candidate,
                plan.dispatch_policy,
                crate::protocol_proxy::send_upstream_request(builder),
            )
            .await
                && response.status().is_success()
                && let Ok((bytes, false)) = read_capped(response, ERROR_BODY_READ_LIMIT).await
            {
                write_http_response(stream, "200 OK", JSON, &bytes).await?;
                stream.shutdown().await?;
                return Ok(());
            }
        }
    }
    write_claude_count_estimate(stream, &request).await
}

async fn write_claude_count_estimate(
    stream: &mut tokio::net::TcpStream,
    request: &Value,
) -> anyhow::Result<()> {
    let estimate = anthropic_inbound::estimate_input_tokens(request);
    let body = serde_json::to_vec(&json!({ "input_tokens": estimate }))?;
    write_http_response(stream, "200 OK", JSON, &body).await?;
    stream.shutdown().await?;
    Ok(())
}

async fn handle_models(
    stream: &mut tokio::net::TcpStream,
    gateway: &GatewaySettings,
    agent: &ToolId,
    headers: &str,
) -> anyhow::Result<()> {
    let models = exposed_models(gateway, agent);
    let sdk_ids = (is_vscode(agent)
        && header_value_from_headers(headers, VSCODE_CLAUDE_HEADER).as_deref() == Some("1"))
        .then(|| models.iter().map(|model| vscode_claude_model(model)).collect::<Vec<_>>());
    let ids = sdk_ids.as_ref().unwrap_or(&models);
    let body = match agent {
        ToolId::Claude => json!({
            "data": models.iter().map(|model| json!({
                "type": "model",
                "id": model,
                "display_name": route::model_display_name(gateway, model),
                "created_at": "2026-01-01T00:00:00Z"
            })).collect::<Vec<_>>(),
            "has_more": false,
            "first_id": models.first(),
            "last_id": models.last()
        }),
        // Claude Desktop 只列 Claude 名字的模型：非 Claude 模型换成数字别名，真实名字放进 display_name。
        // 有思考档位的用 mythos-gw- 别名，Desktop 才给它出思考等级菜单。
        ToolId::Unknown(id) if id == agents::catalog_apps::CLAUDE_DESKTOP.id => {
            let binding = gateway.binding(agent);
            let rows: Vec<Value> = models
                .iter()
                .map(|model| {
                    let has_effort = binding.is_some_and(|binding| {
                        !route::model_entry_reasoning_levels(gateway, binding, model).is_empty()
                    });
                    let id = route::claude_desktop_alias(model, has_effort);
                    let mut row = json!({
                        "id": id,
                        "object": "model",
                        "type": "model",
                        "display_name": route::model_display_name(gateway, model),
                        "created": 0,
                        "created_at": "2026-01-01T00:00:00Z",
                        "owned_by": "codex-plus"
                    });
                    if id != *model {
                        row["description"] = json!("经 Codex++ 本地服务转发");
                    }
                    // #3107：报真实窗口；Desktop 只按 supports_1m 区分 200k / 1M，不到 1M 显式写 false。
                    if let Some((window, supports_1m)) = binding
                        .and_then(|binding| route::claude_desktop_window(gateway, binding, model))
                    {
                        row["max_input_tokens"] = json!(window);
                        row["supports_1m"] = json!(supports_1m);
                    }
                    row
                })
                .collect();
            json!({
                "object": "list",
                "first_id": rows.first().map(|row| row["id"].clone()),
                "last_id": rows.last().map(|row| row["id"].clone()),
                "data": rows,
                "has_more": false
            })
        }
        // 通用 Agent 不知道用哪种协议来问：一份同时符合 OpenAI 与 Anthropic 格式的列表。
        ToolId::Unknown(_) => json!({
            "object": "list",
            "data": models.iter().zip(ids).map(|(model, id)| {
                let mut row = json!({
                    "id": id,
                    "object": "model",
                    "type": "model",
                    "display_name": route::model_display_name(gateway, model),
                    "created": 0,
                    "created_at": "2026-01-01T00:00:00Z",
                    "owned_by": "codex-plus"
                });
                // 上游同步来的输入 / 输出模态：DSH 的模型发现只认这个字段，缺了就当纯文本
                //（识图模型也会发不了图）。没同步过就整段不写，输出与改动前一致。
                if let Some(architecture) = model_architecture(gateway, agent, model) {
                    row["architecture"] = architecture;
                }
                row
            }).collect::<Vec<_>>(),
            "has_more": false,
            "first_id": ids.first(),
            "last_id": ids.last()
        }),
        ToolId::Codex => json!({
            "object": "list",
            "data": models.iter().map(|model| json!({
                "id": route::codex_transport_model(model),
                "object": "model",
                "created": 0,
                "owned_by": "codex-plus"
            })).collect::<Vec<_>>()
        }),
        _ => json!({
            "object": "list",
            "data": models.iter().map(|model| json!({
                "id": model,
                "object": "model",
                "created": 0,
                "owned_by": "codex-plus"
            })).collect::<Vec<_>>()
        }),
    };
    write_http_response(stream, "200 OK", JSON, &serde_json::to_vec(&body)?).await?;
    stream.shutdown().await?;
    Ok(())
}

/// 模型声明过的输入 / 输出模态（从上游 `/models` 同步来的），给模型列表的 `architecture` 用。
fn model_architecture(gateway: &GatewaySettings, agent: &ToolId, model: &str) -> Option<Value> {
    let scoped = gateway.for_agent(agent);
    let gateway: &GatewaySettings = &scoped;
    let binding = gateway.binding(agent)?;
    for (relay, upstream) in route::model_entry_members(gateway, binding, model) {
        let Some(provider) = gateway
            .providers
            .iter()
            .find(|provider| provider.relay.id == relay.id)
        else {
            continue;
        };
        let key = crate::model_suffix::parse_model_suffix(upstream.trim())
            .0
            .to_ascii_lowercase();
        if let Some(modalities) = provider.upstream_meta.modalities.get(&key) {
            return Some(json!({
                "input_modalities": modalities.input,
                "output_modalities": modalities.output,
            }));
        }
    }
    None
}

/// 暴露给 Agent 的模型：默认模型在前，然后是池里所有能用的模型和路由组，以及绑定里声明的模型。
pub fn exposed_models(gateway: &GatewaySettings, agent: &ToolId) -> Vec<String> {
    let gateway = gateway.for_agent(agent);
    gateway
        .binding(agent)
        .map(|binding| {
            if *agent == ToolId::Codex {
                route::codex_binding_models(&gateway, binding)
            } else {
                route::binding_exposed_models(&gateway, binding)
            }
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::store::{AgentBinding, GatewayGroup, GroupMember};
    use tokio::io::AsyncReadExt;

    #[test]
    fn vscode_claude_only_interprets_complete_transport_aliases() {
        let gateway = GatewaySettings::default();
        let tool = ToolId::Unknown("vscode".into());
        for model in ["claude-cpx-vscode-local".to_owned(), format!("{VSCODE_CLAUDE_PREFIX}{}", "z".repeat(64))] {
            let mut request = json!({"model": model});
            restore_vscode_claude_model(&gateway, &tool, &mut request).unwrap();
            assert_eq!(request["model"], model);
        }
        use sha2::Digest;
        let mut gateway = gateway;
        gateway.bindings.insert("vscode".into(), AgentBinding {
            enabled: true,
            model: "test".into(),
            ..Default::default()
        });
        let id = format!("{VSCODE_CLAUDE_PREFIX}{:X}", sha2::Sha256::digest(b"test"));
        let mut spaced = json!({"model": format!("  {id}[1M]  ")});
        restore_vscode_claude_model(&gateway, &tool, &mut spaced).unwrap();
        assert_eq!(spaced["model"], "test");
        let removed = vscode_claude_model("no-longer-available");
        let mut request = json!({"model": format!("{removed}[1M]")});
        assert!(restore_vscode_claude_model(&gateway, &tool, &mut request).is_err());
        restore_vscode_claude_model(&gateway, &ToolId::Claude, &mut request).unwrap();
        assert_eq!(request["model"], format!("{removed}[1M]"));
    }

    #[test]
    fn cooling_response_identifies_requested_channel_without_disclosing_provider() {
        for (model, expected) in [
            ("codex-auto-review", "自动审批通道"),
            ("pool/codex-auto-review", "自动审批通道"),
            ("chat", "当前模型"),
        ] {
            let trace = crate::request_log::RequestTrace {
                model: model.into(),
                upstream_model: "target".into(),
                relay_name: "private-account".into(),
                ..Default::default()
            };
            let response = cooling_response(std::time::Duration::from_secs(4694), trace);
            let value: serde_json::Value = serde_json::from_slice(response.buffered_body.as_deref().unwrap()).unwrap();
            let message = value["error"]["message"].as_str().unwrap();
            assert_eq!(value["error"]["code"], "gateway_keys_cooling");
            assert!(message.contains(expected) && message.contains("target") && message.contains("4694"));
            assert!(!message.contains("private-account") && !message.contains("所有上游"));
        }
    }

    #[test]
    fn dsh_chat_cache_scopes_fallback_to_the_conversation_prefix() {
        let dsh = ToolId::parse("dsh");
        let chat = Dialect::Chat {
            include_usage: false,
        };
        let key = |request: &Value| dsh_chat_cache_session(&dsh, &chat, |_| None, request, None);
        let mut request = json!({"messages": [{"role":"system","content":"rules"}]});
        assert_eq!(key(&request), None);
        request["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"user","content":"first task"}));
        let first = key(&request).unwrap();
        request["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":"ok"}),
            json!({"role":"user","content":"follow up"}),
        ]);
        assert_eq!(key(&request).as_deref(), Some(first.as_str()));
        request["messages"][1]["content"] = json!("different task");
        assert_ne!(key(&request).unwrap(), first);
        request["metadata"] = json!({"sessionId":"real-session"});
        let session = key(&request).unwrap();
        assert_eq!(session.len(), 36);
        request["messages"][1]["content"] = json!("another task");
        assert_eq!(key(&request).unwrap(), session);
        request["metadata"]["sessionId"] = json!("other-session");
        assert_ne!(key(&request).unwrap(), session);
        assert_eq!(
            dsh_chat_cache_session(&dsh, &Dialect::Anthropic, |_| None, &request, None),
            None
        );
        assert_eq!(
            dsh_chat_cache_session(&ToolId::parse("pi"), &chat, |_| None, &request, None),
            None
        );
    }

    async fn dsh_responses_gateway() -> (GatewaySettings, wiremock::MockServer) {
        use crate::gateway::store::GatewayProvider;
        use crate::settings::{RelayMode, RelayProfile, RelayProtocol};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

        let upstream = MockServer::start().await;
        Mock::given(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"resp_1","object":"response","model":"m","status":"completed",
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
            })))
            .mount(&upstream)
            .await;
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(GatewayProvider::new(
            RelayProfile {
                id: "dsh-cache".into(),
                relay_mode: RelayMode::PureApi,
                protocol: RelayProtocol::Responses,
                base_url: format!("{}/v1", upstream.uri()),
                api_key: "mock".into(),
                model_list: "m".into(),
                ..Default::default()
            },
            "manual",
        ));
        gateway.bindings.insert(
            "dsh".into(),
            AgentBinding {
                enabled: true,
                model: "m".into(),
                ..Default::default()
            },
        );
        (gateway, upstream)
    }

    async fn send_dsh_chat(gateway: &GatewaySettings, header: &str, body: &Value) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        handle_claude_messages(
            &mut server,
            gateway,
            ToolId::parse("dsh"),
            Dialect::Chat {
                include_usage: false,
            },
            "POST",
            "/gw/dsh/v1/chat/completions",
            &format!("POST / HTTP/1.1\r\n{header}\r\n"),
            serde_json::to_vec(body).unwrap(),
            None,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dsh_chat_cache_reaches_pure_api_responses() {
        let (gateway, upstream) = dsh_responses_gateway().await;
        for (header, key) in [
            ("", None),
            ("Session-Id: explicit", None),
            ("Thread-Id: thread", Some("client-key")),
        ] {
            let mut body = json!({"model":"m","messages":[{"role":"user","content":"first task"}]});
            if let Some(key) = key {
                body["prompt_cache_key"] = json!(key);
            }
            send_dsh_chat(&gateway, header, &body).await;
        }
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        let first = requests[0].body_json::<Value>().unwrap();
        let generated = first["prompt_cache_key"].as_str().unwrap();
        assert_eq!(generated.len(), 36);
        for (request, session, cache) in [
            (&requests[0], generated, generated),
            (&requests[1], "explicit", "explicit"),
            (&requests[2], "thread", "client-key"),
        ] {
            assert_eq!(request.headers["session-id"], session);
            assert_eq!(request.headers["thread-id"], session);
            assert_eq!(
                request.body_json::<Value>().unwrap()["prompt_cache_key"],
                cache
            );
        }
    }

    const CUSTOMER: &str = "CUSTOMER-482731";

    async fn redacted_dsh_gateway() -> (GatewaySettings, wiremock::MockServer) {
        use crate::gateway::redaction::RedactionRule;

        let (mut gateway, upstream) = dsh_responses_gateway().await;
        gateway.redaction.enabled = true;
        gateway.redaction.rules.push(RedactionRule {
            id: "customer".into(),
            name: "客户编号".into(),
            pattern: CUSTOMER.into(),
            is_regex: false,
            enabled: true,
        });
        (gateway, upstream)
    }

    #[tokio::test]
    async fn dsh_chat_cache_redacts_explicit_and_fallback_headers() {
        let digest = dsh_cache_digest(CUSTOMER);
        for name in [
            "X-DSH-Session-Id", "thread-id", "session-id", "x-thread-id",
            "x-claude-code-session-id", "session_id", "x-session-id",
        ] {
            let (gateway, upstream) = redacted_dsh_gateway().await;
            let mut body = json!({
                "model":"m",
                "messages":[{"role":"user","content":CUSTOMER}]
            });
            // 回退头要在没有正文会话标识时才能被选中。
            if name == "X-DSH-Session-Id" {
                body["metadata"] = json!({"sessionId":CUSTOMER});
            }
            let header = format!("{name}: {CUSTOMER}");
            send_dsh_chat(&gateway, &header, &body).await;
            body["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":"ok"}),
                json!({"role":"user","content":"follow up"}),
            ]);
            send_dsh_chat(&gateway, &header, &body).await;
            send_dsh_chat(&gateway, &format!("{name}: ordinary"), &body).await;
            let requests = upstream.received_requests().await.unwrap();
            assert_eq!(requests.len(), 3);
            for (request, expected) in requests.iter().zip([digest.as_str(), &digest, "ordinary"]) {
                for value in request.headers.values() {
                    assert!(!String::from_utf8_lossy(value.as_bytes()).contains(CUSTOMER), "{name}");
                }
                assert!(!String::from_utf8_lossy(&request.body).contains(CUSTOMER), "{name}");
                assert_eq!(request.headers["session-id"], expected, "{name}");
                assert_eq!(request.headers["thread-id"], expected, "{name}");
                assert_eq!(request.body_json::<Value>().unwrap()["prompt_cache_key"], expected, "{name}");
            }
        }
    }

    #[tokio::test]
    async fn dsh_chat_cache_keeps_redacted_ids_out_of_upstream_headers_and_body() {
        let (gateway, upstream) = redacted_dsh_gateway().await;
        let mut body = json!({
            "model":"m",
            "metadata":{"sessionId":CUSTOMER},
            "messages":[{"role":"user","content":"first task"}]
        });
        send_dsh_chat(&gateway, "", &body).await;
        body["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":"ok"}),
            json!({"role":"user","content":"follow up"}),
        ]);
        send_dsh_chat(&gateway, "", &body).await;
        body["prompt_cache_key"] = json!("client-key");
        send_dsh_chat(&gateway, "", &body).await;
        body["prompt_cache_key"] = json!(format!("client-{CUSTOMER}"));
        send_dsh_chat(&gateway, "", &body).await;
        // 没有其他会话标识时，客户端缓存键也可能被用作会话头。
        body.as_object_mut().unwrap().remove("metadata");
        send_dsh_chat(&gateway, "", &body).await;

        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(requests.len(), 5);
        let session = requests[0].headers["session-id"].to_str().unwrap();
        assert_eq!(session.len(), 36);
        for request in &requests {
            for value in request.headers.values() {
                assert!(!String::from_utf8_lossy(value.as_bytes()).contains(CUSTOMER));
            }
            assert!(!String::from_utf8_lossy(&request.body).contains(CUSTOMER));
        }
        let keyed = requests[3].body_json::<Value>().unwrap();
        let digest = keyed["prompt_cache_key"].as_str().unwrap();
        assert_eq!(digest.len(), 36);
        assert_ne!(digest, session);
        for (request, session, cache) in [
            (&requests[0], session, session),
            (&requests[1], session, session),
            (&requests[2], session, "client-key"),
            (&requests[3], session, digest),
            (&requests[4], digest, digest),
        ] {
            assert_eq!(request.headers["session-id"], session);
            assert_eq!(request.headers["thread-id"], session);
            assert_eq!(
                request.body_json::<Value>().unwrap()["prompt_cache_key"],
                cache
            );
        }
    }

    async fn models_response(gateway: &GatewaySettings, agent: &ToolId, gemini: bool) -> Value {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        if gemini {
            handle_gemini_models(&mut server, gateway, agent)
                .await
                .unwrap();
        } else {
            handle_models(&mut server, gateway, agent, "").await.unwrap();
        }
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    }

    #[tokio::test]
    async fn models_list_reports_upstream_modalities_when_synced() {
        use crate::gateway::store::{GatewayProvider, SyncedModalities};
        use crate::settings::RelayProfile;

        let mut gateway = GatewaySettings::default();
        let mut provider = GatewayProvider::new(
            RelayProfile {
                id: "ofox".to_string(),
                model_list: "gpt-5.5\nglm-5.2".to_string(),
                ..RelayProfile::default()
            },
            "manual",
        );
        provider.upstream_meta.modalities.insert(
            "gpt-5.5".to_string(),
            SyncedModalities {
                input: vec!["text".to_string(), "image".to_string()],
                output: vec!["text".to_string()],
            },
        );
        gateway.providers.push(provider);
        gateway.bindings.insert(
            "dsh".to_string(),
            AgentBinding {
                enabled: true,
                ..AgentBinding::default()
            },
        );

        let body = models_response(&gateway, &ToolId::Unknown("dsh".to_string()), false).await;
        let rows = body["data"].as_array().unwrap();
        let gpt = rows
            .iter()
            .find(|row| row["id"] == "gpt-5.5")
            .expect("gpt-5.5 应在模型列表里");
        assert_eq!(
            gpt["architecture"]["input_modalities"],
            json!(["text", "image"])
        );
        assert_eq!(gpt["architecture"]["output_modalities"], json!(["text"]));
        let glm = rows
            .iter()
            .find(|row| row["id"] == "glm-5.2")
            .expect("glm-5.2 应在模型列表里");
        assert!(
            glm.get("architecture").is_none(),
            "没同步过模态的模型不带 architecture"
        );
    }

    #[tokio::test]
    async fn renamed_groups_refresh_all_model_list_display_fields_without_changing_ids() {
        let mut gateway = GatewaySettings::default();
        for id in ["聚合供应商-1", "second"] {
            gateway.groups.push(GatewayGroup {
                id: id.to_string(),
                name: id.to_string(),
                members: vec![GroupMember {
                    model: "gpt-6.1-sol".to_string(),
                    weight: 1,
                }],
                ..GatewayGroup::default()
            });
        }
        for id in ["claude", "claude-desktop", "opencode", "gemini-cli"] {
            gateway.bindings.insert(
                id.to_string(),
                AgentBinding {
                    model: "gpt-6.1-sol".to_string(),
                    ..AgentBinding::default()
                },
            );
        }
        for names in [
            ["6.1 Sol", "工作组"],
            ["日常编码", "备用 Sol"],
            ["Sol again", "另一个组"],
        ] {
            for (group, name) in gateway.groups.iter_mut().zip(names) {
                group.name = name.to_string();
            }
            for agent in [
                ToolId::Claude,
                ToolId::Unknown("claude-desktop".to_string()),
                ToolId::Unknown("opencode".to_string()),
                ToolId::Unknown("gemini-cli".to_string()),
            ] {
                let gemini = agent.as_str() == "gemini-cli";
                let response = models_response(&gateway, &agent, gemini).await;
                let rows = response[if gemini { "models" } else { "data" }]
                    .as_array()
                    .unwrap();
                for (model, name) in [
                    ("gpt-6.1-sol".to_string(), "gpt-6.1-sol"),
                    (gateway.groups[0].model_id(), names[0]),
                    (gateway.groups[1].model_id(), names[1]),
                ] {
                    let id = if gemini {
                        format!("models/{model}")
                    } else if agent.as_str() == "claude-desktop" {
                        route::claude_desktop_alias(&model, false)
                    } else {
                        model
                    };
                    let row = rows
                        .iter()
                        .find(|row| row[if gemini { "name" } else { "id" }] == id)
                        .unwrap();
                    assert_eq!(
                        row[if gemini {
                            "displayName"
                        } else {
                            "display_name"
                        }],
                        name
                    );
                }
            }
        }
    }

    /// #3107：Claude Desktop 的模型列表按池里配置的窗口报 `max_input_tokens`，到 1M 才 `supports_1m: true`；
    /// id 保持原别名不加 `[1m]` 后缀，没配窗口的模型两个字段都不写。
    #[tokio::test]
    async fn claude_desktop_models_declare_window_and_1m_only_from_one_million() {
        let relay = crate::settings::RelayProfile {
            id: "up".to_string(),
            name: "up".to_string(),
            relay_mode: crate::settings::RelayMode::PureApi,
            base_url: "https://up.test/v1".to_string(),
            api_key: "sk-up".to_string(),
            model_list: "kimi-k3\nglm-5.3\nplain-model".to_string(),
            ..Default::default()
        };
        let mut provider: crate::gateway::store::GatewayProvider =
            serde_json::from_value(json!({ "relay": relay })).unwrap();
        provider.model_windows.insert("kimi-k3".into(), 1_000_000);
        provider.model_windows.insert("glm-5.3".into(), 400_000);
        let mut gateway = GatewaySettings {
            providers: vec![provider],
            ..GatewaySettings::default()
        };
        gateway.bindings.insert(
            "claude-desktop".to_string(),
            AgentBinding {
                enabled: true,
                model: "kimi-k3".to_string(),
                ..AgentBinding::default()
            },
        );
        let agent = ToolId::Unknown("claude-desktop".to_string());
        let response = models_response(&gateway, &agent, false).await;
        let rows = response["data"].as_array().unwrap();
        let row = |model: &str| {
            rows.iter()
                .find(|row| row["display_name"] == model)
                .unwrap_or_else(|| panic!("{model}: {rows:?}"))
        };

        let kimi = row("kimi-k3");
        assert!(!kimi["id"].as_str().unwrap().contains('['), "{kimi}");
        assert_eq!(kimi["max_input_tokens"], 1_000_000);
        assert_eq!(kimi["supports_1m"], true);

        let glm = row("glm-5.3");
        assert!(!glm["id"].as_str().unwrap().contains('['), "{glm}");
        assert_eq!(glm["max_input_tokens"], 400_000);
        assert_eq!(glm["supports_1m"], false);

        let plain = row("plain-model");
        assert!(plain.get("max_input_tokens").is_none(), "{plain}");
        assert!(plain.get("supports_1m").is_none(), "{plain}");

        // 选了 1M 选项后发回来的 `<别名>[1m]` 仍还原成原模型。
        let binding = gateway.binding(&agent).unwrap();
        let id = format!("{}[1m]", kimi["id"].as_str().unwrap());
        assert_eq!(
            route::effective_model(&gateway, binding, "glm-5.3", &id),
            "kimi-k3"
        );
    }

    #[test]
    fn gateway_paths_split_into_agent_and_tail() {
        assert_eq!(
            split_gateway_path("/gw/claude/v1/messages"),
            Some((ToolId::Claude, "/messages".to_string()))
        );
        assert_eq!(
            split_gateway_path("/gw/claude/messages/count_tokens"),
            Some((ToolId::Claude, "/messages/count_tokens".to_string()))
        );
        assert_eq!(
            split_gateway_path("/gw/grok/v1/responses"),
            Some((ToolId::Grok, "/responses".to_string()))
        );
        assert_eq!(
            split_gateway_path("/gw/grok/v1/models/"),
            Some((ToolId::Grok, "/models".to_string()))
        );
        assert_eq!(
            split_gateway_path("/gw/codex/v1/responses"),
            Some((ToolId::Codex, "/responses".to_string()))
        );
        assert_eq!(split_gateway_path("/gw/other/x"), None);
        assert_eq!(
            split_gateway_path("/gw/opencode/v1/chat/completions"),
            Some((
                ToolId::Unknown("opencode".to_string()),
                "/chat/completions".to_string()
            ))
        );
        assert_eq!(
            split_gateway_path("/gw/opencode/v1beta/models/m:generateContent"),
            Some((
                ToolId::Unknown("opencode".to_string()),
                "/v1beta/models/m:generateContent".to_string()
            ))
        );
        assert_eq!(split_gateway_path("/v1/messages"), None);
    }

    #[test]
    fn unauthenticated_health_probe_matches_liveness_paths_only() {
        assert!(is_unauthenticated_health_probe("HEAD", "/api/hello"));
        assert!(is_unauthenticated_health_probe("GET", "/api/hello"));
        // 真实推理端点必须继续走认证，不能被探针放行误伤。
        assert!(!is_unauthenticated_health_probe("POST", "/api/hello"));
        assert!(!is_unauthenticated_health_probe("HEAD", "/messages"));
        assert!(!is_unauthenticated_health_probe("HEAD", "/v1/messages"));
        assert!(!is_unauthenticated_health_probe("GET", "/api/hello/x"));
    }

    #[test]
    fn client_token_reads_api_key_or_bearer() {
        let headers = "POST /gw/claude/v1/messages HTTP/1.1\r\nx-api-key: cpx-gw-claude-1\r\n";
        assert_eq!(client_token(headers).as_deref(), Some("cpx-gw-claude-1"));
        let headers = "POST / HTTP/1.1\r\nAuthorization: Bearer cpx-gw-grok-2\r\n";
        assert_eq!(client_token(headers).as_deref(), Some("cpx-gw-grok-2"));
        assert_eq!(client_token("POST / HTTP/1.1\r\n"), None);
    }

    #[test]
    fn native_observer_collects_usage_and_stop() {
        let mut observer = AnthropicSseObserver::default();
        observer.push(b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":90,\"output_tokens\":1}}}\n\n");
        observer.push(b"event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":7}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
        let usage = observer.usage().unwrap();
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.cached_tokens, 90);
        assert!(usage.cached_tokens_known);
        assert_eq!(usage.output_tokens, 7);
        assert!(observer.stopped);
    }

    #[test]
    fn anthropic_request_usage_preserves_cache_presence() {
        for (cached, known) in [
            (None, false),
            (Some(0), true),
        ] {
            let mut usage = json!({"input_tokens": 10, "output_tokens": 2});
            if let Some(cached) = cached {
                usage["cache_read_input_tokens"] = json!(cached);
            }
            let body = serde_json::to_vec(&json!({"usage":usage})).unwrap();
            assert_eq!(anthropic_usage(&body).unwrap().cached_tokens_known, known);
            let mut observer = AnthropicSseObserver::default();
            let event = json!({"type":"message_start","message":{"usage":usage}});
            observer.push(format!("data: {event}\n\n").as_bytes());
            assert_eq!(observer.usage().unwrap().cached_tokens_known, known);
        }
    }

    #[tokio::test]
    async fn handle_claude_messages_preserves_local_memory_pressure_headers_and_code() {
        use crate::gateway::store::GatewayProvider;
        use crate::settings::{RelayMode, RelayProfile, RelayProtocol};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

        let upstream = MockServer::start().await;
        Mock::given(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": {
                    "type": "server_error",
                    "code": crate::protocol_proxy::LOCAL_MEMORY_PRESSURE_CODE,
                    "message": "本机内存不足，本次请求尚未转发"
                }
            })))
            .mount(&upstream)
            .await;

        let mut gateway = GatewaySettings::default();
        gateway.providers.push(GatewayProvider::new(
            RelayProfile {
                id: "claude-mem-pressure".into(),
                relay_mode: RelayMode::PureApi,
                protocol: RelayProtocol::Responses,
                base_url: format!("{}/v1", upstream.uri()),
                api_key: "mock".into(),
                model_list: "m".into(),
                ..Default::default()
            },
            "manual",
        ));
        gateway.bindings.insert(
            "claude".into(),
            AgentBinding {
                enabled: true,
                model: "m".into(),
                ..Default::default()
            },
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let body = serde_json::to_vec(&json!({
            "model": "m",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        handle_claude_messages(
            &mut server,
            &gateway,
            ToolId::Claude,
            Dialect::Anthropic,
            "POST",
            "/gw/claude/v1/messages",
            "POST /gw/claude/v1/messages HTTP/1.1\r\n",
            body,
            None,
        )
        .await
        .unwrap();

        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        let (head, json_body) = response.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 503 Service Unavailable"), "{head}");
        assert!(
            head.contains(&format!("{}: 1", proxy_memory::PRESSURE_HEADER)),
            "{head}"
        );
        let parsed: Value = serde_json::from_str(json_body).unwrap();
        assert_eq!(parsed["error"]["code"], proxy_memory::PRESSURE_CODE);
    }

    #[test]
    fn native_observer_caps_buffer_on_malformed_stream_and_still_tracks_subsequent_stop() {
        let mut observer = AnthropicSseObserver::default();
        let junk = vec![b'x'; MAX_ANTHROPIC_OBSERVER_BUFFER_BYTES + 128 * 1024];
        observer.push(&junk);
        assert!(
            observer.buffer.len() <= MAX_ANTHROPIC_OBSERVER_BUFFER_BYTES,
            "observer buffer must stay bounded: {}",
            observer.buffer.len()
        );
        observer.push(b"\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
        assert!(observer.stopped);
    }

    #[tokio::test]
    async fn handle_claude_messages_restores_redaction_on_native_anthropic_stream_and_json() {
        use crate::gateway::redaction::{RedactionRule, RedactionSettings};
        use crate::gateway::store::GatewayProvider;
        use crate::settings::{RelayMode, RelayProfile, RelayProtocol};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

        let upstream = MockServer::start().await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [{"type": "text", "text": "Echo {{redact-0001}}"}],
                "usage": {"input_tokens": 5, "output_tokens": 3}
            })))
            .up_to_n_times(1)
            .mount(&upstream)
            .await;
        Mock::given(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Key {{redact-0001}} ok\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    ),
            )
            .mount(&upstream)
            .await;

        let mut gateway = GatewaySettings::default();
        gateway.redaction = RedactionSettings {
            enabled: true,
            builtin_patterns: false,
            rules: vec![RedactionRule {
                id: "r1".into(),
                name: "secret".into(),
                pattern: "TOPSECRET_VALUE_999".into(),
                is_regex: false,
                enabled: true,
            }],
        };
        gateway.providers.push(GatewayProvider::new(
            RelayProfile {
                id: "native-anthropic-redact".into(),
                relay_mode: RelayMode::PureApi,
                protocol: RelayProtocol::AnthropicMessages,
                base_url: format!("{}/v1", upstream.uri()),
                api_key: "sk-ant-mock".into(),
                model_list: "claude-sonnet".into(),
                ..Default::default()
            },
            "manual",
        ));
        gateway.bindings.insert(
            "claude".into(),
            AgentBinding {
                enabled: true,
                model: "claude-sonnet".into(),
                ..Default::default()
            },
        );

        // 1. 非流式响应还原
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let body = serde_json::to_vec(&json!({
            "model": "claude-sonnet",
            "max_tokens": 16,
            "stream": false,
            "messages": [{"role": "user", "content": "Use TOPSECRET_VALUE_999"}]
        }))
        .unwrap();
        handle_claude_messages(
            &mut server,
            &gateway,
            ToolId::Claude,
            Dialect::Anthropic,
            "POST",
            "/gw/claude/v1/messages",
            "POST /gw/claude/v1/messages HTTP/1.1\r\n",
            body,
            None,
        )
        .await
        .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(
            response.contains("Echo TOPSECRET_VALUE_999"),
            "非流式 Anthropic 原生响应应还原脱敏占位符: {response}"
        );
        assert!(!response.contains("{{redact-0001}}"), "{response}");

        // 2. 流式 SSE 响应还原
        let mut client2 = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut server2, _) = listener.accept().await.unwrap();
        let body2 = serde_json::to_vec(&json!({
            "model": "claude-sonnet",
            "max_tokens": 16,
            "stream": true,
            "messages": [{"role": "user", "content": "Use TOPSECRET_VALUE_999"}]
        }))
        .unwrap();
        handle_claude_messages(
            &mut server2,
            &gateway,
            ToolId::Claude,
            Dialect::Anthropic,
            "POST",
            "/gw/claude/v1/messages",
            "POST /gw/claude/v1/messages HTTP/1.1\r\n",
            body2,
            None,
        )
        .await
        .unwrap();
        let mut sse_response = String::new();
        client2.read_to_string(&mut sse_response).await.unwrap();
        assert!(
            sse_response.contains("TOPSECRET_VALUE_999"),
            "流式 Anthropic 原生响应应跨事件还原脱敏占位符: {sse_response}"
        );
        assert!(!sse_response.contains("{{redact-0001}}"), "{sse_response}");
    }
}
