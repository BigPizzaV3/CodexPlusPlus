//! S3 兼容对象存储云同步后端（AWS S3、Cloudflare R2、MinIO、阿里云 OSS S3 兼容等）。
//!
//! 使用纯 Rust 实现的 AWS Signature Version 4（`AWS4-HMAC-SHA256`）签名，不引入重型 SDK 依赖。

use std::time::Duration;

use anyhow::{Context, bail, ensure};
use hmac::{Hmac, Mac};
use reqwest::{StatusCode, Url};
use sha2::Sha256;

use crate::http_client::proxied_client_for_url_with_redirect;

use super::{PutCondition, RemoteSnapshot};
use super::config::{DEFAULT_S3_OBJECT_NAME, DEFAULT_S3_REGION, S3Config};
use super::crypto::{hex_lower, sha256_hex};

pub const EMPTY_PAYLOAD_SHA256: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
const S3_SERVICE: &str = "s3";

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3SignInput<'a> {
    pub method: &'a str,
    pub host: &'a str,
    pub canonical_uri: &'a str,
    pub canonical_query: &'a str,
    pub payload_sha256: &'a str,
    pub region: &'a str,
    pub access_key_id: &'a str,
    pub secret_access_key: &'a str,
    /// `YYYYMMDDTHHMMSSZ` 格式的 UTC 时间戳。
    pub amz_date: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3SignedHeaders {
    pub authorization: String,
    pub amz_date: String,
    pub content_sha256: String,
    pub host: String,
    pub canonical_request: String,
    pub string_to_sign: String,
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Target {
    pub url: String,
    pub host: String,
    pub canonical_uri: String,
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(data);
    let mut out = [0u8; 32];
    out.copy_from_slice(&mac.finalize().into_bytes());
    out
}

/// 按 AWS SigV4 规范进行 URI 百分号编码（保留未保留字符 `A-Za-z0-9-_.~`）。
pub fn aws_uri_encode(input: &str, encode_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (!encode_slash && byte == b'/');
        if keep {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// 构造规范化查询字符串（编码键与值，按字典序排序并用 `&` 连接）。
pub fn build_canonical_query(params: &[(&str, &str)]) -> String {
    let mut pairs: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (aws_uri_encode(k, true), aws_uri_encode(v, true)))
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// 格式化 `OffsetDateTime` 为 AWS SigV4 的 `YYYYMMDDTHHMMSSZ` 字符串。
pub fn format_amz_date(dt: time::OffsetDateTime) -> String {
    let utc = dt.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second()
    )
}

/// 按 AWS Signature Version 4 计算 S3 请求签名头。
pub fn sign_s3_request(input: &S3SignInput<'_>) -> anyhow::Result<S3SignedHeaders> {
    sign_with_condition(input, None)
}

fn sign_with_condition(
    input: &S3SignInput<'_>,
    condition: Option<&PutCondition>,
) -> anyhow::Result<S3SignedHeaders> {
    ensure!(
        input.amz_date.len() == 16
            && input.amz_date.as_bytes().get(8) == Some(&b'T')
            && input.amz_date.ends_with('Z'),
        "x-amz-date 格式必须为 YYYYMMDDTHHMMSSZ：{}",
        input.amz_date
    );
    ensure!(!input.access_key_id.is_empty(), "S3 Access Key ID 不能为空");
    ensure!(
        !input.secret_access_key.is_empty(),
        "S3 Secret Access Key 不能为空"
    );

    let date_stamp = &input.amz_date[..8];
    let method = input.method.to_ascii_uppercase();
    let canonical_uri = if input.canonical_uri.is_empty() {
        "/"
    } else {
        input.canonical_uri
    };
    let host = input.host.trim();
    let region = if input.region.trim().is_empty() {
        DEFAULT_S3_REGION
    } else {
        input.region.trim()
    };

    let (signed_condition, canonical_condition) = match condition {
        Some(condition) => {
            let (name, value) = condition.header();
            (format!("{name};"), format!("{name}:{value}\n"))
        }
        None => (String::new(), String::new()),
    };
    let signed_headers = format!("host;{signed_condition}x-amz-content-sha256;x-amz-date");
    let canonical_headers = format!(
        "host:{host}\n{canonical_condition}x-amz-content-sha256:{}\nx-amz-date:{}\n",
        input.payload_sha256, input.amz_date
    );
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{}\n{canonical_headers}\n{signed_headers}\n{}",
        input.canonical_query, input.payload_sha256
    );

    let credential_scope = format!("{date_stamp}/{region}/{S3_SERVICE}/aws4_request");
    let hashed_request = sha256_hex(canonical_request.as_bytes());
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{credential_scope}\n{hashed_request}",
        input.amz_date
    );

    let k_secret = format!("AWS4{}", input.secret_access_key);
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, S3_SERVICE.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex_lower(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        input.access_key_id
    );

    Ok(S3SignedHeaders {
        authorization,
        amz_date: input.amz_date.to_string(),
        content_sha256: input.payload_sha256.to_string(),
        host: host.to_string(),
        canonical_request,
        string_to_sign,
        signature,
    })
}

