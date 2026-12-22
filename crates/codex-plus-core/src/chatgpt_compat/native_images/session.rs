//! 原生生图只服务当前受管的本地登录。图片和提示词不写入共享数据库。
use super::*;
use std::sync::{Arc, Mutex, MutexGuard};
use sha2::{Digest, Sha256};

#[derive(Clone, PartialEq, Eq)]
struct Identity {
    login: [u8; 32],
    started: u64,
    process: u32,
    birth: u64,
    port: u16,
    mode: String,
}

// 当前实例只保留一份内存库。换登录、重启应用、切换模式都会产生新库，
// 尚在执行的旧任务只能拿到旧库的引用，不能把结果写到新账号。
type Cache = Option<(Identity, Arc<Mutex<Store>>)>;
static ACTIVE: Mutex<Cache> = Mutex::new(None);

pub(in crate::chatgpt_compat) struct Session {
    identity: Identity,
    store: Arc<Mutex<Store>>,
    #[cfg(windows)]
    connection: Option<(std::net::SocketAddr, std::net::SocketAddr)>,
}

fn for_identity(cache: &Mutex<Cache>, identity: &Identity) -> Result<Arc<Mutex<Store>>> {
    let mut cache = cache.lock().map_err(|_| anyhow::anyhow!("cache"))?;
    if let Some((key, store)) = cache.as_ref() && key == identity {
        return Ok(store.clone());
    }
    let store = Arc::new(Mutex::new(Store::open(std::path::Path::new(":memory:"))?));
    *cache = Some((identity.clone(), store.clone()));
    Ok(store)
}

fn login_id(text: &str) -> Option<[u8; 32]> {
    let auth: Value = serde_json::from_str(text).ok()?;
    let tokens = auth.get("tokens")?;
    let token = tokens.get("access_token")?.as_str()?;
    if auth["auth_mode"] != "chatgpt" || tokens["refresh_token"] != "local-refresh"
        || !super::super::is_local_login_tokens(tokens) || !super::super::token_matches_profile(token) {
        return None;
    }
    Some(Sha256::digest(token.as_bytes()).into())
}

/// 当前的虚拟账号登录。内存登录不写 `auth.json`，按账号资料认，换了资料就是另一个登录。
#[cfg_attr(not(windows), allow(dead_code))]
fn current_login(home: &std::path::Path) -> Option<[u8; 32]> {
    if crate::codex_login_proxy::active_for(home) {
        let profile = super::super::profile();
        let identity = json!(["memory", profile.name, profile.username, profile.email]).to_string();
        return Some(Sha256::digest(identity.as_bytes()).into());
    }
    login_id(&std::fs::read_to_string(home.join("auth.json")).ok()?)
}

#[cfg(windows)]
fn identify(peer: std::net::SocketAddr, local: std::net::SocketAddr) -> Option<Identity> {
    let state = mode(&user_scripts::default_user_script_manager())?;
    if !matches!(state.as_str(), "fixture" | "route") { return None; }
    let status = crate::status::StatusStore::default().load_latest().ok()??;
    if status.status != "running" || status.started_at_ms == 0 { return None; }
    let port = status.debug_port.filter(|port| *port != 0)?;
    let app = std::path::Path::new(status.codex_app.as_deref()?);
    let exe = crate::app_paths::build_codex_executable(app);
    let (process, birth) = crate::windows_integration::native_image_peer(peer, local, port, &exe)?;
    let home = crate::codex_home::default_codex_home_dir();
    let login = current_login(&home)?;
    Some(Identity { login, started: status.started_at_ms, process, birth, port, mode: state })
}

fn unique_page(targets: &[crate::cdp::CdpTarget], port: u16) -> Result<String> {
    let mut pages = targets.iter().filter(|target| crate::cdp::is_primary_codex_app_main_target(target));
    let page = pages.next().context("window")?;
    ensure!(pages.next().is_none(), "ambiguous window");
    let ws = page.web_socket_debugger_url.as_ref().context("window")?;
    crate::cdp::validate_cdp_websocket_url(ws, port)?;
    Ok(ws.clone())
}

impl Session {
    #[cfg(windows)]
    pub(in crate::chatgpt_compat) fn capture(peer: std::net::SocketAddr, local: std::net::SocketAddr) -> Option<Self> {
        let identity = identify(peer, local)?;
        let store = for_identity(&ACTIVE, &identity).ok()?;
        Some(Self { identity, store, connection: Some((peer, local)) })
    }

