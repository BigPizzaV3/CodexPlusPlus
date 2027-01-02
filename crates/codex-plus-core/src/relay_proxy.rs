use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;

fn path() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_PATH.with(|path| path.borrow().clone()) {
        return path;
    }
    crate::paths::default_app_state_dir().join("relay-proxies.json")
}

#[cfg(test)]
thread_local! {
    static TEST_PATH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct ProxyPathTestScope(Option<PathBuf>);

#[cfg(test)]
impl ProxyPathTestScope {
    pub(crate) fn new(dir: &std::path::Path) -> Self {
        Self(TEST_PATH.with(|path| path.replace(Some(dir.join("relay-proxies.json")))))
    }
}

#[cfg(test)]
impl Drop for ProxyPathTestScope {
    fn drop(&mut self) {
        TEST_PATH.with(|path| path.replace(self.0.take()));
    }
}

fn load(path: &Path) -> anyhow::Result<BTreeMap<String, String>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).context("relay-proxies.json 读取失败"),
    };
    serde_json::from_str(&text).context("relay-proxies.json 格式无效")
}

pub fn proxy_for_profile(profile_id: &str) -> Option<String> {
    load(&path()).ok().and_then(|mut items| non_empty_proxy(items.remove(profile_id)))
}

pub fn read_profile_proxy(profile_id: &str) -> anyhow::Result<(Option<String>, bool)> {
    let proxy = non_empty_proxy(load(&path())?.remove(profile_id));
    let configured = proxy.is_some() || environment_proxy(profile_id).is_some();
    Ok((proxy, configured))
}

/// 父进程生成转发地址期间固定同一份设置。worker 只接收本档的代理，
/// 即使用户后来清空了它，也要清掉上次启动留下的旧值。
pub fn snapshot_instance_proxy(
    profile_id: &str,
    worker_state: &Path,
) -> anyhow::Result<impl Drop> {
    let source = path();
    let guard = crate::settings::lock_json_file(&source)?;
    let mut proxies = load(&source)?;
    proxies.retain(|id, _| id == profile_id);
    crate::settings::atomic_write_secret(
        &worker_state.join("relay-proxies.json"),
        &serde_json::to_vec_pretty(&proxies)?,
    )?;
    Ok(guard)
}

/// 与实际 HTTP client 共用解析规则，配置生成不能只检查 sidecar 而漏掉环境覆盖。
pub fn configured_proxy_for_profile(profile_id: &str) -> Option<String> {
    proxy_for_profile(profile_id).or_else(|| environment_proxy(profile_id))
}

fn environment_proxy(profile_id: &str) -> Option<String> {
    let suffix = profile_id
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_uppercase() } else { '_' })
        .collect::<String>();
    non_empty_proxy(std::env::var(format!("CODEX_PLUS_PROXY_{suffix}")).ok())
        .or_else(|| non_empty_proxy(std::env::var("CODEX_PLUS_PROXY").ok()))
}

/// 网关供应商的代理设成这个值：不走任何代理（不看系统代理和代理环境变量），直接连上游（#2760）。
pub const DIRECT_PROXY: &str = "direct";

/// 代理设置是不是「直连」。
pub fn is_direct_proxy(proxy: &str) -> bool {
    proxy.trim().eq_ignore_ascii_case(DIRECT_PROXY)
}

/// 供应商实际要用的代理。网关供应商（`gateway_proxy` 为 Some）只看自己的设置，
/// 没填时退回进程级的 `CODEX_PLUS_PROXY`；设成直连时原样返回 [`DIRECT_PROXY`]，
/// 由建 client 的地方关掉所有代理。直连模式的按 id 查。
pub fn proxy_for_relay(relay: &crate::settings::RelayProfile) -> Option<String> {
    match &relay.gateway_proxy {
        Some(proxy) if is_direct_proxy(proxy) => Some(DIRECT_PROXY.to_string()),
        Some(proxy) => non_empty_proxy(Some(proxy.clone()))
            .or_else(|| non_empty_proxy(std::env::var("CODEX_PLUS_PROXY").ok())),
        None => configured_proxy_for_profile(&relay.id),
    }
}

/// 供应商所属代理档案的运行时排除项；没有档案或未配置时沿用旧规则。
pub fn proxy_no_proxy_for_relay(
    relay: &crate::settings::RelayProfile,
    system: bool,
) -> String {
    proxy_exclusions(relay.gateway_proxy_no_proxy.as_deref().unwrap_or_default(), system)
}

pub(crate) fn proxy_exclusions(configured: &str, system: bool) -> String {
    let inherited = if cfg!(windows) && system {
        crate::proxy::codex_launch_no_proxy()
    } else {
        crate::proxy::codex_launch_no_proxy_from(
            &std::env::var("NO_PROXY")
                .or_else(|_| std::env::var("no_proxy"))
                .unwrap_or_default(),
            None,
        )
    };
    let merged = if configured.trim().is_empty() {
        inherited
    } else {
        format!("{configured},{inherited}")
    };
    format!("{merged},127.0.0.0/8")
}

fn non_empty_proxy(value: Option<String>) -> Option<String> {
    value.map(|value| value.trim().to_string()).filter(|value| !value.is_empty())
}