fn object_key(config: &S3Config) -> anyhow::Result<String> {
    let prefix = config.prefix.trim().trim_matches('/');
    if prefix.is_empty() {
        return Ok(DEFAULT_S3_OBJECT_NAME.to_string());
    }
    for segment in prefix.split('/') {
        ensure!(
            !segment.is_empty() && segment != "." && segment != "..",
            "S3 对象前缀不合法：{prefix}"
        );
    }
    Ok(format!("{prefix}/{DEFAULT_S3_OBJECT_NAME}"))
}

fn encode_uri_segments(segments: &[&str]) -> String {
    if segments.is_empty() {
        return "/".to_string();
    }
    let encoded: Vec<String> = segments
        .iter()
        .map(|segment| aws_uri_encode(segment, true))
        .collect();
    format!("/{}", encoded.join("/"))
}

fn is_valid_s3_bucket(bucket: &str) -> bool {
    (3..=63).contains(&bucket.len())
        && !bucket.starts_with('.')
        && !bucket.ends_with('.')
        && !bucket.starts_with('-')
        && !bucket.ends_with('-')
        && !bucket.contains("..")
        && bucket
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-'))
}

/// 根据 `force_path_style` 构造 S3 请求的目标 URL、Host 头与规范 URI。
pub fn resolve_s3_target(config: &S3Config, key: Option<&str>) -> anyhow::Result<S3Target> {
    let endpoint_raw = config.endpoint.trim();
    ensure!(!endpoint_raw.is_empty(), "S3 Endpoint 不能为空");
    let bucket = config.bucket.trim();
    ensure!(!bucket.is_empty(), "S3 Bucket 不能为空");
    ensure!(
        is_valid_s3_bucket(bucket),
        "S3 Bucket 名称不合法：{bucket}"
    );

    let parsed = Url::parse(endpoint_raw)
        .with_context(|| format!("S3 Endpoint 无效：{endpoint_raw}"))?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "S3 Endpoint 仅支持 http 或 https 协议"
    );
    ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "S3 Endpoint 不允许包含用户信息"
    );
    ensure!(
        parsed.query().is_none() && parsed.fragment().is_none(),
        "S3 Endpoint 不允许包含查询参数或片段"
    );
    let endpoint_host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("S3 Endpoint 缺少主机名：{endpoint_raw}"))?;
    let port = parsed.port();

    let mut base_segments: Vec<&str> = parsed
        .path()
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();

    let (expected_host, host, canonical_uri) = if config.force_path_style {
        let host = match port {
            Some(p) => format!("{endpoint_host}:{p}"),
            None => endpoint_host.to_string(),
        };
        base_segments.push(bucket);
        if let Some(key) = key {
            for seg in key.trim_matches('/').split('/').filter(|s| !s.is_empty()) {
                base_segments.push(seg);
            }
        }
        (
            endpoint_host.to_string(),
            host,
            encode_uri_segments(&base_segments),
        )
    } else {
        let virtual_host = format!("{bucket}.{endpoint_host}");
        let host = match port {
            Some(p) => format!("{virtual_host}:{p}"),
            None => virtual_host.clone(),
        };
        if let Some(key) = key {
            for seg in key.trim_matches('/').split('/').filter(|s| !s.is_empty()) {
                base_segments.push(seg);
            }
        }
        (virtual_host, host, encode_uri_segments(&base_segments))
    };

    let url = format!("{}://{}{}", parsed.scheme(), host, canonical_uri);
    let verified = Url::parse(&url)
        .with_context(|| format!("构造的 S3 目标 URL 无效：{url}"))?;
    ensure!(
        verified.host_str() == Some(expected_host.as_str())
            && verified.port() == port
            && verified.username().is_empty()
            && verified.password().is_none()
            && verified.query().is_none()
            && verified.fragment().is_none(),
        "S3 目标 URL 校验失败"
    );
    Ok(S3Target {
        url,
        host,
        canonical_uri,
    })
}

