//! Codex HTTP Responses 的 Files 支持（#3700）。在 gateway.json 的目标 providers[] 项上
//! 设置 `responsesFiles: true`，上传带 X-Codex-Plus-Files-Provider 或使用用户单独确认的默认目标。
//! 客户端只拿到本地 id。每个 id 一条独立记录，重启后仍能删除，同名上游 id 也不会串号。

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;

use super::key_pool::{self, KeyRef, KeySlot};
use super::{pipeline, route};
use super::store::{GatewayProvider, GatewaySettings, GatewayStore};
use crate::protocol_proxy::{self, UpstreamProxyResponse, UpstreamWireApi};
use crate::request_log::RequestTrace;
use crate::settings::{RelayMode, RelayProtocol};
use crate::tools::ToolId;

const PROVIDER: &str = "X-Codex-Plus-Files-Provider";
const PREFIX: &str = "file-cpx-";
type Error = (u16, &'static str);
type Result<T> = std::result::Result<T, Error>;
type Opened = (UpstreamProxyResponse, Option<KeySlot>);
const DISABLED: Error = (404, "未开启 Files，请在目标 Responses 供应商上设置 responsesFiles=true");
const UNKNOWN: Error = (400, "文件 ID 未绑定或已删除，请使用此网关上传返回的 ID");
const CHANGED: Error = (409, "文件绑定的供应商、地址或 Key 已变更，未改发给其他账号");
const UNAVAILABLE: Error = (429, "文件绑定的唯一 Key 不可用、正在冷却或已达到本地限速");
const NETWORK: Error = (502, "文件请求连接上游失败或超时，未自动重试");
const INVALID_REPLY: Error = (502, "Files 上游未返回有效的文件信息，请确认供应商支持 Files API");
const STORAGE: Error = (500, "无法保存文件绑定，请检查本地服务数据目录及可用空间");

struct Target<'a> {
    provider: &'a GatewayProvider,
    key: KeyRef,
    base: String,
}

fn enabled(provider: &GatewayProvider) -> bool {
    provider.extra.get("responsesFiles") == Some(&Value::Bool(true))
}

fn target<'a>(gateway: &'a GatewaySettings, id: &str) -> Result<Target<'a>> {
    let binding = gateway.active_binding(&ToolId::Codex).ok_or(CHANGED)?;
    let mut matches = gateway.providers.iter().filter(|p| p.relay.id == id);
    let provider = matches.next().ok_or((400, "找不到指定的 Files 供应商"))?;
    if matches.next().is_some() || !provider.enabled || binding.pool_exclude.contains(&provider.relay.id) {
        return Err((400, "Files 供应商 ID 不唯一、已关闭或不在 Codex 共享供应商中"));
    }
    if !enabled(provider) {
        return Err((400, "指定供应商未开启 responsesFiles"));
    }
    let relay = &provider.relay;
    if relay.protocol != RelayProtocol::Responses
        || !matches!(relay.relay_mode, RelayMode::PureApi | RelayMode::MixedApi)
        || relay.no_auth || relay.api_key.trim().is_empty()
        || relay.api_keys.len() > 1
        || relay.selected_api_key().is_some_and(|k| k.api_key.trim() != relay.api_key.trim())
        || !relay.accounts.is_empty() || !relay.account_id.is_empty()
        || !relay.official_account_ref.is_empty() || relay.official_mix_api_key
        || super::accounts::relay_account_kind(relay).is_some()
        || !relay.custom_headers.is_empty()
    {
        return Err((400, "Files 仅支持单一 API Key 的 Responses 供应商，不支持登录账号或自定义请求头"));
    }
    let base = if relay.upstream_base_url.trim().is_empty() { &relay.base_url } else { &relay.upstream_base_url };
    let invalid = (400, "Files 需要明确的 HTTPS 上游地址，测试时可用本机回环 HTTP 地址");
    let url = reqwest::Url::parse(base.trim().trim_end_matches('#')).map_err(|_| invalid)?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
    if !(url.scheme() == "https" || url.scheme() == "http" && loopback)
        || !url.username().is_empty() || url.password().is_some()
        || url.query().is_some() || url.fragment().is_some()
        || url.path().starts_with("/gw/") || protocol_proxy::is_managed_protocol_proxy_base_url(base)
        || super::opencode::plan_of(base).is_some()
    {
        return Err(invalid);
    }
    let endpoint = protocol_proxy::responses_url(base);
    let base = endpoint.strip_suffix("/responses").ok_or(invalid)?.to_owned();
    let key = key_pool::order_credentials(
        relay, "", &provider.credentials, gateway.key_policy.mode, None, Instant::now(), false,
    ).available.into_iter().next().ok_or(UNAVAILABLE)?.key;
    Ok(Target { provider, key, base })
}

