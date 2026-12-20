//! SSH 专用入口。只接受本次连接授权的 Responses POST，不经过 helper 的通用路由。
use super::{
    HttpRequest, ProxyOpener, decode_proxy_body_limited, handle_protocol_proxy_connection,
    header_value_from_headers, http_body_limits_from, read_http_request_with_limits, write_http_response,
};
use crate::protocol_proxy::ProxySessionHeaders;
use std::time::Duration;
use tokio::net::TcpStream;

fn authenticated_path<'a>(headers: &'a str, token: &str, port: u16) -> Option<&'a str> {
    let mut first = headers.lines().next()?.split_ascii_whitespace();
    if first.next()? != "POST" {
        return None;
    }
    let path = first.next()?;
    if !matches!(path, "/v1/responses" | "/v1/responses/compact")
        || first.next()? != "HTTP/1.1" || first.next().is_some()
    {
        return None;
    }
    let mut host = None;
    let mut auth = None;
    for line in headers.lines().skip(1).take_while(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':')?;
        if name.trim() != name || name.eq_ignore_ascii_case("origin") {
            return None;
        }
        if name.eq_ignore_ascii_case("host") && host.replace(value.trim()).is_some() {
            return None;
        }
        if name.eq_ignore_ascii_case("authorization") && auth.replace(value.trim()).is_some() {
            return None;
        }
    }
    if host? != format!("127.0.0.1:{port}")
        || !crate::gateway::store::token_matches(token, auth?.strip_prefix("Bearer ")?)
    {
        return None;
    }
    Some(path)
}

async fn reject(stream: &mut TcpStream, status: &str) {
    let _ = write_http_response(
        stream, status, "application/json",
        br#"{"error":{"message":"SSH provider request unavailable"}}"#,
    ).await;
}

pub(crate) async fn handle(mut stream: TcpStream, token: String) {
    let Ok(address) = stream.local_addr() else { return };
    let max = super::configured_http_body_bytes().min(32 * 1024 * 1024);
    let Ok(Ok(HttpRequest { headers, body, .. })) = tokio::time::timeout(
        Duration::from_secs(60),
        read_http_request_with_limits(&mut stream, http_body_limits_from(max)),
    ).await else {
        reject(&mut stream, "400 Bad Request").await;
        return;
    };
    let headers = std::str::from_utf8(&headers).unwrap_or_default();
    let Some(path) = authenticated_path(headers, &token, address.port()) else {
        reject(&mut stream, "403 Forbidden").await;
        return;
    };
    let encoding = header_value_from_headers(headers, "content-encoding");
    let Some(mut request) = decode_proxy_body_limited(&body, encoding.as_deref(), max).ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .filter(|request| request.is_object())
    else {
        reject(&mut stream, "400 Bad Request").await;
        return;
    };
    let Some(route) = crate::ssh_provider::route() else {
        reject(&mut stream, "503 Service Unavailable").await;
        return;
    };
    // 登录令牌、路径、客户端身份头一律不转发。模型由本机当前设置决定。
    if let Some(model) = route.model {
        request["model"] = serde_json::Value::String(model);
    }
    let session = header_value_from_headers(headers, "session-id");
    let thread = header_value_from_headers(headers, "thread-id");
    let path = match route.opener {
        ProxyOpener::Gateway(_) if path.ends_with("/compact") => "/gw/codex/v1/responses/compact",
        ProxyOpener::Gateway(_) => "/gw/codex/v1/responses",
        ProxyOpener::Legacy => path,
    };
    let _ = Box::pin(handle_protocol_proxy_connection(
        &mut stream, &request.to_string(), Some("CodexPlusPlus-SSH"), None,
        ProxySessionHeaders {
            session_id: session.as_deref(),
            thread_id: thread.as_deref(),
            opencode_session: None,
            client_identity: &[],
        },
        "POST", path, None, route.opener,
    )).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_lease_only_grants_two_exact_paths_on_its_own_port() {
        let headers = "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:55117\r\nAuthorization: Bearer fixture\r\n\r\n";
        for path in ["/v1/responses", "/v1/responses/compact"] {
            assert_eq!(authenticated_path(&headers.replace("/v1/responses", path), "fixture", 55117), Some(path));
        }
        for path in ["/settings/set", "/gw/codex/v1/responses", "/v1/responses?x=1", "/remote-control", "/delete", "/v1/files"] {
            assert_eq!(authenticated_path(&headers.replace("/v1/responses", path), "fixture", 55117), None);
        }
        assert_eq!(authenticated_path(headers, "expired", 55117), None);
        assert_eq!(authenticated_path(headers, "fixture", 55118), None);
        for extra in ["Host: localhost", "Origin: https://example.test", "Authorization: Bearer fixture"] {
            assert_eq!(authenticated_path(&headers.replace("\r\n\r\n", &format!("\r\n{extra}\r\n\r\n")), "fixture", 55117), None);
        }
    }
}
