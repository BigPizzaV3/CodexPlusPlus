//! WebDAV / S3 加密云同步核心集成测试。
//!
//! 覆盖：
//! - PBKDF2-HMAC-SHA256（RFC 6070 输入向量）
//! - AES-256-GCM 加密信封加解密往返、空口令/错口令/篡改 AAD 与迭代次数拦截
//! - 配置脱敏（`masked_for_ui`）、合并保秘（`merge_from_ui`）与本地持久化权限
//! - AWS Signature Version 4 确定性签名与 path-style / virtual-hosted URL 构造
//! - WebDAV 连接测试、推送、拉取预览、恢复前自动备份、本机路径保留（`preserve_local_paths`）
//! - S3 连接测试、签名头校验、推送、拉取预览与恢复往返

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_plus_core::cloud_sync::config::{
    CloudSyncBackendKind, CloudSyncConfig, CloudSyncScope, S3Config, SECRET_MASK, WebDavConfig,
    load_config_at, save_config_at,
};
use codex_plus_core::cloud_sync::crypto::{
    DEFAULT_PBKDF2_ITERATIONS, ENVELOPE_VERSION, MAX_DECOMPRESSED_BYTES, decrypt_bytes,
    encrypt_bytes_with_iterations, pbkdf2_hmac_sha256, sha256_hex,
};
use codex_plus_core::cloud_sync::s3::{
    EMPTY_PAYLOAD_SHA256, S3SignInput, build_canonical_query, resolve_s3_target, sign_s3_request,
};
use codex_plus_core::cloud_sync::{
    preview_pull_at, pull_at, push_at_with_iterations, test_connection,
};
use codex_plus_core::gateway::store::{
    GatewayGroup, GatewayProvider, GatewaySettings, GatewayStore, GroupMember,
};
use codex_plus_core::settings::{
    BackendSettings, RelayMode, RelayProfile, RelayProtocol, SettingsStore,
};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn bytes_to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn pbkdf2_hmac_sha256_matches_rfc6070_input_vectors() {
    let cases: &[(&[u8], &[u8], u32, usize, &str)] = &[
        (
            b"password",
            b"salt",
            1,
            32,
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
        ),
        (
            b"password",
            b"salt",
            2,
            32,
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43",
        ),
        (
            b"password",
            b"salt",
            4096,
            32,
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a",
        ),
        (
            b"passwordPASSWORDpassword",
            b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
            4096,
            40,
            "348c89dbcbd32b2f32d814b8116e84cf2b17347ebc1800181c4e2a1fb8dd53e1c635518c7dac47e9",
        ),
        (
            b"pass\0word",
            b"sa\0lt",
            4096,
            16,
            "89b69d0516f829893c696226650a8687",
        ),
    ];

    for &(password, salt, iterations, dk_len, expected_hex) in cases {
        let mut out = vec![0u8; dk_len];
        pbkdf2_hmac_sha256(password, salt, iterations, &mut out);
        assert_eq!(
            bytes_to_hex(&out),
            expected_hex,
            "PBKDF2-HMAC-SHA256 mismatch for iterations={iterations}, dk_len={dk_len}"
        );
    }
    assert_eq!(DEFAULT_PBKDF2_ITERATIONS, 600_000);
}

#[test]
fn aes_256_gcm_envelope_roundtrip_and_tamper_rejection() {
    let plaintext = br#"{"providers":[{"id":"deepseek","apiKey":"sk-top-secret-123456"}]}"#;
    let envelope = encrypt_bytes_with_iterations(plaintext, "strong-sync-passphrase", 1_000)
        .expect("encrypt should succeed");

    assert_eq!(envelope.version, ENVELOPE_VERSION);
    assert_eq!(envelope.kdf, "pbkdf2-hmac-sha256");
    assert_eq!(envelope.iterations, 1_000);
    assert_eq!(envelope.cipher, "aes-256-gcm");
    assert_eq!(envelope.compression, "gzip");
    assert!(!envelope.ciphertext_b64.contains("sk-top-secret"));

    // 空口令拒绝加密与解密
    assert!(encrypt_bytes_with_iterations(plaintext, "", 1_000).is_err());
    assert!(decrypt_bytes(&envelope, "").is_err());

    // 正确口令还原明文
    let decrypted = decrypt_bytes(&envelope, "strong-sync-passphrase").expect("decrypt should pass");
    assert_eq!(decrypted, plaintext);

    // 错误口令返回明确中文提示
    let wrong_err = decrypt_bytes(&envelope, "wrong-passphrase")
        .expect_err("wrong passphrase must fail")
        .to_string();
    assert!(
        wrong_err.contains("解密失败：同步口令不正确或云端数据已损坏"),
        "unexpected error: {wrong_err}"
    );

    // 篡改 iterations（属于 AAD 绑定元数据）必须失败
    let mut tampered_iters = envelope.clone();
    tampered_iters.iterations = 1_001;
    let iter_err = decrypt_bytes(&tampered_iters, "strong-sync-passphrase")
        .expect_err("tampered iterations must fail")
        .to_string();
    assert!(
        iter_err.contains("解密失败：同步口令不正确或云端数据已损坏"),
        "unexpected error: {iter_err}"
    );

    // 超出范围的 iterations 拒绝
    let mut huge_iters = envelope.clone();
    huge_iters.iterations = 9_999_999;
    assert!(decrypt_bytes(&huge_iters, "strong-sync-passphrase").is_err());

    // 篡改 salt_b64（属于 AAD 且改变派生密钥）必须失败
    let mut tampered_salt = envelope.clone();
    tampered_salt.salt_b64 = STANDARD.encode([0x42u8; 16]);
    assert!(decrypt_bytes(&tampered_salt, "strong-sync-passphrase").is_err());

    // 篡改密文字节必须失败
    let mut tampered_ct = envelope.clone();
    let mut raw_ct = STANDARD.decode(&tampered_ct.ciphertext_b64).unwrap();
    raw_ct[0] ^= 0xff;
    tampered_ct.ciphertext_b64 = STANDARD.encode(raw_ct);
    assert!(decrypt_bytes(&tampered_ct, "strong-sync-passphrase").is_err());

    // 不支持的版本号拒绝
    let mut bad_version = envelope.clone();
    bad_version.version = 99;
    assert!(decrypt_bytes(&bad_version, "strong-sync-passphrase").is_err());
}

#[test]
fn config_masking_merge_and_persistence() {
    let dir = tempfile::tempdir().unwrap();

    let mut cfg = CloudSyncConfig {
        enabled: true,
        backend: CloudSyncBackendKind::S3,
        webdav: WebDavConfig {
            url: "https://dav.example.com/dav".to_string(),
            username: "alice".to_string(),
            password: "webdav-app-password".to_string(),
            remote_path: "codex-plus/sync-v1.enc.json".to_string(),
        },
        s3: S3Config {
            endpoint: "https://s3.example.com".to_string(),
            region: "auto".to_string(),
            bucket: "my-bucket".to_string(),
            prefix: "codex-plus".to_string(),
            access_key_id: "AKIA_TEST".to_string(),
            secret_access_key: "s3-super-secret".to_string(),
            force_path_style: true,
        },
        scope: CloudSyncScope::default(),
        device_id: "dev-1".to_string(),
        device_name: "MacBook-Pro".to_string(),
        last_push_at_ms: Some(1_700_000_000_000),
        last_pull_at_ms: None,
        last_remote_sha256: Some("abc123".to_string()),
        last_remote_device: Some("MacBook-Pro".to_string()),
    };

    save_config_at(dir.path(), &cfg).unwrap();
    let loaded = load_config_at(dir.path()).unwrap();
    assert_eq!(loaded, cfg);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.path().join("cloud-sync.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "cloud-sync.json 应仅允许本人读写");
    }

    let masked = cfg.masked_for_ui();
    assert_eq!(masked.webdav.password, SECRET_MASK);
    assert_eq!(masked.s3.secret_access_key, SECRET_MASK);

    // 前端改地址不能把占位密码重新绑定到其他服务器。仅改远端文件路径仍可复用凭据。
    let mut redirected = masked.clone();
    redirected.webdav.url = "https://other.invalid/dav".into();
    assert!(CloudSyncConfig::checked_merge_from_ui(&cfg, redirected).is_err());
    let mut redirected = masked.clone();
    redirected.s3.endpoint = "https://other.invalid/s3".into();
    assert!(CloudSyncConfig::checked_merge_from_ui(&cfg, redirected).is_err());
    let mut moved = masked.clone();
    moved.webdav.remote_path = "other.enc.json".into();
    let moved = CloudSyncConfig::checked_merge_from_ui(&cfg, moved).unwrap();
    assert_eq!(moved.webdav.password, cfg.webdav.password);

    // 前端带着打码密码保存其他字段时，原有密钥与同步元数据不应丢失
    let mut incoming = masked.clone();
    incoming.webdav.username = "bob".to_string();
    incoming.last_push_at_ms = None;
    incoming.last_remote_sha256 = None;
    let merged = CloudSyncConfig::merge_from_ui(&cfg, incoming);
    assert_eq!(merged.webdav.username, "bob");
    assert_eq!(merged.webdav.password, "webdav-app-password");
    assert_eq!(merged.s3.secret_access_key, "s3-super-secret");
    assert_eq!(merged.last_push_at_ms, Some(1_700_000_000_000));
    assert_eq!(merged.last_remote_sha256.as_deref(), Some("abc123"));

    // 前端填入新密钥时应替换旧值
    cfg.s3.secret_access_key = "s3-super-secret".to_string();
    let mut stale = masked.clone();
    stale.last_remote_sha256 = Some("unconfirmed".into());
    assert_eq!(CloudSyncConfig::merge_from_ui(&cfg, stale.clone()).last_remote_sha256, cfg.last_remote_sha256);
    stale.s3.prefix = "other".into();
    let switched = CloudSyncConfig::merge_from_ui(&cfg, stale.clone());
    assert_eq!(switched.last_remote_sha256, None);
    assert_eq!(switched.last_push_at_ms, None);
    stale.backend = CloudSyncBackendKind::WebDav;
    assert_eq!(CloudSyncConfig::merge_from_ui(&cfg, stale.clone()).last_remote_sha256, None);
    let mut dav = stale.clone();
    dav.webdav.remote_path = "new-file".into();
    assert_eq!(CloudSyncConfig::merge_from_ui(&stale, dav).last_remote_sha256, None);

    let mut changed = masked;
    changed.s3.secret_access_key = "brand-new-secret".to_string();
    let merged_new = CloudSyncConfig::merge_from_ui(&cfg, changed);
    assert_eq!(merged_new.s3.secret_access_key, "brand-new-secret");
}

