//! WebDAV 云同步后端（支持坚果云、Nextcloud、OwnCloud 等标准 WebDAV 服务）。

use std::time::Duration;

use anyhow::{Context, bail, ensure};
use reqwest::{Method, RequestBuilder, StatusCode, Url};

use crate::http_client::proxied_client_for_url_with_redirect;

use super::{PutCondition, RemoteSnapshot};
use super::config::{DEFAULT_WEBDAV_REMOTE_PATH, WebDavConfig};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(60);

fn build_client(url: &str) -> anyhow::Result<reqwest::Client> {
    proxied_client_for_url_with_redirect(
        "",
        url,
        CONNECT_TIMEOUT,
        TOTAL_TIMEOUT,
        reqwest::redirect::Policy::none(),
    )
    .context("创建 WebDAV HTTP 客户端失败")
}

fn parse_base_url(raw: &str) -> anyhow::Result<Url> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "WebDAV 服务地址不能为空");
    let url = Url::parse(trimmed).with_context(|| format!("WebDAV 服务地址无效：{trimmed}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "WebDAV 服务地址仅支持 http 或 https 协议"
    );
    Ok(url)
}

fn parse_remote_segments(raw_path: &str) -> anyhow::Result<Vec<String>> {
    let effective = raw_path.trim().trim_matches('/');
    let effective = if effective.is_empty() {
        DEFAULT_WEBDAV_REMOTE_PATH
    } else {
        effective
    };
    let mut segments = Vec::new();
    for segment in effective.split('/') {
        if segment.is_empty() {
            continue;
        }
        ensure!(
            segment != "." && segment != "..",
            "WebDAV 远端路径不能包含相对目录段：{effective}"
        );
        segments.push(segment.to_string());
    }
    ensure!(!segments.is_empty(), "WebDAV 远端文件路径不能为空");
    Ok(segments)
}

fn join_url_segments(base: &Url, segments: &[String]) -> anyhow::Result<Url> {
    let mut url = base.clone();
    {
        let mut path_segments = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("WebDAV 服务地址不支持拼接路径：{}", base))?;
        path_segments.pop_if_empty();
        for segment in segments {
            path_segments.push(segment);
        }
    }
    Ok(url)
}

fn apply_auth(req: RequestBuilder, config: &WebDavConfig) -> RequestBuilder {
    if !config.username.is_empty() || !config.password.is_empty() {
        req.basic_auth(&config.username, Some(&config.password))
    } else {
        req
    }
}

async fn format_error_body(response: reqwest::Response) -> String {
    let mut response = response;
    let text = crate::protocol_proxy::read_truncated_upstream_body(
        &mut response,
        64 * 1024,
        None,
    )
    .await
    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    .unwrap_or_default();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        let preview: String = trimmed.chars().take(200).collect();
        format!("：{preview}")
    }
}

/// 逐级发送 `MKCOL` 确保远端父目录存在；已存在（405 / 409）视为成功。
pub async fn ensure_parent_dirs(
    client: &reqwest::Client,
    config: &WebDavConfig,
) -> anyhow::Result<()> {
    let base = parse_base_url(&config.url)?;
    let segments = parse_remote_segments(&config.remote_path)?;
    if segments.len() <= 1 {
        return Ok(());
    }
    let mkcol = Method::from_bytes(b"MKCOL").expect("MKCOL 是合法的 HTTP 方法名");

    for depth in 1..segments.len() {
        let dir_url = join_url_segments(&base, &segments[..depth])?;
        let response = apply_auth(client.request(mkcol.clone(), dir_url.clone()), config)
            .send()
            .await
            .with_context(|| format!("WebDAV 创建目录失败：{}", dir_url))?;
        let status = response.status();
        if status.is_success()
            || status == StatusCode::METHOD_NOT_ALLOWED
            || status == StatusCode::CONFLICT
        {
            continue;
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            bail!("WebDAV 鉴权失败（HTTP {}），请检查用户名与应用密码", status.as_u16());
        }
        let detail = format_error_body(response).await;
        bail!(
            "WebDAV 创建目录 {} 失败（HTTP {}）{detail}",
            dir_url,
            status.as_u16()
        );
    }
    Ok(())
}

