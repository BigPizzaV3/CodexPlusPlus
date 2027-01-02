use anyhow::Context;

/// 读取外部 HTTP 响应体，并在声明长度或实际分块超过上限时立即拒绝。
/// 需要把响应解析成 JSON 或文本的控制面请求统一使用这个函数，避免
/// `reqwest::Response::json/text/bytes` 在异常上游响应下无界分配内存。
pub(crate) async fn read_response_bytes_limited(
    mut response: reqwest::Response,
    limit: usize,
) -> anyhow::Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        anyhow::bail!("HTTP 响应体超过 {limit} 字节限制");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > limit {
            anyhow::bail!("HTTP 响应体超过 {limit} 字节限制");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(crate) async fn read_response_text_limited(
    response: reqwest::Response,
    limit: usize,
) -> anyhow::Result<String> {
    Ok(String::from_utf8_lossy(&read_response_bytes_limited(response, limit).await?).into_owned())
}

pub(crate) async fn read_response_json_limited(
    response: reqwest::Response,
    limit: usize,
) -> anyhow::Result<serde_json::Value> {
    Ok(serde_json::from_slice(&read_response_bytes_limited(response, limit).await?)?)
}

pub(crate) fn apply_configured_ca_certificate(
    mut builder: reqwest::ClientBuilder,
) -> anyhow::Result<reqwest::ClientBuilder> {
    let Some(value) = std::env::var_os("CODEX_CA_CERTIFICATE") else {
        return Ok(builder);
    };
    let value = value.to_string_lossy().trim().to_string();
    if value.is_empty() {
        return Ok(builder);
    }
    let pem = if value.contains("BEGIN CERTIFICATE") {
        value.into_bytes()
    } else {
        std::fs::read(&value).with_context(|| {
            format!("读取 CODEX_CA_CERTIFICATE 指定的证书文件失败：{value}")
        })?
    };
    let certificate = reqwest::Certificate::from_pem(&pem)
        .context("CODEX_CA_CERTIFICATE 不是有效的 PEM 证书")?;
    builder = builder.add_root_certificate(certificate);
    Ok(builder)
}

/// 建 client 时实际用哪种代理。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ProxyChoice {
    /// 供应商设成直连：系统代理、PAC 和代理环境变量一律不用（#2760）。
    Direct,
    /// 把代理排除表也放进缓存键，Windows 只改 ProxyOverride 时不能复用旧规则。
    Explicit { url: String, no_proxy: String },
    /// 都没有：交给 reqwest 默认的系统代理处理。
    Auto,
}

fn resolve_proxy_choice(proxy_override: Option<&str>, target_url: Option<&str>) -> ProxyChoice {
    resolve_proxy_choice_with_global(
        proxy_override,
        target_url,
        crate::settings::configured_network_proxy(),
        |target_url| match target_url {
            // 已知目标地址时按 URL 求值，Windows PAC / 自动检测代理才能生效（#1329）
            Some(url) => crate::proxy::detect_system_proxy_for_url(url),
            None => crate::proxy::detect_system_proxy(),
        },
    )
}

/// `system_proxy` 拿到的是调用方给的目标地址：有地址时求的是这个地址该走的系统代理。
fn resolve_proxy_choice_with_global(
    proxy_override: Option<&str>,
    target_url: Option<&str>,
    global: crate::settings::EffectiveNetworkProxy,
    system_proxy: impl FnOnce(Option<&str>) -> Option<String>,
) -> ProxyChoice {
    let proxy_override = proxy_override.map(str::trim).filter(|value| !value.is_empty());
    // 用户明确设置的代理优先；本机目标只跳过系统代理，不能被全局直连额外吞掉。
    if let Some(url) = proxy_override {
        if crate::relay_proxy::is_direct_proxy(url) {
            return ProxyChoice::Direct;
        }
        return ProxyChoice::Explicit { url: url.to_string(), no_proxy: relay_no_proxy(false) };
    }
    match global {
        crate::settings::EffectiveNetworkProxy::Direct => return ProxyChoice::Direct,
        crate::settings::EffectiveNetworkProxy::Explicit { url, no_proxy } => {
            return ProxyChoice::Explicit {
                url,
                no_proxy: relay_no_proxy_from_configured(&no_proxy),
            };
        }
        crate::settings::EffectiveNetworkProxy::System => {}
    }
    // 只设置 HTTP_PROXY 时，Auto 仍会让 reqwest 把本机请求送进代理（#3220）。
    if target_url.is_some_and(crate::ssh_remote_loopback::is_loopback_base_url) {
        return ProxyChoice::Direct;
    }
    if let Some(url) = system_proxy(target_url) {
        if crate::relay_proxy::is_direct_proxy(&url) {
            return ProxyChoice::Direct;
        }
        return ProxyChoice::Explicit { url, no_proxy: relay_no_proxy(true) };
    }
    ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.trim().is_empty()))
        .map_or(ProxyChoice::Auto, |url| ProxyChoice::Explicit {
            url,
            no_proxy: relay_no_proxy(false),
        })
}