#[test]
fn aws_sigv4_signature_and_target_resolution_are_deterministic() {
    let signed = sign_s3_request(&S3SignInput {
        method: "GET",
        host: "examplebucket.s3.amazonaws.com",
        canonical_uri: "/test.txt",
        canonical_query: "",
        payload_sha256: EMPTY_PAYLOAD_SHA256,
        region: "us-east-1",
        access_key_id: "AKIAIOSFODNN7EXAMPLE",
        secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        amz_date: "20130524T000000Z",
    })
    .expect("sigv4 signing should succeed");

    assert_eq!(
        signed.signature,
        "df548e2ce037944d03f3e68682813b093763996d597cf890ca3d9037fd231eb4"
    );
    assert_eq!(
        signed.authorization,
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=df548e2ce037944d03f3e68682813b093763996d597cf890ca3d9037fd231eb4"
    );

    assert_eq!(
        build_canonical_query(&[("max-keys", "1"), ("list-type", "2")]),
        "list-type=2&max-keys=1"
    );

    // Path-style URL 构造
    let path_cfg = S3Config {
        endpoint: "https://r2.example.com".to_string(),
        region: "auto".to_string(),
        bucket: "sync-bucket".to_string(),
        prefix: "codex-plus".to_string(),
        access_key_id: "ak".to_string(),
        secret_access_key: "sk".to_string(),
        force_path_style: true,
    };
    let path_target = resolve_s3_target(&path_cfg, Some("codex-plus/sync-v1.enc.json")).unwrap();
    assert_eq!(path_target.host, "r2.example.com");
    assert_eq!(
        path_target.canonical_uri,
        "/sync-bucket/codex-plus/sync-v1.enc.json"
    );
    assert_eq!(
        path_target.url,
        "https://r2.example.com/sync-bucket/codex-plus/sync-v1.enc.json"
    );

    // Virtual-hosted style URL 构造
    let mut vhost_cfg = path_cfg;
    vhost_cfg.force_path_style = false;
    let vhost_target = resolve_s3_target(&vhost_cfg, Some("codex-plus/sync-v1.enc.json")).unwrap();
    assert_eq!(vhost_target.host, "sync-bucket.r2.example.com");
    assert_eq!(vhost_target.canonical_uri, "/codex-plus/sync-v1.enc.json");
    assert_eq!(
        vhost_target.url,
        "https://sync-bucket.r2.example.com/codex-plus/sync-v1.enc.json"
    );
}

