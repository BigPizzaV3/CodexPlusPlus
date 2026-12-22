//! 额度恢复后自动继续：后端设置、纯额度可用性判定、网关预览不推进轮换与 `/quota/availability` 路由测试。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use codex_plus_core::gateway::apply::CODEX_GATEWAY_RELAY_ID;
use codex_plus_core::gateway::key_pool::{self, FailureClass, KeyRef, RequestPurpose};
use codex_plus_core::gateway::quota::{
    self, CredentialQuotaSignal, ProviderQuota, QuotaAvailabilitySource, QuotaAvailabilityState,
    QuotaWindow, evaluate_credential_signals, evaluate_gateway_availability_at,
    evaluate_relay_availability_at,
};
use codex_plus_core::gateway::route;
use codex_plus_core::gateway::store::{
    AgentBinding, GatewayGroup, GatewayProvider, GatewaySettings, GatewayStore, GroupMember,
    GroupMode, GroupSticky,
};
use codex_plus_core::models::{DeleteResult, DeleteStatus, ExportResult, ExportStatus, SessionRef};
use codex_plus_core::routes::{
    BridgeContext, BridgeDataService, BridgeSettingsService, CoreRuntimeService,
    handle_bridge_request,
};
use codex_plus_core::settings::{BackendSettings, RelayMode, RelayProfile, SettingsStore};
use codex_plus_core::status::StatusStore;
use codex_plus_core::tools::ToolId;
use serde_json::{Value, json};

fn subscription_relay(id: &str, subject: &str, model: &str) -> RelayProfile {
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({
            "iss": "https://auth.openai.com",
            "sub": subject,
        }))
        .unwrap(),
    );
    RelayProfile {
        id: id.to_string(),
        name: format!("SECRET_ACCOUNT_{id}"),
        relay_mode: RelayMode::Official,
        base_url: String::new(),
        upstream_base_url: String::new(),
        api_key: String::new(),
        model: model.to_string(),
        auth_contents: json!({
            "tokens": {
                "access_token": format!("SECRET_ACCESS_{subject}"),
                "refresh_token": format!("SECRET_REFRESH_{subject}"),
                "id_token": format!("hdr.{claims}.sig"),
                "account_id": format!("acct-{subject}"),
            }
        })
        .to_string(),
        ..RelayProfile::default()
    }
}

fn gateway_with_relays(relays: Vec<RelayProfile>, mode: GroupMode) -> GatewaySettings {
    let mut gateway = GatewaySettings::default();
    let members = relays
        .iter()
        .map(|relay| GroupMember {
            model: format!("{}/gpt-5.4", relay.id),
            weight: 1,
        })
        .collect::<Vec<_>>();
    for relay in relays {
        let mut provider = GatewayProvider::new(relay, "test");
        provider.enabled = true;
        gateway.providers.push(provider);
    }
    gateway.groups.push(GatewayGroup {
        id: "pool".to_string(),
        name: "Pool".to_string(),
        mode,
        sticky: GroupSticky::Off,
        members,
        ..GatewayGroup::default()
    });
    gateway.bindings.insert(
        ToolId::Codex.as_str().to_string(),
        AgentBinding {
            enabled: true,
            model: "group/pool".to_string(),
            ..AgentBinding::default()
        },
    );
    gateway
}

fn fresh_available_quota(observed_at_ms: u64, reset_at_ms: u64) -> ProviderQuota {
    ProviderQuota {
        plan_type: Some("plus".to_string()),
        windows: vec![QuotaWindow {
            window_minutes: Some(300),
            used_percent: 35.0,
            resets_at_ms: Some(reset_at_ms),
            observed_at_ms: Some(observed_at_ms),
        }],
        updated_at_ms: observed_at_ms,
        windows_complete: true,
        official_allowed: Some(true),
        official_limit_reached: Some(false),
        official_limit_resets_at_ms: None,
        credits_available: None,
    }
}