fn build_client(url: &str) -> anyhow::Result<reqwest::Client> {
    proxied_client_for_url_with_redirect(
        "",
        url,
        CONNECT_TIMEOUT,
        TOTAL_TIMEOUT,
        reqwest::redirect::Policy::none(),
    )
    .context("创建 S3 HTTP 客户端失败")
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

/// 测试 S3 连通性与 Bucket 权限（优先 `HEAD /{bucket}`，不支持时回退 `GET ?list-type=2&max-keys=1`）。
pub async fn test_connection(config: &S3Config) -> anyhow::Result<String> {
    let target = resolve_s3_target(config, None)?;
    let client = build_client(&target.url)?;
    let amz_date = format_amz_date(time::OffsetDateTime::now_utc());

    let signed_head = sign_s3_request(&S3SignInput {
        method: "HEAD",
        host: &target.host,
        canonical_uri: &target.canonical_uri,
        canonical_query: "",
        payload_sha256: EMPTY_PAYLOAD_SHA256,
        region: &config.region,
        access_key_id: config.access_key_id.trim(),
        secret_access_key: config.secret_access_key.trim(),
        amz_date: &amz_date,
    })?;

    let response = client
        .head(&target.url)
        .header("x-amz-date", &signed_head.amz_date)
        .header("x-amz-content-sha256", &signed_head.content_sha256)
        .header("Authorization", &signed_head.authorization)
        .send()
        .await
        .with_context(|| format!("连接 S3 服务失败：{}", target.url))?;

    let status = response.status();
    if status.is_success() {
        return Ok(format!("S3 连接成功（HTTP {}）", status.as_u16()));
    }
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        bail!(
            "S3 鉴权失败（HTTP {}），请检查 Access Key、Secret Key、Region 与 Bucket 权限",
            status.as_u16()
        );
    }
    if status == StatusCode::NOT_FOUND {
        bail!("S3 存储桶不存在（HTTP 404），请检查 Bucket 名称与 Endpoint");
    }
    if status == StatusCode::METHOD_NOT_ALLOWED || status == StatusCode::NOT_IMPLEMENTED {
        let query = build_canonical_query(&[("list-type", "2"), ("max-keys", "1")]);
        let signed_get = sign_s3_request(&S3SignInput {
            method: "GET",
            host: &target.host,
            canonical_uri: &target.canonical_uri,
            canonical_query: &query,
            payload_sha256: EMPTY_PAYLOAD_SHA256,
            region: &config.region,
            access_key_id: config.access_key_id.trim(),
            secret_access_key: config.secret_access_key.trim(),
            amz_date: &amz_date,
        })?;
        let list_url = format!("{}?{}", target.url, query);
        let fallback = client
            .get(&list_url)
            .header("x-amz-date", &signed_get.amz_date)
            .header("x-amz-content-sha256", &signed_get.content_sha256)
            .header("Authorization", &signed_get.authorization)
            .send()
            .await
            .with_context(|| format!("S3 列表探测失败：{list_url}"))?;
        let fb_status = fallback.status();
        if fb_status.is_success() {
            return Ok(format!("S3 连接成功（HTTP {}）", fb_status.as_u16()));
        }
        if fb_status == StatusCode::UNAUTHORIZED || fb_status == StatusCode::FORBIDDEN {
            bail!(
                "S3 鉴权失败（HTTP {}），请检查 Access Key、Secret Key、Region 与 Bucket 权限",
                fb_status.as_u16()
            );
        }
        let detail = format_error_body(fallback).await;
        bail!("S3 连接失败（HTTP {}）{detail}", fb_status.as_u16());
    }

    let detail = format_error_body(response).await;
    bail!("S3 连接失败（HTTP {}）{detail}", status.as_u16());
}

