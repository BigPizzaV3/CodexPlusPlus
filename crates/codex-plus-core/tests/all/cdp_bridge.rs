use base64::Engine;
use codex_plus_core::assets;
use codex_plus_core::bridge::{self, BRIDGE_BINDING_NAME, BRIDGE_CAPABILITY_FIELD};
use codex_plus_core::cdp::{
    CdpTarget, is_avatar_overlay_page_target, is_primary_codex_page_target,
    is_quick_chat_page_target, list_targets, pick_injectable_codex_page_target, pick_page_target,
    validate_cdp_websocket_url,
};
use codex_plus_core::settings::BackendSettings;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::future::Future;
use std::io::Write;
use std::net::SocketAddr;
use std::pin::Pin;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

fn target(id: &str, kind: &str, title: &str, url: &str, websocket_url: Option<&str>) -> CdpTarget {
    CdpTarget {
        id: id.to_string(),
        target_type: kind.to_string(),
        title: title.to_string(),
        url: url.to_string(),
        web_socket_debugger_url: websocket_url.map(str::to_string),
    }
}

#[test]
fn bridge_script_defines_expected_globals_and_binding() {
    let script = bridge::build_bridge_script(BRIDGE_BINDING_NAME, "test-capability");

    assert!(script.contains("window.__codexSessionDeleteBridge"));
    assert!(script.contains("window.__codexSessionDeleteResolve"));
    assert!(script.contains("window.__codexSessionDeleteReject"));
    assert!(script.contains("codexSessionDeleteV2"));
    assert!(script.contains("previousCallbacks"));
    assert!(script.contains("桥接已重新连接"));
    assert!(script.contains("Number.isFinite(window.__codexSessionDeleteSeq)"));
    assert!(script.contains("__codexPlusRegisterHostToken"));
    assert!(script.contains("桥接请求未通过宿主授权"));
    assert!(script.contains("authorization !== hostToken"));
}

/// Codex++ 设置页的分组导航（40-backend-settings.js）：左栏列哪些分组、切换与记住选择。
#[test]
fn settings_groups_renderer_harness() {
    super::ui_issue_regressions::run_inject_tests(&["settings-groups.test.cjs"]);
}

/// Codex++ 设置页里的语音输入 / 下一步建议服务配置与原生浏览器状态（46-service-settings.js）。
#[test]
fn service_settings_renderer_harness() {
    super::ui_issue_regressions::run_inject_tests(&["service-settings.test.cjs"]);
}

#[test]
fn screenshot_command_uses_png_from_surface() {
    assert_eq!(
        bridge::capture_screenshot_params(),
        json!({
            "format": "png",
            "fromSurface": true,
            "captureBeyondViewport": false
        })
    );
}