/// 测试 WebDAV 连通性与鉴权（优先 `PROPFIND Depth: 0`，不支持时回退 `OPTIONS`）。
pub async fn test_connection(config: &WebDavConfig) -> anyhow::Result<String> {
    let base = parse_base_url(&config.url)?;
    let client = build_client(base.as_str())?;
    let propfind = Method::from_bytes(b"PROPFIND").expect("PROPFIND 是合法的 HTTP 方法名");

    let response = apply_auth(
        client
            .request(propfind, base.clone())
            .header("Depth", "0"),
        config,
    )
    .send()
    .await
    .with_context(|| format!("连接 WebDAV 服务失败：{}", base))?;

    let status = response.status();
    if status.is_success() {
        return Ok(format!("WebDAV 连接成功（HTTP {}）", status.as_u16()));
    }
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        bail!("WebDAV 鉴权失败（HTTP {}），请检查用户名与应用密码", status.as_u16());
    }
    if status == StatusCode::METHOD_NOT_ALLOWED || status == StatusCode::NOT_IMPLEMENTED {
        let fallback = apply_auth(client.request(Method::OPTIONS, base.clone()), config)
            .send()
            .await
            .with_context(|| format!("WebDAV OPTIONS 探测失败：{}", base))?;
        let fallback_status = fallback.status();
        if fallback_status.is_success() {
            return Ok(format!("WebDAV 连接成功（HTTP {}）", fallback_status.as_u16()));
        }
        if fallback_status == StatusCode::UNAUTHORIZED || fallback_status == StatusCode::FORBIDDEN {
            bail!(
                "WebDAV 鉴权失败（HTTP {}），请检查用户名与应用密码",
                fallback_status.as_u16()
            );
        }
        let detail = format_error_body(fallback).await;
        bail!(
            "WebDAV 连接失败（HTTP {}）{detail}",
            fallback_status.as_u16()
        );
    }

    let detail = format_error_body(response).await;
    bail!("WebDAV 连接失败（HTTP {}）{detail}", status.as_u16());
}

/// 上传加密快照字节到 WebDAV 目标路径。
pub(super) async fn put_bytes(
    config: &WebDavConfig,
    bytes: &[u8],
    condition: &PutCondition,
) -> anyhow::Result<()> {
    let (name, value) = condition.header();
    let base = parse_base_url(&config.url)?;
    let segments = parse_remote_segments(&config.remote_path)?;
    let target_url = join_url_segments(&base, &segments)?;
    let client = build_client(target_url.as_str())?;

    if matches!(condition, PutCondition::Create) {
        ensure_parent_dirs(&client, config).await?;
    }

    let response = apply_auth(
        client
            .put(target_url.clone())
            .header(name, value)
            .header("Content-Type", "application/json; charset=utf-8")
            .body(bytes.to_vec()),
        config,
    )
    .send()
    .await
    .with_context(|| format!("上传云同步数据到 WebDAV 失败：{}", target_url))?;

    let status = response.status();
    PutCondition::check_response(status)?;
    if matches!(status.as_u16(), 200 | 201 | 204) {
        return Ok(());
    }
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        bail!("WebDAV 鉴权失败（HTTP {}），请检查用户名与应用密码", status.as_u16());
    }
    let detail = format_error_body(response).await;
    bail!(
        "WebDAV 上传失败（HTTP {}）{detail}",
        status.as_u16()
    );
}

/// 从 WebDAV 下载加密快照字节；远端不存在（404）时返回 `Ok(None)`。
pub async fn get_bytes(config: &WebDavConfig) -> anyhow::Result<Option<Vec<u8>>> {
    Ok(get_snapshot(config).await?.map(|snapshot| snapshot.bytes))
}

pub(super) async fn get_snapshot(config: &WebDavConfig) -> anyhow::Result<Option<RemoteSnapshot>> {
    let base = parse_base_url(&config.url)?;
    let segments = parse_remote_segments(&config.remote_path)?;
    let target_url = join_url_segments(&base, &segments)?;
    let client = build_client(target_url.as_str())?;

    let response = apply_auth(client.get(target_url.clone()), config)
        .send()
        .await
        .with_context(|| format!("从 WebDAV 下载云同步数据失败：{}", target_url))?;

    let status = response.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        bail!("WebDAV 鉴权失败（HTTP {}），请检查用户名与应用密码", status.as_u16());
    }
    if !status.is_success() {
        let detail = format_error_body(response).await;
        bail!(
            "WebDAV 下载失败（HTTP {}）{detail}",
            status.as_u16()
        );
    }

    Ok(Some(RemoteSnapshot::read(response).await?))
}
