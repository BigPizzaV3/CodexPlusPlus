use codex_plus_core::script_market::{
    download_script, fetch_market_manifest, install_market_script_content, market_package_request, market_scripts_payload,
    parse_market_manifest,
};
use codex_plus_core::dsh_plugins::fetch_market_index;
use codex_plus_core::user_scripts::UserScriptManager;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[test]
fn single_file_updates_and_deletes_leave_the_original_intact_on_error() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("user_scripts.json");
    let manager = UserScriptManager::new(root.path().join("builtin"), root.path().join("user"), &config);
    let manifest = parse_market_manifest(json!({"scripts":[
        {"id":"note","name":"Note","version":"1","script_url":"https://fixture.invalid/one"},
        {"id":"note","name":"Note","version":"2","script_url":"https://fixture.invalid/two"}
    ]})).unwrap();
    install_market_script_content(&manager, &manifest.scripts[0], b"// v1").unwrap();
    let lock = root.path().join("user_scripts.json.lock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    assert!(install_market_script_content(&manager, &manifest.scripts[1], b"// v2").is_err());
    assert_eq!(manager.load_config().market["user:market-note.js"].version, "1");
    assert!(manager.build_enabled_bundle().unwrap().contains("// v1"));
    std::fs::remove_dir(&lock).unwrap();
    let malformed = json!({"market":{"user:market-note.js":{"id":"note"}}}).to_string();
    std::fs::write(&config, &malformed).unwrap();
    assert!(install_market_script_content(&manager, &manifest.scripts[1], b"// v2").is_err());
    assert_eq!(std::fs::read_to_string(&config).unwrap(), malformed);
    std::fs::write(&config, "{").unwrap();
    assert!(manager.delete_user_script_with_trash("user:market-note.js", &root.path().join("trash")).is_err());
    assert_eq!(std::fs::read_to_string(manager.user_dir().join("market-note.js")).unwrap(), "// v1");
}

#[test]
fn interrupted_installs_finish_only_after_the_metadata_was_committed() {
    use sha2::{Digest, Sha256};
    for committed in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("scripts.json");
        let manager = UserScriptManager::new(root.path().join("builtin"), root.path().join("user"), &config);
        let manifest = parse_market_manifest(json!({"scripts":[
            {"id":"note","name":"Note","version":"1","script_url":"https://fixture.invalid/one"},
            {"id":"note","name":"Note","version":"2","script_url":"https://fixture.invalid/two"}
        ]})).unwrap();
        install_market_script_content(&manager, &manifest.scripts[0], b"// old").unwrap();
        let original = std::fs::read(&config).unwrap();
        install_market_script_content(&manager, &manifest.scripts[1], b"// new").unwrap();
        let latest = std::fs::read(&config).unwrap();
        if !committed {
            std::fs::write(&config, original).unwrap();
        }
        let nonce = uuid::Uuid::new_v4();
        let candidate = manager.user_dir().join(format!(".codexpp-market-{nonce}"));
        let receipt = root.path().join("scripts.json.market-pending");
        std::fs::write(manager.user_dir().join("market-note.js"), "// old").unwrap();
        std::fs::write(&candidate, "// new").unwrap();
        std::fs::write(&receipt, json!({
            "id":"note", "nonce":nonce.to_string(),
            "previous_digest":format!("{:x}", Sha256::digest(b"// old")),
            "config_digest":format!("{:x}", Sha256::digest(latest))
        }).to_string()).unwrap();
        let bundle = manager.build_enabled_bundle().unwrap();
        assert!(bundle.contains(if committed { "// new" } else { "// old" }));
        let inventory = manager.inventory().unwrap();
        assert_eq!(inventory["scripts"][0]["version"], if committed { "2" } else { "1" });
        assert_eq!(inventory["scripts"][0]["filesModified"], false);
        assert!(!receipt.exists() && !candidate.exists());
    }
}