fn exhausted_quota(observed_at_ms: u64, reset_at_ms: u64) -> ProviderQuota {
    ProviderQuota {
        plan_type: Some("plus".to_string()),
        windows: vec![QuotaWindow {
            window_minutes: Some(300),
            used_percent: 100.0,
            resets_at_ms: Some(reset_at_ms),
            observed_at_ms: Some(observed_at_ms),
        }],
        updated_at_ms: observed_at_ms,
        windows_complete: true,
        official_allowed: Some(false),
        official_limit_reached: Some(true),
        official_limit_resets_at_ms: Some(reset_at_ms),
        credits_available: None,
    }
}

struct FakeSettings {
    settings: Mutex<BackendSettings>,
    home: tempfile::TempDir,
    compat_active: Mutex<bool>,
}

impl FakeSettings {
    fn new(settings: BackendSettings) -> Self {
        Self {
            settings: Mutex::new(settings),
            home: tempfile::tempdir().unwrap(),
            compat_active: Mutex::new(false),
        }
    }
}

#[async_trait]
impl BridgeSettingsService for FakeSettings {
    async fn get_settings(&self) -> anyhow::Result<BackendSettings> {
        Ok(self.settings.lock().unwrap().clone())
    }

    async fn set_settings(&self, _payload: Value) -> anyhow::Result<BackendSettings> {
        Ok(self.settings.lock().unwrap().clone())
    }

    fn codex_home_dir(&self) -> PathBuf {
        self.home.path().to_path_buf()
    }

    fn gateway_store(&self) -> GatewayStore {
        GatewayStore::at(self.home.path().join("gateway.json"))
    }

    fn chatgpt_compat_active(&self) -> bool {
        *self.compat_active.lock().unwrap()
    }
}

struct FakeData;

#[async_trait]
impl BridgeDataService for FakeData {
    async fn delete(&self, session: SessionRef) -> anyhow::Result<DeleteResult> {
        Ok(DeleteResult {
            status: DeleteStatus::LocalDeleted,
            session_id: session.session_id,
            message: String::new(),
            undo_token: None,
            backup_path: None,
        })
    }
    async fn undo(&self, _undo_token: String) -> anyhow::Result<DeleteResult> {
        Ok(DeleteResult {
            status: DeleteStatus::Undone,
            session_id: String::new(),
            message: String::new(),
            undo_token: None,
            backup_path: None,
        })
    }
    async fn export_markdown(&self, session: SessionRef) -> anyhow::Result<ExportResult> {
        Ok(ExportResult {
            status: ExportStatus::Exported,
            session_id: session.session_id,
            message: String::new(),
            filename: None,
            markdown: None,
        })
    }
    async fn thread_usage_history(&self, _session: SessionRef) -> anyhow::Result<Value> {
        Ok(json!({}))
    }
    async fn find_archived_thread_by_title(
        &self,
        _title: String,
    ) -> anyhow::Result<Option<SessionRef>> {
        Ok(None)
    }
}

#[test]
fn quota_auto_continue_defaults_to_off_and_round_trips_update() {
    let defaults = BackendSettings::default();
    assert!(!defaults.codex_app_quota_auto_continue);
    assert_eq!(
        serde_json::to_value(defaults).unwrap()["codexAppQuotaAutoContinue"],
        json!(false)
    );

    let old: BackendSettings = serde_json::from_value(json!({
        "enhancementsEnabled": true,
        "codexAppCapacityAutoRetry": true,
    }))
    .unwrap();
    assert!(!old.codex_app_quota_auto_continue);
    assert!(old.codex_app_capacity_auto_retry);

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let store = SettingsStore::new(path.clone());

    let updated = store
        .update(json!({ "codexAppQuotaAutoContinue": true }))
        .unwrap();
    assert!(updated.codex_app_quota_auto_continue);
    assert!(store.load().unwrap().codex_app_quota_auto_continue);

    let updated = store
        .update(json!({ "codexAppQuotaAutoContinue": false }))
        .unwrap();
    assert!(!updated.codex_app_quota_auto_continue);
    assert!(!store.load().unwrap().codex_app_quota_auto_continue);

    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["codexAppQuotaAutoContinue"], json!(false));
    assert!(raw["codexAppThreadScrollRestore"].as_bool().unwrap());
}

