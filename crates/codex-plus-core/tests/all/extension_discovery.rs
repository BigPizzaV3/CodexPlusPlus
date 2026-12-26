use std::io::Write;

use codex_plus_core::extension_discovery::{
    CommunityStore, CuratedFilter, Endpoints, PinnedPackage, SearchRepo, asset_name, community_entry, extract_package,
    manifest_permissions, package_permissions, parse_search_page, pick_latest_tag,
};
use codex_plus_core::user_scripts::UserScriptManager;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::tempdir;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SHA_V1: &str = "1111111111111111111111111111111111111111";
const SHA_HEAD: &str = "2222222222222222222222222222222222222222";

fn manifest(id: &str, version: &str) -> Value {
    json!({
        "id": id,
        "name": "字数统计",
        "version": version,
        "description": "统计输入框字数",
        "renderer": "main.js",
        "hooks": { "PreToolUse": [{ "matcher": "^Bash$", "script": "hooks/guard.mjs" }] },
        "permissions": { "routes": ["/settings/get"] },
        "icon": "icon.png",
    })
}

/// 打一个拓展包压缩包；`top` 非空时包在一层目录里（codeload 的格式）。
fn package_zip(top: &str, manifest: &Value) -> Vec<u8> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default();
        let prefix = if top.is_empty() { String::new() } else { format!("{top}/") };
        for (name, body) in [
            ("codexpp.json", serde_json::to_string(manifest).unwrap()),
            ("main.js", "codexPlus.extension(() => {});".to_string()),
            ("hooks/guard.mjs", "export default async () => ({});".to_string()),
        ] {
            writer.start_file(format!("{prefix}{name}"), options).unwrap();
            writer.write_all(body.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }
    buffer.into_inner()
}

fn search_item(repo: &str) -> Value {
    json!({
        "full_name": repo,
        "html_url": format!("https://github.com/{repo}"),
        "owner": { "login": repo.split('/').next().unwrap(), "avatar_url": "https://avatars.example/a.png" },
        "description": "仓库描述",
        "stargazers_count": 42,
        "license": { "spdx_id": "MIT" },
        "default_branch": "main",
        "pushed_at": "2026-10-28T09:00:00Z",
        "archived": false,
        "fork": false,
    })
}

fn endpoints(server: &MockServer) -> Endpoints {
    Endpoints { api: server.uri(), raw: format!("{}/raw", server.uri()), codeload: format!("{}/codeload", server.uri()), token: None }
}

fn manager(root: &std::path::Path) -> UserScriptManager {
    UserScriptManager::new(root.join("builtin"), root.join("user_scripts"), root.join("user_scripts.json"))
}

async fn mount_listing(server: &MockServer, expect_search: u64) {
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": 4,
            "items": [
                search_item("alice/codexpp-word-count"),
                search_item("bob/not-an-extension"),
                { "full_name": "carol/archived", "archived": true, "fork": false },
                { "full_name": "dave/forked", "archived": false, "fork": true },
            ],
        })))
        .expect(expect_search)
        .mount(server)
        .await;
    let mut listed_manifest = manifest("word-count", "1.1.0");
    listed_manifest["engines"] = json!({
        "codexpp": format!(">={}", codex_plus_core::extension_semver::codexpp_version()),
    });
    Mock::given(method("GET"))
        .and(path("/raw/alice/codexpp-word-count/main/codexpp.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(listed_manifest))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/raw/bob/not-an-extension/main/codexpp.json"))
        .respond_with(ResponseTemplate::new(404))
        .mount(server)
        .await;
}

#[test]
fn search_page_drops_archived_forks_and_unknown_licenses() {
    let mut unknown = search_item("erin/x");
    unknown["license"] = json!({ "spdx_id": "NOASSERTION" });
    let raw = json!({
        "total_count": 3,
        "items": [unknown, { "full_name": "a/b", "archived": true }, { "full_name": "c/d", "fork": true }],
    });
    let (repos, total) = parse_search_page(&raw).unwrap();
    assert_eq!(total, 3);
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].repo, "erin/x");
    assert_eq!(repos[0].license, "");
    assert_eq!(repos[0].stars, 42);
}

#[test]
fn latest_tag_prefers_highest_stable_semver() {
    assert_eq!(pick_latest_tag(["v1.2.0", "v1.10.0", "v1.9.9", "latest"]).as_deref(), Some("v1.10.0"));
    assert_eq!(pick_latest_tag(["v2.0.0-beta.1", "v1.0.0"]).as_deref(), Some("v1.0.0"));
    assert_eq!(pick_latest_tag(["v2.0.0-beta.1", "v2.0.0-beta.2"]).as_deref(), Some("v2.0.0-beta.2"));
    assert_eq!(pick_latest_tag(["v2.0.0-rc.10", "v2.0.0-rc.9"]).as_deref(), Some("v2.0.0-rc.10"));
    assert_eq!(pick_latest_tag(["v1.0.0-beta.8.20", "v1.0.0-beta.8.9", "v1.0.0-beta.7.rc"]).as_deref(), Some("v1.0.0-beta.8.20"));
    assert_eq!(pick_latest_tag(["v1.0.0-10", "v1.0.0-rc.1"]).as_deref(), Some("v1.0.0-rc.1"));
    assert_eq!(pick_latest_tag(["1.0.0", "release"]), None);
}

/// 安装确认框读的就是这份摘要：清单里每一种「装上就会干活」的声明都要出现，
/// 否则只声明它的包会显示成「没有声明任何能力」。
#[test]
fn permissions_cover_every_capability_a_manifest_can_declare() {
    // 只声明一种能力的清单，以及摘要里应当出现的那一项。
    let cases: Vec<(Value, &str, Value)> = vec![
        (json!({ "backend": { "script": "backend/main.mjs", "http": true } }), "backend", json!("backend/main.mjs")),
        (json!({ "backend": { "script": "backend/main.mjs", "http": true } }), "backendHttp", json!(true)),
        (json!({ "schedules": [{ "method": "tick", "everyMinutes": 5 }] }), "schedules", json!(1)),
        (json!({ "launch": { "before": "launch/before.mjs" } }), "launchBefore", json!("launch/before.mjs")),
        (json!({ "launch": { "after": "launch/after.mjs" } }), "launchAfter", json!("launch/after.mjs")),
        (json!({ "launch": { "args": ["--force-dark-mode"] } }), "launchArgs", json!(["--force-dark-mode"])),
        (json!({ "mcpServers": { "files": { "command": "node", "args": ["server.mjs"] } } }), "mcpServers", json!(["files"])),
        (json!({ "dsh": "plugin" }), "dsh", json!("plugin")),
        (json!({ "hooks": { "Stop": [{ "script": "hooks/stop.mjs" }] } }), "hooks", json!([{ "event": "Stop", "matcher": "" }])),
        (json!({ "toolPipeline": { "preExecute": [{ "script": "a.mjs" }], "postExecute": [{ "script": "b.mjs" }] } }), "toolPipeline", json!(2)),
        (json!({ "gateway": { "request": [{ "script": "g.mjs" }] } }), "gatewayRequest", json!(1)),
        (json!({ "gateway": { "response": [{ "script": "g.mjs" }] } }), "gatewayResponse", json!(1)),
        (json!({ "gateway": { "error": [{ "script": "g.mjs" }] } }), "gatewayError", json!(1)),
        (json!({ "gateway": { "replaces": ["builtin:auth-headers"] } }), "gatewayReplaces", json!(["builtin:auth-headers"])),
        (json!({ "providers": [{ "id": "acme", "name": "Acme" }] }), "providers", json!(["Acme"])),
        (json!({ "tools": [{ "name": "count", "script": "tools/count.mjs" }] }), "tools", json!(["count"])),
        (json!({ "skills": ["skills/review"] }), "skills", json!(["skills/review"])),
        (json!({ "agents": [{ "name": "reviewer" }] }), "agents", json!(["reviewer"])),
        (json!({ "prompts": [{ "name": "summarize" }] }), "prompts", json!(["summarize"])),
        (json!({ "instructions": "Always answer in haiku." }), "instructions", json!(true)),
        (json!({ "replaces": ["native-fast"] }), "replaces", json!(["native-fast"])),
        (json!({ "manager": { "page": "panel.html", "replaces": ["gatewayUsage"] } }), "managerReplaces", json!(["gatewayUsage"])),
        (json!({ "manager": { "page": "panel.html", "data": ["requestLogs"] } }), "managerData", json!(["requestLogs"])),
        (json!({ "permissions": { "routes": ["/usage/history"] } }), "routes", json!(["/usage/history"])),
        (json!({ "preload": { "scripts": ["early.js"], "reloadOnLaunch": true } }), "preload", json!(["early.js"])),
        (json!({ "preload": "early.js" }), "preload", json!(["early.js"])),
        (json!({ "renderer": ["main.js"] }), "renderer", json!(["main.js"])),
        (json!({ "claudeDesktop": { "renderer": "main.js" } }), "claudeRenderer", json!(["main.js"])),
        (json!({ "claudeDesktop": { "styles": ["ui.css"] } }), "claudeStyles", json!(["ui.css"])),
        (json!({ "claudeDesktop": { "methods": ["refresh"] } }), "claudeMethods", json!(["refresh"])),
        (json!({ "claudeDesktop": { "buttons": [{ "id": "review" }] } }), "claudeButtons", json!(["review"])),
        (json!({ "claudeDesktop": { "tools": [{ "name": "count" }] } }), "claudeTools", json!(["count"])),
        (json!({ "claudeDesktop": { "events": { "session.start": "init" } } }), "claudeEvents", json!(["session.start"])),
    ];
    // 什么都没声明时，每一项都是「空」；下面据此判断某项有没有被报出来。
    let empty = manifest_permissions(&json!({ "id": "x" }));
    for (manifest, key, expected) in &cases {
        let permissions = manifest_permissions(manifest);
        assert_eq!(&permissions[*key], expected, "{manifest} 应当报出 {key}");
        assert_ne!(permissions[*key], empty[*key], "{key} 报出来的值不能和「没声明」一样");
    }
    // 摘要里的每一项都有用例守着：以后加了新项却没写用例，这里会失败。
    let covered = cases.iter().map(|(_, key, _)| *key).collect::<std::collections::BTreeSet<_>>();
    let keys = empty.as_object().unwrap().keys().map(String::as_str).collect::<std::collections::BTreeSet<_>>();
    assert_eq!(keys, covered);
}