pub(crate) fn relay_no_proxy_from_configured(configured: &str) -> String {
    let value = crate::proxy::codex_launch_no_proxy_from(configured, None);
    format!("{value},127.0.0.0/8")
}

/// 除 UA 与代理外的 client 构建参数。
#[derive(Default)]
struct ClientOptions {
    connect_timeout: Option<std::time::Duration>,
    total_timeout: Option<std::time::Duration>,
    redirect: Option<reqwest::redirect::Policy>,
    pool_idle_timeout: Option<std::time::Duration>,
}

/// 手动把系统代理交给 reqwest 会关闭其自动排除规则。Windows 需要和启动的
/// Codex 一样继承 ProxyOverride；独立代理仍只遵守 NO_PROXY 和回环排除（#3220）。
fn relay_no_proxy(system: bool) -> String {
    crate::relay_proxy::proxy_exclusions("", system)
}

fn build_client_with_proxy_choice(
    user_agent: &str,
    proxy: &ProxyChoice,
    options: ClientOptions,
) -> anyhow::Result<reqwest::Client> {
    let ua = if user_agent.trim().is_empty() {
        format!("CodexPlusPlus/{}", env!("CARGO_PKG_VERSION"))
    } else {
        user_agent.trim().to_string()
    };
    let mut builder = reqwest::Client::builder().user_agent(ua);
    if let Some(timeout) = options.connect_timeout {
        builder = builder.connect_timeout(timeout);
    }
    if let Some(timeout) = options.total_timeout {
        builder = builder.timeout(timeout);
    }
    if let Some(policy) = options.redirect {
        builder = builder.redirect(policy);
    }
    if let Some(timeout) = options.pool_idle_timeout {
        builder = builder.pool_idle_timeout(timeout);
    }
    finish_client(builder, proxy)
}

fn finish_client(
    mut builder: reqwest::ClientBuilder,
    proxy: &ProxyChoice,
) -> anyhow::Result<reqwest::Client> {
    #[cfg(test)]
    if let Ok((host, address)) = tests::TEST_DNS.try_with(|mapping| *mapping) {
        builder = builder.resolve(host, address);
    }
    match proxy {
        ProxyChoice::Direct => builder = builder.no_proxy(),
        ProxyChoice::Explicit { url, no_proxy } => {
            builder = builder.proxy(
                reqwest::Proxy::all(url.as_str())?.no_proxy(reqwest::NoProxy::from_string(no_proxy)),
            );
        }
        ProxyChoice::Auto => {}
    }
    Ok(apply_configured_ca_certificate(builder)?.build()?)
}

fn build_proxied_client_with_timeouts(
    user_agent: &str,
    proxy_override: Option<&str>,
    target_url: Option<&str>,
    connect_timeout: Option<std::time::Duration>,
    total_timeout: Option<std::time::Duration>,
    redirect: Option<reqwest::redirect::Policy>,
) -> anyhow::Result<reqwest::Client> {
    build_client_with_proxy_choice(
        user_agent,
        &resolve_proxy_choice(proxy_override, target_url),
        ClientOptions {
            connect_timeout,
            total_timeout,
            redirect,
            pool_idle_timeout: None,
        },
    )
}

/// 把调用方已配置的 builder 交给公共代理策略，用于仍需自定义 UA、超时或重定向
/// 的 Codex++ 自有出站请求。
pub(crate) fn finish_proxied_client(
    builder: reqwest::ClientBuilder,
    target_url: Option<&str>,
) -> anyhow::Result<reqwest::Client> {
    finish_client(builder, &resolve_proxy_choice(None, target_url))
}

/// 端点档案继承环境排除项；未接线时完整沿用公共代理策略。
pub(crate) fn finish_client_with_proxy_override(
    builder: reqwest::ClientBuilder,
    target_url: Option<&str>,
    proxy_override: Option<crate::settings::EffectiveNetworkProxy>,
) -> anyhow::Result<reqwest::Client> {
    use crate::settings::EffectiveNetworkProxy;
    let proxy = match proxy_override {
        Some(EffectiveNetworkProxy::Direct) => ProxyChoice::Direct,
        Some(EffectiveNetworkProxy::Explicit { url, no_proxy }) => ProxyChoice::Explicit {
            url,
            no_proxy: crate::relay_proxy::proxy_exclusions(&no_proxy, false),
        },
        None | Some(EffectiveNetworkProxy::System) => return finish_proxied_client(builder, target_url),
    };
    finish_client(builder, &proxy)
}