fn seed_device_a(state_dir: &Path, settings_path: &Path) {
    let mut settings = BackendSettings::default();
    settings.codex_app_path = r"C:\Program Files\Codex\Codex.exe".to_string();
    settings.ccs_db_path = r"C:\Users\alice\cc-switch.db".to_string();
    settings.computer_use_claude_path = r"C:\Program Files\Claude\Claude.exe".to_string();
    settings.weixin_connect_work_dir = r"C:\workspace\a".to_string();
    settings.weixin_connect_codex_path = r"C:\bin\codex.exe".to_string();
    settings.relay_profiles = vec![
        RelayProfile {
            id: "alpha-relay".to_string(),
            name: "Alpha Relay".to_string(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::Responses,
            base_url: "https://alpha.example.com/v1".to_string(),
            model: "gpt-5.4".to_string(),
            model_list: "gpt-5.4".to_string(),
            api_key: "sk-alpha-secret-value".to_string(),
            ..RelayProfile::default()
        },
        RelayProfile {
            id: "beta-relay".to_string(),
            name: "Beta Relay".to_string(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::ChatCompletions,
            base_url: "https://beta.example.com/v1".to_string(),
            model: "deepseek-v4".to_string(),
            model_list: "deepseek-v4".to_string(),
            api_key: "sk-beta-secret-value".to_string(),
            ..RelayProfile::default()
        },
    ];
    let store = SettingsStore::new(settings_path.to_path_buf());
    settings.settings_revision = store.revision().unwrap();
    store.save(&settings).unwrap();

    // 顺便给 Device A 的 settings.json 加上一个设备独有的 codexLaunchArgs
    let mut raw: Value = serde_json::from_str(&fs::read_to_string(settings_path).unwrap()).unwrap();
    raw["codexLaunchArgs"] = json!(["--win-flag"]);
    fs::write(settings_path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();

    // gateway.json
    let mut gw = GatewaySettings::default();
    gw.providers.push(GatewayProvider::new(
        RelayProfile {
            id: "gw-openai".to_string(),
            name: "GW OpenAI".to_string(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::Responses,
            base_url: "https://gw.example.com/v1".to_string(),
            model: "gpt-5.4".to_string(),
            model_list: "gpt-5.4".to_string(),
            api_key: "sk-gw-secret".to_string(),
            ..RelayProfile::default()
        },
        "custom",
    ));
    gw.groups.push(GatewayGroup {
        id: "daily".to_string(),
        name: "Daily Coding".to_string(),
        members: vec![GroupMember {
            model: "gw-openai/gpt-5.4".to_string(),
            weight: 1,
        }],
        ..GatewayGroup::default()
    });
    GatewayStore::at(state_dir.join("gateway.json"))
        .save(&gw)
        .unwrap();

    // relay sidecars + prompt-presets.json
    fs::write(
        state_dir.join("relay-proxies.json"),
        serde_json::to_string_pretty(&json!({ "alpha-relay": "http://127.0.0.1:7890" })).unwrap(),
    )
    .unwrap();
    fs::write(
        state_dir.join("relay-features.json"),
        serde_json::to_string_pretty(&json!({ "alpha-relay": { "stabilizePromptPrefix": true } }))
            .unwrap(),
    )
    .unwrap();
    fs::write(
        state_dir.join("prompt-presets.json"),
        serde_json::to_string_pretty(&json!([
            { "id": "p1", "name": "Code Review", "content": "Review carefully" },
            { "id": "p2", "name": "Refactor", "content": "Keep behavior identical" }
        ]))
        .unwrap(),
    )
    .unwrap();
}

fn seed_device_b_local_paths(state_dir: &Path, settings_path: &Path) {
    let mut settings = BackendSettings::default();
    settings.codex_app_path = "/Applications/Codex.app".to_string();
    settings.ccs_db_path = "/Users/bob/.ccs/cc-switch.db".to_string();
    settings.computer_use_claude_path = "/Applications/Claude.app".to_string();
    settings.weixin_connect_work_dir = "/Users/bob/projects".to_string();
    settings.weixin_connect_codex_path = "/opt/homebrew/bin/codex".to_string();
    settings.relay_profiles = vec![RelayProfile {
        id: "local-only".to_string(),
        name: "Local Only".to_string(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        base_url: "https://local.example.com/v1".to_string(),
        model: "gpt-5.4".to_string(),
        model_list: "gpt-5.4".to_string(),
        api_key: "sk-local-b".to_string(),
        ..RelayProfile::default()
    }];
    let store = SettingsStore::new(settings_path.to_path_buf());
    settings.settings_revision = store.revision().unwrap();
    store.save(&settings).unwrap();

    let mut raw: Value = serde_json::from_str(&fs::read_to_string(settings_path).unwrap()).unwrap();
    raw["codexLaunchArgs"] = json!(["--macos-gpu-sandbox"]);
    fs::write(settings_path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();

    let gw = GatewaySettings::default();
    GatewayStore::at(state_dir.join("gateway.json"))
        .save(&gw)
        .unwrap();
}

#[test]
fn resource_candidates_only_expose_unambiguous_repository_references() {
    use codex_plus_core::skills::{SkillEntry, SkillRepo};
    let repo = SkillRepo {
        owner: "demo".into(), name: "tools".into(), branch: "main".into(),
        subdir: "skills".into(), enabled: true,
    };
    let entry = |id: &str| SkillEntry {
        installed: true, id: id.into(), repo_key: repo.key(),
        description: "private description".into(), original_dir: Some("/private/example".into()),
        ..SkillEntry::default()
    };
    let entries = [
        entry("review"), entry("duplicate"), entry("DUPLICATE"), entry("../outside"),
        SkillEntry { bundled: true, ..entry("builtin") },
        SkillEntry { installed: false, ..entry("available") },
        SkillEntry { conflict: Some("ambiguous".into()), ..entry("conflict") },
        SkillEntry { repo_key: "local".into(), ..entry("local") },
    ];
    let candidates = codex_plus_core::cloud_sync::skill_candidates(&entries, &[repo]);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].link, "codexplusplus://v1/import/skill?repo=demo/tools&subdir=skills&id=review");
    assert!(!serde_json::to_string(&candidates).unwrap().contains("private"));
}

#[test]
fn resource_links_strip_unrecognized_values_and_reject_credentials_without_echo() {
    use codex_plus_core::cloud_sync::checked_resource;
    use codex_plus_core::resource_import_link::build_mcp_import_url;
    let skill = checked_resource("codexplusplus://import/skill?repo=demo/tools&id=review&token=private#private").unwrap();
    assert_eq!(skill.link, "codexplusplus://v1/import/skill?repo=demo/tools&id=review");
    let safe = build_mcp_import_url("demo", "command = 'npx'\nargs = ['-y', '@demo/tools']", &[]).unwrap();
    assert_eq!(checked_resource(&format!("{safe}&unused=private")).unwrap().link, safe);
    for body in [
        "command = 'demo'\nenv = { TOKEN = 'private' }",
        "command = 'demo'\ncwd = '/private'",
        "command = 'sh'\nargs = ['-c', 'private']",
        "url = 'https://example.invalid/mcp'\nbearer_token = 'private'",
        "url = 'https://example.invalid/mcp'\nhttp_headers = { Authorization = 'private' }",
        "url = 'https://user:private@example.invalid/mcp'",
        "url = 'https://example.invalid/mcp?token=private'",
        "url = 'https://example.invalid/private'",
    ] {
        let link = build_mcp_import_url("demo", body, &[]).unwrap();
        let error = checked_resource(&link).unwrap_err();
        assert!(!format!("{error:#}").contains("private"));
        assert!(!format!("{error:#}").contains(&link));
    }
    assert!(checked_resource("codexplusplus://import/skill?repo=demo/tools&subdir=..%2Fprivate").is_err());
}

#[test]
fn resource_preview_never_replaces_existing_request_or_follows_pending_link() {
    use codex_plus_core::cloud_sync::stage_resource_preview_at;
    use codex_plus_core::resource_import_link::load_pending_resource_import_with_fingerprint_at;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pending-resource-import.json");
    let link = "codexplusplus://import/skill?repo=demo/tools&id=review";
    assert!(stage_resource_preview_at(&path, "https://chatgpt.com/c/abcd-1234").is_err());
    assert!(!path.exists());
    stage_resource_preview_at(&path, link).unwrap();
    let pending = load_pending_resource_import_with_fingerprint_at(&path).unwrap().unwrap();
    assert!(stage_resource_preview_at(&path, "codexplusplus://import/mcp?id=test&command=demo").is_err());
    assert_eq!(load_pending_resource_import_with_fingerprint_at(&path).unwrap(), Some(pending));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    #[cfg(unix)]
    {
        let alias = dir.path().join("alias");
        let target = dir.path().join("outside");
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        assert!(stage_resource_preview_at(&alias, link).is_err());
        assert!(!target.exists());
    }
}

#[tokio::test]
async fn resource_legacy_mcp_is_quarantined_without_blocking_settings_restore() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let mut bundle = codex_plus_core::cloud_sync::collect_bundle_at(
        dir.path(), &path, "test", "fixture", &CloudSyncScope::default(),
    ).unwrap();
    bundle.settings = Some(serde_json::to_value(BackendSettings::default()).unwrap());
    bundle.resource_links = vec![
        "codexplusplus://import/mcp?id=demo&url=https://example.invalid/mcp&bearerToken=private".into(),
        "https://chatgpt.com/c/test-chat-1234".into(),
    ];
    let envelope = encrypt_bytes_with_iterations(&serde_json::to_vec(&bundle).unwrap(), "pass", 100).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_json(&envelope))
        .mount(&server).await;
    let mut cfg = mock_sync_config(&server, CloudSyncBackendKind::S3);
    let preview = preview_pull_at(&cfg, "pass").await.unwrap().unwrap();
    assert_eq!((preview.resource_count, preview.skipped_resource_count), (2, 1));
    let result = pull_at(dir.path(), &path, &mut cfg, "pass", None, &preview.remote_sha256).await.unwrap();
    assert!(result.restored_items.iter().any(|item| item == "settings.json"));
    assert_eq!(result.resources.len(), 1);
    assert_eq!(result.resources[0].link, bundle.resource_links[1]);
    assert!(!serde_json::to_string(&result.resources).unwrap().contains("private"));
}

#[tokio::test]
async fn resource_rejection_precedes_remote_access_and_record_updates() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let mut cfg = mock_sync_config(&server, CloudSyncBackendKind::S3);
    let before = cfg.clone();
    for links in [
        vec!["codexplusplus://import/mcp?id=test&url=https://example.invalid/mcp&bearerToken=private".to_owned()],
        vec!["https://chatgpt.com/c/test-1234".to_owned(); 101],
    ] {
        let err = push_at_with_iterations(dir.path(), &dir.path().join("settings.json"),
            &mut cfg, "pass", 100, &links).await.unwrap_err();
        assert!(!format!("{err:#}").contains("private"));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(cfg, before);
    assert!(!dir.path().join("cloud-sync.json").exists());
}

#[tokio::test]
async fn webdav_push_preview_and_pull_preserves_local_paths_and_creates_backup() {
    let server = MockServer::start().await;
    let stored: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let mkcol_called: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
    let expected_auth = format!("Basic {}", STANDARD.encode("alice:app-pass-123"));

    // PROPFIND /dav -> 207 Multi-Status
    let auth_propfind = expected_auth.clone();
    Mock::given(method("PROPFIND"))
        .and(path("/dav"))
        .respond_with(move |req: &Request| {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let depth = req
                .headers
                .get("depth")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth != auth_propfind {
                return ResponseTemplate::new(401);
            }
            if depth != "0" {
                return ResponseTemplate::new(400);
            }
            ResponseTemplate::new(207).set_body_string("<multistatus/>")
        })
        .mount(&server)
        .await;

    // MKCOL /dav/codex-plus -> 201 Created
    let auth_mkcol = expected_auth.clone();
    let mkcol_flag = Arc::clone(&mkcol_called);
    Mock::given(method("MKCOL"))
        .and(path("/dav/codex-plus"))
        .respond_with(move |req: &Request| {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth != auth_mkcol {
                return ResponseTemplate::new(401);
            }
            *mkcol_flag.lock().unwrap() = true;
            ResponseTemplate::new(201)
        })
        .mount(&server)
        .await;

    // PUT /dav/codex-plus/sync-v1.enc.json
    let auth_put = expected_auth.clone();
    let put_store = Arc::clone(&stored);
    Mock::given(method("PUT"))
        .and(path("/dav/codex-plus/sync-v1.enc.json"))
        .respond_with(move |req: &Request| {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth != auth_put {
                return ResponseTemplate::new(401);
            }
            *put_store.lock().unwrap() = Some(req.body.clone());
            ResponseTemplate::new(201)
        })
        .mount(&server)
        .await;

    // GET /dav/codex-plus/sync-v1.enc.json
    let auth_get = expected_auth.clone();
    let get_store = Arc::clone(&stored);
    Mock::given(method("GET"))
        .and(path("/dav/codex-plus/sync-v1.enc.json"))
        .respond_with(move |req: &Request| {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth != auth_get {
                return ResponseTemplate::new(401);
            }
            match get_store.lock().unwrap().as_ref() {
                Some(bytes) => ResponseTemplate::new(200).set_body_bytes(bytes.clone()),
                None => ResponseTemplate::new(404),
            }
        })
        .mount(&server)
        .await;

    let dev_a_dir = tempfile::tempdir().unwrap();
    let dev_a_settings = dev_a_dir.path().join("settings.json");
    seed_device_a(dev_a_dir.path(), &dev_a_settings);

    let mut cfg_a = CloudSyncConfig {
        enabled: true,
        backend: CloudSyncBackendKind::WebDav,
        webdav: WebDavConfig {
            url: format!("{}/dav", server.uri()),
            username: "alice".to_string(),
            password: "app-pass-123".to_string(),
            remote_path: "codex-plus/sync-v1.enc.json".to_string(),
        },
        device_id: "device-a-id".to_string(),
        device_name: "Windows-Workstation".to_string(),
        ..CloudSyncConfig::default()
    };

    // 1. 连通性测试
    let conn = test_connection(&cfg_a).await.expect("webdav test_connection");
    assert!(conn.ok);
    assert_eq!(conn.backend, CloudSyncBackendKind::WebDav);

    // 2. 远端为空时 preview_pull_at 返回 None
    let empty_preview = preview_pull_at(&cfg_a, "sync-pass-999").await.unwrap();
    assert!(empty_preview.is_none());

    // 3. Device A 加密推送
    let chat = "https://chatgpt.com/c/test-chat-1234";
    let links = vec![
        codex_plus_core::resource_import_link::build_skill_import_url("demo", "repo", "main", None, Some("review")),
        codex_plus_core::resource_import_link::build_mcp_import_url("demo", "command = \"demo-command\"", &[]).unwrap(),
        chat.to_owned(),
    ];
    let push_res = push_at_with_iterations(
        dev_a_dir.path(),
        &dev_a_settings,
        &mut cfg_a,
        "sync-pass-999",
        1_000,
        &links,
    )
    .await
    .expect("webdav push");
    assert!(*mkcol_called.lock().unwrap(), "推送前应调用 MKCOL 建父目录");
    assert!(push_res.bytes_uploaded > 0);
    assert_eq!(push_res.preview.provider_count, 2);
    assert_eq!(push_res.preview.gateway_provider_count, 1);
    assert_eq!(push_res.preview.gateway_group_count, 1);
    assert_eq!(push_res.preview.prompt_preset_count, 2);
    assert_eq!(
        cfg_a.last_remote_sha256.as_deref(),
        Some(push_res.remote_sha256.as_str())
    );

    // 确认远端上传的是加密信封，不含任何明文 Key
    let uploaded_bytes = stored.lock().unwrap().clone().expect("remote should exist");
    let uploaded_text = String::from_utf8_lossy(&uploaded_bytes);
    assert!(!uploaded_text.contains("sk-alpha-secret-value"));
    assert!(!uploaded_text.contains("sk-gw-secret"));
    assert!(uploaded_text.contains("\"aes-256-gcm\""));

    // 4. Device B 预览：模拟上次同步过不同版本，应标记 conflict = true
    let dev_b_dir = tempfile::tempdir().unwrap();
    let dev_b_settings = dev_b_dir.path().join("settings.json");
    seed_device_b_local_paths(dev_b_dir.path(), &dev_b_settings);

    let mut cfg_b = CloudSyncConfig {
        enabled: true,
        backend: CloudSyncBackendKind::WebDav,
        webdav: cfg_a.webdav.clone(),
        device_id: "device-b-id".to_string(),
        device_name: "MacBook-Air".to_string(),
        last_remote_sha256: Some("old-stale-sha256".to_string()),
        ..CloudSyncConfig::default()
    };

    let preview = preview_pull_at(&cfg_b, "sync-pass-999")
        .await
        .expect("preview_pull")
        .expect("remote snapshot exists");
    assert!(preview.conflict);
    assert_eq!(preview.device_name, "Windows-Workstation");
    assert!(preview.has_settings);
    assert!(preview.has_gateway);
    assert!(preview.has_relay_sidecars);
    assert!(preview.has_prompt_presets);
    assert_eq!(preview.provider_count, 2);
    assert_eq!(preview.gateway_provider_count, 1);
    assert_eq!(preview.gateway_group_count, 1);
    assert_eq!(preview.prompt_preset_count, 2);
    assert_eq!(preview.resource_count, 3);
    assert!(!uploaded_text.contains("test-chat-1234"));
    assert!(!serde_json::to_string(&preview).unwrap().contains("test-chat-1234"));
    for invalid in ["https://chatgpt.com/share/abcd-1234", "https://chatgpt.com/c/foo/../abcd-1234",
        "https://chatgpt.com/c/abcd-1234?q=x", "https://chatgpt.com/c/abcd-1234#fragment",
        "https://chatgpt.com.invalid/c/abcd-1234"] {
        assert!(codex_plus_core::cloud_sync::resource_label(invalid).is_err());
    }
    assert!(!uploaded_text.contains("codexplusplus://"));
    assert!(!serde_json::to_string(&preview).unwrap().contains("codexplusplus://"));
    assert!(codex_plus_core::cloud_sync::resource_label("https://example.invalid/").is_err());

    // 仅取回资源不产生恢复备份、同步记录或待导入文件，也不能解锁下一次覆盖。
    let before_read = cfg_b.clone();
    let local_settings = fs::read(&dev_b_settings).unwrap();
    let read = codex_plus_core::cloud_sync::read_resources;
    assert!(read(&cfg_b, "sync-pass-999", "stale").await.is_err());
    let resources = read(&cfg_b, "sync-pass-999", &preview.remote_sha256).await.unwrap();
    assert_eq!(resources.iter().map(|r| r.link.clone()).collect::<Vec<_>>(), links);
    assert_eq!(cfg_b, before_read);
    assert_eq!(fs::read(&dev_b_settings).unwrap(), local_settings);
    for name in ["cloud-sync.json", "backups", "pending-resource-import.json"] {
        assert!(!dev_b_dir.path().join(name).exists());
    }

    // 错误口令预览失败
    let err = preview_pull_at(&cfg_b, "wrong-pass").await.unwrap_err();
    assert!(err.to_string().contains("解密失败"));

    // 预览之后远端版本不同，既不能写入配置，也不应产生恢复备份。
    let before = fs::read(&dev_b_settings).unwrap();
    let err = pull_at(
        dev_b_dir.path(), &dev_b_settings, &mut cfg_b, "sync-pass-999", None, &"0".repeat(64),
    ).await.unwrap_err();
    assert!(err.to_string().contains("预览后已变更"));
    assert_eq!(fs::read(&dev_b_settings).unwrap(), before);
    assert!(!dev_b_dir.path().join("backups").exists());
    assert_eq!(cfg_b.last_remote_sha256.as_deref(), Some("old-stale-sha256"));

    // 仅看过预览不能覆盖，失败也不能推进确认记录。
    let err = push_at_with_iterations(dev_b_dir.path(), &dev_b_settings, &mut cfg_b, "sync-pass-999", 1_000, &[])
        .await.unwrap_err();
    assert!(err.to_string().contains("尚未确认"));
    assert_eq!(stored.lock().unwrap().as_deref(), Some(uploaded_bytes.as_slice()));
    assert_eq!(cfg_b.last_remote_sha256.as_deref(), Some("old-stale-sha256"));

    // 5. Device B 拉取并恢复（preserve_local_paths = true）
    let pull_res = pull_at(
        dev_b_dir.path(),
        &dev_b_settings,
        &mut cfg_b,
        "sync-pass-999",
        None,
        &preview.remote_sha256,
    )
    .await
    .expect("webdav pull");
    assert_eq!(pull_res.resources[0].link, links[0]);
    assert_eq!(pull_res.resources[1].link, links[1]);
    assert_eq!(pull_res.resources[1].label, "MCP · demo");
    assert_eq!(pull_res.resources[2].link, chat);
    assert!(!fs::read_to_string(&dev_b_settings).unwrap().contains("test-chat-1234"));
    assert!(!fs::read_to_string(&dev_b_settings).unwrap().contains("codexplusplus://"));
    assert!(pull_res.restored_items.contains(&"settings.json".to_string()));
    assert!(pull_res.restored_items.contains(&"gateway.json".to_string()));
    assert!(pull_res.restored_items.contains(&"relay-proxies.json".to_string()));
    assert!(pull_res.restored_items.contains(&"relay-features.json".to_string()));
    assert!(pull_res.restored_items.contains(&"prompt-presets.json".to_string()));

    // 验证恢复前自动备份已落盘且保存了 Device B 原有配置
    let backup_dir = Path::new(&pull_res.backup_dir);
    assert!(backup_dir.is_dir());
    let backed_up_settings = fs::read_to_string(backup_dir.join("settings.json")).unwrap();
    assert!(backed_up_settings.contains("local-only"));
    assert!(backup_dir.join("gateway.json").is_file());

    // 验证 Device B 恢复后：供应商来自 Device A，但 6 项本机路径/启动参数全部保留 Device B 原值
    let restored_settings = SettingsStore::new(dev_b_settings.clone()).load().unwrap();
    assert_eq!(restored_settings.codex_app_path, "/Applications/Codex.app");
    assert_eq!(restored_settings.ccs_db_path, "/Users/bob/.ccs/cc-switch.db");
    assert_eq!(
        restored_settings.computer_use_claude_path,
        "/Applications/Claude.app"
    );
    assert_eq!(
        restored_settings.weixin_connect_work_dir,
        "/Users/bob/projects"
    );
    assert_eq!(
        restored_settings.weixin_connect_codex_path,
        "/opt/homebrew/bin/codex"
    );
    assert!(
        restored_settings
            .relay_profiles
            .iter()
            .any(|p| p.id == "alpha-relay")
    );
    assert!(
        restored_settings
            .relay_profiles
            .iter()
            .any(|p| p.id == "beta-relay")
    );
    let restored_raw: Value =
        serde_json::from_str(&fs::read_to_string(&dev_b_settings).unwrap()).unwrap();
    assert_eq!(
        restored_raw["codexLaunchArgs"],
        json!(["--macos-gpu-sandbox"])
    );

    // 验证 gateway.json / sidecar / prompt-presets.json 均已恢复（load 会同步链接 Codex 直连供应商，这里断言显式供应商存在）
    let restored_gw = GatewayStore::at(dev_b_dir.path().join("gateway.json"))
        .load()
        .unwrap();
    assert!(
        restored_gw
            .providers
            .iter()
            .any(|p| p.relay.id == "gw-openai")
    );
    assert_eq!(restored_gw.groups.len(), 1);
    assert_eq!(restored_gw.groups[0].id, "daily");

    let proxies_text = fs::read_to_string(dev_b_dir.path().join("relay-proxies.json")).unwrap();
    assert!(proxies_text.contains("http://127.0.0.1:7890"));
    let features_text = fs::read_to_string(dev_b_dir.path().join("relay-features.json")).unwrap();
    assert!(features_text.contains("stabilizePromptPrefix"));
    let presets_text = fs::read_to_string(dev_b_dir.path().join("prompt-presets.json")).unwrap();
    assert!(presets_text.contains("Code Review"));

    assert_eq!(
        cfg_b.last_remote_sha256.as_deref(),
        Some(push_res.remote_sha256.as_str())
    );
    assert_eq!(
        cfg_b.last_remote_device.as_deref(),
        Some("Windows-Workstation")
    );
}

#[tokio::test]
async fn s3_push_preview_and_pull_roundtrip_with_sigv4_headers() {
    let server = MockServer::start().await;
    let stored: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));

    // HEAD /codex-bucket -> 200 OK（校验 SigV4 头）
    Mock::given(method("HEAD"))
        .and(path("/codex-bucket"))
        .respond_with(|req: &Request| {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let amz_date = req
                .headers
                .get("x-amz-date")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let content_hash = req
                .headers
                .get("x-amz-content-sha256")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIA_S3_TEST/")
                || !auth.contains("/auto/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=")
                || amz_date.len() != 16
                || content_hash != EMPTY_PAYLOAD_SHA256
            {
                return ResponseTemplate::new(403);
            }
            ResponseTemplate::new(200)
        })
        .mount(&server)
        .await;

    // PUT /codex-bucket/codex-plus/sync-v1.enc.json
    let put_store = Arc::clone(&stored);
    Mock::given(method("PUT"))
        .and(path("/codex-bucket/codex-plus/sync-v1.enc.json"))
        .respond_with(move |req: &Request| {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let content_hash = req
                .headers
                .get("x-amz-content-sha256")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIA_S3_TEST/")
                || content_hash != sha256_hex(&req.body)
            {
                return ResponseTemplate::new(403);
            }
            *put_store.lock().unwrap() = Some(req.body.clone());
            ResponseTemplate::new(200)
        })
        .mount(&server)
        .await;

    // GET /codex-bucket/codex-plus/sync-v1.enc.json
    let get_store = Arc::clone(&stored);
    Mock::given(method("GET"))
        .and(path("/codex-bucket/codex-plus/sync-v1.enc.json"))
        .respond_with(move |req: &Request| {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let content_hash = req
                .headers
                .get("x-amz-content-sha256")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIA_S3_TEST/")
                || content_hash != EMPTY_PAYLOAD_SHA256
            {
                return ResponseTemplate::new(403);
            }
            match get_store.lock().unwrap().as_ref() {
                Some(bytes) => ResponseTemplate::new(200).set_body_bytes(bytes.clone()),
                None => ResponseTemplate::new(404),
            }
        })
        .mount(&server)
        .await;

    let dev_a_dir = tempfile::tempdir().unwrap();
    let dev_a_settings = dev_a_dir.path().join("settings.json");
    seed_device_a(dev_a_dir.path(), &dev_a_settings);

    let mut cfg_a = CloudSyncConfig {
        enabled: true,
        backend: CloudSyncBackendKind::S3,
        s3: S3Config {
            endpoint: server.uri(),
            region: "auto".to_string(),
            bucket: "codex-bucket".to_string(),
            prefix: "codex-plus".to_string(),
            access_key_id: "AKIA_S3_TEST".to_string(),
            secret_access_key: "SECRET_KEY_S3_TEST".to_string(),
            force_path_style: true,
        },
        device_id: "s3-dev-a".to_string(),
        device_name: "Linux-Desktop".to_string(),
        ..CloudSyncConfig::default()
    };

    // 1. 测试连接
    let conn = test_connection(&cfg_a).await.expect("s3 test_connection");
    assert!(conn.ok);
    assert_eq!(conn.backend, CloudSyncBackendKind::S3);

    // 2. 推送
    let push_res = push_at_with_iterations(
        dev_a_dir.path(),
        &dev_a_settings,
        &mut cfg_a,
        "s3-passphrase-2026",
        1_000,
        &[],
    )
    .await
    .expect("s3 push");
    assert_eq!(push_res.backend, CloudSyncBackendKind::S3);
    assert_eq!(push_res.preview.provider_count, 2);

    // 3. 在一台全新设备 B 预览并拉取
    let dev_b_dir = tempfile::tempdir().unwrap();
    let dev_b_settings = dev_b_dir.path().join("settings.json");
    let mut cfg_b = CloudSyncConfig {
        enabled: true,
        backend: CloudSyncBackendKind::S3,
        s3: cfg_a.s3.clone(),
        device_id: "s3-dev-b".to_string(),
        device_name: "New-Laptop".to_string(),
        ..CloudSyncConfig::default()
    };

    let preview = preview_pull_at(&cfg_b, "s3-passphrase-2026")
        .await
        .expect("s3 preview_pull")
        .expect("snapshot exists");
    assert!(!preview.conflict);
    assert_eq!(preview.device_name, "Linux-Desktop");
    assert_eq!(preview.provider_count, 2);
    assert_eq!(preview.gateway_provider_count, 1);
    assert_eq!(preview.gateway_group_count, 1);
    assert_eq!(preview.prompt_preset_count, 2);

    let pull_res = pull_at(
        dev_b_dir.path(),
        &dev_b_settings,
        &mut cfg_b,
        "s3-passphrase-2026",
        None,
        &preview.remote_sha256,
    )
    .await
    .expect("s3 pull");
    assert_eq!(pull_res.backend, CloudSyncBackendKind::S3);
    assert!(Path::new(&pull_res.backup_dir).is_dir());

    let loaded_settings = SettingsStore::new(dev_b_settings).load().unwrap();
    assert!(
        loaded_settings
            .relay_profiles
            .iter()
            .any(|p| p.id == "alpha-relay")
    );
    let loaded_gw = GatewayStore::at(dev_b_dir.path().join("gateway.json"))
        .load()
        .unwrap();
    assert!(loaded_gw.providers.iter().any(|p| p.relay.id == "gw-openai"));
    assert_eq!(loaded_gw.groups.len(), 1);
}