/// 清单没写 `skills` 时，包里的 `skills/<名字>/SKILL.md` 装上后也会同步进 Codex，确认框要列出来。
#[test]
fn package_permissions_list_skills_discovered_from_the_package_directory() {
    let temp = tempdir().unwrap();
    let dir = temp.path();
    std::fs::create_dir_all(dir.join("skills/review")).unwrap();
    std::fs::write(dir.join("skills/review/SKILL.md"), "# review").unwrap();
    std::fs::create_dir_all(dir.join("skills/not-a-skill")).unwrap();
    let manifest = json!({ "id": "x", "renderer": "main.js" });
    assert_eq!(manifest_permissions(&manifest)["skills"], json!([]));
    assert_eq!(package_permissions(&manifest, dir)["skills"], json!(["review"]));
    // 清单写了 skills 就以清单为准（加载器也是这样）。
    let declared = json!({ "id": "x", "skills": [] });
    assert_eq!(package_permissions(&declared, dir)["skills"], json!([]));
}

#[test]
fn community_entry_reads_manifest_and_flags_newer_engines() {
    let (repos, _) = parse_search_page(&json!({ "items": [search_item("alice/word-count")] })).unwrap();
    let repo: &SearchRepo = &repos[0];
    let entry = community_entry(repo, "https://raw.example", &manifest("word-count", "1.0.0")).unwrap();
    assert_eq!(entry.id, "word-count");
    assert_eq!(entry.description, "统计输入框字数");
    assert_eq!(entry.license, "MIT");
    assert!(entry.compatible);
    assert_eq!(entry.icon, "https://raw.example/alice/word-count/main/icon.png");
    assert_eq!(entry.permissions["hooks"][0]["event"], "PreToolUse");
    assert_eq!(entry.permissions["hooks"][0]["matcher"], "^Bash$");
    assert_eq!(entry.permissions["routes"][0], "/settings/get");
    assert_eq!(entry.permissions["renderer"][0], "main.js");

    let mut newer = manifest("word-count", "2.0.0");
    newer["engines"] = json!({ "codexpp": 99 });
    assert!(!community_entry(repo, "", &newer).unwrap().compatible);

    let mut bad = manifest("bad id", "1.0.0");
    assert!(community_entry(repo, "", &bad).is_err());
    bad = manifest("ok", "");
    assert!(community_entry(repo, "", &bad).is_err());
}

#[test]
fn community_entry_accepts_semver_ranges_and_preserves_engine_requirement() {
    let (repos, _) = parse_search_page(&json!({ "items": [search_item("alice/word-count")] })).unwrap();
    let current = codex_plus_core::extension_semver::codexpp_version();
    let mut package = manifest("word-count", "1.0.0");
    for (requirement, compatible) in [(format!(">={current}"), true), (format!("<{current}"), false)] {
        package["engines"] = json!({ "codexpp": requirement });
        let entry = community_entry(&repos[0], "", &package).unwrap();
        assert_eq!(entry.compatible, compatible);
        let saved = serde_json::to_value(&entry).unwrap();
        assert_eq!(saved["engine"], requirement);
        let restored: codex_plus_core::extension_discovery::CommunityEntry =
            serde_json::from_value(saved).unwrap();
        assert_eq!(restored, entry, "版本范围经过磁盘缓存后仍保留");
    }
    for invalid in [json!("not-a-version"), json!(true), json!({}), json!(-1)] {
        package["engines"] = json!({ "codexpp": invalid });
        assert!(community_entry(&repos[0], "", &package).is_err());
    }
}

#[test]
fn extract_rejects_unsafe_or_mismatched_packages() {
    let root = tempdir().unwrap();
    // codeload 格式：唯一顶层目录被剥掉。
    let dest = root.path().join("ok");
    extract_package(&package_zip("repo-sha", &manifest("word-count", "1.0.0")), "word-count", &dest).unwrap();
    assert!(dest.join("codexpp.json").is_file());
    assert!(dest.join("hooks/guard.mjs").is_file());

    // 在 Finder 里压缩的附件：包根在一层目录里，旁边多一个 __MACOSX。
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("word-count/codexpp.json", options).unwrap();
        writer.write_all(serde_json::to_string(&manifest("word-count", "1.0.0")).unwrap().as_bytes()).unwrap();
        writer.start_file("__MACOSX/word-count/._codexpp.json", options).unwrap();
        writer.finish().unwrap();
    }
    let finder = root.path().join("finder");
    extract_package(&buffer.into_inner(), "word-count", &finder).unwrap();
    assert!(finder.join("codexpp.json").is_file());
    assert!(!finder.join("__MACOSX").exists());

    let mismatch = extract_package(&package_zip("", &manifest("other", "1.0.0")), "word-count", &root.path().join("m"));
    assert!(format!("{:#}", mismatch.unwrap_err()).contains("不一致"));

    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("codexpp.json", options).unwrap();
        writer.write_all(serde_json::to_string(&manifest("word-count", "1.0.0")).unwrap().as_bytes()).unwrap();
        writer.add_symlink("main.js", "/etc/passwd", options).unwrap();
        writer.finish().unwrap();
    }
    let symlink = extract_package(&buffer.into_inner(), "word-count", &root.path().join("s"));
    assert!(format!("{:#}", symlink.unwrap_err()).contains("软链"));

    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        writer.start_file("README.md", zip::write::SimpleFileOptions::default()).unwrap();
        writer.finish().unwrap();
    }
    let missing = extract_package(&buffer.into_inner(), "word-count", &root.path().join("n"));
    assert!(format!("{:#}", missing.unwrap_err()).contains("codexpp.json"));
}