/// 上传加密快照字节到 S3 目标对象。
pub(super) async fn put_bytes(
    config: &S3Config,
    bytes: &[u8],
    condition: &PutCondition,
) -> anyhow::Result<()> {
    let (name, value) = condition.header();
    let key = object_key(config)?;
    let target = resolve_s3_target(config, Some(&key))?;
    let client = build_client(&target.url)?;
    let payload_sha256 = sha256_hex(bytes);
    let amz_date = format_amz_date(time::OffsetDateTime::now_utc());

    let signed = sign_with_condition(
        &S3SignInput {
            method: "PUT",
            host: &target.host,
            canonical_uri: &target.canonical_uri,
            canonical_query: "",
            payload_sha256: &payload_sha256,
            region: &config.region,
            access_key_id: config.access_key_id.trim(),
            secret_access_key: config.secret_access_key.trim(),
            amz_date: &amz_date,
        },
        Some(condition),
    )?;

    let response = client
        .put(&target.url)
        .header(name, value)
        .header("Content-Type", "application/json; charset=utf-8")
        .header("x-amz-date", &signed.amz_date)
        .header("x-amz-content-sha256", &signed.content_sha256)
        .header("Authorization", &signed.authorization)
        .body(bytes.to_vec())
        .send()
        .await
        .with_context(|| format!("上传云同步数据到 S3 失败：{}", target.url))?;

    let status = response.status();
    PutCondition::check_response(status)?;
    if matches!(status.as_u16(), 200 | 201 | 204) {
        return Ok(());
    }
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        bail!(
            "S3 鉴权失败（HTTP {}），请检查 Access Key、Secret Key、Region 与 Bucket 权限",
            status.as_u16()
        );
    }
    let detail = format_error_body(response).await;
    bail!("S3 上传失败（HTTP {}）{detail}", status.as_u16());
}

/// 从 S3 下载加密快照字节；对象不存在（404）时返回 `Ok(None)`。
pub async fn get_bytes(config: &S3Config) -> anyhow::Result<Option<Vec<u8>>> {
    Ok(get_snapshot(config).await?.map(|snapshot| snapshot.bytes))
}

pub(super) async fn get_snapshot(config: &S3Config) -> anyhow::Result<Option<RemoteSnapshot>> {
    let key = object_key(config)?;
    let target = resolve_s3_target(config, Some(&key))?;
    let client = build_client(&target.url)?;
    let amz_date = format_amz_date(time::OffsetDateTime::now_utc());

    let signed = sign_s3_request(&S3SignInput {
        method: "GET",
        host: &target.host,
        canonical_uri: &target.canonical_uri,
        canonical_query: "",
        payload_sha256: EMPTY_PAYLOAD_SHA256,
        region: &config.region,
        access_key_id: config.access_key_id.trim(),
        secret_access_key: config.secret_access_key.trim(),
        amz_date: &amz_date,
    })?;

    let response = client
        .get(&target.url)
        .header("x-amz-date", &signed.amz_date)
        .header("x-amz-content-sha256", &signed.content_sha256)
        .header("Authorization", &signed.authorization)
        .send()
        .await
        .with_context(|| format!("从 S3 下载云同步数据失败：{}", target.url))?;

    let status = response.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        bail!(
            "S3 鉴权失败（HTTP {}），请检查 Access Key、Secret Key、Region 与 Bucket 权限",
            status.as_u16()
        );
    }
    if !status.is_success() {
        let detail = format_error_body(response).await;
        bail!("S3 下载失败（HTTP {}）{detail}", status.as_u16());
    }

    Ok(Some(RemoteSnapshot::read(response).await?))
}