/// 转发上游用的 client 最多缓存几个（按 UA × 代理 × 环境区分，一般只有个位数）。
const RELAY_CLIENT_CACHE_LIMIT: usize = 32;
/// 缓存 client 里空闲连接最多留多久。比 reqwest 默认的 90 秒短：一轮对话里相邻请求
/// 通常只隔几秒，30 秒足够复用；空闲更久的连接可能已被中转 / NAT 悄悄断开，不再拿来用。
const RELAY_CLIENT_POOL_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 决定 client 行为的全部输入。任何一项变了就是另一个 client，旧的自然不再被取到。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RelayClientKey {
    user_agent: String,
    /// 按目标上游求得的代理（Windows PAC 下不同上游可能不同，#3220）。按结果而不是按上游区分：
    /// 求得同一个代理的上游共用一个 client（连接池本来就按目标主机分），求得不同的各用各的。
    proxy: ProxyChoice,
    connect_timeout: Option<std::time::Duration>,
    /// 影响 reqwest 代理行为的环境变量：显式代理时的 NO_PROXY，`Auto` 时 reqwest 自己读的 HTTP_PROXY。
    proxy_env: [Option<String>; 4],
    /// CODEX_CA_CERTIFICATE 的值；是文件路径时再带上文件大小和修改时间，证书换了能感知。
    ca_certificate: Option<(String, Option<(u64, std::time::SystemTime)>)>,
    /// 当前所在的 tokio 运行时。连接池里的连接由建立它的运行时驱动，那个运行时结束后
    /// （常驻 helper 换端口重启、临时运行时用完）再复用就会报 `dispatch task is gone`；
    /// 按运行时分开缓存，每个运行时只复用自己建的连接。不在运行时里调用时为 None。
    runtime: Option<tokio::runtime::Id>,
}

impl RelayClientKey {
    fn current(
        user_agent: &str,
        proxy: ProxyChoice,
        connect_timeout: Option<std::time::Duration>,
    ) -> Self {
        let proxy_env = ["NO_PROXY", "no_proxy", "HTTP_PROXY", "http_proxy"]
            .map(|name| std::env::var(name).ok());
        let ca_certificate = std::env::var_os("CODEX_CA_CERTIFICATE")
            .map(|value| value.to_string_lossy().trim().to_string())
            .filter(|value| !value.is_empty())
            .map(|value| {
                let file = (!value.contains("BEGIN CERTIFICATE"))
                    .then(|| std::fs::metadata(&value).ok())
                    .flatten()
                    .and_then(|meta| Some((meta.len(), meta.modified().ok()?)));
                (value, file)
            });
        Self {
            user_agent: user_agent.to_string(),
            proxy,
            connect_timeout,
            proxy_env,
            ca_certificate,
            runtime: tokio::runtime::Handle::try_current()
                .ok()
                .map(|handle| handle.id()),
        }
    }
}

#[derive(Default)]
struct RelayClientCache {
    entries: std::collections::HashMap<RelayClientKey, (reqwest::Client, u64)>,
    tick: u64,
}