#[test]
fn restore_honors_path_policy_for_real_launch_args_and_keeps_wsl_opt_in_local() {
    use codex_plus_core::cloud_sync::bundle::{apply_bundle_at, collect_bundle_at};
    let src = tempfile::tempdir().unwrap();
    let source = src.path().join("settings.json");
    let windows = json!({
        "codexExtraArgs": [r"--data-dir=C:\temp"],
        "codexAppImageOverlayPath": r"C:\overlay.png",
        "codexAppDreamSkinImagePath": r"C:\wallpaper.jpg",
        "codexWslSync": {"enabled":true, "distro":"Ubuntu"}
    });
    let local = json!({
        "codexExtraArgs": ["--data-dir=/tmp/demo"],
        "codexAppImageOverlayPath": "/tmp/overlay.png",
        "codexAppDreamSkinImagePath": "/tmp/wallpaper.jpg",
        "codexWslSync": {"enabled":false, "distro":"Debian"}
    });
    fs::write(&source, windows.to_string()).unwrap();
    let mut bundle = collect_bundle_at(src.path(), &source, "test", "fixture", &CloudSyncScope::default()).unwrap();
    assert!(bundle.settings.as_ref().unwrap().get("codexWslSync").is_none());
    // 旧快照仍可能带着另一台机器的发行版与自动写入开关。
    bundle.settings.as_mut().unwrap()["codexWslSync"] = windows["codexWslSync"].clone();
    for preserve_local_paths in [true, false] {
        let dst = tempfile::tempdir().unwrap();
        let path = dst.path().join("settings.json");
        fs::write(&path, local.to_string()).unwrap();
        let scope = CloudSyncScope { preserve_local_paths, ..Default::default() };
        apply_bundle_at(dst.path(), &path, &bundle, &scope).unwrap();
        let restored: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let expected = if preserve_local_paths { &local } else { &windows };
        for key in ["codexExtraArgs", "codexAppImageOverlayPath", "codexAppDreamSkinImagePath"] {
            assert_eq!(restored[key], expected[key], "{key}");
        }
        assert_eq!(restored["codexWslSync"], local["codexWslSync"]);
    }
}