impl Target<'_> {
    fn acquire(&self) -> Result<KeySlot> {
        key_pool::try_acquire(&self.key, self.provider.key_limits(), Instant::now()).ok_or(UNAVAILABLE)
    }

    fn request(&self, method: reqwest::Method, path: &str) -> Result<reqwest::RequestBuilder> {
        let mut relay = self.provider.relay.clone();
        relay.gateway_proxy = self.provider.relay.gateway_proxy.clone();
        // 不转发客户端身份、鉴权或自定义头。307/308 也不得把文件转交给别的地址。
        let client = crate::http_client::relay_client_with_redirect(
            &relay.user_agent, &relay, reqwest::redirect::Policy::none(),
        ).map_err(|_| NETWORK)?;
        Ok(client.request(method, format!("{}{path}", self.base)).bearer_auth(relay.api_key.trim()))
    }

    // 本地记录不存原始 Key、文件内容、文件名或客户端 token。签名同时覆盖上下游 id，防止篡改删除目标。
    fn signature(&self, local: &str, upstream: &str) -> String {
        let relay = &self.provider.relay;
        let mut mac = Hmac::<Sha256>::new_from_slice(relay.api_key.trim().as_bytes()).expect("HMAC key");
        for field in ["codex/files/v1", &relay.id, &self.base, local, upstream] {
            mac.update(&(field.len() as u64).to_be_bytes());
            mac.update(field.as_bytes());
        }
        format!("{:x}", mac.finalize().into_bytes())
    }
}

#[derive(Serialize, Deserialize)]
struct Binding {
    provider: String,
    upstream: String,
    signature: String,
}

fn local_id(id: &str) -> bool {
    id.strip_prefix(PREFIX).is_some_and(|suffix| {
        suffix.len() == 32 && suffix.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn binding_path(id: &str) -> Result<PathBuf> {
    if !local_id(id) {
        return Err(UNKNOWN);
    }
    Ok(GatewayStore::default_path().with_file_name("responses-files").join(id))
}

fn valid_upstream(id: &str) -> bool {
    (1..=256).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn lookup<'a>(gateway: &'a GatewaySettings, id: &str) -> Result<(Target<'a>, String)> {
    let data = fs::read(binding_path(id)?).map_err(|_| UNKNOWN)?;
    let record: Binding = serde_json::from_slice(&data).map_err(|_| UNKNOWN)?;
    let owner = target(gateway, &record.provider)?;
    if !valid_upstream(&record.upstream) || owner.signature(id, &record.upstream) != record.signature {
        return Err(CHANGED);
    }
    Ok((owner, record.upstream))
}

fn header<'a>(headers: &'a str, name: &str) -> Result<Option<&'a str>> {
    let mut values = headers.lines().filter_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    });
    let first = values.next();
    if values.next().is_some() {
        return Err((400, "Files 请求头重复，无法确定上传目标或格式"));
    }
    Ok(first)
}

fn multipart<'a>(headers: &'a str, body: &[u8]) -> Result<&'a str> {
    let invalid = (400, "Files 上传需要未压缩的 multipart/form-data 和有效 boundary");
    let content_type = header(headers, "Content-Type")?.ok_or(invalid)?;
    let mut parts = content_type.split(';');
    if !parts.next().unwrap_or_default().trim().eq_ignore_ascii_case("multipart/form-data")
        || header(headers, "Content-Encoding")?.is_some_and(|s| !s.eq_ignore_ascii_case("identity"))
    {
        return Err(invalid);
    }
    let mut boundaries = parts.filter_map(|part| {
        let (name, value) = part.split_once('=')?;
        name.trim().eq_ignore_ascii_case("boundary").then(|| value.trim())
    });
    let raw = boundaries.next().ok_or(invalid)?;
    let boundary = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(raw);
    if boundaries.next().is_some() || !(1..=70).contains(&boundary.len())
        || !boundary.bytes().all(|b| b.is_ascii_graphic() && b != b'"')
        || !body.starts_with(format!("--{boundary}\r\n").as_bytes())
        || !body.strip_suffix(b"\r\n").unwrap_or(body).ends_with(format!("\r\n--{boundary}--").as_bytes())
    {
        return Err(invalid);
    }
    Ok(content_type)
}