fn relay_client_cache() -> &'static std::sync::Mutex<RelayClientCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<RelayClientCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// 取（或建）可复用的 client。reqwest::Client 自带连接池：每个请求都新建 client，
/// 连接池随之丢弃，每次都要重新 DNS + TCP + TLS 握手（经代理还要多一次 CONNECT），
/// 还要重新加载系统根证书；复用后连续请求同一上游只握手一次（#2761）。
fn cached_relay_client(
    user_agent: &str,
    proxy: ProxyChoice,
    connect_timeout: Option<std::time::Duration>,
) -> anyhow::Result<reqwest::Client> {
    let key = RelayClientKey::current(user_agent, proxy, connect_timeout);
    let lock = || {
        relay_client_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    {
        let mut cache = lock();
        cache.tick += 1;
        let tick = cache.tick;
        if let Some((client, used)) = cache.entries.get_mut(&key) {
            *used = tick;
            return Ok(client.clone());
        }
    }
    // 建 client 要加载系统根证书，比较慢：不持锁，别让并发请求排队等。
    // 构建失败（代理地址无效、证书读不了）不缓存，下次照旧报错。
    let client = build_client_with_proxy_choice(
        user_agent,
        &key.proxy,
        ClientOptions {
            connect_timeout: key.connect_timeout,
            pool_idle_timeout: Some(RELAY_CLIENT_POOL_IDLE_TIMEOUT),
            ..ClientOptions::default()
        },
    )?;
    let mut cache = lock();
    cache.tick += 1;
    let tick = cache.tick;
    // 并发时别的请求可能先建好了：用先放进去的那个，连接池只留一份。
    if let Some((existing, used)) = cache.entries.get_mut(&key) {
        *used = tick;
        return Ok(existing.clone());
    }
    if cache.entries.len() >= RELAY_CLIENT_CACHE_LIMIT
        && let Some(oldest) = cache
            .entries
            .iter()
            .min_by_key(|(_, (_, used))| *used)
            .map(|(key, _)| key.clone())
    {
        cache.entries.remove(&oldest);
    }
    cache.entries.insert(key, (client.clone(), tick));
    Ok(client)
}

fn build_proxied_client(
    user_agent: &str,
    proxy_override: Option<&str>,
) -> anyhow::Result<reqwest::Client> {
    build_proxied_client_with_timeouts(user_agent, proxy_override, None, None, None, None)
}

/// 走系统代理 / 环境变量代理的 client，并显式指定连接与总超时。
/// 更新下载、插件市场索引这类外部请求都应走这里（#1329）。
pub fn proxied_client_with_timeouts(
    user_agent: &str,
    connect_timeout: std::time::Duration,
    total_timeout: std::time::Duration,
) -> anyhow::Result<reqwest::Client> {
    build_proxied_client_with_timeouts(
        user_agent,
        None,
        None,
        Some(connect_timeout),
        Some(total_timeout),
        None,
    )
}

/// 同 `proxied_client_with_timeouts`，但按目标地址解析系统代理，
/// Windows 上配置了 PAC 脚本或「自动检测设置」时也能拿到实际代理。
/// 脚本市场、主题市场这类固定访问 GitHub raw 的请求走这里（#1329 / #1339）。
pub fn proxied_client_for_url_with_timeouts(
    user_agent: &str,
    target_url: &str,
    connect_timeout: std::time::Duration,
    total_timeout: std::time::Duration,
) -> anyhow::Result<reqwest::Client> {
    build_proxied_client_with_timeouts(
        user_agent,
        None,
        Some(target_url),
        Some(connect_timeout),
        Some(total_timeout),
        None,
    )
}

/// 同 `proxied_client_for_url_with_timeouts`，并指定重定向策略。
/// 用于需要自己限定跳转次数与协议的下载（例如 Agent 桌宠取图只允许 https）。
pub fn proxied_client_for_url_with_redirect(
    user_agent: &str,
    target_url: &str,
    connect_timeout: std::time::Duration,
    total_timeout: std::time::Duration,
    redirect: reqwest::redirect::Policy,
) -> anyhow::Result<reqwest::Client> {
    build_proxied_client_with_timeouts(
        user_agent,
        None,
        Some(target_url),
        Some(connect_timeout),
        Some(total_timeout),
        Some(redirect),
    )
}

pub fn proxied_client(user_agent: &str) -> anyhow::Result<reqwest::Client> {
    build_proxied_client(user_agent, None)
}

/// Provider-specific proxy override for opt-in routing. Set
/// `CODEX_PLUS_PROXY_<PROFILE_ID>` (non-alphanumeric characters become `_`),
/// or use `CODEX_PLUS_PROXY` as a process-wide fallback.
pub fn proxied_client_for_profile(
    user_agent: &str,
    profile_id: &str,
) -> anyhow::Result<reqwest::Client> {
    let proxy = crate::relay_proxy::configured_proxy_for_profile(profile_id);
    build_proxied_client(user_agent, proxy.as_deref())
}

/// 按供应商取代理：网关供应商用它自己的设置（`gateway_proxy`），直连模式的按 id 查代理表。
///
/// 网关和协议代理每个上游请求都走这里，返回的是按构建参数缓存的 client，
/// 连续请求同一上游复用已建立的连接（#2761）；代理、UA、证书等输入变了自动换新的。
pub fn proxied_client_for_relay(
    user_agent: &str,
    relay: &crate::settings::RelayProfile,
) -> anyhow::Result<reqwest::Client> {
    cached_relay_client(user_agent, resolve_relay_proxy_choice(relay)?, None)
}

/// 上游模型请求专用 client：应用流量超时配置，但不改变模型目录、余额等供应商辅助请求。
pub(crate) fn protocol_proxy_client_for_relay(
    user_agent: &str,
    relay: &crate::settings::RelayProfile,
) -> anyhow::Result<reqwest::Client> {
    // Copilot 单次选模授权只发给签发它的站点，禁止随重定向交给别的服务。
    if relay.custom_headers.iter().any(|h| h.key.eq_ignore_ascii_case("copilot-session-token")) {
        return build_client_with_proxy_choice(user_agent, &resolve_relay_proxy_choice(relay)?, ClientOptions {
            connect_timeout: crate::settings::configured_upstream_connect_timeout(),
            redirect: Some(reqwest::redirect::Policy::none()),
            ..ClientOptions::default()
        });
    }
    let proxy = resolve_relay_proxy_choice(relay)?;
    // Windows 上本机协议代理常把多个并发 SSE 请求转给同一个回环中转站。
    // reqwest client 的连接池会在这些长连接之间共享内部状态，现场报告的
    // 0xc0000005 固定偏移出现在这类并发流开始后。回环上游每次请求单独建 client，
    // 只隔离可疑的本机连接池，不改变公网供应商的连接复用。
    if cfg!(windows)
        && is_loopback_protocol_proxy_target(relay)
        && matches!(&proxy, ProxyChoice::Direct)
    {
        return build_client_with_proxy_choice(
            user_agent,
            &proxy,
            ClientOptions {
                connect_timeout: crate::settings::configured_upstream_connect_timeout(),
                ..ClientOptions::default()
            },
        );
    }
    cached_relay_client(user_agent, proxy, crate::settings::configured_upstream_connect_timeout())
}

fn is_loopback_protocol_proxy_target(relay: &crate::settings::RelayProfile) -> bool {
    relay_proxy_target_url(relay)
        .is_some_and(crate::ssh_remote_loopback::is_loopback_base_url)
}

/// 转发上游的代理：供应商自己的设置优先，没填时按上游地址求系统代理（#3220）。
/// 走 [`crate::proxy::detect_system_proxy_for_relay_url`]：只认明确的 PAC 地址，
/// 只开「自动检测设置」时不做 WPAD 探测，免得每个上游都挨一次探测超时。
fn resolve_relay_proxy_choice(relay: &crate::settings::RelayProfile) -> anyhow::Result<ProxyChoice> {
    // 模型列表等请求可直接使用 upstream_base_url，不经过写 config.toml 的校验。
    crate::relay_config::validate_gateway_snapshot(relay)?;
    let proxy = crate::relay_proxy::proxy_for_relay(relay);
    Ok(resolve_relay_proxy_choice_with_global(
        relay,
        proxy,
        crate::settings::configured_network_proxy(),
        |target_url| match target_url {
            Some(url) => crate::proxy::relay_proxy_for_url(url),
            None => crate::proxy::detect_system_proxy(),
        },
    ))
}

fn resolve_relay_proxy_choice_with_global(
    relay: &crate::settings::RelayProfile,
    proxy: Option<String>,
    global: crate::settings::EffectiveNetworkProxy,
    system_proxy: impl FnOnce(Option<&str>) -> Option<String>,
) -> ProxyChoice {
    let proxy = proxy.as_deref().map(str::trim).filter(|value| !value.is_empty());
    if proxy.is_some_and(crate::relay_proxy::is_direct_proxy) {
        return ProxyChoice::Direct;
    }
    if let Some(proxy) = proxy {
        return ProxyChoice::Explicit {
            url: proxy.to_string(),
            no_proxy: crate::relay_proxy::proxy_no_proxy_for_relay(relay, false),
        };
    }
    resolve_proxy_choice_with_global(
        None,
        relay_proxy_target_url(relay),
        global,
        system_proxy,
    )
}

/// 求系统代理时用的目标地址：供应商的上游 Base URL。Windows 梯子开 PAC 模式时，
/// 只有按实际目标地址求值才拿得到代理，不传就退回 reqwest 默认、直连上游失败（#3220）。
/// 没填或不是 http(s) 地址时为 None，按不带地址的老办法求。
fn relay_proxy_target_url(relay: &crate::settings::RelayProfile) -> Option<&str> {
    let mut base_url = relay.base_url.trim();
    // 旧快照可能只在 upstream_base_url 保存了模型列表等请求使用的真实地址。
    // 对本机转发地址求 PAC 会误判为直连，普通供应商仍以当前 base_url 为准。
    let upstream = relay.upstream_base_url.trim();
    if !upstream.is_empty()
        && (base_url.is_empty() || crate::relay_config::is_managed_relay_transport(relay, base_url))
        && !crate::relay_config::is_managed_relay_transport(relay, upstream)
    {
        base_url = upstream;
    }
    let scheme = base_url.split_once("://")?.0;
    (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        .then_some(base_url)
}

/// 代理取法与 [`proxied_client_for_relay`] 完全一致，但不进缓存，并使用调用方给的重定向策略。
/// 中转站倍率 / 余额识别会同时带 Bearer 和 `x-api-key`，reqwest 跨主机重定向只去掉
/// Authorization / Cookie，不去 `x-api-key`，所以识别要用不跟随跨主机重定向的 client。
pub fn relay_client_with_redirect(
    user_agent: &str,
    relay: &crate::settings::RelayProfile,
    redirect: reqwest::redirect::Policy,
) -> anyhow::Result<reqwest::Client> {
    build_client_with_proxy_choice(
        user_agent,
        &resolve_relay_proxy_choice(relay)?,
        ClientOptions {
            redirect: Some(redirect),
            ..ClientOptions::default()
        },
    )
}

/// 已有供应商传整份 relay，登录流程及独立 VLM 配置可直接传地址。
#[derive(Clone, Copy)]
pub enum RelayProxy<'a> {
    Profile(&'a crate::settings::RelayProfile),
    Address { url: Option<&'a str>, no_proxy: Option<&'a str> },
}

impl<'a> From<Option<&'a str>> for RelayProxy<'a> {
    fn from(url: Option<&'a str>) -> Self {
        Self::Address { url, no_proxy: None }
    }
}

/// 保留调用方的 UA、超时和重定向策略。没有供应商覆盖时优先采用全局设置，
/// 系统模式仍由 reqwest 处理，避免改变登录和账号刷新原有的代理行为。
pub fn build_with_relay_proxy<'a>(
    builder: reqwest::ClientBuilder,
    proxy: impl Into<RelayProxy<'a>>,
) -> anyhow::Result<reqwest::Client> {
    use crate::settings::EffectiveNetworkProxy;
    let resolved;
    let (url, exclusions) = match proxy.into() {
        RelayProxy::Profile(relay) => {
            resolved = crate::relay_proxy::proxy_for_relay(relay);
            (resolved.as_deref(), relay.gateway_proxy_no_proxy.as_deref())
        }
        RelayProxy::Address { url, no_proxy } => (url, no_proxy),
    };
    let choice = match url.map(str::trim).filter(|value| !value.is_empty()) {
        Some(url) if crate::relay_proxy::is_direct_proxy(url) => ProxyChoice::Direct,
        Some(url) => ProxyChoice::Explicit {
            url: url.to_string(),
            no_proxy: crate::relay_proxy::proxy_exclusions(exclusions.unwrap_or_default(), false),
        },
        None => match crate::settings::configured_network_proxy() {
            EffectiveNetworkProxy::System => ProxyChoice::Auto,
            EffectiveNetworkProxy::Direct => ProxyChoice::Direct,
            EffectiveNetworkProxy::Explicit { url, no_proxy } => ProxyChoice::Explicit {
                url,
                no_proxy: relay_no_proxy_from_configured(&no_proxy),
            },
        },
    };
    finish_client(builder, &choice)
}

