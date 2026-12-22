//! Windows-only, opt-in bridge for the local Images surface.
use crate::gateway::native_images as gateway;
use crate::user_scripts::{self, UserScriptManager};
use anyhow::{Context, Result, ensure};
use request::Job;
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use store::{Claim, Store};
use tokio::io::{AsyncWrite, AsyncWriteExt};
mod assets;
mod session;
pub(super) use session::Session;
mod request;
mod store;
mod stream;
#[cfg(test)]
mod tests;

const KEY: &str = "user:native-image-route";
const CONVERSATION: &str = "/backend-api/f/conversation";
const RESUME: &str = "/backend-api/f/conversation/resume";
const STOP: &str = "/backend-api/stop_conversation";
const SERVICE: &str = "nativeImageRoute.policy.v1";
const HISTORY: &str = "/backend-api/my/recent/image_gen";
const LIBRARY: &str = "/backend-api/files/library";
const LIBRARY_FAVORITES: &str = "/backend-api/files/library/favorites";
const LIBRARY_FAVORITES_STATUS: &str = "/backend-api/files/library/favorites/status";
const LIBRARY_NODES: &str = "/backend-api/files/library/nodes";
const LIBRARY_DIRECTORY_PATH: &str = "/backend-api/files/library/directories/path";
const LIBRARY_DIRECTORIES: &str = "/backend-api/files/library/directories";
const LIBRARY_TRASH: &str = "/backend-api/files/library/trash";
const LIBRARY_DELETE_BATCH: &str = "/backend-api/files/library/files/delete-batch";
const LIBRARY_FILES: &str = "/backend-api/files/library/files/";
const LIBRARY_COLLECTION: &str = "libdir_local_generated_images";
const LIBRARY_REFERENCES: &str = "/backend-api/files/library/reference-images";
const LIBRARY_CAPABILITIES: &str = "/backend-api/files/library/mounted/capabilities";
const UPLOAD: &str = "/backend-api/native-images/upload/";
const DOWNLOAD: &str = "/backend-api/native-images/content/";
const DOWNLOAD_META: &str = "/backend-api/files/download/";
const DETAIL: &str = "/backend-api/conversation/";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn failure_message(error: &str) -> &'static str {
    match error {
        "inspect" => "原生图片路由处于仅检查模式，未发送付费请求。",
        "cancelled" | "disabled" => "已取消本次生图，未发送。",
        "images disabled" => "生图已关闭，本次请求未发送。",
        "policy" | "binding" | "provider" | "selection" => {
            "请检查当前 API 生图模型、图片数量和风格设置。未发送。"
        }
        _ => "生图未完成，未自动重试。若请求已发送，请先核实 API 侧记录。",
    }
}

