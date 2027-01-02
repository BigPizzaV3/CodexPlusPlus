//! Copilot Student 的标准自动路由。只使用上游明确开放的 balance 档；
//! 不把受限的独立模型加回目录，也不在缺少路由授权时直接请求它们。
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use serde_json::{Value, json};

use super::{accounts, route, route::GatewayCandidate};
use crate::settings::{RelayHeaderKeyValue, RelayProtocol};

const FUSION: &str = "copilot-fusion";
const AUTO: &str = "copilot-auto";
const SESSION_HEADER: &str = "Copilot-Session-Token";

pub(super) fn is_alias(model: &str) -> bool {
    matches!(model, AUTO | FUSION)
}

pub(super) fn eligible_base(base: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base) else {
        return false;
    };
    #[cfg(test)]
    if url.scheme() == "http" && url.host_str() == Some("127.0.0.1") {
        return true;
    }
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path() == "/"
        && url
            .host_str()
            .is_some_and(|host| host == "githubcopilot.com" || host.ends_with(".githubcopilot.com"))
}

fn offered(meta: &Value) -> Option<&'static str> {
    let tiers = meta.pointer("/auto/tiers")?.as_array()?;
    let visible = |tier: &Value| {
        tier.pointer("/status/tier_picker_enabled")
            .is_none_or(|v| v == true)
    };
    if !tiers.iter().any(|t| {
        visible(t)
            && t["type"] == "auto"
            && t["id"] == "balance"
            && t.pointer("/status/enabled") == Some(&Value::Bool(true))
    }) {
        return None;
    }
    let fusion = tiers.iter().any(|t| {
        visible(t)
            && t["type"] == "fusion"
            && t.pointer("/status/enabled") == Some(&Value::Bool(true))
    });
    Some(if fusion { FUSION } else { AUTO })
}

async fn send(builder: reqwest::RequestBuilder, token: &str, meta: bool) -> anyhow::Result<Value> {
    let mut builder = builder.bearer_auth(token).timeout(Duration::from_secs(15));
    for (key, value) in accounts::copilot_headers() {
        let value = if meta && key.eq_ignore_ascii_case("x-github-api-version") {
            "2026-09-21"
        } else {
            value
        };
        builder = builder.header(key, value);
    }
    let mut response = builder.send().await.context("连接 Copilot 自动路由失败")?;
    ensure!(
        response.status().is_success(),
        "Copilot 自动路由返回 HTTP {}，未改用独立模型",
        response.status().as_u16()
    );
    let bytes =
        crate::protocol_proxy::read_limited_upstream_body(&mut response, 1024 * 1024).await?;
    serde_json::from_slice(&bytes).context("Copilot 自动路由响应不是有效 JSON")
}

pub(super) async fn discover(
    token: &accounts::CopilotToken,
    proxy: crate::http_client::RelayProxy<'_>,
) -> anyhow::Result<Option<&'static str>> {
    if !eligible_base(&token.api_base) {
        return Ok(None);
    }
    let client = crate::http_client::build_with_relay_proxy(
        reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()),
        proxy,
    )?;
    let meta = send(
        client.get(format!("{}/meta", token.api_base.trim_end_matches('/'))),
        &token.token,
        true,
    )
    .await?;
    Ok(offered(&meta))
}

fn authorization(reply: &Value, has_image: bool) -> anyhow::Result<(&str, &str)> {
    let model = &reply["selected_model"];
    let id = model["id"]
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 256
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.:/-".contains(&c))
        })
        .context("Copilot 没有返回有效的目标模型")?;
    ensure!(
        !is_alias(&id.to_ascii_lowercase()),
        "Copilot 自动路由不能递归引用自身"
    );
    ensure!(
        model
            .pointer("/capabilities/type")
            .is_none_or(|v| v == "chat"),
        "Copilot 目标不是对话模型"
    );
    ensure!(
        !has_image || model.pointer("/capabilities/supports/vision") != Some(&Value::Bool(false)),
        "Copilot 目标不支持图像输入"
    );
    let expires = reply["expires_at"].as_u64().unwrap_or_default();
    ensure!(
        expires > crate::launcher::current_time_ms() / 1000,
        "Copilot 自动路由授权已过期或缺少有效期"
    );
    let token = reply["session_token"]
        .as_str()
        .filter(|s| {
            !s.trim().is_empty()
                && s.len() <= 16384
                && reqwest::header::HeaderValue::from_str(s).is_ok()
        })
        .context("Copilot 未签发有效的自动路由授权")?;
    Ok((id, token))
}