#[test]
fn pure_signal_evaluation_handles_any_available_all_limited_cooldown_and_unknown() {
    // 多候选任一可用：返回 available 且 observedAtMs 取可用读数时间。
    let any_avail = evaluate_credential_signals(
        QuotaAvailabilitySource::Gateway,
        &[
            CredentialQuotaSignal {
                confirmed_available: false,
                confirmed_exhausted: true,
                available_observed_at_ms: None,
                exhausted_reset_at_ms: Some(2_000_000),
                active_cooldown_reset_at_ms: None,
            },
            CredentialQuotaSignal {
                confirmed_available: true,
                confirmed_exhausted: false,
                available_observed_at_ms: Some(1_000_500),
                exhausted_reset_at_ms: None,
                active_cooldown_reset_at_ms: None,
            },
        ],
    );
    assert_eq!(any_avail.state, QuotaAvailabilityState::Available);
    assert_eq!(any_avail.observed_at_ms, Some(1_000_500));
    assert_eq!(any_avail.reset_at_ms, None);

    // 全部耗尽：返回 limited 且 resetAtMs 取最早重置时间。
    let all_limited = evaluate_credential_signals(
        QuotaAvailabilitySource::Gateway,
        &[
            CredentialQuotaSignal {
                confirmed_available: false,
                confirmed_exhausted: true,
                available_observed_at_ms: None,
                exhausted_reset_at_ms: Some(3_000_000),
                active_cooldown_reset_at_ms: None,
            },
            CredentialQuotaSignal {
                confirmed_available: false,
                confirmed_exhausted: true,
                available_observed_at_ms: None,
                exhausted_reset_at_ms: Some(2_100_000),
                active_cooldown_reset_at_ms: None,
            },
        ],
    );
    assert_eq!(all_limited.state, QuotaAvailabilityState::Limited);
    assert_eq!(all_limited.reset_at_ms, Some(2_100_000));

    // 读数显示可用但额度冷却中：不能算 available，应算 limited。
    let cooling = evaluate_credential_signals(
        QuotaAvailabilitySource::Gateway,
        &[CredentialQuotaSignal {
            confirmed_available: true,
            confirmed_exhausted: false,
            available_observed_at_ms: Some(1_000_500),
            exhausted_reset_at_ms: None,
            active_cooldown_reset_at_ms: Some(1_900_000),
        }],
    );
    assert_eq!(cooling.state, QuotaAvailabilityState::Limited);
    assert_eq!(cooling.reset_at_ms, Some(1_900_000));

    // 一个耗尽、一个未知/过期：返回 unknown。
    let mixed_unknown = evaluate_credential_signals(
        QuotaAvailabilitySource::Gateway,
        &[
            CredentialQuotaSignal {
                confirmed_available: false,
                confirmed_exhausted: true,
                available_observed_at_ms: None,
                exhausted_reset_at_ms: Some(2_500_000),
                active_cooldown_reset_at_ms: None,
            },
            CredentialQuotaSignal {
                confirmed_available: false,
                confirmed_exhausted: false,
                available_observed_at_ms: None,
                exhausted_reset_at_ms: None,
                active_cooldown_reset_at_ms: None,
            },
        ],
    );
    assert_eq!(mixed_unknown.state, QuotaAvailabilityState::Unknown);
}

