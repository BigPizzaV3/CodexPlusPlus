use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::settings::{WebSearchProvider, WebSearchSettings};

const EXA_SEARCH_ENDPOINT: &str = "https://api.exa.ai/search";
const TAVILY_SEARCH_ENDPOINT: &str = "https://api.tavily.com/search";
pub const MAX_WEB_SEARCH_RESPONSE_BODY_BYTES: usize = 1024 * 1024;
const MAX_RESULT_TEXT_CHARS: usize = 2000;
const MAX_CONCURRENT_WEB_SEARCH_CALLS: usize = 3;
const MAX_WEB_SEARCH_QUERIES_PER_CALL: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchResult {
    pub title: String,
    pub url: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchToolCall {
    pub call_id: String,
    pub queries: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchToolOutput {
    pub call_id: String,
    pub queries: Vec<String>,
    /// 完整结果文本，仅用于当轮 followup 的 tool 输出，让模型读到内容片段。
    pub content: String,
    /// 紧凑摘要，仅保留查询标题与「标题 - URL」列表，用于回填会话历史，
    /// 避免完整搜索正文以 assistant 消息形态污染聊天记录。
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedChatResponse {
    pub id: String,
    pub model: String,
    pub message: Value,
    pub finish_reason: Option<String>,
    pub usage: Option<Value>,
}

impl ParsedChatResponse {
    pub fn web_search_calls(&self) -> anyhow::Result<Vec<WebSearchToolCall>> {
        let (calls, has_client_tool) = self.web_search_calls_with_client_tools()?;
        if has_client_tool && !calls.is_empty() {
            bail!("服务端 Web 搜索暂不支持与其它工具在同轮混合调用");
        }
        Ok(calls)
    }

    pub(crate) fn web_search_calls_with_client_tools(
        &self,
    ) -> anyhow::Result<(Vec<WebSearchToolCall>, bool)> {
        let Some(tool_calls) = self.message.get("tool_calls").and_then(Value::as_array) else {
            return Ok((Vec::new(), false));
        };
        let has_web_search = tool_calls.iter().any(|tool_call| {
            tool_call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .is_some_and(|name| name == "web_search")
        });
        let has_client_tool = tool_calls.iter().any(|tool_call| {
            tool_call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .is_some_and(|name| name != "web_search")
        });
        if has_web_search && has_client_tool {
            // 流式编排可以执行 web_search，同时把客户端工具交还 Codex。
            // 严格版 web_search_calls() 仍保留该错误，供非流式路径使用。
        }
        if !has_web_search {
            // 模型选择 apply_patch、view_image 等客户端工具时，正常把工具调用交还
            // Codex 执行；这不是 Web Search 编排可以代替的请求。
            return Ok((Vec::new(), has_client_tool));
        }

        let mut calls = Vec::new();
        for tool_call in tool_calls {
            let is_web_search = tool_call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .is_some_and(|name| name == "web_search");
            if !is_web_search {
                continue;
            }
            let function = tool_call.get("function").unwrap_or(&Value::Null);
            let call_id = tool_call
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("web_search 工具调用缺少 id"))?;
            let arguments: std::borrow::Cow<'_, str> = match &function["arguments"] {
                Value::String(value) => value.as_str().into(),
                object @ Value::Object(_) => object.to_string().into(),
                _ => bail!("web_search 工具参数必须是 JSON 对象"),
            };
            let queries = query_from_arguments(&arguments)
                .with_context(|| format!("web_search 调用 {call_id} 缺少有效查询词"))?;
            calls.push(WebSearchToolCall {
                call_id: call_id.to_string(),
                queries,
            });
        }
        Ok((calls, has_client_tool))
    }
}

pub async fn execute_web_search(
    settings: &WebSearchSettings,
    query: &str,
) -> anyhow::Result<Vec<WebSearchResult>> {
    let endpoint = match settings.provider {
        WebSearchProvider::Exa => EXA_SEARCH_ENDPOINT,
        WebSearchProvider::Tavily => TAVILY_SEARCH_ENDPOINT,
    };
    execute_web_search_at(settings, query, endpoint).await
}

async fn execute_web_search_at(
    settings: &WebSearchSettings,
    query: &str,
    endpoint: &str,
) -> anyhow::Result<Vec<WebSearchResult>> {
    let query = query.trim();
    if query.is_empty() {
        bail!("Web 搜索查询词不能为空");
    }
    let result_limit = settings.result_limit.clamp(1, 20) as usize;
    let timeout = Duration::from_secs(settings.timeout_seconds.clamp(1, 60));
    let connect_timeout = Duration::from_secs(5).min(timeout);
    let client = crate::http_client::finish_proxied_client(reqwest::Client::builder()
        .user_agent(format!(
            "CodexPlusPlus-WebSearch/{}",
            env!("CARGO_PKG_VERSION")
        ))
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .timeout(timeout),
        Some(endpoint),
    )
        .context("创建 Web 搜索 HTTP client 失败")?;

    let request = match settings.provider {
        WebSearchProvider::Exa => {
            let api_key =
                configured_api_key(&settings.exa_api_key, &settings.exa_api_key_env, "Exa")?;
            client
                .post(endpoint)
                .header("x-api-key", api_key)
                .json(&json!({
                    "query": query,
                    "numResults": result_limit,
                    "contents": { "text": true }
                }))
        }
        WebSearchProvider::Tavily => {
            let api_key = configured_api_key(
                &settings.tavily_api_key,
                &settings.tavily_api_key_env,
                "Tavily",
            )?;
            client.post(endpoint).bearer_auth(api_key).json(&json!({
                "query": query,
                "max_results": result_limit,
                "search_depth": "basic"
            }))
        }
    };

    let _ = crate::diagnostic_log::append_diagnostic_log(
        "web_search.provider_request",
        json!({
            "provider": provider_label(settings.provider),
            "queryLength": query.chars().count(),
            "resultLimit": result_limit,
            "timeoutSeconds": timeout.as_secs()
        }),
    );
    let mut response = request.send().await.context("Web 搜索请求失败")?;
    let status = response.status();
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "web_search.provider_status",
        json!({
            "provider": provider_label(settings.provider),
            "statusCode": status.as_u16(),
            "queryLength": query.chars().count()
        }),
    );
    if !status.is_success() {
        bail!(
            "{} 搜索返回 {}",
            provider_label(settings.provider),
            web_search_status_category(status.as_u16())
        );
    }
    let body = read_limited_body(&mut response).await?;
    let results = match settings.provider {
        WebSearchProvider::Exa => parse_exa_results(&body).map_err(|_| {
            anyhow::anyhow!("{} 搜索响应解析失败", provider_label(settings.provider))
        })?,
        WebSearchProvider::Tavily => parse_tavily_results(&body).map_err(|_| {
            anyhow::anyhow!("{} 搜索响应解析失败", provider_label(settings.provider))
        })?,
    };
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "web_search.result_count",
        json!({
            "provider": provider_label(settings.provider),
            "resultCount": results.len()
        }),
    );
    Ok(results
        .into_iter()
        .take(result_limit)
        .map(|result| WebSearchResult {
            content: truncate_chars(&result.content, MAX_RESULT_TEXT_CHARS),
            ..result
        })
        .collect())
}