async fn send_files(request: reqwest::RequestBuilder) -> Result<(u16, Value)> {
    let mut response = request.timeout(Duration::from_secs(300)).send().await.map_err(|_| NETWORK)?;
    let status = response.status();
    if !status.is_success() {
        let code = if status.is_redirection() { 502 } else { status.as_u16() };
        return Err((code, "上游拒绝 Files 请求，请检查 Files API 支持和权限，未重试或切换供应商"));
    }
    if status.as_u16() == 204 {
        return Ok((204, Value::Null));
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| NETWORK)? {
        if data.len() + chunk.len() > 1024 * 1024 {
            return Err(INVALID_REPLY);
        }
        data.extend_from_slice(&chunk);
    }
    Ok((status.as_u16(), serde_json::from_slice(&data).map_err(|_| INVALID_REPLY)?))
}

/// 允许原生客户端省略路由头。确认只适用于这一供应商当前的地址和 Key，换目标须重新确认。
pub fn set_default_upload_provider(gateway: &mut GatewaySettings, id: &str, selected: bool) -> anyhow::Result<()> {
    if !gateway.providers.iter().any(|p| p.relay.id == id) {
        anyhow::bail!("供应商不存在");
    }
    let signature = if selected {
        let owner = target(gateway, id).map_err(|(_, message)| anyhow::anyhow!(message))?;
        Some(owner.signature("native-upload-default", "v1"))
    } else {
        None
    };
    for provider in &mut gateway.providers {
        if selected || provider.relay.id == id {
            provider.extra.remove("responsesFilesDefault");
        }
        if provider.relay.id == id && let Some(signature) = &signature {
            provider.extra.insert("responsesFilesDefault".into(), json!(signature));
        }
    }
    Ok(())
}

fn upload_target<'a>(gateway: &'a GatewaySettings, headers: &str) -> Result<Target<'a>> {
    let missing = (400, "请先设置默认上传供应商，或用 X-Codex-Plus-Files-Provider 指定唯一的供应商 ID");
    // 带了路由头却写错、留空或重复不能回退到默认，避免把附件误送到另一家。
    if let Some(id) = header(headers, PROVIDER)? {
        if id.is_empty() || id.contains(',') {
            return Err(missing);
        }
        return target(gateway, id);
    }
    let mut defaults = gateway.providers.iter().filter(|p| p.extra.contains_key("responsesFilesDefault"));
    let provider = defaults.next().ok_or(missing)?;
    if defaults.next().is_some() {
        return Err(missing);
    }
    let owner = target(gateway, &provider.relay.id)?;
    if provider.extra["responsesFilesDefault"] != owner.signature("native-upload-default", "v1") {
        return Err((409, "默认上传供应商的地址或 Key 已变更，请重新确认默认上传目标"));
    }
    Ok(owner)
}

pub(super) async fn upload(gateway: &GatewaySettings, headers: &str, body: &[u8]) -> Result<(u16, Value)> {
    if !gateway.providers.iter().any(enabled) {
        return Err(DISABLED);
    }
    let owner = upload_target(gateway, headers)?;
    let id = &owner.provider.relay.id;
    let content_type = multipart(headers, body)?;
    let request = owner.request(reqwest::Method::POST, "/files")?;
    let _slot = owner.acquire()?;
    // 先确认本地可以建立记录，避免因目录不可写把文件遗留在上游。
    let local = format!("{PREFIX}{}", uuid::Uuid::new_v4().simple());
    let path = binding_path(&local)?;
    fs::create_dir_all(path.parent().ok_or(STORAGE)?).map_err(|_| STORAGE)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|_| STORAGE)?;
    let reply = send_files(request.header("Content-Type", content_type).body(body.to_vec())).await;
    let result = reply.and_then(|(status, mut value)| {
        let upstream = value["id"].as_str().filter(|id| valid_upstream(id)).ok_or(INVALID_REPLY)?;
        let record = Binding {
            provider: id.to_owned(),
            upstream: upstream.to_owned(),
            signature: owner.signature(&local, upstream),
        };
        let bytes = serde_json::to_vec(&record).map_err(|_| STORAGE)?;
        file.write_all(&bytes).and_then(|_| file.sync_all()).map_err(|_| STORAGE)?;
        value["id"] = Value::String(local);
        Ok((status, value))
    });
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