#[test]
fn gateway_availability_checks_candidates_cooldown_expiry_and_preserves_rotation() {
    let now_ms = 1_750_000_000_000_u64;
    let now_instant = Instant::now();
    let r1 = subscription_relay("qac-gw-1", "qac-sub-1", "gpt-5.4");
    let r2 = subscription_relay("qac-gw-2", "qac-sub-2", "gpt-5.4");
    let gateway = gateway_with_relays(vec![r1.clone(), r2.clone()], GroupMode::Rotate);

    // 两个候选都耗尽：取最早重置时间。
    quota::record_for_relay(&r1, exhausted_quota(now_ms - 5_000, now_ms + 3_600_000));
    quota::record_for_relay(&r2, exhausted_quota(now_ms - 4_000, now_ms + 1_200_000));
    let limited = evaluate_gateway_availability_at(&gateway, "group/pool", now_ms, now_instant);
    assert_eq!(limited.source, QuotaAvailabilitySource::Gateway);
    assert_eq!(limited.state, QuotaAvailabilityState::Limited);
    assert_eq!(limited.reset_at_ms, Some(now_ms + 1_200_000));

    // 任一候选恢复可用：返回 available 且 observedAtMs 为该候选观测时间。
    quota::record_for_relay(&r2, fresh_available_quota(now_ms - 1_000, now_ms + 18_000_000));
    let avail = evaluate_gateway_availability_at(&gateway, "group/pool", now_ms, now_instant);
    assert_eq!(avail.state, QuotaAvailabilityState::Available);
    assert_eq!(avail.observed_at_ms, Some(now_ms - 1_000));

    // 给 r2 加额度冷却：两个都不再可用，变成 limited。
    let r2_key = KeyRef {
        relay_id: r2.id.clone(),
        key_id: key_pool::OFFICIAL_KEY_ID.to_string(),
        fingerprint: 0,
        purpose: RequestPurpose::General,
    };
    key_pool::record_failure(
        &r2_key,
        "gpt-5.4",
        &FailureClass::QuotaExhausted {
            reset_after: Some(Duration::from_secs(900)),
        },
        Instant::now(),
    );
    let cooled = evaluate_gateway_availability_at(&gateway, "group/pool", now_ms, Instant::now());
    assert_eq!(cooled.state, QuotaAvailabilityState::Limited);
    assert!(cooled.reset_at_ms.is_some());
    key_pool::reset(&r2.id);

    // 读数过期（超过默认 600 秒）应返回 unknown，而不是 available。
    let expired_at = now_ms + 700_000;
    let expired = evaluate_gateway_availability_at(&gateway, "group/pool", expired_at, Instant::now());
    assert_eq!(expired.state, QuotaAvailabilityState::Unknown);

    // 验证评估不会推进轮换进度：评估前后的 preview_plan 首候选一致。
    let before = route::preview_plan(&gateway, &ToolId::Codex, "group/pool", None)
        .unwrap()
        .candidates
        .first()
        .map(|c| c.relay.id.clone());
    for _ in 0..5 {
        let _ = evaluate_gateway_availability_at(&gateway, "group/pool", now_ms, Instant::now());
    }
    let after = route::preview_plan(&gateway, &ToolId::Codex, "group/pool", None)
        .unwrap()
        .candidates
        .first()
        .map(|c| c.relay.id.clone());
    assert_eq!(before, after, "额度预览不能推进网关轮换进度");
}

#[test]
fn single_relay_availability_evaluates_fresh_exhausted_and_expired_readings() {
    let now_ms = 1_750_001_000_000_u64;
    let relay = subscription_relay("qac-single-1", "qac-single-sub-1", "gpt-5.4");
    quota::record_for_relay(&relay, fresh_available_quota(now_ms - 2_000, now_ms + 600_000));
    let ok = evaluate_relay_availability_at(&relay, "gpt-5.4", now_ms, Instant::now());
    assert_eq!(ok.source, QuotaAvailabilitySource::Relay);
    assert_eq!(ok.state, QuotaAvailabilityState::Available);
    assert_eq!(ok.observed_at_ms, Some(now_ms - 2_000));

    let expired = evaluate_relay_availability_at(&relay, "gpt-5.4", now_ms + 700_000, Instant::now());
    assert_eq!(expired.state, QuotaAvailabilityState::Unknown);
}

