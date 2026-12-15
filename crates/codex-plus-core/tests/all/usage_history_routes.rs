use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use codex_plus_core::models::{DeleteResult, ExportResult, SessionRef};
use codex_plus_core::routes::{
    BridgeContext, BridgeDataService, BridgeRuntimeService, BridgeSettingsService,
    handle_bridge_request,
};
use codex_plus_core::settings::{BackendSettings, SettingsStore};
use serde_json::{Value, json};

struct MockSettings(Option<bool>, bool);

#[async_trait]
impl BridgeSettingsService for MockSettings {
    fn extension_route_declared(&self, route: &str) -> bool {
        route == "/usage/execution-detail" && self.1
    }

    async fn get_settings(&self) -> anyhow::Result<BackendSettings> {
        let enabled = self
            .0
            .ok_or_else(|| anyhow::anyhow!("synthetic settings failure"))?;
        Ok(BackendSettings {
            usage_history_enabled: enabled,
            ..BackendSettings::default()
        })
    }
    async fn set_settings(&self, value: Value) -> anyhow::Result<BackendSettings> {
        Ok(BackendSettings {
            usage_history_enabled: value["usageHistoryEnabled"].as_bool().unwrap_or(false),
            ..BackendSettings::default()
        })
    }
}

struct UnusedRuntime;

#[async_trait]
impl BridgeRuntimeService for UnusedRuntime {
    async fn user_script_inventory(&self) -> anyhow::Result<Value> {
        panic!("runtime called")
    }
    async fn set_user_scripts_enabled(&self, _: bool) -> anyhow::Result<Value> {
        panic!("runtime called")
    }
    async fn set_user_script_enabled(&self, _: String, _: bool) -> anyhow::Result<Value> {
        panic!("runtime called")
    }
    async fn delete_user_script(&self, _: String) -> anyhow::Result<Value> {
        panic!("runtime called")
    }
    async fn reload_user_scripts(&self) -> anyhow::Result<Value> {
        panic!("runtime called")
    }
    async fn open_devtools(&self) -> anyhow::Result<Value> {
        panic!("runtime called")
    }
    async fn open_manager(&self, _: Value) -> anyhow::Result<Value> {
        panic!("runtime called")
    }
    async fn backend_status(&self) -> anyhow::Result<Value> {
        panic!("runtime called")
    }
    async fn codex_model_catalog(&self) -> anyhow::Result<Value> {
        panic!("runtime called")
    }
    async fn ads(&self) -> anyhow::Result<Value> {
        panic!("runtime called")
    }
}

#[derive(Default)]
struct MockData {
    queries: Mutex<Vec<Value>>,
    execution_queries: Mutex<Vec<Value>>,
    detail_queries: Mutex<Vec<Value>>,
    archive_queries: Mutex<Vec<Value>>,
    clears: AtomicUsize,
    disables: AtomicUsize,
}

#[async_trait]
impl BridgeDataService for MockData {
    async fn usage_history(&self, payload: Value) -> anyhow::Result<Value> {
        self.queries.lock().unwrap().push(payload.clone());
        Ok(json!({"status":"ok","complete":true,"echo":payload}))
    }
    async fn usage_executions(&self, payload: Value) -> anyhow::Result<Value> {
        self.execution_queries.lock().unwrap().push(payload.clone());
        Ok(json!({"status":"partial","complete":false,"echo":payload}))
    }
    async fn usage_execution_detail(&self, payload: Value) -> anyhow::Result<Value> {
        self.detail_queries.lock().unwrap().push(payload.clone());
        Ok(json!({"status":"ok","echo":payload}))
    }
    async fn usage_archive(&self, payload: Value) -> anyhow::Result<Value> {
        self.archive_queries.lock().unwrap().push(payload.clone());
        Ok(json!({"status":"ok","echo":payload}))
    }
    async fn usage_history_storage_info(&self) -> anyhow::Result<Value> {
        Ok(json!({"status":"ok","directory":"usage-history/example","bytes":50,"indexBytes":20}))
    }
    async fn disable_usage_history(&self) {
        self.disables.fetch_add(1, Ordering::SeqCst);
    }
    async fn clear_usage_history(&self) {
        self.clears.fetch_add(1, Ordering::SeqCst);
    }
    async fn delete(&self, _: SessionRef) -> anyhow::Result<DeleteResult> {
        panic!("unexpected data route")
    }
    async fn undo(&self, _: String) -> anyhow::Result<DeleteResult> {
        panic!("unexpected data route")
    }
    async fn export_markdown(&self, _: SessionRef) -> anyhow::Result<ExportResult> {
        panic!("unexpected data route")
    }
    async fn thread_usage_history(&self, _: SessionRef) -> anyhow::Result<Value> {
        panic!("unexpected data route")
    }
    async fn find_archived_thread_by_title(&self, _: String) -> anyhow::Result<Option<SessionRef>> {
        panic!("unexpected data route")
    }
}