fn parse(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or_default()
}
fn is_upload(v: &Value) -> bool {
    matches!(
        (v["entry_surface"].as_str(), v["use_case"].as_str()),
        (Some("image_gen_upload_input"), Some("image_tag"))
            | (Some("image_edit_mask"), Some("dalle_agent"))
    )
}
fn library_move_file(path: &str) -> Option<&str> {
    path.strip_prefix(LIBRARY_FILES)
        .and_then(|tail| tail.strip_suffix("/move"))
        .filter(|file| request::owned_library(file))
}
fn library_opened_file(path: &str) -> Option<&str> {
    path.strip_prefix(LIBRARY_FILES)
        .and_then(|tail| tail.strip_suffix("/opened"))
        .filter(|file| request::owned_library(file))
}
fn library_restore_file(path: &str) -> Option<&str> {
    path.strip_prefix(LIBRARY_FILES)
        .and_then(|tail| tail.strip_suffix("/restore"))
        .filter(|file| request::owned_library(file))
}
/// 图片本身的地址（改名、删除）。
fn library_item_file(path: &str) -> Option<&str> {
    path.strip_prefix(LIBRARY_FILES)
        .filter(|file| request::owned_library(file))
}
/// 文件夹本身的地址（改名、移动、删除）；根目录不算。
fn library_item_directory(path: &str) -> Option<&str> {
    path.strip_prefix(LIBRARY_DIRECTORIES)
        .and_then(|tail| tail.strip_prefix('/'))
        .filter(|directory| request::owned_library_directory(directory))
}
fn library_favorite_id(path: &str) -> Option<&str> {
    path.strip_prefix("/backend-api/files/library/favorites/")
        .filter(|favorite| request::owned_library_favorite(favorite))
}
fn library_write_route(method: &str, path: &str) -> bool {
    match method {
        "POST" => matches!(
            path,
            LIBRARY_FAVORITES | LIBRARY_FAVORITES_STATUS | LIBRARY_DIRECTORIES | LIBRARY_TRASH | LIBRARY_DELETE_BATCH
        ) || library_restore_file(path).is_some(),
        "PATCH" => library_move_file(path).is_some()
            || library_item_file(path).is_some()
            || library_item_directory(path).is_some(),
        "DELETE" => library_favorite_id(path).is_some()
            || path == LIBRARY_TRASH
            || library_item_file(path).is_some()
            || library_item_directory(path).is_some(),
        _ => false,
    }
}
pub(super) fn candidate(method: &str, path: &str, body: &[u8]) -> bool {
    match (method, path) {
        ("OPTIONS", p)
            if p == "/backend-api/files"
                || p == "/backend-api/files/process_upload_stream"
                || p == LIBRARY
                || library_opened_file(p).is_some()
                || ["POST", "PATCH", "DELETE"].iter().any(|method| library_write_route(method, p))
                || p.strip_prefix(UPLOAD).is_some_and(request::owned) =>
        {
            true
        }
        ("POST", CONVERSATION) => request::explicit(&parse(body)),
        ("POST", RESUME | STOP) => parse(body)["conversation_id"]
            .as_str()
            .is_some_and(|v| uuid::Uuid::parse_str(v).is_ok()),
        ("POST", "/backend-api/files") => is_upload(&parse(body)),
        ("POST", "/backend-api/files/process_upload_stream") => {
            parse(body)["file_id"].as_str().is_some_and(request::owned)
        }
        (method, p) if library_write_route(method, p) => true,
        ("POST", p) if library_opened_file(p).is_some() => true,
        ("PUT", p) => p.strip_prefix(UPLOAD).is_some_and(request::owned),
        ("GET", HISTORY | "/backend-api/my/recent/image_gen/conversation") => true,
        ("POST", LIBRARY) => true,
        ("GET", LIBRARY_FAVORITES) => true,
        (
            "GET",
            LIBRARY_REFERENCES | LIBRARY_CAPABILITIES | LIBRARY_NODES | LIBRARY_DIRECTORY_PATH,
        ) => true,
        ("GET", p) if p.starts_with(LIBRARY_REFERENCES) => p
            .strip_prefix("/backend-api/files/library/reference-images/")
            .is_some_and(|tail| {
                tail.strip_suffix("/thumbnail_url")
                    .is_some_and(|file| request::owned(file) || request::owned_library(file))
            }),
        ("GET", p) if library_file_read(p) => true,
        ("GET", p) => {
            p.strip_prefix(DOWNLOAD)
                .or_else(|| p.strip_prefix(DOWNLOAD_META))
                .is_some_and(request::owned)
                || p.strip_prefix(DETAIL)
                    .is_some_and(|cid| uuid::Uuid::parse_str(cid).is_ok())
        }
        _ => false,
    }
}
#[cfg(any(test, debug_assertions))]
pub(super) fn diagnostic_flags(body: &[u8]) -> Value {
    request::diagnostic_flags(&parse(body))
}

pub(super) fn upload_headers(headers: &str) -> bool {
    let mut words = headers.lines().next().unwrap_or_default().split_whitespace();
    let method = words.next().unwrap_or_default();
    let path = words.next().unwrap_or_default();
    method == "PUT" && candidate(method, path, &[]) && allowed_headers_for(method, path, headers)
}

fn library_file_read(path: &str) -> bool {
    path.strip_prefix(LIBRARY_FILES).is_some_and(|tail| {
        let (file, action) = tail.split_once('/').unwrap_or((tail, ""));
        request::owned_library(file)
            && matches!(
                action,
                "" | "node" | "content_url" | "download_url" | "thumbnail_url" | "sharing-state"
            )
    })
}

