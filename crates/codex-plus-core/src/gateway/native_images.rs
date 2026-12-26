//! 原生图片页每次只使用当前选中的 API 模型发送一次请求。
use super::{
    images, key_pool,
    store::{GatewaySettings, GatewayStore},
};
use crate::{launcher::ProxyRequestLog, settings::RelayMode, tools::ToolId};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const DEFAULT_MODEL: &str = "gpt-image-2";

pub(crate) fn snapshot() -> Result<GatewaySettings> {
    let gateway = GatewayStore::default()
        .load()?
        .into_agent_scope(&ToolId::Codex);
    validate(&gateway)?;
    Ok(gateway)
}

fn api_provider<'a>(
    gateway: &'a GatewaySettings,
    provider_id: &str,
) -> Option<&'a super::store::GatewayProvider> {
    let binding = gateway.active_binding(&ToolId::Codex)?;
    if binding.pool_exclude.iter().any(|id| id == provider_id) {
        return None;
    }
    let provider = gateway.provider(provider_id)?;
    let relay = &provider.relay;
    (provider.enabled
        && provider.source == "custom"
        && relay.relay_mode == RelayMode::PureApi
        && super::accounts::relay_account_kind(relay).is_none()
        && !crate::official_login::member_uses_official_login_transport(relay))
    .then_some(provider)
}

fn configured_target(gateway: &GatewaySettings) -> Option<(String, String)> {
    let selection = gateway.image_model_for(&ToolId::Codex).trim();
    if selection.eq_ignore_ascii_case(images::IMAGE_OFF) {
        return None;
    }

    let options: Vec<_> = images::options(gateway)
        .into_iter()
        .filter(|option| {
            !option.vendor_picks && api_provider(gateway, &option.provider_id).is_some()
        })
        .collect();
    let matches: Vec<_> = if selection.is_empty() {
        options
            .iter()
            .filter(|option| option.model.eq_ignore_ascii_case(DEFAULT_MODEL))
            .collect()
    } else {
        options
            .iter()
            .filter(|option| {
                option.id.eq_ignore_ascii_case(selection)
                    || (!selection.contains('/') && option.model.eq_ignore_ascii_case(selection))
            })
            .collect()
    };
    if matches.len() != 1 {
        return None;
    }
    Some((matches[0].provider_id.clone(), matches[0].model.clone()))
}

fn validate(gateway: &GatewaySettings) -> Result<()> {
    ensure!(gateway.active_binding(&ToolId::Codex).is_some(), "binding");
    Ok(())
}

pub(crate) fn catalog(gateway: &GatewaySettings) -> Value {
    let options: Vec<_> = images::options(gateway)
        .into_iter()
        .filter(|option| {
            !option.vendor_picks && api_provider(gateway, &option.provider_id).is_some()
        })
        .map(|option| {
            json!({
                "id": option.id,
                "model": option.model,
                "providerId": option.provider_id,
                "vendorPicks": false,
            })
        })
        .collect();
    json!({
        "selection": gateway.image_model_for(&ToolId::Codex),
        "defaultModel": DEFAULT_MODEL,
        "options": options,
    })
}

pub(crate) fn selected(gateway: &GatewaySettings, provider_id: &str, model: &str) -> bool {
    configured_target(gateway).is_some_and(|target| {
        target.0 == provider_id && target.1 == model && api_provider(gateway, provider_id).is_some()
    })
}

pub(crate) fn available(gateway: &GatewaySettings, provider_id: &str, model: &str) -> bool {
    api_provider(gateway, provider_id).is_some()
        && images::options(gateway).iter().any(|option| {
            !option.vendor_picks
                && option.provider_id == provider_id
                && option.model == model
        })
}

pub(crate) struct Upload {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub mask: bool,
}

