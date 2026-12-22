//! 各上游共用本机 JSON 接口。只转换信令，视频和 DataChannel 均由客户端持有。
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Error, Result};

pub(super) const MAX_BODY: usize = 1024 * 1024;
// SkyBridge 的恢复请求可携带历史快照。SDP、应答与原有协议仍受原上限约束。
const BRIDGE_MAX_OFFER: usize = 10 * MAX_BODY;
const INVALID: Error = Error(400, "invalid_offer");
const UNSUPPORTED: Error = Error(422, "unsupported_session");
pub(super) const BAD_ANSWER: Error = Error(502, "invalid_answer");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Protocol {
    CliProxyApi,
    RealtimeSd,
    CodexPool,
    OpenDive,
    SkyBridge,
    RawRoute,
}

impl Protocol {
    pub(super) fn path(self) -> &'static str {
        match self {
            Self::CliProxyApi => "/v1/skydive",
            Self::RealtimeSd | Self::CodexPool | Self::OpenDive | Self::SkyBridge => "/realtime/sd",
            Self::RawRoute => "/v1/realtime/calls",
        }
    }

    pub(super) fn local_path(self) -> &'static str {
        // RawRoute 的 multipart 和租约由接入器处理，客户端仍然提交 JSON。
        match self {
            Self::RawRoute => "/v1/skydive",
            Self::SkyBridge => "/v1/connect",
            _ => self.path(),
        }
    }

    pub(super) fn upstream_path(self, base: &Url) -> &'static str {
        // 只按保存的供应商地址选路，不允许客户端通过请求路径切换上游。
        if self == Self::SkyBridge && base.path().trim_end_matches('/').ends_with("/v1/connect") {
            "/v1/connect"
        } else {
            self.path()
        }
    }

    pub(super) fn root(self, mut base: Url) -> Url {
        // codex-pool 的 chatgpt_base_url 指向 /backend-api，Skydive 在其同级。
        // 仅剥一次完整后缀，避免把 /team/backend-api/v1 的挂载前缀也剥掉。
        let path = base.path().trim_end_matches('/');
        let extra: &[&str] = match self {
            Self::CodexPool => &[
                "/backend-api/codex/responses",
                "/backend-api/codex/v1",
                "/backend-api/codex",
                "/backend-api",
            ],
            Self::SkyBridge => &["/v1/connect"],
            _ => &[],
        };
        let common = [
            "/v1/skydive", "/realtime/sd", "/v1/realtime/calls",
            "/v1/responses", "/v1/chat/completions", "/v1",
        ];
        // 先匹配协议专属较长后缀（如 `/backend-api/codex/v1`），再落回通用后缀 `/v1`。
        let prefix = extra
            .iter()
            .chain(common.iter())
            .find_map(|suffix| path.strip_suffix(suffix))
            .unwrap_or(path)
            .to_owned();
        base.set_path(&prefix);
        base
    }
}

/// 只在供应商自身的挂载前缀下拼接固定路由，不接受请求体指定的 URL。
pub(super) fn parse_base(base: &str) -> Option<Url> {
    let url = Url::parse(base.trim()).ok()?;
    let host = url.host_str()?.trim_end_matches('.');
    let local = matches!(host, "localhost" | "[::1]")
        || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback());
    if !(url.scheme() == "https" || (url.scheme() == "http" && local))
        || !url.username().is_empty() || url.password().is_some()
        || url.query().is_some() || url.fragment().is_some()
        || url.path().contains("/gw/")
        || (local && url.port_or_known_default() == Some(crate::protocol_proxy::protocol_proxy_port()))
    {
        return None;
    }
    Some(url)
}

pub(super) fn endpoint(root: &Url, route: &str) -> Url {
    let mut url = root.clone();
    url.set_path(&format!("{}{route}", root.path().trim_end_matches('/')));
    url
}

fn is_sdp(s: &str) -> bool {
    s.len() <= MAX_BODY && !s.contains('\0') && s.lines().next() == Some("v=0")
        && s.lines().any(|line| line.starts_with("m=application "))
}

/// 快速检测信令请求是否声明 `transport.instant_connect == true`（官方预热预约）。
pub(super) fn is_instant_connect_body(body: &[u8]) -> bool {
    if !body.windows(15).any(|w| w == b"instant_connect") {
        return false;
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("transport")?.get("instant_connect")?.as_bool())
        == Some(true)
}