pub async fn execute_web_search_calls(
    settings: &WebSearchSettings,
    calls: &[WebSearchToolCall],
) -> anyhow::Result<Vec<WebSearchToolOutput>> {
    execute_web_search_calls_at(settings, calls, None).await
}

pub(crate) async fn execute_web_search_calls_at(
    settings: &WebSearchSettings,
    calls: &[WebSearchToolCall],
    search_endpoint: Option<&str>,
) -> anyhow::Result<Vec<WebSearchToolOutput>> {
    if calls
        .iter()
        .any(|call| call.queries.iter().all(|query| query.trim().is_empty()))
    {
        bail!("Web 搜索调用缺少有效查询词");
    }

    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_WEB_SEARCH_CALLS));
    struct PendingWebSearch {
        call_index: usize,
        query: String,
    }

    let pending_searches = calls
        .iter()
        .enumerate()
        .flat_map(|(call_index, call)| {
            call.queries.iter().map(move |query| PendingWebSearch {
                call_index,
                query: query.clone(),
            })
        })
        .collect::<Vec<_>>();
    let mut searches = Vec::with_capacity(pending_searches.len());
    for pending_search in pending_searches {
        let semaphore = semaphore.clone();
        searches.push(async move {
            let permit = semaphore
                .acquire_owned()
                .await
                .context("获取 Web 搜索并发额度失败");
            let result = match permit {
                Ok(_permit) => match search_endpoint {
                    Some(endpoint) => {
                        execute_web_search_at(settings, &pending_search.query, endpoint).await
                    }
                    None => execute_web_search(settings, &pending_search.query).await,
                },
                Err(error) => Err(error),
            };
            (pending_search.call_index, pending_search.query, result)
        });
    }

    let mut grouped_results = (0..calls.len()).map(|_| Vec::new()).collect::<Vec<_>>();
    for (call_index, query, result) in join_all(searches).await {
        grouped_results[call_index].push((query, result));
    }

    // 所有查询全部失败时视为 provider 整体故障：交给调用方按 item 级降级收尾，
    // 不把失败文本伪装成正常结果继续二段编排。部分失败仍按原逻辑折叠。
    if !calls.is_empty()
        && grouped_results
            .iter()
            .flatten()
            .all(|(_, result)| result.is_err())
    {
        if let Some((_, Err(error))) = grouped_results
            .iter()
            .flatten()
            .find(|(_, result)| result.is_err())
        {
            return Err(anyhow::anyhow!(
                "{} 搜索失败（{}）",
                provider_label(settings.provider),
                fixed_web_search_error_category(error)
            ));
        }
    }

    let mut outputs = Vec::with_capacity(calls.len());
    for (call, call_results) in calls.iter().zip(grouped_results) {
        let (content, summary) = format_search_call_results(call_results);
        outputs.push(WebSearchToolOutput {
            call_id: call.call_id.clone(),
            queries: call.queries.clone(),
            content,
            summary,
        });
    }
    Ok(outputs)
}

fn format_search_call_results(
    results: Vec<(String, anyhow::Result<Vec<WebSearchResult>>)>,
) -> (String, String) {
    let mut content = String::new();
    let mut summary = String::new();
    for (query, result) in results {
        if !content.is_empty() {
            content.push('\n');
        }
        if !summary.is_empty() {
            summary.push_str("\n\n");
        }
        match result {
            Ok(results) => {
                content.push_str(&format_search_results(&query, &results));
                summary.push_str(&summarize_search_results(&query, &results));
            }
            Err(error) => {
                let failed = format!("Web search failed for query: {query}\nError: {error:#}");
                content.push_str(&failed);
                summary.push_str(&failed);
            }
        }
    }
    (content, summary)
}

pub fn parse_chat_response(body: &[u8], content_type: &str) -> anyhow::Result<ParsedChatResponse> {
    let text = std::str::from_utf8(body).context("Chat 上游响应不是有效 UTF-8")?;
    if content_type.contains("text/event-stream") || text.trim_start().starts_with("data:") {
        parse_chat_sse_response(text)
    } else {
        parse_chat_json_response(text)
    }
}

fn parse_chat_json_response(text: &str) -> anyhow::Result<ParsedChatResponse> {
    let body: Value = serde_json::from_str(text).context("Chat 上游 JSON 解析失败")?;
    let choice = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| anyhow::anyhow!("Chat 上游响应缺少 choices"))?;
    let message = choice
        .get("message")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Chat 上游响应缺少 message"))?;
    Ok(ParsedChatResponse {
        id: body
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("chatcmpl_web_search")
            .to_string(),
        model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        message,
        finish_reason: choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        usage: body.get("usage").cloned(),
    })
}