fn multipart(fields: &Value, files: &[Upload]) -> Result<(String, Vec<u8>)> {
    use std::io::Write;
    let boundary = format!("native-{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::new();
    for (name, value) in fields.as_object().context("fields")? {
        ensure!(
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "field"
        );
        let text = value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string());
        write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{text}\r\n"
        )?;
    }
    let many = files.iter().filter(|f| !f.mask).count() > 1;
    for file in files {
        let field = if file.mask {
            "mask"
        } else if many {
            "image[]"
        } else {
            "image"
        };
        let ext = if file.mime == "image/jpeg" {
            "jpg"
        } else {
            "png"
        };
        write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"input.{ext}\"\r\nContent-Type: {}\r\n\r\n",
            file.mime
        )?;
        body.extend_from_slice(&file.bytes);
        body.extend_from_slice(b"\r\n");
    }
    write!(body, "--{boundary}--\r\n")?;
    Ok((format!("multipart/form-data; boundary={boundary}"), body))
}

async fn bounded(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    ensure!(response.status().is_success(), "response");
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(buf.len() + chunk.len() <= limit, "size");
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn inline_image_payload(src: &str) -> Result<Option<&str>> {
    let Some((prefix, payload)) = src.split_once(',') else {
        return Ok(None);
    };
    let expected = match prefix {
        "data:image/png;base64" => image::ImageFormat::Png,
        "data:image/jpeg;base64" => image::ImageFormat::Jpeg,
        _ if prefix.starts_with("data:") => anyhow::bail!("inline image MIME"),
        _ => return Ok(None),
    };
    ensure!(
        !payload.is_empty() && payload.len() <= 28 * 1024 * 1024,
        "inline image size"
    );
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .context("inline image encoding")?;
    ensure!(
        image::guess_format(&bytes)? == expected,
        "inline image format"
    );
    Ok(Some(payload))
}

/// 确认绑定实际 URL。确认后重新读取网关，在选择凭据后还会再次确认最终请求地址。
#[cfg(test)]
pub(crate) fn destination(
    gateway: &GatewaySettings,
    provider_id: &str,
    model: &str,
    edit: bool,
) -> Result<reqwest::Url> {
    destination_with_selection(gateway, provider_id, model, edit, false)
}

pub(crate) fn destination_with_selection(
    gateway: &GatewaySettings,
    provider_id: &str,
    model: &str,
    edit: bool,
    allow_model_override: bool,
) -> Result<reqwest::Url> {
    ensure!(
        !gateway.codex_image_disabled
            && !gateway
                .image_model_for(&ToolId::Codex)
                .eq_ignore_ascii_case(images::IMAGE_OFF),
        "images disabled"
    );
    ensure!(
        if allow_model_override {
            available(gateway, provider_id, model)
        } else {
            selected(gateway, provider_id, model)
        },
        "binding"
    );
    let provider = api_provider(gateway, provider_id).context("provider")?;
    let base = provider.relay.upstream_base_url.trim();
    let endpoint = if edit {
        crate::protocol_proxy::image_edits_url(base)
    } else {
        crate::protocol_proxy::image_generations_url(base)
    };
    let url = reqwest::Url::parse(&endpoint)?;
    let test_local = cfg!(test) && url.host_str() == Some("127.0.0.1") && url.scheme() == "http";
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && (url.scheme() == "https" || test_local),
        "url"
    );
    Ok(url)
}

pub(crate) async fn submit_with_selection(
    provider_id: &str,
    model: &str,
    approved: &reqwest::Url,
    fields: Value,
    files: &[Upload],
    allow_model_override: bool,
    allowed: impl Fn() -> bool,
) -> Result<Value> {
    let gateway = snapshot()?;
    ensure!(
        destination_with_selection(
            &gateway,
            provider_id,
            model,
            !files.is_empty(),
            allow_model_override,
        )? == *approved,
        "binding"
    );
    dispatch_with_selection(
        &gateway,
        provider_id,
        model,
        fields,
        files,
        allow_model_override,
        allowed,
    )
    .await
}

#[cfg(test)]
async fn dispatch(
    gateway: &GatewaySettings,
    provider_id: &str,
    model: &str,
    fields: Value,
    files: &[Upload],
    allowed: impl Fn() -> bool,
) -> Result<Value> {
    dispatch_with_selection(gateway, provider_id, model, fields, files, false, allowed).await
}