pub(super) async fn delete(gateway: &GatewaySettings, headers: &str, id: &str) -> Result<(u16, Value)> {
    if !gateway.providers.iter().any(enabled) {
        return Err(DISABLED);
    }
    let (owner, upstream) = lookup(gateway, id)?;
    if header(headers, PROVIDER)?.is_some_and(|value| value != owner.provider.relay.id.as_str()) {
        return Err(CHANGED);
    }
    let request = owner.request(reqwest::Method::DELETE, &format!("/files/{upstream}"))?;
    let _slot = owner.acquire()?;
    let (status, reply) = send_files(request).await?;
    if status != 204 && (reply["deleted"] != true || reply["id"] != upstream) {
        return Err(INVALID_REPLY);
    }
    fs::remove_file(binding_path(id)?).map_err(|_| (500, "上游已删除文件，本地绑定清理失败"))?;
    Ok((200, json!({ "object": "file", "id": id, "deleted": true })))
}

// 除 input 外，prompt.variables 和工具容器也能携带文件。只看文件字段，不改提示词或工具的 JSON Schema。
#[derive(Default)]
struct References<'a> {
    ids: Vec<&'a mut String>,
    video: bool,
}

impl<'a> References<'a> {
    fn collect(&mut self, value: &'a mut Value) {
        match value {
            Value::Array(items) => {
                for item in items {
                    self.collect(item);
                }
            }
            Value::Object(map) => {
                self.video |= map.get("type").and_then(Value::as_str) == Some("input_video_reference");
                for (key, item) in map {
                    match (key.as_str(), item) {
                        ("file_id", Value::String(id)) => self.ids.push(id),
                        ("file_ids", Value::Array(ids)) => {
                            for value in ids {
                                if let Value::String(id) = value {
                                    self.ids.push(id);
                                }
                            }
                        }
                        (_, child) => self.collect(child),
                    }
                }
            }
            _ => {}
        }
    }

    fn bind<'g>(self, gateway: &'g GatewaySettings) -> Result<Target<'g>> {
        let mut owner: Option<Target<'_>> = None;
        for id in self.ids {
            let (target, upstream) = lookup(gateway, id)?;
            if owner.as_ref().is_some_and(|known| known.key != target.key) {
                return Err((400, "一次 Responses 请求不能混用不同账号的文件"));
            }
            owner = Some(target);
            *id = upstream;
        }
        owner.ok_or(UNKNOWN)
    }
}