#[test]
fn market_ids_are_distinct_even_when_the_legacy_filename_is_already_taken() {
    for legacy in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let manager = UserScriptManager::new(root.path().join("builtin"), root.path().join("user"), root.path().join("scripts.json"));
        let manifest = parse_market_manifest(json!({"scripts":[
            {"id":"note.blue","name":"Dot","version":"1","script_url":"https://fixture.invalid/dot"},
            {"id":"note-blue","name":"Dash","version":"1","script_url":"https://fixture.invalid/dash"},
            {"id":"Note-blue","name":"Capital","version":"1","script_url":"https://fixture.invalid/capital"}
        ]})).unwrap();
        let dot = &manifest.scripts[0];
        install_market_script_content(&manager, dot, b"// dot").unwrap();
        if legacy {
            let old = manager.user_script_path_for_market_id(&dot.id);
            let key = format!("user:{}", old.file_name().unwrap().to_string_lossy());
            let mut config = manager.load_config();
            let record = config.market.remove(&key).unwrap();
            config.market.insert("user:market-note-blue.js".into(), record);
            config.scripts.remove(&key);
            std::fs::rename(old, manager.user_dir().join("market-note-blue.js")).unwrap();
            manager.save_config(&config).unwrap();
        }
        let path = manager.user_script_path_for_market_id(&dot.id);
        let key = format!("user:{}", path.file_name().unwrap().to_string_lossy());
        manager.set_script_enabled(&key, false).unwrap();
        install_market_script_content(&manager, &manifest.scripts[1], b"// dash").unwrap();
        install_market_script_content(&manager, &manifest.scripts[2], b"// capital").unwrap();
        install_market_script_content(&manager, dot, b"// dot updated").unwrap();
        let config = manager.load_config();
        assert_eq!(config.market.len(), 3);
        assert!(!config.scripts[&key]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "// dot updated");
        let bundle = manager.build_enabled_bundle().unwrap();
        assert!(bundle.contains("// dash") && bundle.contains("// capital") && !bundle.contains("// dot"));
        let listing = market_scripts_payload(&manager, &manifest, "ok", "");
        assert!(listing["scripts"].as_array().unwrap().iter().all(|item| item["installed"] == true));
        // 旧记录与新记录同时声称拥有同一 id 时，不能猜测应该替换哪份。
        let mut ambiguous = config;
        let duplicate = ambiguous.market[&key].clone();
        ambiguous.market.insert("user:market-duplicate.js".into(), duplicate);
        manager.save_config(&ambiguous).unwrap();
        assert!(install_market_script_content(&manager, dot, b"// ambiguous").is_err());
        assert_eq!(manager.load_config(), ambiguous);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "// dot updated");
    }
}

// 脚本市场改走统一代理客户端后（#1329 / #1339），回环地址仍需直连，
// 即便进程里设置了 HTTPS_PROXY 也不能把本地请求送进代理。
#[tokio::test]
async fn fetch_market_manifest_reads_index_through_shared_client() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/index.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "version": 2,
            "updated_at": "2026-10-25",
            "scripts": [{
                "id": "demo",
                "name": "Demo",
                "version": "1.0.0",
                "script_url": format!("{}/demo.js", server.uri()),
            }],
        })))
        .mount(&server)
        .await;

    let manifest = fetch_market_manifest(&format!("{}/index.json", server.uri()))
        .await
        .unwrap();

    assert_eq!(manifest.version, 2);
    assert_eq!(manifest.scripts.len(), 1);
    assert_eq!(manifest.scripts[0].id, "demo");
}

#[tokio::test]
async fn fetch_market_manifest_error_keeps_status_context() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/index.json"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let error = fetch_market_manifest(&format!("{}/index.json", server.uri()))
        .await
        .unwrap_err();
    let message = format!("{error:#}");

    assert!(message.contains("script market index returned an error status"));
    assert!(message.contains("404"));
}

#[tokio::test]
async fn fetch_dsh_market_index_rejects_oversized_success_bodies_before_parsing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/dsh-index.json"))
        .respond_with(
            ResponseTemplate::new(200).set_body_bytes(vec![b'a'; 4 * 1024 * 1024 + 1]),
        )
        .mount(&server)
        .await;

    let error = fetch_market_index(&format!("{}/dsh-index.json", server.uri()))
        .await
        .unwrap_err();

    assert!(error.to_string().contains("索引超过 4 MiB"), "{error:#}");
}

#[tokio::test]
async fn download_script_returns_body() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/demo.js"))
        .respond_with(ResponseTemplate::new(200).set_body_string("console.log('ok');"))
        .mount(&server)
        .await;

    let body = download_script(&format!("{}/demo.js", server.uri()))
        .await
        .unwrap();

    assert_eq!(body, b"console.log('ok');");
}