fn context(enabled: Option<bool>) -> (BridgeContext, Arc<MockData>) {
    let data = Arc::new(MockData::default());
    let ctx = BridgeContext::new(
        Arc::new(MockSettings(enabled, false)),
        Arc::new(UnusedRuntime),
        data.clone(),
    );
    (ctx, data)
}

async fn assert_rejected(enabled: Option<bool>) {
    let _state = crate::common::IsolatedTestState::new();
    let (ctx, data) = context(enabled);
    let result = handle_bridge_request(ctx, "/usage/history", json!({"period":"all"})).await;
    assert_eq!(result["status"], "unavailable");
    assert_eq!(result["enabled"], false);
    assert_eq!(result["complete"], false);
    assert_eq!(result["records"], json!([]));
    assert_eq!(data.clears.load(Ordering::SeqCst), 1);
    assert!(data.queries.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn storage_info_can_be_viewed_while_recording_is_off_without_querying_history() {
    let (ctx, data) = context(Some(false));
    let result = handle_bridge_request(ctx, "/settings/usage-history-storage", json!({})).await;
    assert_eq!(
        result,
        json!({"status":"ok","directory":"usage-history/example","bytes":50,"indexBytes":20})
    );
    assert!(data.queries.lock().unwrap().is_empty());
    assert!(data.archive_queries.lock().unwrap().is_empty());
    assert_eq!(data.clears.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn disabled_usage_history_rejects_and_clears_without_querying() {
    assert!(!BackendSettings::default().usage_history_enabled);
    assert_rejected(Some(false)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn settings_failure_rejects_and_clears_without_querying() {
    assert_rejected(None).await;
}

#[tokio::test(flavor = "current_thread")]
async fn enabled_usage_history_forwards_original_payload_without_clearing() {
    let _state = crate::common::IsolatedTestState::new();
    let (ctx, data) = context(Some(true));
    let payload = json!({"period":"all","page":3,"pageSize":7,
    "includeSessionCursors":true,"search":"synthetic","prices":[{
        "model":"synthetic-route-model","currency":"USD",
        "input":0.123,"cachedInput":0.045,"output":0.678
    }]});
    let result = handle_bridge_request(ctx, "/usage/history", payload.clone()).await;
    assert_eq!(
        result,
        json!({"status":"ok","complete":true,"echo":payload})
    );
    assert_eq!(*data.queries.lock().unwrap(), vec![payload]);
    assert_eq!(data.clears.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn execution_metadata_requires_the_history_permission() {
    let _state = crate::common::IsolatedTestState::new();
    let payload = json!({"startAt":0,"endAt":100,"search":"skill","limit":20});
    for enabled in [Some(false), None] {
        let (ctx, data) = context(enabled);
        let result = handle_bridge_request(ctx, "/usage/executions", payload.clone()).await;
        assert_eq!(result["status"], "unavailable");
        assert_eq!(result["enabled"], false);
        assert!(data.execution_queries.lock().unwrap().is_empty());
        assert_eq!(data.clears.load(Ordering::SeqCst), 1);
    }
    let (ctx, data) = context(Some(true));
    let result = handle_bridge_request(ctx, "/usage/executions", payload.clone()).await;
    assert_eq!(
        result,
        json!({"status":"partial","complete":false,"echo":payload})
    );
    assert_eq!(*data.execution_queries.lock().unwrap(), vec![payload]);
    assert!(data.queries.lock().unwrap().is_empty());
    assert_eq!(data.clears.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn execution_content_requires_only_history_and_a_declared_route() {
    let _state = crate::common::IsolatedTestState::new();
    let data = Arc::new(MockData::default());
    let payload = json!({
        "sessionId":"00000000-0000-4000-8000-000000000001",
        "id":"example-tool",
        "revision":123
    });
    for (enabled, declared, permission) in [
        (Some(false), true, "history"),
        (None, true, ""),
        (Some(true), false, ""),
        (Some(true), true, ""),
    ] {
        let ctx = BridgeContext::new(
            Arc::new(MockSettings(enabled, declared)),
            Arc::new(UnusedRuntime),
            data.clone(),
        );
        let result = handle_bridge_request(ctx, "/usage/execution-detail", payload.clone()).await;
        if enabled == Some(true) && declared {
            assert_eq!(result, json!({"status":"ok","echo":payload}));
        } else {
            assert_eq!(result["status"], "unavailable");
            assert!(data.detail_queries.lock().unwrap().is_empty());
            if !permission.is_empty() {
                assert_eq!(result["permission"], permission);
            }
            if !declared {
                assert_eq!(result["reason"], "extension-route-not-declared");
            }
        }
    }
    assert_eq!(*data.detail_queries.lock().unwrap(), vec![payload]);
    assert!(data.execution_queries.lock().unwrap().is_empty());
    assert_eq!(data.clears.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn archive_rejects_disabled_and_failed_settings_without_touching_data() {
    let _state = crate::common::IsolatedTestState::new();
    for enabled in [Some(false), None] {
        for operation in ["list", "read", "put"] {
            let (ctx, data) = context(enabled);
            let result = handle_bridge_request(
                ctx,
                "/usage/archive",
                json!({"operation":operation,"entry":{"detail":"must not be stored"}}),
            )
            .await;
            assert_eq!(result["status"], "unavailable");
            assert_eq!(result["enabled"], false);
            assert!(data.archive_queries.lock().unwrap().is_empty());
            assert!(data.queries.lock().unwrap().is_empty());
            assert_eq!(data.clears.load(Ordering::SeqCst), 0);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn archive_forwards_to_independent_service_only_when_enabled() {
    let _state = crate::common::IsolatedTestState::new();
    for payload in [
        json!({"operation":"list"}),
        json!({"operation":"read","date":"2026-11-03"}),
        json!({"operation":"put","expectedRevision":null,"entry":{"version":1}}),
    ] {
        let (ctx, data) = context(Some(true));
        let result = handle_bridge_request(ctx, "/usage/archive", payload.clone()).await;
        assert_eq!(result, json!({"status":"ok","echo":payload}));
        assert_eq!(*data.archive_queries.lock().unwrap(), vec![payload]);
        assert!(data.queries.lock().unwrap().is_empty());
        assert_eq!(data.clears.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn saving_disabled_setting_clears_without_waiting_for_another_query() {
    let _state = crate::common::IsolatedTestState::new();
    let (ctx, data) = context(Some(true));
    handle_bridge_request(ctx, "/settings/set", json!({"usageHistoryEnabled":false})).await;
    assert_eq!(data.disables.load(Ordering::SeqCst), 1);
    assert!(data.queries.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn unavailable_queries_and_unrelated_saves_do_not_disable_pending_capture() {
    let _state = crate::common::IsolatedTestState::new();
    let (ctx, data) = context(Some(false));
    for route in ["/usage/history", "/usage/executions", "/usage/execution-detail"] {
        let result = handle_bridge_request(ctx.clone(), route, json!({})).await;
        assert_eq!(result["status"], "unavailable");
    }
    handle_bridge_request(ctx, "/settings/set", json!({"codexAppUsageStatusLine":true})).await;
    assert_eq!(data.clears.load(Ordering::SeqCst), 4);
    assert_eq!(data.disables.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn saving_enabled_setting_does_not_create_or_clear_an_index() {
    let _state = crate::common::IsolatedTestState::new();
    let (ctx, data) = context(Some(true));
    handle_bridge_request(ctx, "/settings/set", json!({"usageHistoryEnabled":true})).await;
    assert_eq!(data.clears.load(Ordering::SeqCst), 0);
    assert!(data.queries.lock().unwrap().is_empty());
}

#[test]
fn usage_history_and_proxy_status_settings_are_independent() {
    let settings: BackendSettings = serde_json::from_value(json!({
        "enhancementsEnabled": true,
    }))
    .unwrap();
    assert!(!settings.usage_history_enabled);
    assert!(settings.codex_app_proxy_request_status);

    let directory = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(directory.path().join("settings.json"));
    store.save(&settings).unwrap();
    let updated = store
        .update(json!({
            "usageHistoryEnabled": true,
            "codexAppProxyRequestStatus": false,
        }))
        .unwrap();
    assert!(updated.usage_history_enabled);
    assert!(!updated.codex_app_proxy_request_status);

    let updated = store
        .update(json!({ "usageHistoryEnabled": false }))
        .unwrap();
    assert!(!updated.usage_history_enabled);
    assert!(!updated.codex_app_proxy_request_status);

    let updated = store
        .update(json!({ "codexAppProxyRequestStatus": true }))
        .unwrap();
    assert!(!updated.usage_history_enabled);
    assert!(updated.codex_app_proxy_request_status);
    let persisted = store.load().unwrap();
    assert!(!persisted.usage_history_enabled);
    assert!(persisted.codex_app_proxy_request_status);
}