pub(super) struct Offer(Value);

impl Offer {
    pub(super) fn parse(body: &[u8], protocol: Protocol) -> Result<Self> {
        let json_passthrough = protocol != Protocol::RawRoute;
        // 官方 Skydive.app 的 state_snapshot 最大 7 MiB、session 最大 8 MiB、总 offer 最大 10 MiB。
        // 所有 JSON 透传协议均放宽至 10 MiB，避免官方应用恢复任务时被 413 误杀；RawRoute 仍保持 1 MiB。
        let limit = if json_passthrough { BRIDGE_MAX_OFFER } else { MAX_BODY };
        if body.len() > limit {
            return Err(Error(413, "offer_too_large"));
        }
        let value: Value = serde_json::from_slice(body).map_err(|_| INVALID)?;
        let session = &value["session"];
        let transport = &value["transport"];
        // 非 RawRoute 的 JSON 透传协议允许省略 session.type，显式传入时仍须为 "skydive"。
        if !session.is_object()
            || !(session["type"] == "skydive" || (json_passthrough && session.get("type").is_none()))
            || transport["type"] != "webrtc"
            || transport.get("dcid").is_some_and(|v| !v.is_null() && v != 0)
            || !transport["sdp"].as_str().is_some_and(is_sdp)
            || session.get("context").is_some_and(|v| !v.is_null() && !v.is_string())
        {
            return Err(INVALID);
        }
        if json_passthrough
            && body.len() > 8 * MAX_BODY
            && session.to_string().len() > 8 * MAX_BODY
        {
            return Err(Error(413, "offer_too_large"));
        }
        Ok(Self(value))
    }

    pub(super) fn encode(&self, protocol: Protocol) -> Result<(String, Vec<u8>)> {
        if protocol == Protocol::OpenDive {
            self.validate_open_dive()?;
        }
        if protocol != Protocol::RawRoute {
            return Ok(("application/json".to_owned(), self.0.to_string().into_bytes()));
        }
        let sdp = self.0["transport"]["sdp"].as_str().ok_or(INVALID)?;
        let session = raw_session(&self.0["session"])?.to_string();
        if sdp.len() > 256_000 || session.len() > 32_000 {
            return Err(Error(413, "offer_too_large"));
        }
        // 两个文本字段，保留 SDP 的 CRLF。每个请求独立 boundary，不向中转传本机请求头。
        let boundary = format!("cpx-{}", uuid::Uuid::new_v4().simple());
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"sdp\"\r\n\r\n{sdp}\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"session\"\r\n\r\n{session}\r\n\
             --{boundary}--\r\n"
        );
        Ok((format!("multipart/form-data; boundary={boundary}"), body.into_bytes()))
    }

    // wenfengwang/opendive 的 sd-server 按 UTF-8 字节限制上下文，只接受
    // macOS 和包含视频及数据通道的 offer。无效请求不占用上游会话。
    fn validate_open_dive(&self) -> Result<()> {
        let session = &self.0["session"];
        let computer = &session["computer"];
        if computer["platform"] != "macos" {
            return Err(UNSUPPORTED);
        }
        let timing = &computer["timing"];
        if !timing.is_null() && !timing.is_object() {
            return Err(INVALID);
        }
        if session["context"].as_str().is_some_and(|s| s.len() > 32_768) {
            return Err(Error(413, "context_too_large"));
        }
        let sdp = self.0["transport"]["sdp"].as_str().ok_or(INVALID)?;
        if !sdp.lines().any(|line| line.starts_with("m=video ")) {
            return Err(INVALID);
        }
        Ok(())
    }
}

