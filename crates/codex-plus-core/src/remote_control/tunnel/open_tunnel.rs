//! 按需使用官方 OpenTunnel 客户端。公网 TLS 在本机终止，服务端仍按设备鉴权。
//! SDK 独立保存令牌和私钥，不将身份、桥接会话或上游错误正文写入设置或诊断。

use super::{STABLE_ONLINE_SECS, State, normalize_public_url};
use opentunnel::{Client, ClientOptions, Error, Routes, State as BridgeState, Storage, protocol};
use reqwest::Url;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::{Duration, Instant};

const PROFILE: &str = "codex-plus";
const ROUTE: &str = "codex";
const BAD_API: &str = "OpenTunnel 服务地址无效，请检查 OPENTUNNEL_API 和 OPENTUNNEL_DOMAIN";
const BAD_HOST: &str = "OpenTunnel 返回的域名与隧道身份或服务域名不符";
const AUTH_ERROR: &str = "OpenTunnel 身份无效或已被撤销，请检查服务地址和本机身份";
const CERT_ERROR: &str = "OpenTunnel 证书签发或校验失败，请检查服务证书后重新开启";
const NETWORK_ERROR: &str = "OpenTunnel 连接中断，正在重连…";
const CONFIG_ERROR: &str = "OpenTunnel 初始化失败，请检查服务配置和 HTTP 或 HTTPS 代理";
const STORAGE_ERROR: &str = "OpenTunnel 本机身份读写失败，请检查文件和目录权限";

struct Endpoint {
    api: Url,
    domain: String,
}

impl Endpoint {
    fn parse(raw: Option<&str>, domain: Option<&str>) -> Result<Self, &'static str> {
        let api = Url::parse(raw.unwrap_or(protocol::api::DEFAULT_API)).map_err(|_| BAD_API)?;
        if api.scheme() != "https"
            || api.path() != "/"
            || api.query().is_some()
            || api.fragment().is_some()
            || !api.username().is_empty()
            || api.password().is_some()
        {
            return Err(BAD_API);
        }
        let host = api.host_str().ok_or(BAD_API)?;
        // 托管服务的白名单不能由环境变量扩大。自建 API 和签发域名不同时需显式指定后者。
        let domain = if host == "opentunnel.xyz" {
            host.to_owned()
        } else {
            domain.unwrap_or(host).to_ascii_lowercase()
        };
        if !domain.contains('.')
            || domain.parse::<std::net::IpAddr>().is_ok()
            || !domain.split('.').all(protocol::names::is_valid_profile)
        {
            return Err(BAD_API);
        }
        Ok(Self { api, domain })
    }

    fn storage(&self, root: &Path) -> Storage {
        // 换自建服务时不能把旧服务的令牌发往新的 API，也不能覆盖旧身份。
        let scope = Sha256::digest(self.api.as_str().as_bytes());
        Storage::at(root.join("opentunnel").join(format!("{scope:x}")))
    }

    fn public_url(&self, id: &str, hostname: &str) -> Result<String, &'static str> {
        if !protocol::names::is_valid_profile(id)
            || hostname != format!("{id}.{}", self.domain)
            || ROUTE.len() + 1 + hostname.len() > 253
        {
            return Err(BAD_HOST);
        }
        normalize_public_url(&format!("https://{ROUTE}.{hostname}")).map_err(|_| BAD_HOST)
    }
}

fn public_error(error: &Error) -> &'static str {
    match error {
        _ if error.is_transient() => NETWORK_ERROR,
        Error::Attach(code) if code == protocol::bridge::codes::CERT_NOT_READY => CERT_ERROR,
        Error::Api {
            status: 401 | 403 | 404,
            ..
        }
        | Error::Attach(_) => AUTH_ERROR,
        Error::CertificateFailed(_) | Error::Crypto(_) => CERT_ERROR,
        Error::Corrupt { .. } | Error::Io { .. } => STORAGE_ERROR,
        _ => CONFIG_ERROR,
    }
}

fn routes(port: u16) -> Routes {
    // 端口来自实际绑定的 Scope::Tunnel listener，不能取外部参数或回落到主令牌端口。
    [(ROUTE.to_owned(), format!("127.0.0.1:{port}").into())].into()
}

async fn forward(
    state: &State,
    client: &Client,
    endpoint: &Endpoint,
    port: u16,
) -> opentunnel::Result<()> {
    let identity = client.ensure(PROFILE).await?;
    let url = match endpoint.public_url(&identity.id, &identity.hostname) {
        Ok(url) => url,
        Err(message) => {
            state.set_phase("error", Some(message.into()));
            return Ok(());
        }
    };
    drop(identity);
    let mut tunnel = client.connect(PROFILE, routes(port))?;
    let mut status = tunnel.status_watch();
    // wait 只能取走一次任务句柄。取消 monitor 时 Drop 会通知 SDK 停止并关闭桥接。
    let stopped = tunnel.wait();
    tokio::pin!(stopped);
    loop {
        {
            let current = status.borrow_and_update();
            match current.state {
                BridgeState::Connected if current.session.is_some() => {
                    state.set_online(url.clone())
                }
                BridgeState::Reconnecting => {
                    state.set_phase("starting", Some(NETWORK_ERROR.into()))
                }
                _ => state.set_phase("starting", None),
            }
        }
        tokio::select! {
            result = &mut stopped => return result,
            changed = status.changed() => {
                if changed.is_err() {
                    return stopped.await;
                }
            }
        }
    }
}

async fn connect(state: &State, endpoint: Endpoint, root: &Path, port: u16) {
    let client = Client::new(ClientOptions {
        storage: Some(endpoint.storage(root)),
        api: Some(endpoint.api.clone()),
        ..Default::default()
    });
    let mut delay = 1;
    loop {
        let start = Instant::now();
        // 桥接断线、续证由 SDK 自行处理。只对建连前仍未恢复的临时 API 故障做外层退避。
        match forward(state, &client, &endpoint, port).await {
            Ok(()) => return,
            Err(error) if error.is_transient() => {
                state.set_phase("starting", Some(NETWORK_ERROR.into()))
            }
            Err(error) => {
                state.set_phase("error", Some(public_error(&error).into()));
                return;
            }
        }
        if start.elapsed() >= Duration::from_secs(STABLE_ONLINE_SECS) {
            delay = 1;
        }
        tokio::time::sleep(Duration::from_secs(delay)).await;
        delay = (delay * 2).min(30);
    }
}

pub(super) async fn run(state: &State, local_port: u16) {
    let api = std::env::var_os("OPENTUNNEL_API").map(|s| s.to_string_lossy().into_owned());
    let domain = std::env::var_os("OPENTUNNEL_DOMAIN").map(|s| s.to_string_lossy().into_owned());
    match Endpoint::parse(api.as_deref(), domain.as_deref()) {
        Ok(endpoint) => {
            connect(
                state,
                endpoint,
                &crate::paths::default_app_state_dir(),
                local_port,
            )
            .await
        }
        Err(message) => state.set_phase("error", Some(message.into())),
    }
}

#[cfg(test)]
mod tests;
