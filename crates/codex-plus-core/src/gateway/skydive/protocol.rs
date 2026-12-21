//! 两种中转共用本机 JSON 接口。只转换信令，视频和 DataChannel 均由客户端持有。
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Error, Result};

pub(super) const MAX_BODY: usize = 1024 * 1024;
const INVALID: Error = Error(400, "invalid_offer");
const UNSUPPORTED: Error = Error(422, "unsupported_session");
pub(super) const BAD_ANSWER: Error = Error(502, "invalid_answer");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Protocol {
    CliProxyApi,
    RealtimeSd,
    RawRoute,
}

impl Protocol {
    pub(super) fn path(self) -> &'static str {
        match self {
            Self::CliProxyApi => "/v1/skydive",
            Self::RealtimeSd => "/realtime/sd",
            Self::RawRoute => "/v1/realtime/calls",
        }
    }
}

/// 只在供应商自身的挂载前缀下拼接固定路由，不接受请求体指定的 URL。
pub(super) fn root(base: &str) -> Option<Url> {
    let mut url = Url::parse(base.trim()).ok()?;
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
    let path = url.path().trim_end_matches('/');
    let prefix = ["/v1/skydive", "/realtime/sd", "/v1/realtime/calls", "/v1/responses", "/v1/chat/completions", "/v1"]
        .iter().find_map(|tail| path.strip_suffix(tail)).unwrap_or(path).to_owned();
    url.set_path(&prefix);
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

pub(super) struct Offer(Value);

impl Offer {
    pub(super) fn parse(body: &[u8]) -> Result<Self> {
        if body.len() > MAX_BODY {
            return Err(Error(413, "offer_too_large"));
        }
        let value: Value = serde_json::from_slice(body).map_err(|_| INVALID)?;
        let session = &value["session"];
        let transport = &value["transport"];
        if session["type"] != "skydive" || transport["type"] != "webrtc"
            || transport.get("dcid").is_some_and(|v| v != 0)
            || !transport["sdp"].as_str().is_some_and(is_sdp)
            || session.get("context").is_some_and(|v| !v.is_string())
        {
            return Err(INVALID);
        }
        Ok(Self(value))
    }

    pub(super) fn encode(&self, protocol: Protocol) -> Result<(String, Vec<u8>)> {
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
}

// RawRoute 只支持一条用户文本和下列能力。无法无损转换的任务直接报错，避免静默丢掉指令。
fn raw_session(session: &Value) -> Result<Value> {
    let computer = &session["computer"];
    if session.as_object().is_none_or(|obj| obj.keys().any(|key|
        !matches!(key.as_str(), "type" | "computer" | "context" | "input")))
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
        if !matches!(effort.as_str(), Some("none" | "xlow" | "low" | "medium" | "high")) {
            return Err(UNSUPPORTED);
        }
        out["reasoning_effort"] = effort.clone();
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

pub(super) fn answer(bytes: &[u8], raw_id: Option<&str>) -> Result<Value> {
    let value: Value;
    let (id, sdp) = match raw_id {
        Some(id) => (id, std::str::from_utf8(bytes).map_err(|_| BAD_ANSWER)?),
        None => {
            value = serde_json::from_slice(bytes).map_err(|_| BAD_ANSWER)?;
            if value["transport"].get("type").is_some_and(|v| v != "webrtc")
                || value["transport"].get("dcid").is_some_and(|v| v != 0) {
                return Err(BAD_ANSWER);
            }
            (value["session"]["id"].as_str().ok_or(BAD_ANSWER)?,
             value["transport"]["sdp"].as_str().ok_or(BAD_ANSWER)?)
        }
    };
    if id.trim().is_empty() || id.len() > 512 || !is_sdp(sdp) {
        return Err(BAD_ANSWER);
    }
    Ok(json!({"session": {"id": id}, "transport": {"type": "webrtc", "dcid": 0, "sdp": sdp}}))
}