async fn open_bound(
    gateway: &GatewaySettings,
    owner: Target<'_>,
    request: &mut Value,
    live_request_id: Option<&str>,
) -> Result<Opened> {
    let invalid = (400, "文件绑定的供应商和 Key 无法使用指定的 Responses 模型，未改派");
    let model = request["model"].as_str().filter(|m| !m.trim().is_empty()).ok_or(invalid)?;
    let plan = route::preview_plan_for_request(gateway, &ToolId::Codex, model, None, request).map_err(|_| invalid)?;
    let candidate = plan.candidates.iter().find(|c| c.key == owner.key).ok_or_else(|| {
        if plan.waiting.iter().any(|waiting| waiting.candidate.key == owner.key) {
            UNAVAILABLE
        } else {
            invalid
        }
    })?;
    if candidate.relay.protocol != RelayProtocol::Responses {
        return Err(invalid);
    }
    let mut trace = RequestTrace {
        relay_id: candidate.relay.id.clone(),
        relay_name: candidate.relay.name.clone(),
        model: model.to_owned(),
        wire_api: "responses".into(),
        attempts: 1,
        ..Default::default()
    };
    request["model"] = Value::String(candidate.upstream_model.clone());
    if let Some(limit) = candidate.max_output_tokens.filter(|limit| *limit > 0) {
        request["max_output_tokens"] = json!(super::responses_max_output_tokens(limit));
    }
    trace.bind_upstream_model(request);
    let builder = owner.request(reqwest::Method::POST, "/responses")?.json(request);
    let started = Instant::now();
    let slot = key_pool::try_acquire_for(
        &candidate.key, &candidate.upstream_model, candidate.limits, plan.dispatch_policy, started,
    ).map_err(|_| UNAVAILABLE)?;
    trace.attempt_started_at_ms = Some(crate::launcher::current_time_ms());
    if let Some(id) = live_request_id {
        let account = super::credentials::account_fingerprint(&candidate.relay);
        crate::request_log::publish_gateway_attempt(id, &trace, request["stream"] == true, account.as_deref());
    }
    let response = match protocol_proxy::model_response_header_timeout(request["stream"] == true) {
        Some(timeout) => tokio::time::timeout(timeout, builder.send()).await.ok().and_then(std::result::Result::ok),
        None => builder.send().await.ok(),
    }.ok_or_else(|| {
        pipeline::record_candidate_failure(candidate, &key_pool::FailureClass::ServerError, plan.disable_on_auth_error);
        NETWORK
    })?;
    if response.status().is_redirection() {
        return Err((502, "文件引用不允许上游重定向"));
    }
    let headers = response.headers();
    let content_type = headers.get("content-type")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("application/json");
    let mut opened = proxy_response(response.status().as_u16());
    opened.content_type = content_type.to_owned();
    opened.is_stream = content_type.to_ascii_lowercase().starts_with("text/event-stream");
    opened.upstream_reasoning_included = headers.contains_key("x-reasoning-included")
        && headers.get("x-codexplus-compaction-usage").is_none_or(|value| value != "reported");
    opened.request_trace = Some(trace);
    opened.response = Some(response);
    if !opened.is_success() {
        let class = pipeline::buffer_failure(&mut opened).await;
        pipeline::record_candidate_failure(candidate, &class, plan.disable_on_auth_error);
        return Ok((opened, None));
    }
    if opened.is_stream && let Some(id) = live_request_id {
        pipeline::watch_stream(id, &plan, candidate, None, false, started);
    } else {
        key_pool::record_success_since(&candidate.key, &candidate.upstream_model, None, started);
    }
    Ok((opened, Some(slot)))
}

fn proxy_response(status_code: u16) -> UpstreamProxyResponse {
    UpstreamProxyResponse {
        status_code,
        content_type: "application/json".into(),
        is_stream: false,
        wire_api: UpstreamWireApi::Responses,
        upstream_reasoning_included: false,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
        web_search_context: None,
        response: None,
    }
}

pub(super) async fn open_if_bound(
    gateway: &GatewaySettings,
    agent: &ToolId,
    path: &str,
    request: &mut Value,
    live_request_id: Option<&str>,
    redaction: Option<&mut super::redaction::RedactionSession>,
) -> Option<Opened> {
    let mut refs = References::default();
    refs.collect(request);
    // 即使随后关闭开关，也不把已签发的本地 id 暴露给其他上游。
    let local = refs.ids.iter().any(|id| local_id(id));
    if !local && !(refs.video && *agent == ToolId::Codex && gateway.providers.iter().any(enabled)) {
        return None;
    }
    let result = if *agent != ToolId::Codex
        || !path.trim_end_matches('/').ends_with("/responses")
        || crate::responses_websocket::active()
    {
        Err((400, "本地 Files 仅支持 Codex HTTP POST /responses"))
    } else {
        match refs.bind(gateway) {
            Ok(owner) => {
                if let Some(session) = redaction {
                    session.redact_json_value(request);
                }
                open_bound(gateway, owner, request, live_request_id).await
            }
            Err(error) => Err(error),
        }
    };
    Some(result.unwrap_or_else(|(status, message)| {
        let mut response = proxy_response(status);
        response.buffered_body = Some(json!({"error":{"message":message,"type":"gateway_error","code":status}}).to_string().into_bytes());
        (response, None)
    }))
}

#[cfg(test)]
#[path = "responses_files_tests.rs"]
mod tests;