pub fn set_proxy_for_profile(profile_id: &str, proxy: &str) -> anyhow::Result<()> {
    set_proxy_if_current(profile_id, proxy, None)
}

pub fn set_proxy_if_current(
    profile_id: &str,
    proxy: &str,
    expected: Option<&str>,
) -> anyhow::Result<()> {
    let profile_id = profile_id.trim();
    anyhow::ensure!(!profile_id.is_empty(), "供应商 ID 不能为空");
    let path = path();
    let _lock = crate::settings::lock_json_file(&path)?;
    let mut items = load(&path)?;
    if let Some(previous) = expected {
        let current = items.get(profile_id).map_or("", |value| value.trim());
        anyhow::ensure!(current == previous.trim(), "供应商独立代理已变更，请刷新后重试");
    }
    let proxy = proxy.trim();
    if proxy.is_empty() {
        items.remove(profile_id);
    } else if is_direct_proxy(proxy) {
        // 「不使用代理」不是地址，不按 URL 校验（#3297）。
        items.insert(profile_id.to_string(), DIRECT_PROXY.to_string());
    } else {
        reqwest::Proxy::all(proxy).context("供应商代理地址无效")?;
        items.insert(profile_id.to_string(), proxy.to_string());
    }
    if items.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    } else {
        crate::settings::atomic_write_secret(&path, serde_json::to_string_pretty(&items)?.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::RelayProfile;

    #[test]
    fn instance_proxy_snapshot_keeps_the_selected_helper_even_without_enhancements() {
        let source = tempfile::tempdir().unwrap();
        let worker = tempfile::tempdir().unwrap();
        let _scope = ProxyPathTestScope::new(source.path());
        let id = "isolated-responses";
        let proxy = "http://127.0.0.1:3128";
        let settings = crate::settings::BackendSettings {
            enhancements_enabled: false,
            active_relay_id: id.to_owned(),
            relay_profiles: vec![RelayProfile {
                id: id.to_owned(),
                relay_mode: crate::settings::RelayMode::PureApi,
                protocol: crate::settings::RelayProtocol::Responses,
                base_url: "https://example.invalid/v1".to_string(),
                upstream_base_url: "https://example.invalid/v1".to_string(),
                api_key: "fixture-only".to_string(),
                ..RelayProfile::default()
            }],
            ..Default::default()
        };
        set_proxy_for_profile(id, proxy).unwrap();
        set_proxy_for_profile("other", "direct").unwrap();
        let snapshot = snapshot_instance_proxy(id, worker.path()).unwrap();
        assert!(settings.active_relay_uses_protocol_proxy());
        let config = crate::relay_config::complete_relay_profile_config_with_proxy_port_and_settings(
            &settings.active_relay_profile(), 61352, Some(&settings),
        ).unwrap();
        let config = crate::relay_config::parse_toml_document(&config).unwrap();
        assert_eq!(
            config["model_providers"]["custom"]["base_url"].as_str().unwrap(),
            crate::protocol_proxy::local_responses_proxy_base_url(61352),
        );
        {
            let _scope = ProxyPathTestScope::new(worker.path());
            assert_eq!(proxy_for_profile(id).as_deref(), Some(proxy));
            assert_eq!(proxy_for_profile("other"), None);
            assert_eq!(proxy_for_relay(&settings.active_relay_profile()).as_deref(), Some(proxy));
            assert!(crate::launcher::required_fixed_helper_port(&settings).is_some());
        }
        drop(snapshot);
        set_proxy_for_profile(id, "").unwrap();
        let _snapshot = snapshot_instance_proxy(id, worker.path()).unwrap();
        assert_eq!(proxy_for_profile("other").as_deref(), Some("direct"));
        let _scope = ProxyPathTestScope::new(worker.path());
        assert!(load(&path()).unwrap().is_empty());
    }

    #[test]
    fn unreadable_or_invalid_proxies_are_never_overwritten() {
        let state = tempfile::tempdir().unwrap();
        let _scope = ProxyPathTestScope::new(state.path());
        for bytes in [b"\xff".as_slice(), br#"{"other":false}"#, b"{"] {
            fs::write(path(), bytes).unwrap();
            assert!(read_profile_proxy("other").is_err());
            assert!(set_proxy_for_profile("new", "direct").is_err());
            assert!(set_proxy_for_profile("other", "").is_err());
            assert_eq!(fs::read(path()).unwrap(), bytes);
        }
    }

    #[test]
    fn direct_profile_can_be_set_to_no_proxy() {
        let state = tempfile::tempdir().unwrap();
        let _scope = ProxyPathTestScope::new(state.path());
        let relay = RelayProfile { id: "direct-no-proxy".to_string(), ..RelayProfile::default() };
        // 「不使用代理」不是地址，按原值存成 direct，建 client 时关掉所有代理（#3297）。
        set_proxy_for_profile(&relay.id, " Direct ").unwrap();
        assert_eq!(proxy_for_profile(&relay.id).as_deref(), Some(DIRECT_PROXY));
        assert_eq!(proxy_for_relay(&relay).as_deref(), Some(DIRECT_PROXY));
        set_proxy_for_profile(&relay.id, "").unwrap();
        assert_eq!(proxy_for_profile(&relay.id), None);
    }
}