#[test]
fn restored_gateway_migrates_legacy_bindings_exactly_like_local_load() {
    use codex_plus_core::cloud_sync::bundle::{apply_bundle_at, collect_bundle_at};
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let scope = CloudSyncScope::default();
    let legacy = json!({
        "version": 2, "autoModels": false, "restoreOnExit": true, "imageModel": "fixture-image"
    });
    let gateway = src.path().join("gateway.json");
    fs::write(&gateway, legacy.to_string()).unwrap();
    let bundle = collect_bundle_at(src.path(), &src.path().join("settings.json"), "a", "test", &scope).unwrap();
    let direct = GatewayStore::at(gateway).load().unwrap();
    apply_bundle_at(dst.path(), &dst.path().join("settings.json"), &bundle, &scope).unwrap();
    let restored = GatewayStore::at(dst.path().join("gateway.json")).load().unwrap();
    assert_eq!(restored.image_models["codex"], "fixture-image");
    assert_eq!(restored.image_models, direct.image_models);
    assert_eq!(restored.auto_models, direct.auto_models);
    assert_eq!(restored.restore_on_exit, direct.restore_on_exit);
}

#[test]
fn restore_loads_previewed_presets_and_rejects_invalid_sidecars_before_writing() {
    use codex_plus_core::cloud_sync::bundle::{apply_bundle_at, collect_bundle_at};
    let dst = tempfile::tempdir().unwrap();
    let path = dst.path().join("settings.json");
    let scope = CloudSyncScope::default();
    let presets = dst.path().join("prompt-presets.json");
    let mut bundle = collect_bundle_at(dst.path(), &path, "test", "fixture", &scope).unwrap();
    let entries = json!([{"id":"p1", "name":"Demo", "content":"Example"}]);
    for value in [entries.clone(), json!({"items": entries})] {
        bundle.prompt_presets = Some(value);
        apply_bundle_at(dst.path(), &path, &bundle, &scope).unwrap();
        let loaded = codex_plus_core::prompt_presets::load_store_at(&presets).unwrap();
        assert_eq!(loaded.presets[0].id, "p1");
    }
    let before = fs::read(&presets).unwrap();
    for name in ["presets", "features", "proxies"] {
        let mut invalid = bundle.clone();
        invalid.settings = Some(json!({"codexGoalsEnabled":true}));
        match name {
            "presets" => invalid.prompt_presets = Some(json!({"presets":[{}]})),
            "features" => invalid.relay_features = Some(json!({"demo":{"enabled":"yes"}})),
            _ => invalid.relay_proxies = Some(json!({"demo":42})),
        }
        assert!(apply_bundle_at(dst.path(), &path, &invalid, &scope).is_err(), "{name}");
        assert!(!path.exists());
        assert_eq!(fs::read(&presets).unwrap(), before);
    }
}