fn parse_chat_sse_response(text: &str) -> anyhow::Result<ParsedChatResponse> {
    let normalized = text.replace("\r\n", "\n");
    let mut id = String::new();
    let mut model = String::new();
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = BTreeMap::new();
    let mut finish_reason = None;
    let mut usage = None;
    let mut saw_done = false;

    for block in normalized.split("\n\n") {
        let mut event_name = None;
        for line in block.lines() {
            if let Some(event) = line.strip_prefix("event:").map(str::trim) {
                event_name = Some(event.to_string());
            }
        }
        let data = block
            .lines()
            .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
            .collect::<Vec<_>>()
            .join("\n");
        if data.trim().is_empty() {
            continue;
        }
        if data.trim() == "[DONE]" {
            saw_done = true;
            break;
        }
        let chunk: Value = serde_json::from_str(&data).context("Chat SSE 数据解析失败")?;
        if event_name.as_deref() == Some("error") {
            let message = chunk
                .pointer("/error/message")
                .or_else(|| chunk.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("Chat 上游返回流式错误");
            bail!("{message}");
        }
        if let Some(error) = chunk.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Chat 上游返回流式错误");
            bail!("{message}");
        }
        if id.is_empty() {
            if let Some(value) = chunk.get("id").and_then(Value::as_str) {
                id = value.to_string();
            }
        }
        if model.is_empty() {
            if let Some(value) = chunk.get("model").and_then(Value::as_str) {
                model = value.to_string();
            }
        }
        if let Some(value) = chunk.get("usage").filter(|value| !value.is_null()) {
            usage = Some(value.clone());
        }
        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            continue;
        };
        if let Some(value) = choice.get("finish_reason").and_then(Value::as_str) {
            finish_reason = Some(value.to_string());
        }
        let Some(delta) = choice.get("delta") else {
            continue;
        };
        if let Some(value) = delta.get("content").and_then(Value::as_str) {
            content.push_str(value);
        }
        if let Some(value) = delta
            .get("reasoning_content")
            .or_else(|| {
                delta
                    .get("reasoning")
                    .and_then(|value| value.get("content"))
            })
            .and_then(Value::as_str)
        {
            reasoning.push_str(value);
        }
        let calls =
            crate::protocol_proxy::chat_call_deltas(delta).context("Chat SSE 工具列表格式错误")?;
        for (position, call) in calls.iter().enumerate() {
            crate::protocol_proxy::ToolCallState::merge_fragment(
                &mut tool_calls,
                call,
                position,
                calls.len(),
            )
            .context("Chat SSE 工具身份或参数片段冲突")?;
        }
    }
    if !saw_done && finish_reason.is_none() {
        bail!("Chat 上游在完成事件前结束了响应流");
    }

    let mut message = json!({ "role": "assistant", "content": content });
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(
            tool_calls
                .values()
                .map(crate::protocol_proxy::ToolCallState::as_chat_call)
                .collect(),
        );
    }
    Ok(ParsedChatResponse {
        id: if id.is_empty() {
            "chatcmpl_web_search".to_string()
        } else {
            id
        },
        model,
        message,
        finish_reason,
        usage,
    })
}

/// 多轮搜索的内部提示：追加在 followup 请求末尾，只发给上游 Chat 模型，
/// 不进入客户端可见的响应流（历史转换只处理带 content 的项，web_search_call 连
/// error 一起被丢弃，所以这里是唯一能把话递到模型手里的通道）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSearchFollowupNotice {
    /// 预算内：工具仍在，告知已用与剩余轮数，避免模型无度连搜或提前认输。
    RoundsLeft {
        completed_rounds: usize,
        max_rounds: usize,
    },
    /// 预算用尽：工具声明已移除，模型必须基于已有结果立即收尾。
    Exhausted {
        completed_rounds: usize,
        max_rounds: usize,
    },
    /// 搜索 provider 失败：当前轮没有拿到结果，要把失败原因告诉模型。
    ProviderFailed { search_round: usize, reason: String },
    /// followup 请求被上游拒绝（连接失败或非 2xx）：搜索已成功，
    /// 但模型侧读不到结果，需要说明这是上游传输问题、不是搜索失败。
    UpstreamFailed { reason: String },
}

impl WebSearchFollowupNotice {
    /// 提示正文。直接给上游模型读，不面向用户，故用英文。
    pub fn reminder_text(&self) -> String {
        match self {
            Self::RoundsLeft {
                completed_rounds,
                max_rounds,
            } => format!(
                "Internal reminder: web_search has completed {completed_rounds} of {max_rounds} \
                 allowed rounds in this request ({} remaining). If the results already answer the \
                 request, answer now and stop searching; only continue when specific information \
                 is still missing.",
                max_rounds - completed_rounds
            ),
            Self::Exhausted {
                completed_rounds,
                max_rounds,
            } => format!(
                "Internal reminder: web_search for this request has reached the configured limit \
                 of {max_rounds} rounds ({completed_rounds} executed), and the web_search tool is \
                 no longer available. Do not announce another web search and do not request one. \
                 Use the search results already present in this conversation to produce your final \
                 answer now. If they are insufficient, state exactly what information is missing \
                 and tell the user that searching can continue after their next message. Other \
                 available tools may still be used if necessary."
            ),
            Self::ProviderFailed {
                search_round,
                reason,
            } => format!(
                "Internal reminder: the web_search provider failed on the current call \
                 in round {search_round} ({reason}), so that call returned no results. \
                 The web_search tool is no longer available for this request; do not announce or \
                 request another search. If this conversation already contains results from earlier \
                 rounds, use them to produce your final answer. If nothing usable was retrieved, \
                 tell the user plainly that the web search service was unavailable, include this \
                 failure reason, and explain what they can retry."
            ),
            Self::UpstreamFailed { reason } => format!(
                "Internal reminder: the web search results for this request were retrieved \
                 successfully, but the model request that had to read them was rejected by the \
                 upstream relay ({reason}). This is an upstream transport failure, not a search \
                 failure. The web_search tool is no longer available for this request. Use the \
                 search results already present in this conversation to produce your final answer \
                 now; do not announce another web search."
            ),
        }
    }
}

pub fn build_web_search_followup_request(
    chat_request: &Value,
    first_response: &ParsedChatResponse,
    outputs: &[WebSearchToolOutput],
) -> anyhow::Result<Value> {
    build_web_search_followup_request_with_web_search_tool(
        chat_request,
        first_response,
        outputs,
        false,
        None,
    )
}