fn preflight_content_type_only(headers: &str) -> bool {
    super::request_header(headers, "access-control-request-headers")
        .is_none_or(|names| {
            names
                .split(',')
                .all(|name| name.trim().eq_ignore_ascii_case("content-type"))
        })
}

fn response_cors_headers(method: &str, path: &str) -> &'static str {
    if method == "GET" && path.starts_with(DOWNLOAD) {
        "Access-Control-Allow-Origin: app://-\r\nCross-Origin-Resource-Policy: cross-origin\r\nVary: Origin\r\n"
    } else if method == "GET" && library_file_read(path) {
        "Access-Control-Allow-Origin: app://-\r\nCross-Origin-Resource-Policy: cross-origin\r\nVary: Origin\r\n"
    } else if method == "GET" && path.starts_with(DOWNLOAD_META) {
        "Access-Control-Allow-Origin: app://-\r\nVary: Origin\r\n"
    } else if method == "POST"
        && matches!(
            path,
            "/backend-api/files" | "/backend-api/files/process_upload_stream"
        )
        || method == "PUT" && path.starts_with(UPLOAD)
    {
        "Access-Control-Allow-Origin: app://-\r\nAccess-Control-Allow-Methods: POST, PUT, OPTIONS\r\nAccess-Control-Allow-Headers: content-type\r\nVary: Origin\r\n"
    } else if library_write_route(method, path) {
        match method {
            "POST" => {
                "Access-Control-Allow-Origin: app://-\r\nAccess-Control-Allow-Methods: POST, OPTIONS\r\nAccess-Control-Allow-Headers: content-type\r\nVary: Origin\r\n"
            }
            "PATCH" => {
                "Access-Control-Allow-Origin: app://-\r\nAccess-Control-Allow-Methods: PATCH, OPTIONS\r\nAccess-Control-Allow-Headers: content-type\r\nVary: Origin\r\n"
            }
            "DELETE" => {
                "Access-Control-Allow-Origin: app://-\r\nAccess-Control-Allow-Methods: DELETE, OPTIONS\r\nVary: Origin\r\n"
            }
            _ => "",
        }
    } else if method == "POST" && (path == LIBRARY || path.starts_with(LIBRARY_FILES))
        || method == "GET"
            && (path == HISTORY
                || path == "/backend-api/my/recent/image_gen/conversation"
                || path == LIBRARY_FAVORITES
                || path == LIBRARY_REFERENCES
                || path == LIBRARY_CAPABILITIES
                || path == LIBRARY_NODES
                || path == LIBRARY_DIRECTORY_PATH
                || path.starts_with(LIBRARY_REFERENCES)
                || path.starts_with(DETAIL))
    {
        "Access-Control-Allow-Origin: app://-\r\nVary: Origin\r\n"
    } else {
        ""
    }
}