pub fn build_for_relay(
    builder: reqwest::ClientBuilder,
    relay: &crate::settings::RelayProfile,
) -> anyhow::Result<reqwest::Client> {
    build_with_relay_proxy(builder, RelayProxy::Profile(relay))
}

/// VLM 专用 HTTP client（带超时）。
/// 不复用通用 proxied_client，避免 VLM 服务无响应时永久阻塞整个代理。
pub fn vlm_http_client() -> anyhow::Result<reqwest::Client> {
    vlm_http_client_with_timeout(
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(30),
    )
}

pub(crate) fn vlm_http_client_with_timeout(
    connect: std::time::Duration,
    total: std::time::Duration,
) -> anyhow::Result<reqwest::Client> {
    vlm_http_client_for(connect, total, "", None)
}

/// 支持独立代理与自定义 User-Agent 的 VLM HTTP client（复用已配置供应商时沿用其网络配置）。
pub fn vlm_http_client_for<'a>(
    connect: std::time::Duration,
    total: std::time::Duration,
    user_agent: &str,
    proxy: impl Into<RelayProxy<'a>>,
) -> anyhow::Result<reqwest::Client> {
    let effective_ua = if user_agent.trim().is_empty() {
        format!("CodexPlusPlus-VLM/{}", env!("CARGO_PKG_VERSION"))
    } else {
        user_agent.trim().to_string()
    };
    let builder = reqwest::Client::builder()
        .user_agent(effective_ua)
        .connect_timeout(connect)
        .timeout(total);
    build_with_relay_proxy(builder, proxy)
}