#[tokio::test]
async fn bridge_route_quota_availability_handles_gateway_relay_codex_and_privacy() {
    // 1. 直接官方登录（未启用 Codex++ 供应商、未启用虚拟账号）→ source: "codex", state: "unknown"
    let mut settings = BackendSettings::default();
    settings.relay_profiles_enabled = false;
    settings.chatgpt_compat_enabled = false;
    let service = Arc::new(FakeSettings::new(settings));
    let runtime = Arc::new(CoreRuntimeService::new(
        0,
        StatusStore::new(service.codex_home_dir().join("status.json")),
    ));
    let ctx = BridgeContext::new(service.clone(), runtime, Arc::new(FakeData));

    let official = handle_bridge_request(ctx.clone(), "/quota/availability", json!({ "model": "gpt-5.4" })).await;
    assert_eq!(
        official,
        json!({
            "status": "ok",
            "source": "codex",
            "state": "unknown",
            "observedAtMs": null,
            "resetAtMs": null,
        })
    );

    // 2. 启用虚拟账号时不能返回 source: "codex"
    service.settings.lock().unwrap().chatgpt_compat_enabled = true;
    *service.compat_active.lock().unwrap() = true;
    let compat = handle_bridge_request(ctx.clone(), "/quota/availability", json!({ "model": "gpt-5.4" })).await;
    assert_eq!(compat["status"], "ok");
    assert_ne!(compat["source"], "codex");
    assert_eq!(compat["state"], "unknown");
    service.settings.lock().unwrap().chatgpt_compat_enabled = false;
    *service.compat_active.lock().unwrap() = false;

    // 3. 启用单个纯 API 供应商（不可查额度）→ source: "relay", state: "unknown"，且不泄露凭据或内网地址
    let api_relay = RelayProfile {
        id: "private-relay".to_string(),
        name: "SECRET_RELAY_NAME".to_string(),
        relay_mode: RelayMode::PureApi,
        base_url: "http://192.168.1.99:8080/v1".to_string(),
        upstream_base_url: "http://192.168.1.99:8080/v1".to_string(),
        api_key: "sk-SECRET_API_KEY_VALUE".to_string(),
        ..RelayProfile::default()
    };
    {
        let mut s = service.settings.lock().unwrap();
        s.relay_profiles_enabled = true;
        s.active_relay_id = api_relay.id.clone();
        s.relay_profiles = vec![api_relay];
    }
    let single = handle_bridge_request(ctx.clone(), "/quota/availability", json!({ "model": "gpt-5.4" })).await;
    assert_eq!(single["status"], "ok");
    assert_eq!(single["source"], "relay");
    assert_eq!(single["state"], "unknown");
    let raw_single = single.to_string();
    assert!(!raw_single.contains("SECRET"));
    assert!(!raw_single.contains("192.168.1.99"));

    // 4. 启用网关：读取候选额度且不泄露账号名/凭据/地址
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let gw_relay = subscription_relay("qac-route-gw", "qac-route-sub", "gpt-5.4");
    quota::record_for_relay(&gw_relay, fresh_available_quota(now_ms - 1_500, now_ms + 3_600_000));
    let gateway = gateway_with_relays(vec![gw_relay], GroupMode::InOrder);
    service.gateway_store().save(&gateway).unwrap();
    {
        let mut s = service.settings.lock().unwrap();
        s.relay_profiles_enabled = true;
        s.active_relay_id = CODEX_GATEWAY_RELAY_ID.to_string();
    }
    let gw_resp = handle_bridge_request(ctx, "/quota/availability", json!({ "model": "group/pool" })).await;
    assert_eq!(gw_resp["status"], "ok");
    assert_eq!(gw_resp["source"], "gateway");
    assert_eq!(gw_resp["state"], "available");
    assert_eq!(gw_resp["observedAtMs"], json!(now_ms - 1_500));
    assert_eq!(gw_resp["resetAtMs"], Value::Null);
    let raw_gw = gw_resp.to_string();
    assert!(!raw_gw.contains("SECRET"));
    assert!(!raw_gw.contains("acct-"));
    assert!(!raw_gw.contains("qac-route"));
}

#[test]
fn quota_availability_route_is_not_in_extension_route_whitelist() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let api = std::fs::read_to_string(
        root.join("assets/inject/renderer-inject/91-extension-api.js"),
    )
    .unwrap();
    let start = api
        .find("const codexPlusExtensionRoutes = new Set([")
        .expect("找不到 codexPlusExtensionRoutes");
    let end = api[start..].find("]);").expect("找不到白名单结尾") + start;
    let whitelist = &api[start..end];
    assert!(
        !whitelist.contains("/quota/availability"),
        "/quota/availability 属于内部只读桥接路由，不能开放给第三方拓展白名单"
    );
}