// RawRoute 只支持一条用户文本和下列能力。无法无损转换的任务直接报错，避免静默丢掉指令。
fn raw_session(session: &Value) -> Result<Value> {
    let computer = &session["computer"];
    if session.as_object().is_none_or(|obj| obj.keys().any(|key|
        !matches!(key.as_str(), "type" | "computer" | "context" | "input" | "model" | "dot_id" | "frame_telemetry")))
        || session.get("computer").is_some_and(|v| !v.is_object())
        || computer.get("platform").is_some_and(|v| v != "macos")
    {
        return Err(UNSUPPORTED);
    }
    let mut out = json!({
        "type": "realtime",
        "model": "skydive",
        "platform": "macos",
        "instructions": session["context"].as_str().unwrap_or_default()
    });
    if let Some(effort) = computer.get("reasoning_effort") {
        let normalized = match effort.as_str() {
            Some("none" | "xlow" | "low" | "medium" | "high") => effort.as_str().unwrap(),
            Some("xhigh" | "2xhigh" | "3xhigh" | "max") => "high",
            _ => return Err(UNSUPPORTED),
        };
        out["reasoning_effort"] = json!(normalized);
    }
    if let Some(drawing) = computer.get("drawing") {
        out["drawing"] = json!(match drawing {
            Value::Bool(enabled) => *enabled,
            Value::Object(_) => drawing["supported"].as_array().is_some_and(|v| !v.is_empty()),
            _ => return Err(UNSUPPORTED),
        });
    }
    if let Some(items) = session.get("input") {
        let items = items.as_array().ok_or(UNSUPPORTED)?;
        if let [message] = items.as_slice() {
            let [content] = message["content"].as_array().ok_or(UNSUPPORTED)?.as_slice() else {
                return Err(UNSUPPORTED);
            };
            if message["type"] != "message" || message["role"] != "user"
                || content["type"] != "input_text" || !content["text"].is_string()
            {
                return Err(UNSUPPORTED);
            }
            out["prompt"] = content["text"].clone();
        } else if !items.is_empty() {
            return Err(UNSUPPORTED);
        }
    }
    Ok(out)
}

pub(super) fn call_id(location: &str) -> Result<&str> {
    // Location 只用于提取 id。绝不跟随 Location，也不允许用它改变控制连接的目标。
    let id = location.strip_prefix("/v1/realtime/calls/").ok_or(BAD_ANSWER)?;
    if id.is_empty() || id.len() > 160 || !id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')) {
        return Err(BAD_ANSWER);
    }
    Ok(id)
}

pub(super) fn answer(bytes: &[u8], protocol: Protocol, raw_id: Option<&str>) -> Result<Value> {
    let mut value = Value::Null;
    let (id, sdp) = match raw_id {
        Some(id) => (id, std::str::from_utf8(bytes).map_err(|_| BAD_ANSWER)?),
        None => {
            value = serde_json::from_slice(bytes).map_err(|_| BAD_ANSWER)?;
            if value["transport"].get("type").is_some_and(|v| v != "webrtc")
                || value["transport"]
                    .get("dcid")
                    .is_some_and(|v| !v.is_null() && v != 0)
            {
                return Err(BAD_ANSWER);
            }
            (value["session"]["id"].as_str().ok_or(BAD_ANSWER)?,
             value["transport"]["sdp"].as_str().ok_or(BAD_ANSWER)?)
        }
    };
    if id.trim().is_empty() || id.len() > 512 || !is_sdp(sdp) {
        return Err(BAD_ANSWER);
    }
    let mut reply = json!({"session": {"id": id}, "transport": {"type": "webrtc", "dcid": 0, "sdp": sdp}});
    if matches!(
        protocol,
        Protocol::SkyBridge | Protocol::CodexPool | Protocol::CliProxyApi | Protocol::RealtimeSd
    ) {
        // 所有官方兼容 JSON 透传协议统一保留校验后的会话恢复字段，剥离上游调试信息与私有字段。
        for key in ["state_revision", "window_index"] {
            if !value["session"][key].is_null() {
                reply["session"][key] = json!(value["session"][key].as_u64().ok_or(BAD_ANSWER)?);
            }
        }
        let history = &value["session"]["history"];
        if !history.is_null() {
            if !history["id"].as_str().is_some_and(|id| !id.trim().is_empty() && id.len() <= 512) {
                return Err(BAD_ANSWER);
            }
            let mut clean = json!({"id": history["id"]});
            for key in ["number", "last_item_sequence", "retention_days", "remaining_items"] {
                if !history[key].is_null() {
                    clean[key] = json!(history[key].as_u64().ok_or(BAD_ANSWER)?);
                }
            }
            if !history["resume"].is_null() {
                clean["resume"] = json!(history["resume"].as_bool().ok_or(BAD_ANSWER)?);
            }
            reply["session"]["history"] = clean;
        }
    }
    Ok(reply)
}