/// 单文件脚本有大小上限：超了不读完、不安装。
#[tokio::test]
async fn download_script_rejects_oversized_bodies() {
    let server = MockServer::start().await;
    let limit = codex_plus_core::script_market::MARKET_SCRIPT_MAX_BYTES;
    Mock::given(method("GET"))
        .and(path("/huge.js"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'a'; limit + 1]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/edge.js"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'a'; limit]))
        .mount(&server)
        .await;

    let error = download_script(&format!("{}/huge.js", server.uri())).await.unwrap_err();
    assert!(error.to_string().contains("大小上限"), "{error:#}");
    assert_eq!(download_script(&format!("{}/edge.js", server.uri())).await.unwrap().len(), limit);
}

// 市场清单逐条脚本的更新时间（#2781）：兼容 updated_at / updatedAt，缺省为空，
// 并原样透传到给前端的 payload，供卡片显示和按更新时间排序。
#[test]
fn market_script_updated_at_is_parsed_and_forwarded() {
    let manifest = parse_market_manifest(json!({
        "version": 1,
        "updated_at": "2026-10-26T12:51:20.000Z",
        "scripts": [
            {
                "id": "snake",
                "name": "Snake",
                "version": "1.0.0",
                "script_url": "https://example.com/snake.js",
                "updated_at": " 2026-10-20T08:00:00Z ",
            },
            {
                "id": "camel",
                "name": "Camel",
                "version": "1.0.0",
                "script_url": "https://example.com/camel.js",
                "updatedAt": "2026-09-01",
            },
            {
                "id": "legacy",
                "name": "Legacy",
                "version": "1.0.0",
                "script_url": "https://example.com/legacy.js",
            },
        ],
    }))
    .unwrap();

    let updated: Vec<&str> = manifest
        .scripts
        .iter()
        .map(|script| script.updated_at.as_str())
        .collect();
    assert_eq!(updated, vec!["2026-10-20T08:00:00Z", "2026-09-01", ""]);

    let temp = tempfile::tempdir().unwrap();
    let manager = UserScriptManager::new(
        temp.path().join("builtin"),
        temp.path().join("user"),
        temp.path().join("user_scripts.json"),
    );
    let payload = market_scripts_payload(&manager, &manifest, "ok", "");
    let scripts = payload["scripts"].as_array().unwrap();
    assert_eq!(scripts[0]["updatedAt"], "2026-10-20T08:00:00Z");
    assert_eq!(scripts[1]["updatedAt"], "2026-09-01");
    assert_eq!(scripts[2]["updatedAt"], "");
}

#[test]
fn curated_packages_blocked_list_and_official_owner_check() {
    let sha = "a".repeat(40);
    let manifest = parse_market_manifest(json!({
        "version": 2,
        "scripts": [
            { "id": "old-script", "name": "老脚本", "version": "1.0.0", "script_url": "https://example.com/a.js" },
            { "kind": "package", "id": "word-count", "name": "字数统计", "repo": "BigPizzaV3/codexpp-word-count", "tag": "v1.0.0", "sha": sha, "official": true },
            { "kind": "package", "id": "fake-official", "name": "假官方", "repo": "mallory/codexpp-fake", "sha": sha, "official": true },
            { "kind": "package", "id": "../invalid", "repo": "mallory/invalid", "sha": sha },
            { "kind": "package", "id": "bad-sha", "name": "坏 sha", "repo": "alice/x", "sha": "main" },
        ],
        "packages": [{ "id": "notes", "name": "便签", "repo": "alice/codexpp-notes", "sha": sha.to_uppercase() }],
        "blocked": ["evil/codexpp-miner", "not-a-repo"],
    }))
    .unwrap();
    assert_eq!(manifest.scripts.len(), 1, "拓展包条目不混进单文件脚本");
    let ids = manifest.packages.iter().map(|package| package.id.as_str()).collect::<Vec<_>>();
    assert_eq!(ids, ["word-count", "fake-official", "notes"], "sha 无效的条目丢弃；packages 数组也认");
    let find = |id: &str| manifest.packages.iter().find(|package| package.id == id).unwrap();
    assert!(find("word-count").is_official(), "清单声明官方且仓库属于官方账号");
    assert_eq!(find("word-count").channel(), "official");
    assert!(!find("fake-official").is_official(), "清单声明官方但仓库不属于官方账号：只算精选");
    assert_eq!(find("fake-official").channel(), "curated");
    assert_eq!(find("notes").sha, sha, "sha 统一小写");
    assert_eq!(manifest.blocked, ["evil/codexpp-miner"]);

    let filter = codex_plus_core::script_market::curated_filter(&manifest);
    assert!(filter.is_blocked("Evil/CodexPP-Miner"), "下架名单不分大小写");
    assert_eq!(filter.curated_ids["word-count"], ("BigPizzaV3/codexpp-word-count".to_string(), true));
    let pinned = find("word-count").pinned();
    assert_eq!((pinned.repo.as_str(), pinned.sha.as_str(), pinned.channel.as_str()), ("BigPizzaV3/codexpp-word-count", sha.as_str(), "official"));
}

/// Codex 页内安装拓展包的桥接分发：参数校验，暂存与「已安装」判断用同一个配置目录（拓展目录的上一级）。
#[tokio::test]
async fn market_package_request_validates_and_discards_in_the_shared_store() {
    let temp = tempfile::tempdir().unwrap();
    let manager = UserScriptManager::new(
        temp.path().join("builtin"),
        temp.path().join("user"),
        temp.path().join("user_scripts.json"),
    );
    let missing = market_package_request(&manager, "prepare", &json!({})).await.unwrap_err();
    assert!(format!("{missing:#}").contains("缺少参数 id"));
    let unknown = market_package_request(&manager, "publish", &json!({})).await.unwrap_err();
    assert!(format!("{unknown:#}").contains("未知操作"));
    let invalid = market_package_request(&manager, "install", &json!({"token": "../evil"})).await.unwrap_err();
    assert!(format!("{invalid:#}").contains("暂存令牌无效"));
    let expired = market_package_request(&manager, "install", &json!({"token": "pkg-1"})).await.unwrap_err();
    assert!(format!("{expired:#}").contains("已失效"));

    let staged = temp.path().join(".extension_staging").join("pkg-1");
    std::fs::create_dir_all(&staged).unwrap();
    let discarded = market_package_request(&manager, "discard", &json!({"token": "pkg-1"})).await.unwrap();
    assert_eq!(discarded["status"], "ok");
    assert!(!staged.exists());
}