#[cfg(test)]
mod tests {
    use super::*;

    tokio::task_local! {
        pub(super) static TEST_DNS: (&'static str, std::net::SocketAddr);
    }

    fn relay_with_base_url(base_url: &str) -> crate::settings::RelayProfile {
        crate::settings::RelayProfile {
            base_url: base_url.to_string(),
            ..crate::settings::RelayProfile::default()
        }
    }

    #[tokio::test]
    async fn profile_exclusions_apply_to_protocol_and_auxiliary_requests_and_cache() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        let upstream = MockServer::start().await;
        let proxy = MockServer::start().await;
        Mock::given(method("GET")).respond_with(ResponseTemplate::new(200))
            .mount(&upstream).await;
        Mock::given(method("GET")).respond_with(ResponseTemplate::new(202))
            .mount(&proxy).await;
        // 只给本次构建的客户端覆写 DNS，确保真实的请求和代理都不会离开本机。
        let url = "http://api.internal.test/v1";
        let mut relay = relay_with_base_url(url);
        relay.gateway_proxy = Some(proxy.uri());
        for (excluded, expected) in [(false, 202), (true, 200), (false, 202)] {
            relay.gateway_proxy_no_proxy = excluded.then(|| ".internal.test".into());
            let clients = TEST_DNS.sync_scope(("api.internal.test", *upstream.address()), || [
                protocol_proxy_client_for_relay("test-profile", &relay).unwrap(),
                proxied_client_for_relay("test-profile", &relay).unwrap(),
                build_for_relay(reqwest::Client::builder(), &relay).unwrap(),
            ]);
            for client in clients {
                assert_eq!(client.get(url).send().await.unwrap().status(), expected);
            }
        }
        assert_eq!(proxy.received_requests().await.unwrap().len(), 6);
        assert_eq!(upstream.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn relay_proxy_keeps_loopback_direct_with_existing_no_proxy() {
        // 只给子进程设 NO_PROXY，避免影响并行测试使用的 HTTP 客户端。
        const CHILD: &str = "CODEX_PLUS_TEST_RELAY_NO_PROXY";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "http_client::tests::relay_proxy_keeps_loopback_direct_with_existing_no_proxy",
                ])
                .env(CHILD, "1")
                .env("NO_PROXY", "internal.test")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        let local = MockServer::start().await;
        let proxy = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&local)
            .await;
        let mut relay = relay_with_base_url(&local.uri());
        relay.gateway_proxy = Some(proxy.uri());
        relay.gateway_proxy_no_proxy = Some(".private.test".into());
        let builder = reqwest::Client::builder()
            .resolve("internal.test", *local.address())
            .resolve("api.private.test", *local.address())
            .resolve("external.test", *local.address());
        let custom = build_for_relay(builder, &relay).unwrap();
        for client in [proxied_client_for_relay("test", &relay).unwrap(), custom.clone()] {
            let response = client.get(local.uri()).send().await.unwrap();
            assert_eq!(response.status(), 200);
        }
        // 用户排除的域名仍然直连，其他域名继续走代理。两个域名均只解析到测试服务器。
        let internal = custom.get("http://internal.test").send().await.unwrap();
        assert_eq!(internal.status(), 200);
        let private = custom.get("http://api.private.test").send().await.unwrap();
        assert_eq!(private.status(), 200);
        assert!(proxy.received_requests().await.unwrap().is_empty());
        let external = custom.get("http://external.test").send().await.unwrap();
        assert_eq!(external.status(), 404);
        assert_eq!(proxy.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn relay_loopback_bypasses_http_only_environment_proxy() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        const CHILD: &str = "CODEX_PLUS_TEST_HTTP_ONLY_PROXY";
        if std::env::var_os(CHILD).is_none() {
            let proxy = MockServer::start().await;
            let status = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "http_client::tests::relay_loopback_bypasses_http_only_environment_proxy",
                ])
                .env(CHILD, "1")
                .env_remove("HTTPS_PROXY")
                .env_remove("https_proxy")
                .env_remove("ALL_PROXY")
                .env_remove("all_proxy")
                .env_remove("REQUEST_METHOD")
                .env("HTTP_PROXY", proxy.uri())
                .env("NO_PROXY", "internal.test")
                .status()
                .await
                .unwrap();
            assert!(status.success());
            assert!(proxy.received_requests().await.unwrap().is_empty());
            return;
        }
        let local = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&local)
            .await;
        let url = format!("{}/gw/codex/v1/models", local.uri());
        let choice = resolve_proxy_choice_with_global(
            None,
            Some(&url),
            crate::settings::EffectiveNetworkProxy::System,
            |_| None,
        );
        let client = build_client_with_proxy_choice("test", &choice, ClientOptions::default()).unwrap();
        assert_eq!(client.get(url).send().await.unwrap().status(), 200);
    }

    #[test]
    fn relay_proxy_target_url_is_upstream_base_url() {
        assert_eq!(
            relay_proxy_target_url(&relay_with_base_url(" https://api.example.com/v1 ")),
            Some("https://api.example.com/v1")
        );
        assert_eq!(
            relay_proxy_target_url(&relay_with_base_url("HTTP://10.0.0.8:8000/v1")),
            Some("HTTP://10.0.0.8:8000/v1")
        );
        assert_eq!(relay_proxy_target_url(&relay_with_base_url("")), None);
        assert_eq!(relay_proxy_target_url(&relay_with_base_url("api.example.com")), None);
    }

    #[test]
    fn protocol_proxy_loopback_target_detection_only_matches_local_http_urls() {
        assert!(is_loopback_protocol_proxy_target(&relay_with_base_url("http://127.0.0.1:3425/v1")));
        assert!(is_loopback_protocol_proxy_target(&relay_with_base_url("http://[::1]:3425/v1")));
        assert!(is_loopback_protocol_proxy_target(&relay_with_base_url("http://service.localhost/v1")));
        assert!(!is_loopback_protocol_proxy_target(&relay_with_base_url("https://api.example.com/v1")));
        assert!(!is_loopback_protocol_proxy_target(&relay_with_base_url("not a url")));
    }

    /// #3220：供应商的上游地址要交给按 URL 求系统代理的那条路（Windows PAC），
    /// 求得的代理就是 client 实际用的代理。
    #[test]
    fn relay_upstream_url_reaches_system_proxy_lookup() {
        let relay = relay_with_base_url("https://api.example.com/v1");
        let mut seen = None;
        let choice = resolve_proxy_choice_with_global(
            None,
            relay_proxy_target_url(&relay),
            crate::settings::EffectiveNetworkProxy::System,
            |url| {
            seen = url.map(str::to_string);
            Some("http://127.0.0.1:7890".to_string())
            },
        );
        assert_eq!(seen.as_deref(), Some("https://api.example.com/v1"));
        assert_eq!(choice, ProxyChoice::Explicit {
            url: "http://127.0.0.1:7890".into(),
            no_proxy: relay_no_proxy(true),
        });
    }

    #[test]
    fn relay_system_proxy_uses_real_upstream_behind_local_transport() {
        for transport in ["http://127.0.0.1:57321/v1", "http://127.0.0.1:57321/gw/codex/v1", ""] {
            let mut relay = relay_with_base_url(transport);
            relay.upstream_base_url = " https://upstream.example.test/v1 ".into();
            let choice = resolve_proxy_choice_with_global(
                None,
                relay_proxy_target_url(&relay),
                crate::settings::EffectiveNetworkProxy::System,
                |url| {
                assert_eq!(url, Some("https://upstream.example.test/v1"));
                Some("http://127.0.0.1:7890".into())
                },
            );
            assert!(matches!(choice, ProxyChoice::Explicit { url, .. } if url == "http://127.0.0.1:7890"));
        }
    }

    #[test]
    fn pac_direct_disables_environment_proxy_fallback() {
        let choice = resolve_proxy_choice_with_global(
            None,
            Some("https://upstream.example"),
            crate::settings::EffectiveNetworkProxy::System,
            |_| Some(crate::relay_proxy::DIRECT_PROXY.to_string()),
        );
        assert_eq!(choice, ProxyChoice::Direct);
    }

    /// 供应商自己填了代理或设成直连时，不再去求系统代理。
    #[test]
    fn relay_proxy_override_skips_system_proxy_lookup() {
        let lookup = |_: Option<&str>| -> Option<String> { panic!("不应求系统代理") };
        assert_eq!(
            resolve_proxy_choice_with_global(
                Some("http://proxy.example:8080"),
                Some("https://a.example"),
                crate::settings::EffectiveNetworkProxy::System,
                lookup
            ),
            ProxyChoice::Explicit {
                url: "http://proxy.example:8080".into(),
                no_proxy: relay_no_proxy(false),
            }
        );
        assert_eq!(
            resolve_proxy_choice_with_global(
                Some("direct"),
                Some("https://a.example"),
                crate::settings::EffectiveNetworkProxy::System,
                lookup,
            ),
            ProxyChoice::Direct
        );
    }

    #[test]
    fn relay_rejects_gateway_token_before_resolving_model_list_proxy() {
        let relay = crate::settings::RelayProfile {
            relay_mode: crate::settings::RelayMode::PureApi,
            upstream_base_url: "https://relay.example/v1".into(),
            config_contents: "model_provider = 'custom'\n[model_providers.custom]\nbase_url = 'http://127.0.0.1:57321/gw/codex/v1'\n".into(),
            api_key: "cpx-gw-codex-fixture".into(),
            gateway_proxy: Some("direct".into()),
            ..Default::default()
        };
        assert!(resolve_relay_proxy_choice(&relay).is_err());
    }

    #[test]
    fn relay_proxy_exclusions_cover_loopback_and_separate_system_cache_entries() {
        let local = "http://127.0.0.2:8080/v1";
        let proxy = "http://127.0.0.1:7890";
        let no_lookup = |_: Option<&str>| -> Option<String> { panic!("不应求系统代理") };
        assert_eq!(
            resolve_proxy_choice_with_global(
                None,
                Some(local),
                crate::settings::EffectiveNetworkProxy::System,
                no_lookup,
            ),
            ProxyChoice::Direct
        );
        let choice = resolve_proxy_choice_with_global(
            Some(proxy),
            Some(local),
            crate::settings::EffectiveNetworkProxy::System,
            no_lookup,
        );
        let ProxyChoice::Explicit { no_proxy, .. } = choice else { panic!("应按请求排除回环") };
        assert!(no_proxy.split(',').any(|entry| entry == "127.0.0.0/8"));

        let key = |bypass| RelayClientKey::current("test", ProxyChoice::Explicit {
            url: proxy.into(),
            no_proxy: crate::proxy::codex_launch_no_proxy_from("", Some(bypass)),
        }, None);
        assert_ne!(key("10.*"), key("192.168.*"));
    }

    #[test]
    fn global_proxy_applies_without_overriding_provider_proxy() {
        let global = crate::settings::EffectiveNetworkProxy::Explicit {
            url: "socks5h://127.0.0.1:1080".into(),
            no_proxy: "internal.example,127.0.0.1".into(),
        };
        let no_lookup = |_: Option<&str>| -> Option<String> { panic!("不应求系统代理") };
        assert_eq!(
            resolve_proxy_choice_with_global(
                None,
                Some("https://api.example.com"),
                global.clone(),
                no_lookup,
            ),
            ProxyChoice::Explicit {
                url: "socks5h://127.0.0.1:1080".into(),
                no_proxy: relay_no_proxy_from_configured("internal.example,127.0.0.1"),
            }
        );
        assert_eq!(
            resolve_proxy_choice_with_global(
                Some("http://provider.example:8080"),
                Some("https://api.example.com"),
                global,
                no_lookup,
            ),
            ProxyChoice::Explicit {
                url: "http://provider.example:8080".into(),
                no_proxy: relay_no_proxy(false),
            }
        );
        assert_eq!(
            resolve_proxy_choice_with_global(
                None,
                Some("https://api.example.com"),
                crate::settings::EffectiveNetworkProxy::Direct,
                no_lookup,
            ),
            ProxyChoice::Direct
        );
        assert_eq!(
            resolve_proxy_choice_with_global(
                Some("direct"),
                Some("https://api.example.com"),
                crate::settings::EffectiveNetworkProxy::System,
                no_lookup,
            ),
            ProxyChoice::Direct
        );
    }

    #[test]
    fn global_proxy_no_proxy_always_keeps_loopback_direct() {
        let bypass = relay_no_proxy_from_configured("internal.example");
        assert!(bypass.split(',').any(|entry| entry == "localhost"));
        assert!(bypass.split(',').any(|entry| entry == "127.0.0.1"));
        assert!(bypass.split(',').any(|entry| entry == "127.0.0.0/8"));
        assert!(bypass.split(',').any(|entry| entry == "internal.example"));
    }

    #[test]
    fn protocol_proxy_connect_timeout_is_part_of_relay_client_cache_key() {
        let proxy = ProxyChoice::Direct;
        let default = RelayClientKey::current("test-agent", proxy.clone(), None);
        let configured = RelayClientKey::current(
            "test-agent",
            proxy,
            Some(std::time::Duration::from_secs(5)),
        );
        assert_ne!(default, configured);
    }
}