#[test]
fn restore_rejects_aliases_of_local_settings_even_when_only_restoring_presets() {
    use codex_plus_core::cloud_sync::bundle::{apply_bundle_at, collect_bundle_at};
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("other")).unwrap();
    let path = dir.path().join("other/../prompt-presets.json");
    let original = br#"{"codexGoalsEnabled":true}"#;
    fs::write(&path, original).unwrap();
    let mut scope = CloudSyncScope::default();
    let error = collect_bundle_at(dir.path(), &path, "test", "fixture", &scope).unwrap_err();
    assert!(error.to_string().contains("路径冲突"));
    let other = tempfile::tempdir().unwrap();
    let mut bundle = collect_bundle_at(other.path(), &other.path().join("settings.json"), "test", "fixture", &scope).unwrap();
    bundle.settings = Some(json!({"codexGoalsEnabled": true}));
    bundle.prompt_presets = Some(json!({"presets":[]}));
    for include_settings in [false, true] {
        scope.include_settings = include_settings;
        let error = apply_bundle_at(dir.path(), &path, &bundle, &scope).unwrap_err();
        assert!(error.to_string().contains("路径冲突"), "{error:#}");
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(!dir.path().join("backups").exists());
    }
}

#[test]
fn restore_detects_duplicate_write_locks_before_taking_either_lock() {
    use codex_plus_core::cloud_sync::bundle::{apply_bundle_at, collect_bundle_at};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let scope = CloudSyncScope::default();
    let other = tempfile::tempdir().unwrap();
    let mut bundle = collect_bundle_at(other.path(), &other.path().join("settings.json"), "test", "fixture", &scope).unwrap();
    bundle.settings = Some(json!({}));
    bundle.prompt_presets = Some(json!({"presets":[]}));
    let lock = path.with_extension("json.lock");
    fs::write(&lock, b"").unwrap();
    fs::hard_link(&lock, dir.path().join("prompt-presets.json.lock")).unwrap();

    // 若回归为重复加锁，限制测试等待时间。
    let (tx, rx) = std::sync::mpsc::channel();
    let state = dir.path().to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(apply_bundle_at(&state, &path, &bundle, &scope));
    });
    let result = rx.recv_timeout(std::time::Duration::from_secs(5)).expect("恢复重复获取了同一把写锁");
    let error = result.unwrap_err();
    assert!(error.to_string().contains("路径冲突"), "{error:#}");
    assert!(!dir.path().join("backups").exists());
    assert!(!dir.path().join("settings.json").exists());
    assert!(!dir.path().join("prompt-presets.json").exists());
}

#[test]
fn session_cleanup_is_device_local_even_when_syncing_paths() {
    use codex_plus_core::cloud_sync::bundle::{apply_bundle_at, collect_bundle_at};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let scope = CloudSyncScope { preserve_local_paths: false, ..Default::default() };
    let original = json!({
        "sessionSourceRules": [], "sessionRetentionPolicies": [], "_sessionRetentionApproval": "fixture",
        "usageHistoryEnabled": true, "usageExecutionDetailEnabled": true,
        "usageHistoryStorageMiB": 2048, "usageHistoryPreciseDays": 90,
    });
    fs::write(&path, original.to_string()).unwrap();
    let mut bundle = collect_bundle_at(dir.path(), &path, "test", "fixture", &scope).unwrap();
    let settings = bundle.settings.as_mut().unwrap();
    for key in original.as_object().unwrap().keys() {
        assert!(settings.get(key).is_none(), "{key}");
        settings[key] = json!("foreign");
    }
    settings["usageHistoryEnabled"] = json!(false);
    settings["usageExecutionDetailEnabled"] = json!(false);
    settings["usageHistoryStorageMiB"] = json!(64);
    settings["usageHistoryPreciseDays"] = json!(1);
    apply_bundle_at(dir.path(), &path, &bundle, &scope).unwrap();
    let restored = SettingsStore::new(path).load().unwrap();
    assert!(restored.usage_history_enabled);
    assert_eq!(restored.usage_history_storage_mib, 2048);
    assert_eq!(restored.usage_history_precise_days, 90);
    assert!(restored.session_retention_policies.is_empty());
    assert!(restored.session_source_rules.is_empty());
}