#[tokio::test]
async fn remote_readme_is_bounded_unauthenticated_and_pinned_when_requested() {
    use codex_plus_core::extension_discovery::repository_readme;
    let server = MockServer::start().await;
    let mut endpoints = endpoints(&server);
    endpoints.token = Some("unused-test-token".into());
    Mock::given(method("GET"))
        .and(path("/repos/alice/notes/readme"))
        .and(header("accept", "application/vnd.github.raw+json"))
        .and(query_param("ref", SHA_V1))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(600 * 1024)))
        .expect(1)
        .mount(&server)
        .await;
    let readme = repository_readme(&endpoints, "alice/notes", Some(SHA_V1)).await.unwrap();
    assert_eq!(readme["truncated"], true);
    assert_eq!(readme["markdown"].as_str().unwrap().len(), 512 * 1024);
    assert_eq!(readme["baseUrl"], format!("{}/alice/notes/{SHA_V1}/", endpoints.raw));
    let empty = repository_readme(&endpoints, "alice/missing", None).await.unwrap();
    assert_eq!(empty["markdown"], "");
    assert!(repository_readme(&endpoints, "alice/../notes", None).await.is_err());
    assert!(repository_readme(&endpoints, "alice/notes", Some("main")).await.is_err());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| !request.headers.contains_key("authorization")));
}

#[tokio::test]
async fn listing_is_cached_and_falls_back_when_github_fails() {
    let root = tempdir().unwrap();
    let server = MockServer::start().await;
    mount_listing(&server, 1).await;
    let store = CommunityStore::new(root.path());
    let manager = manager(root.path());

    let first = store.list(&endpoints(&server), &manager, false).await;
    let entries = first["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{first}");
    assert_eq!(entries[0]["repo"], "alice/codexpp-word-count");
    assert_eq!(entries[0]["installed"], Value::Null);
    // 缓存未过期，第二次不再搜索（expect(1) 在 server 释放时校验）。
    let second = store.list(&endpoints(&server), &manager, false).await;
    assert_eq!(second["entries"], first["entries"]);
    assert_eq!(second["stale"], false);
    // 本机就是源码（一键发布写回了 repository）：没有安装记录，也算已有，渠道是 local。
    let source = manager.user_dir().join("word-count");
    std::fs::create_dir_all(&source).unwrap();
    let mut local = manifest("word-count", "1.2.0");
    local["repository"] = json!("https://github.com/Alice/codexpp-word-count.git");
    std::fs::write(source.join("codexpp.json"), serde_json::to_string(&local).unwrap()).unwrap();
    let own = store.list(&endpoints(&server), &manager, false).await;
    assert_eq!(own["entries"][0]["installed"]["channel"], "local", "{own}");
    assert_eq!(own["entries"][0]["installed"]["version"], "1.2.0");
    // repository 指向别的仓库就不算。
    local["repository"] = json!("bob/codexpp-word-count");
    std::fs::write(source.join("codexpp.json"), serde_json::to_string(&local).unwrap()).unwrap();
    let other = store.list(&endpoints(&server), &manager, false).await;
    assert_eq!(other["entries"][0]["installed"], Value::Null);
    std::fs::remove_file(source.join("codexpp.json")).unwrap();

    // 强制刷新时 GitHub 失败：退回上次的列表并标注。
    let down = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .respond_with(ResponseTemplate::new(403).insert_header("x-ratelimit-remaining", "0"))
        .mount(&down)
        .await;
    let stale = store.list(&endpoints(&down), &manager, true).await;
    assert_eq!(stale["stale"], true);
    assert_eq!(stale["entries"], first["entries"]);
    assert!(stale["message"].as_str().unwrap().contains("限流"), "{stale}");

    // 作者下架 / 删除后从缓存里拿掉（大小写不敏感），不用等缓存过期。
    store.forget_repo("Alice/codexpp-word-count").unwrap();
    let forgotten = store.list(&endpoints(&down), &manager, false).await;
    assert!(forgotten["entries"].as_array().unwrap().is_empty(), "{forgotten}");

    store.set_enabled(false).unwrap();
    let off = store.list(&endpoints(&down), &manager, true).await;
    assert_eq!(off["enabled"], false);
    assert!(off["entries"].as_array().unwrap().is_empty());
}

#[test]
fn installs_and_remixes_isolate_switches_and_source_settings() {
    let root = tempdir().unwrap();
    let store = CommunityStore::new(root.path());
    let manager = manager(root.path()).with_settings_path(root.path().join("settings.json"));
    manager.set_claude_extensions_enabled(true).unwrap();
    let stage = |token: &str, repo: &str| {
        let staging = root.path().join(".extension_staging").join(token);
        let package = staging.join("user/dual");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("codexpp.json"), json!({
            "id": "dual", "version": token, "renderer": "main.js",
            "claudeDesktop": {"renderer": "main.js"},
            "config": {"sample": {"type": "string", "secret": true}}
        }).to_string()).unwrap();
        std::fs::write(package.join("main.js"), "// fixture").unwrap();
        let state = store.load_state();
        let digest = state.installs.get("dual").and_then(|record| record.package_digest.as_deref());
        std::fs::write(staging.join("prepare.json"), json!({
            "id": "dual", "version": token, "repo": repo, "localDigest": digest
        }).to_string()).unwrap();
    };
    stage("v1", "alice/dual");
    store.install(&manager, "v1", false, false).unwrap();
    let first = manager.load_config();
    assert!(!first.scripts["user:dual"] && !first.claude_scripts["user:dual"]);
    assert!(manager.enabled_claude_page_packages().is_empty());
    manager.update_extension_config("user:dual", json!({"sample":"fixture"}).as_object().unwrap()).unwrap();
    manager.set_claude_script_enabled("user:dual", true).unwrap();
    stage("v2", "Alice/dual");
    store.install(&manager, "v2", false, false).unwrap();
    let updated = manager.load_config();
    assert!(!updated.scripts["user:dual"] && updated.claude_scripts["user:dual"]);
    assert_eq!(updated.configs["user:dual"]["sample"], "fixture");
    let remix = store.remix_local(&manager, "dual", None).unwrap();
    let key = remix["key"].as_str().unwrap();
    let cloned = manager.load_config();
    assert!(!cloned.scripts[key] && !cloned.claude_scripts[key]);
    let enabled = manager.enabled_claude_page_packages();
    assert_eq!(enabled.len(), 1);
    assert_eq!(enabled[0].key, "user:dual");

    // 旧版已装的包可能没有单独写入 Claude 开关，升级后沿用其生效值。
    let mut legacy = cloned;
    legacy.claude_scripts.remove("user:dual");
    manager.save_config(&legacy).unwrap();
    stage("legacy", "alice/dual");
    store.install(&manager, "legacy", false, false).unwrap();
    assert_eq!(manager.enabled_claude_page_packages().len(), 1);
    stage("v3", "bob/dual");
    store.install(&manager, "v3", false, true).unwrap();
    assert!(!manager.load_config().configs.contains_key("user:dual"));
    assert!(!manager.load_config().claude_scripts["user:dual"]);
    assert!(manager.enabled_claude_page_packages().is_empty());
    manager.update_extension_config("user:dual", json!({"sample":"second"}).as_object().unwrap()).unwrap();
    // 目录移走后若无法清理来源记录，文件与已保存的配置一起恢复。
    let state_path = root.path().join("extension_community.json");
    let state = std::fs::read(&state_path).unwrap();
    std::fs::write(&state_path, "{broken").unwrap();
    assert!(manager.delete_user_script_with_trash("user:dual", &root.path().join("trash")).is_err());
    assert!(manager.user_dir().join("dual/main.js").is_file());
    assert_eq!(manager.load_config().configs["user:dual"]["sample"], "second");
    std::fs::write(&state_path, state).unwrap();
    manager.delete_user_script_with_trash("user:dual", &root.path().join("trash")).unwrap();
    assert!(!manager.load_config().configs.contains_key("user:dual"));
    stage("v4", "charlie/dual");
    store.install(&manager, "v4", true, false).unwrap();
    assert!(!manager.load_config().configs.contains_key("user:dual"));
    assert_eq!(manager.enabled_claude_page_packages().len(), 1);
}