async fn dispatch_with_selection(
    gateway: &GatewaySettings,
    provider_id: &str,
    model: &str,
    fields: Value,
    files: &[Upload],
    allow_model_override: bool,
    allowed: impl Fn() -> bool,
) -> Result<Value> {
    validate(gateway)?;
    ensure!(
        !gateway.codex_image_disabled
            && !gateway
                .image_model_for(&ToolId::Codex)
                .eq_ignore_ascii_case(images::IMAGE_OFF),
        "images disabled"
    );
    ensure!(
        if allow_model_override {
            available(gateway, provider_id, model)
        } else {
            selected(gateway, provider_id, model)
        },
        "selection"
    );
    let provider = api_provider(gateway, provider_id).context("provider")?;
    let keys = key_pool::order_credentials(
        &provider.relay,
        model,
        &provider.credentials,
        gateway.key_policy.mode,
        None,
        Instant::now(),
        true,
    )
    .available;
    let policy = key_pool::DispatchPolicy {
        use_registered_limits: true,
        ..Default::default()
    };
    let (key, slot) = keys
        .into_iter()
        .find_map(|key| {
            key_pool::try_acquire_for(&key.key, model, provider.key_limits(), policy, Instant::now())
                .ok()
                .map(|slot| (key, slot))
        })
        .context("unavailable")?;
    let relay = &key.relay;
    ensure!(
        relay.id == provider_id
            && !relay.api_key.is_empty()
            && relay.relay_mode == RelayMode::PureApi
            && super::accounts::relay_account_kind(relay).is_none()
            && !crate::official_login::member_uses_official_login_transport(relay),
        "target"
    );
    let base = relay.upstream_base_url.trim();
    let edit = !files.is_empty();
    let endpoint = if edit {
        crate::protocol_proxy::image_edits_url(base)
    } else {
        crate::protocol_proxy::image_generations_url(base)
    };
    let url = reqwest::Url::parse(&endpoint)?;
    ensure!(
        url == destination_with_selection(gateway, provider_id, model, edit, allow_model_override)?,
        "binding"
    );
    let raw = images::prepare_request_body_with_config(
        &serde_json::to_vec(&fields)?,
        "application/json",
        relay,
        Some(model),
        &gateway.image_config,
    );
    let actual: Value = serde_json::from_slice(&raw)?;
    ensure!(
        actual["n"] == fields["n"]
            && actual["prompt"] == fields["prompt"]
            && actual["model"] == model,
        "fields"
    );
    for name in actual.as_object().context("fields")?.keys() {
        ensure!(
            !matches!(
                name.to_ascii_lowercase().as_str(),
                "image" | "images" | "mask" | "url" | "webhook" | "callback_url" | "stream"
            ),
            "unsafe setting"
        );
    }
    let (content_type, body) = if edit {
        multipart(&actual, files)?
    } else {
        ("application/json".to_string(), raw)
    };
    let client = crate::http_client::build_for_relay(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(600)),
        relay,
    )?;
    let request = crate::relay_headers::apply_for_protocol(
        client
            .post(url.clone())
            .header("content-type", content_type)
            .body(body),
        relay,
    );
    ensure!(allowed(), "disabled");
    let path = if edit {
        "/gw/codex/v1/images/edits"
    } else {
        "/gw/codex/v1/images/generations"
    };
    let mut log = ProxyRequestLog::begin("POST", path, None, None);
    log.set_agent(&ToolId::Codex);
    log.entry.attempts = 1;
    log.entry.wire_api = if edit {
        "imageEdits"
    } else {
        "imageGenerations"
    }
    .into();
    log.entry.model = model.into();
    log.entry.upstream_model = model.into();
    log.entry.relay_id = relay.id.clone();
    log.entry.relay_name = relay.name.clone();
    if policy.blocked(&key.key, model, Instant::now()).is_some() {
        slot.cancel();
        anyhow::bail!("unavailable");
    }
    let response = request.send().await.map_err(|_| {
        log.record_error("502", "图片请求结果未知，未重试".into());
        anyhow::anyhow!("transport")
    })?;
    log.entry.status_code = response.status().as_u16();
    if !response.status().is_success() {
        log.entry.error = Some("图片上游拒绝请求，未重试".into());
    }
    let bytes = bounded(response, 120 * 1024 * 1024).await?;
    let mut result: Value = serde_json::from_slice(&bytes)?;
    let rows = result["data"].as_array_mut().context("data")?;
    ensure!(
        (1..=4).contains(&rows.len())
            && rows.len() as u64 == fields["n"].as_u64().context("count")?,
        "count"
    );
    for item in rows {
        if item["b64_json"].is_string() {
            continue;
        }
        let src = item["url"].as_str().context("missing image")?;
        if let Some(data) = inline_image_payload(src)? {
            item["b64_json"] = json!(data);
        } else {
            use base64::Engine;
            let remote = reqwest::Url::parse(src)?;
            ensure!(
                remote.origin() == url.origin()
                    && remote.username().is_empty()
                    && remote.password().is_none(),
                "external image host"
            );
            let data = bounded(client.get(remote).send().await?, 20 * 1024 * 1024).await?;
            item["b64_json"] = json!(base64::engine::general_purpose::STANDARD.encode(data));
        }
    }
    log.entry.success = true;
    log.record_usage_json(&bytes);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::store::{AgentBinding, GatewayProvider};
    use crate::settings::RelayProfile;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    fn fixture(base: &str) -> GatewaySettings {
        let mut gateway = GatewaySettings::default();
        let relay = RelayProfile {
            id: "test-api".into(),
            name: "测试 API".into(),
            relay_mode: RelayMode::PureApi,
            model: "gpt-image-2".into(),
            model_list: "gpt-image-2\nnew-image-3".into(),
            base_url: base.into(),
            upstream_base_url: base.into(),
            gateway_proxy: Some("direct".into()),
            api_key: "offline-test-only".into(),
            ..Default::default()
        };
        gateway.providers = vec![GatewayProvider::new(relay, "custom")];
        gateway.bindings.insert(
            "codex".into(),
            AgentBinding {
                enabled: true,
                ..Default::default()
            },
        );
        gateway
    }
    fn fields() -> Value {
        json!({"n":1,"model":"gpt-image-2","prompt":"fixture"})
    }
    #[test]
    fn extension_model_catalog_exposes_only_api_image_choices() {
        let gateway = fixture("https://private.example");
        let catalog = catalog(&gateway);
        assert_eq!(catalog["selection"], "");
        assert_eq!(catalog["defaultModel"], "gpt-image-2");
        assert_eq!(
            catalog["options"][1],
            json!({
                "id": "test-api/new-image-3",
                "model": "new-image-3",
                "providerId": "test-api",
                "vendorPicks": false
            })
        );
        assert!(!catalog.to_string().contains("private.example"));
        assert!(!catalog.to_string().contains("offline-test-only"));
    }

    #[tokio::test]
    async fn http_errors_and_redirects_are_never_retried() {
        for code in [307, 400, 401, 422, 429, 500, 503] {
            let server = MockServer::start().await;
            let target = format!("{}/v1/images/generations", server.uri());
            Mock::given(method("POST"))
                .and(path("/v1/images/generations"))
                .respond_with(
                    ResponseTemplate::new(code)
                        .insert_header("Location", target.as_str())
                        .set_body_json(json!({"error":{"message":"unsupported parameter"}})),
                )
                .mount(&server)
                .await;
            let result = dispatch(
                &fixture(&server.uri()),
                "test-api",
                "gpt-image-2",
                fields(),
                &[],
                || true,
            )
            .await;
            assert!(result.is_err());
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                1,
                "HTTP {code}"
            );
        }
    }
    #[tokio::test]
    async fn interrupted_response_and_malformed_data_never_repost() {
        for disconnected in [true, false] {
            let server = MockServer::start().await;
            let incoming = Mock::given(method("POST"));
            let mock = if disconnected {
                incoming.respond_with_err(|_: &wiremock::Request| {
                    std::io::Error::from(std::io::ErrorKind::ConnectionReset)
                })
            } else {
                incoming.respond_with(ResponseTemplate::new(200).set_body_string("bad data"))
            };
            mock.mount(&server).await;
            assert!(
                dispatch(
                    &fixture(&server.uri()),
                    "test-api",
                    "gpt-image-2",
                    fields(),
                    &[],
                    || true
                )
                .await
                .is_err()
            );
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }
    #[tokio::test]
    async fn policy_denials_do_not_post() {
        let server = MockServer::start().await;
        let mut gateway = fixture(&server.uri());
        assert_eq!(catalog(&gateway)["options"].as_array().unwrap().len(), 2);
        assert!(
            dispatch(&gateway, "test-api", "gpt-image-2", fields(), &[], || false)
                .await
                .is_err()
        );
        for selection in ["off", "other/gpt-image-2", "test-api/removed"] {
            gateway
                .image_models
                .insert("codex".into(), selection.into());
            assert!(
                dispatch(&gateway, "test-api", "gpt-image-2", fields(), &[], || true)
                    .await
                    .is_err()
            );
        }
        gateway
            .image_models
            .insert("codex".into(), "test-api/new-image-3".into());
        assert!(selected(&gateway, "test-api", "new-image-3"));
        gateway.codex_image_disabled = true;
        assert!(destination_with_selection(
            &gateway,
            "test-api",
            "new-image-3",
            false,
            true,
        )
        .is_err());
        assert!(
            dispatch_with_selection(
                &gateway,
                "test-api",
                "new-image-3",
                fields(),
                &[],
                true,
                || true,
            )
            .await
            .is_err()
        );
        gateway.codex_image_disabled = false;
        gateway.providers[0].enabled = false;
        assert!(
            dispatch(&gateway, "test-api", "new-image-3", fields(), &[], || true)
                .await
                .is_err()
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn extension_model_override_routes_only_to_the_selected_available_api() {
        let selected = MockServer::start().await;
        let global = MockServer::start().await;
        for server in [&selected, &global] {
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"data":[{"b64_json":"AA=="}]})),
                )
                .mount(server)
                .await;
        }
        let mut gateway = fixture(&global.uri());
        let mut alternate = gateway.providers[0].relay.clone();
        alternate.id = "alternate-api".into();
        alternate.name = "备用 API".into();
        alternate.model = "other-image".into();
        alternate.model_list = "other-image".into();
        alternate.upstream_base_url = selected.uri();
        alternate.base_url = selected.uri();
        gateway
            .providers
            .push(GatewayProvider::new(alternate, "custom"));
        gateway
            .image_models
            .insert("codex".into(), "test-api/gpt-image-2".into());
        let mut request = fields();
        request["model"] = json!("other-image");

        dispatch_with_selection(
            &gateway,
            "alternate-api",
            "other-image",
            request,
            &[],
            true,
            || true,
        )
        .await
        .unwrap();

        let selected_requests = selected.received_requests().await.unwrap();
        assert_eq!(selected_requests.len(), 1);
        assert_eq!(
            selected_requests[0].body_json::<Value>().unwrap()["model"],
            "other-image"
        );
        assert!(global.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn confirmation_tracks_endpoint_and_codex_pool_membership() {
        let mut state = fixture("https://one.example/v1");
        let model = "gpt-image-2";
        let target = destination(&state, "test-api", model, false).unwrap();
        assert_ne!(target, destination(&state, "test-api", model, true).unwrap());
        state.providers[0].relay.upstream_base_url = "https://two.example/v1".into();
        assert_ne!(target, destination(&state, "test-api", model, false).unwrap());
        state
            .bindings
            .get_mut("codex")
            .unwrap()
            .pool_exclude
            .push("test-api".into());
        assert!(destination(&state, "test-api", model, false).is_err());
        assert_eq!(catalog(&state)["options"], json!([]));
    }

    #[test]
    fn model_override_confirmation_tracks_its_selected_endpoint() {
        let mut state = fixture("https://primary.example/v1");
        let mut alternate = state.providers[0].relay.clone();
        alternate.id = "alternate-api".into();
        alternate.model = "other-image".into();
        alternate.model_list = "other-image".into();
        alternate.upstream_base_url = "https://alternate.example/v1".into();
        state
            .providers
            .push(GatewayProvider::new(alternate, "custom"));

        let target =
            destination_with_selection(&state, "alternate-api", "other-image", false, true)
                .unwrap();
        state.providers[1].relay.upstream_base_url = "https://changed.example/v1".into();
        assert_ne!(
            target,
            destination_with_selection(&state, "alternate-api", "other-image", false, true)
                .unwrap()
        );
    }

    #[test]
    fn follows_the_selected_api_model_and_rejects_ambiguous_defaults() {
        let mut gateway = fixture("https://primary.example");
        let mut alternate = gateway.providers[0].relay.clone();
        alternate.id = "alternate-api".into();
        alternate.name = "备用 API".into();
        alternate.model = "other-image".into();
        alternate.model_list = "other-image\nshared-image".into();
        alternate.upstream_base_url = "https://alternate.example".into();
        alternate.base_url = alternate.upstream_base_url.clone();
        gateway
            .providers
            .push(GatewayProvider::new(alternate, "custom"));

        assert!(selected(&gateway, "test-api", "gpt-image-2"));
        assert!(!selected(&gateway, "alternate-api", "other-image"));

        gateway
            .image_models
            .insert("codex".into(), "alternate-api/other-image".into());
        assert!(selected(&gateway, "alternate-api", "other-image"));
        assert!(!selected(&gateway, "test-api", "gpt-image-2"));

        gateway
            .image_models
            .insert("codex".into(), "other-image".into());
        assert!(selected(&gateway, "alternate-api", "other-image"));

        let mut duplicate = gateway.providers[0].relay.clone();
        duplicate.id = "third-api".into();
        duplicate.name = "第三个 API".into();
        duplicate.model = "gpt-image-2".into();
        duplicate.model_list = "gpt-image-2".into();
        gateway
            .providers
            .push(GatewayProvider::new(duplicate, "custom"));
        gateway.image_models.remove("codex");
        assert!(configured_target(&gateway).is_none());
    }

    #[test]
    fn available_requires_exact_provider_and_model_case() {
        let gateway = fixture("https://api.example");
        assert!(available(&gateway, "test-api", "gpt-image-2"));
        assert!(!available(&gateway, "TEST-API", "gpt-image-2"));
        assert!(!available(&gateway, "test-api", "GPT-IMAGE-2"));
    }

    #[tokio::test]
    async fn sends_json_and_multipart_to_distinct_endpoints() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data":[{"b64_json":"AA=="}]})),
            )
            .mount(&server)
            .await;
        let gateway = fixture(&server.uri());
        let files = [
            Upload {
                bytes: vec![1, 2],
                mime: "image/png",
                mask: false,
            },
            Upload {
                bytes: vec![3, 4],
                mime: "image/png",
                mask: true,
            },
        ];
        dispatch(&gateway, "test-api", "gpt-image-2", fields(), &[], || true)
            .await
            .unwrap();
        dispatch(
            &gateway,
            "test-api",
            "gpt-image-2",
            fields(),
            &files,
            || true,
        )
        .await
        .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].url.path(), "/v1/images/generations");
        assert_eq!(
            requests[0].body_json::<Value>().unwrap()["model"],
            "gpt-image-2"
        );
        assert_eq!(requests[1].url.path(), "/v1/images/edits");
        let multipart = String::from_utf8_lossy(&requests[1].body);
        assert!(multipart.contains("name=\"image\"") && multipart.contains("name=\"mask\""));
        for req in requests {
            assert!(
                !req.headers.contains_key("cookie")
                    && !req.headers.contains_key("chatgpt-account-id")
            );
        }
    }

    #[test]
    fn inline_image_data_urls_require_supported_matching_image_bytes() {
        use base64::Engine;

        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(8, 8)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let png = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
        assert_eq!(
            inline_image_payload(&format!("{}:{};base64,{png}", "data", "image/png")).unwrap(),
            Some(png.as_str())
        );
        assert!(
            inline_image_payload(&format!("{}:{};base64,{png}", "data", "image/svg+xml")).is_err()
        );
        assert!(inline_image_payload(&format!("{}:{};base64,!", "data", "image/png")).is_err());
        assert!(
            inline_image_payload(&format!("{}:{};base64,{png}", "data", "image/jpeg")).is_err()
        );
        assert_eq!(
            inline_image_payload("https://images.example/image.png").unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn unsupported_inline_data_url_never_triggers_a_followup_request() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data":[{"url":format!("{}:{};base64,PHN2Zz4=", "data", "image/svg+xml")}]
            })))
            .mount(&server)
            .await;

        let result = dispatch(
            &fixture(&server.uri()),
            "test-api",
            "gpt-image-2",
            fields(),
            &[],
            || true,
        )
        .await;

        assert!(result.is_err());
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
    }
}