pub fn build_web_search_followup_request_with_web_search_tool(
    chat_request: &Value,
    first_response: &ParsedChatResponse,
    outputs: &[WebSearchToolOutput],
    retain_web_search_tool: bool,
    notice: Option<WebSearchFollowupNotice>,
) -> anyhow::Result<Value> {
    let mut request = chat_request.clone();
    // 默认二段不暴露服务端搜索工具。连续搜索轮次保留全部工具，但禁用并行
    // tool_calls 并在工具描述中要求 web_search 单独调用，避免混合调用破坏配对。
    let should_remove_tools = if retain_web_search_tool {
        false
    } else if let Some(tools) = request.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|tool| {
            let name = tool
                .pointer("/function/name")
                .and_then(Value::as_str)
                .or_else(|| tool.get("name").and_then(Value::as_str))
                .or_else(|| tool.get("type").and_then(Value::as_str));
            !matches!(name, Some("web_search" | "web_search_preview"))
        });
        tools.is_empty()
    } else {
        false
    };
    if should_remove_tools && let Some(request_object) = request.as_object_mut() {
        request_object.remove("tools");
        request_object.remove("tool_choice");
    }
    let messages = request
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .context("Chat 请求缺少 messages，无法追加搜索结果")?;
    let mut first_message = first_response.message.clone();
    if first_message.get("role").and_then(Value::as_str) == Some("assistant")
        && matches!(first_message.get("content"), None | Some(Value::Null))
    {
        first_message["content"] = json!("");
    }
    messages.push(first_message);

    // Chat 协议要求 assistant tool_calls 与后续 role:tool 一一配对。
    // 这里提前拒绝缺漏、重复或无关 call_id，避免把注定被上游 400 的请求发出去。
    let expected_call_ids = first_response
        .message
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|tool_call| {
            tool_call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .is_some_and(|name| name == "web_search")
        })
        .filter_map(|tool_call| tool_call.get("id").and_then(Value::as_str))
        .collect::<Vec<_>>();
    let mut appended_call_ids = Vec::with_capacity(outputs.len());
    for output in outputs {
        if output.call_id.trim().is_empty() {
            bail!("Web 搜索结果缺少 tool_call_id");
        }
        if !expected_call_ids
            .iter()
            .any(|call_id| *call_id == output.call_id)
        {
            bail!(
                "Web 搜索结果 tool_call_id {} 不属于本次 web_search 调用",
                output.call_id
            );
        }
        if appended_call_ids
            .iter()
            .any(|call_id| *call_id == output.call_id)
        {
            bail!("Web 搜索结果重复追加 tool_call_id {}", output.call_id);
        }
        appended_call_ids.push(output.call_id.clone());
        messages.push(json!({
            "role": "tool",
            "tool_call_id": output.call_id,
            "content": output.content
        }));
    }
    if appended_call_ids.len() != expected_call_ids.len() {
        bail!(
            "Web 搜索结果缺少 tool_call_id；期望 {} 条，实际 {} 条",
            expected_call_ids.len(),
            appended_call_ids.len()
        );
    }

    // 内部提示放在 tool 结果之后：配对关系不受影响，也不会夹在连续 tool 结果之间。
    if let Some(notice) = notice {
        messages.push(json!({ "role": "user", "content": notice.reminder_text() }));
    }

    // 二段请求必须流式拿响应头，避免大上下文下非流式上游超过 30 秒头部超时。
    request["stream"] = json!(true);
    let mut stream_options = request
        .get("stream_options")
        .cloned()
        .unwrap_or_else(|| json!({}));
    stream_options["include_usage"] = json!(true);
    request["stream_options"] = stream_options;
    let forced_web_search_choice = request.get("tool_choice").is_some_and(|choice| {
        let name = choice
            .as_str()
            .or_else(|| choice.pointer("/function/name").and_then(Value::as_str))
            .or_else(|| choice.get("name").and_then(Value::as_str))
            .or_else(|| choice.get("type").and_then(Value::as_str));
        matches!(name, Some("web_search" | "web_search_preview"))
    });
    if forced_web_search_choice {
        request["tool_choice"] = json!("auto");
    }
    if retain_web_search_tool {
        request["parallel_tool_calls"] = json!(false);
    }
    Ok(request)
}

pub fn format_search_results(query: &str, results: &[WebSearchResult]) -> String {
    if results.is_empty() {
        return format!("No web search results for query: {query}");
    }
    let mut output = format!("Web search results for query: {query}\n");
    for (index, result) in results.iter().enumerate() {
        output.push_str(&format!(
            "\n{}. {}\nURL: {}\nContent: {}\n",
            index + 1,
            result.title,
            result.url,
            result.content
        ));
    }
    output
}

/// 历史回填用的紧凑摘要：只保留查询、标题和 URL，不带正文片段。
/// 这条文本会以 assistant 消息形态进入会话历史，必须控制视觉与 token 体积。
pub fn summarize_search_results(query: &str, results: &[WebSearchResult]) -> String {
    if results.is_empty() {
        return format!("No web search results for query: {query}");
    }
    let mut output = format!("Web search results for query: {query}");
    for (index, result) in results.iter().enumerate() {
        output.push_str(&format!(
            "\n{}. {} - {}",
            index + 1,
            result.title,
            result.url
        ));
    }
    output
}

fn query_from_arguments(arguments: &str) -> anyhow::Result<Vec<String>> {
    let parsed: Value = serde_json::from_str(arguments).context("web_search 参数不是有效 JSON")?;
    let mut queries = Vec::new();
    let mut push_query = |value: Option<&str>| {
        let query = value?.trim();
        if query.is_empty() || queries.iter().any(|existing| existing == query) {
            return None;
        }
        queries.push(query.to_string());
        Some(())
    };
    for key in ["query", "input", "q", "url"] {
        let _ = push_query(parsed.get(key).and_then(Value::as_str));
    }
    if let Some(queries) = parsed.get("queries").and_then(Value::as_array) {
        for value in queries.iter().filter_map(Value::as_str) {
            let _ = push_query(Some(value));
        }
    }
    if queries.is_empty() {
        bail!("web_search 参数缺少 query/input/queries/url")
    }
    if queries.len() > MAX_WEB_SEARCH_QUERIES_PER_CALL {
        bail!("web_search 参数最多支持 {MAX_WEB_SEARCH_QUERIES_PER_CALL} 条查询");
    }
    Ok(queries)
}

fn configured_api_key(direct: &str, env_name: &str, provider: &str) -> anyhow::Result<String> {
    let direct = direct.trim();
    if !direct.is_empty() {
        return Ok(direct.to_string());
    }
    let env_name = env_name.trim();
    if !env_name.is_empty() {
        let value = std::env::var(env_name)
            .with_context(|| format!("读取 {provider} API Key 环境变量 {env_name} 失败"))?;
        let value = value.trim();
        if !value.is_empty() {
            return Ok(value.to_string());
        }
    }
    bail!("{provider} API Key 未配置")
}

fn provider_label(provider: WebSearchProvider) -> &'static str {
    match provider {
        WebSearchProvider::Exa => "Exa",
        WebSearchProvider::Tavily => "Tavily",
    }
}