fn selected(reply: &Value, has_image: bool) -> anyhow::Result<(&str, RelayProtocol, &str)> {
    let (id, token) = authorization(reply, has_image)?;
    let endpoints = reply["selected_model"]["supported_endpoints"]
        .as_array()
        .context("Copilot 未声明目标模型的可用接口")?;
    let supports = |path: &str| {
        endpoints.iter().filter_map(Value::as_str).any(|v| {
            let v = v.trim_end_matches('/');
            v.strip_prefix("/v1").unwrap_or(v) == path
        })
    };
    let protocol = if supports("/responses") {
        RelayProtocol::Responses
    } else if supports("/chat/completions") {
        RelayProtocol::ChatCompletions
    } else if supports("/messages") {
        RelayProtocol::AnthropicMessages
    } else {
        bail!("Copilot 选出的模型未提供受支持的对话接口");
    };
    Ok((id, protocol, token))
}

/// 在单次尝试的副本上绑定真实模型和临时授权。模型组、Key 粘性与持久化配置仍用原始别名。
pub(super) async fn resolve(
    candidate: &GatewayCandidate,
    body: &Value,
) -> anyhow::Result<Option<GatewayCandidate>> {
    let alias = candidate.upstream_model.as_str();
    let relay = &candidate.relay;
    if !is_alias(alias) || accounts::relay_account_kind(relay).as_deref() != Some("copilot") {
        return Ok(None);
    }
    ensure!(
        route::relay_models(relay).iter().any(|m| m == alias),
        "请先同步 Copilot 可用模型"
    );
    ensure!(
        !crate::responses_websocket::active()
            && !super::dynamic_route::is_websocket_continuation(body),
        "Copilot 自动路由需要携带完整上下文的 HTTP 请求"
    );
    let base = relay.base_url.trim_end_matches('#').trim_end_matches('/');
    ensure!(
        eligible_base(base) && !relay.api_key.is_empty(),
        "Copilot 自动路由需要有效的官方账号地址"
    );
    ensure!(
        !crate::extension_gateway::builtin_replaced("builtin:auth-headers"),
        "Copilot 自动路由需要内置账号鉴权，不能转交给其他凭据"
    );
    let prompt = super::dynamic_route::extract_last_user_text(body);
    let has_image = route::request_has_images(body);
    ensure!(
        !prompt.trim().is_empty() || has_image,
        "Copilot 自动路由没有可用于选模的用户消息"
    );
    let mut decision = json!({"tier":"balance", "prompt":prompt.trim().chars().take(8192).collect::<String>(), "has_image":has_image});
    if alias == FUSION {
        decision["fusion"] = json!(true);
        decision["multi_turn"] = json!({"routing_intent":"anchor", "turns_since_anchor":0});
    }
    let client = crate::http_client::relay_client_with_redirect(
        &relay.user_agent,
        relay,
        reqwest::redirect::Policy::none(),
    )?;
    let mut reply = send(
        client.post(format!("{base}/auto")).json(&decision),
        &relay.api_key,
        false,
    )
    .await?;
    // /auto 可能只返回所选模型的 ID。必须先有合法的本次授权，才到同一账号目录核对端点，
    // 不把目录里禁止手选的模型展示给用户，也不从候选列表自行选另一个模型。
    if reply["selected_model"]["supported_endpoints"].is_null() {
        let (id, _) = authorization(&reply, has_image)?;
        let catalog = send(client.get(format!("{base}/models")), &relay.api_key, false).await?;
        let mut matching = catalog["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["id"] == id);
        let model = matching
            .next()
            .context("Copilot 目录里没有获授权的模型，未改发其他模型")?;
        ensure!(
            matching.next().is_none(),
            "Copilot 目录包含同名模型，无法确认接口"
        );
        ensure!(
            model
                .pointer("/capabilities/type")
                .is_none_or(|v| v == "chat"),
            "所选模型不支持对话"
        );
        ensure!(
            !has_image
                || model.pointer("/capabilities/supports/vision") != Some(&Value::Bool(false)),
            "所选模型不支持图像输入"
        );
        reply["selected_model"]["supported_endpoints"] = model["supported_endpoints"].clone();
    }
    let (id, protocol, session) = selected(&reply, has_image)?;
    let mut bound = candidate.clone();
    bound.upstream_model = id.to_owned();
    bound.relay.protocol = protocol;
    // 协议代理还会按模型再次选协议；本次授权随附的端点优先于历史缓存与系列兜底。
    bound.relay.model_protocols = [(id.to_owned(), protocol)].into_iter().collect();
    bound.relay.upstream_base_url = relay.base_url.clone();
    bound.relay.config_contents.clear();
    bound
        .relay
        .custom_headers
        .retain(|h| !h.key.eq_ignore_ascii_case(SESSION_HEADER));
    bound.relay.custom_headers.push(RelayHeaderKeyValue {
        key: SESSION_HEADER.into(),
        value: session.into(),
    });
    Ok(Some(bound))
}

#[cfg(test)]
#[path = "copilot_auto_tests.rs"]
mod tests;