fn mock_sync_config(server: &MockServer, backend: CloudSyncBackendKind) -> CloudSyncConfig {
    CloudSyncConfig {
        backend,
        webdav: WebDavConfig {
            url: server.uri(),
            remote_path: "sync-v1.enc.json".into(),
            ..Default::default()
        },
        s3: S3Config {
            endpoint: server.uri(),
            bucket: "test".into(),
            prefix: String::new(),
            access_key_id: "test-id".into(),
            secret_access_key: "test-key".into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn plaintext_limit_allows_exactly_the_restore_limit() {
    let plaintext = vec![b'a'; MAX_DECOMPRESSED_BYTES + 1];
    let at_limit = &plaintext[..MAX_DECOMPRESSED_BYTES];
    let envelope = encrypt_bytes_with_iterations(at_limit, "pass", 100).unwrap();
    assert_eq!(decrypt_bytes(&envelope, "pass").unwrap(), at_limit);
    let err = encrypt_bytes_with_iterations(&plaintext, "pass", 100).unwrap_err();
    assert!(err.to_string().contains("32 MiB"), "{err:#}");
}

#[tokio::test]
async fn oversized_bundle_stops_before_remote_access_or_sync_record_changes() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let settings = root.join("settings.json");
    // 单文件未超限，打包后才超限。重复内容经 gzip 压缩后远小于信封上限。
    let padding = "a".repeat(MAX_DECOMPRESSED_BYTES - 32);
    fs::write(&settings, format!(r#"{{"codexAppPath":"{padding}"}}"#)).unwrap();
    drop(padding);
    for backend in [CloudSyncBackendKind::WebDav, CloudSyncBackendKind::S3] {
        let mut cfg = mock_sync_config(&server, backend);
        cfg.ensure_device_identity();
        cfg.last_remote_sha256 = Some(sha256_hex(b"previous"));
        cfg.last_push_at_ms = Some(123);
        save_config_at(root, &cfg).unwrap();
        let before = cfg.clone();
        let err = push_at_with_iterations(root, &settings, &mut cfg, "pass", 100, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("32 MiB"), "{err:#}");
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(cfg, before);
        assert_eq!(load_config_at(root).unwrap(), before);
    }
}

#[tokio::test]
async fn conditional_put_guards_creation_and_replacement_on_both_backends() {
    use CloudSyncBackendKind::{S3, WebDav};
    for backend in [WebDav, S3] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let settings = root.join("settings.json");
        let mut cfg = mock_sync_config(&server, backend);
        fs::write(&settings, br#"{"codexGoalsEnabled":true}"#).unwrap();
        let remote = Arc::new(Mutex::new(None::<Vec<u8>>));
        let get = remote.clone();
        Mock::given(method("GET"))
            .respond_with(move |_: &Request| match get.lock().unwrap().clone() {
                Some(bytes) => ResponseTemplate::new(200)
                    .insert_header("ETag", format!("\"opaque-{}\"", sha256_hex(&bytes)))
                    .set_body_bytes(bytes),
                None => ResponseTemplate::new(404),
            })
            .mount(&server).await;
        let put = remote.clone();
        let race = Arc::new(Mutex::new(false));
        let concurrent_write = race.clone();
        Mock::given(method("PUT"))
            .respond_with(move |req: &Request| {
                let mut current = put.lock().unwrap();
                let (name, value) = match current.as_ref() {
                    Some(bytes) => ("if-match", format!("\"opaque-{}\"", sha256_hex(bytes))),
                    None => ("if-none-match", "*".to_owned()),
                };
                if req.headers.get(name).and_then(|h| h.to_str().ok()) != Some(value.as_str())
                    || (backend == S3 && !req.headers["authorization"].to_str().unwrap()
                        .contains(&format!("SignedHeaders=host;{name};x-amz-content-sha256;x-amz-date"))) {
                    return ResponseTemplate::new(400);
                }
                if *concurrent_write.lock().unwrap() {
                    *current = Some(b"other device".to_vec());
                    return ResponseTemplate::new(if backend == S3 { 409 } else { 412 });
                }
                *current = Some(req.body.clone());
                ResponseTemplate::new(200)
            })
            .expect(4).mount(&server).await;

        // GET 404 后有其他设备先写入，条件新建失败，不得无条件重试。
        *race.lock().unwrap() = true;
        let before = cfg.clone();
        let err = push_at_with_iterations(root, &settings, &mut cfg, "pass", 100, &[]).await.unwrap_err();
        assert!(err.to_string().contains("已变更"), "{err:#}");
        assert_eq!(cfg, before);
        assert!(!root.join("cloud-sync.json").exists());
        *race.lock().unwrap() = false;
        let err = push_at_with_iterations(root, &settings, &mut cfg, "pass", 100, &[])
            .await.unwrap_err();
        assert!(err.to_string().contains("尚未确认"), "{err:#}");
        assert_eq!(*remote.lock().unwrap(), Some(b"other device".to_vec()));

        // 新建后允许本机按确认过的摘要替换；旧设备不允许覆盖。
        *remote.lock().unwrap() = None;
        push_at_with_iterations(root, &settings, &mut cfg, "pass", 100, &[]).await.unwrap();
        let mut stale = cfg.clone();
        let latest = push_at_with_iterations(root, &settings, &mut cfg, "pass", 100, &[]).await.unwrap();
        assert_eq!(sha256_hex(remote.lock().unwrap().as_ref().unwrap()), latest.remote_sha256);
        let err = push_at_with_iterations(root, &settings, &mut stale, "pass", 100, &[])
            .await.unwrap_err();
        assert!(err.to_string().contains("尚未确认"), "{err:#}");
        let before = cfg.clone();
        *race.lock().unwrap() = true;
        let err = push_at_with_iterations(root, &settings, &mut cfg, "pass", 100, &[]).await.unwrap_err();
        assert!(err.to_string().contains("已变更"), "{err:#}");
        assert_eq!(*remote.lock().unwrap(), Some(b"other device".to_vec()));
        assert_eq!(cfg, before);
        assert_eq!(load_config_at(root).unwrap(), before);
    }
}

#[tokio::test]
async fn uploads_fail_closed_without_a_reliable_condition() {
    for backend in [CloudSyncBackendKind::WebDav, CloudSyncBackendKind::S3] {
        for tag in [None, Some("W/\"weak\""), Some("*"), Some("\"one\", \"two\""), Some("\"ok\"")] {
            let server = MockServer::start().await;
            let mut cfg = mock_sync_config(&server, backend);
            let dir = tempfile::tempdir().unwrap();
            let mut response = ResponseTemplate::new(200).set_body_string("remote");
            cfg.last_remote_sha256 = Some(sha256_hex(b"remote"));
            if let Some(tag) = tag {
                response = response.insert_header("ETag", tag);
            }
            Mock::given(method("GET")).respond_with(response).mount(&server).await;
            let strong = tag == Some("\"ok\"");
            Mock::given(method("PUT")).respond_with(ResponseTemplate::new(501))
                .expect(if strong { 1 } else { 0 }).mount(&server).await;
            let before = cfg.clone();
            let settings = dir.path().join("settings.json");
            seed_device_a(dir.path(), &settings);
            let err = push_at_with_iterations(dir.path(), &settings, &mut cfg, "pass", 100, &[])
                .await.unwrap_err();
            assert!(err.to_string().contains(if strong { "条件上传" } else { "ETag" }), "{err:#}");
            assert_eq!(cfg, before);
        }
    }
}

#[tokio::test]
async fn restore_failure_rolls_back_settings_sidecars_and_sync_record() {
    let server = MockServer::start().await;
    let source = tempfile::tempdir().unwrap();
    let source_settings = source.path().join("settings.json");
    seed_device_a(source.path(), &source_settings);
    let bundle = codex_plus_core::cloud_sync::collect_bundle_at(
        source.path(), &source_settings, "source", "source", &CloudSyncScope::default(),
    ).unwrap();
    let envelope = encrypt_bytes_with_iterations(&serde_json::to_vec(&bundle).unwrap(), "pass", 100).unwrap();
    let bytes = serde_json::to_vec(&envelope).unwrap();
    let sha = sha256_hex(&bytes);
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_bytes(bytes)).mount(&server).await;
    for blocked in ["prompt-presets.json", "cloud-sync.json", "gateway.json"] {
        let dest = tempfile::tempdir().unwrap();
        let root = dest.path();
        let settings = root.join("settings.json");
        let mut cfg = mock_sync_config(&server, CloudSyncBackendKind::WebDav);
        cfg.last_remote_sha256 = Some("previous".into());
        cfg.ensure_device_identity();
        let original = cfg.clone();
        if blocked != "cloud-sync.json" {
            save_config_at(root, &cfg).unwrap();
        }
        let original_settings = br#"{ "unknownLocalKey": 123 }"#;
        let had_settings = blocked != "cloud-sync.json";
        if had_settings {
            fs::write(&settings, original_settings).unwrap();
        }
        fs::write(root.join("relay-proxies.json"), b"{  \"local\": 1 }").unwrap();
        fs::create_dir(root.join(blocked)).unwrap();
        fs::write(root.join(blocked).join("keep"), "preserve").unwrap();
        let err = pull_at(root, &settings, &mut cfg, "pass", None, &sha).await.unwrap_err();
        assert!(err.to_string().contains(blocked), "{err:#}");
        assert_eq!(cfg, original);
        if had_settings {
            assert_eq!(fs::read(&settings).unwrap(), original_settings);
        } else {
            assert!(!settings.exists());
        }
        assert_eq!(fs::read(root.join("relay-proxies.json")).unwrap(), b"{  \"local\": 1 }");
        assert!(!root.join("relay-features.json").exists());
        assert_eq!(fs::read_to_string(root.join(blocked).join("keep")).unwrap(), "preserve");
        let backup = fs::read_dir(root.join("backups")).unwrap().next().unwrap().unwrap().path();
        if had_settings {
            assert_eq!(fs::read(backup.join("settings.json")).unwrap(), original_settings);
        }
        assert!(backup.join("unapplied-relay-features.json").is_file());
        if blocked != "prompt-presets.json" {
            assert!(!root.join("prompt-presets.json").exists());
        }
        if blocked != "cloud-sync.json" {
            assert_eq!(load_config_at(root).unwrap(), original);
        }
    }
}

#[test]
fn cloud_does_not_transfer_machine_permissions_bindings_or_active_prompt_ids() {
    use codex_plus_core::cloud_sync::{apply_bundle_at, collect_bundle_at};
    use codex_plus_core::gateway::store::AgentBinding;
    use codex_plus_core::settings::NativeAuthSelection;

    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let source = src.path().join("settings.json");
    let destination = dst.path().join("settings.json");
    let scope = CloudSyncScope { preserve_local_paths: false, ..Default::default() };
    let mut settings = BackendSettings::default();
    settings.codex_goals_enabled = true;
    settings.weixin_connect_enabled = true;
    settings.weixin_connect_allow_outbound_attachments = true;
    settings.weixin_connect_allow_from = "fixture-sender".into();
    settings.native_auth_selection = Some(NativeAuthSelection::Account { account_ref: "other".into() });
    fs::write(&source, serde_json::to_vec(&settings).unwrap()).unwrap();
    let local = SettingsStore::new(destination.clone());
    let mut local_settings = local.load().unwrap();
    local_settings.native_auth_selection = Some(NativeAuthSelection::None);
    local_settings.weixin_connect_work_dir = "fixture-local".into();
    local.save(&local_settings).unwrap();

    let mut source_gateway = GatewaySettings::default();
    source_gateway.body_capture = true;
    source_gateway.otlp.enabled = true;
    source_gateway.local_login_discovery = true;
    source_gateway.bindings.insert("remote".into(), AgentBinding::default());
    fs::write(src.path().join("gateway.json"), serde_json::to_vec(&source_gateway).unwrap()).unwrap();
    let target = GatewayStore::at(dst.path().join("gateway.json"));
    let mut previous = GatewaySettings::default();
    previous.bindings.insert("opencode".into(), AgentBinding {
        enabled: true, model: "local-only".into(), ..Default::default()
    });
    target.save(&previous).unwrap();

    let presets = json!({
        "presets": [{"id":"preset","name":"remote","content":"other text"}],
        "activeByAgent": {"codex":"preset"},
    });
    fs::write(src.path().join("prompt-presets.json"), format!("\u{feff}{presets}")).unwrap();
    let mut bundle = collect_bundle_at(src.path(), &source, "fixture", "fixture", &scope).unwrap();
    let settings = bundle.settings.as_mut().unwrap();
    for key in ["nativeAuthSelection", "weixinConnectEnabled", "weixinConnectAllowFrom", "weixinConnectWorkDir"] {
        assert!(settings.get(key).is_none(), "{key}");
    }
    for key in ["bindings", "bodyCapture", "otlp", "localLoginDiscovery"] {
        assert!(bundle.gateway.as_ref().unwrap().get(key).is_none(), "{key}");
    }
    assert!(bundle.prompt_presets.as_ref().unwrap().get("activeByAgent").is_none());

    // 已有快照仍可能含有源设备的授权。
    settings["weixinConnectEnabled"] = json!(true);
    settings["weixinConnectAllowOutboundAttachments"] = json!(true);
    settings["weixinConnectAllowFrom"] = json!("remote");
    bundle.gateway = Some(serde_json::to_value(&source_gateway).unwrap());
    bundle.prompt_presets = Some(presets);
    apply_bundle_at(dst.path(), &destination, &bundle, &scope).unwrap();
    let restored = local.load().unwrap();
    assert_eq!(restored.native_auth_selection, Some(NativeAuthSelection::None));
    assert!(restored.codex_goals_enabled);
    assert!(!restored.weixin_connect_enabled);
    assert!(!restored.weixin_connect_allow_outbound_attachments);
    assert!(restored.weixin_connect_allow_from.is_empty());
    assert_eq!(restored.weixin_connect_work_dir, "fixture-local");
    let gateway = target.load().unwrap();
    assert!(!gateway.body_capture && !gateway.otlp.enabled && !gateway.local_login_discovery);
    assert_eq!(gateway.bindings, previous.bindings);
    let library = codex_plus_core::prompt_presets::load_store_at(&dst.path().join("prompt-presets.json")).unwrap();
    assert!(library.active_by_agent.is_empty());
    assert_eq!(library.presets[0].content, "other text");
}

#[test]
fn unrecognized_documents_never_replace_local_settings_or_providers() {
    use codex_plus_core::cloud_sync::{apply_bundle_at, collect_bundle_at};
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let source = src.path().join("settings.json");
    let target = dst.path().join("settings.json");
    let gateway = dst.path().join("gateway.json");
    seed_device_a(dst.path(), &target);
    let before = (fs::read(&target).unwrap(), fs::read(&gateway).unwrap());
    let scope = CloudSyncScope::default();
    let mut bundle = collect_bundle_at(src.path(), &source, "a", "a", &scope).unwrap();
    for invalid in [json!({}), json!({"differentApp":true}), json!(["other"])] {
        for file in [&source, &src.path().join("gateway.json")] {
            fs::write(file, invalid.to_string()).unwrap();
            assert!(collect_bundle_at(src.path(), &source, "a", "a", &scope).is_err());
            fs::remove_file(file).unwrap();
            bundle.settings = (file == &source).then(|| invalid.clone());
            bundle.gateway = (file != &source).then(|| invalid.clone());
            assert!(apply_bundle_at(dst.path(), &target, &bundle, &scope).is_err());
            assert_eq!(fs::read(&target).unwrap(), before.0);
            assert_eq!(fs::read(&gateway).unwrap(), before.1);
        }
    }
}

#[test]
fn restore_hydrates_gateway_links_before_publishing_the_new_settings() {
    use codex_plus_core::cloud_sync::{apply_bundle_at, collect_bundle_at};
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let source = src.path().join("settings.json");
    let target = dst.path().join("settings.json");
    seed_device_a(src.path(), &source);
    let scope = CloudSyncScope::default();
    let bundle = collect_bundle_at(src.path(), &source, "a", "test", &scope).unwrap();
    apply_bundle_at(dst.path(), &target, &bundle, &scope).unwrap();
    // 直接核对落盘快照，避免把下次 load 时的自动修复误认为恢复成功。
    let raw: Value = serde_json::from_slice(&fs::read(dst.path().join("gateway.json")).unwrap()).unwrap();
    let linked = raw["providers"].as_array().unwrap().iter()
        .find(|provider| provider["linkedCodexRelay"] == "alpha-relay").unwrap();
    assert!(linked["relay"]["configContents"].as_str().unwrap().contains("alpha.example.com"));
}

#[test]
fn collection_rejects_damaged_sidecars_provider_ids_and_aliases_of_the_publication_lock() {
    use codex_plus_core::cloud_sync::collect_bundle_at;
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings.json");
    let scope = CloudSyncScope::default();
    let collect = || collect_bundle_at(dir.path(), &settings, "a", "test", &scope);
    for (name, value) in [
        ("settings.json", json!({"weixinConnectUnknown":true})),
        ("settings.json", json!({"relayProfiles":[{"id":"one"},{"id":"one"}]})),
        ("gateway.json", json!({"providers":[{"relay":{}}]})),
        ("gateway.json", json!({"providers":[{"relay":{"id":"one"}},{"relay":{"id":"one"}}]})),
        ("relay-proxies.json", json!({"one":123})),
        ("relay-features.json", json!({"one":{"active":"yes"}})),
    ] {
        let path = dir.path().join(name);
        fs::write(&path, value.to_string()).unwrap();
        assert!(collect().is_err(), "{name}");
        fs::remove_file(path).unwrap();
    }
    let lock = settings.with_extension("json.publish.lock");
    fs::write(&lock, b"{}").unwrap();
    fs::hard_link(lock, dir.path().join("relay-proxies.json")).unwrap();
    assert!(collect().unwrap_err().to_string().contains("路径冲突"));
}

#[test]
fn collection_waits_for_failed_setting_publication_to_roll_back() {
    use codex_plus_core::cloud_sync::collect_bundle_at;
    use std::sync::mpsc;
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let store = SettingsStore::new(path.clone());
    store.save(&store.load().unwrap()).unwrap();
    let mut settings = store.load().unwrap();
    let original = settings.codex_goals_enabled;
    settings.codex_goals_enabled = !original;
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        let result = store.save_with_commit(&settings, |_| {
            scope.spawn(|| {
                tx.send(collect_bundle_at(dir.path(), &path, "a", "a", &CloudSyncScope::default())).unwrap();
            });
            assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
            anyhow::bail!("模拟发布失败")
        });
        assert!(result.is_err());
        let snapshot = rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        assert_eq!(snapshot.settings.unwrap()["codexGoalsEnabled"], original);
    });
}

#[tokio::test]
async fn interrupted_snapshot_cannot_replace_previous_and_stale_receipts_cannot_change_target() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let settings = root.join("settings.json");
    fs::write(&settings, br#"{"codexGoalsEnabled":true}"#).unwrap();
    let mut cfg = mock_sync_config(&server, CloudSyncBackendKind::WebDav);
    cfg.ensure_device_identity();
    save_config_at(root, &cfg).unwrap();
    let mut newer = cfg.clone();
    newer.webdav.remote_path = "changed.enc".into();
    newer.scope.include_settings = false;
    let saved = newer.clone();
    let target = root.to_owned();
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(404)).mount(&server).await;
    Mock::given(method("PUT")).respond_with(move |_: &Request| {
        save_config_at(&target, &saved).unwrap();
        ResponseTemplate::new(201)
    }).expect(1).mount(&server).await;
    let before = cfg.clone();
    let error = push_at_with_iterations(root, &settings, &mut cfg, "pass", 100, &[]).await.unwrap_err();
    assert!(format!("{error:#}").contains("配置已更新"));
    assert_eq!(cfg, before);
    assert_eq!(load_config_at(root).unwrap(), newer);
    for value in ["", "   \n", r#"{"sessionSourceRules":[]}"#] {
        fs::write(&settings, value).unwrap();
        assert!(push_at_with_iterations(root, &settings, &mut cfg, "pass", 100, &[]).await.is_err());
    }
    fs::remove_file(&settings).unwrap();
    assert!(push_at_with_iterations(root, &settings, &mut cfg, "pass", 100, &[]).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert_eq!(load_config_at(root).unwrap(), newer);
}

#[cfg(unix)]
#[test]
fn cloud_sidecar_and_its_backup_are_private_even_if_original_was_public() {
    use codex_plus_core::cloud_sync::{apply_bundle_at, collect_bundle_at};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings.json");
    let path = dir.path().join("relay-proxies.json");
    fs::write(&path, "{}").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let scope = CloudSyncScope::default();
    let mut bundle = collect_bundle_at(dir.path(), &settings, "test", "test", &scope).unwrap();
    bundle.relay_proxies = Some(json!({"test":"http://127.0.0.1:8080"}));
    let report = apply_bundle_at(dir.path(), &settings, &bundle, &scope).unwrap();
    for file in [path, Path::new(&report.backup_dir).join("relay-proxies.json")] {
        assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