fn fixed_web_search_error_category(error: &anyhow::Error) -> &'static str {
    let message = format!("{error:#}");
    let status_category = [
        ("HTTP 3xx", "重定向"),
        ("HTTP 4xx", "客户端错误"),
        ("HTTP 5xx", "服务端错误"),
    ]
    .into_iter()
    .find_map(|(marker, category)| message.contains(marker).then_some(category));
    if let Some(category) = status_category {
        category
    } else if message.contains("响应解析失败") || message.contains("响应不是有效") {
        "响应无效"
    } else if message.contains("1 MiB") {
        "响应过大"
    } else if message.contains("查询词") || message.contains("参数") {
        "请求无效"
    } else if message.contains("API Key") || message.contains("环境变量") {
        "认证配置错误"
    } else {
        "请求失败"
    }
}

#[derive(Debug, Deserialize)]
struct ExaSearchResponse {
    #[serde(default)]
    results: Vec<ExaSearchResult>,
}

#[derive(Debug, Deserialize)]
struct ExaSearchResult {
    title: Option<String>,
    url: Option<String>,
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TavilySearchResponse {
    #[serde(default)]
    results: Vec<TavilySearchResult>,
}

#[derive(Debug, Deserialize)]
struct TavilySearchResult {
    title: Option<String>,
    url: Option<String>,
    content: Option<String>,
}

fn parse_exa_results(body: &[u8]) -> anyhow::Result<Vec<WebSearchResult>> {
    let parsed: ExaSearchResponse = serde_json::from_slice(body).context("Exa 响应解析失败")?;
    Ok(parsed
        .results
        .into_iter()
        .filter_map(|result| normalized_result(result.title, result.url, result.text))
        .collect())
}

fn parse_tavily_results(body: &[u8]) -> anyhow::Result<Vec<WebSearchResult>> {
    let parsed: TavilySearchResponse =
        serde_json::from_slice(body).context("Tavily 响应解析失败")?;
    Ok(parsed
        .results
        .into_iter()
        .filter_map(|result| normalized_result(result.title, result.url, result.content))
        .collect())
}

fn normalized_result(
    title: Option<String>,
    url: Option<String>,
    content: Option<String>,
) -> Option<WebSearchResult> {
    let url = url?.trim().to_string();
    if url.is_empty() {
        return None;
    }
    Some(WebSearchResult {
        title: title.unwrap_or_default().trim().to_string(),
        url,
        content: content.unwrap_or_default().trim().to_string(),
    })
}

async fn read_limited_body(response: &mut reqwest::Response) -> anyhow::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.context("读取 Web 搜索响应失败")? {
        if body.len().saturating_add(chunk.len()) > MAX_WEB_SEARCH_RESPONSE_BODY_BYTES {
            bail!("Web 搜索响应超过 1 MiB 上限");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn web_search_status_category(status_code: u16) -> &'static str {
    match status_code {
        300..=399 => "HTTP 3xx 重定向未跟随",
        400..=499 => "HTTP 4xx 客户端错误",
        500..=599 => "HTTP 5xx 服务端错误",
        _ => "HTTP 错误",
    }
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn settings(provider: WebSearchProvider, api_key: &str) -> WebSearchSettings {
        WebSearchSettings {
            enabled: true,
            provider,
            exa_api_key: if provider == WebSearchProvider::Exa {
                api_key.to_string()
            } else {
                String::new()
            },
            exa_api_key_env: String::new(),
            tavily_api_key: if provider == WebSearchProvider::Tavily {
                api_key.to_string()
            } else {
                String::new()
            },
            tavily_api_key_env: String::new(),
            result_limit: 2,
            max_rounds: 3,
            timeout_seconds: 5,
        }
    }

    #[tokio::test]
    async fn exa_search_sends_key_query_and_parses_text_results() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(header("x-api-key", "exa-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    { "title": "Exa result", "url": "https://example.com/exa", "text": "Exa content" },
                    { "title": "Second", "url": "https://example.com/two", "text": "Two" },
                    { "title": "Dropped", "text": "No URL" }
                ]
            })))
            .mount(&server)
            .await;

        let results = execute_web_search_at(
            &settings(WebSearchProvider::Exa, "exa-key"),
            "latest rust news",
            &format!("{}/search", server.uri()),
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Exa result");
        assert_eq!(results[0].url, "https://example.com/exa");
        assert_eq!(results[0].content, "Exa content");
        let request = server.received_requests().await.unwrap().pop().unwrap();
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["query"], "latest rust news");
        assert_eq!(body["numResults"], 2);
    }

    #[tokio::test]
    async fn tavily_search_uses_bearer_auth_and_parses_content_results() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(header("authorization", "Bearer tavily-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    { "title": "Tavily result", "url": "https://example.com/tavily", "content": "Tavily content" }
                ]
            })))
            .mount(&server)
            .await;

        let results = execute_web_search_at(
            &settings(WebSearchProvider::Tavily, "tavily-key"),
            "codex release",
            &format!("{}/search", server.uri()),
        )
        .await
        .unwrap();

        assert_eq!(
            results,
            vec![WebSearchResult {
                title: "Tavily result".to_string(),
                url: "https://example.com/tavily".to_string(),
                content: "Tavily content".to_string(),
            }]
        );
        let request = server.received_requests().await.unwrap().pop().unwrap();
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["query"], "codex release");
        assert_eq!(body["max_results"], 2);
    }

    #[tokio::test]
    async fn web_search_calls_allow_partial_failures() {
        const SENTINEL: &str = "SENTINEL_PROVIDER_SECRET_DO_NOT_LEAK";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(body_json(json!({
                "query": "failing query",
                "numResults": 2,
                "contents": { "text": true }
            })))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "error": { "message": SENTINEL }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(body_json(json!({
                "query": "successful query",
                "numResults": 2,
                "contents": { "text": true }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "title": "Successful result",
                    "url": "https://example.com/success",
                    "text": "Successful content"
                }]
            })))
            .mount(&server)
            .await;

        let calls = vec![
            WebSearchToolCall {
                call_id: "call_failed".to_string(),
                queries: vec!["failing query".to_string()],
            },
            WebSearchToolCall {
                call_id: "call_success".to_string(),
                queries: vec!["successful query".to_string()],
            },
        ];
        let outputs = execute_web_search_calls_at(
            &settings(WebSearchProvider::Exa, "exa-key"),
            &calls,
            Some(&format!("{}/search", server.uri())),
        )
        .await
        .unwrap();

        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].call_id, "call_failed");
        assert!(
            outputs[0]
                .content
                .contains("Web search failed for query: failing query")
        );
        assert!(outputs[0].content.contains("Exa 搜索返回 HTTP 5xx 服务端错误"));
        assert!(!outputs[0].content.contains(SENTINEL));
        assert!(!outputs[0].summary.contains(SENTINEL));
        assert_eq!(outputs[1].call_id, "call_success");
        assert!(outputs[1].content.contains("Successful result"));
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn web_search_all_failures_hide_provider_response_body() {
        const SENTINEL: &str = "SENTINEL_PROVIDER_SECRET_DO_NOT_LEAK";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(500).set_body_string(SENTINEL))
            .mount(&server)
            .await;
        let calls = vec![WebSearchToolCall {
            call_id: "call_failed".to_string(),
            queries: vec!["Codex".to_string()],
        }];

        let error = execute_web_search_calls_at(
            &settings(WebSearchProvider::Exa, "exa-key"),
            &calls,
            Some(&format!("{}/search", server.uri())),
        )
        .await
        .unwrap_err();
        let rendered = format!("{error:#}");

        assert!(rendered.contains("Exa 搜索失败"));
        assert!(rendered.contains("服务端错误"));
        assert!(!rendered.contains(SENTINEL));
    }

    #[tokio::test]
    async fn web_search_does_not_follow_provider_redirects() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(
                ResponseTemplate::new(307).insert_header("location", "/redirected"),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/redirected"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "title": "Should not be reached",
                    "url": "https://example.com/redirected",
                    "text": "Redirected"
                }]
            })))
            .mount(&server)
            .await;

        let error = execute_web_search_at(
            &settings(WebSearchProvider::Exa, "exa-key"),
            "Codex",
            &format!("{}/search", server.uri()),
        )
        .await
        .unwrap_err();
        let rendered = format!("{error:#}");

        assert!(rendered.contains("Exa 搜索返回 HTTP 3xx 重定向未跟随"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn web_search_calls_execute_every_query_and_merge_results() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(body_json(json!({
                "query": "Codex",
                "numResults": 2,
                "contents": { "text": true }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "title": "Codex result",
                    "url": "https://example.com/codex",
                    "text": "Codex content"
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(body_json(json!({
                "query": "Rust",
                "numResults": 2,
                "contents": { "text": true }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "title": "Rust result",
                    "url": "https://example.com/rust",
                    "text": "Rust content"
                }]
            })))
            .mount(&server)
            .await;

        let calls = vec![WebSearchToolCall {
            call_id: "call_multi".to_string(),
            queries: vec!["Codex".to_string(), "Rust".to_string()],
        }];
        let outputs = execute_web_search_calls_at(
            &settings(WebSearchProvider::Exa, "exa-key"),
            &calls,
            Some(&format!("{}/search", server.uri())),
        )
        .await
        .unwrap();

        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].call_id, "call_multi");
        assert_eq!(outputs[0].queries, vec!["Codex", "Rust"]);
        assert!(outputs[0].content.contains("Codex content"));
        assert!(outputs[0].content.contains("Rust content"));
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[test]
    fn web_search_calls_let_client_tools_pass_through() {
        let parsed = ParsedChatResponse {
            id: "chatcmpl-client-tool".to_string(),
            model: "fixture-model".to_string(),
            message: json!({
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_client",
                    "type": "function",
                    "function": {
                        "name": "apply_patch",
                        "arguments": "{\"input\":\"patch\"}"
                    }
                }]
            }),
            finish_reason: Some("tool_calls".to_string()),
            usage: None,
        };

        assert!(parsed.web_search_calls().unwrap().is_empty());
    }

    #[test]
    fn web_search_calls_reject_mixed_client_and_server_tools() {
        let parsed = ParsedChatResponse {
            id: "chatcmpl-mixed-tools".to_string(),
            model: "fixture-model".to_string(),
            message: json!({
                "role": "assistant",
                "tool_calls": [
                    {
                        "id": "call_search",
                        "type": "function",
                        "function": {
                            "name": "web_search",
                            "arguments": "{\"query\":\"Codex\"}"
                        }
                    },
                    {
                        "id": "call_client",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"patch\"}"
                        }
                    }
                ]
            }),
            finish_reason: Some("tool_calls".to_string()),
            usage: None,
        };

        let error = parsed.web_search_calls().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("暂不支持与其它工具在同轮混合调用")
        );
    }

    #[test]
    fn web_search_streaming_can_extract_mixed_client_and_server_tools() {
        let parsed = ParsedChatResponse {
            id: "chatcmpl-mixed-tools".to_string(),
            model: "fixture-model".to_string(),
            message: json!({
                "role": "assistant",
                "tool_calls": [
                    {
                        "id": "call_search",
                        "type": "function",
                        "function": {
                            "name": "web_search",
                            "arguments": "{\"query\":\"Codex\"}"
                        }
                    },
                    {
                        "id": "call_client",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"patch\"}"
                        }
                    }
                ]
            }),
            finish_reason: Some("tool_calls".to_string()),
            usage: None,
        };

        let (calls, has_client_tool) = parsed.web_search_calls_with_client_tools().unwrap();
        assert!(has_client_tool);
        assert_eq!(
            calls,
            vec![WebSearchToolCall {
                call_id: "call_search".to_string(),
                queries: vec!["Codex".to_string()],
            }]
        );
    }

    #[test]
    fn web_search_calls_accept_url_fallback() {
        let parsed = ParsedChatResponse {
            id: "chatcmpl-url".to_string(),
            model: "fixture-model".to_string(),
            message: json!({
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_url",
                    "type": "function",
                    "function": {
                        "name": "web_search",
                        "arguments": "{\"url\":\"https://example.com/article\"}"
                    }
                }]
            }),
            finish_reason: Some("tool_calls".to_string()),
            usage: None,
        };

        assert_eq!(
            parsed.web_search_calls().unwrap(),
            vec![WebSearchToolCall {
                call_id: "call_url".to_string(),
                queries: vec!["https://example.com/article".to_string()],
            }]
        );
    }

    #[test]
    fn web_search_queries_are_deduplicated_and_capped() {
        let queries =
            query_from_arguments(r#"{"query":"Codex","queries":["Codex"," Rust ","", "Rust"]}"#)
                .unwrap();
        assert_eq!(queries, vec!["Codex".to_string(), "Rust".to_string()]);

        let too_many = query_from_arguments(
            r#"{"queries":["q0","q1","q2","q3","q4","q5","q6","q7","q8","q9","q10"]}"#,
        )
        .unwrap_err();
        assert!(too_many.to_string().contains("最多支持 10 条查询"));
    }

    #[test]
    fn chat_stream_parser_and_followup_request_preserve_tool_contract() {
        let stream = concat!(
            "data: {\"id\":\"chatcmpl-search\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_search\",\"function\":{\"name\":\"web_search\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let parsed = parse_chat_response(stream.as_bytes(), "text/event-stream").unwrap();
        let calls = parsed.web_search_calls().unwrap();
        assert_eq!(
            calls,
            vec![WebSearchToolCall {
                call_id: "call_search".to_string(),
                queries: vec!["Codex".to_string()],
            }]
        );

        let outputs = vec![WebSearchToolOutput {
            call_id: "call_search".to_string(),
            queries: vec!["Codex".to_string()],
            content: "Web search result".to_string(),
            summary: "Web search results for query: Codex".to_string(),
        }];
        let followup = build_web_search_followup_request(
            &json!({
                "model": "fixture-model",
                "messages": [{ "role": "user", "content": "hi" }],
                "stream": false,
                "tools": [
                    { "type": "function", "function": { "name": "web_search", "parameters": { "type": "object" } } },
                    { "type": "function", "function": { "name": "other_tool", "parameters": { "type": "object" } } }
                ],
                "tool_choice": { "type": "web_search" },
            }),
            &parsed,
            &outputs,
        )
        .unwrap();

        assert_eq!(followup["stream"], true);
        assert_eq!(followup["stream_options"]["include_usage"], true);
        assert_eq!(followup["tool_choice"], "auto");
        let tools = followup["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "other_tool");
        let messages = followup["messages"].as_array().unwrap();
        assert_eq!(messages[1]["content"], "");
        assert_eq!(
            messages[1]["tool_calls"][0]["function"]["name"],
            "web_search"
        );
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call_search");
        assert_eq!(messages[2]["content"], "Web search result");
    }

    #[test]
    fn search_stream_preserves_parallel_tool_fragments_and_call_metadata() {
        let first = json!({"choices":[{"delta":{"tool_calls":[
            {"id":"one","function":{},"extra_content":{"tag":"a"}},
            {"id":"two","function":{"name":"list","arguments":{"path":"b"}}}
        ]}}]});
        let second = json!({"choices":[{"delta":{"tool_calls":[
            {"id":"one","function":{"name":"read","arguments":{"path":"a"}}}
        ]},"finish_reason":"tool_calls"}]});
        let parsed = parse_chat_sse_response(&format!(
            "data: {first}\n\ndata: {second}\n\ndata: [DONE]\n\n"
        ))
        .unwrap();
        let calls = &parsed.message["tool_calls"];
        assert_eq!(calls.as_array().unwrap().len(), 2);
        assert_eq!(calls[0]["extra_content"]["tag"], "a");
        assert_eq!(calls[0]["function"]["arguments"], r#"{"path":"a"}"#);
        assert_eq!(calls[1]["function"]["arguments"], r#"{"path":"b"}"#);
    }

    #[test]
    fn followup_rejects_unpaired_search_outputs() {
        let stream = concat!(
            "data: {\"id\":\"chatcmpl-search\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_search\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let parsed = parse_chat_response(stream.as_bytes(), "text/event-stream").unwrap();
        let request = json!({ "messages": [{ "role": "user", "content": "hi" }] });
        let output = |call_id: &str| WebSearchToolOutput {
            call_id: call_id.to_string(),
            queries: vec!["Codex".to_string()],
            content: "Web search result".to_string(),
            summary: "Web search results for query: Codex".to_string(),
        };

        let unknown = build_web_search_followup_request(&request, &parsed, &[output("call_other")])
            .unwrap_err();
        assert!(unknown.to_string().contains("不属于本次 web_search 调用"));

        let duplicate = build_web_search_followup_request(
            &request,
            &parsed,
            &[output("call_search"), output("call_search")],
        )
        .unwrap_err();
        assert!(duplicate.to_string().contains("重复追加"));

        let missing = build_web_search_followup_request(&request, &parsed, &[]).unwrap_err();
        assert!(missing.to_string().contains("缺少 tool_call_id"));
    }

    #[test]
    fn followup_appends_internal_round_reminder() {
        let parsed = ParsedChatResponse {
            id: "chatcmpl-search".to_string(),
            model: "fixture-model".to_string(),
            message: json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_search",
                    "type": "function",
                    "function": {
                        "name": "web_search",
                        "arguments": "{\"query\":\"Codex\"}"
                    }
                }]
            }),
            finish_reason: Some("tool_calls".to_string()),
            usage: None,
        };
        let outputs = vec![WebSearchToolOutput {
            call_id: "call_search".to_string(),
            queries: vec!["Codex".to_string()],
            content: "Web search result".to_string(),
            summary: "Web search results for query: Codex".to_string(),
        }];
        let chat_request = json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": false,
            "tools": [{
                "type": "function",
                "function": { "name": "web_search", "parameters": { "type": "object" } }
            }],
            "tool_choice": { "type": "web_search" }
        });

        let in_budget = build_web_search_followup_request_with_web_search_tool(
            &chat_request,
            &parsed,
            &outputs,
            true,
            Some(WebSearchFollowupNotice::RoundsLeft {
                completed_rounds: 1,
                max_rounds: 5,
            }),
        )
        .unwrap();
        let in_budget_messages = in_budget["messages"].as_array().unwrap();
        assert_eq!(in_budget_messages.len(), 4);
        // 提示必须是最后一条 user 消息，不破坏 assistant tool_calls 与 tool 的配对。
        assert_eq!(in_budget_messages[2]["role"], "tool");
        assert_eq!(in_budget_messages[3]["role"], "user");
        let in_budget_text = in_budget_messages[3]["content"].as_str().unwrap();
        assert!(in_budget_text.contains("web_search has completed 1 of 5"));
        assert!(in_budget_text.contains("4 remaining"));
        assert!(in_budget_text.contains("answer now"));
        // 预算内工具仍在。
        assert!(
            in_budget["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool.pointer("/function/name") == Some(&json!("web_search")))
        );

        let exhausted = build_web_search_followup_request_with_web_search_tool(
            &chat_request,
            &parsed,
            &outputs,
            false,
            Some(WebSearchFollowupNotice::Exhausted {
                completed_rounds: 5,
                max_rounds: 5,
            }),
        )
        .unwrap();
        let exhausted_messages = exhausted["messages"].as_array().unwrap();
        let exhausted_text = exhausted_messages.last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(exhausted_text.contains("reached the configured limit of 5 rounds"));
        assert!(exhausted_text.contains("produce your final answer now"));
        assert!(exhausted_text.contains("Do not announce another web search"));
        // 预算用尽时工具声明被移除。
        assert!(exhausted.get("tools").is_none());
    }

    #[test]
    fn followup_without_notice_keeps_tool_output_tail() {
        let parsed = ParsedChatResponse {
            id: "chatcmpl-search".to_string(),
            model: "fixture-model".to_string(),
            message: json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_search",
                    "type": "function",
                    "function": {
                        "name": "web_search",
                        "arguments": "{\"query\":\"Codex\"}"
                    }
                }]
            }),
            finish_reason: Some("tool_calls".to_string()),
            usage: None,
        };
        let outputs = vec![WebSearchToolOutput {
            call_id: "call_search".to_string(),
            queries: vec!["Codex".to_string()],
            content: "Web search result".to_string(),
            summary: "Web search results for query: Codex".to_string(),
        }];
        let followup = build_web_search_followup_request_with_web_search_tool(
            &json!({ "messages": [{ "role": "user", "content": "hi" }] }),
            &parsed,
            &outputs,
            true,
            None,
        )
        .unwrap();
        let messages = followup["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages.last().unwrap()["role"], "tool");
    }

    #[test]
    fn followup_can_retain_web_search_for_another_round() {
        let parsed = ParsedChatResponse {
            id: "chatcmpl-search".to_string(),
            model: "fixture-model".to_string(),
            message: json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call_search",
                    "type": "function",
                    "function": {
                        "name": "web_search",
                        "arguments": "{\"query\":\"Codex\"}"
                    }
                }]
            }),
            finish_reason: Some("tool_calls".to_string()),
            usage: None,
        };
        let outputs = vec![WebSearchToolOutput {
            call_id: "call_search".to_string(),
            queries: vec!["Codex".to_string()],
            content: "Web search result".to_string(),
            summary: "Web search results for query: Codex".to_string(),
        }];

        let followup = build_web_search_followup_request_with_web_search_tool(
            &json!({
                "model": "fixture-model",
                "messages": [{ "role": "user", "content": "hi" }],
                "stream": false,
                "tools": [
                    { "type": "function", "function": { "name": "web_search", "parameters": { "type": "object" } } },
                    { "type": "function", "function": { "name": "other_tool", "parameters": { "type": "object" } } }
                ],
                "tool_choice": { "type": "web_search" },
            }),
            &parsed,
            &outputs,
            true,
            None,
        )
        .unwrap();

        assert_eq!(followup["tool_choice"], "auto");
        assert_eq!(followup["parallel_tool_calls"], false);
        let tools = followup["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["function"]["name"], "web_search");
        assert_eq!(tools[1]["function"]["name"], "other_tool");
    }

    #[test]
    fn followup_preserves_non_web_search_tool_choice() {
        let parsed = ParsedChatResponse {
            id: "chatcmpl-search".to_string(),
            model: "fixture-model".to_string(),
            message: json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call_search",
                    "type": "function",
                    "function": {
                        "name": "web_search",
                        "arguments": "{\"query\":\"Codex\"}"
                    }
                }]
            }),
            finish_reason: Some("tool_calls".to_string()),
            usage: None,
        };
        let outputs = vec![WebSearchToolOutput {
            call_id: "call_search".to_string(),
            queries: vec!["Codex".to_string()],
            content: "Web search result".to_string(),
            summary: "Web search results for query: Codex".to_string(),
        }];

        for tool_choice in [
            json!("none"),
            json!({ "type": "function", "function": { "name": "other_tool" } }),
        ] {
            let followup = build_web_search_followup_request(
                &json!({
                    "model": "fixture-model",
                    "messages": [{ "role": "user", "content": "hi" }],
                    "stream": false,
                    "tools": [
                        { "type": "function", "function": { "name": "web_search", "parameters": { "type": "object" } } },
                        { "type": "function", "function": { "name": "other_tool", "parameters": { "type": "object" } } }
                    ],
                    "tool_choice": tool_choice,
                }),
                &parsed,
                &outputs,
            )
            .unwrap();
            assert_eq!(followup["tool_choice"], tool_choice);
        }
    }

    #[test]
    fn chat_stream_parser_rejects_error_and_truncated_streams() {
        let error = parse_chat_response(
            b"event: error\ndata: {\"message\":\"upstream failed\"}\n\n",
            "text/event-stream",
        )
        .unwrap_err();
        assert!(error.to_string().contains("upstream failed"));

        let truncated = parse_chat_response(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
            "text/event-stream",
        )
        .unwrap_err();
        assert!(truncated.to_string().contains("完成事件"));
    }

    #[tokio::test]
    async fn web_search_calls_supports_more_than_concurrency_limit() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "title": "rust lang",
                    "url": "https://www.rust-lang.org",
                    "text": "Empowering everyone to build reliable and efficient software."
                }]
            })))
            .mount(&server)
            .await;

        let settings = WebSearchSettings {
            enabled: true,
            provider: WebSearchProvider::Exa,
            exa_api_key: "test-key".to_string(),
            exa_api_key_env: String::new(),
            tavily_api_key: String::new(),
            tavily_api_key_env: String::new(),
            result_limit: 1,
            max_rounds: 3,
            timeout_seconds: 5,
        };
        let calls = (0..5)
            .map(|i| WebSearchToolCall {
                call_id: format!("call_{i}"),
                queries: vec![format!("rust topic {i}")],
            })
            .collect::<Vec<_>>();

        let outputs = execute_web_search_calls_at(
            &settings,
            &calls,
            Some(&format!("{}/search", server.uri())),
        )
        .await
        .unwrap();

        assert_eq!(outputs.len(), 5);
        for (i, output) in outputs.iter().enumerate() {
            assert_eq!(output.call_id, format!("call_{i}"));
            assert!(output.content.contains("https://www.rust-lang.org"));
        }
    }
}