#[tokio::test]
async fn disabled_community_survives_individual_bad_records_and_allows_switch_writes() {
    let root = tempdir().unwrap();
    let store = CommunityStore::new(root.path());
    let server = MockServer::start().await;
    let path = root.path().join("extension_community.json");
    let raw = json!({"enabled":false,"installs":{
        "bad": {"installedAt":"bad"},
        "good": {"repo":"alice/good","version":"1","sha":SHA_V1,"installedAt":1}
    }});
    std::fs::write(&path, raw.to_string()).unwrap();
    let listing = store.list(&endpoints(&server), &manager(root.path()), true).await;
    assert_eq!(listing["enabled"], false);
    assert!(listing["message"].as_str().unwrap().contains("bad"));
    assert!(server.received_requests().await.unwrap().is_empty());
    assert!(store.load_state().installs.contains_key("good"));
    for enabled in [true, false] {
        store.set_enabled(enabled).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["enabled"], enabled);
        assert_eq!(saved["installs"], raw["installs"]);
    }
}

#[test]
fn renderer_only_update_requests_cleanup_of_previous_codex_resources() {
    use std::fs;
    let root = tempdir().unwrap();
    let home = root.path().join("codex");
    let store = CommunityStore::new(root.path());
    let manager = manager(root.path());
    let mut digest = None;
    for version in ["1.0.0", "2.0.0"] {
        let token = version.replace('.', "-");
        let staging = root.path().join(".extension_staging").join(&token);
        let candidate = staging.join("user/demo");
        fs::create_dir_all(&candidate).unwrap();
        let mut manifest = json!({"id": "demo", "version": version, "renderer": "renderer.js"});
        if version == "1.0.0" {
            manifest["mcpServers"] = json!({"docs": {"command": "demo"}});
            manifest["instructions"] = json!("demo instructions");
        }
        fs::write(candidate.join("codexpp.json"), manifest.to_string()).unwrap();
        fs::write(candidate.join("renderer.js"), "// demo").unwrap();
        fs::write(staging.join("prepare.json"), json!({
            "id": "demo", "repo": "alice/demo", "version": version, "localDigest": digest
        }).to_string()).unwrap();
        let result = store.install(&manager, &token, true, false).unwrap();
        assert_eq!(result["hooks"], true);
        digest = store.load_state().installs["demo"].package_digest.clone();
        codex_plus_core::extension_codex::sync(&home, &manager, &manager.enabled_codex_assets().unwrap()).unwrap();
        let installed = version == "1.0.0";
        assert_eq!(fs::read_to_string(home.join("config.toml")).unwrap().contains("demo-docs"), installed);
        assert_eq!(fs::read_to_string(home.join("AGENTS.md")).unwrap().contains("demo instructions"), installed);
    }
}

#[test]
fn failed_install_record_preserves_package_switches_and_staging_for_retry() {
    use std::fs;
    let root = tempdir().unwrap();
    let store = CommunityStore::new(root.path());
    let manager = manager(root.path());
    let record = root.path().join("extension_community.json");
    let stage = |token: &str, version: &str, digest: Option<&str>| {
        let staging = root.path().join(".extension_staging").join(token);
        let candidate = staging.join("user/demo");
        fs::create_dir_all(&candidate).unwrap();
        fs::write(candidate.join("codexpp.json"), json!({
            "id": "demo", "version": version, "renderer": "renderer.js"
        }).to_string()).unwrap();
        fs::write(candidate.join("renderer.js"), format!("// {version}")).unwrap();
        fs::write(staging.join("prepare.json"), json!({
            "id": "demo", "repo": "alice/demo", "version": version, "localDigest": digest
        }).to_string()).unwrap();
        candidate
    };
    let first = stage("first", "1.0.0", None);
    fs::create_dir(&record).unwrap();
    assert!(store.install(&manager, "first", true, false).is_err());
    assert!(!manager.user_dir().join("demo").exists());
    assert!(!manager.config_path().exists());
    assert!(first.join("renderer.js").is_file());
    fs::remove_dir(&record).unwrap();
    store.install(&manager, "first", false, false).unwrap();
    assert_eq!(manager.load_config().scripts.get("user:demo"), Some(&false));

    #[cfg(unix)]
    {
        let installed = store.load_state();
        let update = stage("update", "2.0.0", installed.installs["demo"].package_digest.as_deref());
        let original = fs::read(manager.config_path()).unwrap();
        let saved = root.path().join("record-before");
        fs::rename(&record, &saved).unwrap();
        // 首次读状态也会命中 NotFound；写入时拒绝覆盖悬空链接，触发开关和目录的回滚。
        std::os::unix::fs::symlink(root.path().join("missing"), &record).unwrap();
        assert!(store.install(&manager, "update", true, true).is_err());
        assert_eq!(fs::read(manager.config_path()).unwrap(), original);
        let entry = manager.user_dir().join("demo/renderer.js");
        assert_eq!(fs::read_to_string(&entry).unwrap(), "// 1.0.0");
        assert_eq!(fs::read_to_string(update.join("renderer.js")).unwrap(), "// 2.0.0");
        fs::remove_file(&record).unwrap();
        fs::rename(saved, &record).unwrap();
        store.install(&manager, "update", true, false).unwrap();
        assert_eq!(fs::read_to_string(entry).unwrap(), "// 2.0.0");
        assert_eq!(store.load_state().installs["demo"].version, "2.0.0");
        assert_eq!(manager.load_config().scripts.get("user:demo"), Some(&true));
        assert!(!update.exists());
    }
}

