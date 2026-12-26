//! 绑定的是用户选定的供应商和站点。每次建连重读 Key，不继承当前会话的 ChatGPT 身份。
use std::path::Path;
use std::time::Instant;

use reqwest::{Client, Url, header::HeaderMap};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{Error, Result, protocol};
use crate::gateway::{
    codex_link, credentials, key_pool,
    store::{CLIENT_TOKEN_PREFIX, GatewayProvider, GatewayStore, KeyRotationMode},
};
use crate::settings::RelayMode;

pub(super) const UNAVAILABLE: Error = Error(409, "provider_unavailable");
const BUSY: Error = Error(429, "key_unavailable");

#[derive(Clone, Serialize)]
pub struct ProviderView {
    pub id: String,
    pub name: String,
    pub origin: String,
}

pub(super) struct Provider {
    pub view: ProviderView,
    base: Url,
    provider: GatewayProvider,
    rotation: KeyRotationMode,
}

pub(super) fn list(path: &Path) -> Result<Vec<Provider>> {
    let gateway = GatewayStore::at(path).load().map_err(|_| UNAVAILABLE)?;
    let mut providers = gateway.providers;
    // 通常直连供应商已有共享引用。独立直连副本不会同步，只在本次读取时补上。
    if let Some(direct) = codex_link::codex_profiles_for(path) {
        providers.extend(
            direct
                .iter()
                .filter(|r| r.direct_only)
                .map(|r| {
                    // 直连副本可能与刚注销的共享引用同名，两者的 Key 和限额各自独立。
                    let mut relay = r.clone();
                    relay.gateway_key_scope = Some(format!("direct:{}", r.id));
                    GatewayProvider::new(relay, "direct-only")
                }),
        );
    }
    Ok(providers
        .into_iter()
        .filter_map(|p| Provider::new(p, gateway.key_policy.mode))
        .collect())
}

pub(super) fn find(path: &Path, id: &str) -> Result<Provider> {
    let mut matching = list(path)?.into_iter().filter(|p| p.view.id == id);
    let provider = matching.next().ok_or(UNAVAILABLE)?;
    if matching.next().is_some() {
        return Err(UNAVAILABLE);
    }
    Ok(provider)
}

impl Provider {
    pub(super) fn new(provider: GatewayProvider, rotation: KeyRotationMode) -> Option<Self> {
        let relay = &provider.relay;
        if !provider.enabled
            || relay.uses_no_auth()
            || relay.id.is_empty()
            || relay.id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
            || relay.relay_mode == RelayMode::Aggregate
            || (relay.relay_mode == RelayMode::Official && !relay.official_mix_api_key)
            || relay.api_key.trim().is_empty()
            || relay.api_key.trim().starts_with(CLIENT_TOKEN_PREFIX)
            || !relay.accounts.is_empty()
            || !relay.account_id.is_empty()
            || credentials::login_kind(relay).is_some()
        {
            return None;
        }
        let base = protocol::parse_base(&relay.base_url)?;
        // 供应商改站点或换挂载路径后要求重新选择，不把完整 URL（可能带私有路径）传给界面。
        let mut hash = Sha256::new();
        hash.update(if relay.direct_only { b"direct" } else { b"shared" });
        hash.update(relay.id.as_bytes());
        hash.update([0]);
        hash.update(base.as_str());
        let view = ProviderView {
            id: format!("{:x}", hash.finalize()),
            name: if relay.name.is_empty() {
                relay.id.clone()
            } else {
                relay.name.clone()
            },
            origin: base.origin().ascii_serialization(),
        };
        Some(Self {
            view,
            base,
            provider,
            rotation,
        })
    }

    pub(super) fn open(self, protocol: protocol::Protocol) -> Result<Upstream> {
        let signal_path = protocol.upstream_path(&self.base);
        let root = protocol.root(self.base);
        let provider = self.provider;
        let now = Instant::now();
        let order = key_pool::order_credentials(
            &provider.relay,
            "skydive",
            &provider.credentials,
            self.rotation,
            None,
            now,
            true,
        );
        let (mut relay, slot) = order
            .available
            .into_iter()
            .find_map(|candidate| {
                let key = candidate.relay.api_key.trim();
                if key.is_empty() || key.starts_with(CLIENT_TOKEN_PREFIX) {
                    return None;
                }
                key_pool::try_acquire(&candidate.key, provider.key_limits(), now)
                    .map(|slot| (candidate.relay, slot))
            })
            .ok_or(BUSY)?;

        // 请求体类型和 WS 握手头由接入器生成。只带供应商自己设置的认证与业务头。
        relay.custom_headers.retain(|header| {
            let name = header.key.trim().to_ascii_lowercase();
            !name.starts_with("sec-websocket-")
                && !name.starts_with("content-")
                && !matches!(name.as_str(), "accept" | "origin" | "cookie" | "proxy-authorization")
        });
        let client = crate::http_client::relay_client_with_redirect(
            "CodexPlusPlus-Skydive",
            &relay,
            reqwest::redirect::Policy::none(),
        )
        .map_err(|_| UNAVAILABLE)?;
        let request = crate::relay_headers::apply(client.post(root.clone()), &relay)
            .build()
            .map_err(|_| UNAVAILABLE)?;
        Ok(Upstream {
            signal_path,
            client,
            root,
            headers: request.headers().clone(),
            _slot: slot,
        })
    }
}

/// RawRoute 的创建、控制和挂断必须用同一个凭据、代理和站点。
pub(super) struct Upstream {
    pub(super) signal_path: &'static str,
    client: Client,
    root: Url,
    headers: HeaderMap,
    _slot: key_pool::KeySlot,
}

impl Upstream {
    pub(super) fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, protocol::endpoint(&self.root, path))
            .headers(self.headers.clone())
    }
}