pub(super) fn allowed_headers_for(method: &str, path: &str, headers: &str) -> bool {
    for name in [
        "host",
        "origin",
        "sec-fetch-site",
        "sec-fetch-dest",
        "access-control-request-method",
        "access-control-request-headers",
    ] {
        if headers
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .filter(|(key, _)| key.trim().eq_ignore_ascii_case(name))
            .count()
            > 1
        {
            return false;
        }
    }
    if !matches!(
        super::request_header(headers, "host"),
        Some("localhost:8000" | "127.0.0.1:8000" | "[::1]:8000")
    ) {
        return false;
    }
    let origin = super::request_header(headers, "origin");
    let fetch_site = super::request_header(headers, "sec-fetch-site");
    let fetch_dest = super::request_header(headers, "sec-fetch-dest");
    let cross_site_image_get = method == "GET"
        && path.strip_prefix(DOWNLOAD).is_some_and(request::owned)
        && fetch_site == Some("cross-site")
        && fetch_dest == Some("image");
    if cross_site_image_get {
        return matches!(origin, None | Some("app://-" | "https://localhost:8000"));
    }
    // 新版 Codex 由主进程代发请求，不带 Origin。网页发的请求一定标着来源，凑不出「none + empty」
    // （地址栏打开网页是 none + document），所以只多放行这一种。
    if origin.is_none() && method != "OPTIONS" && fetch_site == Some("none") && fetch_dest == Some("empty") {
        return true;
    }
    if !matches!(origin, Some("app://-" | "https://localhost:8000")) {
        return false;
    }
    if method == "PUT" && path.strip_prefix(UPLOAD).is_some_and(request::owned) {
        return fetch_site != Some("cross-site") || origin == Some("app://-");
    }
    if method == "GET" && library_file_read(path) {
        return fetch_site != Some("cross-site")
            || (origin == Some("app://-") && fetch_dest == Some("empty"));
    }
    if method == "POST" && path == LIBRARY {
        return fetch_site != Some("cross-site")
            || (origin == Some("app://-")
                && fetch_dest == Some("empty")
                && super::request_header(headers, "content-type")
                    .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/json")));
    }
    if library_write_route(method, path) {
        return fetch_site != Some("cross-site")
            || (origin == Some("app://-")
                && fetch_dest == Some("empty")
                && (method == "DELETE"
                    || super::request_header(headers, "content-type")
                        .is_some_and(|value| {
                            value.to_ascii_lowercase().starts_with("application/json")
                        })));
    }
    if method == "OPTIONS" {
        let requested_method = super::request_header(headers, "access-control-request-method");
        let preflight_route = match requested_method {
            Some("POST") => matches!(
                path,
                "/backend-api/files" | "/backend-api/files/process_upload_stream" | LIBRARY
            ) || library_opened_file(path).is_some()
                || library_write_route("POST", path),
            Some(method @ ("PATCH" | "DELETE")) => library_write_route(method, path),
            Some("PUT") => path.strip_prefix(UPLOAD).is_some_and(request::owned),
            _ => false,
        };
        return fetch_site == Some("cross-site")
            && origin == Some("app://-")
            && matches!(fetch_dest, None | Some("empty"))
            && preflight_route
            && preflight_content_type_only(headers);
    }
    fetch_site != Some("cross-site") || origin == Some("app://-")
}

#[cfg(test)]
pub(super) fn allowed_headers(headers: &str) -> bool {
    allowed_headers_for("", "", headers)
}

fn mode(manager: &UserScriptManager) -> Option<String> {
    let config = manager.load_config();
    if !config.enabled || config.extensions_skipped() || config.scripts.get(KEY) == Some(&false) {
        return None;
    }
    let (id, _, settings) = manager.enabled_extension_backend(KEY).ok()?;
    if id != "native-image-route" {
        return None;
    }
    settings["mode"]
        .as_str()
        .filter(|s| matches!(*s, "inspect" | "fixture" | "route"))
        .map(str::to_owned)
}

fn configured_model(manager: &UserScriptManager) -> Option<String> {
    let (id, _, settings) = manager.enabled_extension_backend(KEY).ok()?;
    if id != "native-image-route" {
        return None;
    }
    Some(
        settings["model"]
            .as_str()
            .unwrap_or("auto")
            .trim()
            .to_owned(),
    )
}

pub(super) fn enabled() -> bool {
    user_scripts::default_user_scripts_config_dir()
        .join("user_scripts/native-image-route/codexpp.json")
        .is_file()
        && matches!(mode(&user_scripts::default_user_script_manager()).as_deref(), Some("fixture" | "route"))
}
pub(super) async fn handle<S: AsyncWrite + Unpin>(
    session: &Session,
    s: &mut S,
    method: &str,
    path: &str,
    body: &[u8],
    too_large: bool,
) -> Result<bool> {
    let p = path.split('?').next().unwrap_or(path);
    if !session.current() { return Ok(false); }
    if method == "OPTIONS" {
        let methods = if p.starts_with(UPLOAD) {
            "PUT"
        } else if p == LIBRARY_TRASH {
            "POST, DELETE"
        } else if library_write_route("PATCH", p) && library_write_route("DELETE", p) {
            "PATCH, DELETE"
        } else if library_write_route("PATCH", p) {
            "PATCH"
        } else if library_write_route("DELETE", p) {
            "DELETE"
        } else {
            "POST"
        };
        s.write_all(
            format!(
                "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: app://-\r\nAccess-Control-Allow-Methods: {methods}, OPTIONS\r\nAccess-Control-Allow-Headers: content-type\r\nAccess-Control-Max-Age: 600\r\nVary: Origin\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await?;
        return Ok(true);
    }
    if method == "POST" && p == CONVERSATION {
        ensure!(!too_large, "image body too large");
        generate(session, s, body).await?;
        return Ok(true);
    }
    if method == "POST" && p == RESUME {
        let raw = parse(body);
        let cid = raw["conversation_id"].as_str().context("cid")?;
        let Some((parent, _, record)) = session.db()?.state(cid)? else {
            return Ok(false);
        };
        stream::open(s).await?;
        if let Some(record) = record {
            stream::success(s, &record).await?;
        } else {
            stream::failed(
                s,
                cid,
                &request::id(),
                &request::id(),
                &parent,
                "当前任务还没有可恢复的图片。未再次发送，请稍后查看图片历史。",
            )
            .await?;
        }
        return Ok(true);
    }
    let reply = if too_large {
        assets::error()
    } else {
        match session.db().and_then(|db| assets::serve(&db, method, path, body)) {
            Ok(Some(reply)) => reply,
            Ok(None) => return Ok(false),
            Err(error) => assets::failure(&error),
        }
    };
    let assets::Reply(code, mime, bytes) = reply;
    let reason = if code < 300 { "OK" } else { "Invalid image" };
    let cors_headers = response_cors_headers(method, p);
    s.write_all(format!("HTTP/1.1 {code} {reason}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n{cors_headers}Connection: close\r\n\r\n",bytes.len()).as_bytes()).await?;
    s.write_all(&bytes).await?;
    Ok(true)
}

async fn run(session: &Session, j: &Job, mid: &str, turn: &str) -> Result<Value> {
    let manager = user_scripts::default_user_script_manager();
    let state = mode(&manager).context("disabled")?;
    ensure!(state == session.mode() && session.current(), "disabled");
    let files = session.db()?.inputs(j)?;
    let mut summary = j.summary.clone();
    summary["gateway"] = if state == "fixture" {
        json!({"selection":"","defaultModel":"gpt-image-2","options":[{"providerId":"test-api","model":"gpt-image-2","id":"test-api/gpt-image-2","vendorPicks":false}]})
    } else {
        gateway::catalog(&gateway::snapshot()?)
    };
    let plan = crate::extension_backend::call(
        &manager,
        KEY,
        "__service",
        json!({"name":SERVICE,"method":"plan","args":[summary]}),
        Duration::from_secs(12),
        None,
    )
    .await?;
    if state == "inspect" || plan["decision"] == "inspect" {
        anyhow::bail!("inspect");
    }
    ensure!(plan["decision"] == state, "policy");
    let fields = j.fields(&plan)?;
    let provider_id = plan["providerId"].as_str().context("provider")?;
    let model = plan["model"].as_str().context("model")?;
    let n = fields["n"].as_u64().context("count")?;
    if state == "fixture" {
        ensure!(
            mode(&manager).as_deref() == Some("fixture") && session.db()?.mark_sent(&j.key)?,
            "disabled"
        );
        let sample = assets::fixture(&fields)?;
        return session.db()?.finish(j, "offline-test", sample, n, mid, turn);
    }
    let persisted_model = configured_model(&manager).context("disabled")?;
    let auto_model =
        persisted_model.is_empty() || persisted_model.eq_ignore_ascii_case("auto");
    let configured_binding = format!("{provider_id}/{model}");
    let allow_model_override = !auto_model;
    ensure!(
        if allow_model_override {
            plan["modelOverride"] == true
                && persisted_model.eq_ignore_ascii_case(&configured_binding)
        } else {
            plan["modelOverride"] != true
        },
        "binding"
    );
    ensure!(state == "route", "binding");
    let gateway = gateway::snapshot()?;
    let target = gateway::destination_with_selection(
        &gateway,
        provider_id,
        model,
        !files.is_empty(),
        allow_model_override,
    )?;
    let message = format!(
        "将向第三方 API 发送提示词，可能产生费用。\n供应商 {provider_id} · {}\n模型 {model} · {n} 张\n参考图 {} 张 · 蒙版 {} 张。上传图片会重新编码以去除附加元数据。",
        target.origin().ascii_serialization(),
        j.images.len(),
        usize::from(j.mask.is_some())
    );
    session.approve(message).await?;
    let answer = gateway::submit_with_selection(
        provider_id,
        model,
        &target,
        fields,
        &files,
        allow_model_override,
        || {
            let current_model = configured_model(&manager);
            let model_unchanged = current_model.as_deref().is_some_and(|value| {
                if allow_model_override {
                    value.eq_ignore_ascii_case(&configured_binding)
                } else {
                    value.is_empty() || value.eq_ignore_ascii_case("auto")
                }
            });
            session.current()
                && mode(&manager).as_deref() == Some("route")
                && model_unchanged
                && session
                    .db()
                    .and_then(|db| db.mark_sent(&j.key))
                    .unwrap_or(false)
        },
    )
    .await?;
    ensure!(session.current(), "disabled");
    session.db()?.finish(j, model, answer, n, mid, turn)
}

async fn generate<S: AsyncWrite + Unpin>(session: &Session, s: &mut S, body: &[u8]) -> Result<()> {
    let raw = parse(body);
    let mid = request::id();
    let turn = request::id();
    stream::open(s).await?;
    let Ok(j) = Job::parse(&raw) else {
        let parent = raw["messages"]
            .as_array()
            .and_then(|a| a.last())
            .and_then(|m| m["id"].as_str())
            .and_then(|v| uuid::Uuid::parse_str(v).ok())
            .unwrap_or_default()
            .to_string();
        return stream::failed(
            s,
            &request::id(),
            &mid,
            &turn,
            &parent,
            "图片参数或附件无法安全识别，未发送。",
        )
        .await;
    };
    let claim = session.db().and_then(|db| db.claim(&j));
    match claim {
        Ok(Claim::Existing(r)) => return stream::success(s, &r).await,
        Ok(Claim::Fresh) => {}
        Ok(Claim::Full) => {
            return stream::failed(
                s,
                &j.conversation,
                &mid,
                &turn,
                &j.message,
                "本机图片资料库已满（4 GB），未发送。请先在资料库里删除不要的图片，再清空回收站。",
            )
            .await;
        }
        _ => {
            return stream::failed(
                s,
                &j.conversation,
                &mid,
                &turn,
                &j.message,
                "重复请求或任务状态未知，未再次发送。",
            )
            .await;
        }
    }
    stream::event(s, stream::waiting(&j, &mid, &turn)).await?;
    let key = j.key.clone();
    let result = until_complete(s, run(session, &j, &mid, &turn), Duration::from_secs(12), || {
        // If sending won the race, this update is a no-op. Keep reading the paid result.
        let _ = session.db().and_then(|db| db.cancel_pending(&key));
    })
    .await?;
    match result {
        Ok(value) => stream::success(s, &value).await,
        Err(err) => {
            let _ = session.db().and_then(|db| db.fail(&j.key));
            stream::failed(
                s,
                &j.conversation,
                &mid,
                &turn,
                &j.message,
                failure_message(&err.to_string()),
            )
            .await
        }
    }
}

async fn until_complete<S: AsyncWrite + Unpin, T>(
    s: &mut S,
    task: impl std::future::Future<Output = T>,
    period: Duration,
    on_disconnect: impl FnOnce(),
) -> Result<T> {
    tokio::pin!(task);
    loop {
        tokio::select! {
            value=&mut task=>return Ok(value),
            _=tokio::time::sleep(period)=>{
                let ping=async {s.write_all(b"event: ping\ndata: {}\n\n").await?;s.flush().await};
                if !matches!(tokio::time::timeout(Duration::from_secs(5),ping).await,Ok(Ok(()))) {
                    on_disconnect();
                    return Ok(task.await);
                }
            }
        }
    }
}