#[test]
fn injection_script_prefixes_helper_url_and_metadata() {
    let script = assets::injection_script(57321);

    assert!(script.contains("!window.electronBridge"));
    assert!(script.contains(r#"!/^app:\/\/\-\//i.test(window.location.href)"#));
    assert!(script.contains("window.__CODEX_SESSION_DELETE_HELPER__"));
    assert!(script.contains("http://127.0.0.1:57321"));
    assert!(!script.contains("window.__CODEX_PLUS_SPONSOR_IMAGES__"));
    assert!(script.contains("window.__CODEX_PLUS_VERSION__"));
    assert!(script.contains(codex_plus_core::version::VERSION));
    assert!(script.contains("https://discord.gg/y96kX7A76v"));
    assert!(script.contains("data-codex-plus-discord"));
}

/// 注入永远早于 Codex 渲染左侧面板：注入时 readyState 已是 complete，但
/// aside.app-shell-left-panel 还不存在，所以首次 scan 装不上侧边栏入口，
/// 之后要等 MutationObserver 观察到侧边栏挂载（实测 2.6~3.1 秒）。
///
/// 那条路径把入口的出现押在单次 DOM 变更上，变更被过滤掉就再无触发。
/// 这里钉住不依赖 DOM 事件的有界重试兜底。
#[test]
fn injection_script_retries_sidebar_nav_after_startup() {
    let script = assets::injection_script(57321);

    assert!(script.contains("scheduleSidebarNavStartupRetry"));
    // 必须在首次 scan 之后调用，否则等于重复第一次必然失败的尝试
    let scan_at = script.find("\n  scan();").expect("startup scan call");
    let retry_at = script
        .find("\n  scheduleSidebarNavStartupRetry();")
        .expect("startup retry call");
    assert!(retry_at > scan_at);
    // 有界：插上就停、超时就放弃，不留常驻定时器
    assert!(script.contains("clearInterval(window.__codexPlusSidebarNavRetryTimer)"));
    assert!(script.contains("attempts > 20"));
}

/// 原生返回的既有旧配置继续使用友好显示名，不重新注入或注册插件市场。
#[test]
fn injection_script_preserves_legacy_native_marketplace_display_names() {
    let script = assets::injection_script(57321);

    assert!(
        script.contains(r#"name === "codex-plus-curated" || name === "openai-curated-remote""#)
    );
    assert!(script.contains("OpenAI插件5(Codex++)"));
}

#[test]
fn injection_script_omits_stepwise_runtime_when_disabled() {
    let settings = BackendSettings {
        codex_app_stepwise_enabled: false,
        codex_app_answer_outline_enabled: false,
        ..BackendSettings::default()
    };
    let script = assets::injection_script_with_settings(57321, &settings);

    assert!(!script.contains("const API_KEY = \"__codexStepwisePanel\";"));
    assert_codex_setting_row(&script, "codexAppStepwiseEnabled", "stepwise");
}

/// Codex 设置页的设置行按 /settings/catalog 清单生成：断言清单让该项在 Codex 显示，
/// 并且注入脚本能把清单 key 映射回本页的设置 key（生成 data-codex-plus-setting）。
fn assert_codex_setting_row(script: &str, backend_key: &str, local_key: &str) -> serde_json::Value {
    let catalog = codex_plus_core::settings_catalog::enhancement_settings_catalog().unwrap();
    let item = catalog["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["key"] == backend_key)
        .cloned()
        .unwrap_or_else(|| panic!("{backend_key} 不在设置项清单里"));
    assert!(
        item["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|surface| surface == "codex"),
        "{backend_key} 应在 Codex 设置页显示"
    );
    assert!(script.contains(&format!("{local_key}: \"{backend_key}\"")));
    assert!(script.contains(r#"data-codex-plus-setting="${escapeHtml(localKey)}""#));
    assert!(script.contains(r#"postJson("/settings/catalog", {})"#));
    item
}

#[test]
fn injection_script_includes_stepwise_runtime_for_outline_only() {
    let settings = BackendSettings {
        codex_app_stepwise_enabled: false,
        codex_app_answer_outline_enabled: true,
        ..BackendSettings::default()
    };
    let script = assets::injection_script_with_settings(57321, &settings);

    assert!(script.contains("const API_KEY = \"__codexStepwisePanel\";"));
}

#[test]
fn injection_script_includes_stepwise_runtime_when_enabled() {
    let settings = BackendSettings {
        codex_app_stepwise_enabled: true,
        ..Default::default()
    };
    let script = assets::injection_script_with_settings(57321, &settings);

    assert!(script.contains("const API_KEY = \"__codexStepwisePanel\";"));
}

#[test]
fn stepwise_script_uses_the_floating_panel_entrypoint() {
    let script = assets::stepwise_script();

    assert!(script.starts_with("(() => {\n"));
    assert!(script.ends_with("\n})();\n"));
    assert!(script.contains("Public floating-panel injection entry"));
    assert_eq!(script.matches("window[API_KEY] = {").count(), 1);
}

#[test]
fn stepwise_runtime_bumps_version_when_reinjection_contract_changes() {
    let script = assets::stepwise_script();

    assert!(script.contains("const SCRIPT_VERSION = \"2.0.9\";"));
}

#[test]
fn injection_script_includes_one_runtime_when_both_features_are_enabled() {
    let settings = BackendSettings {
        codex_app_stepwise_enabled: true,
        codex_app_answer_outline_enabled: true,
        ..Default::default()
    };
    let script = assets::injection_script_with_settings(57321, &settings);

    assert!(script.contains("const API_KEY = \"__codexStepwisePanel\";"));
    assert!(script.contains("Answer Outline parser:"));
    assert_eq!(script.matches("window[API_KEY] = {").count(), 1);
}

#[test]
fn stepwise_script_composes_one_runtime_from_separate_fragments() {
    let script = assets::stepwise_script();

    assert!(script.starts_with("(() => {\n"));
    assert!(script.ends_with("\n})();\n"));
    assert!(script.contains("Floating-panel runtime state."));
    assert!(script.contains("Floating-panel appearance:"));
    assert!(script.contains("Floating-panel host:"));
    assert!(script.contains("Stepwise suggestions:"));
    assert!(script.contains("Stepwise generation:"));
    assert!(script.contains("Answer Outline parser:"));
    assert!(script.contains("Answer Outline navigation:"));
    assert!(script.contains("Answer Outline lifecycle:"));
    assert!(script.contains("Answer Outline view:"));
    assert!(script.contains("Public floating-panel injection entry:"));
    assert!(script.contains("one DOM-based parser") || script.contains("heading candidates"));
}

#[test]
fn pet_real_mouse_settings_are_shown_on_windows_and_mac_in_injected_ui() {
    let script = assets::injection_script(57321);

    assert!(script.contains("codexPlusIsWindowsPlatform"));
    assert!(script.contains("codexPlusIsMacPlatform"));
    assert!(script.contains(r#"/\bWindows\b/i.test(navigator.userAgent || "")"#));
    assert!(script.contains(r#"/\bMacintosh\b/i.test(navigator.userAgent || "")"#));
    // 平台限制写在设置项清单里，注入页按当前平台过滤。
    let item = assert_codex_setting_row(&script, "codexAppPetRealMouseLook", "petRealMouseLook");
    assert_eq!(item["platforms"], json!(["windows", "macos"]));
    assert!(script.contains(
        r#"codexPlusIsWindowsPlatform ? "windows" : codexPlusIsMacPlatform ? "macos" : "linux""#
    ));
    assert!(!script.contains("codexPlusIsWindowsPlatform ? `<div"));
}

#[test]
fn pet_real_mouse_script_uses_cdp_push_and_native_avatar_event() {
    let script = assets::pet_real_mouse_script();

    assert!(script.contains("avatar-overlay-computer-use-cursor-changed"));
    assert!(script.contains("data-avatar-mascot"));
    assert!(script.contains("nativeCursorActive"));
    assert!(script.contains("transport: \"cdp-push\""));
    assert!(script.contains("updateScreenPoint(point)"));
    assert!(script.contains("localPoint.x >= bounds.left"));
    assert!(script.contains("localPoint.y <= bounds.bottom"));
    assert!(!script.contains("document.elementFromPoint"));
    assert!(script.contains("if (mascotHovered)"));
    assert!(script.contains(
        "document.visibilityState !== \"visible\" || interaction.active() || nativeCursorActive"
    ));
    assert!(script.contains("sendPoint(null).catch(disableUpdates)"));
    assert!(script.contains("void cleared.catch(disableUpdates)"));
    assert!(script.contains("dispatcher.dispatchHostMessage({ type: eventType, point: null })"));
    assert!(script.contains("__codexPlusPetInteraction"));
    assert!(script.contains("setPointerCapture"));
    assert!(script.contains("releasePointerCapture"));
    assert!(script.contains("mascotAtPoint"));
    assert!(script.contains("if (!ownsPointer) return"));
    assert!(script.contains("document.addEventListener(\"pointermove\", onPointerMove, true)"));
    assert!(script.contains("movementHoldMs = 1400"));
    assert!(script.contains("activationRadius = 480"));
    assert!(!script.contains("/pet/cursor-position"));
    assert!(!script.contains("X-Codex-Plus-Pet-Token"));
    assert!(script.contains("delete window.__codexPlusPetRealMouseLook"));
    assert!(script.contains("retired during dispatcher setup"));
    assert!(script.contains("nextUnsubscribe?.()"));
    assert!(script.contains("const runtimeVersion = \"7\""));
}

#[test]
fn pet_real_mouse_cancel_releases_pointer_capture_on_blur_and_stop() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let script_path = temp.path().join("pet-real-mouse.js");
    let harness_path = temp.path().join("pet-real-mouse-cancel-harness.cjs");
    std::fs::write(&script_path, assets::pet_real_mouse_script())
        .expect("pet real-mouse script should be written");
    let mut harness = std::fs::File::create(&harness_path).expect("harness should be created");
    write!(
        harness,
        r#"
const scriptPath = {script_path};
const documentListeners = new Map();
const windowListeners = new Map();
const setCalls = [];
const releaseCalls = [];

class MockElement {{
  closest(selector) {{ return selector === '[data-avatar-mascot="true"]' ? this : null; }}
  getBoundingClientRect() {{ return {{ left: 0, top: 0, right: 100, bottom: 100, width: 100, height: 100 }}; }}
  setPointerCapture(pointerId) {{ setCalls.push(pointerId); }}
  releasePointerCapture(pointerId) {{ releaseCalls.push(pointerId); }}
}}

const mascot = new MockElement();
globalThis.Element = MockElement;
globalThis.window = globalThis;
window.screenX = 0;
window.screenY = 0;
window.addEventListener = (type, listener) => windowListeners.set(type, listener);
window.removeEventListener = (type, listener) => {{
  if (windowListeners.get(type) === listener) windowListeners.delete(type);
}};
globalThis.document = {{
  scripts: [],
  visibilityState: "visible",
  querySelector: (selector) => selector === '[data-avatar-mascot="true"]' ? mascot : null,
  querySelectorAll: () => [],
  addEventListener: (type, listener) => documentListeners.set(type, listener),
  removeEventListener: (type, listener) => {{
    if (documentListeners.get(type) === listener) documentListeners.delete(type);
  }},
}};
globalThis.performance = {{ getEntriesByType: () => [] }};

require(scriptPath);
const runtime = window.__codexPlusPetRealMouseLook;
const pointerEvent = (pointerId) => ({{
  pointerId,
  target: mascot,
  clientX: 50,
  clientY: 50,
  preventDefault() {{}},
}});

documentListeners.get("pointerdown")(pointerEvent(7));
windowListeners.get("blur")();
const activeAfterBlur = runtime.isVisualOverrideActive();

documentListeners.get("pointerdown")(pointerEvent(8));
documentListeners.get("pointerup")(pointerEvent(9));
const activeAfterForeignPointer = runtime.isVisualOverrideActive();
runtime.stop();

process.stdout.write(JSON.stringify({{
  setCalls,
  releaseCalls,
  activeAfterBlur,
  activeAfterForeignPointer,
  runtimeRemoved: window.__codexPlusPetRealMouseLook == null,
}}));
"#,
        script_path = serde_json::to_string(&script_path.to_string_lossy().to_string())
            .expect("script path should serialize")
    )
    .expect("harness should be written");
    drop(harness);

    let output = Command::new("node")
        .arg(&harness_path)
        .output()
        .expect("node should run pet pointer-cancel harness");
    assert!(
        output.status.success(),
        "node harness failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("harness stdout should be JSON");
    assert_eq!(result["setCalls"], json!([7, 8]));
    assert_eq!(result["releaseCalls"], json!([7, 8]));
    assert_eq!(result["activeAfterBlur"], false);
    assert_eq!(result["activeAfterForeignPointer"], true);
    assert_eq!(result["runtimeRemoved"], true);
}

#[test]
fn pet_real_mouse_capability_probe_rejects_v1_without_explicit_v2_evidence() {
    let probe = assets::pet_real_mouse_capability_probe_script();

    assert!(probe.contains("data-avatar-mascot"));
    assert!(probe.contains("image.naturalWidth === 1536"));
    assert!(probe.contains("image.naturalHeight === 2288"));
    assert!(probe.contains("getComputedStyle(element).backgroundImage"));
    assert!(probe.contains("const image = new Image()"));
    assert!(probe.contains("await image.decode()"));
    assert!(probe.contains("if (!await isV2Sprite(mascot)) return false"));
    assert!(!probe.contains("spriteVersionNumber"));
    assert!(probe.contains("dispatchHostMessage"));
    assert!(probe.contains("typeof value.subscribe === \"function\""));
    assert!(!probe.contains("__codexPlusPetRealMouseLook"));
    assert!(!probe.contains("runtimeVersion"));
}

#[test]
fn pet_real_mouse_hook_probe_only_checks_update_screen_point() {
    let probe = assets::pet_real_mouse_hook_probe_script();
    assert!(probe.contains("__codexPlusPetRealMouseLook?.updateScreenPoint"));
    assert!(!probe.contains("isV2Sprite"));
    assert!(!probe.contains("vscode-api"));
    assert!(!probe.contains("/pet/cursor-position"));
}

#[test]
fn pet_real_mouse_update_script_stops_when_runtime_capability_is_missing() {
    let script = assets::pet_real_mouse_update_script(-125, 640);

    assert!(script.contains("updateScreenPoint?.({ x: -125, y: 640 }) === true"));
    assert!(!script.contains("isV2Sprite"));
    assert!(!script.contains("data-avatar-mascot"));
    assert!(!script.contains("__codexPlusPetV2SpriteProbe"));
    assert!(!script.contains("/pet/cursor-position"));
    assert!(!script.contains("fetch("));
}

#[test]
fn pet_real_mouse_update_script_calls_hook_without_v2_or_http() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let harness_path = temp.path().join("pet-real-mouse-update-hook.cjs");
    std::fs::write(
        &harness_path,
        format!(
            r#"
const vm = require("node:vm");
const script = {script};
function run(hasHook) {{
  const state = {{ calls: 0, point: null }};
  const context = {{
    window: hasHook
      ? {{
          __codexPlusPetRealMouseLook: {{
            updateScreenPoint: (point) => {{
              state.calls += 1;
              state.point = point;
              return true;
            }},
          }},
        }}
      : {{}},
  }};
  const result = vm.runInNewContext(script, context);
  return {{ result, calls: state.calls, point: state.point }};
}}
process.stdout.write(JSON.stringify({{ missing: run(false), present: run(true) }}));
"#,
            script = serde_json::to_string(&assets::pet_real_mouse_update_script(42, -7))
                .expect("update script should serialize"),
        ),
    )
    .expect("harness should be written");

    let output = Command::new("node")
        .arg(&harness_path)
        .output()
        .expect("node should run pet update hook harness");
    assert!(
        output.status.success(),
        "node harness failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let cases: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("harness stdout should be JSON");
    assert_eq!(cases["missing"]["result"], false);
    assert_eq!(cases["missing"]["calls"], 0);
    assert_eq!(cases["present"]["result"], true);
    assert_eq!(cases["present"]["calls"], 1);
    assert_eq!(cases["present"]["point"]["x"], 42);
    assert_eq!(cases["present"]["point"]["y"], -7);
}

#[test]
fn pet_real_mouse_stop_script_retires_existing_runtime() {
    assert!(assets::pet_real_mouse_stop_script().contains("__codexPlusPetRealMouseLook?.stop?.()"));
}

#[test]
fn injection_script_no_longer_carries_the_image_overlay() {
    // 背景图改成了官方拓展包：图片由拓展经 /image-overlay/image 读，注入脚本里不再带配置、图片与引擎。
    let temp = tempfile::tempdir().unwrap();
    let image_path = temp.path().join("overlay.png");
    std::fs::write(
        &image_path,
        base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/p9sAAAAASUVORK5CYII=")
            .unwrap(),
    )
    .unwrap();
    let settings = codex_plus_core::settings::BackendSettings {
        codex_app_image_overlay_enabled: true,
        codex_app_image_overlay_path: image_path.to_string_lossy().to_string(),
        ..Default::default()
    };
    let script = assets::injection_script_with_settings(57321, &settings);

    assert!(!script.contains("__CODEX_PLUS_IMAGE_OVERLAY__"));
    // 只查这张叠加图本身：脚本里另有 Codex++ 自己的 logo（也是 PNG data URL），不能按前缀一刀切。
    assert!(!script.contains("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8"));
    assert!(!script.contains("/overlay/image"));
    assert!(!script.contains("function installCodexPlusImageOverlay"));
}

#[test]
fn official_login_usage_alert_setting_controls_renderer_injection() {
    use codex_plus_core::settings::{RelayMode, RelayProfile};

    let settings = |relay_mode, hide_official_usage_alert, official_mix_api_key| {
        codex_plus_core::settings::BackendSettings {
            active_relay_id: "official".to_string(),
            relay_profiles: vec![RelayProfile {
                id: "official".to_string(),
                relay_mode,
                official_mix_api_key,
                hide_official_usage_alert,
                ..Default::default()
            }],
            ..Default::default()
        }
    };

    assert!(
        assets::injection_script_with_settings(57321, &settings(RelayMode::Official, true, false))
            .contains("window.__CODEX_PLUS_HIDE_OFFICIAL_USAGE_ALERT__ = false;")
    );
    assert!(
        assets::injection_script_with_settings(57321, &settings(RelayMode::Official, false, true))
            .contains("window.__CODEX_PLUS_HIDE_OFFICIAL_USAGE_ALERT__ = true;")
    );
    assert!(
        assets::injection_script_with_settings(57321, &settings(RelayMode::Official, false, false))
            .contains("window.__CODEX_PLUS_HIDE_OFFICIAL_USAGE_ALERT__ = false;")
    );
    assert!(
        assets::injection_script_with_settings(57321, &settings(RelayMode::PureApi, true, false))
            .contains("window.__CODEX_PLUS_HIDE_OFFICIAL_USAGE_ALERT__ = false;")
    );
}

#[test]
fn usage_status_rewrite_targets_the_main_rate_limit_cache() {
    let script = assets::injection_script(57321);

    assert!(script.contains("function syncOfficialUsagePolicy"));
    assert!(script.contains("image_generation_limit_reached"));
    assert!(script.contains("queryKey[1] !== \"image-generation\""));
    assert!(!script.contains("officialUsageAlertCards"));
    assert!(!script.contains("codex-plus-hide-usage-alert"));
    assert!(!script.contains("refreshOfficialUsageAlertVisibility"));
}

#[test]
fn official_usage_status_unlocks_external_relay_and_hides_alerts_only_when_enabled() {
    let cases = run_official_usage_status_harness();

    assert_eq!(cases["pureApiAllowed"], false);
    assert_eq!(cases["pureApiWarning"], "low");
    assert_eq!(cases["officialAllowed"], false);
    assert_eq!(cases["officialLimitReached"], true);
    assert_eq!(cases["officialUpstreamAllowed"], true);
    assert_eq!(cases["officialUpstreamLimitReached"], false);
    assert_eq!(cases["officialMixAllowed"], true);
    assert_eq!(cases["officialMixLimitReached"], false);
    assert_eq!(cases["officialWarning"], "low");
    assert_eq!(cases["officialModelPicker"]["title"], "picker");
    assert!(cases["hiddenTextUpsell"].is_null());
    assert_eq!(cases["officialPercent"], 100);
    assert!(cases["hiddenWarning"].is_null());
    assert_eq!(cases["hiddenAllowed"], true);
    assert_eq!(cases["hiddenLimitReached"], false);
    assert_eq!(cases["hiddenPercent"], 100);
    assert_eq!(cases["hiddenResetAt"], 1_700_000_000);
    assert_eq!(cases["hiddenImageUpsell"], "image_generation_limit_reached");
    assert!(cases["hiddenModelPicker"].is_null());
    assert_eq!(cases["hiddenSpendReached"], true);
    assert_eq!(cases["hiddenCredits"], false);
    assert_eq!(cases["streamAllowed"], true);
    assert_eq!(cases["streamId"], "stream-1");
    assert_eq!(cases["unrelatedAllowed"], false);
    assert!(cases["openUnchanged"].as_bool().unwrap());
    assert_eq!(cases["imageQueryAllowed"], false);
    assert_eq!(cases["mainQueryAllowed"], false);
    assert_eq!(cases["mainQueryWarning"], "low");
    assert_eq!(cases["mainQueryPercent"], 100);
    assert_eq!(cases["publishedAllowed"], true);
    assert_eq!(cases["publishedLimitReached"], false);
    assert_eq!(cases["imagePublishedAllowed"], false);
    assert_eq!(cases["invalidatedMain"], 0);
    assert_eq!(cases["invalidatedImage"], 0);
    assert_eq!(cases["imageKeyIgnored"], true);
    assert_eq!(cases["plainKeyMatched"], true);
    assert_eq!(cases["scopedKeyMatched"], true);
}

fn run_official_usage_status_harness() -> serde_json::Value {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let script_path = temp.path().join("renderer-inject.js");
    let harness_path = temp.path().join("usage-status-harness.cjs");
    std::fs::write(&script_path, assets::injection_script(57321))
        .expect("injection script should be written");
    let mut harness = std::fs::File::create(&harness_path).expect("harness should be created");
    write!(
        harness,
        r#"
const scriptPath = {script_path};
function node() {{
  return {{
    appendChild() {{}}, prepend() {{}}, remove() {{}}, setAttribute() {{}}, removeAttribute() {{}}, toggleAttribute() {{}},
    addEventListener() {{}}, querySelector() {{ return null; }}, querySelectorAll() {{ return []; }},
    closest() {{ return null; }}, getAttribute() {{ return null; }},
    classList: {{ add() {{}}, remove() {{}}, toggle() {{}}, contains() {{ return false; }} }},
    dataset: {{}}, style: {{}}, children: [], isConnected: true, textContent: "", innerHTML: "",
  }};
}}
globalThis.window = globalThis;
window.__CODEX_PLUS_TEST_RATE_LIMIT_UNLOCK__ = true;
window.addEventListener = () => {{}};
window.removeEventListener = () => {{}};
window.dispatchEvent = () => true;
globalThis.MutationObserver = class {{ observe() {{}} disconnect() {{}} }};
globalThis.ResizeObserver = class {{ observe() {{}} disconnect() {{}} }};
globalThis.IntersectionObserver = class {{ observe() {{}} disconnect() {{}} }};
globalThis.requestAnimationFrame = (callback) => setTimeout(callback, 0);
globalThis.cancelAnimationFrame = (id) => clearTimeout(id);
globalThis.document = {{
  scripts: [], documentElement: node(), body: node(), createElement: () => node(),
  getElementById: () => null, querySelector: () => null, querySelectorAll: () => [],
  addEventListener() {{}}, removeEventListener() {{}},
}};
globalThis.localStorage = {{ getItem: () => null, setItem() {{}}, removeItem() {{}} }};
globalThis.location = {{ href: "app://-/index.html", pathname: "/", search: "", hash: "" }};
window.location = globalThis.location;
globalThis.navigator = {{ userAgent: "node-test" }};
globalThis.performance = {{ getEntriesByType: () => [] }};
require(scriptPath);
const api = window.__codexPlusRateLimitUnlockTest;
if (!api) throw new Error("usage status test api missing");

const status = () => ({{
  plan_type: "plus",
  user_id: "user-1",
  account_id: "acct-1",
  rate_limit_reached_type: {{ type: "rate_limit_reached" }},
  sidebar_usage_warnings: {{ default: {{ title: "low" }} }},
  rate_limit_warning: {{ title: "low" }},
  rate_limit_upsell: {{ banner_type: "image_generation_limit_reached", title: "image" }},
  model_picker_upsell: {{ title: "picker" }},
  spend_control: {{ reached: true }},
  credits: {{ has_credits: false }},
  rate_limit: {{
    allowed: false,
    limit_reached: true,
    primary_window: {{ used_percent: 100, reset_at: 1700000000 }},
  }},
}});
const profile = (relayMode, officialMixApiKey, upstreamBaseUrl) => ({{
  relayProfilesEnabled: true,
  activeRelayId: "active",
  relayProfiles: [{{ id: "active", relayMode, officialMixApiKey, upstreamBaseUrl }}],
}});
const warningTitle = (value) => value?.rate_limit_warning?.title ?? null;

api.setBackendSettings(profile("pureApi", true));
api.setHideAlerts(true);
const pureApi = api.rewrite(status());

api.setBackendSettings(profile("official", false));
api.setHideAlerts(false);
const official = api.rewrite(status());
api.setBackendSettings(profile("official", true, "https://api.openai.com/v1"));
const officialUpstream = api.rewrite(status());
api.setBackendSettings(profile("official", true, "https://proxy.example/v1"));
const officialMix = api.rewrite(status());
api.setHideAlerts(true);
const hidden = api.rewrite(status());
const textBanner = api.rewrite({{
  ...status(),
  rate_limit_upsell: {{ banner_type: "plus_rate_limit_reached", title: "upgrade" }},
}});
const stream = api.rewrite({{ stream_id: "stream-1", usage: status() }});
const unrelated = api.rewrite({{ ok: true, allowed: false }});
const openStatus = {{
  plan_type: "plus",
  user_id: "user-1",
  account_id: "acct-1",
  rate_limit: {{ allowed: true, limit_reached: false, primary_window: {{ used_percent: 12, reset_at: 10 }} }},
}};
const openUnchanged = api.rewrite(openStatus) === openStatus;

let invalidatedMain = 0;
let invalidatedImage = 0;
function PublicationQuery(queryKey) {{
  this.queryKey = queryKey;
  this.state = {{ data: null }};
  this.stored = null;
}}
PublicationQuery.prototype.setData = function(data) {{
  this.stored = data;
  this.state.data = data;
  return data;
}};
const publicationQuery = new PublicationQuery(["rate-limit-status", "user-1"]);
const imagePublicationQuery = new PublicationQuery(["rate-limit-status", "image-generation"]);
const queries = [
  {{ queryKey: ["rate-limit-status", "user-1", "acct-1"], state: {{ data: status() }} }},
  {{ queryKey: ["rate-limit-status", "image-generation", "sig"], state: {{ data: status() }} }},
];
const client = {{
  getQueryCache() {{
    return {{
      findAll() {{ return queries; }},
      getAll() {{ return [publicationQuery, imagePublicationQuery]; }},
      subscribe() {{ return () => {{}}; }},
    }};
  }},
  setQueryData(queryKey, updater) {{
    const query = queries.find((item) => JSON.stringify(item.queryKey) === JSON.stringify(queryKey));
    if (!query) return;
    query.state.data = typeof updater === "function" ? updater(query.state.data) : updater;
  }},
  invalidateQueries(filter) {{
    const key = filter?.queryKey || [];
    if (key[1] === "image-generation") invalidatedImage += 1;
    else invalidatedMain += 1;
  }},
}};
window.__REACT_QUERY_CLIENT__ = client;
api.setBackendSettings(profile("official", false));
api.setHideAlerts(true);
api.install();
api.setBackendSettings(profile("pureApi", false));
api.setHideAlerts(false);
api.install();
api.setBackendSettings(profile("official", true, "https://proxy.example/v1"));
publicationQuery.setData(status());
imagePublicationQuery.setData(status());

console.log(JSON.stringify({{
  pureApiAllowed: pureApi.rate_limit.allowed,
  pureApiWarning: warningTitle(pureApi),
  officialAllowed: official.rate_limit.allowed,
  officialLimitReached: official.rate_limit.limit_reached,
  officialUpstreamAllowed: officialUpstream.rate_limit.allowed,
  officialUpstreamLimitReached: officialUpstream.rate_limit.limit_reached,
  officialMixAllowed: officialMix.rate_limit.allowed,
  officialMixLimitReached: officialMix.rate_limit.limit_reached,
  officialWarning: warningTitle(official),
  officialModelPicker: official.model_picker_upsell,
  hiddenTextUpsell: textBanner.rate_limit_upsell,
  officialPercent: official.rate_limit.primary_window.used_percent,
  hiddenWarning: warningTitle(hidden),
  hiddenAllowed: hidden.rate_limit.allowed,
  hiddenLimitReached: hidden.rate_limit.limit_reached,
  hiddenPercent: hidden.rate_limit.primary_window.used_percent,
  hiddenResetAt: hidden.rate_limit.primary_window.reset_at,
  hiddenImageUpsell: hidden.rate_limit_upsell?.banner_type ?? null,
  hiddenModelPicker: hidden.model_picker_upsell,
  hiddenSpendReached: hidden.spend_control.reached,
  hiddenCredits: hidden.credits.has_credits,
  streamAllowed: stream.usage.rate_limit.allowed,
  streamId: stream.stream_id,
  unrelatedAllowed: unrelated.allowed,
  openUnchanged,
  imageQueryAllowed: queries[1].state.data.rate_limit.allowed,
  mainQueryAllowed: queries[0].state.data.rate_limit.allowed,
  mainQueryWarning: warningTitle(queries[0].state.data),
  mainQueryPercent: queries[0].state.data.rate_limit.primary_window.used_percent,
  publishedAllowed: publicationQuery.stored?.rate_limit?.allowed ?? null,
  publishedLimitReached: publicationQuery.stored?.rate_limit?.limit_reached ?? null,
  imagePublishedAllowed: imagePublicationQuery.stored?.rate_limit?.allowed ?? null,
  invalidatedMain,
  invalidatedImage,
  imageKeyIgnored: api.isRateLimitQueryKey(["rate-limit-status", "image-generation"]) === false,
  plainKeyMatched: api.isRateLimitQueryKey(["rate-limit-status"]) === true,
  scopedKeyMatched: api.isRateLimitQueryKey(["rate-limit-status", "user-1", "acct-1"]) === true,
}}));
process.exit(0);
"#,
        script_path = serde_json::to_string(&script_path.to_string_lossy().to_string())
            .expect("script path should serialize")
    )
    .expect("harness should be written");
    drop(harness);

    let output = Command::new("node")
        .arg(&harness_path)
        .output()
        .expect("node should run official usage status harness");
    assert!(
        output.status.success(),
        "node harness failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("harness stdout should be JSON")
}

#[test]
fn image_overlay_extension_installs_from_data_uri() {
    // 背景图引擎在官方拓展包里（assets/extensions/image-overlay/overlay.js），不再进注入脚本。
    let script = String::from_utf8(
        codex_plus_core::bundled_extensions::image_overlay_files()
            .into_iter()
            .find(|(path, _)| *path == "overlay.js")
            .unwrap()
            .1,
    )
    .unwrap();

    assert!(script.contains("typeof config.dataUrl === \"string\""));
    assert!(script.contains("overlay.id = codexPlusImageOverlayId"));
    let overlay_script = script
        .split("function installCodexPlusImageOverlay(config = {}, report = null)")
        .nth(1)
        .expect("image overlay entry point should be in the extension engine");
    let (modern_script, legacy_script) = overlay_script
        .split_once("    const imageBackdropSelector =")
        .expect("modern shell and legacy fallback should both be embedded");
    assert!(modern_script.contains("root.insertBefore(wallpaper, document.body)"));
    assert!(!modern_script.contains("maskImage"));
    assert!(!modern_script.contains("mask-image:"));
    assert!(legacy_script.contains("data-codex-plus-image-native"));
    assert!(legacy_script.contains("root.insertBefore(overlay, document.body"));
    // Only the legacy composer fade uses a mask; preserve any native mask it already has.
    assert!(legacy_script.contains("native.maskImage === \"none\""));
    assert!(legacy_script.contains("mask-image:linear-gradient(to bottom,transparent,black"));
    assert!(!overlay_script.contains("ScrollTimeline"));
    assert!(!overlay_script.contains("cloneNode"));
    assert!(modern_script.contains("URL.createObjectURL(new Blob(["));
    assert!(modern_script.contains("Uint8Array.fromBase64?.(data[2])"));
    assert!(modern_script.contains("], { type: data[1] }))"));
    assert!(script.contains("image.src = resource.imageSource"));
    assert!(!script.contains("JSON.stringify(source)"));
    assert!(overlay_script.contains("zIndex: String(wallpaperLayer)"));
    // #2813：祖先带 translate/transform 时 fixed 背景会退化为元素局部坐标，受影响表面改按视口换算。
    assert!(
        overlay_script.contains("[paint.transform, paint.translate, paint.scale, paint.rotate]")
    );
    assert!(overlay_script.contains(
        "background-attachment:scroll!important;background-size:${geometry.size}!important"
    ));
    assert!(overlay_script.contains("[document, \"transitionend\", onPaintMotionEnd, true]"));
    assert!(script.contains("pointerEvents: \"none\""));
    assert!(!script.contains("codexPlusImageOverlayTransparentTargetSelector"));
    assert!(!script.contains("function installCodexPlusImageOverlayForeground"));
    assert!(script.contains(
        "fit: { size: \"contain\", position: \"center center\", repeat: \"no-repeat\" }"
    ));
    assert!(script.contains("image_overlay_installed"));
}

#[test]
fn rejects_non_loopback_cdp_websocket() {
    let error =
        validate_cdp_websocket_url("ws://example.com:9222/devtools/page/1", 9222).unwrap_err();

    assert!(error.to_string().contains("loopback"));
}

#[test]
fn rejects_mismatched_cdp_websocket_port() {
    let error =
        validate_cdp_websocket_url("ws://127.0.0.1:9333/devtools/page/1", 9222).unwrap_err();

    assert!(error.to_string().contains("port"));
}

#[test]
fn validates_ipv4_and_ipv6_loopback_cdp_websockets() {
    validate_cdp_websocket_url("ws://127.0.0.1:9222/devtools/page/1", 9222).unwrap();
    validate_cdp_websocket_url("ws://[::1]:9222/devtools/page/1", 9222).unwrap();
}

#[test]
fn rejects_cdp_websocket_with_wrong_scheme_or_missing_port() {
    assert!(validate_cdp_websocket_url("http://127.0.0.1:9222/devtools/page/1", 9222).is_err());
    assert!(validate_cdp_websocket_url("ws://127.0.0.1/devtools/page/1", 9222).is_err());
}

fn assert_default_dream_skin_art(script: &str) {
    // 完整脚本还包含赞助图等其他图片。只核对实际交给皮肤的透明占位图。
    let (mime, bytes) = assets::dream_skin_default_image();
    assert_eq!(mime, "image/png");
    assert_eq!(bytes.len(), 68);
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    assert!(script.contains(&format!(
        r#"window.__CODEX_PLUS_DREAM_SKIN_ART__ = "data:image/png;base64,{encoded}";"#
    )));
}

#[test]
fn dream_skin_is_an_optional_renderer_module_and_remembers_legacy_choices() {
    let mut settings = codex_plus_core::settings::BackendSettings::default();
    let module = "function refreshDreamSkin()";
    let engine = "const STATE_KEY = \"__CODEX_DREAM_SKIN_STATE__\"";
    let script = || assets::injection_script_with_settings(57321, &settings);
    assert!(!settings.dream_skin_installed());
    assert!(!script().contains(module));
    assert!(!script().contains(engine));
    assert!(
        script().contains("function codexPlusDreamSkinPageRender("),
        "保留安装入口"
    );

    settings.codex_app_dream_skin_installed = Some(true);
    let installed = assets::injection_script_with_settings(57321, &settings);
    assert_eq!(installed.matches(module).count(), 1);
    assert!(!installed.contains(engine), "安装不等于启用");

    settings.codex_app_dream_skin_installed = None;
    settings.codex_app_dream_skin_theme_config.name = "My Custom Theme".into();
    assert!(
        settings.dream_skin_installed(),
        "保留旧版未开启的自定义主题"
    );
    settings.codex_app_dream_skin_installed = Some(false);
    let removed = assets::injection_script_with_settings(57321, &settings);
    assert!(!removed.contains(module));
    assert!(
        !removed.contains("My Custom Theme"),
        "卸载状态不再把私有主题配置发送到页面"
    );
    settings.codex_app_dream_skin_enabled = true;
    assert!(
        settings.dream_skin_installed(),
        "仍支持用户显式打开原有开关"
    );
    assert!(assets::injection_script_with_settings(57321, &settings).contains(engine));
}

#[test]
fn injection_script_installs_dream_skin_from_backend_settings() {
    let _guard = super::common::global_state_lock();
    let mut settings = codex_plus_core::settings::BackendSettings {
        codex_app_dream_skin_enabled: true,
        codex_app_dream_skin_paused: false,
        codex_app_dream_skin_theme_config: codex_plus_core::settings::DreamSkinThemeConfig {
            name: "Upstream Theme".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };
    settings
        .codex_app_dream_skin_theme_config
        .extra_fields
        .insert(
            "companion".to_string(),
            serde_json::json!({
                "dataUrl": "data:image/webp;base64,UklGRg==",
                "width": 96,
                "side": "right"
            }),
        );
    let script = assets::injection_script_with_settings(57321, &settings);

    assert!(script.contains("dreamSkinEnabled: \"codexAppDreamSkinEnabled\""));
    assert!(script.contains("dreamSkinPaused: \"codexAppDreamSkinPaused\""));
    assert!(script.contains("dreamSkinThemeConfig: \"codexAppDreamSkinThemeConfig\""));
    assert!(script.contains("dreamSkinImagePath: \"codexAppDreamSkinImagePath\""));
    assert!(!script.contains("window.__CODEX_PLUS_DREAM_SKIN_STYLES__ ="));
    assert!(!script.contains("window.__CODEX_PLUS_DREAM_SKIN_CSS__"));
    assert!(script.contains("window.__CODEX_PLUS_DREAM_SKIN_PLATFORM__"));
    assert!(script.contains("window.__CODEX_PLUS_DREAM_SKIN_REVISION__"));
    assert!(script.contains("window.__CODEX_PLUS_DREAM_SKIN_ART__"));
    assert_default_dream_skin_art(&script);
    assert!(script.contains("codex-dream-skin-style"));
    assert!(script.contains("codex-dream-skin-chrome"));
    assert!(script.contains("URL.createObjectURL(new Blob"));
    assert!(script.contains("URL.revokeObjectURL(state.artUrl)"));
    assert!(!script.contains("/dream-skin/image?v="));
    assert!(script.contains("window.__CODEX_PLUS_EXTERNAL_DREAM_SKIN_RUNTIME__ = true"));
    assert!(script.contains("window.__CODEX_PLUS_CLEAR_DREAM_SKIN__?.();"));
    assert!(script.contains("window.__CODEX_PLUS_DREAM_SKIN_TARGET_ENGINE__"));
    assert!(script.contains("state.version = `codex-plus:"));
    assert!(!script.contains("state.observer?.disconnect?.()"));
    assert!(!script.contains("if (state.timer) clearInterval(state.timer)"));
    assert!(script.contains("window.__CODEX_PLUS_DREAM_SKIN_PAYLOAD_SIGNATURE__"));
    assert!(script.contains("window.__CODEX_PLUS_DREAM_SKIN_THEME__"));
    assert!(script.contains("data:image/webp;base64,UklGRg=="));
    assert!(script.contains("codex-dream-skin-companion"));
    assert!(script.contains("removeDreamSkinCompanion"));
    if cfg!(windows) {
        assert!(script.contains("data-dream-skin=\\\"active\\\""));
        assert!(!script.contains("薛凯琪专属定制皮肤"));
    }
    assert!(script.contains(".group\\\\/home-suggestions"));
    assert!(script.contains("--dream-skin-art"));
    assert!(script.contains("--dream-art"));
    assert!(script.contains("function refreshDreamSkin()"));
    // 外部运行时：设置读到且明确关闭 / 暂停才清理；没读到时不清理（#2680）。
    assert!(script.contains("function dreamSkinRefreshAction("));
    assert!(
        script.contains("if (backendLoaded) return enabled && !paused ? \"ensure\" : \"cleanup\";")
    );
    assert!(script.contains("if (action === \"cleanup\") {"));
    assert!(script.contains("window.__CODEX_PLUS_DREAM_SKIN_RUNTIME_REVISION__"));
    assert!(script.contains("window.__CODEX_PLUS_DREAM_SKIN_ART_SIGNATURE__"));
    assert!(!script.contains(
        "attributeFilter: [\"class\", \"data-theme\", \"data-appearance\", \"data-color-mode\", \"style\"]"
    ));
    assert!(script.contains("codexAppDreamSkinEnabled"));
    assert!(script.contains("codexAppDreamSkinPaused"));
    assert!(script.contains("codexAppDreamSkinThemeConfig"));
    assert!(script.contains("Upstream Theme"));
    assert!(script.contains("codexAppDreamSkinImagePath"));
    assert!(script.contains("const STATE_KEY = \"__CODEX_DREAM_SKIN_STATE__\""));
    assert!(!script.contains("artDataUrl.slice(-64)"));
    assert!(!script.contains("luckyGod:"));
}

#[test]
fn dream_skin_live_update_script_excludes_the_full_renderer_runtime() {
    let _guard = super::common::global_state_lock();
    let settings = codex_plus_core::settings::BackendSettings {
        codex_app_dream_skin_enabled: true,
        codex_app_dream_skin_theme_config: codex_plus_core::settings::DreamSkinThemeConfig {
            name: "Lightweight Theme".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };

    let probe = assets::dream_skin_live_update_probe_script();
    let update = assets::dream_skin_live_update_script(&settings, true);
    let metadata_only_update = assets::dream_skin_live_update_script(&settings, false);
    let full = assets::injection_script_with_settings(57321, &settings);

    assert!(probe.contains("__CODEX_PLUS_DREAM_SKIN_RUNTIME_REVISION__"));
    assert!(probe.contains("payloadSignature"));
    assert!(probe.contains("__CODEX_DREAM_SKIN_STATE__"));
    assert!(probe.contains("__CODEX_GLASS_VISION_SKIN_STATE__"));
    assert!(update.contains("Lightweight Theme"));
    assert!(update.contains("__CODEX_PLUS_DREAM_SKIN_ART_SIGNATURE__"));
    assert_default_dream_skin_art(&update);
    assert!(!metadata_only_update.contains("base64,"));
    assert!(!update.contains("__CODEX_PLUS_SPONSOR_IMAGES__"));
    assert!(!update.contains("__codexSessionDeleteObserver"));
    assert!(!update.contains("function refreshDreamSkin()"));
    assert!(metadata_only_update.len() < full.len());
}

#[test]
fn dream_skin_style_presets_select_their_original_target_engines() {
    for (id, expected_engine) in [
        ("caishen-lite", "dream-skin"),
        ("preset-midnight-aurora", "cidala-tiger"),
        ("codex-snow-skin", "snow"),
        ("glass-vision", "glass-vision"),
    ] {
        let settings = codex_plus_core::settings::BackendSettings {
            codex_app_dream_skin_enabled: true,
            codex_app_dream_skin_theme_config: codex_plus_core::settings::DreamSkinThemeConfig {
                id: id.to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        let script = assets::dream_skin_live_update_script(&settings, true);

        assert!(
            script.contains(&format!(
                "window.__CODEX_PLUS_DREAM_SKIN_TARGET_ENGINE__ = \"{expected_engine}\""
            )),
            "wrong target engine for {id}"
        );
        assert!(!script.contains("__DREAM_"));
        assert!(!script.contains("__GLASS_VISION_"));
    }
}

#[test]
fn dream_skin_default_is_a_transparent_pixel_without_bundled_portraits() {
    let _guard = super::common::global_state_lock();
    let (content_type, image) = assets::dream_skin_default_image();
    assert_eq!(content_type, "image/png");
    assert_eq!(&image[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(image.len(), 68);
    let source = include_str!("../../src/assets.rs");
    assert!(!source.contains("dream-reference.jpg"));
    assert!(!source.contains("portal-hero.png"));
}

#[test]
fn injection_script_marks_diagnostic_build_and_reports_script_loaded() {
    let script = assets::injection_script(57321);

    assert!(script.contains("window.__CODEX_PLUS_BUILD__"));
    assert!(script.contains(codex_plus_core::assets::DIAGNOSTIC_BUILD_ID));
    assert!(script.contains("script_loaded"));
    assert!(script.contains("data-codex-plus-build"));
}

#[test]
fn injection_script_fetches_ads_without_bridge() {
    let script = assets::injection_script(57321);

    assert!(script.contains("directFetchCodexPlusAds"));
    assert!(script.contains("cacheBustCodexPlusAdUrl"));
    assert!(script.contains("Date.now()"));
    assert!(script.contains("ads.codexpp.cc/ads.json"));
    assert!(
        !script.contains("codexPlusAds = normalizeCodexPlusAds(await postJson(\"/ads\", {}));")
    );
}

#[test]
fn injection_script_times_out_backend_bridge_calls_and_falls_back_to_helper() {
    let script = assets::injection_script(57321);

    assert!(script.contains("bridgeWithBackendTimeout"));
    assert!(script.contains("AbortController"));
    assert!(script.contains("recordCodexPlusBridgeSuccess"));
    assert!(script.contains("lastSuccessAt"));
    assert!(script.contains("codexPlusBackendCheckInFlight"));
    assert!(script.contains("CODEX_PLUS_BACKEND_FAILURE_THRESHOLD = 3"));
    assert!(script.contains("codexPlusBackendGeneration !== window.__codexPlusBackendGeneration"));
    assert!(script.contains("__codexPlusBackendHeartbeatGeneration"));
    assert!(script.contains("clearInterval(window.__codexPlusBackendHeartbeat)"));
    assert!(!script.contains("await withBackendTimeout(postJson(\"/backend/status\", {}))"));
    assert!(script.contains("backend_bridge_timeout"));
    assert!(!script.contains("/backend/repair"));
    assert!(script.contains("backend_status_bridge_failed_http_fallback_ok"));
    assert!(script.contains("backend_status_bridge_and_http_failed"));
}

#[test]
fn injection_script_keeps_one_backend_heartbeat_per_generation() {
    let script = assets::injection_script(57321);
    let start = script
        .find("function scheduleBackendHeartbeat()")
        .expect("backend heartbeat scheduler should exist");
    let end = script[start..]
        .find("\n  function userScriptStatusLabel")
        .map(|offset| start + offset)
        .expect("backend heartbeat scheduler should have an end marker");
    let scheduler = &script[start..end];
    let scheduler_json = serde_json::to_string(scheduler).expect("scheduler should serialize");
    let harness = format!(
        r#"
const vm = require("node:vm");
const source = {scheduler};
const runCase = (generation, heartbeat, heartbeatGeneration, expected) => {{
  let timers = 0;
  let clears = 0;
  let checks = 0;
  const context = {{
    window: {{
      __codexPlusBackendGeneration: generation,
      __codexPlusBackendHeartbeat: heartbeat,
      __codexPlusBackendHeartbeatGeneration: heartbeatGeneration,
    }},
    codexPlusBackendGeneration: generation,
    setInterval: () => ++timers,
    clearInterval: () => ++clears,
    checkBackendStatus: () => ++checks,
  }};
  vm.runInNewContext(source + "\nthis.run = scheduleBackendHeartbeat;", context);
  context.run();
  context.run();
  const actual = {{ timers, clears, checks }};
  if (JSON.stringify(actual) !== JSON.stringify(expected)) process.exit(1);
}};
runCase(1, null, null, {{ timers: 1, clears: 0, checks: 1 }});
runCase(1, 99, 1, {{ timers: 0, clears: 0, checks: 0 }});
runCase(2, 99, 1, {{ timers: 1, clears: 1, checks: 1 }});
"#,
        scheduler = scheduler_json
    );
    let output = Command::new("node")
        .arg("-e")
        .arg(harness)
        .output()
        .expect("node should run heartbeat scheduler harness");
    assert!(
        output.status.success(),
        "heartbeat scheduler harness failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn injection_script_uses_one_enhancement_behavior() {
    let script = assets::injection_script(57321);

    assert!(!script.contains("兼容增强"));
    assert!(!script.contains("完整增强"));
    assert!(!script.contains("data-relay-unneeded"));
    assert!(!script.contains("codexPlusBackendSettings.launchMode"));
}

#[test]
fn injection_script_menu_exposes_marketplace_plugin_switch_only() {
    let script = assets::injection_script(57321);

    let item = assert_codex_setting_row(
        &script,
        "codexAppPluginMarketplaceUnlock",
        "pluginMarketplaceUnlock",
    );
    assert_eq!(item["title"], "插件市场解锁");
    assert!(!script.contains("特殊插件强制安装"));
    assert!(!script.contains("data-codex-plus-setting=\"forcePluginInstall\""));
    assert!(!script.contains("forcePluginInstall"));
    assert!(!script.contains("强制解锁入口"));
    assert!(!script.contains("data-codex-plus-setting=\"pluginEntryUnlock\""));
}

#[test]
fn injection_script_menu_exposes_stepwise_switch_and_syncs_panel() {
    let settings = BackendSettings {
        codex_app_stepwise_enabled: true,
        ..Default::default()
    };
    let script = assets::injection_script_with_settings(57321, &settings);

    assert!(script.contains("stepwise: false"));
    assert!(script.contains("stepwise: \"codexAppStepwiseEnabled\""));
    assert!(script.contains("Stepwise"));
    assert_codex_setting_row(&script, "codexAppStepwiseEnabled", "stepwise");
    assert!(script.contains("function syncStepwisePanel"));
    assert!(script.contains("window.__codexStepwisePanel?.syncSettings"));
    // 开关改了由内置拓展「下一步建议」订阅 settings/changed 让悬浮球重算，写进后端后再重读设置。
    assert!(script.contains("function codexPlusStepwiseExtension"));
    assert!(
        script.contains("codexPlusAlignWith(ctx, () => syncStepwisePanel(), { settings: true });")
    );
    assert!(script.contains("emitCodexPlusSettingsChanged(key, value, true)"));
    assert!(script.contains("if (patch?.enabled === true)"));
    assert!(script.contains("activateRuntime();"));
}

#[test]
fn stepwise_runtime_stops_work_when_disabled() {
    let script = assets::stepwise_script().replace("\r\n", "\n");

    assert!(script.contains("function stepwiseEnabled(settings = state.settings)"));
    assert!(script.contains("function runtimeEnabled(settings = state.settings)"));
    assert!(script.contains("if (!runtimeEnabled()) {"));
    assert!(script.contains("stopRuntime();"));
    assert!(script.contains(
        "function requestBridgeStepwise(key, userText, assistantText, requestMode = stepwiseGenerationMode(), options = {})"
    ));
    assert!(script.contains("if (!stepwiseEnabled() || !key"));
}

#[test]
fn stepwise_keeps_settings_sync_alive_when_features_are_disabled() {
    let script = assets::stepwise_script();

    assert!(script.contains("const SETTINGS_SYNC_INTERVAL_MS = 2000;"));
    assert!(script.contains("function scheduleSettingsSync("));
    assert!(script.contains("await reloadSettings();"));
    assert!(script.contains("scheduleSettingsSync();"));
    assert!(
        script
            .contains("if (state.settingsSyncTimer) window.clearTimeout(state.settingsSyncTimer);")
    );
    assert!(!script.contains("function stopRuntime() {\n    if (state.settingsSyncTimer)"));
}

#[test]
fn stepwise_direct_send_targets_main_chat_composer() {
    let script = assets::stepwise_script();

    assert!(script.contains("function elementCenter("));
    assert!(script.contains("function horizontalOverlapRatio("));
    assert!(script.contains("function ignoredComposerContainer("));
    assert!(script.contains("function mainComposerCandidate("));
    assert!(script.contains("mainComposerCandidate(candidates, targetRoot)"));
    assert!(!script.contains("const target = candidates[candidates.length - 1];"));
}

#[test]
fn stepwise_scan_does_not_require_composer_for_suggestions() {
    let script = assets::stepwise_script();

    assert!(!script.contains("if (!composerCandidates().length) return false;"));
}

#[test]
fn stepwise_assistant_detection_accepts_two_action_buttons() {
    let script = assets::stepwise_script();

    assert!(script.contains("if (count >= 2) return current;"));
    assert!(script.contains("if (count < 2) continue;"));
    assert!(!script.contains("if (count >= 3) return current;"));
    assert!(!script.contains("if (count < 3) continue;"));
}

#[test]
fn stepwise_refreshes_suggestions_for_virtualized_assistant_bubbles() {
    let script = assets::stepwise_script();

    assert!(script.contains("function assistantBubbleCandidates("));
    assert!(script.contains("\".group.flex.min-w-0.flex-col\""));
    assert!(script.contains("candidates.push(...assistantBubbleCandidates())"));
    assert!(script.contains("function latestMessageByDocumentOrder("));
    assert!(script.contains("function clearPromptsForNewAssistant("));
    assert!(script.contains("clearPromptsForNewAssistant(hash);"));
    assert!(script.contains("function setScanStatus("));
    assert!(script.contains("setScanStatus(\"not-ready\""));
    assert!(script.contains("setScanStatus(\"no-assistant-message\""));
    assert!(!script.contains("setScanStatus(\"surface-not-ready\""));
    assert!(!script.contains("return fallback[fallback.length - 1] || null;"));
}

#[test]
fn stepwise_exposes_manual_refresh_without_refreshing_busy_chats() {
    let script = assets::stepwise_script();

    assert!(script.contains("data-action=\"refresh\""));
    assert!(script.contains("function refreshCurrentView("));
    assert!(script.contains("if (state.activeTab === \"settings\") return reloadSettings();"));
    assert!(script.contains("if (state.activeTab === \"outline\") return refreshOutline();"));
    assert!(script.contains("return forceRefreshStepwise();"));
    assert!(script.contains("function forceRefreshStepwise("));
    assert!(script.contains("if (state.bridgeStatus === \"pending\")"));
    assert!(script.contains("if (chatBusy())"));
    assert!(script.contains("setScanStatus(\"manual-refresh-busy\""));
    assert!(script.contains("state.bridgeCache.delete(bridgeKey)"));
    let refresh_start = script
        .find("function forceRefreshStepwise(")
        .expect("manual refresh function should exist");
    let refresh_end = script[refresh_start..]
        .find("function clearPromptsForNewAssistant(")
        .expect("manual refresh function should have an end")
        + refresh_start;
    let refresh = &script[refresh_start..refresh_end];
    let delete_cache = refresh
        .find("state.bridgeCache.delete(bridgeKey)")
        .expect("manual refresh should invalidate the current cache entry");
    let request = refresh
        .find("requestBridgeStepwise(bridgeKey, userText, assistantText, generationMode, { userInitiated: true })")
        .expect("manual refresh should issue a new request");
    assert!(delete_cache < request);
    assert!(!refresh.contains("const cachedResult = state.bridgeCache.get(bridgeKey);"));
    assert!(!refresh.contains("manual-refresh-cache"));
    assert!(script.contains(
        "requestBridgeStepwise(bridgeKey, userText, assistantText, generationMode, { userInitiated: true })"
    ));
}

#[test]
fn stepwise_manual_mode_waits_for_refresh_while_auto_mode_reuses_successful_cache() {
    let script = assets::stepwise_script();

    assert!(script.contains("const generationMode = stepwiseGenerationMode();"));
    assert!(script.contains("const manualRequestPending = generationMode === \"manual\""));
    assert!(script.contains(
        "if (generationMode === \"manual\" && !manualResultVisible && !manualRequestPending) {"
    ));
    assert!(script.contains("} else if (manualRequestPending) {"));
    assert!(
        script.contains(
            "if (normalizedMode === \"manual\" && options.userInitiated !== true) return;"
        )
    );
    assert!(script.contains("state.bridgeStatus = \"manual-ready\";"));
    assert!(script.contains("title: \"当前为手动模式\","));
    assert!(script.contains("state: \"manual\","));
    assert!(script.contains("const hasSuccessfulCache = bridgeResult?.status === \"ok\";"));
    assert!(script.contains("} else if (hasSuccessfulCache) {"));
    assert!(script.contains("const hasSuccessfulCache = bridgeResult?.status === \"ok\";"));
    assert!(script.contains("} else if (hasSuccessfulCache) {"));
    assert!(!script.contains("manual-refresh-cache"));
}

#[test]
fn stepwise_generation_mode_is_shared_through_backend_settings() {
    let script = assets::stepwise_script();

    assert!(script.contains("bridgeCall(\"/settings/set\", {"));
    assert!(script.contains("codexAppStepwiseGenerationMode: nextMode"));
    assert!(
        script
            .contains("Object.prototype.hasOwnProperty.call(normalizedPatch, \"generationMode\")")
    );
    assert!(script.contains("settingsSyncEpoch += 1;"));
    assert!(
        script.contains("pendingSettingsPatch = { ...pendingSettingsPatch, ...normalizedPatch };")
    );
    assert!(
        script.contains(
            "if (!Object.prototype.hasOwnProperty.call(nextSettings, \"generationMode\"))"
        )
    );
    assert!(script.contains("nextSettings.generationMode = stepwiseGenerationMode();"));
}

#[test]
fn stepwise_restores_cached_bridge_status_after_context_switches() {
    let script = assets::stepwise_script();

    assert!(script.contains("status: bridgeStatus,"));
    assert!(script.contains("status: \"failed\","));
    assert!(script.contains("if (bridgeResult) {"));
    assert!(script.contains(
        "state.bridgeStatus = bridgeResult.status || (bridgeResult.error ? \"failed\" : bridgeResult.disabled ? \"disabled\" : \"ok\");"
    ));
    assert!(script.contains("state.bridgeError = bridgeResult.error || \"\";"));
}

#[test]
fn stepwise_releases_only_the_stale_request_that_still_owns_pending_state() {
    let script = assets::stepwise_script();

    assert!(script.contains("const requestId = ++state.bridgeRequestSequence;"));
    assert!(script.contains("const requestOwned = () => state.bridgePendingHash === key"));
    assert!(script.contains("&& state.bridgePendingRequestId === requestId"));
    assert!(script.contains("&& state.bridgePendingMode === normalizedMode;"));
    assert!(script.contains("if (!requestOwned() || !requestCurrent()) return;"));
    assert!(script.contains("if (!requestOwned()) return;"));
    assert!(script.contains("state.bridgePendingRequestId = 0;"));
    assert!(script.contains("if (state.bridgeStatus === \"pending\") {"));
    assert!(script.contains("state.bridgeStatus = \"idle\";"));
    assert!(
        !script.contains(
            "if (!requestCurrent()) return;\n        if (state.bridgePendingHash === key)"
        )
    );
}

#[test]
fn stepwise_rejects_generation_results_after_the_answer_identity_changes() {
    let script = assets::stepwise_script();

    assert!(script.contains("bridgeActiveKey: \"\","));
    assert!(
        script.contains("const requestAssistantMessageId = requestContext.assistantMessageId;")
    );
    assert!(script.contains("&& contextMatches(requestContext)"));
    assert!(
        script.contains("&& state.activeContext.assistantMessageId === requestAssistantMessageId")
    );
    assert!(script.contains("&& state.bridgeActiveKey === key"));
    assert!(script.contains("&& !chatBusy();"));
    assert!(script.contains("state.bridgeActiveKey = bridgeKey;"));
    assert!(script.contains(
        "function clearPromptsForNewAssistant(hash) {\n    state.stepwiseEpoch += 1;\n    state.bridgeActiveKey = \"\";"
    ));
}

#[test]
fn stepwise_shows_preparation_state_while_answer_text_settles() {
    let script = assets::stepwise_script();

    assert!(script.contains("function nextProgressState() {"));
    assert!(script.contains(
        "state.scanStatus === \"assistant-changed\" || state.scanStatus === \"assistant-settling\""
    ));
    assert!(script.contains("title: \"正在整理回答\","));
}

#[test]
fn stepwise_distinguishes_chat_busy_from_missing_answer() {
    let script = assets::stepwise_script();

    assert!(script.contains("state.scanStatus === \"not-ready\" && state.scanBusy"));
    assert!(script.contains("title: \"等待回答完成\","));
}

#[test]
fn stepwise_replaces_an_unhealthy_same_version_runtime() {
    let script = assets::stepwise_script();

    assert!(
        script.contains("const previousRuntimeHealthy = previous?.state?.runtimeActive === true")
    );
    assert!(script.contains("previous?.state?.settingsLoaded === true"));
    assert!(script.contains("document.readyState !== \"loading\""));
    assert!(script.contains("previous?.state?.root?.isConnected === true"));
    assert!(script.contains("previous?.state?.popover?.isConnected === true"));
    assert!(script.contains("Boolean(previous?.state?.observer)"));
    assert!(script.contains("document.querySelectorAll?.(`[${ROOT_ATTR}=\"true\"]`).length === 1"));
    assert!(script.contains("document.querySelectorAll?.(`#${STYLE_ID}`).length === 1"));
    assert!(script.contains("&& previousRuntimeHealthy)"));
}

#[test]
fn stepwise_records_only_real_bridge_generation_requests() {
    let script = assets::stepwise_script();

    assert_eq!(script.matches("bridge:generate-request").count(), 1);
    assert!(script.contains("function requestBridgeStepwise(key, userText, assistantText, requestMode = stepwiseGenerationMode(), options = {})"));
    assert!(script.contains("if (!stepwiseEnabled() || !key || state.bridgePendingHash === key || state.bridgeCache.has(key)) return;"));
    assert!(
        script.contains(
            "if (normalizedMode === \"manual\" && options.userInitiated !== true) return;"
        )
    );
    assert!(script.contains("pushDiagnostic(\"bridge:generate-request\""));
}

#[test]
fn stepwise_config_opens_codex_settings_page_not_manager() {
    let script = assets::stepwise_script();

    // 服务配置已搬进 Codex 里的 Codex++ 设置页，「配置」不再打开管理器。
    assert!(script.contains("window.__codexPlusOpenServiceSettings"));
    assert!(script.contains("open(\"stepwise\")"));
    assert!(!script.contains("/manager/open-transient"));
}

#[test]
fn stepwise_uses_one_glass_shell_and_maps_visible_states() {
    let script = assets::stepwise_script();

    for contract in [
        "const MATERIAL_MODES = [\"frosted\", \"clear\", \"liquid\", \"crystal\", \"matte\"];",
        "function resolveFabExpression(",
        "state.glass.className = \"csw-glass\";",
        "materialLayer.append(",
        "state.popover.append(materialLayer",
        "function unfoldAxes(",
        "function unfoldShell(",
        "function startMorph(",
        "function setOpen(",
        "state.glass.addEventListener(\"click\", onGlassClick);",
        "state.panel.inert = !expanded;",
        "data-action=\"collapse\"",
    ] {
        assert!(
            script.contains(contract),
            "missing shell contract: {contract}"
        );
    }

    assert_eq!(
        script
            .matches("state.glass.className = \"csw-glass\";")
            .count(),
        1
    );
    for expression in [
        "idle",
        "answering",
        "surprise",
        "generating",
        "ready",
        "empty",
        "error",
    ] {
        assert!(script.contains(&format!("data-expression=\"{expression}\"")));
    }
    for obsolete_contract in [
        ".csw-chip-shell",
        "state.chipShell",
        "--csw-material-progress",
        "function materialFrame(",
        "state.materialMorphAnimation",
    ] {
        assert!(
            !script.contains(obsolete_contract),
            "obsolete shell contract: {obsolete_contract}"
        );
    }
}

#[test]
fn stepwise_morph_animation_always_reaches_a_stable_state() {
    let script = assets::stepwise_script();

    for contract in [
        "const MORPH_FALLBACK_BUFFER_MS = 180;",
        "state.morphTransition = transition;",
        "if (transition.cancelled || settled) return;",
        "path.duration + MORPH_FALLBACK_BUFFER_MS",
        "Promise.all(transition.animations.map((item) => item.finished.catch(() => null)))",
        "transition.cancelled = true;",
        "if (transition.fallbackTimer) window.clearTimeout(transition.fallbackTimer);",
    ] {
        assert!(
            script.contains(contract),
            "missing morph lifecycle contract: {contract}"
        );
    }
}

#[test]
fn stepwise_settings_cycles_prompt_and_generation_modes_in_place() {
    let script = assets::stepwise_script();

    for contract in [
        "const PROMPT_CLICK_MODE_KEY = \"codex-stepwise-prompt-click-mode-v1\";",
        "const PROMPT_CLICK_MODES = [\"direct\", \"hybrid\", \"fill\"];",
        "const DEFAULT_PROMPT_CLICK_MODE = \"hybrid\";",
        "function nextPromptClickMode(",
        "return PROMPT_CLICK_MODES[(index + 1) % PROMPT_CLICK_MODES.length];",
        "function promptClickSubmits(",
        "if (mode === \"direct\") return true;",
        "if (mode === \"fill\") return false;",
        "return clickDetail >= 2;",
        "data-action=\"prompt-click-mode\"",
        "function writePromptClickMode(",
        "function togglePromptClickMode(",
        "class=\"csw-metric-action\"",
    ] {
        assert!(
            script.contains(contract),
            "missing prompt mode contract: {contract}"
        );
    }

    for contract in [
        "const GENERATION_MODES = [\"auto\", \"manual\"];",
        "function nextGenerationMode(",
        "return GENERATION_MODES[(index + 1) % GENERATION_MODES.length];",
        "data-action=\"generation-mode\"",
        "function toggleGenerationMode(",
        "function setGenerationMode(value)",
        "手动刷新",
        "自动生成",
    ] {
        assert!(
            script.contains(contract),
            "missing generation mode contract: {contract}"
        );
    }

    for obsolete_contract in [
        "role=\"menuitemradio\"",
        "function generationModeOptionsHtml()",
        "data-generation-mode-menu role=\"menu\"",
        "function closeSettingsChoiceMenus(",
        "state.settingsMenuCleanup = () => {",
    ] {
        assert!(
            !script.contains(obsolete_contract),
            "obsolete settings menu contract: {obsolete_contract}"
        );
    }
}

#[test]
fn stepwise_settings_footer_keeps_ui_typography_and_responsive_layout() {
    let script = assets::stepwise_script();

    for contract in [
        "font-size: var(--csw-chrome-font);",
        "grid-template-columns: minmax(0, max-content) minmax(0, 1fr);",
        ".csw-click-mode .csw-metric-action {\n        overflow-wrap: anywhere;\n        white-space: normal;",
        "button.csw-metric-action {",
        "font-family: inherit;\n        font-size: 11px;",
        ".csw-command-deck {\n        align-items: center;\n        display: flex;\n        flex: 0 0 auto;",
        "@container csw-panel (max-width: 360px) {",
        ".csw-runtime-grid {\n          gap: 6px;\n          grid-template-columns: minmax(0, 1fr);",
    ] {
        assert!(
            script.contains(contract),
            "missing responsive settings footer contract: {contract}"
        );
    }

    let metric_button = script
        .split_once("button.csw-metric-action {")
        .expect("metric action button styles should exist")
        .1
        .split_once('}')
        .expect("metric action button styles should be closed")
        .0;
    assert!(!metric_button.contains("font: inherit;"));
}

#[test]
fn stepwise_resize_keeps_the_status_face_as_the_geometry_anchor() {
    let script = assets::stepwise_script();

    for contract in [
        "const resizeDrag = state.resizeDrag;",
        "typeof resizeDrag?.lockedOpensDown === \"boolean\"",
        "function resizePositionFromFace(nextHeight, resize)",
        "x: resize.faceCenterX - resize.chipWidth / 2,",
        "const panelTop = resize.faceCenterY - resize.faceOffsetY;",
        "const faceRect = state.panel?.querySelector(\".csw-head-face\")?.getBoundingClientRect();",
        "faceCenterX,",
        "faceCenterY,",
        "faceOffsetY: faceCenterY - startRect.top,",
        "lockedOpensDown: state.layout.opensDown,",
        "startWidth - dx * 2 : startWidth + dx * 2",
        "const nextHeight = clampPanelHeight(startHeight + dy);",
        "state.position = clampPosition(resizePositionFromFace(nextHeight, resize));",
    ] {
        assert!(
            script.contains(contract),
            "missing status-face resize anchor contract: {contract}"
        );
    }
}

#[test]
fn stepwise_generation_mode_updates_without_rebuilding_the_panel_on_success() {
    let script = assets::stepwise_script();
    let body = script
        .split_once("async function setGenerationMode(value)")
        .expect("generation mode setter")
        .1
        .split_once("// Manager settings are the source of truth")
        .expect("generation mode setter boundary")
        .0;

    assert!(script.contains("function updateGenerationModeControl("));
    assert!(body.contains("updateGenerationModeControl(nextMode, true);"));
    assert!(body.contains("updateGenerationModeControl(nextMode);"));
    assert_eq!(body.matches("renderFloat();").count(), 1);
    assert!(body.contains(
        "state.settingsStatus = payload.error || \"模式保存失败\";\n      renderFloat();"
    ));
}

#[test]
fn stepwise_header_tools_keep_stable_pointer_hit_regions() {
    let script = assets::stepwise_script();

    for contract in [
        ".csw-head-side {",
        "cursor: default;",
        "pointer-events: auto;",
        ".csw-head-side .csw-icon {\n        pointer-events: none;",
        ".csw-head:has(:focus-visible) .csw-head-side .csw-icon {\n        pointer-events: auto;",
        "if (target.closest(\".csw-head-side\")) return true;",
    ] {
        assert!(
            script.contains(contract),
            "missing stable header hit-region contract: {contract}"
        );
    }
}

#[test]
fn stepwise_uses_one_shot_completion_beam_for_ready_suggestions_in_both_shapes() {
    let script = assets::stepwise_script();

    for contract in [
        "state.completionBeam.className = \"csw-completion-beam\";",
        "function clearCompletionBeam()",
        "function triggerCompletionBeam(promptCount)",
        "if (promptCount < 1 || prefersReducedMotion() || !state.popover) return;",
        "state.popover.dataset.completionBeam = \"true\";",
        "if (bridgeStatus === \"ok\") triggerCompletionBeam(prompts.length);",
    ] {
        assert!(
            script.contains(contract),
            "missing completion beam contract: {contract}"
        );
    }
}

#[test]
fn stepwise_uses_eye_bob_only_while_generation_is_pending() {
    let script = assets::stepwise_script();
    let stepwise_expression = script
        .split("function resolveStepwiseExpression")
        .nth(1)
        .unwrap()
        .split("function resolveOutlineExpression")
        .next()
        .unwrap();
    let outline_expression = script
        .split("function resolveOutlineExpression")
        .nth(1)
        .unwrap()
        .split("function usesOutlineExpression")
        .next()
        .unwrap();

    assert!(script.contains("@keyframes csw-face-generate-bob"));
    assert!(script.contains("[data-expression=\"generating\"] .csw-fab-eye"));
    assert!(!script.contains("class=\"csw-thinking-orbs\""));
    assert!(
        stepwise_expression
            .find("state.bridgeStatus === \"pending\"")
            .unwrap()
            < stepwise_expression.find("state.scanBusy").unwrap()
    );
    assert!(
        outline_expression
            .find("state.outlineStatus === \"pending\"")
            .unwrap()
            < outline_expression.find("state.scanBusy").unwrap()
    );
}

#[test]
fn stepwise_material_names_are_semantic_and_migrate_legacy_storage() {
    let script = assets::stepwise_script();

    for contract in [
        "const MATERIAL_KEY = \"codex-stepwise-material-v3\";",
        "const PREVIOUS_MATERIAL_KEY = \"codex-stepwise-material-v2\";",
        "const LEGACY_MATERIAL_KEY = \"codex-stepwise-material-v1\";",
        "const MATERIAL_ORIGIN_KEY = \"codex-stepwise-material-v3-origin\";",
        "const MATERIAL_MIGRATION_KEY = \"codex-stepwise-material-v3-migrated\";",
        "const DEFAULT_MATERIAL = \"frosted\";",
        "function migrateMaterialStorageV3()",
        "storage.set(MATERIAL_KEY, migrated.material);",
        "storage.set(MATERIAL_ORIGIN_KEY, migrated.origin);",
        "storage.set(MATERIAL_MIGRATION_KEY, \"true\");",
        "const CLEAR_FILTER_ID = \"codex-stepwise-clear-distortion\";",
        "const LIQUID_FILTER_ID = \"codex-stepwise-liquid-distortion\";",
        "const CRYSTAL_FILTER_ID = \"codex-stepwise-crystal-distortion\";",
    ] {
        assert!(
            script.contains(contract),
            "missing material contract: {contract}"
        );
    }
    for migration in [
        "glass: \"frosted\"",
        "liquid: \"clear\"",
        "liquid2: \"liquid\"",
        "solid: \"matte\"",
        "opaque: \"matte\"",
    ] {
        assert!(script.contains(migration));
    }
    for obsolete_runtime_name in [
        "LIQUID2_FILTER_ID",
        "createLiquid2Filter",
        ".csw-liquid2-",
        "state.liquid2",
        "data-material=\"glass\"",
        "data-material=\"solid\"",
        "data-material=\"liquid2\"",
    ] {
        assert!(!script.contains(obsolete_runtime_name));
    }
}

#[test]
fn stepwise_materials_use_mode_specific_layers_without_legacy_runtime_paths() {
    let script = assets::stepwise_script();

    for contract in [
        "const MATERIAL_MODES = [\"frosted\", \"clear\", \"liquid\", \"crystal\", \"matte\"];",
        "const DEFAULT_MATERIAL = \"frosted\";",
        "function createClearFilter()",
        "function createLiquidFilter()",
        "function createCrystalFilter()",
        "clearTexture.className = \"csw-clear-texture\";",
        "state.clearDistortion.className = \"csw-clear-distortion\";",
        "state.displacementTexture.className = \"csw-displacement-texture\";",
        "materialLayer.append(state.displacementTexture, state.glass, state.rim);",
        ".csw-popover[data-material=\"clear\"] .csw-clear-texture",
        ".csw-popover[data-material=\"clear\"] .csw-clear-distortion",
        ".csw-popover[data-material=\"liquid\"] .csw-displacement-texture",
        ".csw-popover[data-material=\"crystal\"] .csw-displacement-texture",
        "state.popover?.setAttribute(\"data-material\", mode);",
    ] {
        assert!(
            script.contains(contract),
            "missing material layer contract: {contract}"
        );
    }

    for obsolete_runtime_path in [
        "CodexMaterialMorphicons",
        "createMorph",
        "MATERIAL_MORPHICONS_VERSION",
        "LIQUID2_FILTER_ID",
        ".csw-liquid2-",
    ] {
        assert!(
            !script.contains(obsolete_runtime_path),
            "obsolete material runtime path: {obsolete_runtime_path}"
        );
    }
}

#[test]
fn stepwise_shows_layered_active_pane_feedback() {
    let script = assets::stepwise_script();

    for contract in [
        "class=\"csw-status-stage\"",
        "class=\"csw-source-track\"",
        "function statusStageHtml()",
        "function sourceTrackHtml(",
        "function paneCueForTrack(",
        "function animateSourceCue(",
        "function cancelSourceCueAnimation(",
        "cancelAnimationFrame(state.sourceCueAnimation);",
        "state.sourceCueAnimation = requestAnimationFrame(tick);",
        "prefersReducedMotion()",
    ] {
        assert!(
            script.contains(contract),
            "missing pane feedback contract: {contract}"
        );
    }
    assert!(!script.contains("function flashActivePaneHighlight("));
    assert!(!script.contains("function panelStatusText("));
}

#[test]
fn stepwise_settings_reflow_uses_container_queries() {
    let script = assets::stepwise_script();

    assert!(script.contains("container-name: csw-panel;"));
    assert!(script.contains("container-type: inline-size;"));
    assert!(script.contains("@container csw-panel"));
    assert!(script.contains("overflow-y: auto;"));
    assert!(script.contains("grid-template-columns: minmax(max-content, 1fr) auto;"));
    assert!(script.contains("grid-template-columns: minmax(0, max-content) minmax(0, 1fr);"));
    assert!(script.contains("grid-template-columns: minmax(0, 1fr);"));
    assert!(script.contains("grid-column: 1 / -1;"));
}

#[test]
fn stepwise_supports_panel_drag_eye_tracking_outline_and_compact_progress() {
    let script = assets::stepwise_script();

    for contract in [
        "const MARK_ATTR = \"data-codex-stepwise-outline-id\";",
        "function outlineBuild(",
        "function outlineMarkItems(",
        "function outlineJumpTo(",
        "function refreshOutline(",
        "state.activeTab = \"outline\";",
        "data-view=\"settings\"",
        "function viewTabHtml(view)",
        "data-view=\"${view}\"",
        "isNext ? \"next\" : \"outline\"",
        "data-reorderable=\"true\"",
        "function installViewTabReorder()",
        "function persistViewOrder(order)",
        "syncViewTabSelection(state.activeTab, true);",
        ".csw-popover[data-open=\"true\"][data-morphing=\"false\"] .csw-view-tabs .csw-icon {",
        "pointer-events: auto;",
        "const VIEW_ORDER_KEY = \"codex-stepwise-view-order-v1\";",
        "dataset.codexStepwiseStyleVersion === SCRIPT_VERSION",
        "style.dataset.codexStepwiseStyleVersion = SCRIPT_VERSION;",
        "const VIEW_SLIDE_MS = 240;",
        "const VIEW_INDICATOR_MS = 220;",
        "function installPanelDrag(",
        "beginDrag(event, \"panel\")",
        "function installEyeTracking(",
        "window.addEventListener(\"pointermove\", onPointerMove, { passive: true });",
        "state.dragCleanup?.();",
        "state.eyeCleanup?.();",
        "function bridgeErrorPresentation(",
        "class=\"csw-empty\"",
        "class=\"csw-progress-ring\"",
    ] {
        assert!(
            script.contains(contract),
            "missing interaction contract: {contract}"
        );
    }
    assert!(!script.contains("const OUTLINE_API_KEY = \"__codexAnswerOutline\";"));
    assert!(!script.contains("csw-skeleton"));
    assert!(!script.contains(".csw-row-index"));
}

#[test]
fn stepwise_outline_jump_uses_direction_aware_bounded_scroll() {
    let script = assets::stepwise_script();

    for contract in [
        "const OUTLINE_TARGET_TOP_OFFSET = 28;",
        "const OUTLINE_SCROLL_SETTLE_MS = 720;",
        "const OUTLINE_SCROLL_RECHECK_MS = 140;",
        "function outlineIsDocumentScroller(container)",
        "function outlineScrollBounds(container)",
        "style.flexDirection === \"column-reverse\" || container.scrollTop < -1",
        "? { min: -maxDistance, max: 0 }",
        ": { min: 0, max: maxDistance }",
        "function outlineTargetScrollTop(element, container)",
        "const safeTop = Math.max(0, contentSafeBounds().top - PANEL_SAFE_MARGIN);",
        "return Math.max(safeTop, container.getBoundingClientRect().top);",
        "function outlineScrollScale(container)",
        "const deltaInScrollSpace = delta / outlineScrollScale(container);",
        "const targetViewportTop = outlineScrollViewportTop(container) + OUTLINE_TARGET_TOP_OFFSET;",
        "return clamp(container.scrollTop + deltaInScrollSpace, bounds.min, bounds.max);",
        "function outlineScheduleScrollSettle(element, container)",
        "container.addEventListener(\"scrollend\", settle, { once: true });",
        "container.addEventListener(\"wheel\", cancel, { once: true, passive: true });",
        "container.addEventListener(\"pointerdown\", cancel, { once: true, passive: true });",
        "settleTimer = window.setTimeout(settle, OUTLINE_SCROLL_SETTLE_MS);",
        "recheckTimer = window.setTimeout(() => {",
        "}, OUTLINE_SCROLL_RECHECK_MS);",
        "if (Math.abs(container.scrollTop - targetTop) > 1) container.scrollTop = targetTop;",
        "container.scrollTo({ top: targetTop, behavior: \"smooth\" });",
    ] {
        assert!(
            script.contains(contract),
            "missing direction-aware outline scroll contract: {contract}"
        );
    }

    let jump = script
        .split_once("function outlineJumpTo(id) {")
        .expect("outline jump function should exist")
        .1
        .split_once("function outlineBuild(")
        .expect("outline build function should follow jump logic")
        .0;
    assert!(jump.contains("outlineScrollToElement(element);"));
    assert!(!jump.contains("scrollIntoView"));
    assert!(!jump.contains("scrollMarginTop"));
    assert!(!jump.contains("requestAnimationFrame"));
    assert!(!jump.contains("delta * direction"));
}

#[test]
fn stepwise_outline_adds_turn_start_and_end_navigation_without_changing_headings() {
    let script = assets::stepwise_script();

    for contract in [
        "data-outline-anchor=\"start\"",
        "data-outline-anchor=\"end\"",
        "title=\"本轮开头\"",
        "title=\"本轮结尾\"",
        "aria-label=\"定位到本轮开头\"",
        "aria-label=\"定位到本轮结尾\"",
        "function outlineJumpToAnchor(anchor)",
        "return labeledMessageContainer(turn, \"user\") || turn;",
        "outlineScrollToElement(startElement);",
        "return outlineScrollToEnd(message);",
        "const targetTop = outlineScrollBounds(container).max;",
        "state.panel.querySelectorAll(\"[data-outline-anchor]\")",
        "outlineJumpToAnchor(button.dataset.outlineAnchor)",
        ".csw-outline-view {",
        ".csw-outline-toolbar {",
        ".csw-outline-nav-button {",
        ".csw-outline-nav-button svg {",
        "align-content: start;",
        "flex: 0 0 auto;",
        "grid-auto-rows: max-content;",
        "min-height: max-content;",
        "margin-top: auto;",
        "opacity: 0;",
        "pointer-events: none;",
        ".csw-popover[data-open=\"true\"]:hover .csw-outline-toolbar,",
        ".csw-popover[data-open=\"true\"]:focus-within .csw-outline-toolbar {",
        "@media (hover: none), (pointer: coarse) {",
        "position: sticky;",
        "bottom: 0;",
        ".csw-outline-row[data-outline-id] {",
        "grid-template-columns: max-content minmax(0, 1fr);",
        "min-height: calc(var(--csw-item-font) * 1.35 + 16px);",
        "padding-left: calc(12px + var(--csw-outline-indent, 0px) + var(--csw-outline-hanging-indent, 0px));",
        ".csw-outline-row[data-numbered=\"false\"] .csw-outline-prefix",
        "display: none;",
        "align-self: center;",
        "line-height: 1.35;",
        "<span class=\"csw-outline-heading-marker\" aria-hidden=\"true\"></span>",
        ".csw-outline-heading-marker::before {",
        "display: none;",
        ".csw-outline-prefix {",
        "font-variant-numeric: tabular-nums;",
        ".csw-outline-label {",
        "data-numbered=\"${numberPrefix ? \"true\" : \"false\"}\"",
        "aria-label=\"${escapeAttr(item.text)}\"",
        "<span class=\"csw-outline-prefix\" aria-hidden=\"true\">",
        "<span class=\"csw-outline-label\">",
    ] {
        assert!(
            script.contains(contract),
            "missing outline turn navigation contract: {contract}"
        );
    }

    let outline_html = script
        .split_once("function outlineHtml() {")
        .expect("outline html function should exist")
        .1
        .split_once("function attachOutlineEvents()")
        .expect("outline events should follow outline html")
        .0;
    assert!(outline_html.contains("state.outlineItems.map((item) =>"));
    assert!(outline_html.contains("const numberPrefix = item.numberPrefix || \"\";"));
    assert!(outline_html.contains("const labelText = item.labelText || item.text;"));
    assert!(outline_html.contains("class=\"csw-outline-toolbar\""));
    assert!(outline_html.contains("class=\"csw-outline-nav-button\""));
    assert!(!script.contains("csw-outline-nav-row"));
    assert!(!script.contains("csw-outline-nav-icon"));
    assert!(!outline_html.contains("<span class=\"csw-outline-text\">本轮开头</span>"));
    assert!(!outline_html.contains("<span class=\"csw-outline-text\">本轮结尾</span>"));
    assert!(!outline_html.contains("state.outlineItems.unshift"));
    assert!(!outline_html.contains("state.outlineItems.push"));
    assert!(!script.contains("margin-left: var(--csw-outline-indent, 0px);"));
}

#[test]
fn stepwise_outline_aligns_matching_numbering_patterns_without_overriding_raw_levels() {
    let script = assets::stepwise_script();

    assert!(script.contains("function outlineHeadingNumbering(text)"));
    assert!(script.contains("return { prefix: match[1], title: match[2], pattern: key };"));
    assert!(script.contains("const numbering = outlineHeadingNumbering(displayText);"));
    assert!(script.contains("const numberedLevels = new Map();"));
    assert!(script.contains("item.displayLevel = numberedLevels.get(item.numberingPattern);"));
    assert!(!script.contains("outlineIsTopLevelNumberedHeading"));
    let strong_branch = script
        .split_once("if (node.matches(\"strong,b\")) {")
        .expect("strong heading branch should exist")
        .1
        .split_once("const rect = node.getBoundingClientRect();")
        .expect("generic pseudo-heading branch should follow strong headings")
        .0;
    assert!(strong_branch.contains("level: 3,"));
    assert!(strong_branch.contains("numberingPattern: numbering.pattern,"));
    assert!(strong_branch.contains("numberPrefix: numbering.prefix,"));
    assert!(strong_branch.contains("labelText: numbering.title,"));
}

#[test]
fn stepwise_preserves_scroll_when_same_view_rerenders() {
    let script = assets::stepwise_script();

    assert!(script.contains("function captureViewScroll("));
    assert!(script.contains("body.dataset.viewBody !== state.activeTab"));
    assert!(script.contains("function viewScrollTargets("));
    assert!(script.contains("body.querySelector(\".csw-prompt-preview-scroll\")"));
    assert!(script.contains("function restoreViewScroll("));
    assert!(script.contains("snapshot.view !== state.activeTab"));
    assert!(script.contains("body.scrollHeight - body.clientHeight"));
    assert!(script.contains("body.scrollTop = clamp(snapshot.top, 0, maxTop)"));
    assert!(script.contains("preview.dataset.previewIndex !== snapshot.preview.index"));
    assert!(script.contains("prompt !== snapshot.preview.prompt"));
    assert!(
        script.contains("previewScroll.scrollTop = clamp(snapshot.preview.top, 0, previewMaxTop)")
    );
    assert!(script.contains("const viewScroll = captureViewScroll();"));
    assert!(script.contains("restoreViewScroll(viewScroll);"));
}

#[test]
fn stepwise_tracks_content_overflow_without_fading_settings() {
    let script = assets::stepwise_script();

    for contract in [
        "function syncContentFade()",
        "function installContentFadeTracking()",
        "state.activeTab !== \"settings\"",
        "popover.dataset.contentFade = String(overflowing && !atEnd);",
        "target.addEventListener(\"scroll\", onScroll, { passive: true })",
        "new window.ResizeObserver(onScroll)",
        "resizeObserver?.disconnect();",
        "state.contentFadeCleanup?.();",
    ] {
        assert!(
            script.contains(contract),
            "missing content fade contract: {contract}"
        );
    }
    assert!(!script.contains(
        ".csw-popover[data-content-fade=\"true\"] .csw-body[data-view-body=\"settings\"]"
    ));
}

#[test]
fn stepwise_previews_prompt_after_hover_or_focus() {
    let script = assets::stepwise_script();

    for contract in [
        "data-label-only=\"${state.labelOnly}\"",
        "class=\"csw-prompt-preview\"",
        "class=\"csw-prompt-preview-scroll\"",
        "class=\"csw-prompt-preview-content\"",
        ".csw-prompt-preview::before {",
        ".csw-popover[data-material=\"matte\"] .csw-prompt-preview::before {",
        "button.addEventListener(\"pointerenter\", () => schedulePromptPreview(button));",
        "button.addEventListener(\"pointerleave\", cancelScheduledPromptPreview);",
        "button.addEventListener(\"focus\", () => showPromptPreview(button, true));",
        "function schedulePromptPreview(button)",
        "function cancelScheduledPromptPreview()",
        "function showPromptPreview(button, immediate = false)",
        "if (body) body.textContent = item.prompt;",
        "if (scroll) scroll.scrollTop = 0;",
        "if (preview.isConnected) syncContentFade();",
    ] {
        assert!(
            script.contains(contract),
            "missing prompt preview contract: {contract}"
        );
    }
    assert!(!script.contains(
        ".csw-popover[data-material=\"matte\"] .csw-prompt-preview::before {
        display: none;"
    ));
    assert!(!script.contains("function expandPromptRow(button)"));
    assert!(!script.contains("data-prompt-expanded"));
}

#[test]
fn stepwise_keeps_context_stable_during_passive_scrolling() {
    let script = assets::stepwise_script();

    assert!(script.contains("pinThreadFromTarget(event.target, \"pointer\")"));
    assert!(script.contains("pinThreadFromTarget(event.target, \"focus\")"));
    assert!(!script.contains("pinThreadFromTarget(event.target, \"scroll\")"));
    assert!(!script.contains("document.addEventListener(\"scroll\", state.scrollHandler, true);"));
    assert!(script.contains(
        "const CONVERSATION_TURN_SELECTOR = \"div.contents[data-content-search-turn-key]\";"
    ));
    assert!(script.contains("function conversationTurns()"));
    assert!(script.contains("latestTurnAnchor: null,"));
    assert!(script.contains("function latestConversationTurnByKey(turns)"));
    assert!(script.contains("function nextLatestTurnAnchor(previous, turns, sessionId)"));
    assert!(
        script.contains(
            "const sameSession = Boolean(sessionId) && previous?.sessionId === sessionId;"
        )
    );
    assert!(script.contains(
        "if (sameSession && compareConversationTurnKeys(mounted.turnKey, previous.turnKey) < 0) return previous;"
    ));
    assert!(script.contains("sessionId,"));
    assert!(script.contains("data-above-composer-conversation-id"));
    assert!(script.contains("data-response-annotation-conversation"));
    assert!(script.contains("const tabId = current.getAttribute?.(\"data-tab-id\");"));
    let marker_priority = script
        .find("const conversationMarkers = [")
        .expect("conversation markers should exist");
    let tab_fallback = script
        .find("// Side chats do not expose the main conversation marker; their tab ID is stable.")
        .expect("side-chat tab fallback should exist");
    assert!(marker_priority < tab_fallback);
    assert!(
        script.contains("return assistantMessageFromTurnAnchor(updateLatestTurnAnchor(turns));")
    );
    assert!(!script.contains("if (turns.length) return turns.at(-1)?.assistantMessage || null;"));
    assert!(script.contains("if (message?.turnKey) return `turn:${message.turnKey}`;"));
    assert!(script.contains("const snapshotUserText = normalizeText(message?.userText || \"\");"));
    assert!(script.contains("const userText = findPreviousUserText(message);"));
    assert!(!script.contains(
        "return Array.from(root.querySelectorAll(selectors))\n      .filter(visibleElement)"
    ));
}

#[test]
fn stepwise_keeps_latest_turn_anchor_when_virtualized_history_mounts() {
    let script = assets::stepwise_script();
    let helper_start = script
        .find("function compareConversationTurnKeys(")
        .expect("turn anchor helpers should exist");
    let helper_end = script[helper_start..]
        .find("function updateLatestTurnAnchor(")
        .expect("turn anchor runtime wrapper should exist")
        + helper_start;
    let helpers = &script[helper_start..helper_end];

    let temp = tempfile::tempdir().expect("temp dir should be created");
    let harness_path = temp.path().join("stepwise-turn-anchor.cjs");
    let mut harness = std::fs::File::create(&harness_path).expect("harness should be created");
    writeln!(
        harness,
        "const vm = require('node:vm');\nconst source = {};",
        serde_json::to_string(helpers).expect("helper source should serialize")
    )
    .expect("helper source should be written");
    harness
        .write_all(
            br#"
const context = {};
vm.runInNewContext(`${source}\nthis.api = { nextLatestTurnAnchor, assistantMessageFromTurnAnchor };`, context);
const { nextLatestTurnAnchor, assistantMessageFromTurnAnchor } = context.api;

const turn = (turnKey, userText, assistantText) => ({
  turnKey,
  userText,
  node: `turn:${turnKey}`,
  assistantMessage: assistantText == null ? null : {
    node: `assistant:${turnKey}`,
    role: "assistant",
    text: assistantText,
    turnKey,
  },
});

let anchor = null;
let activeKey = "";
let requests = 0;
const observe = (sessionId, turns) => {
  anchor = nextLatestTurnAnchor(anchor, turns, sessionId);
  const message = assistantMessageFromTurnAnchor(anchor);
  const key = message ? `${message.userText}\n${message.text}` : "";
  if (key && key !== activeKey) {
    activeKey = key;
    requests += 1;
  }
  return {
    anchor: anchor?.turnKey || null,
    message: message?.text || null,
    userText: message?.userText || null,
    requests,
  };
};

const a = "019fe7ac-d560-79e1-b23f-fb6efc941e96";
const b = "019fe7ab-d560-79e1-b23f-fb6efc941e96";
const c = "019fe7ad-d560-79e1-b23f-fb6efc941e96";
const d = "019fe7ae-d560-79e1-b23f-fb6efc941e96";
const result = {
  afterA: observe("session-a", [turn(a, "A user", "A assistant answer")]),
  afterHistoryB: observe("session-a", [turn(b, "B user", "B historical answer")]),
  afterC: observe("session-a", [turn(c, "C user", "C assistant answer")]),
  afterDStarts: observe("session-a", [turn(d, "D user", null)]),
  afterDCompletes: observe("session-a", [turn(d, "D user", "D assistant answer")]),
  afterDTransientRemount: observe("session-a", [turn(d, "D user", null)]),
  afterSessionB: observe("session-b", [turn(b, "B user", "B session answer")]),
};
process.stdout.write(JSON.stringify(result));
"#,
        )
        .expect("harness should be written");
    drop(harness);

    let output = Command::new("node")
        .arg(&harness_path)
        .output()
        .expect("node should run turn anchor harness");
    assert!(
        output.status.success(),
        "turn anchor harness failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("harness stdout should be JSON");

    assert_eq!(
        result["afterA"]["anchor"],
        "019fe7ac-d560-79e1-b23f-fb6efc941e96"
    );
    assert_eq!(result["afterA"]["requests"], 1);
    assert_eq!(result["afterHistoryB"], result["afterA"]);
    assert_eq!(
        result["afterC"]["anchor"],
        "019fe7ad-d560-79e1-b23f-fb6efc941e96"
    );
    assert_eq!(result["afterC"]["message"], "C assistant answer");
    assert_eq!(result["afterC"]["userText"], "C user");
    assert_eq!(result["afterC"]["requests"], 2);
    assert_eq!(
        result["afterDStarts"]["anchor"],
        "019fe7ae-d560-79e1-b23f-fb6efc941e96"
    );
    assert_eq!(result["afterDStarts"]["message"], serde_json::Value::Null);
    assert_eq!(result["afterDStarts"]["requests"], 2);
    assert_eq!(result["afterDCompletes"]["message"], "D assistant answer");
    assert_eq!(result["afterDCompletes"]["userText"], "D user");
    assert_eq!(result["afterDCompletes"]["requests"], 3);
    assert_eq!(result["afterDTransientRemount"], result["afterDCompletes"]);
    assert_eq!(
        result["afterSessionB"]["anchor"],
        "019fe7ab-d560-79e1-b23f-fb6efc941e96"
    );
    assert_eq!(result["afterSessionB"]["message"], "B session answer");
    assert_eq!(result["afterSessionB"]["requests"], 4);
}

#[test]
fn stepwise_sends_the_latest_turn_user_and_assistant_text() {
    let script = assets::stepwise_script();

    assert!(script.contains("function labeledMessageContainer(turn, role)"));
    assert!(script.contains("function labeledMessageText(container)"));
    assert!(script.contains("const turnUserText = conversationTurn(turn)?.userText || \"\";"));
    assert!(script.contains("lastUserMessage: userText,"));
    assert!(script.contains("lastAssistantMessage: assistantText,"));
}

#[test]
fn stepwise_prompt_selection_keeps_the_panel_open() {
    let script = assets::stepwise_script();
    let start = script
        .find("function selectPrompt(button, submit)")
        .unwrap();
    let end = script[start..]
        .find("function settingsModelLabel(")
        .unwrap()
        + start;
    let select_prompt = &script[start..end];

    assert!(select_prompt.contains("fillComposer(item.prompt, submit);"));
    assert!(!select_prompt.contains("setOpen(false)"));
    assert!(!script.contains("PROMPT_FILL_CLOSE_MS"));
    assert!(!script.contains("promptCloseTimer"));
}

#[test]
fn stepwise_does_not_rebuild_stable_empty_states() {
    let script = assets::stepwise_script();

    assert!(script.contains("if (state.lastScanStatus === key) return false;"));
    assert!(script.contains("pushDiagnostic(`scan:${status}`, details);\n    return true;"));
    assert!(
        script
            .matches("const statusChanged = setScanStatus(")
            .count()
            >= 2
    );
    assert!(script.matches("if (statusChanged) renderFloat();").count() >= 2);
}

#[test]
fn injection_script_defers_backend_mapped_toggles_until_settings_load() {
    let script = assets::injection_script(57321);

    assert!(script.contains("const codexPlusBackendMappedSettings = new Set"));
    assert!(
        script
            .contains("codexPlusBackendMappedSettings.has(key) && !codexPlusBackendSettingsLoaded")
    );
    assert!(script.contains("button.dataset.pending = String(waitsForBackend)"));
    assert!(script.contains(
        "button.disabled = waitsForBackend || button.dataset.relayUnneeded === \"true\""
    ));
    assert!(script.contains("toggle.disabled || toggle.dataset.pending === \"true\""));
}

#[test]
fn injection_script_ignores_stale_backend_settings_responses() {
    let script = assets::injection_script(57321);

    assert!(script.contains("let codexPlusBackendSettingsSeq = 0"));
    assert!(script.contains("const seq = codexPlusBackendSettingsSeq"));
    assert!(script.contains("if (seq !== codexPlusBackendSettingsSeq)"));
    assert!(script.contains("const seq = ++codexPlusBackendSettingsSeq"));
    assert!(script.contains("if (isolated && seq === codexPlusBackendSettingsSeq)"));
}

#[test]
fn injection_script_controls_plugin_patch_with_enhancement_settings() {
    let script = assets::injection_script(57321);

    assert!(script.contains("function codexPluginMarketplacePatchEnabled()"));
    assert!(script.contains(
        "return codexPlusBackendSettingsLoaded && !!codexPlusSettings().pluginMarketplaceUnlock"
    ));
    assert!(script.contains("if (!codexPluginMarketplacePatchEnabled()) return"));
    assert!(!script.contains("pluginPatchDisabledInRelayMode"));
    assert!(!script.contains("codexMenuLocalizationScopeSelector()"));
}

#[test]
fn injection_script_omits_plugin_auto_expand() {
    let script = assets::injection_script(57321);

    assert!(!script.contains("schedulePluginAutoExpand"));
    assert!(!script.contains("pluginAutoExpand"));
    assert!(!script.contains("codexPluginAutoExpand"));
    assert!(!script.contains("plugin_auto_expand"));
}

#[test]
fn injection_script_defines_version_gated_plugin_unlock_strategy() {
    let script = assets::injection_script(57321);

    assert!(script.contains("codexPluginLegacyEntryUnlockBeforeVersion = \"26.601.2237\""));
    assert!(script.contains("function parseCodexVersionParts(version)"));
    assert!(script.contains("function compareCodexVersions(left, right)"));
    assert!(script.contains("function codexPluginUnlockStrategy()"));
    assert!(script.contains("const comparison = compareCodexVersions(version, codexPluginLegacyEntryUnlockBeforeVersion)"));
    assert!(script.contains("return comparison < 0 ? \"legacy\" : \"modern\""));
}

#[test]
fn injection_script_gates_legacy_and_modern_plugin_unlock_by_codex_version() {
    let script = assets::injection_script(57321);

    assert!(script.contains("const pluginUnlockStrategy = codexPluginUnlockStrategy()"));
    assert!(script.contains("if ((pluginUnlockStrategy === \"modern\" || pluginUnlockStrategy === \"unknown\") && settings.pluginMarketplaceUnlock)"));
    assert!(script.contains("plugin_unlock_strategy_selected"));
    assert!(script.contains("window.__codexPluginUnlockStrategyLogged"));
}

#[test]
fn injection_script_removes_legacy_plugin_sidebar_entry_unlock() {
    let script = assets::injection_script(57321);

    assert!(!script.contains("pluginEntryUnlock"));
    assert!(!script.contains("codexAppPluginEntryUnlock"));
    assert!(!script.contains("function spoofChatGPTAuthMethod(element)"));
    assert!(!script.contains("auth.setAuthMethod(\"chatgpt\")"));
    assert!(!script.contains("function pluginEntryButton()"));
    assert!(!script.contains("function enablePluginEntry()"));
    assert!(!script.contains("插件 - 已解锁"));
    assert!(!script.contains("Plugins - Unlocked"));
}

#[test]
fn injection_script_keeps_plugin_marketplace_unlock_separate_from_entry_unlock() {
    let script = assets::injection_script(57321);

    assert!(script.contains("pluginMarketplaceUnlock: true"));
    assert!(script.contains("pluginMarketplaceUnlock: \"codexAppPluginMarketplaceUnlock\""));
    assert!(script.contains("if (!codexPluginMarketplacePatchEnabled()) return"));
    assert!(script.contains("installPluginBuildFlavorFilterPatch"));
    assert!(script.contains("installPluginMarketplaceRequestPatch"));
}

#[test]
fn injection_script_does_not_unlock_disabled_plugin_install_buttons() {
    let script = assets::injection_script(57321);

    assert!(script.contains("button[aria-disabled=\"true\"]"));
    assert!(script.contains("[role=\"button\"][data-disabled]"));
    assert!(!script.contains("installButtonUnlockNodes"));
    assert!(!script.contains("patchReactDisabledProps"));
    assert!(!script.contains("props[\"data-disabled\"] = undefined"));
    assert!(!script.contains("button.querySelectorAll?.(\"button, [role='button'], [disabled], [aria-disabled], [data-disabled]"));
    assert!(!script.contains("button.dataset.codexForceInstallUnlocked"));
}

#[test]
fn injection_script_keeps_bundled_marketplace_name_for_default_filter() {
    let script = assets::injection_script(57321);

    assert!(script.contains("codexPluginMarketplaceUnlockVersion = \"17\""));
    assert!(!script.contains("function pluginMarketplaceAliasForName"));
    assert!(
        !script.contains("if (name === \"openai-bundled\") return \"codex-plus-openai-bundled\"")
    );
    assert!(script.contains("if (name === \"openai-bundled\") return \"OpenAI插件1(Codex++)\""));
}

#[test]
fn injection_script_does_not_bypass_plugin_marketplace_search_filters() {
    let script = assets::injection_script(57321);

    assert!(script.contains("codexPluginMarketplaceUnlockVersion = \"17\""));
    assert!(script.contains("codexPluginFilterSourceCache = new WeakMap()"));
    assert!(script.contains("function codexPluginFilterCallbackSource(callback)"));
    assert!(script.contains("isCodexPluginBuildFlavorFilter"));
    // 过滤器识别已从字面量匹配改为结构正则（Codex 每版都会重命名压缩标识符，
    // 写死字面量会在发版后静默失效）。断言正则本体仍在，并守住两个真实反例。
    assert!(script.contains("codexPluginBuildFlavorFilterSourcePattern"));
    assert!(script.contains("codexPluginHiddenFilterSourcePattern"));
    assert!(script.contains("codexPluginFeaturedFilterSourcePattern"));
    assert!(!script.contains("source.includes(\"!u(e.marketplaceName)||e.marketplaceName===r\")"));
    assert!(!script.contains("if (!source.includes(\"marketplaceName\")) return false"));
    assert!(!script.contains("if (!source.includes(\"name\")) return false"));
}

#[test]
fn injection_script_expands_api_key_plugin_marketplace_requests() {
    let script = assets::injection_script(57321);

    assert!(script.contains("codexPluginMarketplaceUnlockVersion = \"17\""));
    assert!(script.contains("installPluginMarketplaceRequestPatch"));
    assert!(script.contains("installPluginMarketplaceBridgePatch"));
    assert!(script.contains("installPluginBuildFlavorFilterPatch"));
    assert!(script.contains("Array.prototype.filter"));
    assert!(script.contains("codexPluginBuildFlavorFilterPatch"));
    assert!(script.contains("isCodexPluginBuildFlavorFilter"));
    assert!(script.contains("!filtered.includes(plugin) : !callback(plugin)"));
    assert!(script.contains("isCodexPluginMarketplaceHiddenFilter"));
    assert!(script.contains("!filtered.includes(marketplace) : !callback(marketplace)"));
    assert!(script.contains("plugin_marketplace_hidden_filter_bypassed"));
    assert!(script.contains("method === \"list-plugins\""));
    assert!(script.contains("method === \"vscode://codex/list-plugins\""));
    assert!(script.contains("message.type === \"fetch\""));
    assert!(script.contains("data?.type === \"fetch-response\""));
    assert!(script.contains("__codexPluginMarketplaceFetchRequestIds"));
    assert!(script.contains("__codexPluginMarketplaceFetchRequestProfiles"));
    assert!(script.contains("__codexPluginMarketplaceRequestProfiles"));
    assert!(script.contains("pluginMarketplaceRequestProfile"));
    assert!(script.contains("remoteOnlyPluginMarketplaceFallbackResult"));
    assert!(script.contains("let nextKinds = Array.isArray(next.marketplaceKinds)"));
    assert!(script.contains("if (!nextKinds.includes(\"local\")) nextKinds.push(\"local\")"));
    assert!(script.contains("if (!nextKinds.includes(\"vertical\")) nextKinds.push(\"vertical\")"));
    assert!(script.contains("next.marketplaceKinds = Array.from(new Set(nextKinds))"));
    assert!(script.contains("codexPluginBroadCatalogKindsFromVersion = \"26.803.0\""));
    assert!(script.contains("broadCatalogPreserved: true"));
    assert!(script.contains("patchPluginMarketplaceResult"));
    assert!(!script.contains("__CODEX_PLUS_PLUGIN_MARKETPLACES__"));
    assert!(!script.contains("mergeLocalPluginMarketplaces"));
    assert!(!script.contains("plugin_marketplace_local_merged"));
    assert!(script.contains("plugin_marketplace_remote_auth_fallback"));
    assert!(!script.contains("normalizeLocalPluginMarketplacePlugin"));
    assert!(script.contains("restorePluginMarketplaceName"));
    assert!(script.contains(
        "next.remoteMarketplaceName = restorePluginMarketplaceName(next.remoteMarketplaceName)"
    ));
    assert!(!script.contains("marketplace.name = alias"));
    assert!(script.contains("if (name === \"openai-curated\") return \"OpenAI插件2(Codex++)\""));
    assert!(
        script.contains("if (name === \"openai-primary-runtime\") return \"OpenAI插件3(Codex++)\"")
    );
    assert!(script.contains("restored === \"openai-api-curated\""));
    assert!(script.contains("restored === \"openai-curated-remote\""));
    // 既有原生配置的显示名兼容同时认新旧名称，不再注入或注册本地插件包。
    assert!(script.contains(
        "if (name === \"codex-plus-curated\" || name === \"openai-curated-remote\") return \"OpenAI插件5(Codex++)\""
    ));
    assert!(script.contains(
        "if (name === \"codex-plus-openai-curated-remote\") return \"openai-curated-remote\""
    ));
    assert!(script.contains("OpenAI插件1(Codex++)"));
    assert!(script.contains("OpenAI插件2(Codex++)"));
    assert!(script.contains("OpenAI插件3(Codex++)"));
    assert!(script.contains("method === \"install-plugin\""));
    assert!(script.contains("plugin_marketplace_response_expanded"));
    assert!(script.contains("plugin_build_flavor_filter_bypassed"));
    assert!(script.contains("plugin_install_request_debug"));
    assert!(script.contains("plugin_install_request_failed"));
    assert!(!script.contains("marketplace.path ="));
    assert!(!script.contains("codexPluginMarketplacePathAliasForName"));
    assert!(!script.contains("spoofAnyCodexAuthContext"));
}

#[test]
fn injection_script_preserves_vertical_marketplace_kind_for_official_plugins() {
    let script = assets::injection_script(57321);

    assert!(script.contains("plugin_marketplace_request_expanded"));
    assert!(script.contains("if (!nextKinds.includes(\"vertical\")) nextKinds.push(\"vertical\")"));
    assert!(!script.contains("codexPluginAllowedMarketplaceKinds"));
    assert!(!script.contains("codexPluginExpandedMarketplaceKinds"));
    assert!(!script.contains("delete next.marketplaceKinds"));
}

#[test]
fn injection_script_logs_marketplace_grouping_diagnostics() {
    let script = assets::injection_script(57321);

    assert!(script.contains("plugin_marketplace_response_debug"));
    assert!(script.contains("marketplaces: result.marketplaces.map"));
    assert!(script.contains("pluginMarketplaceCounts"));
    assert!(script.contains("remoteMarketplaceName"));
}

#[test]
fn injection_script_recovers_plugin_search_from_remote_auth_errors() {
    let cases = run_plugin_marketplace_search_contract_harness();

    assert_eq!(cases["ordinaryBuildMatched"], false);
    assert_eq!(cases["ordinaryHiddenMatched"], false);
    assert_eq!(cases["ordinaryFunctionToStringCalls"], 0);
    assert_eq!(cases["buildFlavorMatched"], true);
    assert_eq!(cases["buildFlavorMatchedAgain"], true);
    assert_eq!(cases["cachedFunctionToStringCalls"], 1);
    assert_eq!(cases["initialKinds"], json!(["local", "vertical"]));
    assert_eq!(cases["latestBroadOmittedHasKinds"], false);
    assert_eq!(cases["latestBroadOmittedKinds"], serde_json::Value::Null);
    assert_eq!(cases["latestBroadNullHasKinds"], true);
    assert_eq!(cases["latestBroadNullKinds"], serde_json::Value::Null);
    assert_eq!(cases["latestExplicitKinds"], json!(["local", "vertical"]));
    assert_eq!(cases["searchKinds"], json!(["created-by-me-remote"]));
    assert_eq!(cases["searchCwds"], serde_json::Value::Null);
    assert_eq!(cases["searchRemoteOnly"], true);
    assert_eq!(cases["responsePatched"], true);
    assert_eq!(cases["responseHasError"], false);
    assert_eq!(cases["fallbackMarketplaceNames"], json!([]));
    assert_eq!(cases["fallbackPluginNames"], json!([]));
    assert_eq!(cases["fallbackFeaturedPluginIds"], json!([]));
    assert_eq!(cases["fallbackMarketplaceLoadErrors"], json!([]));
    assert_eq!(cases["remoteUnavailable"], true);
    assert_eq!(cases["subsequentKinds"], json!(["created-by-me-remote"]));
    assert_eq!(cases["subsequentCwds"], serde_json::Value::Null);
    assert_eq!(
        cases["generalAfterFallbackKinds"],
        json!(["local", "vertical"])
    );
    assert_eq!(
        cases["latestBroadAfterFallbackKinds"],
        json!(["local", "vertical"])
    );
    assert_eq!(cases["generalAfterFallbackCwds"], json!(["C:/workspace"]));
    assert_eq!(cases["localFallbackMarketplaceNames"], json!([]));
    assert_eq!(cases["localFallbackPluginNames"], json!([]));
    assert_eq!(cases["chatGptKinds"], json!(["created-by-me-remote"]));
    assert_eq!(cases["unrelatedErrorMatched"], false);
}

fn run_plugin_marketplace_search_contract_harness() -> serde_json::Value {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let script_path = temp.path().join("renderer-inject.js");
    let harness_path = temp.path().join("plugin-marketplace-harness.cjs");
    std::fs::write(&script_path, assets::injection_script(57321))
        .expect("injection script should be written");
    let mut harness = std::fs::File::create(&harness_path).expect("harness should be created");
    write!(
        harness,
        r#"
const scriptPath = {script_path};
const store = new Map();
function node() {{
  return {{
    appendChild() {{}}, prepend() {{}}, remove() {{}}, setAttribute() {{}}, removeAttribute() {{}}, toggleAttribute() {{}},
    addEventListener() {{}}, querySelector() {{ return null; }}, querySelectorAll() {{ return []; }},
    closest() {{ return null; }},
    classList: {{ add() {{}}, remove() {{}}, toggle() {{}}, contains() {{ return false; }} }},
    dataset: {{}}, style: {{}}, children: [], isConnected: true, textContent: "", innerHTML: "",
  }};
}}
globalThis.window = globalThis;
window.__CODEX_PLUS_TEST_PLUGIN_MARKETPLACE__ = true;
window.addEventListener = () => {{}};
window.removeEventListener = () => {{}};
window.dispatchEvent = () => true;
globalThis.document = {{
  scripts: [], documentElement: node(), body: node(), createElement: () => node(),
  getElementById: () => null, querySelector: () => null, querySelectorAll: () => [],
  addEventListener() {{}}, removeEventListener() {{}},
}};
globalThis.localStorage = {{
  getItem: (key) => store.has(key) ? store.get(key) : null,
  setItem: (key, value) => store.set(key, String(value)), removeItem: (key) => store.delete(key),
}};
globalThis.sessionStorage = globalThis.localStorage;
globalThis.location = {{ href: "https://codex.test/index.html", pathname: "/index.html", search: "", hash: "" }};
window.location = globalThis.location;
globalThis.navigator = {{ userAgent: "node-test", sendBeacon: () => false }};
globalThis.performance = {{ getEntriesByType: () => [] }};
globalThis.fetch = async () => ({{ ok: true, json: async () => ({{}}) }});
require(scriptPath);
// 旧页面留下的快照不应在新版列表或 API auth fallback 中恢复自动补齐。
window.__CODEX_PLUS_PLUGIN_MARKETPLACES__ = [{{
  name: "fixture-local",
  displayName: "Fixture Local",
  path: "C:/fixture/marketplace.json",
  plugins: [{{ id: "alpha@fixture-local", name: "alpha", marketplaceName: "fixture-local" }}],
}}];
const api = window.__codexPlusPluginMarketplaceTest;
api.reset();
const nativeFunctionToString = Function.prototype.toString;
let functionToStringCalls = 0;
Function.prototype.toString = function(...args) {{
  functionToStringCalls += 1;
  return nativeFunctionToString.apply(this, args);
}};
const ordinaryFilter = (value) => value > 1;
const ordinaryBuildMatched = api.isBuildFlavorFilter(ordinaryFilter, [1, 2, 3]);
const ordinaryHiddenMatched = api.isHiddenMarketplaceFilter(ordinaryFilter, [1, 2, 3]);
const ordinaryFunctionToStringCalls = functionToStringCalls;
const buildFlavorFilter = function(e) {{
  /* !u(e.marketplaceName)||e.marketplaceName===r */
  return false;
}};
const officialPlugins = [{{ name: "product-design", marketplaceName: "openai-bundled" }}];
const buildFlavorMatched = api.isBuildFlavorFilter(buildFlavorFilter, officialPlugins);
const buildFlavorMatchedAgain = api.isBuildFlavorFilter(buildFlavorFilter, officialPlugins);
const cachedFunctionToStringCalls = functionToStringCalls - ordinaryFunctionToStringCalls;
Function.prototype.toString = nativeFunctionToString;
const initial = api.patchRequestParams("list-plugins", {{ cwds: ["C:/workspace"] }});
api.setCodexAppVersion("26.803.41515");
const latestBroadOmitted = api.patchRequestParams("list-plugins", {{ cwds: ["C:/workspace"] }});
const latestBroadNull = api.patchRequestParams("list-plugins", {{ cwds: ["C:/workspace"], marketplaceKinds: null }});
const latestExplicit = api.patchRequestParams("list-plugins", {{ marketplaceKinds: ["local"] }});
api.setCodexAppVersion("");
const searchMessage = api.patchRequestMessage({{
  type: "mcp-request",
  request: {{
    id: "search-1",
    method: "vscode://codex/list-plugins",
    params: {{ marketplaceKinds: ["created-by-me-remote"] }},
  }},
}});
const remoteAuthMessage = "list remote plugin catalog: chatgpt authentication required for remote plugin catalog; api key auth is not supported";
const response = {{
  type: "mcp-response",
  message: {{ id: "search-1", error: {{ code: -32600, message: remoteAuthMessage }} }},
}};
const responsePatched = api.patchResponseData(response);
const subsequent = api.patchRequestParams("list-plugins", {{ marketplaceKinds: ["created-by-me-remote"] }});
const generalAfterFallback = api.patchRequestParams("list-plugins", {{ marketplaceKinds: ["created-by-me-remote", "local", "vertical"] }});
api.setCodexAppVersion("26.803.41515");
const latestBroadAfterFallback = api.patchRequestParams("list-plugins", {{ cwds: ["C:/workspace"] }});
const fallbackMarketplaces = response.message.result?.marketplaces || [];
const localFallbackMarketplaces = api.localFallback().marketplaces || [];
const remoteUnavailable = api.remoteCatalogUnavailable();
api.reset();
const chatGpt = api.patchRequestParams("list-plugins", {{ marketplaceKinds: ["created-by-me-remote"] }});
const cases = {{
  ordinaryBuildMatched,
  ordinaryHiddenMatched,
  ordinaryFunctionToStringCalls,
  buildFlavorMatched,
  buildFlavorMatchedAgain,
  cachedFunctionToStringCalls,
  initialKinds: initial.marketplaceKinds,
  latestBroadOmittedHasKinds: Object.prototype.hasOwnProperty.call(latestBroadOmitted, "marketplaceKinds"),
  latestBroadOmittedKinds: latestBroadOmitted.marketplaceKinds ?? null,
  latestBroadNullHasKinds: Object.prototype.hasOwnProperty.call(latestBroadNull, "marketplaceKinds"),
  latestBroadNullKinds: latestBroadNull.marketplaceKinds,
  latestExplicitKinds: latestExplicit.marketplaceKinds,
  searchKinds: searchMessage.request.params.marketplaceKinds,
  searchCwds: searchMessage.request.params.cwds ?? null,
  searchRemoteOnly: api.requestProfile({{ marketplaceKinds: ["created-by-me-remote"] }}).remoteOnly,
  responsePatched,
  responseHasError: Object.prototype.hasOwnProperty.call(response.message, "error"),
  fallbackMarketplaceNames: fallbackMarketplaces.map((marketplace) => marketplace.name),
  fallbackPluginNames: fallbackMarketplaces.flatMap((marketplace) => marketplace.plugins || []).map((plugin) => plugin.name),
  fallbackFeaturedPluginIds: response.message.result?.featuredPluginIds || [],
  fallbackMarketplaceLoadErrors: response.message.result?.marketplaceLoadErrors || [],
  remoteUnavailable,
  subsequentKinds: subsequent.marketplaceKinds,
  subsequentCwds: subsequent.cwds ?? null,
  generalAfterFallbackKinds: generalAfterFallback.marketplaceKinds,
  generalAfterFallbackCwds: generalAfterFallback.cwds,
  latestBroadAfterFallbackKinds: latestBroadAfterFallback.marketplaceKinds,
  localFallbackMarketplaceNames: localFallbackMarketplaces.map((marketplace) => marketplace.name),
  localFallbackPluginNames: localFallbackMarketplaces.flatMap((marketplace) => marketplace.plugins || []).map((plugin) => plugin.name),
  chatGptKinds: chatGpt.marketplaceKinds,
  unrelatedErrorMatched: api.remoteAuthError({{ message: "network unavailable" }}),
}};
process.stdout.write(JSON.stringify(cases), () => process.exit(0));
"#,
        script_path = serde_json::to_string(&script_path.to_string_lossy().to_string())
            .expect("script path should serialize")
    )
    .expect("harness should be written");

    let output = std::process::Command::new("node")
        .arg(&harness_path)
        .output()
        .expect("node should execute plugin marketplace harness");
    assert!(
        output.status.success(),
        "plugin marketplace harness failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout)
        .expect("plugin marketplace harness output should be JSON")
}

#[test]
fn injection_script_omits_force_install_unlock_loop() {
    let script = assets::injection_script(57321);

    assert!(!script.contains("codex-force-install-unlocked"));
    assert!(!script.contains("codexForcePluginInstallRefreshIntervalMs"));
    assert!(!script.contains("refreshForcePluginInstallUnlockLoop"));
    assert!(!script.contains("__codexForcePluginInstallRefreshTimer"));
}

#[test]
fn injection_script_loads_backend_settings_before_initial_scan() {
    let script = assets::injection_script(57321);
    let startup_call = script
        .rfind("void loadBackendSettingsForStartup();")
        .expect("script should load backend settings on startup");
    let footer = &script[startup_call..];
    let initial_scan = footer
        .find("scan();")
        .expect("script should perform an initial scan");
    let footer_marker = footer
        .find("window.removeEventListener(\"resize\"")
        .expect("script should continue bootstrapping after the initial scan");

    assert!(initial_scan < footer_marker);
    assert!(script.contains("if (attempt < 60)"));
}

#[test]
fn conversation_view_scope_regressions() {
    super::ui_issue_regressions::run_inject_tests(&["conversation-view.test.cjs"]);
}

#[test]
fn injection_script_exposes_conversation_view_width_control() {
    let script = assets::injection_script(57321);

    assert!(script.contains("conversationView: false"));
    assert!(script.contains("conversationView"));
    assert!(script.contains("conversationViewMaxWidth"));
    let item = assert_codex_setting_row(&script, "codexAppConversationView", "conversationView");
    assert_eq!(item["title"], "对话居中宽度");
    assert_eq!(item["codexInputs"][0]["id"], "conversationViewMaxWidth");
    assert!(script.contains("data-codex-plus-conversation-view-width"));
    assert!(script.contains("conversationViewWidth()"));
    assert!(script.contains("normalizeConversationViewWidth"));
}

#[test]
fn injection_script_conversation_view_engine_drops_background_poll() {
    let script = assets::injection_script(57321);

    // 对齐引擎不应再有常驻的 350ms 轮询托底（issue #2221 的 layout thrashing 根因之一）。
    assert!(!script.contains("setInterval(() => scheduleConversationViewAlign"));
    // 运行时用独立标志防 observer 泄漏，而不是借用 pollId 作守卫。
    assert!(script.contains("runtimeStarted"));
    // 批量两阶段对齐：先统一应用宽度/复位，再批量读取几何。
    assert!(script.contains("conversationViewHasRoomForHtmlCenterAt"));
    // 事件驱动的 16 帧 settle 保留。
    assert!(script.contains("function scheduleConversationViewAlign"));
}

#[test]
fn injection_script_heartbeat_syncs_backend_settings() {
    let script = assets::injection_script(57321);

    // 心跳在健康时顺带刷新后端设置，让 manager 侧的改动能传播到已运行窗口（issue #2221）。
    assert!(script.contains("function syncBackendSettingsFromHeartbeat"));
    assert!(script.contains("syncBackendSettingsInFlight"));
    assert!(script.contains("void syncBackendSettingsFromHeartbeat().then((loaded) =>"));
    assert!(script.contains(
        "if (loaded && codexPlusBackendGeneration === window.__codexPlusBackendGeneration)"
    ));
    // 跟着设置走的功能由内置拓展订阅 settings/loaded（对话宽度开关变了就重算宽度）。
    // 心跳还带上变了的设置字段名，并比较供应商发 relayProfile/switched、modelCatalog/changed。
    assert!(script.contains("emitCodexPlusSettingsLoaded(\"heartbeat\", "));
    assert!(script.contains("emitCodexPlusRelaySettingsEvents(previous, next)"));
    assert!(script.contains("function codexPlusConversationViewExtension"));
    assert!(script.contains("runScanStep(refreshConversationView);"));
}

#[test]
fn injection_script_exposes_sidebar_thread_id_badge_control() {
    let script = assets::injection_script(57321);

    assert!(script.contains("threadIdBadge: false"));
    let item = assert_codex_setting_row(&script, "codexAppThreadIdBadge", "threadIdBadge");
    assert_eq!(item["title"], "会话 ID 标识");
    assert!(script.contains("codex-thread-id-badge"));
    assert!(script.contains("data-codex-thread-id-badge-wrap=\"true\""));
    assert!(script.contains("let threadIdBadgeActive = false"));
    assert!(script.contains("if (threadIdBadgeActive)"));
    assert!(script.contains("function refreshThreadIdBadges()"));
    assert!(script.contains("uuidV7TimestampMs(sessionId)"));
    // 由内置拓展「会话 ID 角标」经公开的 ctx.onScan 登记扫描步骤（卸下时再对齐一次把角标撤掉）。
    assert!(script.contains(
        r#"{ id: "thread-id-badge", name: "会话 ID 角标", apply: codexPlusThreadIdBadgeExtension }"#
    ));
    assert!(
        script.contains(r#"codexPlusAlignWith(ctx, refreshThreadIdBadges, { scan: "deferred" });"#)
    );
}

#[test]
fn injection_script_exposes_capacity_auto_retry_control() {
    let script = assets::injection_script(57321);

    // 开关接线：默认值 → 后端映射 → 中文标签 → 菜单 DOM → 设置面板输入框。
    assert!(script.contains("capacityAutoRetry: false"));
    let item = assert_codex_setting_row(&script, "codexAppCapacityAutoRetry", "capacityAutoRetry");
    assert_eq!(item["title"], "容量错误自动重试");
    let inputs: Vec<&str> = item["codexInputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|input| input["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        inputs,
        [
            "capacityAutoRetryIntervalSeconds",
            "capacityAutoRetryMaxAttempts"
        ]
    );
    assert!(script.contains(r#"attribute: "data-codex-plus-capacity-retry-max-attempts""#));
    assert!(script.contains(r#"attribute: "data-codex-plus-capacity-retry-interval""#));

    // 运行逻辑：横幅识别只看语义结构（aside + 重试按钮），不绑 Codex 的 hash 类名。
    assert!(script.contains("function findCapacityAutoRetryBanner"));
    assert!(script.contains("function capacityAutoRetryTick"));
    assert!(script.contains("function syncCodexPlusCapacityAutoRetry"));
    assert!(script.contains("querySelectorAll(\"aside\")"));
    assert!(script.contains("capacityAutoRetryLabelPattern"));
    // 原生倒计时在跑时让路，避免和 Codex 自己的自动重试撞车。
    assert!(script.contains("capacityAutoRetryCountdownPattern"));
    assert!(script.contains("capacityAutoRetryNativeCountdownRunning"));
    // 0 秒间隔必须合法（用户要求"失败就立刻重试"），但有 1 秒地板值防热循环。
    assert!(script.contains("capacityAutoRetryMinIntervalMs = 1000"));
    assert!(script.contains("capacityAutoRetryDefaultIntervalSeconds = 0"));
    // 插进 DOM 的浮标必须带归属标记，否则会触发自喂扫描循环（issue #1960）。
    assert!(script.contains("data-codex-plus-ext\", \"capacity-auto-retry\""));
    // 定时器随内置拓展「容量不足自动重试」装卸，读到 / 改了设置后由它订阅的 settings/loaded、settings/changed 同步。
    assert!(script.contains(
        r#"codexPlusAlignWith(ctx, syncCodexPlusCapacityAutoRetry, { settings: "heartbeat" });"#
    ));
    assert!(script.contains(r#"ctx.on("settings/changed", run);"#));
}

#[test]
fn injection_script_exposes_quota_auto_continue_control() {
    let script = assets::injection_script(57321);

    assert!(script.contains("quotaAutoContinue: false"));
    let item = assert_codex_setting_row(&script, "codexAppQuotaAutoContinue", "quotaAutoContinue");
    assert_eq!(item["title"], "额度恢复后自动继续");

    assert!(script.contains("function createQuotaAutoContinueController"));
    assert!(script.contains("function classifyQuotaFailureTurn"));
    assert!(script.contains("function evaluateCodexRateLimits"));
    assert!(script.contains("function syncCodexPlusQuotaAutoContinue"));
    assert!(script.contains("function renderQuotaAutoContinueRowAction"));
    assert!(script.contains(r#"data-codex-plus-ext", "quota-auto-continue""#));
    assert!(script.contains(
        r#"codexPlusAlignWith(ctx, syncCodexPlusQuotaAutoContinue, { settings: "heartbeat" });"#
    ));
}

#[test]
fn injection_script_uses_an_icon_for_idle_dictation() {
    let script = assets::injection_script(57321);

    // 空闲态是图标按钮：文字按钮在 composer 底栏比原生图标宽一倍多。
    assert!(script.contains("function codexPlusDictationMicButton"));
    assert!(script.contains("function codexPlusDictationMicIcon"));
    assert!(script.contains("codexPlusDictationMicButton(state.phase !== \"idle\")"));
    // 不再有「空闲态渲染文字按钮」这条路径。
    assert!(!script.contains("codexPlusDictationControl(\"start\", \"语音输入\""));
    // 无障碍名称不能丢：图标按钮只能靠 aria-label / title 表达用途。
    assert!(script.contains("button.setAttribute(\"aria-label\", \"语音输入\")"));
    assert!(script.contains("button.setAttribute(\"title\", \"语音输入\")"));
    // 录音/转写这些状态仍然带文字，图标说不清。
    assert!(script.contains("codexPlusDictationControl(\"insert\", \"停止并插入\")"));
}

#[test]
fn usage_status_line_and_proxy_request_status_left_the_injection_script() {
    let script = assets::injection_script(57321);

    // 两者已改成官方拓展包（assets/extensions/usage-statusline、proxy-request-status），见 bundled_builtins.rs；
    // 注入脚本里不再有它们的代码、设置开关和内置拓展项，也不再自己轮询 /thread-usage-live、/proxy-status。
    for gone in [
        "codexPlusUsageState",
        "codexPlusProxyStatusState",
        "usageStatusLine:",
        "proxyRequestStatus:",
        "__CODEX_PLUS_USAGE_STATUSLINE_SYNC__",
        "postJson(\"/thread-usage-live\"",
        "postJson(\"/proxy-status\"",
        "id: \"usage-statusline\"",
        "id: \"proxy-request-status\"",
    ] {
        assert!(!script.contains(gone), "注入脚本里还有 {gone}");
    }
}

#[test]
fn injection_script_recovers_a_stalled_codex_boot_shell() {
    let script = assets::injection_script(57321);

    // 空壳判定依据：有 #root、长不出 <main>、且里头一个字都没有。
    assert!(script.contains("function bootShellRecoveryStuck"));
    assert!(script.contains("function bootShellRecoverySettled"));
    assert!(script.contains("document.querySelector(\"main\")"));
    assert!(script.contains("root.innerText.trim() === \"\""));

    // 只刷主页面：活动悬浮层 / quick-chat 带 initialRoute，本来就没有 <main>。
    assert!(script.contains("function bootShellRecoveryAppliesHere"));
    assert!(script.contains("/[?&]initialRoute=/"));
    // 宽限要足够长，才能把「启动慢」和「真卡死」分开。
    assert!(script.contains("bootShellRecoveryGraceMs = 20000"));
    // 限次靠 sessionStorage + 冷却：写不进去就宁可不刷，避免刷新循环。
    assert!(script.contains("bootShellRecoveryCooldownMs = 60000"));
    assert!(script.contains("window.sessionStorage.getItem(bootShellRecoveryStorageKey)"));
    assert!(script.contains("window.sessionStorage.setItem(bootShellRecoveryStorageKey"));
    // 触发过要能从 codex-plus.log 复盘。
    assert!(script.contains("boot_shell_recovery_reload"));
    assert!(script.contains("window.location.reload();"));
    // 模块末尾必须真的装上，否则整段是死代码。
    assert!(script.contains("installBootShellRecovery();"));
}

#[test]
fn injection_script_keeps_session_action_buttons_in_pr_style() {
    let script = assets::injection_script(57321);

    assert!(script.contains("actionButtonClass = \"codex-session-action-button\""));
    // 优先套用同一行原生置顶 / 归档按钮的类名与 data-* 属性；兜底样式只在没套上时生效，
    // 悬停只提亮文字色、不铺底色，也不再从原生静止态抄颜色变量。
    assert!(script.contains("function syncNativeSessionActionStyle(row)"));
    assert!(script.contains(".${actionButtonClass}:not([data-codex-native-style]) {"));
    assert!(script.contains("background: transparent;"));
    assert!(script.contains("var(--color-text-secondary-ghost-hover,"));
    assert!(!script.contains("--codex-session-action-hover-background"));
    assert!(script.contains("cursor: default;"));
}

#[test]
fn injection_script_activates_session_delete_once_per_click() {
    let script = assets::injection_script(57321);
    let delegated_delete = script
        .split_once("function installDeleteButtonEventDelegation()")
        .expect("delete event delegation should exist")
        .1
        .split_once("function actionGroupFromRow")
        .expect("delete event delegation should end before action group helpers")
        .0;
    let action_button_events = script
        .split_once("function installActionButtonEvents")
        .expect("action button event setup should exist")
        .1
        .split_once("function installMoreButtonEvents")
        .expect("action button setup should end before more button setup")
        .0;

    assert!(delegated_delete.contains("document.addEventListener(\"click\", handler, true);"));
    assert!(!delegated_delete.contains("document.addEventListener(\"pointerup\", handler, true);"));
    assert!(
        !action_button_events.contains("button.addEventListener(\"pointerup\", onActivate, true);")
    );
    assert!(action_button_events.contains("button.addEventListener(\"click\", (event) => {"));
}

#[test]
fn injection_script_refreshes_sidebar_after_session_undo() {
    let script = assets::injection_script(57321);
    let refresh = script
        .split_once("async function refreshRecentConversationsForHost()")
        .expect("recent conversation refresh helper should exist")
        .1
        .split_once("function showToast")
        .expect("refresh helper should end before toast helper")
        .0;
    // 签名在开放拓展接口时改成 (message, options)：第二个参数既接受旧的
    // undoToken 字符串，也接受 { undoToken, type } 对象，见 80-session-share.js。
    let toast = script
        .split_once("function showToast(message, options = {})")
        .expect("undo toast should exist")
        .1
        .split_once("function visibleElement")
        .expect("undo toast should end before visibility helper")
        .0;

    assert!(refresh.contains("loadOptionalCodexAppModule(\"app-server-manager-signals-\")"));
    assert!(!refresh.contains("app-server-manager-signals-C1h8B-R-.js"));
    assert!(toast.contains("const refreshed = await refreshRecentConversationsForHost();"));
    assert!(toast.contains("if (!refreshed) window.location.reload();"));
}

#[test]
fn injection_script_guards_temporary_new_thread_ids_before_delete() {
    let script = assets::injection_script(57321);

    assert!(script.contains("function isClientNewThreadId(value)"));
    assert!(script.contains("function normalizedCodexThreadUuid(value)"));
    assert!(script.contains("function reactConversationIdFromRow(row)"));
    assert!(script.contains("__reactFiber$"));
    assert!(script.contains("props?.conversationId"));
    assert!(!script.contains("props?.threadId || props?.sessionId"));
    assert!(script.contains("|| /(?:^|[=/])(?:local:)?client-new-thread:/i.test(href)"));
    assert!(script.contains("reactConversationIdFromRow(row)"));
    assert!(script.contains("data-sidebar-archive-thread-id"));
    assert!(script.contains("isSidebarListContainerProps"));
    // 正式会话按当下的行解析；临时 id 走原生 pending 清理，不发送到持久会话删除接口。
    assert!(script.contains("onActivate: ({ row, button, event }) => openDeleteConfirmForRow(row, button, sessionRefFromRow(row), event)"));
    assert!(script.contains("return deleteUncreatedSession(row, button);"));
    assert!(script.contains("function uncreatedSessionActionFromRow(row)"));
    // 会话切换后历史容器上的 conversation id、以及 26.1215 行转正时的 archive thread id 都会变，观察器要跟着重扫（#3126 / #3900）。
    let attributes = script
        .split_once("window.__codexSessionDeleteObserver?.observe(")
        .unwrap()
        .1
        .split_once("attributeFilter: [")
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0;
    for name in [
        "data-app-action-sidebar-thread-id",
        "data-app-action-sidebar-thread-host-id",
        "data-sidebar-archive-thread-id",
        "href",
        "data-above-composer-conversation-id",
        "data-rail-home-visit",
        "data-app-shell-active-page",
        "data-tab-id",
    ] {
        assert!(attributes.contains(&format!("\"{name}\"")), "{name}");
    }

    let cases = run_session_ref_contract_harness();
    assert_eq!(
        cases["canonicalAttribute"],
        "11111111-1111-4111-8111-111111111111"
    );
    assert_eq!(
        cases["canonicalHref"],
        "22222222-2222-4222-8222-222222222222"
    );
    assert_eq!(
        cases["conversationId"],
        "33333333-3333-4333-8333-333333333333"
    );
    assert_eq!(cases["unrelatedIds"], "");
    assert_eq!(cases["temporaryHref"], "");
    assert_eq!(
        cases["deep261215Row"],
        "77777777-7777-4777-8777-777777777777"
    );
    assert_eq!(cases["conflictingArchiveAttr"], "");
}

fn run_session_ref_contract_harness() -> serde_json::Value {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let script_path = temp.path().join("renderer-inject.js");
    let harness_path = temp.path().join("session-ref-harness.cjs");
    std::fs::write(&script_path, assets::injection_script(57321))
        .expect("injection script should be written");
    let mut harness = std::fs::File::create(&harness_path).expect("harness should be created");
    write!(
        harness,
        r#"
const scriptPath = {script_path};
function node() {{
  return {{
    appendChild() {{}}, prepend() {{}}, remove() {{}}, setAttribute() {{}}, removeAttribute() {{}}, toggleAttribute() {{}},
    addEventListener() {{}}, querySelector() {{ return null; }}, querySelectorAll() {{ return []; }},
    closest() {{ return null; }}, getAttribute() {{ return null; }},
    classList: {{ add() {{}}, remove() {{}}, toggle() {{}}, contains() {{ return false; }} }},
    dataset: {{}}, style: {{}}, children: [], isConnected: true, textContent: "", innerHTML: "",
  }};
}}
globalThis.window = globalThis;
window.__CODEX_PLUS_TEST_SESSION_REF__ = true;
window.addEventListener = () => {{}};
window.removeEventListener = () => {{}};
window.dispatchEvent = () => true;
globalThis.MutationObserver = class {{ observe() {{}} disconnect() {{}} }};
globalThis.ResizeObserver = class {{ observe() {{}} disconnect() {{}} }};
globalThis.IntersectionObserver = class {{ observe() {{}} disconnect() {{}} }};
globalThis.requestAnimationFrame = (callback) => setTimeout(callback, 0);
globalThis.cancelAnimationFrame = (id) => clearTimeout(id);
globalThis.setInterval = () => 0;
globalThis.clearInterval = () => {{}};
globalThis.document = {{
  scripts: [], documentElement: node(), body: node(), createElement: () => node(),
  getElementById: () => null, querySelector: () => null, querySelectorAll: () => [],
  addEventListener() {{}}, removeEventListener() {{}},
}};
globalThis.localStorage = {{ getItem: () => null, setItem() {{}}, removeItem() {{}} }};
globalThis.sessionStorage = globalThis.localStorage;
globalThis.location = {{ href: "https://codex.test/index.html", pathname: "/index.html", search: "", hash: "" }};
window.location = globalThis.location;
globalThis.navigator = {{ userAgent: "node-test", sendBeacon: () => false }};
globalThis.performance = {{ getEntriesByType: () => [] }};
globalThis.fetch = async () => ({{ ok: true, json: async () => ({{}}) }});
require(scriptPath);

const api = window.__codexPlusSessionRefTest;
const placeholder = "local:client-new-thread:fixture";
const row = (attributes, props = null) => {{
  const value = {{
    getAttribute: (name) => attributes[name] || null,
    querySelector: () => null,
    textContent: "Fixture",
  }};
  if (props) value.__reactFiber$fixture = {{ pendingProps: props, memoizedProps: null, return: null }};
  return value;
}};
const sessionId = (value) => api.fromRow(value).session_id;
const cases = {{
  canonicalAttribute: sessionId(row({{ "data-app-action-sidebar-thread-id": "11111111-1111-4111-8111-111111111111" }})),
  canonicalHref: sessionId(row({{
    "data-app-action-sidebar-thread-id": placeholder,
    href: "/thread/22222222-2222-4222-8222-222222222222",
  }})),
  conversationId: sessionId(row(
    {{ "data-app-action-sidebar-thread-id": placeholder }},
    {{ conversationId: "33333333-3333-4333-8333-333333333333" }},
  )),
  unrelatedIds: sessionId(row(
    {{ "data-app-action-sidebar-thread-id": placeholder }},
    {{ threadId: "44444444-4444-4444-8444-444444444444", sessionId: "55555555-5555-4555-8555-555555555555" }},
  )),
  temporaryHref: sessionId(row(
    {{ "data-app-action-sidebar-thread-id": placeholder, href: "/thread/client-new-thread:fixture" }},
    {{ conversationId: "66666666-6666-4666-8666-666666666666" }},
  )),
  deep261215Row: (() => {{
    const value = row({{ "data-app-action-sidebar-thread-id": placeholder }});
    let chain = {{
      memoizedProps: {{
        conversationId: "77777777-7777-4777-8777-777777777777",
        sidebarThreadKey: placeholder,
        hostId: "local",
        dataAttributes: {{ "data-app-action-sidebar-thread-id": placeholder }},
      }},
      return: null,
    }};
    for (let i = 0; i < 22; i += 1) chain = {{ memoizedProps: {{}}, return: chain }};
    value.__reactFiber$fixture = chain;
    return sessionId(value);
  }})(),
  conflictingArchiveAttr: sessionId(row(
    {{
      "data-app-action-sidebar-thread-id": placeholder,
      "data-sidebar-archive-thread-id": "77777777-7777-4777-8777-777777777777",
    }},
    {{ conversationId: "88888888-8888-4888-8888-888888888888" }},
  )),
}};
process.stdout.write(JSON.stringify(cases));
process.exit(0);
"#,
        script_path = serde_json::to_string(&script_path.to_string_lossy().to_string())
            .expect("script path should serialize")
    )
    .expect("harness should be written");

    let output = Command::new("node")
        .arg(&harness_path)
        .output()
        .expect("node should execute session reference harness");
    assert!(
        output.status.success(),
        "session reference harness failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("session reference harness output should be JSON")
}

#[test]
fn session_ref_shard_keeps_host_scope_and_does_not_guess_local_from_uuid() {
    let shard =
        std::fs::read_to_string("../../assets/inject/renderer-inject/60-plugin-marketplace.js")
            .unwrap();
    let start = shard.find("  function isClientNewThreadId(value)").unwrap();
    let end = shard
        .find("  if (window.__CODEX_PLUS_TEST_SESSION_REF__)")
        .unwrap();
    let helpers = &shard[start..end];
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("session-host.cjs");
    std::fs::write(&path, format!(r#"
const selectors = {{ threadTitle: ".title" }};
{helpers}
const id = "11111111-1111-4111-8111-111111111111";
function row(scopedId, props, hostId) {{
  const r = {{ getAttribute: k => k === "data-app-action-sidebar-thread-id" ? scopedId : k === "data-app-action-sidebar-thread-host-id" ? hostId : null, querySelector: () => null, textContent: "fixture" }};
  if (props) r.__reactFiber$fixture = {{ pendingProps: props, memoizedProps: null, return: null }};
  return r;
}}
const cases = {{
  local: sessionRefFromRow(row(id, {{conversationId:id, hostId:"local"}})),
  scopedLocal: sessionRefFromRow(row("local:"+id)),
  remote: sessionRefFromRow(row(id, {{conversationId:id, hostId:"remote-ssh:fixture"}})),
  scopedRemote: sessionRefFromRow(row("remote-ssh:fixture:"+id)),
  unknown: sessionRefFromRow(row(id)),
  conflict: sessionRefFromRow(row("local:"+id, {{conversationId:id, hostId:"remote-ssh:fixture"}})),
  unrelated: sessionRefFromRow(row(id, {{conversationId:"22222222-2222-4222-8222-222222222222", hostId:"local"}})),
  wrapped: sessionRefFromRow(row(id, {{children:{{props:{{conversationId:id,hostId:"local"}}}}}})),
  nativeAttribute: sessionRefFromRow(row(id, null, "local")),
}};
process.stdout.write(JSON.stringify(cases));
"#)).unwrap();
    let output = Command::new("node").arg(&path).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cases: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    for name in ["local", "scopedLocal", "wrapped", "nativeAttribute"] {
        assert_eq!(cases[name]["host_id"], "local");
    }
    for name in ["remote", "scopedRemote"] {
        assert_eq!(cases[name]["host_id"], "remote-ssh:fixture");
        assert_eq!(
            cases[name]["session_id"],
            "11111111-1111-4111-8111-111111111111"
        );
    }
    for name in ["unknown", "conflict", "unrelated"] {
        assert!(cases[name]["host_id"].is_null());
    }
}

#[test]
fn remote_delete_uses_only_the_matching_native_host_without_local_fallback() {
    let shard =
        std::fs::read_to_string("../../assets/inject/renderer-inject/60-plugin-marketplace.js")
            .unwrap();
    let helpers = &shard[shard.find("  function isClientNewThreadId(value)").unwrap()
        ..shard
            .find("  if (window.__CODEX_PLUS_TEST_SESSION_REF__)")
            .unwrap()];
    let native = &shard[shard.find("  const codexNativeHostClients =").unwrap()
        ..shard
            .find("  function threadIdBadgeTitleNode(row)")
            .unwrap()];
    let post = &shard[shard
        .find("  async function postJson(path, payload)")
        .unwrap()
        ..shard.find("  function downloadMarkdownFallback(").unwrap()];
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("native-delete.cjs");
    std::fs::write(&path, format!(r#"
globalThis.window = globalThis;
window.__CODEX_PLUS_TEST_SESSION_REF__ = true;
window.__codexPlusSessionRefTest = {{}};
const codexAppServerClientCaptureMarker = "AppServerRequestClient is missing a message dispatcher";
const selectors = {{threadTitle: ".title"}};
let rows = [], moduleValue = {{}}, bridgeCalls = 0;
const nativeCalls = [], selectedHosts = [], notifications = [];
const id = "11111111-1111-4111-8111-111111111111";
const localCache = new Set([id]), remoteCache = new Set([id]);
function sessionRows() {{return rows;}}
async function loadOptionalCodexAppModule() {{return moduleValue;}}
function recordCodexPlusBridgeSuccess() {{}}
function recordCodexPlusBridgeFailure() {{}}
function sendCodexPlusDiagnostic() {{}}
window.__codexSessionDeleteBridge = async () => {{bridgeCalls++;return {{status:"local_deleted",undo_token:"local-backup"}};}};
const codexPlusHostBridge = (path, payload) => window.__codexSessionDeleteBridge(path, payload);
{helpers}
{native}
{post}
class NativeClient {{
  constructor(hostId) {{this.hostId=hostId;}}
  async sendRequest(method, params) {{
    if (this.disposed) throw new Error("AppServerRequestClient is missing a message dispatcher");
    nativeCalls.push({{hostId:this.hostId,method,threadId:params.threadId}});
    if (this.fail) throw new Error("fixture transport failure");
    notifications.push({{hostId:this.hostId,threadId:params.threadId}});
    if (this.hostId==="remote-a") remoteCache.delete(params.threadId);
    return {{}};
  }}
}}
(async()=>{{
  const local=new NativeClient("local"), remote=new NativeClient("remote-a");
  if (!registerNativeHostClient(local)||!registerNativeHostClient(remote)) throw new Error("native fixture registration failed");
  const ref={{session_id:id,title:"Fixture",host_id:"remote-a"}};
  const success=await postJson("/delete",ref);
  const isolated=bridgeCalls===0&&localCache.has(id)&&!remoteCache.has(id)&&nativeCalls.length===1&&nativeCalls[0].hostId==="remote-a";
  const unknown=await postJson("/delete",{{session_id:id}});
  const conflicting=await postJson("/delete",{{...ref,hostId:"local"}});
  const unknownSafe=bridgeCalls===0&&nativeCalls.length===1;
  remoteCache.add(id);remote.fail=true;
  const failure=await postJson("/delete",ref);
  const failureSafe=remoteCache.has(id)&&localCache.has(id)&&bridgeCalls===0&&notifications.length===1;
  remote.fail=false;remote.hostId="remote-b";
  const wrongHost=await postJson("/delete",ref);
  const wrongSafe=nativeCalls.length===2&&bridgeCalls===0&&localCache.has(id);
  codexNativeHostClients.clear();registerNativeHostClient(local);
  const missing=await postJson("/delete",ref);
  const missingSafe=nativeCalls.length===2&&bridgeCalls===0;
  const localResult=await postJson("/delete",{{session_id:id,host_id:"local"}});
  const localKept=bridgeCalls===1&&localResult.undo_token==="local-backup";

  // 所有其它功能关闭且没有captured client：使用当前行 AppScope 的原生 forHost。
  codexNativeHostClients.clear();
  window.__codexPlusSettings={{sessionDelete:true,modelWhitelistUnlock:false,serviceTierControls:false}};
  const appScope={{}}, atom={{}}, goodClient=new NativeClient("remote-a"), wrongClient=new NativeClient("local");
  let wrong=false;
  const rpc={{forHost(hostId){{selectedHosts.push(hostId);return wrong?wrongClient:goodClient;}}}};
  function nativeGetter(scope, hostId) {{const manager=scope.get(atom);if(!manager)throw new Error("AppServerManager RPC is not connected");return manager.forHost(hostId);}}
  moduleValue={{appScope,nativeGetter}};
  const scope={{scope:appScope,get:key=>key===atom?rpc:null}};
  const row={{getAttribute:key=>key==="data-app-action-sidebar-thread-id"?id:key==="data-app-action-sidebar-thread-host-id"?"remote-a":null,querySelector:()=>null,textContent:"Fixture",__reactFiber$fixture:{{pendingProps:{{conversationId:id,hostId:"remote-a"}},memoizedProps:null,return:null,memoizedState:{{memoizedState:{{current:scope}},next:null}}}}}};
  rows=[row];remoteCache.add(id);
  const freshSuccess=await postJson("/delete",ref);
  const freshSafe=bridgeCalls===1&&selectedHosts[0]==="remote-a"&&localCache.has(id)&&!remoteCache.has(id);
  codexNativeHostClients.clear();wrong=true;remoteCache.add(id);
  const freshWrong=await postJson("/delete",ref);
  const freshWrongSafe=bridgeCalls===1&&remoteCache.has(id)&&nativeCalls.length===3;
  process.stdout.write(JSON.stringify({{success,isolated,unknown,conflicting,unknownSafe,failure,failureSafe,wrongHost,wrongSafe,missing,missingSafe,localKept,freshSuccess,freshSafe,freshWrong,freshWrongSafe}}));
}})().catch(error=>{{console.error(error);process.exit(1);}});
"#)).unwrap();
    let output = Command::new("node").arg(&path).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cases: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    for name in [
        "isolated",
        "unknownSafe",
        "failureSafe",
        "wrongSafe",
        "missingSafe",
        "localKept",
        "freshSafe",
        "freshWrongSafe",
    ] {
        assert_eq!(cases[name], true, "{name}: {cases}");
    }
    for name in [
        "unknown",
        "conflicting",
        "failure",
        "wrongHost",
        "missing",
        "freshWrong",
    ] {
        assert_eq!(cases[name]["status"], "failed");
    }
    for name in ["success", "freshSuccess"] {
        assert_eq!(cases[name]["status"], "server_deleted");
        assert!(cases[name]["undo_token"].is_null());
        assert!(cases[name]["backup_path"].is_null());
    }
}

#[test]
fn injection_script_moves_export_and_project_move_into_more_menu() {
    let script = assets::injection_script(57321).replace("\r\n", "\n");

    assert!(script.contains("moreButtonClass = \"codex-session-more-button\""));
    assert!(script.contains("moreMenuClass = \"codex-session-more-menu\""));
    assert!(
        script.contains("configureSvgActionButton(moreButton, \"更多操作\", ellipsisIconSvg())")
    );
    // 导出是内置拓展「Markdown 导出」注册的菜单项（会话行操作），由宿主画进「…」菜单。
    assert!(script.contains("id: \"markdown-export\","));
    assert!(
        script.contains("appendCodexPlusExtensionRowActions(moreMenu, row, moreButton, items)")
    );
    assert!(!script.contains("createSessionMoreMenuItem(\"移动\""));
    assert!(script.contains("group.appendChild(moreButton)"));
    assert!(script.contains("installMoreButtonEvents(row, moreButton, openMoreMenu)"));
    assert!(script.contains("installSessionMoreMenuAutoClose(row, moreMenu)"));
    assert!(script.contains("updateSessionMoreMenuDirection(moreButton, moreMenu)"));
    assert!(script.contains("positionSessionMoreMenu(moreButton, moreMenu)"));
    assert!(script.contains("document.body.appendChild(moreMenu)"));
    assert!(script.contains("position: fixed;"));
    assert!(script.contains("codex-session-more-menu-open-up"));
    assert!(script.contains("transform: translateY(calc(-100% - 34px));"));
    assert!(script.contains("positionSessionMoreMenu(moreButton, moreMenu);"));
    assert!(script.contains("row.classList.toggle(\"codex-session-more-open\""));
    assert!(script.contains(".${actionGroupClass} {"));
    assert!(script.contains("position: absolute;"));
    assert!(script.contains("pointer-events: none;"));
    assert!(script.contains("[data-codex-delete-row=\"true\"]:hover .${actionGroupClass} {\n        opacity: 1;\n        pointer-events: auto;\n      }"));
    assert!(script.contains("[data-codex-delete-row=\"true\"].codex-session-more-open .${actionGroupClass} {\n        opacity: 1;\n        pointer-events: auto;\n        z-index: 2147483201;"));
    assert!(!script.contains("installActionButtonEvents(row, moreButton, openMoreMenu)"));
    assert!(!script.contains("group.appendChild(exportButton)"));
    assert!(!script.contains("group.appendChild(moveButton)"));
}

#[test]
fn injection_script_does_not_add_delete_controls_on_archived_page() {
    let script = assets::injection_script(57321);

    assert!(script.contains("attachArchivedPageDeleteButton"));
    assert!(script.contains("data-codex-archive-row-action"));
    // 归档页只画 surfaces 含 "archived" 的会话行操作：导出声明了，删除没有。
    assert!(script.contains("button.dataset.codexArchiveRowAction = item.id"));
    assert!(script.contains("surfaces: [\"sidebar\", \"archived\"],"));
    let delete_action = script.split("id: \"session-delete\",").nth(1).unwrap();
    assert!(
        !delete_action
            .split("onActivate")
            .next()
            .unwrap()
            .contains("archived")
    );
    assert!(!script.contains("installArchivedDeleteAllButton"));
    assert!(!script.contains("删除全部归档"));
}

#[test]
fn injection_script_unlocks_custom_model_catalog() {
    let script = assets::injection_script(57321);

    assert!(script.contains("/codex-model-catalog"));
    assert!(script.contains("codexModelCatalog"));
    assert!(script.contains("patchModelArray"));
    assert!(script.contains("patchStatsigModelDynamicConfig"));
    assert!(script.contains("patchModelJsonResponse"));
    assert!(script.contains("modelJsonResponseLooksPatchable"));
    assert!(script.contains("installAppServerModelRequestPatch"));
    assert!(script.contains("loadAppServerRequestCandidates"));
    assert!(script.contains("appServerFallbackAssetUrls"));
    assert!(script.contains("collectAppServerRequestCandidatesFromModule"));
    assert!(script.contains("codexAppServerModelRequestPatchVersion = \"54\""));

    assert!(script.contains("list-models-for-host"));
    assert!(script.contains("appServerModelRequestMethod"));
    assert!(script.contains("send-cli-request-for-host"));
    assert!(script.contains("Response.prototype.json"));
    assert!(script.contains("scheduleCodexModelWhitelistRefresh"));
    assert!(script.contains("runCodexModelWhitelistRefreshPass"));
    assert!(script.contains("model_whitelist_refresh_scheduled"));
    assert!(script.contains("available_models"));
    assert!(script.contains("modelWhitelistUnlock"));
    assert!(!script.contains("|| settingsResp.relayProfiles[0]"));
    assert!(script.contains("refreshCodexModelWhitelistFromScan"));
    assert!(script.contains("codexPlusModelListRequests.has(requestId)"));
    assert!(!script.contains("function patchReactModelState"));
    assert!(!script.contains("function patchObjectGraphForModels"));
    assert!(!script.contains("window.dispatchEvent = function patchedCodexPlusDispatchEvent"));
    assert!(script.contains("String(name) === \"107580212\""));
    assert!(script.contains("isDefault: false"));
    assert!(!script.contains("value.defaultModel = codexPlusModelDescriptor(names[0])"));
    assert!(!script.contains("value.model = value.defaultModel"));
    assert!(!script.contains("default_model: value.default_model || names[0]"));
    assert!(!script.contains("default_model: names[0] || value.default_model"));
    assert!(script.contains("window.addEventListener(\"codex-message-from-view\""));
    assert!(!script.contains("querySelectorAll(\"button, [role='menu']"));
}

#[test]
fn model_whitelist_never_claims_the_host_default_model() {
    let script = assets::injection_script(57321);
    let start = script
        .find("function codexPlusModelDescriptor(modelName)")
        .expect("model descriptor patch should exist");
    let end = script[start..]
        .find("\n  function statsigClients()")
        .map(|offset| start + offset)
        .expect("model whitelist patch should have a stable end marker");
    let function_source = &script[start..end];
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let harness_path = temp.path().join("model-default-harness.cjs");
    std::fs::write(
        &harness_path,
        format!(
            r#"
const codexModelCatalog = {{
  status: "ok",
  default_model: "supplier-default",
  model: "supplier-default",
  provider_name: "Supplier",
  model_provider: "custom",
}};
const codexPlusModelMetadata = () => null;
const modelReasoningEfforts = () => [];
const applyCodexPlusModelMetadata = () => false;
const codexPlusModelNames = () => ["supplier-default", "extra-model"];
let relayMode = "official";
const window = {{}};
const codexRemoteSessionActiveProfile = () => ({{ id: "custom", relayMode }});
const codexPlusModelUnlockEnabled = () => true;
const codexPlusBackendSettingsLoaded = true;
const codexModelCatalogRuntime = {{}};
const codexPlusModelCollectionSnapshots = new WeakMap();
const codexPlusModelDescriptorOrigins = new WeakMap();
const codexPlusModelDefaultSnapshots = new WeakMap();
{function_source}

const missingDefault = {{ value: {{ available_models: ["native-model"] }} }};
const patchedMissingDefault = patchStatsigModelDynamicConfig(missingDefault);
if (Object.prototype.hasOwnProperty.call(patchedMissingDefault.value, "default_model")) process.exit(2);
if (!patchedMissingDefault.value.available_models.includes("supplier-default")) process.exit(3);
if (!patchedMissingDefault.value.available_models.includes("extra-model")) process.exit(4);

const existingDefault = {{ value: {{ available_models: ["native-model"], default_model: "thread-model" }} }};
const patchedExistingDefault = patchStatsigModelDynamicConfig(existingDefault);
if (patchedExistingDefault.value.default_model !== "thread-model") process.exit(5);

const missingContainerDefault = {{
  models: [{{ model: "native-model", isDefault: true }}],
  availableModels: ["native-model"],
}};
patchModelContainer(missingContainerDefault);
if (Object.prototype.hasOwnProperty.call(missingContainerDefault, "defaultModel")) process.exit(6);
if (Object.prototype.hasOwnProperty.call(missingContainerDefault, "model")) process.exit(7);
const injectedDefault = missingContainerDefault.models.find((item) => item.model === "supplier-default");
if (!injectedDefault || injectedDefault.isDefault !== false) process.exit(8);

const hostDefault = {{ model: "native-model" }};
const hostModel = {{ model: "thread-model" }};
const existingContainerDefault = {{
  models: [{{ model: "native-model", isDefault: true }}],
  availableModels: ["native-model"],
  defaultModel: hostDefault,
  model: hostModel,
}};
patchModelContainer(existingContainerDefault);
if (existingContainerDefault.defaultModel !== hostDefault) process.exit(9);
if (existingContainerDefault.model !== hostModel) process.exit(10);

relayMode = "pureApi";
const savedDefault = {{ model: "outside-provider-list", defaultReasoningEffort: "xhigh" }};
const pureApiHost = {{
  models: [{{ model: "native-model", isDefault: true }}],
  defaultModel: savedDefault,
  default_model: "outside-provider-list",
  model: hostModel,
}};
patchModelContainer(pureApiHost, "local");
if (pureApiHost.defaultModel.model !== "supplier-default") process.exit(11);
if (pureApiHost.defaultModel.defaultReasoningEffort !== "medium") process.exit(12);
if (pureApiHost.default_model !== "supplier-default") process.exit(13);
if (pureApiHost.model !== hostModel) process.exit(14);
if (!pureApiHost.models.some((item) => item.model === "supplier-default")) process.exit(15);
"#
        ),
    )
    .expect("model default harness should be written");

    let output = Command::new("node")
        .arg(&harness_path)
        .output()
        .expect("node should run model default harness");
    assert!(
        output.status.success(),
        "node harness failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn injection_script_retires_legacy_fast_controls_and_preserves_native_unlock() {
    let script = assets::injection_script(57321);
    for retired in [
        "data-codex-plus-setting=\"serviceTierControls\"",
        "data-codex-service-tier-global-fast",
        "toggleCodexServiceTierFromBadge",
        "setCodexThreadServiceTierMode",
        "applyCodexServiceTierRequestOnly",
    ] {
        assert!(
            !script.contains(retired),
            "retired legacy Fast behavior: {retired}"
        );
    }
    assert_codex_setting_row(&script, "codexAppNativeFastUnlock", "nativeFastUnlock");
    assert!(script.contains("__codexPlusNativeFastUnlock"));
    assert!(script.contains("codexAppNativeFastUnlock"));
    assert!(script.contains("serviceTiers"));
    assert!(script.contains("locateCodexAppServerClientBreakpoint"));
    assert!(script.contains("installCodexAppServerClientPrototypePatch"));
}

#[test]
fn injection_script_keeps_remote_provider_patch_installed_for_openai_identity() {
    let script = assets::injection_script(57321);

    assert!(
        script
            .contains("codexPlusBackendSettingsLoaded && codexRemoteSessionProviderPatchEnabled()")
    );
    assert!(script.contains("if (!codexRemoteSessionProviderPatchEnabled()\n        && !(codexPlusBackendSettingsLoaded && codexPlusBackendSettings.providerSyncEnabled)) return;"));
}

#[test]
fn injection_script_prompts_for_markdown_export_path_when_supported() {
    let script = assets::injection_script(57321);

    assert!(script.contains("showSaveFilePicker"));
    assert!(script.contains("suggestedName: filename"));
    assert!(script.contains("createWritable()"));
    assert!(script.contains("await writable.write(markdown)"));
    assert!(script.contains("status: \"cancelled\""));
    assert!(script.contains("导出已取消"));
}

#[test]
fn injection_script_discovers_vscode_api_asset_without_hardcoded_hash() {
    let script = assets::injection_script(57321);

    assert!(script.contains("[\"vscode-api-\", \"app-initial-\"]"));
    assert!(script.contains("loadCodexAppModule(assetPrefix)"));
    assert!(script.contains("codexAppAssetUrlFromScriptText"));
    assert!(script.contains("fetch(src"));
    assert!(!script.contains("vscode-api-Dc9pX2Bc.js"));
    assert!(!script.contains("import(\"./assets/vscode-api-"));
}

#[test]
fn injection_script_discovers_app_server_request_clients_without_hardcoded_hash() {
    let script = assets::injection_script(57321);

    assert!(script.contains("loadAppServerRequestCandidates"));
    assert!(script.contains("appServerFallbackAssetUrls"));
    assert!(script.contains("[\"use-host-config-\", \"app-server-manager-signals-\"]"));
    assert!(script.contains("loadOptionalCodexAppModule(assetPrefix)"));
    assert!(script.contains("candidateCount: candidates.length"));
    assert!(script.contains("discovery:"));
    // Keep legacy lookup as first attempt, but never hardcode the old hashed filename.
    assert!(
        !script.contains("app-server-manager-signals-C1h8B-R-.js")
            || script.contains("refreshRecentConversationsForHost")
    );
}

#[test]
fn injection_script_refreshes_sidebar_after_undo_without_stale_asset_exports() {
    let script = assets::injection_script(57321);

    assert!(script.contains("loadOptionalCodexAppModule(\"app-server-manager-signals-\")"));
    assert!(script.contains("Object.values(signals || {}).find"));
    assert!(script.contains("refresh-recent-conversations-for-host"));
    assert!(script.contains("const refreshed = await refreshRecentConversationsForHost()"));
    assert!(script.contains("if (!refreshed) window.location.reload()"));
    assert!(!script.contains("app-server-manager-signals-C1h8B-R-.js"));
    assert!(!script.contains("typeof signals.rn"));
}

#[test]
fn injection_script_preserves_native_tiers_and_shared_provider_contracts() {
    let cases = run_native_tier_and_provider_contract_harness();
    // 旧浏览器开关和线程模式残留不能再注入或剥离原生 service tier。
    assert_eq!(
        cases["withoutNativeTier"]["serviceTier"],
        serde_json::Value::Null
    );
    assert_eq!(
        cases["withoutNativeTier"]["service_tier"],
        serde_json::Value::Null
    );
    assert_eq!(
        cases["customModelNativeTier"]["serviceTier"],
        serde_json::Value::Null
    );
    assert_eq!(cases["customModelNativeTier"]["service_tier"], "priority");
    assert_eq!(
        cases["threadOnlyRequest"]["serviceTier"],
        serde_json::Value::Null
    );
    assert_eq!(
        cases["customModelNativeSnakeTier"]["service_tier"],
        "priority"
    );
    assert_eq!(
        cases["startConversation"]["serviceTier"],
        serde_json::Value::Null
    );
    assert_eq!(
        cases["explicitProjectStartConversation"]["workspaceKind"],
        "project"
    );
    assert_eq!(
        cases["explicitProjectStartConversation"]["projectAssignment"]["projectId"],
        "C:/projects/explicit"
    );
    assert_eq!(
        cases["projectlessStartConversation"]["workspaceKind"],
        "projectless"
    );
    assert_eq!(
        cases["projectlessStartConversation"]["projectlessOutputDirectory"],
        "C:/projectless/outputs"
    );
    assert!(
        cases["projectlessStartConversation"]
            .get("projectAssignment")
            .is_none()
    );
    assert_eq!(
        cases["fetchStartConversation"]["serviceTier"],
        serde_json::Value::Null
    );
    assert_eq!(
        cases["fetchSendCliRequest"]["params"]["serviceTier"],
        serde_json::Value::Null
    );
    assert_eq!(
        cases["fetchSendCliRequest"]["params"]["service_tier"],
        serde_json::Value::Null
    );
    assert_eq!(cases["solFastAvailability"]["supported"], true);
    assert_eq!(cases["solDescriptor"]["defaultReasoningEffort"], "low");
    assert_eq!(
        cases["solDescriptor"]["supportedReasoningEfforts"][4]["reasoningEffort"],
        "max"
    );
    assert_eq!(
        cases["solDescriptor"]["supportedReasoningEfforts"][5]["reasoningEffort"],
        "ultra"
    );
    assert_eq!(cases["dispatcherFromSingleton"], true);
    assert_eq!(cases["dispatcherFromCurrentSingleton"], true);
    assert_eq!(cases["dispatcherFromClass"], true);
    assert_eq!(cases["legacySettingStorage"], true);
    assert_eq!(cases["currentSettingStorage"], true);
    assert_eq!(cases["capabilitySettingStorage"], true);
    assert_eq!(cases["legacyStateApi"], true);
    assert_eq!(cases["currentStateApi"], true);
    assert_eq!(cases["appServerParamsUnchanged"], true);
    assert_eq!(cases["appServerProjectlessParamsUnchanged"], true);
    assert_eq!(cases["appServerSentCount"], 8);
    assert_eq!(cases["serviceTierClientPatched"], true);
    assert_eq!(cases["serviceTierClientSendTier"], "priority");
    assert_eq!(cases["serviceTierClientPrewarmTier"], "priority");
    assert_eq!(cases["retiredClientPatchReplaced"], true);
    assert_eq!(cases["frozenClientPatchSkipped"], true);
    assert_eq!(cases["captureLine"], 1);
    assert_eq!(cases["captureColumn"], 24);
    assert_eq!(cases["captureMissIsNull"], true);
    assert_eq!(cases["prototypePatched"], true);
    assert_eq!(cases["prototypeSendTier"], "priority");
    assert_eq!(cases["prototypePrewarmTier"], "priority");
    assert_eq!(cases["prototypeStateHasClass"], true);
    assert_eq!(
        cases["providerFromMissing"]["modelProvider"],
        "vendor_alpha"
    );
    assert_eq!(cases["providerFromOpenAi"]["modelProvider"], "vendor_alpha");
    assert_eq!(cases["providerFromOtherUnchanged"], true);
    assert_eq!(cases["nonThreadProviderUnchanged"], true);
    assert_eq!(
        cases["providerWithLegacyControlsIgnored"]["modelProvider"],
        "vendor_alpha"
    );
    assert_eq!(cases["appServerProviderOverride"], "vendor_alpha");
    assert_eq!(cases["directThreadStartedId"], "thread-mobile-direct");
    assert_eq!(cases["nestedThreadStartedId"], "thread-mobile-nested");
    assert_eq!(
        cases["browserUseRouteThreadId"],
        "thread-mobile-browser-route"
    );
    assert_eq!(cases["inactiveBrowserUseUnscheduled"], true);
    assert_eq!(cases["remoteRecoveryScheduled"], true);
    assert_eq!(cases["remoteRecoveryThreadId"], "thread-mobile-notify");
    assert_eq!(cases["remoteRecoveryCallCountAfterSuccess"], 1);
    assert_eq!(cases["remoteRecoveryDispatcherInstalled"], true);
    assert_eq!(
        cases["remoteRecoveryDispatcherThreadId"],
        "thread-mobile-dispatcher"
    );
    assert_eq!(
        cases["remoteRecoveryBrowserUseDispatcherThreadId"],
        "thread-mobile-browser-dispatcher"
    );
    assert_eq!(
        cases["remoteRecoveryOutboundRouteThreadId"],
        "thread-mobile-browser-outbound"
    );
    assert_eq!(cases["remoteRecoveryListenerInstalled"], true);
    assert_eq!(
        cases["remoteRecoveryViewEventThreadId"],
        "thread-mobile-view-event"
    );
    assert_eq!(cases["remoteRecoveryRetried"], true);
    assert_eq!(cases["remoteRecoveryRetryAttempts"], json!([0, 1]));
    assert_eq!(cases["openAiSessionProviderUnchanged"], true);
    assert_eq!(cases["openAiRecoveryUnscheduled"], true);
    assert_eq!(cases["openAiPatchRemainsInstalled"], true);
    assert_eq!(cases["openAiNormalizationDisabled"], true);
    assert_eq!(cases["refreshedCustomProviderOverride"], "refreshed_vendor");
    assert_eq!(cases["refreshedOpenAiProvider"], "openai");
    assert_eq!(cases["refreshedPureApiResumeProvider"], "custom");
    assert_eq!(cases["refreshedPureApiResumeModel"], "gpt-5.6-terra");
    assert_eq!(cases["syncDisabledExplicitProvider"], "custom");
    assert_eq!(cases["syncDisabledModelAbsent"], true);
    assert_eq!(cases["failedRefreshProviderUnchanged"], "openai");
    assert_eq!(cases["missingActiveProviderUnchanged"], true);
    assert_eq!(cases["missingActiveRecoveryUnscheduled"], true);
    assert_eq!(cases["pureApiThreadStartProvider"], "custom");
    assert_eq!(cases["pureApiThreadResumeProvider"], "custom");
    assert_eq!(cases["pureApiNativeResumePreserved"], true);
    assert_eq!(cases["pureApiExplicitResumePreserved"], true);
    assert_eq!(cases["officialResumePreserved"], true);
    assert_eq!(cases["pureApiTurnStartProvider"], "custom");
    assert_eq!(cases["pureApiTurnWithoutProviderUnchanged"], true);
    assert_eq!(cases["pureApiOtherProviderUnchanged"], true);
    assert_eq!(cases["pureApiRecoveryUnscheduled"], true);
    assert_eq!(cases["pureOfficialProviderUnchanged"], true);
    assert_eq!(
        cases["modelSwitchCallOrder"],
        json!([
            "thread/start:model-old",
            "turn/start:model-old",
            "turn/start:model-new",
            "turn/start:"
        ])
    );
    assert_eq!(
        cases["hungSettingsForwarded"],
        json!(["instance", "prototype"])
    );
    assert_eq!(
        cases["lateSettingsIgnored"],
        json!(["stale_vendor", "stale_vendor"])
    );
    assert_eq!(cases["turnCompletedBeforeCatalogRead"], true);
    assert_eq!(cases["hungCatalogListReturned"], true);
    assert_eq!(cases["lateCatalogIgnored"], "failed");
    assert_eq!(
        cases["pureApiFilteredModels"],
        json!(["gpt-5.6-sol", "relay-model"])
    );
    assert_eq!(
        cases["pureApiFilteredNames"],
        json!(["gpt-5.6-sol", "relay-model"])
    );
    assert_eq!(
        cases["pureApiFilteredSet"],
        json!(["gpt-5.6-sol", "relay-model"])
    );
    assert_eq!(
        cases["pureApiStatsigFiltered"],
        json!(["gpt-5.6-sol", "relay-model"])
    );
    assert_eq!(
        cases["unfilteredModelScenarios"],
        json!([true, true, true, true, true])
    );
    assert_eq!(cases["pureApiDefaultModel"], "relay-model");
    assert_eq!(cases["pureApiStatsigDefault"], "relay-model");
    assert_eq!(cases["modelsRestoredAfterModeChange"], true);
    assert_eq!(cases["modelsRestoredAfterReinjection"], true);
    assert_eq!(cases["modelsRestoredAfterCatalogFailure"], true);
    assert_eq!(cases["remoteModelsPreservedForSharedCache"], true);
    assert_eq!(cases["remotePrototypeModelsPreserved"], true);
    assert_eq!(cases["unknownHostModelsPreserved"], true);
    assert_eq!(cases["remoteJsonAndMessageModelsPreserved"], true);
    assert_eq!(cases["sessionDeleteOnlyRegistersNativeClient"], true);
    assert_eq!(cases["globalStatsigWithoutHostPreserved"], true);
}

fn run_native_tier_and_provider_contract_harness() -> serde_json::Value {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let script_path = temp.path().join("renderer-inject.js");
    let harness_path = temp.path().join("service-tier-harness.cjs");
    std::fs::write(&script_path, assets::injection_script(57321))
        .expect("injection script should be written");
    let mut harness = std::fs::File::create(&harness_path).expect("harness should be created");
    write!(
        harness,
        r#"
const scriptPath = {script_path};
const store = new Map();
store.set("codexPlusSettings", JSON.stringify({{ serviceTierControls: true }}));
store.set("codexThreadServiceTierOverrides", JSON.stringify({{ version: "1", mode: "global-fast", defaultMode: "fast", entries: {{}} }}));
function node() {{
  return {{
    appendChild() {{}},
    prepend() {{}},
    remove() {{}},
    setAttribute() {{}},
    removeAttribute() {{}},
    toggleAttribute() {{}},
    addEventListener() {{}},
    querySelector() {{ return null; }},
    querySelectorAll() {{ return []; }},
    closest() {{ return null; }},
    classList: {{ add() {{}}, remove() {{}}, toggle() {{}}, contains() {{ return false; }} }},
    dataset: {{}},
    style: {{}},
    children: [],
    isConnected: true,
    textContent: "",
    innerHTML: "",
  }};
}}
globalThis.window = globalThis;
window.__CODEX_PLUS_TEST_SERVICE_TIER__ = true;
const windowListeners = new Map();
window.addEventListener = (type, listener) => windowListeners.set(type, listener);
window.removeEventListener = (type, listener) => {{
  if (windowListeners.get(type) === listener) windowListeners.delete(type);
}};
globalThis.document = {{
  scripts: [],
  documentElement: node(),
  body: node(),
  createElement: () => node(),
  getElementById: () => null,
  querySelector: () => null,
  querySelectorAll: () => [],
  addEventListener() {{}},
  removeEventListener() {{}},
}};
globalThis.localStorage = {{
  getItem: (key) => store.has(key) ? store.get(key) : null,
  setItem: (key, value) => store.set(key, String(value)),
  removeItem: (key) => store.delete(key),
}};
globalThis.location = {{ href: "https://codex.test/thread/thread-12345678", pathname: "/thread/thread-12345678", search: "", hash: "" }};
window.location = globalThis.location;
globalThis.navigator = {{ userAgent: "node-test" }};
globalThis.performance = {{ getEntriesByType: () => [] }};
require(scriptPath);
const api = window.__codexPlusServiceTierTest;
api.setModelCatalog({{ status: "ok", model: "gpt-5.4", default_model: "gpt-5.4", models: ["gpt-5.4", "gpt-5.5"] }});
const withoutNativeTier = api.applyServiceTierOverride("turn/start", {{
  threadId: "thread-12345678",
  model: "gpt-5.4",
  service_tier: null,
}}, "conv-should-not-be-model");

const customModelNativeTier = api.applyServiceTierOverride("turn/start", {{
  threadId: "thread-12345678",
  model: "gpt-4.1",
  service_tier: "priority",
}}, "conv-should-not-be-model");

const threadOnlyRequest = api.applyServiceTierOverride("turn/start", {{
  threadId: "thread-12345678",
  service_tier: null,
}}, "conversation-should-not-be-model");

api.setModelCatalog({{ status: "ok", model: "gpt-4.1", default_model: "gpt-4.1", models: ["gpt-4.1"] }});
const customModelNativeSnakeTier = api.applyServiceTierOverride("turn/start", {{
  threadId: "thread-12345678",
  service_tier: "priority",
}}, "");

api.setModelCatalog({{ status: "ok", model: "gpt-5.5", default_model: "gpt-5.5", models: ["gpt-5.5"] }});
const startConversation = api.requestOverride({{
  type: "start-conversation",
  threadId: "thread-12345678",
  model: "gpt-5.5",
}});
const explicitProjectStartConversation = api.requestOverride({{
  type: "start-conversation",
  threadId: "thread-explicit-project",
  model: "gpt-5.5",
  cwd: "C:/projects/explicit",
  workspaceRoots: ["C:/projects/explicit"],
  workspaceKind: "project",
  projectAssignment: {{ projectKind: "local", projectId: "C:/projects/explicit" }},
}});
const projectlessStartConversation = api.requestOverride({{
  type: "start-conversation",
  threadId: "thread-projectless",
  model: "gpt-5.5",
  cwd: "C:/projectless/work",
  workspaceRoots: ["C:/projectless/work"],
  workspaceKind: "projectless",
  projectlessOutputDirectory: "C:/projectless/outputs",
}});
const fetchStartConversationEnvelope = api.requestOverride({{
  type: "fetch",
  url: "vscode://codex/start-conversation",
  body: JSON.stringify({{
    threadId: "thread-12345678",
    model: "gpt-5.5",
    serviceTier: null,
  }}),
}});
const fetchStartConversation = JSON.parse(fetchStartConversationEnvelope.body);
const fetchSendCliRequestEnvelope = api.requestOverride({{
  type: "fetch",
  url: "vscode://codex/send-cli-request-for-host",
  body: {{
    hostId: "local",
    method: "thread/start",
    params: {{
      threadId: "thread-12345678",
      model: "gpt-5.5",
      service_tier: null,
    }},
  }},
}});
const fetchSendCliRequest = fetchSendCliRequestEnvelope.body;

api.setModelCatalog({{
  status: "ok",
  model: "gpt-5.6-sol",
  default_model: "gpt-5.6-sol",
  models: ["gpt-5.6-sol"],
  modelMetadata: {{
    "gpt-5.6-sol": {{
      displayName: "GPT-5.6-Sol",
      description: "Latest frontier agentic coding model.",
      defaultReasoningEffort: "low",
      supportedReasoningEfforts: ["low", "medium", "high", "xhigh", "max", "ultra"].map((reasoningEffort) => ({{ reasoningEffort }})),
      additionalSpeedTiers: ["fast"],
      serviceTiers: [{{ id: "priority", name: "Fast" }}],
    }},
  }},
}});
const solFastAvailability = api.fastAvailability("gpt-5.6-sol");
api.setModelCatalog({{
  status: "ok",
  model: "gpt-5.6-sol",
  default_model: "gpt-5.6-sol",
  models: ["gpt-5.6-sol"],
  modelMetadata: {{
    "gpt-5.6-sol": {{
      displayName: "GPT-5.6-Sol",
      description: "Latest frontier agentic coding model.",
      defaultReasoningEffort: "low",
      supportedReasoningEfforts: ["low", "medium", "high", "xhigh", "max", "ultra"].map((reasoningEffort) => ({{ reasoningEffort }})),
    }},
  }},
}});
const solDescriptor = api.modelDescriptor("gpt-5.6-sol");
const singletonDispatcher = {{ dispatchMessage() {{}}, subscribe() {{}} }};
const dispatcherFromSingleton = api.dispatcherFromModule({{ current: singletonDispatcher }}) === singletonDispatcher;
const currentSingletonDispatcher = {{ dispatchMessage() {{}}, subscribe() {{}} }};
const dispatcherFromCurrentSingleton = api.dispatcherFromModule({{
  decoy: singletonDispatcher,
  idt: currentSingletonDispatcher,
}}) === currentSingletonDispatcher;
class DispatcherClass {{
  static instance = new DispatcherClass();
  static getInstance() {{ return this.instance; }}
  dispatchMessage() {{}}
}}
const dispatcherFromClass = api.dispatcherFromModule({{ current: DispatcherClass }}) === DispatcherClass.instance;
const legacyGetSetting = async () => "legacy-get";
const legacySetSetting = async () => "legacy-set";
const legacySettingStorageValue = api.settingStorageFromModule({{
  n: legacyGetSetting,
  s: legacySetSetting,
}}, "setting-storage-");
const legacySettingStorage = legacySettingStorageValue.n === legacyGetSetting
  && legacySettingStorageValue.s === legacySetSetting;
const wrongCurrentGetSetting = async () => "wrong-current-get";
const wrongCurrentSetSetting = async () => "wrong-current-set";
const currentGetSetting = async (setting) => {{
  const marker = "get-setting";
  const params = {{ key: setting.key }};
  return marker && params && "current-get";
}};
const currentSetSetting = async (setting, value) => {{
  const marker = "set-setting";
  const params = {{ key: setting.key, value }};
  return marker && params && "current-set";
}};
const currentSettingStorageValue = api.settingStorageFromModule({{
  n: wrongCurrentGetSetting,
  s: wrongCurrentSetSetting,
  jut: currentGetSetting,
  Put: currentSetSetting,
}}, "app-initial-");
const currentSettingStorage = currentSettingStorageValue.n === currentGetSetting
  && currentSettingStorageValue.s === currentSetSetting;
const capabilitySettingStorageValue = api.settingStorageFromModule({{
  randomGetter: currentGetSetting,
  randomSetter: currentSetSetting,
}}, "app-initial-");
const capabilitySettingStorage = capabilitySettingStorageValue.n === currentGetSetting
  && capabilitySettingStorageValue.s === currentSetSetting;
const legacyStateCall = async () => "legacy-state";
const currentStateCall = async () => "current-state";
const legacyStateApi = api.stateApiFromModule({{
  n: legacyStateCall,
  qut: currentStateCall,
}}, "vscode-api-") === legacyStateCall;
const currentStateApi = api.stateApiFromModule({{
  n: legacyStateCall,
  qut: currentStateCall,
}}, "app-initial-") === currentStateCall;
const nativeAppServerParams = {{
  cwd: "C:/native/work",
  workspaceRoots: ["C:/native/work"],
  workspaceKind: "project",
  projectAssignment: {{ projectKind: "local", projectId: "C:/native/work" }},
}};
const nativeProjectlessAppServerParams = {{
  cwd: "C:/native/projectless-work",
  workspaceRoots: ["C:/native/projectless-work"],
  workspaceKind: "projectless",
  projectlessOutputDirectory: "C:/native/projectless-outputs",
}};
const appServerCalls = [];
const appServerClient = {{
  async sendRequest(method, params, options) {{
    appServerCalls.push({{ method, params, options }});
    return {{ ok: true }};
  }},
}};
api.patchAppServerClient(appServerClient);
localStorage.setItem("codexPlusSettings", JSON.stringify({{ serviceTierControls: false }}));

appServerClient.sendRequest("start-conversation", nativeAppServerParams, {{ signal: "native" }}).then(async () => {{
await appServerClient.sendRequest(
  "thread/start",
  nativeProjectlessAppServerParams,
  {{ signal: "native-projectless" }}
);
api.setBackendSettings({{ codexAppServiceTierControls: true }});
localStorage.setItem("codexPlusSettings", JSON.stringify({{ serviceTierControls: true }}));
const serviceTierClientCalls = [];
const serviceTierClient = {{
  async sendRequest(method, params) {{ serviceTierClientCalls.push({{ method, params }}); return {{ ok: true }}; }},
  async prewarmThreadStart(params) {{ serviceTierClientCalls.push({{ method: "prewarm", params }}); return {{ ok: true }}; }},
}};
const serviceTierClientPatched = api.patchAppServerClient(serviceTierClient);
await serviceTierClient.sendRequest("turn/start", {{ threadId: "thread-service-tier", model: "gpt-5.4", serviceTier: "priority" }});
await serviceTierClient.prewarmThreadStart({{ threadId: "thread-service-tier", model: "gpt-5.4", serviceTier: "priority" }});
const serviceTierClientSendTier = serviceTierClientCalls[0]?.params?.serviceTier;
const serviceTierClientPrewarmTier = serviceTierClientCalls[1]?.params?.serviceTier;
// 运行中升级必须替换旧闭包，不能因为旧版本标记而保留旧 Fast 请求覆盖。
const retiredCalls = [];
const retiredOriginal = async (method, params) => {{ retiredCalls.push(params); return params; }};
const retiredClient = {{
  __codexPlusModelRequestPatch: "23",
  __codexPlusModelOriginalSendRequest: retiredOriginal,
  sendRequest: async (method, params) => retiredOriginal(method, {{ ...params, serviceTier: "legacy-forced-fast" }}),
}};
const retiredNativeParams = {{ threadId: "thread-retired-fast", model: "gpt-5.4", serviceTier: "default", service_tier: "priority" }};
api.patchAppServerClient(retiredClient);
await retiredClient.sendRequest("turn/start", retiredNativeParams);
const retiredClientPatchReplaced = retiredCalls[0] === retiredNativeParams
  && retiredCalls[0].serviceTier === "default" && retiredCalls[0].service_tier === "priority";
const frozenClient = Object.preventExtensions({{ async sendRequest() {{ return {{ ok: true }}; }} }});
const frozenClientPatchSkipped = api.patchAppServerClient(frozenClient) === false;
const captureSample = "x" + String.fromCharCode(10) + "async sendRequest(e,t,n){{if(this.dispatchMessage==null)throw Error(`AppServerRequestClient is missing a message dispatcher`);}}";
const captureLocation = api.locateAppServerClientBreakpoint(captureSample);
const captureLine = captureLocation ? captureLocation.lineNumber : -1;
const captureColumn = captureLocation ? captureLocation.columnNumber : -1;
const captureMissIsNull = api.locateAppServerClientBreakpoint("no marker here") === null;
window.__codexPlusAppServerClientClass = class CodexPlusTestClient {{
  async sendRequest(method, params) {{ return {{ method, params }}; }}
  async prewarmThreadStart(params) {{ return {{ prewarm: params }}; }}
}};
const prototypePatched = api.installAppServerClientPrototypePatch();
const protoClient = new window.__codexPlusAppServerClientClass();
const protoTurn = await protoClient.sendRequest("turn/start", {{ threadId: "thread-prototype", model: "gpt-5.4", serviceTier: "priority" }});
const protoPrewarm = await protoClient.prewarmThreadStart({{ threadId: "thread-prototype", model: "gpt-5.4", serviceTier: "priority" }});
const prototypeSendTier = protoTurn && protoTurn.params ? protoTurn.params.serviceTier : null;
const prototypePrewarmTier = protoPrewarm && protoPrewarm.prewarm ? protoPrewarm.prewarm.serviceTier : null;
const prototypeState = api.appServerClientPrototypeState();
const appServerParamsUnchanged = appServerCalls[0]?.params === nativeAppServerParams
  && appServerCalls[0]?.params?.workspaceKind === "project"
  && appServerCalls[0]?.params?.cwd === "C:/native/work"
  && appServerCalls[0]?.params?.projectAssignment?.projectId === "C:/native/work";
const appServerProjectlessParamsUnchanged = appServerCalls[1]?.params === nativeProjectlessAppServerParams
  && appServerCalls[1]?.params?.workspaceKind === "projectless"
  && appServerCalls[1]?.params?.cwd === "C:/native/projectless-work"
  && appServerCalls[1]?.params?.projectlessOutputDirectory === "C:/native/projectless-outputs"
  && !Object.hasOwn(appServerCalls[1]?.params || {{}}, "projectAssignment");
api.setBackendSettings({{
  relayProfilesEnabled: true,
  activeRelayId: "custom-relay",
  activeRelaySessionProvider: "custom",
  activeRelayCodexProvider: "vendor_alpha",
  relayProfiles: [{{ id: "custom-relay", relayMode: "official", officialMixApiKey: true }}],
}});
api.setModelCatalog({{
  status: "ok",
  model: "gpt-5.6-sol",
  default_model: "gpt-5.6-sol",
  model_provider: "relay-ms0ihvx9",
  codex_model_provider: "vendor_alpha",
  models: ["gpt-5.6-sol"],
}});
localStorage.setItem("codexPlusSettings", JSON.stringify({{ serviceTierControls: false }}));
const providerFromMissing = api.applyProviderOverride("thread/start", {{ cwd: "C:/mobile" }});
const providerFromOpenAi = api.applyProviderOverride("thread/start", {{ cwd: "C:/mobile", modelProvider: "openai" }});
const explicitOtherProvider = {{ cwd: "C:/mobile", modelProvider: "other" }};
const providerFromOther = api.applyProviderOverride("thread/start", explicitOtherProvider);
const nonThreadParams = {{ cwd: "C:/mobile", modelProvider: "openai" }};
const nonThreadProviderUnchanged = api.applyProviderOverride("turn/start", nonThreadParams) === nonThreadParams;
const providerWithLegacyControlsIgnored = api.requestOverride({{
  type: "start-conversation",
  cwd: "C:/mobile",
  modelProvider: "openai",
}});
await appServerClient.sendRequest("thread/start", {{ cwd: "C:/mobile", modelProvider: "openai" }}, {{ signal: "mobile" }});
const appServerProviderOverride = appServerCalls[2]?.params?.modelProvider;
const directThreadStartedId = api.remoteSessionStartedThreadId({{
  method: "thread/started",
  params: {{ thread: {{ id: "thread-mobile-direct" }} }},
}});
const nestedThreadStartedId = api.remoteSessionStartedThreadId({{
  type: "mcp-response",
  message: {{ method: "thread/started", params: {{ thread: {{ id: "thread-mobile-nested" }} }} }},
}});
const browserUseRouteThreadId = api.remoteSessionStartedThreadId({{
  type: "browser-use-session-route-capture",
  conversationId: "thread-mobile-browser-route",
}});
const inactiveBrowserUseUnscheduled = api.observeRemoteSessionNotification({{
  type: "browser-sidebar-browser-use-state",
  conversationId: "thread-mobile-browser-inactive",
  isActive: false,
}}) === false;
const remoteRecoveryCalls = [];
const remoteRecoveryDispatcherHandlers = new Map();
const remoteRecoveryDispatcher = {{
  subscribe(type, callback) {{
    remoteRecoveryDispatcherHandlers.set(type, callback);
    return () => remoteRecoveryDispatcherHandlers.delete(type);
  }},
}};
window.__CODEX_PLUS_TEST_REMOTE_RECOVERY__ = (payload, attempt) => {{
  remoteRecoveryCalls.push({{ payload, attempt }});
  return {{ status: "synced", message: "Remote Control session catalog recovery complete" }};
}};
const remoteRecoveryScheduled = api.observeRemoteSessionNotification({{
  response: {{ method: "thread/started", params: {{ thread: {{ id: "thread-mobile-notify" }} }} }},
}});
await new Promise((resolve) => setTimeout(resolve, 500));
const remoteRecoveryCallCountAfterSuccess = remoteRecoveryCalls.length;
const remoteRecoveryDispatcherCalls = [];
window.__CODEX_PLUS_TEST_REMOTE_RECOVERY__ = (payload, attempt) => {{
  remoteRecoveryDispatcherCalls.push({{ payload, attempt }});
  return {{ status: "synced", message: "Remote Control session catalog recovery complete" }};
}};
const remoteRecoveryDispatcherInstalled = api.installRemoteSessionDispatcherSubscription(remoteRecoveryDispatcher);
remoteRecoveryDispatcherHandlers.get("thread/started")?.({{ id: "thread-mobile-dispatcher" }});
await new Promise((resolve) => setTimeout(resolve, 500));
const remoteRecoveryDispatcherThreadId = remoteRecoveryDispatcherCalls[0]?.payload?.thread_id || "";
const remoteRecoveryBrowserUseDispatcherCalls = [];
window.__CODEX_PLUS_TEST_REMOTE_RECOVERY__ = (payload, attempt) => {{
  remoteRecoveryBrowserUseDispatcherCalls.push({{ payload, attempt }});
  return {{ status: "synced", message: "Remote Control session catalog recovery complete" }};
}};
remoteRecoveryDispatcherHandlers.get("browser-sidebar-browser-use-state")?.({{
  conversationId: "thread-mobile-browser-dispatcher",
  isActive: true,
}});
await new Promise((resolve) => setTimeout(resolve, 500));
const remoteRecoveryBrowserUseDispatcherThreadId = remoteRecoveryBrowserUseDispatcherCalls[0]?.payload?.thread_id || "";
const remoteRecoveryOutboundRouteCalls = [];
window.__CODEX_PLUS_TEST_REMOTE_RECOVERY__ = (payload, attempt) => {{
  remoteRecoveryOutboundRouteCalls.push({{ payload, attempt }});
  return {{ status: "synced", message: "Remote Control session catalog recovery complete" }};
}};
const outboundDispatcherMessages = [];
const outboundDispatcher = {{
  __codexServiceTierOriginalDispatchMessage(type, payload) {{
    outboundDispatcherMessages.push({{ type, payload }});
    return true;
  }},
}};
api.dispatchMessage(outboundDispatcher, "browser-use-session-route-capture", {{
  conversationId: "thread-mobile-browser-outbound",
}});
await new Promise((resolve) => setTimeout(resolve, 500));
const remoteRecoveryOutboundRouteThreadId = remoteRecoveryOutboundRouteCalls[0]?.payload?.thread_id || "";
const remoteRecoveryViewEventCalls = [];
window.__CODEX_PLUS_TEST_REMOTE_RECOVERY__ = (payload, attempt) => {{
  remoteRecoveryViewEventCalls.push({{ payload, attempt }});
  return {{ status: "synced", message: "Remote Control session catalog recovery complete" }};
}};
const remoteRecoveryListenerInstalled = api.installRemoteSessionRecoveryListener();
windowListeners.get("codex-message-from-view")?.({{
  detail: {{
    type: "browser-use-session-route-capture",
    conversationId: "thread-mobile-view-event",
  }},
}});
await new Promise((resolve) => setTimeout(resolve, 500));
const remoteRecoveryViewEventThreadId = remoteRecoveryViewEventCalls[0]?.payload?.thread_id || "";
const remoteRecoveryRetryCalls = [];
window.__CODEX_PLUS_TEST_REMOTE_RECOVERY__ = (payload, attempt) => {{
  remoteRecoveryRetryCalls.push({{ payload, attempt }});
  if (attempt === 0) {{
    return {{ status: "synced", message: "Remote Control session recovery already up to date" }};
  }}
  return {{ status: "synced", message: "Remote Control session recovery complete" }};
}};
const remoteRecoveryRetried = api.observeRemoteSessionNotification({{
  response: {{ method: "thread/started", params: {{ thread: {{ id: "thread-mobile-retry" }} }} }},
}});
await new Promise((resolve) => setTimeout(resolve, 500));
const remoteRecoveryRetryAttempts = remoteRecoveryRetryCalls.map((call) => call.attempt);
api.setBackendSettings({{
  relayProfilesEnabled: true,
  activeRelayId: "openai-relay",
  activeRelaySessionProvider: "openai",
  activeRelayCodexProvider: "openai",
  relayProfiles: [{{ id: "openai-relay", relayMode: "official", officialMixApiKey: true }}],
}});
api.setModelCatalog({{
  status: "ok",
  model: "gpt-5.6-sol",
  default_model: "gpt-5.6-sol",
  codex_model_provider: "stale_custom_provider",
  models: ["gpt-5.6-sol"],
}});
const openAiSessionParams = {{ cwd: "C:/mobile", modelProvider: "openai" }};
const openAiSessionProviderUnchanged = api.applyProviderOverride("thread/start", openAiSessionParams) === openAiSessionParams;
const openAiRecoveryUnscheduled = api.observeRemoteSessionNotification({{
  method: "thread/started",
  params: {{ thread: {{ id: "thread-mobile-openai" }} }},
}}) === false;
const openAiPatchRemainsInstalled = api.providerPatchEnabled();
const openAiNormalizationDisabled = !api.providerNormalizationEnabled();
api.setBackendSettings({{
  relayProfilesEnabled: true,
  activeRelayId: "stale-openai-relay",
  activeRelaySessionProvider: "openai",
  activeRelayCodexProvider: "openai",
  relayProfiles: [{{ id: "stale-openai-relay", relayMode: "official", officialMixApiKey: true }}],
}});
api.setModelCatalog({{
  status: "ok",
  model: "gpt-5.6-sol",
  default_model: "gpt-5.6-sol",
  codex_model_provider: "openai",
  models: ["gpt-5.6-sol"],
}});
window.__codexSessionDeleteBridge = async (path) => {{
  if (path === "/settings/get") return {{
    launchMode: "patch",
    enhancementsEnabled: true,
    providerSyncEnabled: true,
    relayProfilesEnabled: true,
    activeRelayId: "refreshed-custom-relay",
    activeRelaySessionProvider: "custom",
    activeRelayCodexProvider: "refreshed_vendor",
    relayProfiles: [{{ id: "refreshed-custom-relay", relayMode: "official", officialMixApiKey: true }}],
  }};
  if (path === "/codex-model-catalog") return {{
    status: "ok",
    model: "gpt-5.6-sol",
    default_model: "gpt-5.6-sol",
    codex_model_provider: "refreshed_vendor",
    models: ["gpt-5.6-sol"],
  }};
  return {{ status: "failed" }};
}};
await appServerClient.sendRequest("thread/start", {{ cwd: "C:/mobile", modelProvider: "openai" }}, {{ signal: "provider-switch" }});
const refreshedCustomProviderOverride = appServerCalls.at(-1)?.params?.modelProvider || "";
api.setBackendSettings({{
  relayProfilesEnabled: true,
  activeRelayId: "stale-custom-relay",
  activeRelaySessionProvider: "custom",
  activeRelayCodexProvider: "stale_custom_provider",
  relayProfiles: [{{ id: "stale-custom-relay", relayMode: "official", officialMixApiKey: true }}],
}});
api.setModelCatalog({{
  status: "ok",
  model: "gpt-5.6-sol",
  default_model: "gpt-5.6-sol",
  codex_model_provider: "stale_custom_provider",
  models: ["gpt-5.6-sol"],
}});
window.__codexSessionDeleteBridge = async (path) => {{
  if (path === "/settings/get") return {{
    launchMode: "patch",
    enhancementsEnabled: true,
    providerSyncEnabled: true,
    relayProfilesEnabled: true,
    activeRelayId: "refreshed-openai-relay",
    activeRelaySessionProvider: "openai",
    activeRelayCodexProvider: "openai",
    relayProfiles: [{{ id: "refreshed-openai-relay", relayMode: "official", officialMixApiKey: true }}],
  }};
  if (path === "/codex-model-catalog") return {{
    status: "ok",
    model: "gpt-5.6-sol",
    default_model: "gpt-5.6-sol",
    codex_model_provider: "stale_custom_provider",
    models: ["gpt-5.6-sol"],
  }};
  return {{ status: "failed" }};
}};
await appServerClient.sendRequest("thread/start", {{ cwd: "C:/mobile", modelProvider: "openai" }}, {{ signal: "openai-switch" }});
const refreshedOpenAiProvider = appServerCalls.at(-1)?.params?.modelProvider || "";
window.__codexSessionDeleteBridge = async (path) => {{
  if (path === "/settings/get") return {{
    launchMode: "patch",
    enhancementsEnabled: true,
    providerSyncEnabled: false,
    relayProfilesEnabled: true,
    activeRelayId: "refreshed-pure-api",
    activeRelaySessionProvider: "custom",
    activeRelayCodexProvider: "custom",
    relayProfiles: [{{ id: "refreshed-pure-api", relayMode: "pureApi", officialMixApiKey: false }}],
  }};
  return {{ status: "failed" }};
}};
await appServerClient.sendRequest("thread/resume", {{
  threadId: "thread-mobile-pure-api-refresh",
  modelProvider: "openai",
  model: "gpt-5.6-terra",
}}, {{ signal: "pure-api-switch" }});
const refreshedPureApiResumeProvider = appServerCalls.at(-1)?.params?.modelProvider || "";
const refreshedPureApiResumeModel = appServerCalls.at(-1)?.params?.model || "";
await appServerClient.sendRequest("thread/resume", {{
  threadId: "thread-mobile-openai-sync-disabled",
  model_provider: "openai",
}}, {{ signal: "pure-api-sync-disabled" }});
const syncDisabledExplicitProvider = appServerCalls.at(-1)?.params?.modelProvider || "";
const syncDisabledModelAbsent = !Object.prototype.hasOwnProperty.call(appServerCalls.at(-1)?.params || {{}}, "model");
delete window.__codexSessionDeleteBridge;
api.setBackendSettings({{
  relayProfilesEnabled: true,
  activeRelayId: "stale-custom-relay",
  activeRelaySessionProvider: "custom",
  activeRelayCodexProvider: "stale_custom_provider",
  relayProfiles: [{{ id: "stale-custom-relay", relayMode: "official", officialMixApiKey: true }}],
}});
window.__codexSessionDeleteBridge = async (path) => {{
  if (path === "/settings/get") throw new Error("settings unavailable");
  return {{ status: "failed" }};
}};
await appServerClient.sendRequest("thread/start", {{ cwd: "C:/mobile", modelProvider: "openai" }}, {{ signal: "provider-refresh-failed" }});
const failedRefreshProviderUnchanged = appServerCalls.at(-1)?.params?.modelProvider || "";
delete window.__codexSessionDeleteBridge;
api.setBackendSettings({{
  relayProfilesEnabled: true,
  activeRelayId: "missing",
  relayProfiles: [{{ id: "eligible", relayMode: "official", officialMixApiKey: true }}],
}});
const missingActiveParams = {{ cwd: "C:/mobile", modelProvider: "openai" }};
const missingActiveProviderUnchanged = api.applyProviderOverride("thread/start", missingActiveParams) === missingActiveParams;
const missingActiveRecoveryUnscheduled = api.observeRemoteSessionNotification({{
  method: "thread/started",
  params: {{ thread: {{ id: "thread-mobile-missing-active" }} }},
}}) === false;
api.setBackendSettings({{
  relayProfilesEnabled: true,
  activeRelayId: "pure-api",
  relayProfiles: [{{ id: "pure-api", relayMode: "pureApi", officialMixApiKey: true }}],
}});
const pureApiParams = {{ cwd: "C:/mobile", modelProvider: "openai" }};
const pureApiThreadStartProvider = api.applyProviderOverride("thread/start", pureApiParams)?.modelProvider;
const pureApiThreadResumeParams = {{
  threadId: "thread-mobile-pure-api",
  model_provider: "openai",
}};
const pureApiThreadResumeProvider = api.applyProviderOverride("thread/resume", pureApiThreadResumeParams)?.modelProvider;
const pureApiNativeResumeParams = {{ threadId: "thread-mobile-native-resume" }};
const pureApiNativeResumePreserved = api.applyProviderOverride("thread/resume", pureApiNativeResumeParams) === pureApiNativeResumeParams;
const explicitResume = {{ threadId: "thread-other-provider", modelProvider: "other", model: "gpt-custom", reasoningEffort: "high" }};
const pureApiExplicitResumePreserved = api.applyProviderOverride("thread/resume", explicitResume) === explicitResume;
const pureApiTurnStartProvider = api.applyProviderOverride("turn/start", {{
  threadId: "thread-mobile-pure-api",
  modelProvider: "openai",
}})?.modelProvider;
const pureApiTurnWithoutProvider = {{ threadId: "thread-mobile-pure-api", model: "gpt-5.6-luna" }};
const pureApiTurnWithoutProviderUnchanged = api.applyProviderOverride("turn/start", pureApiTurnWithoutProvider) === pureApiTurnWithoutProvider;
const pureApiOtherProvider = {{ threadId: "thread-mobile-pure-api", modelProvider: "other" }};
const pureApiOtherProviderUnchanged = api.applyProviderOverride("turn/start", pureApiOtherProvider) === pureApiOtherProvider;
const pureApiRecoveryUnscheduled = api.observeRemoteSessionNotification({{
  method: "thread/started",
  params: {{ thread: {{ id: "thread-mobile-pure-api" }} }},
}}) === false;
api.setBackendSettings({{
  relayProfilesEnabled: true,
  activeRelayId: "official",
  relayProfiles: [{{ id: "official", relayMode: "official", officialMixApiKey: false }}],
}});
const pureOfficialParams = {{ cwd: "C:/mobile", modelProvider: "openai" }};
const pureOfficialProviderUnchanged = api.applyProviderOverride("thread/start", pureOfficialParams) === pureOfficialParams;
const officialResume = {{ threadId: "thread-official", modelProvider: "openai" }};
const officialResumePreserved = api.applyProviderOverride("thread/resume", officialResume) === officialResume;
api.setBackendSettings({{
  relayProfilesEnabled: true,
  activeRelayId: "per-model-context",
  activeRelayCodexProvider: "sub2api",
  relayProfiles: [{{
    id: "per-model-context",
    relayMode: "pureApi",
    officialMixApiKey: true,
    configContents: "model_provider = \"sub2api\"",
    modelWindows: JSON.stringify({{ "model-old": "200000", "model-new": "1000000" }}),
    modelAutoCompact: "{{}}",
    modelMetadata: "{{}}",
  }}],
}});
const modelSwitchCalls = [];
const modelSwitchClient = {{
  async sendRequest(method, params, options) {{
    modelSwitchCalls.push({{ method, params, options }});
    return {{ ok: true }};
  }},
}};
api.patchAppServerClient(modelSwitchClient);
await modelSwitchClient.sendRequest("thread/start", {{
  threadId: "thread-model-context",
  model: "model-old",
}});
await modelSwitchClient.sendRequest("turn/start", {{
  threadId: "thread-model-context",
  model: "model-old",
  input: [],
}});
await modelSwitchClient.sendRequest("turn/start", {{
  threadId: "thread-model-context",
  model: "model-new",
  input: [],
}});
await modelSwitchClient.sendRequest("turn/start", {{
  threadId: "thread-model-context",
  input: [],
}});
const modelSwitchCallOrder = modelSwitchCalls.map((call) => `${{call.method}}:${{call.params?.model || ""}}`);
async function expectNativeRequestCompletes(promise) {{
  let timeoutId;
  try {{
    return await Promise.race([
      promise,
      new Promise((_, reject) => {{ timeoutId = setTimeout(() => reject(new Error("native request remained blocked")), 5000); }}),
    ]);
  }} finally {{ clearTimeout(timeoutId); }}
}}
const hungSettingsForwarded = [];
const lateSettingsIgnored = [];
for (const kind of ["instance", "prototype"]) {{
  api.setBackendSettings({{
    relayProfilesEnabled: true,
    activeRelayId: "hung-settings",
    activeRelayCodexProvider: "stale_vendor",
    relayProfiles: [{{ id: "hung-settings", relayMode: "pureApi", officialMixApiKey: true, configContents: 'model_provider = "stale_vendor"' }}],
  }});
  let resolveSettings;
  window.__codexSessionDeleteBridge = (path) => {{ return path === "/settings/get"
    ? new Promise((resolve) => {{ resolveSettings = resolve; }})
    : Promise.resolve({{ status: "ok" }});
  }};
  const nativeParams = {{ threadId: `hung-settings-${{kind}}`, model: "gpt-5.4", modelProvider: "openai" }};
  const nativeOptions = {{ marker: kind }};
  class HungSettingsClient {{
    async sendRequest(method, params, options) {{
      if (method !== "turn/start" || params.modelProvider !== "openai" || options !== nativeOptions) {{
        throw new Error("failed settings read changed native request");
      }}
      hungSettingsForwarded.push(kind);
      return {{ nativeComplete: true }};
    }}
  }}
  const client = new HungSettingsClient();
  if (kind === "instance") {{
    api.patchAppServerClient(client);
  }} else {{
    delete window.__codexPlusAppServerClientPrototypePatchInstalled;
    window.__codexPlusAppServerClientClass = HungSettingsClient;
    api.installAppServerClientPrototypePatch();
  }}
  await expectNativeRequestCompletes(client.sendRequest("turn/start", nativeParams, nativeOptions));
  resolveSettings({{
    enhancementsEnabled: true,
    activeRelayCodexProvider: "late_vendor",
    relayProfiles: [{{ id: "hung-settings", relayMode: "pureApi", officialMixApiKey: true, configContents: 'model_provider = "late_vendor"' }}],
  }});
  await new Promise(setImmediate);
  lateSettingsIgnored.push(api.applyProviderOverride("thread/start", {{ modelProvider: "openai" }})?.modelProvider);
}}

api.setBackendSettings({{ relayProfilesEnabled: false, codexAppModelWhitelistUnlock: true }});
api.setModelCatalog({{ model: "", default_model: "", models: [] }});
let resolveCatalog;
let catalogReadFinished = false;
window.__codexSessionDeleteBridge = (path) => path === "/codex-model-catalog"
  ? new Promise((resolve) => {{ resolveCatalog = resolve; }})
  : Promise.resolve({{ status: "ok" }});
const catalogRead = api.loadModelCatalog(true).then((result) => {{ catalogReadFinished = true; return result; }});
const catalogClient = {{
  async sendRequest(method) {{ return method === "list-models-for-host" ? {{ data: [] }} : {{ nativeComplete: true }}; }},
}};
api.patchAppServerClient(catalogClient);
const catalogTurn = await expectNativeRequestCompletes(catalogClient.sendRequest("turn/start", {{ threadId: "hung-catalog", model: "gpt-5.4" }}));
const turnCompletedBeforeCatalogRead = catalogTurn.nativeComplete === true && !catalogReadFinished;
const catalogList = await expectNativeRequestCompletes(catalogClient.sendRequest("list-models-for-host", {{}}));
const hungCatalogListReturned = Array.isArray(catalogList.data) && catalogReadFinished;
await catalogRead;
resolveCatalog({{ status: "ok", model: "late-model", models: ["late-model"] }});
await new Promise(setImmediate);
const lateCatalogIgnored = (await api.loadModelCatalog())?.status;
api.setBackendSettings({{
  relayProfilesEnabled: true,
  codexAppModelWhitelistUnlock: true,
  activeRelayId: "filter-profile",
  relayProfiles: [{{ id: "filter-profile", relayMode: "pureApi" }}],
}});
const supplierCatalog = {{ status: "ok", model_provider: "filter-profile", model: "relay-model", default_model: "relay-model", models: ["relay-model", "gpt-5.6-sol"] }};
api.setModelCatalog(supplierCatalog);
const pureApiContainer = {{
  models: [{{ model: "gpt-unavailable" }}, {{ model: "gpt-5.6-sol" }}],
  availableModels: ["gpt-unavailable", "gpt-5.6-sol"],
  available_models: new Set(["gpt-unavailable", "gpt-5.6-sol"]),
  defaultModel: {{ model: "gpt-unavailable" }},
  default_model: "gpt-unavailable",
}};
api.patchModelContainer(pureApiContainer);
const pureApiFilteredModels = pureApiContainer.models.map((item) => item.model);
const pureApiFilteredNames = [...pureApiContainer.availableModels];
const pureApiFilteredSet = [...pureApiContainer.available_models];
const pureApiDefaultModel = pureApiContainer.defaultModel.model;
const statsigContainer = {{ value: {{ available_models: ["gpt-unavailable", "gpt-5.6-sol"], default_model: "gpt-unavailable" }} }};
const pureApiStatsigFiltered = api.patchStatsigModelDynamicConfig(statsigContainer).value.available_models;
const pureApiStatsigDefault = statsigContainer.value.default_model;
api.setBackendSettings({{ relayProfiles: [{{ id: "filter-profile", relayMode: "official" }}] }});
api.patchModelContainer(pureApiContainer);
api.patchStatsigModelDynamicConfig(statsigContainer);
const modelsRestoredAfterModeChange = pureApiContainer.models.some((item) => item.model === "gpt-unavailable")
  && pureApiContainer.availableModels.includes("gpt-unavailable") && pureApiContainer.available_models.has("gpt-unavailable")
  && pureApiContainer.defaultModel.model === "gpt-unavailable" && pureApiContainer.default_model === "gpt-unavailable"
  && statsigContainer.value.available_models.includes("gpt-unavailable") && statsigContainer.value.default_model === "gpt-unavailable";
api.setBackendSettings({{ relayProfiles: [{{ id: "filter-profile", relayMode: "pureApi" }}] }});
api.patchModelContainer(pureApiContainer);
api.setModelCatalog({{ status: "failed", model: "", default_model: "", models: [] }});
api.patchModelContainer(pureApiContainer);
const modelsRestoredAfterCatalogFailure = pureApiContainer.models.some((item) => item.model === "gpt-unavailable")
  && pureApiContainer.defaultModel.model === "gpt-unavailable";
api.setModelCatalog(supplierCatalog);
const unfilteredModelScenarios = [];
for (const scenario of ["official", "mixed", "failed", "not-configured", "stale-profile"]) {{
  api.setBackendSettings({{ relayProfiles: [{{ id: "filter-profile", relayMode: scenario === "official" || scenario === "mixed" ? "official" : "pureApi", officialMixApiKey: scenario === "mixed" }}] }});
  api.setModelCatalog({{ ...supplierCatalog, status: scenario === "failed" ? "failed" : scenario === "not-configured" ? "not_configured" : "ok", model_provider: scenario === "stale-profile" ? "previous-profile" : "filter-profile" }});
  const nativeModels = [{{ model: "gpt-unavailable" }}];
  api.patchModelArray(nativeModels);
  unfilteredModelScenarios.push(nativeModels.some((item) => item.model === "gpt-unavailable"));
}}
api.setBackendSettings({{ relayProfiles: [{{ id: "filter-profile", relayMode: "pureApi" }}] }});
api.setModelCatalog(supplierCatalog);
api.patchModelContainer(pureApiContainer);
delete require.cache[require.resolve(scriptPath)];
require(scriptPath);
const reinjectedApi = window.__codexPlusServiceTierTest;
reinjectedApi.setBackendSettings({{ relayProfilesEnabled: true, codexAppModelWhitelistUnlock: true, activeRelayId: "filter-profile", relayProfiles: [{{ id: "filter-profile", relayMode: "official" }}] }});
reinjectedApi.setModelCatalog(supplierCatalog);
reinjectedApi.patchModelContainer(pureApiContainer);
const modelsRestoredAfterReinjection = pureApiContainer.models.some((item) => item.model === "gpt-unavailable")
  && pureApiContainer.available_models.has("gpt-unavailable") && pureApiContainer.defaultModel.model === "gpt-unavailable";
reinjectedApi.setBackendSettings({{ relayProfiles: [{{ id: "filter-profile", relayMode: "pureApi" }}] }});
const sharedHostModels = [{{ model: "gpt-5.6-sol" }}, {{ model: "remote-qwen" }}];
class ScopedModelClient {{
  constructor(hostId) {{ this.hostId = hostId; }}
  async sendRequest() {{ return {{ data: sharedHostModels }}; }}
}}
const localModelClient = new ScopedModelClient("local");
const remoteModelClient = new ScopedModelClient("ssh:test");
reinjectedApi.patchAppServerClient(localModelClient);
reinjectedApi.patchAppServerClient(remoteModelClient);
await localModelClient.sendRequest("model/list", {{}});
const localRemovedRemote = !sharedHostModels.some((item) => item.model === "remote-qwen");
await remoteModelClient.sendRequest("model/list", {{}});
const remoteModelsPreservedForSharedCache = localRemovedRemote && sharedHostModels.some((item) => item.model === "remote-qwen");
window.__codexPlusAppServerClientClass = class ScopedProtoModelClient {{
  constructor(hostId) {{ this.hostId = hostId; }}
  async sendRequest() {{ return {{ data: sharedHostModels }}; }}
}};
delete window.__codexPlusAppServerClientPrototypePatchInstalled;
reinjectedApi.installAppServerClientPrototypePatch();
await new window.__codexPlusAppServerClientClass("local").sendRequest("list-models-for-host", {{ hostId: "local" }});
await new window.__codexPlusAppServerClientClass("ssh:test").sendRequest("list-models-for-host", {{ hostId: "local" }});
const remotePrototypeModelsPreserved = sharedHostModels.some((item) => item.model === "remote-qwen");
await localModelClient.sendRequest("model/list", {{}});
const unknownModelClient = new ScopedModelClient(undefined);
reinjectedApi.patchAppServerClient(unknownModelClient);
await unknownModelClient.sendRequest("model/list", {{}});
const unknownHostModelsPreserved = sharedHostModels.some((item) => item.model === "remote-qwen");
const remoteJson = {{ hostId: "ssh:test", models: [{{ model: "remote-qwen" }}] }};
await reinjectedApi.patchModelJsonResponse(remoteJson);
reinjectedApi.recordModelListRequest("remote-model-list", "ssh:test");
const remoteMessage = {{ type: "mcp-response", hostId: "ssh:test", message: {{ id: "remote-model-list", result: {{ models: [{{ model: "remote-qwen" }}] }} }} }};
reinjectedApi.patchMcpModelResponseData(remoteMessage);
const remoteJsonAndMessageModelsPreserved = remoteJson.models.some((item) => item.model === "remote-qwen")
  && remoteMessage.message.result.models.some((item) => item.model === "remote-qwen");
const globalStatsigWithoutHost = {{ value: {{ available_models: ["remote-qwen"], default_model: "remote-qwen" }} }};
reinjectedApi.patchStatsigModelDynamicConfig(globalStatsigWithoutHost, "");
const globalStatsigWithoutHostPreserved = globalStatsigWithoutHost.value.available_models.includes("remote-qwen")
  && globalStatsigWithoutHost.value.default_model === "remote-qwen";
reinjectedApi.setBackendSettings({{ relayProfilesEnabled: false, codexAppModelWhitelistUnlock: false, codexAppServiceTierControls: false, codexAppSessionDelete: true }});
window.__codexPlusAppServerClientClass = class DeleteOnlyNativeClient {{
  constructor(hostId) {{ this.hostId = hostId; this.dispatchMessage = () => {{}}; }}
  async sendRequest() {{
    if (!this.dispatchMessage) throw new Error("AppServerRequestClient is missing a message dispatcher");
    return {{ ok: true }};
  }}
}};
delete window.__codexPlusAppServerClientPrototypePatchInstalled;
const deleteOnlyInstalled = reinjectedApi.installAppServerClientPrototypePatch();
const deleteOnlyClient = new window.__codexPlusAppServerClientClass("ssh:delete-only");
await deleteOnlyClient.sendRequest("ping", {{}});
const sessionDeleteOnlyRegistersNativeClient = deleteOnlyInstalled
  && window.__codexPlusNativeHostClients.get("ssh:delete-only")?.ref?.deref() === deleteOnlyClient;
process.stdout.write(JSON.stringify({{
  withoutNativeTier,
  customModelNativeTier,
  threadOnlyRequest,
  customModelNativeSnakeTier,
  startConversation,
  explicitProjectStartConversation,
  projectlessStartConversation,
  fetchStartConversation,
  fetchSendCliRequest,
  solFastAvailability,
  solDescriptor,
  dispatcherFromSingleton,
  dispatcherFromCurrentSingleton,
  dispatcherFromClass,
  legacySettingStorage,
  currentSettingStorage,
  capabilitySettingStorage,
  legacyStateApi,
  currentStateApi,
  appServerParamsUnchanged,
  appServerProjectlessParamsUnchanged,
  appServerSentCount: appServerCalls.length,
  serviceTierClientPatched,
  serviceTierClientSendTier,
  serviceTierClientPrewarmTier,
  retiredClientPatchReplaced,
  frozenClientPatchSkipped,
  captureLine,
  captureColumn,
  captureMissIsNull,
  prototypePatched,
  prototypeSendTier,
  prototypePrewarmTier,
  prototypeStateHasClass: prototypeState.hasClass,
  prototypeStateInstalled: prototypeState.installed !== null,
  providerFromMissing,
  providerFromOpenAi,
  providerFromOtherUnchanged: providerFromOther === explicitOtherProvider,
  nonThreadProviderUnchanged,
  providerWithLegacyControlsIgnored,
  appServerProviderOverride,
  directThreadStartedId,
  nestedThreadStartedId,
  browserUseRouteThreadId,
  inactiveBrowserUseUnscheduled,
  remoteRecoveryScheduled,
  remoteRecoveryThreadId: remoteRecoveryCalls[0]?.payload?.thread_id || "",
  remoteRecoveryCallCountAfterSuccess,
  remoteRecoveryDispatcherInstalled,
  remoteRecoveryDispatcherThreadId,
  remoteRecoveryBrowserUseDispatcherThreadId,
  remoteRecoveryOutboundRouteThreadId,
  remoteRecoveryListenerInstalled,
  remoteRecoveryViewEventThreadId,
  remoteRecoveryRetried,
  remoteRecoveryRetryAttempts,
  openAiSessionProviderUnchanged,
  openAiRecoveryUnscheduled,
  openAiPatchRemainsInstalled,
  openAiNormalizationDisabled,
  refreshedCustomProviderOverride,
  refreshedOpenAiProvider,
  refreshedPureApiResumeProvider,
  refreshedPureApiResumeModel,
  syncDisabledExplicitProvider,
  syncDisabledModelAbsent,
  failedRefreshProviderUnchanged,
  missingActiveProviderUnchanged,
  missingActiveRecoveryUnscheduled,
  pureApiThreadStartProvider,
  pureApiThreadResumeProvider,
  pureApiNativeResumePreserved,
  pureApiExplicitResumePreserved,
  officialResumePreserved,
  pureApiTurnStartProvider,
  pureApiTurnWithoutProviderUnchanged,
  pureApiOtherProviderUnchanged,
  pureApiRecoveryUnscheduled,
  pureOfficialProviderUnchanged,
  modelSwitchCallOrder,
  hungSettingsForwarded,
  lateSettingsIgnored,
  turnCompletedBeforeCatalogRead,
  hungCatalogListReturned,
  lateCatalogIgnored,
  pureApiFilteredModels,
  pureApiFilteredNames,
  pureApiFilteredSet,
  pureApiStatsigFiltered,
  unfilteredModelScenarios,
  pureApiDefaultModel,
  pureApiStatsigDefault,
  modelsRestoredAfterModeChange,
  modelsRestoredAfterReinjection,
  modelsRestoredAfterCatalogFailure,
  remoteModelsPreservedForSharedCache,
  remotePrototypeModelsPreserved,
  unknownHostModelsPreserved,
  remoteJsonAndMessageModelsPreserved,
  sessionDeleteOnlyRegistersNativeClient,
  globalStatsigWithoutHostPreserved,
}}), () => process.exit(0));
}}).catch((error) => {{
  console.error(error);
  process.exit(1);
}});
"#,
        script_path = serde_json::to_string(&script_path.to_string_lossy().to_string())
            .expect("script path should serialize")
    )
    .expect("harness should be written");
    drop(harness);

    let output = Command::new("node")
        .arg(&harness_path)
        .output()
        .expect("node should run service-tier harness");
    assert!(
        output.status.success(),
        "node harness failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("harness stdout should be JSON")
}

#[test]
fn injection_script_leaves_new_threads_to_the_codex_app() {
    let script = assets::injection_script(57321);

    assert!(!script.contains("installCodexProjectlessNewTaskButtons"));
    assert!(!script.contains("loadCodexAppModule(\"projectless-thread-\")"));
    assert!(!script.contains("projectless_thread_start_overridden"));
    assert!(!script.contains("projectless_app_server_start_overridden"));
    assert!(!script.contains("projectless_main_window_home_route_cleared"));
    assert!(!script.contains("hotkey-window-projectless-default-enabled"));
    assert!(script.contains("installCodexServiceTierDispatcherPatch"));
    assert!(script.contains("installAppServerModelRequestPatch"));
    assert!(script.contains("originalSendRequest(method, nextParams, options, ...rest)"));
}

#[test]
fn injection_script_restores_thread_scroll_positions() {
    let script = assets::injection_script(57321);

    assert!(script.contains("threadScrollRestore"));
    assert!(script.contains("codexThreadScroll"));
    assert!(script.contains("installThreadScrollRouteHooks"));
    assert!(script.contains("scheduleThreadScrollSync"));
    assert!(script.contains("localStorage.removeItem(codexThreadScrollKey)"));
}

#[test]
fn manager_ui_exposes_pure_api_relay_mode_button() {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("core crate should live under crates/codex-plus-core");
    let source = read_manager_app_source(repo);
    let commands =
        std::fs::read_to_string(repo.join("apps/codex-plus-manager/src-tauri/src/lib.rs")).unwrap();

    assert!(source.contains("官方混入 API Key"));
    assert!(!source.contains("关闭官方低额度提示"));
    assert!(source.contains("hideOfficialUsageAlert"));
    assert!(source.contains("纯 API"));
    assert!(source.contains("apply_pure_api_injection"));
    assert!(commands.contains("commands::apply_pure_api_injection"));
}

#[test]
fn manager_ui_omits_plugin_auto_expand() {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("core crate should live under crates/codex-plus-core");
    let source = read_manager_app_source(repo);

    assert!(!source.contains("codexAppPluginAutoExpand"));
    assert!(!source.contains("插件列表全量展示"));
}

#[test]
fn cdp_target_deserializes_websocket_field() {
    let target: CdpTarget = serde_json::from_value(json!({
        "id": "page-1",
        "type": "page",
        "title": "Codex",
        "url": "https://codex.test",
        "webSocketDebuggerUrl": "ws://debug",
    }))
    .expect("target should deserialize");

    assert_eq!(target.target_type, "page");
    assert_eq!(
        target.web_socket_debugger_url.as_deref(),
        Some("ws://debug")
    );
}

#[test]
fn runtime_evaluate_params_sets_expected_flags() {
    let params = bridge::runtime_evaluate_params("1 + 1");

    assert_eq!(params["expression"], "1 + 1");
    assert_eq!(params["awaitPromise"], false);
    assert_eq!(params["allowUnsafeEvalBlockedByCSP"], true);
}

#[test]
fn runtime_evaluate_params_return_by_value_sets_flag() {
    let params = bridge::runtime_evaluate_params_return_by_value("({hello:\"world\"})");

    assert_eq!(params["returnByValue"], true);
    assert_eq!(params["awaitPromise"], false);
    assert_eq!(params["allowUnsafeEvalBlockedByCSP"], true);
}

#[test]
fn runtime_evaluate_params_can_await_promise_for_bridge_health_checks() {
    let params = bridge::runtime_evaluate_params_with_await_promise("Promise.resolve(true)", true);

    assert_eq!(params["expression"], "Promise.resolve(true)");
    assert_eq!(params["awaitPromise"], true);
    assert_eq!(params["allowUnsafeEvalBlockedByCSP"], true);
}

#[test]
fn bridge_health_check_script_uses_persisted_real_probe_result() {
    let script = bridge::bridge_health_check_script();

    assert!(script.contains("__codexSessionDeleteBridge"));
    assert!(script.contains("__codexPlusBridgeHealth"));
    assert!(script.contains("lastSuccessAt"));
    assert!(script.contains("lastInjectionAt"));
    assert!(script.contains("lastAttemptAt"));
    assert!(!script.contains("/backend/status"));
}

#[test]
fn bridge_health_check_script_rejects_stale_bridge_after_failed_requests() {
    let script = serde_json::to_string(bridge::bridge_health_check_script())
        .expect("health script should serialize");
    let harness = format!(
        r#"
const vm = require("node:vm");
const source = {script};
const bridge = () => Promise.resolve({{ status: "failed" }});
const run = (health, hasBridge = true) => vm.runInNewContext(source, {{
  window: {{ __codexSessionDeleteBridge: hasBridge ? bridge : null, __codexPlusBridgeHealth: health }},
}});
const now = Date.now();
if (run({{ lastInjectionAt: 0, lastSuccessAt: 1 }}) !== false) process.exit(1);
if (run({{ lastInjectionAt: 0, lastSuccessAt: now }}) !== true) process.exit(2);
if (run({{ lastInjectionAt: now, lastSuccessAt: 0 }}) !== true) process.exit(3);
if (run({{ lastInjectionAt: now - 6000, lastSuccessAt: 0 }}) !== false) process.exit(4);
if (run({{ lastInjectionAt: 1, lastSuccessAt: now - 16000 }}) !== false) process.exit(5);
if (run({{ lastInjectionAt: 0, lastSuccessAt: 0, lastAttemptAt: now }}) !== true) process.exit(7);
if (run({{ lastInjectionAt: 1, lastSuccessAt: now - 16000, lastAttemptAt: now - 16000 }}) !== false) process.exit(8);
if (run({{ lastInjectionAt: now, lastSuccessAt: now }}, false) !== false) process.exit(6);
"#,
        script = script
    );
    let output = Command::new("node")
        .arg("-e")
        .arg(harness)
        .output()
        .expect("node should run bridge health harness");
    assert!(
        output.status.success(),
        "bridge health harness failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn bridge_result_expressions_json_escape_inputs() {
    let resolve = bridge::resolve_bridge_expression("request\"1", &json!({"status": "ok"}))
        .expect("resolve expression should build");
    let reject = bridge::reject_bridge_expression("request\"1", "bad \"value\"")
        .expect("reject expression should build");

    assert_eq!(
        resolve,
        r#"window.__codexSessionDeleteResolve("request\"1", {"status":"ok"})"#
    );
    assert_eq!(
        reject,
        r#"window.__codexSessionDeleteReject("request\"1", "bad \"value\"")"#
    );
}

#[test]
fn pick_page_target_prefers_codex_title_or_url() {
    let targets = vec![
        target(
            "first",
            "page",
            "Other",
            "https://example.test",
            Some("ws://first"),
        ),
        target(
            "second",
            "page",
            "Codex",
            "https://example.test",
            Some("ws://second"),
        ),
        target(
            "third",
            "page",
            "Other",
            "https://codex.test",
            Some("ws://third"),
        ),
    ];

    let picked = pick_page_target(&targets).expect("target should be selected");

    assert_eq!(picked.id, "second");
}

#[test]
fn pick_page_target_leniently_falls_back_to_first_injectable_page() {
    let targets = vec![
        target(
            "browser",
            "browser",
            "Codex",
            "https://codex.test",
            Some("ws://browser"),
        ),
        target(
            "first",
            "page",
            "Other",
            "https://example.test",
            Some("ws://first"),
        ),
        target(
            "second",
            "page",
            "Other 2",
            "https://example.test/2",
            Some("ws://second"),
        ),
    ];

    let picked = pick_page_target(&targets).expect("target should be selected");

    assert_eq!(picked.id, "first");
}

#[test]
fn pick_page_target_rejects_non_pages_and_pages_without_websocket() {
    let targets = vec![
        target(
            "browser",
            "browser",
            "Codex",
            "https://codex.test",
            Some("ws://browser"),
        ),
        target("page-no-ws", "page", "Codex", "https://codex.test", None),
    ];

    let error = pick_page_target(&targets).expect_err("no injectable page should be selected");

    assert!(
        error
            .to_string()
            .contains("No injectable page target found")
    );
}

#[test]
fn pick_injectable_codex_page_target_rejects_non_codex_pages() {
    let targets = vec![
        target(
            "browser",
            "browser",
            "Codex",
            "https://codex.test",
            Some("ws://browser"),
        ),
        target(
            "other-page",
            "page",
            "Other App",
            "https://example.test",
            Some("ws://other"),
        ),
    ];

    let error = pick_injectable_codex_page_target(&targets)
        .expect_err("non-Codex page must not be selected for injection");

    assert!(
        error
            .to_string()
            .contains("No injectable Codex page target found")
    );
}

#[test]
fn pick_injectable_codex_page_target_ignores_embedded_browser_page_named_codex() {
    let targets = vec![
        target(
            "browser-pr",
            "page",
            "Fix Codex++ menu anchoring · Pull Request",
            "https://github.com/BigPizzaV3/CodexPlusPlus/pull/1743",
            Some("ws://browser-pr"),
        ),
        target(
            "main",
            "page",
            "Codex",
            "app://-/index.html",
            Some("ws://main"),
        ),
    ];

    let picked = pick_injectable_codex_page_target(&targets)
        .expect("Codex app page should win over embedded browser content");

    assert_eq!(picked.id, "main");
}

#[test]
fn pick_injectable_codex_page_target_ignores_standalone_manager() {
    let targets = vec![
        target(
            "manager",
            "page",
            "Codex++ 管理工具",
            "http://127.0.0.1:1420/",
            Some("ws://manager"),
        ),
        target(
            "main",
            "page",
            "Codex",
            "app://-/index.html",
            Some("ws://main"),
        ),
    ];

    let picked = pick_injectable_codex_page_target(&targets)
        .expect("native Codex app page should win over the standalone manager");

    assert_eq!(picked.id, "main");
}

#[test]
fn pick_injectable_codex_page_target_rejects_embedded_browser_only_page() {
    let targets = vec![target(
        "browser-pr",
        "page",
        "Fix Codex++ menu anchoring · Pull Request",
        "https://github.com/BigPizzaV3/CodexPlusPlus/pull/1743",
        Some("ws://browser-pr"),
    )];

    let error = pick_injectable_codex_page_target(&targets)
        .expect_err("embedded browser content must not be selected for injection");

    assert!(
        error
            .to_string()
            .contains("No injectable Codex page target found")
    );
}

#[test]
fn pick_injectable_codex_page_target_accepts_chatgpt_desktop_page() {
    let targets = vec![target(
        "chatgpt",
        "page",
        "ChatGPT",
        "https://chatgpt.com/",
        Some("ws://chatgpt"),
    )];

    let picked = pick_injectable_codex_page_target(&targets)
        .expect("ChatGPT desktop page should be selected");

    assert_eq!(picked.id, "chatgpt");
}

#[test]
fn pick_injectable_codex_page_target_accepts_chatgpt_desktop_error_page() {
    let targets = vec![target(
        "chatgpt-error",
        "page",
        "ChatGPT",
        "data:text/html;charset=utf-8,%3Ctitle%3EChatGPT%3C/title%3E",
        Some("ws://chatgpt-error"),
    )];

    let picked = pick_injectable_codex_page_target(&targets)
        .expect("ChatGPT desktop error page should be selected");

    assert_eq!(picked.id, "chatgpt-error");
}

#[test]
fn pick_injectable_codex_page_target_prefers_app_main_over_incidental_codex_page() {
    let targets = vec![
        target(
            "help",
            "page",
            "Using Codex with your ChatGPT plan",
            "https://help.openai.com/en/articles/using-codex",
            Some("ws://help"),
        ),
        target(
            "main",
            "page",
            "Codex",
            "app://-/index.html",
            Some("ws://main"),
        ),
    ];

    let picked = pick_injectable_codex_page_target(&targets)
        .expect("the exact app main renderer should win regardless of target order");

    assert_eq!(picked.id, "main");
}

#[test]
fn avatar_overlay_target_detection_is_narrow() {
    let overlay = target(
        "avatar",
        "page",
        "ChatGPT Avatar Overlay",
        "app://-/index.html?initialRoute=%2Favatar-overlay",
        Some("ws://avatar"),
    );
    let main = target(
        "main",
        "page",
        "ChatGPT",
        "https://chatgpt.com/",
        Some("ws://main"),
    );

    assert!(is_avatar_overlay_page_target(&overlay));
    assert!(!is_primary_codex_page_target(&overlay));
    assert!(!is_avatar_overlay_page_target(&main));
    assert!(is_primary_codex_page_target(&main));
    assert!(!is_avatar_overlay_page_target(&target(
        "external",
        "page",
        "avatar-overlay",
        "https://example.test/avatar-overlay",
        Some("ws://external"),
    )));
}

#[test]
fn primary_target_selection_skips_v1_and_v2_overlay_candidates() {
    let targets = vec![
        target(
            "v1-overlay",
            "page",
            "Codex",
            "app://-/index.html?initialRoute=%2Favatar-overlay",
            Some("ws://v1"),
        ),
        target(
            "v2-overlay",
            "page",
            "Codex",
            "app://-/index.html?initialRoute=/avatar-overlay",
            Some("ws://v2"),
        ),
        target(
            "main",
            "page",
            "Codex",
            "app://-/index.html",
            Some("ws://main"),
        ),
    ];

    let selected = pick_injectable_codex_page_target(&targets).unwrap();

    assert_eq!(selected.id, "main");
}

#[test]
fn quick_chat_target_detection_is_narrow() {
    for url in [
        "app://-/index.html?initialRoute=%2Fchatgpt%2Fquick-chat",
        "app://-/index.html?initialRoute=/chatgpt/quick-chat",
        "app://-/index.html?initialRoute=%2Fchatgpt%2Fquick-chat-prewarm",
        "app://-/index.html?initialRoute=/chatgpt/quick-chat-prewarm",
        "app://-/index.html?initialRoute=%2Fchatgpt%2Fquick-chat%2Fconversation-123",
        "app://-/index.html?initialRoute=/chatgpt/quick-chat/conversation-123",
    ] {
        let quick_chat = target("quick-chat", "page", "Codex", url, Some("ws://quick-chat"));

        assert!(is_quick_chat_page_target(&quick_chat));
        assert!(!is_primary_codex_page_target(&quick_chat));
    }

    assert!(!is_quick_chat_page_target(&target(
        "external",
        "page",
        "Codex",
        "https://example.test/chatgpt/quick-chat-prewarm",
        Some("ws://external"),
    )));
    assert!(!is_quick_chat_page_target(&target(
        "other-param",
        "page",
        "Codex",
        "app://-/index.html?next=initialRoute%3D%252Fchatgpt%252Fquick-chat-prewarm",
        Some("ws://other-param"),
    )));
    assert!(!is_quick_chat_page_target(&target(
        "similar-route",
        "page",
        "Codex",
        "app://-/index.html?initialRoute=%2Fchatgpt%2Fquick-chatty",
        Some("ws://similar-route"),
    )));
}

#[test]
fn primary_target_selection_skips_quick_chat_candidate() {
    let targets = vec![
        target(
            "quick-chat",
            "page",
            "Codex",
            "app://-/index.html?initialRoute=%2Fchatgpt%2Fquick-chat%2Fconversation-123",
            Some("ws://quick-chat"),
        ),
        target(
            "quick-chat-prewarm",
            "page",
            "Codex",
            "app://-/index.html?initialRoute=%2Fchatgpt%2Fquick-chat-prewarm",
            Some("ws://quick-chat-prewarm"),
        ),
        target(
            "main",
            "page",
            "Codex",
            "app://-/index.html",
            Some("ws://main"),
        ),
    ];

    let selected = pick_injectable_codex_page_target(&targets).unwrap();

    assert_eq!(selected.id, "main");
}

#[test]
fn quick_chat_only_target_is_not_injectable_as_codex_main_page() {
    let targets = vec![target(
        "quick-chat",
        "page",
        "Codex",
        "app://-/index.html?initialRoute=%2Fchatgpt%2Fquick-chat-prewarm",
        Some("ws://quick-chat"),
    )];

    let error = pick_injectable_codex_page_target(&targets)
        .expect_err("Quick Chat helper renderer must not be selected for injection");

    assert!(
        error
            .to_string()
            .contains("No injectable Codex page target found")
    );
}

#[test]
fn pick_injectable_codex_page_target_requires_websocket() {
    let targets = vec![target("codex", "page", "Codex", "https://codex.test", None)];

    let error = pick_injectable_codex_page_target(&targets)
        .expect_err("Codex page without websocket must not be selected for injection");

    assert!(
        error
            .to_string()
            .contains("No injectable Codex page target found")
    );
}

#[tokio::test]
async fn list_targets_can_query_ipv6_loopback_cdp_endpoint() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Windows 环境可能禁用 IPv6 loopback 访问；不可用时跳过这个环境专用回归。
    let probe_listener = TcpListener::bind("[::1]:0")
        .await
        .expect("IPv6 loopback listener should bind");
    let probe_addr = probe_listener.local_addr().unwrap();
    if TcpStream::connect(probe_addr).await.is_err() {
        return;
    }
    drop(probe_listener);

    // 不能把一次 readable 通知当成完整的 GET。让 HTTP 服务端读完请求再应答，
    // 同时校验实际访问的是这个 IPv6 监听者，避免并行用例在同号 IPv4 端口上造成假阳性。
    let listener =
        std::net::TcpListener::bind("[::1]:0").expect("IPv6 loopback listener should bind");
    let server = MockServer::builder().listener(listener).start().await;
    let port = server.address().port();
    let websocket = format!("ws://[::1]:{port}/devtools/page/page-1");
    Mock::given(method("GET"))
        .and(path("/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": "page-1",
            "type": "page",
            "title": "Codex",
            "url": "app://-/index.html",
            "webSocketDebuggerUrl": websocket,
        }])))
        .expect(1)
        .mount(&server)
        .await;

    let targets = list_targets(port)
        .await
        .expect("CDP target query should fall back to IPv6 loopback");

    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].id, "page-1");
    assert_eq!(
        targets[0].web_socket_debugger_url.as_deref(),
        Some(websocket.as_str())
    );
}

#[tokio::test]
async fn install_bridge_routes_binding_while_waiting_for_command_response() {
    ensure_bridge_test_settings();
    // 诊断日志路径是进程级状态，与其它测试模块串行。
    let _state = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let log_path = temp.path().join("codex-plus.log");
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(Some(log_path.clone()));
    let (url, request_rx) = spawn_cdp_server(|mut socket| async move {
        acknowledge_page_enable(&mut socket).await;
        let mut capability = None;
        for expected_id in 1..=4 {
            let command = recv_json(&mut socket).await;
            assert_eq!(command["id"], expected_id);
            if expected_id == 4 {
                capability = Some(bridge_capability_from_install_command(&command));
            }
            send_json(&mut socket, json!({ "id": expected_id, "result": {} })).await;
        }
        let capability = capability.expect("bridge capability should be captured");

        let evaluate = recv_json(&mut socket).await;
        assert_eq!(evaluate["id"], 5);
        assert_eq!(evaluate["method"], "Runtime.evaluate");
        send_json(
            &mut socket,
            binding_called(
                &capability,
                "request-1",
                "delete",
                json!({ "target": "session" }),
            ),
        )
        .await;
        send_json(&mut socket, json!({ "id": 5, "result": {} })).await;

        let response = recv_json(&mut socket).await;
        assert_eq!(response["method"], "Runtime.evaluate");
        assert!(
            response["params"]["expression"]
                .as_str()
                .expect("expression should be string")
                .contains("__codexSessionDeleteResolve")
        );
        send_json(&mut socket, json!({ "id": response["id"], "result": {} })).await;
        close_socket(&mut socket).await;
    })
    .await;

    let handled = Arc::new(AtomicBool::new(false));
    let handler = {
        let handled = Arc::clone(&handled);
        Arc::new(move |path: String, payload: serde_json::Value| {
            let handled = Arc::clone(&handled);
            Box::pin(async move {
                assert_eq!(path, "delete");
                assert_eq!(payload["target"], "session");
                handled.store(true, Ordering::SeqCst);
                Ok(json!({ "status": "ok" }))
            })
                as Pin<Box<dyn Future<Output = anyhow::Result<serde_json::Value>> + Send>>
        })
    };

    tokio::time::timeout(
        Duration::from_secs(2),
        install_test_bridge(&url, BRIDGE_BINDING_NAME, handler, &[]),
    )
    .await
    .expect("bridge should not hang while processing interleaved binding call")
    .expect("bridge should keep processing interleaved binding call");
    request_rx
        .await
        .expect("server task should finish without panicking");
    assert!(handled.load(Ordering::SeqCst));
    let contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(contents.contains("bridge.resolve_start"));
    assert!(contents.contains("bridge.resolve_ok"));
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(None);
}

#[tokio::test]
async fn install_bridge_isolates_preload_syntax_errors_before_registration() {
    let root = tempfile::tempdir().unwrap();
    let broken = root.path().join("broken.js");
    let working = root.path().join("working.js");
    std::fs::write(&broken, "const broken = ;").unwrap();
    std::fs::write(&working, "window.good = codexPlusPreload.id;").unwrap();
    let scripts = codex_plus_core::extension_launch::preload_document_scripts(&[
        (
            "user:broken".into(),
            "broken".into(),
            json!({}),
            vec![broken],
        ),
        (
            "user:working".into(),
            "working".into(),
            json!({}),
            vec![working],
        ),
    ]);
    let (url, finished) = spawn_cdp_server(|mut socket| async move {
        acknowledge_bridge_install(&mut socket).await;
        for broken in [true, false] {
            let compile = recv_json(&mut socket).await;
            assert_eq!(compile["method"], "Runtime.compileScript");
            assert_eq!(compile["params"]["persistScript"], false);
            let result = if broken {
                json!({"exceptionDetails":{"text":"SyntaxError"}})
            } else {
                json!({})
            };
            send_json(&mut socket, json!({"id":compile["id"], "result":result})).await;
            let add = recv_json(&mut socket).await;
            assert_eq!(add["method"], "Page.addScriptToEvaluateOnNewDocument");
            let source = add["params"]["source"].as_str().unwrap();
            assert!(!source.contains("new Function"));
            assert!(!source.contains("const broken = ;"));
            if broken {
                assert!(
                    source.contains("user:broken") && source.contains("__codexPlusPreloadErrors")
                );
            } else {
                assert!(source.contains("window.good = codexPlusPreload.id;"));
            }
            send_json(&mut socket, json!({"id":add["id"], "result":{}})).await;
            let evaluate = recv_json(&mut socket).await;
            assert_eq!(evaluate["method"], "Runtime.evaluate");
            assert_eq!(evaluate["params"]["expression"], source);
            send_json(&mut socket, json!({"id":evaluate["id"], "result":{}})).await;
        }
    })
    .await;
    install_test_bridge(&url, BRIDGE_BINDING_NAME, noop_handler(), &scripts)
        .await
        .unwrap();
    finished.await.unwrap();
}

#[tokio::test]
async fn install_bridge_immediately_evaluates_new_document_scripts() {
    let (url, request_rx) = spawn_cdp_server(|mut socket| async move {
        acknowledge_page_enable(&mut socket).await;
        for expected_id in 1..=5 {
            let command = recv_json(&mut socket).await;
            assert_eq!(command["id"], expected_id);
            send_json(&mut socket, json!({ "id": expected_id, "result": {} })).await;
        }

        let add_main = recv_json(&mut socket).await;
        assert_eq!(add_main["method"], "Page.addScriptToEvaluateOnNewDocument");
        assert_eq!(add_main["params"]["source"], "window.mainInjected = true;");
        send_json(&mut socket, json!({ "id": add_main["id"], "result": {} })).await;

        let eval_main = recv_json(&mut socket).await;
        assert_eq!(eval_main["method"], "Runtime.evaluate");
        assert_eq!(
            eval_main["params"]["expression"],
            "window.mainInjected = true;"
        );
        send_json(&mut socket, json!({ "id": eval_main["id"], "result": {} })).await;

        let add_user = recv_json(&mut socket).await;
        assert_eq!(add_user["method"], "Page.addScriptToEvaluateOnNewDocument");
        assert_eq!(add_user["params"]["source"], "window.userInjected = true;");
        send_json(&mut socket, json!({ "id": add_user["id"], "result": {} })).await;

        let eval_user = recv_json(&mut socket).await;
        assert_eq!(eval_user["method"], "Runtime.evaluate");
        assert_eq!(
            eval_user["params"]["expression"],
            "window.userInjected = true;"
        );
        send_json(&mut socket, json!({ "id": eval_user["id"], "result": {} })).await;

        close_socket(&mut socket).await;
    })
    .await;

    tokio::time::timeout(
        Duration::from_secs(2),
        install_test_bridge(
            &url,
            BRIDGE_BINDING_NAME,
            noop_handler(),
            &[
                "window.mainInjected = true;".to_string(),
                "window.userInjected = true;".to_string(),
            ],
        ),
    )
    .await
    .expect("bridge should not hang while evaluating new document scripts")
    .expect("bridge should evaluate new document scripts immediately");
    request_rx
        .await
        .expect("server task should finish without panicking");
}

#[tokio::test]
async fn install_bridge_rolls_back_when_bridge_or_document_script_throws() {
    for fail_at in 1..=2 {
        let (url, done) = spawn_cdp_server(move |mut socket| async move {
            acknowledge_page_enable(&mut socket).await;
            let mut registered = 0;
            loop {
                let command = recv_json(&mut socket).await;
                let mut result = json!({});
                let mut failed = false;
                match command["method"].as_str().unwrap() {
                    "Page.addScriptToEvaluateOnNewDocument" => {
                        registered += 1;
                        result = json!({"identifier": registered.to_string()});
                    }
                    "Runtime.evaluate" if registered == fail_at => {
                        result = json!({"exceptionDetails": {"text": "private-fixture"}});
                        failed = true;
                    }
                    _ => {}
                }
                send_json(&mut socket, json!({"id": command["id"], "result": result})).await;
                if failed {
                    break;
                }
            }
            for index in 1..=fail_at {
                let remove = recv_json(&mut socket).await;
                assert_eq!(remove["method"], "Page.removeScriptToEvaluateOnNewDocument");
                assert_eq!(remove["params"]["identifier"], index.to_string());
            }
        })
        .await;
        let scripts = ["fixture".to_string()];
        let error = install_test_bridge(&url, BRIDGE_BINDING_NAME, noop_handler(), &scripts)
            .await
            .expect_err("a renderer exception must fail installation");
        assert!(error.to_string().contains("Runtime.evaluate"));
        assert!(!format!("{error:#}").contains("private-fixture"));
        tokio::time::timeout(Duration::from_secs(2), done)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn install_bridge_returns_after_installing_and_keeps_message_pump_alive() {
    let (url, request_rx) = spawn_cdp_server(|mut socket| async move {
        acknowledge_page_enable(&mut socket).await;
        let mut capability = None;
        for expected_id in 1..=5 {
            let command = recv_json(&mut socket).await;
            assert_eq!(command["id"], expected_id);
            if expected_id == 4 {
                capability = Some(bridge_capability_from_install_command(&command));
            }
            send_json(&mut socket, json!({ "id": expected_id, "result": {} })).await;
        }
        let capability = capability.expect("bridge capability should be captured");

        let add_script = recv_json(&mut socket).await;
        assert_eq!(
            add_script["method"],
            "Page.addScriptToEvaluateOnNewDocument"
        );
        send_json(&mut socket, json!({ "id": add_script["id"], "result": {} })).await;

        let eval_script = recv_json(&mut socket).await;
        assert_eq!(eval_script["method"], "Runtime.evaluate");
        send_json(
            &mut socket,
            json!({ "id": eval_script["id"], "result": {} }),
        )
        .await;

        send_json(
            &mut socket,
            binding_called(&capability, "after-return", "status", json!({})),
        )
        .await;

        let resolve = recv_json(&mut socket).await;
        assert!(
            resolve["params"]["expression"]
                .as_str()
                .expect("expression should be string")
                .contains("after-return")
        );
        send_json(&mut socket, json!({ "id": resolve["id"], "result": {} })).await;
        close_socket(&mut socket).await;
    })
    .await;

    let handled = Arc::new(AtomicBool::new(false));
    let handler = {
        let handled = Arc::clone(&handled);
        Arc::new(move |_path: String, _payload: serde_json::Value| {
            let handled = Arc::clone(&handled);
            Box::pin(async move {
                handled.store(true, Ordering::SeqCst);
                Ok(json!({ "status": "ok" }))
            })
                as Pin<Box<dyn Future<Output = anyhow::Result<serde_json::Value>> + Send>>
        })
    };

    tokio::time::timeout(
        Duration::from_secs(2),
        install_test_bridge(
            &url,
            BRIDGE_BINDING_NAME,
            handler,
            &["window.ready = true;".to_string()],
        ),
    )
    .await
    .expect("bridge install should return after setup")
    .expect("bridge install should succeed");

    request_rx
        .await
        .expect("server task should finish without panicking");
    assert!(handled.load(Ordering::SeqCst));
}

#[tokio::test]
async fn install_bridge_command_error_mentions_method_and_id() {
    let (url, request_rx) = spawn_cdp_server(|mut socket| async move {
        acknowledge_page_enable(&mut socket).await;
        let command = recv_json(&mut socket).await;
        assert_eq!(command["method"], "Runtime.enable");
        send_json(
            &mut socket,
            json!({
                "id": command["id"],
                "error": { "code": -32000, "message": "Runtime disabled" },
            }),
        )
        .await;
        close_socket(&mut socket).await;
    })
    .await;

    let handler = noop_handler();
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        install_test_bridge(&url, BRIDGE_BINDING_NAME, handler, &[]),
    )
    .await
    .expect("bridge should not hang on CDP error response")
    .expect_err("CDP error response should fail install");
    let message = error.to_string();

    request_rx
        .await
        .expect("server task should finish without panicking");
    assert!(message.contains("Runtime.enable"), "{message}");
    assert!(message.contains("id 1"), "{message}");
    assert!(message.contains("Runtime disabled"), "{message}");
}

#[tokio::test]
async fn install_bridge_rejects_bad_payload_with_id_and_continues_after_unparseable_payload() {
    let (url, request_rx) = spawn_cdp_server(|mut socket| async move {
        acknowledge_page_enable(&mut socket).await;
        let mut capability = None;
        for expected_id in 1..=5 {
            let command = recv_json(&mut socket).await;
            assert_eq!(command["id"], expected_id);
            if expected_id == 4 {
                capability = Some(bridge_capability_from_install_command(&command));
            }
            send_json(&mut socket, json!({ "id": expected_id, "result": {} })).await;
        }
        let capability = capability.expect("bridge capability should be captured");

        send_json(
            &mut socket,
            json!({
                "method": "Runtime.bindingCalled",
                "params": { "payload": "{\"id\":\"bad-1\",\"payload\":{}" },
            }),
        )
        .await;
        send_json(
            &mut socket,
            json!({
                "method": "Runtime.bindingCalled",
                "params": { "payload": "not json" },
            }),
        )
        .await;
        send_json(
            &mut socket,
            binding_called(&capability, "ok-1", "delete", json!({})),
        )
        .await;

        let reject = recv_json(&mut socket).await;
        assert!(
            reject["params"]["expression"]
                .as_str()
                .expect("expression should be string")
                .contains("__codexSessionDeleteReject")
        );
        assert!(
            reject["params"]["expression"]
                .as_str()
                .expect("expression should be string")
                .contains("bad-1")
        );
        send_json(&mut socket, json!({ "id": reject["id"], "result": {} })).await;

        let resolve = recv_json(&mut socket).await;
        assert!(
            resolve["params"]["expression"]
                .as_str()
                .expect("expression should be string")
                .contains("__codexSessionDeleteResolve")
        );
        assert!(
            resolve["params"]["expression"]
                .as_str()
                .expect("expression should be string")
                .contains("ok-1")
        );
        send_json(&mut socket, json!({ "id": resolve["id"], "result": {} })).await;
        close_socket(&mut socket).await;
    })
    .await;

    tokio::time::timeout(
        Duration::from_secs(2),
        install_test_bridge(&url, BRIDGE_BINDING_NAME, noop_handler(), &[]),
    )
    .await
    .expect("bridge should not hang after bad payload")
    .expect("bad payloads should not terminate the bridge loop");
    request_rx
        .await
        .expect("server task should finish without panicking");
}

#[tokio::test]
async fn install_bridge_queues_consecutive_bindings_without_recursive_dispatch() {
    let (url, request_rx) = spawn_cdp_server(|mut socket| async move {
        acknowledge_page_enable(&mut socket).await;
        let mut capability = None;
        for expected_id in 1..=5 {
            let command = recv_json(&mut socket).await;
            assert_eq!(command["id"], expected_id);
            if expected_id == 4 {
                capability = Some(bridge_capability_from_install_command(&command));
            }
            send_json(&mut socket, json!({ "id": expected_id, "result": {} })).await;
        }
        let capability = capability.expect("bridge capability should be captured");

        for request_id in ["first", "second", "third"] {
            send_json(
                &mut socket,
                binding_called(
                    &capability,
                    request_id,
                    "delete",
                    json!({ "request": request_id }),
                ),
            )
            .await;
        }

        let first = recv_json(&mut socket).await;
        assert_eq!(first["method"], "Runtime.evaluate");
        assert_expression_contains_request(&first, "first");
        let second = recv_json(&mut socket).await;
        assert_eq!(second["method"], "Runtime.evaluate");
        assert_expression_contains_request(&second, "second");
        assert_ne!(second["id"], first["id"]);

        let third = recv_json(&mut socket).await;
        assert_eq!(third["method"], "Runtime.evaluate");
        assert_expression_contains_request(&third, "third");
        assert_ne!(third["id"], first["id"]);
        assert_ne!(third["id"], second["id"]);

        close_socket(&mut socket).await;
    })
    .await;

    let handler = Arc::new(|_path: String, payload: serde_json::Value| {
        Box::pin(async move { Ok(json!({ "status": "ok", "request": payload["request"] })) })
            as Pin<Box<dyn Future<Output = anyhow::Result<serde_json::Value>> + Send>>
    });

    tokio::time::timeout(
        Duration::from_secs(2),
        install_test_bridge(&url, BRIDGE_BINDING_NAME, handler, &[]),
    )
    .await
    .expect("bridge should not hang while draining queued binding calls")
    .expect("bridge should process queued binding calls");
    request_rx
        .await
        .expect("server task should finish without panicking");
}

#[tokio::test]
async fn install_bridge_does_not_wait_for_resolve_runtime_evaluate_ack() {
    let (url, request_rx) = spawn_cdp_server(|mut socket| async move {
        acknowledge_page_enable(&mut socket).await;
        let mut capability = None;
        for expected_id in 1..=5 {
            let command = recv_json(&mut socket).await;
            assert_eq!(command["id"], expected_id);
            if expected_id == 4 {
                capability = Some(bridge_capability_from_install_command(&command));
            }
            send_json(&mut socket, json!({ "id": expected_id, "result": {} })).await;
        }
        let capability = capability.expect("bridge capability should be captured");

        send_json(
            &mut socket,
            binding_called(&capability, "first", "/backend/status", json!({})),
        )
        .await;
        let first_resolve = recv_json(&mut socket).await;
        assert_eq!(first_resolve["method"], "Runtime.evaluate");
        assert_expression_contains_request(&first_resolve, "first");

        send_json(
            &mut socket,
            binding_called(&capability, "second", "/backend/status", json!({})),
        )
        .await;
        let second_resolve =
            tokio::time::timeout(Duration::from_millis(500), recv_json(&mut socket))
                .await
                .expect(
                    "second resolve should be sent without waiting for first Runtime.evaluate ack",
                );
        assert_eq!(second_resolve["method"], "Runtime.evaluate");
        assert_expression_contains_request(&second_resolve, "second");
        close_socket(&mut socket).await;
    })
    .await;

    let handler = Arc::new(|_path: String, _payload: serde_json::Value| {
        Box::pin(async { Ok(json!({ "status": "ok" })) })
            as Pin<Box<dyn Future<Output = anyhow::Result<serde_json::Value>> + Send>>
    });

    tokio::time::timeout(
        Duration::from_secs(2),
        install_test_bridge(&url, BRIDGE_BINDING_NAME, handler, &[]),
    )
    .await
    .expect("bridge install should not wait for resolve ack")
    .expect("bridge install should survive missing resolve ack");
    request_rx
        .await
        .expect("server task should finish without panicking");
}

#[tokio::test]
async fn install_bridge_keeps_status_responsive_while_generate_is_pending() {
    let generate_started = Arc::new(Notify::new());
    let release_generate = Arc::new(Notify::new());
    let server_generate_started = Arc::clone(&generate_started);
    let server_release_generate = Arc::clone(&release_generate);
    let (url, request_rx) = spawn_cdp_server(move |mut socket| async move {
        let capability = acknowledge_bridge_install(&mut socket).await;

        send_json(
            &mut socket,
            binding_called(&capability, "generate", "/stepwise/generate", json!({})),
        )
        .await;
        tokio::time::timeout(
            Duration::from_millis(500),
            server_generate_started.notified(),
        )
        .await
        .expect("generate handler should start before the status probe");

        send_json(
            &mut socket,
            binding_called(&capability, "status", "/backend/status", json!({})),
        )
        .await;

        let status_resolve =
            tokio::time::timeout(Duration::from_millis(500), recv_json(&mut socket))
                .await
                .expect("status should resolve while generate remains pending");
        assert_eq!(status_resolve["method"], "Runtime.evaluate");
        assert_expression_contains_request(&status_resolve, "status");

        server_release_generate.notify_one();
        let generate_resolve = recv_json(&mut socket).await;
        assert_eq!(generate_resolve["method"], "Runtime.evaluate");
        assert_expression_contains_request(&generate_resolve, "generate");
        close_socket(&mut socket).await;
    })
    .await;

    let handler_generate_started = Arc::clone(&generate_started);
    let handler_release_generate = Arc::clone(&release_generate);
    let handler = Arc::new(move |path: String, _payload: serde_json::Value| {
        let generate_started = Arc::clone(&handler_generate_started);
        let release_generate = Arc::clone(&handler_release_generate);
        Box::pin(async move {
            if path == "/stepwise/generate" {
                generate_started.notify_one();
                release_generate.notified().await;
            }
            Ok(json!({ "status": "ok", "path": path }))
        }) as Pin<Box<dyn Future<Output = anyhow::Result<serde_json::Value>> + Send>>
    });

    tokio::time::timeout(
        Duration::from_secs(2),
        install_test_bridge(&url, BRIDGE_BINDING_NAME, handler, &[]),
    )
    .await
    .expect("bridge install should return while generate is pending")
    .expect("bridge install should start the concurrent message pump");
    request_rx
        .await
        .expect("server task should finish without panicking");
}

#[tokio::test]
async fn superseded_bridge_session_stops_answering_binding_calls() {
    let (url, stale_rx, fresh_rx) = spawn_two_session_cdp_server().await;

    install_test_bridge(&url, BRIDGE_BINDING_NAME, noop_handler(), &[])
        .await
        .expect("first bridge install should succeed");
    install_test_bridge(&url, BRIDGE_BINDING_NAME, noop_handler(), &[])
        .await
        .expect("second bridge install should succeed");

    let stale_resolved = stale_rx
        .await
        .expect("stale server task should finish without panicking");
    assert!(
        !stale_resolved,
        "superseded session must not resolve bridge requests"
    );
    fresh_rx
        .await
        .expect("fresh server task should finish without panicking");
}

/// 被顶替的旧会话不能依赖"socket 再收到消息"来发现 generation 过期：
/// bridge 失效场景下旧 socket 不会再有任何消息（binding 事件只投递给最新会话），
/// 旧会话必须靠 generation 轮询在一个间隔内主动关闭，否则会带着
/// Runtime.enable 订阅与脚本注册无限期滞留（issue #2169 的会话堆积来源）。
#[tokio::test]
async fn superseded_bridge_session_closes_socket_without_incoming_messages() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    let url = websocket_url(address);
    let (stale_closed_tx, stale_closed_rx) = oneshot::channel();
    let (fresh_alive_tx, fresh_alive_rx) = oneshot::channel();

    tokio::spawn(async move {
        let (stale_stream, _) = listener
            .accept()
            .await
            .expect("stale client should connect");
        let mut stale = accept_async(stale_stream)
            .await
            .expect("stale websocket should upgrade");
        let _stale_capability = acknowledge_bridge_install(&mut stale).await;

        let (fresh_stream, _) = listener
            .accept()
            .await
            .expect("fresh client should connect");
        let mut fresh = accept_async(fresh_stream)
            .await
            .expect("fresh websocket should upgrade");
        let fresh_capability = acknowledge_bridge_install(&mut fresh).await;

        // 旧会话会先移除自己注册的 new-document 脚本，再由 generation 轮询关闭 socket。
        let stale_cleanup = tokio::time::timeout(
            bridge::BRIDGE_GENERATION_POLL_INTERVAL + Duration::from_millis(1500),
            async {
                let mut removed = false;
                loop {
                    match recv_text_message(&mut stale).await {
                        Some(text) => {
                            let message: serde_json::Value = serde_json::from_str(&text)
                                .expect("bridge cleanup message should be JSON");
                            if message["method"] == "Page.removeScriptToEvaluateOnNewDocument" {
                                removed = true;
                            }
                        }
                        None => break removed,
                    }
                }
            },
        )
        .await
        .unwrap_or(false);
        let _ = stale_closed_tx.send(stale_cleanup);

        // 新会话不受影响，仍应正常应答 binding 调用。
        send_json(
            &mut fresh,
            binding_called(&fresh_capability, "fresh", "/backend/status", json!({})),
        )
        .await;
        let fresh_resolved =
            tokio::time::timeout(Duration::from_secs(2), recv_text_message(&mut fresh))
                .await
                .is_ok_and(|message| {
                    message.is_some_and(|text| text.contains("__codexSessionDeleteResolve"))
                });
        let _ = fresh_alive_tx.send(fresh_resolved);
    });

    install_test_bridge(&url, BRIDGE_BINDING_NAME, noop_handler(), &[])
        .await
        .expect("first bridge install should succeed");
    install_test_bridge(&url, BRIDGE_BINDING_NAME, noop_handler(), &[])
        .await
        .expect("second bridge install should succeed");

    assert!(
        stale_closed_rx
            .await
            .expect("stale server task should finish without panicking"),
        "superseded session must close its socket without any incoming message"
    );
    assert!(
        fresh_alive_rx
            .await
            .expect("fresh server task should finish without panicking"),
        "fresh session must keep resolving bridge requests"
    );
}

#[tokio::test]
async fn failed_bridge_reinstall_keeps_existing_session_current() {
    let (url, active_rx, failed_rx) = spawn_failed_reinstall_cdp_server().await;

    install_test_bridge(&url, BRIDGE_BINDING_NAME, noop_handler(), &[])
        .await
        .expect("first bridge install should succeed");
    let error = install_test_bridge(&url, BRIDGE_BINDING_NAME, noop_handler(), &[])
        .await
        .expect_err("second bridge install should fail");
    assert!(error.to_string().contains("Runtime.addBinding"));

    assert!(
        active_rx
            .await
            .expect("active server task should finish without panicking"),
        "failed reinstall must not supersede the existing bridge session"
    );
    failed_rx
        .await
        .expect("failed reinstall server task should finish without panicking");
}

type TestSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

async fn spawn_two_session_cdp_server() -> (String, oneshot::Receiver<bool>, oneshot::Receiver<()>)
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    let (stale_tx, stale_rx) = oneshot::channel();
    let (fresh_tx, fresh_rx) = oneshot::channel();

    tokio::spawn(async move {
        let (stale_stream, _) = listener
            .accept()
            .await
            .expect("stale client should connect");
        let mut stale = accept_async(stale_stream)
            .await
            .expect("stale websocket should upgrade");
        let stale_capability = acknowledge_bridge_install(&mut stale).await;

        let (fresh_stream, _) = listener
            .accept()
            .await
            .expect("fresh client should connect");
        let mut fresh = accept_async(fresh_stream)
            .await
            .expect("fresh websocket should upgrade");
        let _fresh_capability = acknowledge_bridge_install(&mut fresh).await;

        send_json(
            &mut stale,
            binding_called(&stale_capability, "stale", "/backend/status", json!({})),
        )
        .await;

        let stale_resolved =
            tokio::time::timeout(Duration::from_millis(500), recv_text_message(&mut stale))
                .await
                .is_ok_and(|message| message.is_some_and(|text| text.contains("Runtime.evaluate")));
        let _ = stale_tx.send(stale_resolved);
        close_socket(&mut fresh).await;
        let _ = fresh_tx.send(());
    });

    (websocket_url(address), stale_rx, fresh_rx)
}

async fn spawn_failed_reinstall_cdp_server()
-> (String, oneshot::Receiver<bool>, oneshot::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    let (active_tx, active_rx) = oneshot::channel();
    let (failed_tx, failed_rx) = oneshot::channel();

    tokio::spawn(async move {
        let (active_stream, _) = listener
            .accept()
            .await
            .expect("active client should connect");
        let mut active = accept_async(active_stream)
            .await
            .expect("active websocket should upgrade");
        let active_capability = acknowledge_bridge_install(&mut active).await;

        let (failed_stream, _) = listener
            .accept()
            .await
            .expect("failed client should connect");
        let mut failed = accept_async(failed_stream)
            .await
            .expect("failed websocket should upgrade");
        acknowledge_page_enable(&mut failed).await;
        for expected_id in 1..=2 {
            let command = recv_json(&mut failed).await;
            assert_eq!(command["id"], expected_id);
            send_json(&mut failed, json!({ "id": expected_id, "result": {} })).await;
        }
        let add_binding = recv_json(&mut failed).await;
        assert_eq!(add_binding["id"], 3);
        assert_eq!(add_binding["method"], "Runtime.addBinding");
        send_json(
            &mut failed,
            json!({
                "id": 3,
                "error": { "code": -32000, "message": "binding install failed" }
            }),
        )
        .await;
        close_socket(&mut failed).await;
        let _ = failed_tx.send(());

        send_json(
            &mut active,
            binding_called(&active_capability, "active", "/backend/status", json!({})),
        )
        .await;
        let active_resolved =
            tokio::time::timeout(Duration::from_millis(500), recv_json(&mut active))
                .await
                .is_ok_and(|message| {
                    message["method"] == "Runtime.evaluate"
                        && message["params"]["expression"]
                            .as_str()
                            .is_some_and(|expression| expression.contains("active"))
                });
        let _ = active_tx.send(active_resolved);
        close_socket(&mut active).await;
    });

    (websocket_url(address), active_rx, failed_rx)
}

/// 安装桥接的第一条命令：本连接先启用 Page 域，后面登记的新文档脚本在页面刷新后才会执行。
async fn acknowledge_page_enable(socket: &mut TestSocket) {
    let command = recv_json(socket).await;
    assert_eq!(
        command["method"], "Page.enable",
        "桥接安装必须先发 Page.enable：{command}"
    );
    send_json(socket, json!({ "id": command["id"], "result": {} })).await;
}

async fn acknowledge_bridge_install(socket: &mut TestSocket) -> String {
    acknowledge_page_enable(socket).await;
    let mut capability = None;
    for expected_id in 1..=5 {
        let command = recv_json(socket).await;
        assert_eq!(command["id"], expected_id);
        if expected_id == 4 {
            capability = Some(bridge_capability_from_install_command(&command));
        }
        let result = if expected_id == 4 {
            json!({ "identifier": "bridge-script-test" })
        } else {
            json!({})
        };
        send_json(socket, json!({ "id": expected_id, "result": result })).await;
    }
    capability.expect("bridge capability should be captured")
}

async fn recv_text_message(socket: &mut TestSocket) -> Option<String> {
    match socket.next().await {
        Some(Ok(Message::Text(text))) => Some(text.to_string()),
        _ => None,
    }
}

#[tokio::test]
async fn extension_cdp_evaluate_returns_objects_and_arrays_by_value() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("cdp listener should bind");
    let port = listener.local_addr().expect("listener address").port();
    let websocket = format!("ws://127.0.0.1:{port}/devtools/page/overlay");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let websocket = websocket.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut peeked = [0_u8; 2048];
                let peeked_len = stream.peek(&mut peeked).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&peeked[..peeked_len]);
                if head.contains("GET /json") {
                    let mut buf = vec![0_u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = json!([{
                        "id": "overlay",
                        "type": "page",
                        "title": "overlay",
                        "url": "app://-/index.html?initialRoute=%2Favatar-overlay",
                        "webSocketDebuggerUrl": websocket,
                    }])
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    return;
                }
                let mut socket = accept_async(stream)
                    .await
                    .expect("websocket should upgrade");
                let command = recv_json(&mut socket).await;
                assert_eq!(command["method"], "Runtime.evaluate");
                let by_value = command["params"]["returnByValue"] == true;
                let expression = command["params"]["expression"].as_str().unwrap_or("");
                // 不带 returnByValue 时，V8 对对象只回 objectId，value 为空。
                let remote = if !by_value {
                    json!({ "type": "object", "objectId": "obj-1" })
                } else if expression.contains('[') {
                    json!({ "type": "object", "value": [1, "two"] })
                } else {
                    json!({ "type": "object", "value": { "hello": "world" } })
                };
                send_json(
                    &mut socket,
                    json!({ "id": command["id"], "result": { "result": remote } }),
                )
                .await;
                close_socket(&mut socket).await;
            });
        }
    });

    let object = codex_plus_core::routes::evaluate_extension_cdp(
        port,
        &json!({ "kind": "avatar-overlay", "expression": "({hello:\"world\"})" }),
    )
    .await
    .expect("object evaluation should succeed");
    assert_eq!(object["results"][0]["ok"], true);
    assert_eq!(object["results"][0]["value"]["hello"], "world");

    let array = codex_plus_core::routes::evaluate_extension_cdp(
        port,
        &json!({ "kind": "avatar-overlay", "expression": "[1, \"two\"]" }),
    )
    .await
    .expect("array evaluation should succeed");
    assert_eq!(array["results"][0]["ok"], true);
    assert_eq!(array["results"][0]["value"], json!([1, "two"]));
}

async fn spawn_cdp_server<F, Fut>(handler: F) -> (String, oneshot::Receiver<()>)
where
    F: FnOnce(TestSocket) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    let (done_tx, done_rx) = oneshot::channel();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("client should connect");
        let socket = accept_async(stream)
            .await
            .expect("websocket should upgrade");
        handler(socket).await;
        let _ = done_tx.send(());
    });

    (websocket_url(address), done_rx)
}

fn websocket_url(address: SocketAddr) -> String {
    format!("ws://{address}")
}

async fn recv_json(socket: &mut TestSocket) -> serde_json::Value {
    let message = socket
        .next()
        .await
        .expect("client should send message")
        .expect("message should be readable");
    let Message::Text(text) = message else {
        panic!("expected text websocket message");
    };
    serde_json::from_str(&text).expect("message should be JSON")
}

async fn send_json(socket: &mut TestSocket, value: serde_json::Value) {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .expect("message should send");
}

fn bridge_capability_from_install_command(command: &serde_json::Value) -> String {
    let source = command["params"]["source"]
        .as_str()
        .expect("bridge install command should contain source");
    let marker = "const bridgeCapability = ";
    let start = source.find(marker).expect("bridge capability marker") + marker.len();
    let value = source[start..]
        .split(';')
        .next()
        .expect("bridge capability literal");
    serde_json::from_str(value).expect("bridge capability should be JSON string")
}

fn binding_called(
    capability: &str,
    id: &str,
    path: &str,
    payload: serde_json::Value,
) -> serde_json::Value {
    let mut payload = payload.as_object().cloned().unwrap_or_default();
    payload.insert(
        BRIDGE_CAPABILITY_FIELD.to_string(),
        serde_json::Value::String(capability.to_string()),
    );
    payload.insert(
        "__codexPlusBridgeKind".to_string(),
        serde_json::Value::String("host".to_string()),
    );
    json!({
        "method": "Runtime.bindingCalled",
        "params": {
            "payload": serde_json::to_string(&json!({
                "id": id,
                "path": path,
                "payload": payload,
            })).unwrap(),
        },
    })
}

fn assert_expression_contains_request(command: &serde_json::Value, request_id: &str) {
    let expression = command["params"]["expression"]
        .as_str()
        .expect("expression should be string");
    assert!(
        expression.contains("__codexSessionDeleteResolve"),
        "{expression}"
    );
    assert!(expression.contains(request_id), "{expression}");
}

async fn close_socket(socket: &mut TestSocket) {
    socket.close(None).await.expect("websocket should close");
    let _ = tokio::time::timeout(Duration::from_millis(200), socket.next()).await;
}

async fn install_test_bridge(
    websocket_url: &str,
    binding_name: &str,
    handler: bridge::BridgeHandler,
    new_document_scripts: &[String],
) -> anyhow::Result<()> {
    ensure_bridge_test_settings();
    bridge::install_bridge(websocket_url, binding_name, handler, new_document_scripts).await
}

/// 桥接模拟协议使用缺省开关，不能受本机用户已开启的 Fast 等设置影响。
/// 目录保留到进程结束，供安装后启动的后台任务继续读取。
/// 会取共享锁：已持锁的用例要在取锁之前先调用它，否则首次初始化会自锁。
fn ensure_bridge_test_settings() {
    static SETTINGS_DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    SETTINGS_DIR.get_or_init(|| {
        // 别的模块的用例可能正持锁临时覆盖设置路径，等它复原后再设，免得被它的复原冲掉。
        let _state = crate::common::global_state_lock();
        let dir = tempfile::tempdir().unwrap();
        codex_plus_core::paths::set_settings_path_for_tests(Some(dir.path().join("settings.json")));
        dir
    });
}

fn noop_handler() -> bridge::BridgeHandler {
    Arc::new(|_, _| {
        Box::pin(async { Ok(json!({ "status": "ok" })) })
            as Pin<Box<dyn Future<Output = anyhow::Result<serde_json::Value>> + Send>>
    })
}

#[test]
fn app_server_client_capture_condition_targets_class_handle() {
    assert_eq!(
        bridge::app_server_client_capture_condition(),
        "!window.__codexPlusAppServerClientClass"
    );
}

#[test]
fn parse_app_server_client_capture_location_reads_renderer_report() {
    let report = json!({
        "urlRegex": "app://-/assets/app-initial-abc123.js",
        "lineNumber": 1796_u64,
        "columnNumber": 87512_u64,
    });
    let (url_regex, line, column) = bridge::parse_app_server_client_capture_location(
        &serde_json::Value::String(report.to_string()),
    )
    .expect("renderer report should parse");
    assert_eq!(url_regex, "app://-/assets/app-initial-abc123.js");
    assert_eq!(line, 1796);
    assert_eq!(column, 87512);
    assert!(bridge::parse_app_server_client_capture_location(&json!("null")).is_none());
    assert!(bridge::parse_app_server_client_capture_location(&json!("{}")).is_none());
    assert!(bridge::parse_app_server_client_capture_location(&json!("")).is_none());
}

#[test]
fn injection_script_has_no_retired_remote_worktree_entrypoints() {
    let script = assets::injection_script(57321);
    for removed in [
        "installUpstreamBranchDropdownAdapter",
        "annotateBranchMenuWorktreeUsage",
        "data-codex-branch-worktree-path",
        "/upstream-worktree/",
        "/zed-remote/",
    ] {
        assert!(!script.contains(removed), "retired entrypoint: {removed}");
    }
}

#[test]
fn injection_script_preserves_native_menu_placement_without_language_rewrites() {
    let script = assets::injection_script(57321);
    assert!(script.contains("nativeMenuPlacement"));
    assert!(!script.contains("codexMenuLocalizationMap"));
    assert!(!script.contains("function localizeCodexMenus"));
    assert!(!script.contains("localizeCodexMenus();"));
}

/// 管理器主界面按页面拆成了多个文件，清单登记在 `src/app-source.test-helper.ts` 的 `APP_SOURCE_FILES`；
/// 这里按清单读出来拼在一起。
fn read_manager_app_source(repo: &std::path::Path) -> String {
    let src = repo.join("apps/codex-plus-manager/src");
    let helper = std::fs::read_to_string(src.join("app-source.test-helper.ts")).unwrap();
    let list = helper
        .split_once("APP_SOURCE_FILES = [")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(list, _)| list)
        .expect("APP_SOURCE_FILES list");
    list.split('"')
        .skip(1)
        .step_by(2)
        .map(|name| std::fs::read_to_string(src.join(name)).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}