#[tokio::test]
async fn compatibility_uses_the_selected_release_instead_of_an_unreleased_default_branch() {
    let temp = tempdir().unwrap();
    let manager = manager(temp.path());
    let store = CommunityStore::new(temp.path());
    let server = MockServer::start().await;
    let endpoints = endpoints(&server);
    let repo = "alice/notes";
    let mut future = manifest("notes", "2.0.0");
    future["engines"] = json!({"codexpp": ">=900.0.0"});
    let stable = manifest("notes", "1.0.0");
    for (url, body) in [
        ("/search/repositories".to_owned(), json!({"items":[search_item(repo)],"total_count":1})),
        (format!("/repos/{repo}"), search_item(repo)),
        (format!("/raw/{repo}/main/codexpp.json"), future.clone()),
        (format!("/repos/{repo}/releases/latest"), json!({"tag_name":"v1.0.0","assets":[]})),
        (format!("/repos/{repo}/commits/v1.0.0"), json!({"sha":SHA_V1})),
        (format!("/raw/{repo}/{SHA_V1}/codexpp.json"), stable.clone()),
    ] {
        Mock::given(method("GET")).and(path(url)).respond_with(ResponseTemplate::new(200).set_body_json(body)).mount(&server).await;
    }
    let archive = Mock::given(method("GET")).and(path(format!("/codeload/{repo}/zip/{SHA_V1}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(package_zip("notes-v1", &stable)))
        .mount_as_scoped(&server).await;
    let direct = store.prepare(&endpoints, &manager, repo).await.unwrap();
    assert_eq!(direct["version"], "1.0.0");
    let listed = store.list(&endpoints, &manager, false).await;
    assert_eq!(listed["entries"][0]["compatible"], true, "{listed}");
    assert_eq!(listed["entries"][0]["version"], "1.0.0");
    assert_eq!(listed["entries"][0]["defaultBranch"], "main");
    let prepared = store.prepare(&endpoints, &manager, repo).await.unwrap();
    assert_eq!(prepared["version"], "1.0.0");
    drop(archive);
    Mock::given(method("GET")).and(path(format!("/codeload/{repo}/zip/{SHA_V1}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(package_zip("notes-v1", &future))).mount(&server).await;
    let error = store.prepare(&endpoints, &manager, repo).await.unwrap_err();
    assert!(error.to_string().contains(">=900.0.0"), "{error:#}");
}

#[tokio::test]
async fn incompatible_tag_source_cannot_disable_a_compatible_release_asset() {
    let temp = tempdir().unwrap();
    let manager = manager(temp.path());
    let store = CommunityStore::new(temp.path());
    let server = MockServer::start().await;
    let endpoints = endpoints(&server);
    let repo = "alice/notes";
    let mut source = manifest("notes", "1.0.0");
    source["engines"] = json!({"codexpp": ">=900.0.0"});
    let asset = json!({
        "name": asset_name("notes", "v1.0.0"),
        "browser_download_url": format!("{}/assets/notes.zip", server.uri()),
    });
    for (url, body) in [
        ("/search/repositories".to_owned(), json!({"items":[search_item(repo)],"total_count":1})),
        (format!("/raw/{repo}/main/codexpp.json"), source.clone()),
        (format!("/raw/{repo}/{SHA_V1}/codexpp.json"), source),
        (format!("/repos/{repo}/releases/latest"), json!({"tag_name":"v1.0.0","assets":[asset]})),
        (format!("/repos/{repo}/commits/v1.0.0"), json!({"sha":SHA_V1})),
    ] {
        Mock::given(method("GET")).and(path(url)).respond_with(ResponseTemplate::new(200).set_body_json(body)).mount(&server).await;
    }
    Mock::given(method("GET")).and(path("/assets/notes.zip"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(package_zip("", &manifest("notes", "1.0.0"))))
        .expect(1).mount(&server).await;
    let listing = store.list(&endpoints, &manager, false).await;
    assert_eq!(listing["entries"][0]["compatible"], true, "{listing}");
    assert_eq!(listing["entries"][0]["engine"], Value::Null);
    let prepared = store.prepare(&endpoints, &manager, repo).await.unwrap();
    assert_eq!(prepared["fromAsset"], true);
}

#[tokio::test]
async fn installs_release_asset_pinned_to_tag_commit() {
    let root = tempdir().unwrap();
    let server = MockServer::start().await;
    mount_listing(&server, 1).await;
    let mut release_manifest = manifest("word-count", "1.0.0");
    release_manifest["engines"] = json!({
        "codexpp": format!(">={}", codex_plus_core::extension_semver::codexpp_version()),
    });
    let asset = package_zip("", &release_manifest);
    let digest = format!("sha256:{:x}", Sha256::digest(&asset));
    Mock::given(method("GET"))
        .and(path("/repos/alice/codexpp-word-count/releases/latest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tag_name": "v1.0.0",
            "assets": [
                { "name": "other.zip", "browser_download_url": format!("{}/assets/other.zip", server.uri()) },
                { "name": asset_name("word-count", "v1.0.0"),
                  "browser_download_url": format!("{}/assets/word-count.zip", server.uri()), "digest": digest },
            ],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/alice/codexpp-word-count/commits/v1.0.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "sha": SHA_V1 })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/assets/word-count.zip"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(asset))
        .expect(2)
        .mount(&server)
        .await;
    let store = CommunityStore::new(root.path());
    let manager = manager(root.path());
    let endpoints = endpoints(&server);
    let listing = store.list(&endpoints, &manager, false).await;
    assert_eq!(listing["entries"][0]["engine"], release_manifest["engines"]["codexpp"]);
    assert_eq!(listing["entries"][0]["compatible"], true);

    // 列表里是默认分支的 1.1.0，实际装的是 release 的 1.0.0：权限按实际版本给。
    let prepared = store.prepare(&endpoints, &manager, "alice/codexpp-word-count").await.unwrap();
    assert_eq!(prepared["version"], "1.0.0");
    assert_eq!(prepared["tag"], "v1.0.0");
    assert_eq!(prepared["sha"], SHA_V1);
    assert_eq!(prepared["fromAsset"], true);
    assert_eq!(prepared["fromDefaultBranch"], false);
    assert_eq!(prepared["conflict"], Value::Null);
    assert_eq!(prepared["permissions"]["hooks"][0]["event"], "PreToolUse");
    assert_eq!(prepared["previousPermissions"], Value::Null, "本机没装过：没有可比的旧版本");
    // 暂存期间还没进用户目录。
    assert!(!root.path().join("user_scripts/word-count").exists());

    let installed = store.install(&manager, prepared["token"].as_str().unwrap(), false, false).unwrap();
    assert_eq!(installed["hooks"], true);
    assert!(root.path().join("user_scripts/word-count/codexpp.json").is_file());
    let config = manager.load_config();
    assert_eq!(config.scripts.get("user:word-count"), Some(&false), "默认不启用");
    let state = store.load_state();
    let record = &state.installs["word-count"];
    assert_eq!(record.repo, "alice/codexpp-word-count");
    assert_eq!(record.sha, SHA_V1);
    assert!(record.from_asset);
    // 暂存令牌用过即失效。
    assert!(store.install(&manager, prepared["token"].as_str().unwrap(), false, false).is_err());

    let listed = store.list(&endpoints, &manager, false).await;
    assert_eq!(listed["entries"][0]["installed"]["version"], "1.0.0");
    assert_eq!(listed["entries"][0]["installed"]["sha"], SHA_V1);
    let inventory = manager.inventory().unwrap();
    let package = &inventory["scripts"][0]["package"];
    assert_eq!(package["repo"], "alice/codexpp-word-count");
    assert_eq!(package["channel"], "community");

    let file = manager.user_dir().join("word-count/codexpp.json");
    release_manifest["version"] = json!("1.5.0");
    std::fs::write(&file, release_manifest.to_string()).unwrap();
    let modified = store.list(&endpoints, &manager, false).await;
    assert_eq!(modified["entries"][0]["installed"]["version"], "1.5.0");
    assert_eq!(modified["entries"][0]["installed"]["channel"], "local");
    let prepared = store.prepare(&endpoints, &manager, "alice/codexpp-word-count").await.unwrap();
    assert_eq!(prepared["conflict"]["source"], "local");
    assert!(store.install(&manager, prepared["token"].as_str().unwrap(), false, false).is_err());

    release_manifest["repository"] = json!("https://github.com/bob/fork.git");
    std::fs::write(&file, release_manifest.to_string()).unwrap();
    let listing = store.list(&endpoints, &manager, false).await;
    assert!(listing["entries"][0]["installed"].is_null(), "同 id 不同仓库不能操作本地副本");
    let market = codex_plus_core::script_market::parse_market_manifest(json!({"packages": [
        {"id": "word-count", "repo": "alice/codexpp-word-count", "sha": SHA_V1},
        {"id": "word-count", "repo": "Bob/Fork", "sha": SHA_HEAD}
    ]})).unwrap();
    let (packages, _) = codex_plus_core::script_market::market_packages_payload(&manager, &market);
    assert_eq!(packages[0]["installed"], false);
    assert_eq!(packages[1]["localSource"], true);
    assert_eq!(packages[1]["installedVersion"], "1.5.0");
    assert_eq!(packages[1]["updateAvailable"], false);
    manager.delete_user_script_with_trash("user:word-count", &root.path().join("trash")).unwrap();
    assert!(!store.load_state().installs.contains_key("word-count"));
}

#[tokio::test]
async fn falls_back_to_default_branch_and_guards_local_conflicts() {
    let root = tempdir().unwrap();
    let server = MockServer::start().await;
    mount_listing(&server, 1).await;
    Mock::given(method("GET"))
        .and(path("/repos/alice/codexpp-word-count/releases/latest"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/alice/codexpp-word-count/tags"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "name": "nightly" }])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/alice/codexpp-word-count/commits/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "sha": SHA_HEAD })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/codeload/alice/codexpp-word-count/zip/{SHA_HEAD}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(package_zip("codexpp-word-count-2222", &manifest("word-count", "1.1.0"))))
        .mount(&server)
        .await;
    let store = CommunityStore::new(root.path());
    let manager = manager(root.path());
    let endpoints = endpoints(&server);
    store.list(&endpoints, &manager, false).await;

    // 本机已有一个手写的同 id 拓展（只有页面脚本，没有钩子）。
    let local = root.path().join("user_scripts/word-count");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(local.join("codexpp.json"), json!({ "id": "word-count", "version": "0.1.0", "renderer": "main.js" }).to_string()).unwrap();
    std::fs::write(local.join("main.js"), "// 手写版本").unwrap();

    let prepared = store.prepare(&endpoints, &manager, "alice/codexpp-word-count").await.unwrap();
    // 带上本机那一版的能力，确认框据此标出新版本多了钩子和路由。
    assert_eq!(prepared["previousPermissions"]["renderer"], json!(["main.js"]));
    assert_eq!(prepared["previousPermissions"]["hooks"], json!([]));
    assert_eq!(prepared["permissions"]["hooks"][0]["event"], "PreToolUse");
    assert_eq!(prepared["fromDefaultBranch"], true);
    assert_eq!(prepared["tag"], Value::Null);
    assert_eq!(prepared["sha"], SHA_HEAD);
    assert_eq!(prepared["fromAsset"], false);
    assert_eq!(prepared["conflict"]["source"], "local");
    let token = prepared["token"].as_str().unwrap();

    let refused = store.install(&manager, token, true, false).unwrap_err();
    assert!(format!("{refused:#}").contains("确认替换"));
    assert_eq!(std::fs::read_to_string(local.join("main.js")).unwrap(), "// 手写版本");

    std::fs::write(local.join("main.js"), "// 确认后编辑").unwrap();
    let stale = store.install(&manager, token, true, true).unwrap_err();
    assert!(stale.to_string().contains("文件已变化"));
    assert_eq!(std::fs::read_to_string(local.join("main.js")).unwrap(), "// 确认后编辑");
    std::fs::write(local.join("main.js"), "// 手写版本").unwrap();
    let installed = store.install(&manager, token, true, true).unwrap();
    let backup = std::path::PathBuf::from(installed["backup"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(backup.join("main.js")).unwrap(), "// 手写版本");
    assert_eq!(std::fs::read_to_string(local.join("main.js")).unwrap(), "codexPlus.extension(() => {});");
    assert_eq!(manager.load_config().scripts.get("user:word-count"), Some(&true));
    assert!(store.load_state().installs["word-count"].from_default_branch);
}

#[tokio::test]
async fn rejects_asset_with_wrong_digest_and_invalid_packages() {
    let root = tempdir().unwrap();
    let server = MockServer::start().await;
    mount_listing(&server, 1).await;
    Mock::given(method("GET"))
        .and(path("/repos/alice/codexpp-word-count/releases/latest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tag_name": "v1.0.0",
            "assets": [{ "name": asset_name("word-count", "v1.0.0"),
                "browser_download_url": format!("{}/assets/word-count.zip", server.uri()),
                "digest": format!("sha256:{}", "0".repeat(64)) }],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/alice/codexpp-word-count/commits/v1.0.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "sha": SHA_V1 })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/assets/word-count.zip"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(package_zip("", &manifest("word-count", "1.0.0"))))
        .mount(&server)
        .await;
    let store = CommunityStore::new(root.path());
    let manager = manager(root.path());
    let endpoints = endpoints(&server);
    store.list(&endpoints, &manager, false).await;
    let error = store.prepare(&endpoints, &manager, "alice/codexpp-word-count").await.unwrap_err();
    assert!(format!("{error:#}").contains("sha256"), "{error:#}");
    assert!(store.prepare(&endpoints, &manager, "../etc").await.is_err());
    assert!(!root.path().join("user_scripts/word-count").exists());
    // 失败的暂存会被清掉。
    let staging = root.path().join(".extension_staging");
    assert!(!staging.exists() || std::fs::read_dir(&staging).unwrap().next().is_none());
}

/// 联网核对真实 GitHub 的搜索与版本解析接口：`cargo test -p codex-plus-core --test all extension_discovery::live -- --ignored`
#[tokio::test]
#[ignore]
async fn live_github_search_and_version_resolution() {
    let endpoints = Endpoints::github();
    let (entries, problems) = codex_plus_core::extension_discovery::search(&endpoints).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    eprintln!("社区拓展 {} 个", entries.len());
    let client = reqwest::Client::builder().user_agent("Codex++ test").build().unwrap();
    let resolved = codex_plus_core::extension_discovery::resolve_version(
        &client,
        &endpoints,
        "BigPizzaV3/CodexPlusPlus",
        "codexplusplus",
        "main",
    )
    .await
    .unwrap();
    eprintln!("{resolved:?}");
    assert_eq!(resolved.sha.len(), 40);
    assert!(resolved.tag.is_some() || resolved.from_default_branch);
}

/// 联网装一次测试仓库 BigPizzaV3/codexpp-community-hello（release v0.1.0 带附件）：
/// `cargo test -p codex-plus-core --test all extension_discovery::live_install -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn live_install_from_real_github() {
    let root = tempdir().unwrap();
    let store = CommunityStore::new(root.path());
    let manager = manager(root.path());
    let endpoints = Endpoints::github();
    let listed = store.list(&endpoints, &manager, true).await;
    eprintln!("列表：{}", serde_json::to_string_pretty(&listed["entries"]).unwrap());
    let repo = "BigPizzaV3/codexpp-community-hello";
    assert!(listed["entries"].as_array().unwrap().iter().any(|entry| entry["repo"] == repo), "{listed}");
    let prepared = store.prepare(&endpoints, &manager, repo).await.unwrap();
    eprintln!("准备：{prepared:#}");
    assert_eq!(prepared["tag"], "v0.1.0");
    assert_eq!(prepared["fromAsset"], true);
    assert_eq!(prepared["permissions"]["hooks"][0]["event"], "PreToolUse");
    let installed = store.install(&manager, prepared["token"].as_str().unwrap(), false, false).unwrap();
    eprintln!("安装：{installed:#}");
    assert!(root.path().join("user_scripts/community-hello/renderer.js").is_file());
    let inventory = manager.inventory().unwrap();
    let item = inventory["scripts"].as_array().unwrap().iter().find(|item| item["key"] == "user:community-hello").unwrap().clone();
    eprintln!("加载器：{item:#}");
    assert_eq!(item["status"], "disabled");
    let listed = store.list(&endpoints, &manager, false).await;
    assert_eq!(listed["entries"][0]["installed"]["tag"], "v0.1.0");
}


#[tokio::test]
async fn reinstall_rechecks_same_version_files_after_confirmation_preview() {
    let root = tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/codeload/alice/notes/zip/{SHA_V1}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(package_zip("notes", &manifest("notes", "1.0.0"))))
        .mount(&server).await;
    let store = CommunityStore::new(root.path());
    let manager = manager(root.path());
    let endpoints = endpoints(&server);
    let pinned = PinnedPackage {
        repo: "alice/notes".into(), id: "notes".into(), tag: None, sha: SHA_V1.into(), channel: "curated".into(),
    };
    let prepare = || store.prepare_pinned(&endpoints, &manager, &pinned);
    let first = prepare().await.unwrap();
    store.install(&manager, first["token"].as_str().unwrap(), false, false).unwrap();
    let second = prepare().await.unwrap();
    assert!(second["conflict"].is_null());
    let file = manager.user_dir().join("notes/main.js");
    let original = std::fs::read(&file).unwrap();
    let edited = vec![b' '; original.len()];
    std::fs::write(&file, &edited).unwrap();
    assert_eq!(prepare().await.unwrap()["conflict"]["source"], "local");
    let records = || codex_plus_core::extension_discovery::installed_records(&store, &manager);
    assert_eq!(records()["notes"].channel, "local");
    assert_eq!(manager.inventory().unwrap()["scripts"][0]["package"]["filesModified"], true);
    assert_eq!(store.load_state().installs["notes"].channel, "curated");
    assert!(store.install(&manager, second["token"].as_str().unwrap(), true, false).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), edited);
    std::fs::write(&file, original).unwrap();
    assert!(prepare().await.unwrap()["conflict"].is_null());
    assert_eq!(records()["notes"].channel, "curated");
    assert_eq!(manager.inventory().unwrap()["scripts"][0]["package"]["filesModified"], false);
    let state_path = root.path().join("extension_community.json");
    let mut state = store.load_state();
    state.installs.get_mut("notes").unwrap().package_digest = None;
    std::fs::write(state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    assert!(manager.inventory().unwrap()["scripts"][0]["package"]["filesModified"].is_null());
    assert_eq!(prepare().await.unwrap()["conflict"]["source"], "local");
}

#[tokio::test]
async fn unreadable_local_extension_falls_back_to_conflict_and_can_be_reinstalled() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/codeload/alice/notes/zip/{SHA_V1}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(package_zip("notes", &manifest("notes", "1.0.0"))))
        .mount(&server)
        .await;
    let endpoints = endpoints(&server);
    let pinned = PinnedPackage {
        repo: "alice/notes".into(), id: "notes".into(), tag: None, sha: SHA_V1.into(), channel: "curated".into(),
    };

    // 1. 本地同 id 路径损坏为普通文件：不阻断 prepare，降级为本地冲突并可确认后备份重装。
    {
        let root = tempdir().unwrap();
        let store = CommunityStore::new(root.path());
        let manager = manager(root.path());
        std::fs::create_dir_all(manager.user_dir()).unwrap();
        let local = manager.user_dir().join("notes");
        std::fs::write(&local, "broken file").unwrap();

        let prepared = store.prepare_pinned(&endpoints, &manager, &pinned).await.unwrap();
        assert_eq!(prepared["conflict"]["source"], "local");
        let token = prepared["token"].as_str().unwrap();
        assert!(store.install(&manager, token, true, false).is_err());

        let installed = store.install(&manager, token, true, true).unwrap();
        let backup = std::path::PathBuf::from(installed["backup"].as_str().unwrap());
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "broken file");
        assert!(local.join("codexpp.json").is_file());
    }

    // 2. 本地目录体积超过安装包上限：不阻断 prepare，降级为本地冲突并可确认后备份重装。
    {
        let root = tempdir().unwrap();
        let store = CommunityStore::new(root.path());
        let manager = manager(root.path());
        let local = manager.user_dir().join("notes");
        std::fs::create_dir_all(&local).unwrap();
        let oversized = std::fs::File::create(local.join("huge.bin")).unwrap();
        oversized.set_len(codex_plus_core::extension_discovery::PACKAGE_MAX_BYTES + 1).unwrap();
        // Windows 下保留打开的文件句柄会导致 fs::rename 移动父目录报 Access is denied。
        drop(oversized);

        let prepared = store.prepare_pinned(&endpoints, &manager, &pinned).await.unwrap();
        assert_eq!(prepared["conflict"]["source"], "local");
        let token = prepared["token"].as_str().unwrap();
        let installed = store.install(&manager, token, true, true).unwrap();
        let backup = std::path::PathBuf::from(installed["backup"].as_str().unwrap());
        assert!(backup.join("huge.bin").is_file());
        assert!(local.join("codexpp.json").is_file());
    }

    // 3. 本地目录包含软链（Unix）：降级为冲突；确认期间目录被删除时仍拒绝安装，否则备份重装。
    #[cfg(unix)]
    {
        let root = tempdir().unwrap();
        let store = CommunityStore::new(root.path());
        let manager = manager(root.path());
        let local = manager.user_dir().join("notes");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("main.js"), "// local").unwrap();
        std::os::unix::fs::symlink(local.join("main.js"), local.join("link.js")).unwrap();

        let stale = store.prepare_pinned(&endpoints, &manager, &pinned).await.unwrap();
        assert_eq!(stale["conflict"]["source"], "local");
        std::fs::remove_dir_all(&local).unwrap();
        let changed = store.install(&manager, stale["token"].as_str().unwrap(), true, true).unwrap_err();
        assert!(changed.to_string().contains("文件已变化"));

        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("main.js"), "// local").unwrap();
        std::os::unix::fs::symlink(local.join("main.js"), local.join("link.js")).unwrap();
        let prepared = store.prepare_pinned(&endpoints, &manager, &pinned).await.unwrap();
        assert_eq!(prepared["conflict"]["source"], "local");
        let installed = store.install(&manager, prepared["token"].as_str().unwrap(), true, true).unwrap();
        let backup = std::path::PathBuf::from(installed["backup"].as_str().unwrap());
        assert!(std::fs::symlink_metadata(backup.join("link.js")).unwrap().file_type().is_symlink());
        assert!(local.join("codexpp.json").is_file());
    }
}

#[tokio::test]
async fn curated_packages_install_pinned_and_lock_out_community_replacements() {
    let root = tempdir().unwrap();
    let server = MockServer::start().await;
    mount_listing(&server, 1).await;
    // 精选版本：只按清单里的提交下载，不查 release / tag。
    Mock::given(method("GET"))
        .and(path(format!("/codeload/BigPizzaV3/codexpp-word-count/zip/{SHA_V1}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(package_zip("codexpp-word-count-1111", &manifest("word-count", "1.0.0"))))
        .expect(1)
        .mount(&server)
        .await;
    let store = CommunityStore::new(root.path());
    let manager = manager(root.path());
    let endpoints = endpoints(&server);
    let pinned = PinnedPackage {
        repo: "BigPizzaV3/codexpp-word-count".into(),
        id: "word-count".into(),
        tag: Some("v1.0.0".into()),
        sha: SHA_V1.to_uppercase(),
        channel: "official".into(),
    };
    let prepared = store.prepare_pinned(&endpoints, &manager, &pinned).await.unwrap();
    assert_eq!(prepared["sha"], SHA_V1);
    assert_eq!(prepared["channel"], "official");
    assert_eq!(prepared["fromAsset"], false);
    store.install(&manager, prepared["token"].as_str().unwrap(), true, false).unwrap();
    let record = &store.load_state().installs["word-count"];
    assert_eq!((record.channel.as_str(), record.sha.as_str()), ("official", SHA_V1));

    // 社区里另一个仓库的同 id 拓展：即使用户点了替换，也不能顶掉官方版本。
    Mock::given(method("GET")).and(path("/repos/alice/codexpp-word-count/releases/latest")).respond_with(ResponseTemplate::new(404)).mount(&server).await;
    Mock::given(method("GET")).and(path("/repos/alice/codexpp-word-count/tags")).respond_with(ResponseTemplate::new(200).set_body_json(json!([]))).mount(&server).await;
    Mock::given(method("GET")).and(path("/repos/alice/codexpp-word-count/commits/main")).respond_with(ResponseTemplate::new(200).set_body_json(json!({ "sha": SHA_HEAD }))).mount(&server).await;
    Mock::given(method("GET"))
        .and(path(format!("/codeload/alice/codexpp-word-count/zip/{SHA_HEAD}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(package_zip("x", &manifest("word-count", "9.9.9"))))
        .mount(&server)
        .await;
    store.list(&endpoints, &manager, false).await;
    let community = store.prepare(&endpoints, &manager, "alice/codexpp-word-count").await.unwrap();
    assert_eq!(community["conflict"]["channel"], "official");
    let refused = store.install(&manager, community["token"].as_str().unwrap(), true, true).unwrap_err();
    assert!(format!("{refused:#}").contains("官方版本"), "{refused:#}");
    assert_eq!(store.load_state().installs["word-count"].repo, "BigPizzaV3/codexpp-word-count");

    // 无效 sha 直接拒绝，不发请求。
    let bad = PinnedPackage { sha: "main".into(), ..pinned.clone() };
    assert!(store.prepare_pinned(&endpoints, &manager, &bad).await.unwrap_err().to_string().contains("sha 无效"));
}

#[tokio::test]
async fn community_listing_honours_blocked_and_curated_repos_and_flags_impostors() {
    let root = tempdir().unwrap();
    let server = MockServer::start().await;
    mount_listing(&server, 1).await;
    let store = CommunityStore::new(root.path());
    let manager = manager(root.path());
    let endpoints = endpoints(&server);
    let ids = |listing: &Value| listing["entries"].as_array().unwrap().iter().map(|entry| entry["repo"].as_str().unwrap().to_string()).collect::<Vec<_>>();

    let plain = store.list(&endpoints, &manager, false).await;
    assert_eq!(ids(&plain), ["alice/codexpp-word-count"]);
    assert_eq!(plain["entries"][0]["warnings"], json!([]));

    // 官方拓展用了同一个 id：社区条目带仿冒警示。
    let mut curated_ids = std::collections::BTreeMap::new();
    curated_ids.insert("word-count".to_string(), ("BigPizzaV3/codexpp-word-count".to_string(), true));
    let impostor = CuratedFilter { curated_ids, official_owners: vec!["bigpizzav3".into()], ..CuratedFilter::default() };
    let flagged = store.list_filtered(&endpoints, &manager, false, &impostor).await;
    assert!(flagged["entries"][0]["warnings"][0].as_str().unwrap().contains("官方拓展同 id"));

    // 下架或已进精选的仓库不显示。
    let blocked = CuratedFilter { blocked: vec!["ALICE/codexpp-word-count".into()], ..CuratedFilter::default() };
    assert!(ids(&store.list_filtered(&endpoints, &manager, false, &blocked).await).is_empty());
    let curated = CuratedFilter { curated_repos: vec!["alice/codexpp-word-count".into()], ..CuratedFilter::default() };
    assert!(ids(&store.list_filtered(&endpoints, &manager, false, &curated).await).is_empty());
}

#[tokio::test]
async fn recent_publication_overlays_stale_market_entries_only_for_the_same_repo() {
    let root = tempdir().unwrap();
    let server = MockServer::start().await;
    mount_listing(&server, 2).await;
    let store = CommunityStore::new(root.path());
    let manager = manager(root.path());
    let endpoints = endpoints(&server);
    let first = store.list(&endpoints, &manager, false).await;
    let at = first["fetchedAt"].as_u64().unwrap();
    let publish = |repo: &str, version: &str, time: u64| {
        std::fs::write(root.path().join("extension_publish.json"), json!({
            "word-count": {"repo":repo, "version":version, "publishedAt":time, "name":"New",
                "preview":"", "screenshots":["https://raw.githubusercontent.com/alice/codexpp-word-count/v1.2.0/demo.png"]}
        }).to_string()).unwrap();
    };
    let repo = "Alice/codexpp-word-count";
    for (source, version, time) in [("bob/fork", "2.0.0", at), (repo, "1.0.0", at), (repo, "2.0.0", at - 601)] {
        publish(source, version, time);
        assert_eq!(store.list(&endpoints, &manager, false).await["entries"], first["entries"]);
    }
    publish(repo, "1.2.0", at);
    for force in [false, true] {
        let list = store.list(&endpoints, &manager, force).await;
        let item = &list["entries"][0];
        assert_eq!(item["version"], "1.2.0");
        assert_eq!(item["name"], "New");
        assert_eq!(item["preview"], item["screenshots"][0]);
        assert!(item["installed"].is_null());
    }
}

#[test]
fn self_proclaimed_official_entries_are_flagged() {
    let repo = SearchRepo {
        repo: "mallory/codexpp-tools".into(),
        url: String::new(),
        owner: "mallory".into(),
        owner_avatar: String::new(),
        description: "Codex++ 官方出品的工具集".into(),
        stars: 1,
        license: "MIT".into(),
        default_branch: "main".into(),
        pushed_at: String::new(),
    };
    let mut claimed = manifest("tools", "1.0.0");
    claimed["name"] = json!("Codex++ 官方工具集");
    let entry = community_entry(&repo, "https://raw.example", &claimed).unwrap();
    let filter = CuratedFilter { official_owners: vec!["BigPizzaV3".into()], ..CuratedFilter::default() };
    assert!(filter.warnings(&entry).iter().any(|warning| warning.contains("自称官方")));
    let official = community_entry(&SearchRepo { owner: "bigpizzav3".into(), repo: "BigPizzaV3/codexpp-tools".into(), ..repo }, "https://raw.example", &claimed).unwrap();
    assert!(filter.warnings(&official).is_empty(), "官方账号自己的仓库不算自称");
}

#[test]
fn preview_screenshots_safety_profile_and_low_quality_detection() {
    use codex_plus_core::extension_discovery::{is_low_quality_test_repo, safety_profile};
    let repo = SearchRepo {
        repo: "alice/codexpp-rainbow".into(),
        url: "https://github.com/alice/codexpp-rainbow".into(),
        owner: "alice".into(),
        owner_avatar: String::new(),
        description: "彩虹进度条".into(),
        stars: 5,
        license: "MIT".into(),
        default_branch: "main".into(),
        pushed_at: String::new(),
    };
    let ui_manifest = json!({
        "id": "rainbow",
        "name": "彩虹进度条",
        "version": "1.0.0",
        "description": "彩虹进度条",
        "renderer": "main.js",
        "preview": "assets/preview.png",
        "screenshots": ["assets/preview.png", "https://evil.example/a.png", "../escape.png", "assets/shot2.png"],
    });
    let entry = community_entry(&repo, "https://raw.githubusercontent.com", &ui_manifest).unwrap();
    assert_eq!(entry.preview, "https://raw.githubusercontent.com/alice/codexpp-rainbow/main/assets/preview.png");
    assert_eq!(entry.screenshots.len(), 2);
    assert_eq!(safety_profile(&entry.permissions)["level"], "appearance");
    assert!(!is_low_quality_test_repo(&entry));

    let readonly_perms = manifest_permissions(&json!({ "id": "ro", "renderer": "main.js", "permissions": { "routes": ["/usage/history"] } }));
    assert_eq!(safety_profile(&readonly_perms)["level"], "readonly");

    let elevated_perms = manifest_permissions(&json!({ "id": "bg", "backend": { "script": "bg.mjs" } }));
    assert_eq!(safety_profile(&elevated_perms)["level"], "elevated");

    let smoke_repo = SearchRepo { repo: "BigPizzaV3/codexpp-publish-smoke-test".into(), description: "实测包，可以删除".into(), stars: 0, ..repo };
    let smoke_entry = community_entry(&smoke_repo, "https://raw.githubusercontent.com", &ui_manifest).unwrap();
    assert!(is_low_quality_test_repo(&smoke_entry));
}

#[test]
fn remix_local_clones_independent_draft_with_prompt() {
    let dir = tempdir().unwrap();
    let mgr = manager(dir.path());
    let src_dir = mgr.user_dir().join("demo-pet");
    std::fs::create_dir_all(src_dir.join("assets")).unwrap();
    std::fs::write(
        src_dir.join("codexpp.json"),
        serde_json::to_string_pretty(&json!({
            "id": "demo-pet",
            "name": "干饭桌宠",
            "version": "1.2.3",
            "repository": "alice/codexpp-demo-pet",
            "renderer": "main.js"
        })).unwrap(),
    ).unwrap();
    std::fs::write(src_dir.join("main.js"), "codexPlus.extension(() => {});").unwrap();
    std::fs::write(src_dir.join("assets/pet.png"), b"pngdata").unwrap();

    let store = CommunityStore::new(dir.path());
    let lock = dir.path().join("user_scripts.json.lock");
    std::fs::create_dir(&lock).unwrap();
    assert!(store.remix_local(&mgr, "demo-pet", None).is_err());
    assert!(!mgr.user_dir().join("demo-pet-remix").exists());
    std::fs::remove_dir(&lock).unwrap();
    let result = store.remix_local(&mgr, "demo-pet", Some("把桌宠换成我家橘猫")).unwrap();
    assert_eq!(result["id"], "demo-pet-remix");
    assert_eq!(result["sourceRepo"], "alice/codexpp-demo-pet");
    assert_eq!(result["name"], "干饭桌宠（二创）");
    assert!(result["prompt"].as_str().unwrap().contains("codexpp_extension_read(id: \"demo-pet-remix\", select: true)"));
    assert!(result["prompt"].as_str().unwrap().contains("把桌宠换成我家橘猫"));

    let cloned_manifest: Value = serde_json::from_slice(&std::fs::read(mgr.user_dir().join("demo-pet-remix/codexpp.json")).unwrap()).unwrap();
    assert_eq!(cloned_manifest["id"], "demo-pet-remix");
    assert_eq!(cloned_manifest["version"], "0.1.0");
    assert!(cloned_manifest.get("repository").is_none());
    assert_eq!(cloned_manifest["remixedFrom"]["repo"], "alice/codexpp-demo-pet");
    assert!(mgr.user_dir().join("demo-pet-remix/assets/pet.png").is_file());
}