    pub(super) fn db(&self) -> Result<MutexGuard<'_, Store>> {
        let db = self.store.lock().map_err(|_| anyhow::anyhow!("store"))?;
        db.expire()?;
        Ok(db)
    }

    pub(super) fn current(&self) -> bool {
        #[cfg(windows)]
        if let Some((peer, local)) = self.connection {
            return identify(peer, local).as_ref() == Some(&self.identity)
                && ACTIVE.lock().is_ok_and(|state| state.as_ref().is_some_and(|(_, db)| Arc::ptr_eq(db, &self.store)));
        }
        cfg!(test) && self.identity.mode == "fixture"
    }

    pub(super) fn mode(&self) -> &str { &self.identity.mode }

    pub(super) async fn approve(&self, message: String) -> Result<()> {
        ensure!(self.current() && self.mode() == "route", "disabled");
        let port = self.identity.port;
        let socket = unique_page(&crate::cdp::list_targets(port).await?, port)?;
        ensure!(self.current(), "disabled");
        // 原生问答组件将回车映射到最后一项，不能默认为付费发送。
        let params = json!({"title":"确认本次 API 生图", "message": message,
            "options":[{"value":"once","label":"仅发送本次"},{"value":"cancel","label":"不发送"}],"timeoutMs":90000});
        // 不使用会寻找其它端口的扩展问答回退路径。只向原实例唯一的主页面显示确认。
        let script = format!(r#"(async()=>{{if(location.protocol!=="app:"||location.host!=="-"||location.pathname!=="/index.html"||document.hidden)return false;return (await window.__codexPlusUiCall("ask",{params}))?.value==="once"}})()"#);
        let reply = crate::bridge::evaluate_script_with_timeout(&socket, &script, Duration::from_secs(95)).await?;
        ensure!(reply.pointer("/result/result/value") == Some(&Value::Bool(true)), "cancelled");
        ensure!(self.current() && unique_page(&crate::cdp::list_targets(port).await?, port)? == socket, "window changed");
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn fixture() -> Self {
        let identity = Identity { login: [1;32], started: 1, process: 1, birth: 1, port: 9229, mode: "fixture".into() };
        let store = for_identity(&Mutex::new(None), &identity).unwrap();
        Self { identity, store, #[cfg(windows)] connection: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn login_and_instance_changes_isolate_history_and_uploads() {
        let cache = Mutex::new(None);
        let id = Session::fixture().identity;
        let db = for_identity(&cache, &id).unwrap();
        let file = db.lock().unwrap().reserve("input", 32).unwrap();
        assert!(Arc::ptr_eq(&db, &for_identity(&cache, &id).unwrap()));
        for other in [Identity { login: [2;32], ..id.clone() }, Identity { birth: 9, ..id.clone() }, Identity { mode: "route".into(), ..id.clone() }] {
            let other_db = for_identity(&cache, &other).unwrap();
            assert!(!Arc::ptr_eq(&other_db, &db));
            assert!(other_db.lock().unwrap().file(&file).is_err());
            assert!(!Arc::ptr_eq(&for_identity(&cache, &id).unwrap(), &db));
        }
        assert!(login_id(r#"{"tokens":{"account_id":"other","access_token":"invalid"}}"#).is_none());
    }

    #[test]
    fn memory_login_is_recognised_without_auth_json() {
        let _guard = crate::paths::settings_path_test_guard();
        let state = tempfile::tempdir().unwrap();
        let previous = std::env::var_os(crate::paths::STATE_DIR_ENV);
        unsafe { std::env::set_var(crate::paths::STATE_DIR_ENV, state.path()) };
        let home = tempfile::tempdir().unwrap();
        let before = current_login(home.path());
        crate::codex_login_proxy::activate(home.path()).unwrap();
        let active = (current_login(home.path()), current_login(state.path()));
        crate::codex_login_proxy::deactivate().unwrap();
        let after = current_login(home.path());
        unsafe {
            match previous {
                Some(previous) => std::env::set_var(crate::paths::STATE_DIR_ENV, previous),
                None => std::env::remove_var(crate::paths::STATE_DIR_ENV),
            }
        }
        assert!(before.is_none() && after.is_none());
        assert!(active.0.is_some(), "内存登录没有 auth.json 也要认得");
        assert!(active.1.is_none(), "别的 Codex 目录不算");
    }

    #[test]
    fn approval_requires_a_unique_app_page_on_the_verified_port() {
        let main: crate::cdp::CdpTarget = serde_json::from_value(json!({"id":"1","type":"page","url":"app://-/index.html", "webSocketDebuggerUrl":"ws://127.0.0.1:9229/devtools/page/1"})).unwrap();
        assert!(unique_page(std::slice::from_ref(&main), 9229).is_ok());
        assert!(unique_page(std::slice::from_ref(&main), 9230).is_err());
        assert!(unique_page(&[main.clone(),main.clone()], 9229).is_err());
        assert!(unique_page(&[crate::cdp::CdpTarget{ url:"https://example.org/".into(), ..main }], 9229).is_err());
    }
}
