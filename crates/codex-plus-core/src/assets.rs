use base64::Engine;
use serde_json::{Value, json};
use std::path::Path;

use crate::settings::BackendSettings;

const RENDERER_SCRIPT: &str = include_str!("../../../assets/inject/renderer-inject.js");
/// Agent 桌宠的按压 / 松开音效，按音效组内嵌：(组名, 按压音, 松开音)。
/// 音效随启动器本地内嵌，运行时不下载；桌宠图片则不内嵌，见 `agent_pet`。
const AGENT_PET_SOUNDS: &[(&str, &[u8], &[u8])] = &[
    (
        "duck",
        include_bytes!("../../../assets/inject/agent-pet/sounds/Ya1.mp3"),
        include_bytes!("../../../assets/inject/agent-pet/sounds/Ya2.mp3"),
    ),
    (
        "fx1",
        include_bytes!("../../../assets/inject/agent-pet/sounds/D1.mp3"),
        include_bytes!("../../../assets/inject/agent-pet/sounds/D2.mp3"),
    ),
];

/// 全部音效组：`{ 组名: { press, release } }`，值为 data URI。管理器试听与 Codex 注入共用。
pub fn agent_pet_sounds() -> Value {
    let values: serde_json::Map<String, Value> = AGENT_PET_SOUNDS
        .iter()
        .map(|(name, press, release)| {
            (
                (*name).to_string(),
                json!({
                    "press": image_data_uri("audio/mpeg", press),
                    "release": image_data_uri("audio/mpeg", release),
                }),
            )
        })
        .collect();
    Value::Object(values)
}

/// 大肥鱼（旧版 DeepSeek 鲸鱼挂件）的角色图、音效与动图，来自上游原样素材，
/// 许可范围见 `assets/inject/upstream/whale-widget/PROVENANCE.md`。引擎随 Agent 桌宠拓展包发布
/// （见 [`crate::bundled_extensions`]），素材经路由 `/whale/media` 交给它（`bubble-money1.gif` 超过拓展包单个资源的上限）。
const WHALE_DEFAULT_IMAGE: &[u8] =
    include_bytes!("../../../assets/inject/upstream/whale-widget/DSniang1.png");
const WHALE_MEDIA: &[(&str, &str, &[u8])] = &[
    ("DSniang1.png", "image/png", WHALE_DEFAULT_IMAGE),
    (
        "Ya1.mp3",
        "audio/mpeg",
        include_bytes!("../../../assets/inject/upstream/whale-widget/Ya1.mp3"),
    ),
    (
        "Ya2.mp3",
        "audio/mpeg",
        include_bytes!("../../../assets/inject/upstream/whale-widget/Ya2.mp3"),
    ),
    (
        "D1.mp3",
        "audio/mpeg",
        include_bytes!("../../../assets/inject/upstream/whale-widget/D1.mp3"),
    ),
    (
        "D2.mp3",
        "audio/mpeg",
        include_bytes!("../../../assets/inject/upstream/whale-widget/D2.mp3"),
    ),
    (
        "minecraft-exp-orb.wav",
        "audio/wav",
        include_bytes!("../../../assets/inject/upstream/whale-widget/minecraft-exp-orb.wav"),
    ),
    (
        "task-end-a.wav",
        "audio/wav",
        include_bytes!("../../../assets/inject/upstream/whale-widget/task-end-a.wav"),
    ),
    (
        "bubble-petpet.gif",
        "image/gif",
        include_bytes!("../../../assets/inject/upstream/whale-widget/bubble-petpet.gif"),
    ),
    (
        "bubble-money1.gif",
        "image/gif",
        include_bytes!("../../../assets/inject/upstream/whale-widget/bubble-money1.gif"),
    ),
    (
        "rua.gif",
        "image/gif",
        include_bytes!("../../../assets/inject/upstream/whale-widget/rua.gif"),
    ),
];

/// 大肥鱼的默认角色图（data URI），供管理器「Agent 桌宠」页预览。
pub fn whale_default_image_data_uri() -> String {
    image_data_uri("image/png", WHALE_DEFAULT_IMAGE)
}

/// 大肥鱼的内嵌素材：`{ status, image, assets: { 文件名: data URI } }`，路由 `/whale/media` 原样返回。
pub fn whale_media() -> Value {
    let assets: serde_json::Map<String, Value> = WHALE_MEDIA
        .iter()
        .map(|(name, mime, bytes)| ((*name).to_string(), json!(image_data_uri(mime, bytes))))
        .collect();
    json!({
        "status": "ok",
        "image": image_data_uri("image/png", WHALE_DEFAULT_IMAGE),
        "assets": assets,
    })
}

#[cfg(windows)]
const DREAM_TARGET_CSS: &str =
    include_str!("../../../assets/inject/upstream/dream-skin/windows/dream-skin.css");
#[cfg(not(windows))]
const DREAM_TARGET_CSS: &str =
    include_str!("../../../assets/inject/upstream/dream-skin/macos/dream-skin.css");
#[cfg(windows)]
const DREAM_TARGET_RENDERER: &str =
    include_str!("../../../assets/inject/upstream/dream-skin/windows/renderer-inject.js");
#[cfg(not(windows))]
const DREAM_TARGET_RENDERER: &str =
    include_str!("../../../assets/inject/upstream/dream-skin/macos/renderer-inject.js");
#[cfg(windows)]
const CIDALA_TARGET_CSS: &str =
    include_str!("../../../assets/inject/upstream/cidala-tiger/windows/dream-skin.css");
#[cfg(not(windows))]
const CIDALA_TARGET_CSS: &str =
    include_str!("../../../assets/inject/upstream/cidala-tiger/macos/dream-skin.css");
#[cfg(windows)]
const CIDALA_TARGET_RENDERER: &str =
    include_str!("../../../assets/inject/upstream/cidala-tiger/windows/renderer-inject.js");
#[cfg(not(windows))]
const CIDALA_TARGET_RENDERER: &str =
    include_str!("../../../assets/inject/upstream/cidala-tiger/macos/renderer-inject.js");
const CODEX_SNOW_CSS: &str =
    include_str!("../../../assets/inject/upstream/snow-skin/dream-skin.css");
const CODEX_SNOW_RENDERER: &str =
    include_str!("../../../assets/inject/upstream/snow-skin/renderer-inject.js");
const GLASS_VISION_CSS: &str =
    include_str!("../../../assets/inject/upstream/glass-vision/glass-vision.css");
const GLASS_VISION_RENDERER: &str =
    include_str!("../../../assets/inject/upstream/glass-vision/renderer-inject.js");
const DREAM_SKIN_COMMUNITY_COMPAT_CSS: &str =
    include_str!("../../../assets/inject/dream-skin-community-compat.css");
// 没有安装示例或自定义媒体时只给渲染器一个透明像素，不预装人物壁纸。
const EMPTY_WALLPAPER: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNgYAAAAAMAASsJTYQAAAAASUVORK5CYII=";
const PET_REAL_MOUSE_SCRIPT: &str = include_str!("../../../assets/inject/pet-real-mouse-inject.js");
const API_QUOTA_GATE_SCRIPT: &str = include_str!("../../../assets/inject/api-quota-gate.js");
const NATIVE_FAST_UNLOCK_SCRIPT: &str = concat!(
    include_str!("../../../assets/inject/native-fast-unlock.js"),
    "\n",
    include_str!("../../../assets/inject/native-fast-rspack.js"),
);
const NATIVE_PREDICTIONS_SCRIPT: &str = concat!(
    include_str!("../../../assets/inject/native-predictions.js"),
    "\n",
    include_str!("../../../assets/inject/native-predictions-cache.js"),
    "\n",
    include_str!("../../../assets/inject/native-predictions-compact.js"),
    "\n",
    include_str!("../../../assets/inject/native-predictions-rspack.js"),
);
pub(crate) const NATIVE_THREAD_GOAL_SCRIPT: &str =
    include_str!("../../../assets/inject/native-thread-goal.js");
const STEPWISE_SCRIPT: &str = concat!(
    "(() => {\n",
    include_str!("../../../assets/inject/floating-panel/runtime/state.js"),
    include_str!("../../../assets/inject/floating-panel/core/appearance-runtime.js"),
    include_str!("../../../assets/inject/floating-panel/runtime/dom.js"),
    include_str!("../../../assets/inject/floating-panel/runtime/bridge-client.js"),
    include_str!("../../../assets/inject/floating-panel/runtime/answer-context.js"),
    include_str!("../../../assets/inject/floating-panel/stepwise/suggestions.js"),
    include_str!("../../../assets/inject/floating-panel/stepwise/generation.js"),
    include_str!("../../../assets/inject/floating-panel/runtime/lifecycle.js"),
    include_str!("../../../assets/inject/floating-panel/runtime/settings.js"),
    include_str!("../../../assets/inject/floating-panel/core/appearance.js"),
    include_str!("../../../assets/inject/floating-panel/core/host.js"),
    include_str!("../../../assets/inject/floating-panel/core/geometry.js"),
    include_str!("../../../assets/inject/floating-panel/core/interaction.js"),
    include_str!("../../../assets/inject/floating-panel/core/views.js"),
    include_str!("../../../assets/inject/floating-panel/outline/parser.js"),
    include_str!("../../../assets/inject/floating-panel/outline/navigation.js"),
    include_str!("../../../assets/inject/floating-panel/outline/feature.js"),
    include_str!("../../../assets/inject/floating-panel/outline/view.js"),
    include_str!("../../../assets/inject/floating-panel/core/scroll-state.js"),
    include_str!("../../../assets/inject/floating-panel-inject.js"),
    "\n})();\n",
);
pub const DIAGNOSTIC_BUILD_ID: &str = "diag-20260518-1";
const DREAM_SKIN_RENDERER_REVISION: &str = "28-dream-skin-local-video";

pub fn renderer_script() -> &'static str {
    RENDERER_SCRIPT
}

/// 只在用户安装后拼入同一作用域。默认产物没有皮肤运行时，不拉取或执行远程脚本。
fn renderer_for_settings(settings: &BackendSettings) -> &'static str {
    if !settings.dream_skin_installed() {
        return renderer_script();
    }
    const SLOT: &str = "  // Dream skin runtime: optional module (#3825).";
    const MODULE: &str = include_str!("../../../assets/inject/dream-skin-runtime.js");
    static WITH_SKIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    WITH_SKIN.get_or_init(|| renderer_script().replacen(SLOT, MODULE, 1))
}

fn blank_wallpaper() -> (&'static str, Vec<u8>) {
    ("image/png", base64::engine::general_purpose::STANDARD.decode(EMPTY_WALLPAPER).unwrap())
}

pub(crate) fn dream_skin_default_image_at(state_dir: &Path) -> (&'static str, Vec<u8>) {
    crate::dream_skin_market::sample::installed(state_dir).unwrap_or_else(blank_wallpaper)
}

pub fn dream_skin_default_image() -> (&'static str, Vec<u8>) {
    dream_skin_default_image_at(&crate::paths::default_app_state_dir())
}

pub fn dream_skin_art_data_uri(settings: &BackendSettings) -> String {
    if !settings.codex_app_dream_skin_enabled {
        return String::new();
    }
    let custom_path = settings.codex_app_dream_skin_image_path.trim();
    if !custom_path.is_empty()
        && crate::dream_skin::is_managed_dream_skin_image(
            Path::new(custom_path),
            &crate::paths::default_app_state_dir(),
        )
        && let Some(data_uri) = dream_skin_file_data_uri(Path::new(custom_path))
    {
        return data_uri;
    }
    let (content_type, image) = dream_skin_default_image();
    image_data_uri(content_type, &image)
}

fn dream_skin_file_data_uri(path: &Path) -> Option<String> {
    let extension = path.extension()?.to_str()?;
    if let Some(mime) = crate::dream_skin::video_mime(extension) {
        return Some(image_data_uri(mime, &crate::dream_skin::read_skin_video(path, extension).ok()?));
    }
    image_file_data_uri(path)
}

fn dream_skin_platform() -> &'static str {
    if cfg!(windows) { "windows" } else { "macos" }
}

fn uses_cidala_target_engine(style_preset: &str) -> bool {
    matches!(
        style_preset,
        "midnight-aurora" | "amber-dusk" | "forest-mist" | "cyber-neon" | "sakura-dawn"
    )
}

fn dream_skin_target_assets(
    settings: &BackendSettings,
) -> (&'static str, &'static str, &'static str) {
    let theme = &settings.codex_app_dream_skin_theme_config;
    let style_preset =
        crate::settings::resolve_dream_skin_style_preset(&theme.id, &theme.style_preset);
    match style_preset.as_str() {
        "codex-snow" => ("snow", CODEX_SNOW_RENDERER, CODEX_SNOW_CSS),
        "glass-vision" => ("glass-vision", GLASS_VISION_RENDERER, GLASS_VISION_CSS),
        value if uses_cidala_target_engine(value) => {
            ("cidala-tiger", CIDALA_TARGET_RENDERER, CIDALA_TARGET_CSS)
        }
        _ => ("dream-skin", DREAM_TARGET_RENDERER, DREAM_TARGET_CSS),
    }
}

/// 当前主题用的上游皮肤引擎；只有 `dream-skin` 引擎认 `userTransparency`。
pub fn dream_skin_target_engine(settings: &BackendSettings) -> &'static str {
    dream_skin_target_assets(settings).0
}

/// 交给渲染器的主题配置：设置里的主题配置，再并进只存在 Codex++ 设置里的用户偏好。
/// 上游渲染器约定偏好由本地注入方提供、不来自主题包：`userTransparency` 是壁纸透出百分比
/// （30 => 面板 alpha .70）。没设时原样序列化主题配置，字节不变，现有用户外观和签名都不变（#3233）。
fn dream_skin_theme_json(settings: &BackendSettings) -> String {
    let theme = &settings.codex_app_dream_skin_theme_config;
    let serialized = match settings.codex_app_dream_skin_user_transparency {
        None => serde_json::to_string(theme),
        Some(percent) => {
            let mut theme = theme.clone();
            // 设了偏好就盖过主题配置里同名的值（老版本手写进设置里的那份）。
            theme
                .extra_fields
                .insert("userTransparency".to_string(), Value::from(percent.min(100)));
            serde_json::to_string(&theme)
        }
    };
    serialized.expect("dream skin target theme should serialize")
}

fn dream_skin_target_runtime_script(settings: &BackendSettings, include_art: bool) -> String {
    if !settings.codex_app_dream_skin_enabled || settings.codex_app_dream_skin_paused {
        return String::new();
    }

    let (engine, renderer, base_css) = dream_skin_target_assets(settings);
    let managed_css = managed_dream_skin_css(settings);
    let adjust_css = dream_skin_wallpaper_adjust_css(settings);
    // 原生 shell 兼容属于基础主题：内置图片和没有 Safe CSS 的图片也必须可达。
    let native_shell_css = include_str!("../../../assets/inject/dream-skin-native-shell-compat.css");
    let css = if adjust_css.is_empty() {
        format!("{base_css}\n{native_shell_css}\n{managed_css}")
    } else {
        format!("{base_css}\n{native_shell_css}\n{managed_css}\n{adjust_css}")
    };
    let theme = dream_skin_theme_json(settings);
    let style_revision = dream_skin_content_signature(css.as_bytes());
    let payload_revision =
        dream_skin_target_payload_signature(settings, engine, &style_revision, &theme);
    let media_path = Path::new(settings.codex_app_dream_skin_image_path.trim());
    let video = media_path.extension().and_then(|extension| extension.to_str())
        .and_then(crate::dream_skin::video_mime).is_some()
        && crate::dream_skin::is_managed_dream_skin_image(media_path, &crate::paths::default_app_state_dir());
    let static_art = if video {
        let (mime, bytes) = blank_wallpaper();
        serde_json::to_string(&image_data_uri(mime, &bytes)).unwrap()
    } else {
        "window.__CODEX_PLUS_DREAM_SKIN_ART__".into()
    };
    let mut payload = renderer
        .replace("__DREAM_CSS_JSON__", &serde_json::to_string(&css).unwrap())
        .replace("__DREAM_ART_JSON__", &static_art)
        .replace(
            "__DREAM_THEME_JSON__",
            "window.__CODEX_PLUS_DREAM_SKIN_THEME__",
        )
        .replace(
            "__DREAM_VERSION_JSON__",
            &serde_json::to_string("2.1.0-snow.1").unwrap(),
        )
        .replace(
            "__GLASS_VISION_CSS_JSON__",
            &serde_json::to_string(&css).unwrap(),
        )
        .replace(
            "__GLASS_VISION_ART_JSON__",
            &static_art,
        )
        .replace(
            "__DREAM_SKIN_CSS_JSON__",
            &serde_json::to_string(&css).unwrap(),
        )
        .replace(
            "__DREAM_SKIN_ART_JSON__",
            &static_art,
        )
        .replace(
            "__DREAM_SKIN_THEME_JSON__",
            "window.__CODEX_PLUS_DREAM_SKIN_THEME__",
        )
        .replace(
            "__DREAM_SKIN_VERSION_JSON__",
            &serde_json::to_string(crate::dream_skin_package::DREAM_SKIN_PACKAGE_CLIENT_VERSION)
                .unwrap(),
        )
        .replace(
            "__DREAM_SKIN_STYLE_REVISION_JSON__",
            &serde_json::to_string(&style_revision).unwrap(),
        )
        .replace(
            "__DREAM_SKIN_PAYLOAD_REVISION_JSON__",
            &serde_json::to_string(&payload_revision).unwrap(),
        );
    if payload.contains("__DREAM_") || payload.contains("__GLASS_VISION_") {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "assets.dream_skin_unresolved_placeholder",
            json!({ "engine": engine }),
        );
        return String::new();
    }

    let art_assignment = include_art.then(|| {
        format!(
            "window.__CODEX_PLUS_DREAM_SKIN_ART__ = {};\n",
            serde_json::to_string(&dream_skin_art_data_uri(settings))
                .expect("dream skin target art should serialize")
        )
    });
    let skin_api_bootstrap = dream_skin_skin_api_bootstrap_script(&theme);
    let video_install = if video { include_str!("../../../assets/inject/dream-skin-local-video.js") } else { "" };
    // 上游 snow-skin/renderer-inject.js 按字节锁定，但漏声明了 HOME_UTILITY_CLASS（#3894）。
    let snow_compat = if engine == "snow" {
        "const HOME_UTILITY_CLASS = \"dream-home-utility\";\n"
    } else {
        ""
    };
    payload = format!(
        "(() => {{\nwindow.__CODEX_PLUS_EXTERNAL_DREAM_SKIN_RUNTIME__ = true;\nwindow.__CODEX_PLUS_CLEAR_DREAM_SKIN__?.();\n{}window.__CODEX_PLUS_DREAM_SKIN_ART_SIGNATURE__ = {};\nwindow.__CODEX_PLUS_DREAM_SKIN_THEME__ = {};\nwindow.__CODEX_PLUS_DREAM_SKIN_RUNTIME_REVISION__ = {};\nwindow.__CODEX_PLUS_DREAM_SKIN_TARGET_ENGINE__ = {};\n{}{snow_compat}const result = {};\nconst state = window.__CODEX_DREAM_SKIN_STATE__ || window.__CODEX_GLASS_VISION_SKIN_STATE__;\nif (state) {{\n  state.version = `codex-plus:${{String(window.__CODEX_PLUS_DREAM_SKIN_PLATFORM__ || 'unknown')}}:${{window.__CODEX_PLUS_DREAM_SKIN_TARGET_ENGINE__}}:r${{window.__CODEX_PLUS_DREAM_SKIN_RUNTIME_REVISION__}}`;\n{video_install}\n}}\nwindow.__CODEX_PLUS_DREAM_SKIN_PAYLOAD_SIGNATURE__ = {};\nreturn result;\n}})()",
        art_assignment.unwrap_or_default(),
        serde_json::to_string(&dream_skin_art_content_signature(settings)).unwrap(),
        theme,
        serde_json::to_string(DREAM_SKIN_RENDERER_REVISION).unwrap(),
        serde_json::to_string(engine).unwrap(),
        skin_api_bootstrap,
        payload,
        serde_json::to_string(&payload_revision).unwrap(),
    );
    payload
}

/// 壁纸模糊、缩放与偏移偏好 CSS（#3234）：全为默认/未设置时返回空串，保证现有用户外观和签名不变。
fn dream_skin_wallpaper_adjust_css(settings: &BackendSettings) -> String {
    let blur = settings.codex_app_dream_skin_wallpaper_blur.unwrap_or(0).min(24);
    let scale = settings
        .codex_app_dream_skin_wallpaper_scale
        .unwrap_or(100)
        .clamp(100, 200);
    let offset_x = settings.codex_app_dream_skin_wallpaper_offset_x.map(|v| v.min(100));
    let offset_y = settings.codex_app_dream_skin_wallpaper_offset_y.map(|v| v.min(100));
    if blur == 0 && scale == 100 && offset_x.is_none() && offset_y.is_none() {
        return String::new();
    }
    let mut rules = Vec::new();
    let pos_x = offset_x.unwrap_or(50);
    let pos_y = offset_y.unwrap_or(50);
    if offset_x.is_some() || offset_y.is_some() {
        rules.push(format!(
            "html[data-dream-skin=\"active\"] {{ --ds-art-position: {pos_x}% {pos_y}% !important; --dream-skin-art-position: {pos_x}% {pos_y}% !important; }}"
        ));
    }
    if blur > 0 || scale > 100 {
        // 模糊时适当微放大边缘，防止四周露白边；用户自己调了更大缩放时以用户值为准。
        let auto_edge_scale = if blur > 0 { 1.0 + (blur as f64) * 0.004 } else { 1.0 };
        let scale_factor = ((scale as f64) / 100.0).max(auto_edge_scale);
        let filter_decl = if blur > 0 {
            format!("filter: blur({blur}px) !important;")
        } else {
            String::new()
        };
        rules.push(format!(
            "html[data-dream-skin=\"active\"] main:is(.main-surface, [data-app-shell-main-surface], [class*=\"_MainContentSurface_\"])::before, \
             html[data-dream-skin=\"active\"] main > video[data-codex-plus-ext=\"dream-skin-video\"] {{ \
             {filter_decl} transform: scale({scale_factor:.3}) !important; transform-origin: {pos_x}% {pos_y}% !important; }}"
        ));
        // 宽图模式直接铺在 body 上：用独立的 body::before 承载滤镜与缩放，绝不模糊前景界面文字。
        rules.push(format!(
            "html[data-dream-skin=\"active\"][data-dream-art-wide=\"true\"] body {{ background-image: none !important; }} \
             html[data-dream-skin=\"active\"][data-dream-art-wide=\"true\"] body::before {{ \
             content: \"\"; position: fixed; inset: 0; z-index: -1; pointer-events: none; \
             background-image: var(--dream-skin-art); background-position: var(--ds-art-position); \
             background-size: cover; background-repeat: no-repeat; \
             {filter_decl} transform: scale({scale_factor:.3}); transform-origin: {pos_x}% {pos_y}%; }}"
        ));
    }
    rules.join("\n")
}

fn managed_dream_skin_css(settings: &BackendSettings) -> String {
    let image_path = settings.codex_app_dream_skin_image_path.trim();
    if image_path.is_empty()
        || !crate::dream_skin::is_managed_dream_skin_image(
            Path::new(image_path),
            &crate::paths::default_app_state_dir(),
        )
    {
        return String::new();
    }
    let css_path = Path::new(image_path)
        .parent()
        .map(|parent| parent.join("current.css"));
    let Some(css_path) = css_path else {
        return String::new();
    };
    let Ok(css) = std::fs::read_to_string(css_path) else {
        return String::new();
    };
    let Ok(compiled) = crate::dream_skin_package::compile_safe_css(&css) else {
        return String::new();
    };
    format!("{compiled}\n{DREAM_SKIN_COMMUNITY_COMPAT_CSS}")
}

fn dream_skin_skin_api_bootstrap_script(theme: &str) -> String {
    format!(
        r#"(() => {{
  const theme = {};
  const root = document.documentElement;
  const colors = theme && typeof theme.colors === "object" ? theme.colors : {{}};
  const variables = {{
    "--ds-theme-color-background": colors.background,
    "--ds-theme-color-panel": colors.panel,
    "--ds-theme-color-panel-alt": colors.panelAlt,
    "--ds-theme-color-accent": colors.accent,
    "--ds-theme-color-accent-alt": colors.accentAlt,
    "--ds-theme-color-secondary": colors.secondary,
    "--ds-theme-color-highlight": colors.highlight,
    "--ds-theme-color-text": colors.text,
    "--ds-theme-color-muted": colors.muted,
    "--ds-theme-color-line": colors.line,
    "--ds-theme-image-focus-x": String(theme?.art?.focusX ?? 0.5),
    "--ds-theme-image-focus-y": String(theme?.art?.focusY ?? 0.5),
  }};
  for (const [name, value] of Object.entries(variables)) if (typeof value === "string" && value) root.style.setProperty(name, value);
  const map = {{
    root: "html", sidebar: "aside.app-shell-left-panel", main: "main.main-surface",
    header: "header.app-header-tint", home: ".dream-skin-home, [data-feature='game-source']",
    "home-hero": ".dream-skin-home > div:first-child, [data-feature='game-source']",
    "project-list": "[data-feature='game-source']", thread: "main.main-surface [role='main']",
    message: "main.main-surface article", composer: ".composer-surface-chrome",
    "composer-toolbar": ".composer-surface-chrome [role='toolbar']", dialog: "[role='dialog']",
  }};
  const mark = () => {{
    for (const [part, selector] of Object.entries(map)) for (const node of document.querySelectorAll(selector)) {{
      // data-ds-part 是皮肤 API 的挂载点标记，值不变时绝不重写，避免长会话里对每条消息重复置属性
      if (node.getAttribute("data-ds-part") !== part) node.setAttribute("data-ds-part", part);
    }}
  }};
  mark();
  window.__CODEX_PLUS_DREAM_SKIN_API_OBSERVER__?.disconnect?.();
  let markTimer = null;
  const scheduleMark = () => {{
    if (markTimer !== null) return;
    markTimer = setTimeout(() => {{
      markTimer = null;
      mark();
    }}, 250);
  }};
  const observer = new MutationObserver((records) => {{
    // 流式输出只产生纯文本节点增删，不会增减皮肤挂载点；这类批次直接跳过（issue #2181）
    if (records.every((record) =>
      [...record.addedNodes].every((node) => node.nodeType === 3)
      && [...record.removedNodes].every((node) => node.nodeType === 3))) return;
    scheduleMark();
  }});
  observer.observe(document.documentElement, {{ childList: true, subtree: true }});
  window.__CODEX_PLUS_DREAM_SKIN_API_OBSERVER__ = observer;
}})();"#,
        theme,
    )
}

fn dream_skin_target_payload_signature(
    settings: &BackendSettings,
    engine: &str,
    style_revision: &str,
    theme: &str,
) -> String {
    dream_skin_content_signature(
        format!(
            "{engine}:{style_revision}:{}:{theme}",
            dream_skin_art_content_signature(settings)
        )
        .as_bytes(),
    )
}

pub fn stepwise_script() -> &'static str {
    STEPWISE_SCRIPT
}

pub fn pet_real_mouse_script() -> &'static str {
    PET_REAL_MOUSE_SCRIPT
}

pub fn api_quota_gate_script() -> &'static str {
    API_QUOTA_GATE_SCRIPT
}

pub fn native_fast_unlock_script() -> &'static str {
    NATIVE_FAST_UNLOCK_SCRIPT
}

pub fn native_predictions_script() -> &'static str {
    NATIVE_PREDICTIONS_SCRIPT
}

const PET_V2_SPRITE_DETECTION_SCRIPT: &str = r#"
  const isV2Sprite = async (mascot) => {
    if (!mascot) return false;
    if (Array.from(mascot.querySelectorAll("img")).some((image) =>
      image.naturalWidth === 1536 && image.naturalHeight === 2288
    )) return true;
    for (const element of [mascot, ...mascot.querySelectorAll("*")]) {
      const background = getComputedStyle(element).backgroundImage || "";
      const match = background.match(/url\(["']?([^"')]+)/i);
      if (!match) continue;
      const source = match[1];
      const cacheKey = "__codexPlusPetV2SpriteProbe";
      let probe = window[cacheKey];
      if (!probe || probe.source !== source) {
        probe = { source, valid: false, pending: true };
        probe.promise = (async () => {
          try {
            const image = new Image();
            image.src = source;
            await image.decode();
            return image.naturalWidth === 1536 && image.naturalHeight === 2288;
          } catch {
            return false;
          }
        })().then((valid) => {
          probe.valid = valid;
          probe.pending = false;
          return valid;
        });
        window[cacheKey] = probe;
      }
      const wasPending = probe.pending;
      const valid = wasPending ? await probe.promise : probe.valid;
      if (wasPending) {
        const currentBackground = getComputedStyle(element).backgroundImage || "";
        const currentMatch = currentBackground.match(/url\(["']?([^"')]+)/i);
        if (currentMatch?.[1] !== source) continue;
      }
      if (window[cacheKey] === probe && valid) return true;
    }
    return false;
  };
"#;

pub fn pet_real_mouse_hook_probe_script() -> &'static str {
    r#"typeof window.__codexPlusPetRealMouseLook?.updateScreenPoint === "function""#
}

pub fn pet_real_mouse_capability_probe_script() -> String {
    let mut script = String::from(
        r#"
(async () => {
  const mascot = document.querySelector('[data-avatar-mascot="true"]');
"#,
    );
    script.push_str(PET_V2_SPRITE_DETECTION_SCRIPT);
    script.push_str(
        r#"
  if (!await isV2Sprite(mascot)) return false;
  const urls = [
    ...Array.from(document.scripts || []).map((script) => script.src),
    ...Array.from(document.querySelectorAll("link[href]") || []).map((link) => link.href),
    ...performance.getEntriesByType("resource").map((entry) => entry.name),
  ].filter((url) => url && url.includes("/assets/") && url.split("?")[0].endsWith(".js"));
  const readSource = async (response) => {
    const reader = response.body?.getReader?.();
    if (!reader) return "";
    const decoder = new TextDecoder();
    const chunks = [];
    let total = 0;
    try {
      while (true) {
        const part = await reader.read();
        if (part.done) break;
        total += part.value.byteLength;
        if (total > 4 * 1024 * 1024) {
          await reader.cancel();
          return "";
        }
        chunks.push(decoder.decode(part.value, { stream: true }));
      }
      chunks.push(decoder.decode());
      return chunks.join("");
    } finally {
      reader.releaseLock();
    }
  };
  let dispatcherUrl = urls.find((url) => url.includes("vscode-api-"));
  if (!dispatcherUrl) {
    for (const url of urls) {
      try {
        const source = await fetch(url).then((response) => response.ok ? readSource(response) : "");
        const match = source.match(/["'](\.\/(?:assets\/)?vscode-api-[^"']+\.js)["']/);
        if (match) {
          dispatcherUrl = new URL(match[1], url).href;
          break;
        }
      } catch {
      }
    }
  }
  if (!dispatcherUrl) return false;
  try {
    const module = await import(dispatcherUrl);
    return Object.values(module || {}).some((value) => value
      && typeof value.dispatchHostMessage === "function"
      && typeof value.subscribe === "function");
  } catch {
    return false;
  }
})()
"#,
    );
    script
}

pub fn pet_real_mouse_update_script(x: i32, y: i32) -> String {
    // 只要页面上有 updateScreenPoint 就推坐标。不能绑 V2 精灵图或 vscode dispatcher。
    format!(
        "window.__codexPlusPetRealMouseLook?.updateScreenPoint?.({{ x: {x}, y: {y} }}) === true;"
    )
}

pub fn pet_real_mouse_stop_script() -> &'static str {
    "window.__codexPlusPetRealMouseLook?.stop?.();"
}

pub fn injection_script(helper_port: u16) -> String {
    injection_script_with_settings(helper_port, &BackendSettings::default())
}

pub fn hide_official_usage_alert_config(settings: &BackendSettings) -> bool {
    let profile = settings.active_relay_profile();
    profile.relay_mode == crate::settings::RelayMode::Official && profile.official_mix_api_key
}

pub fn force_chinese_locale_config(settings: &BackendSettings) -> Value {
    // 「Codex 界面语言」下拉的四种模式（旧版布尔已迁移成字符串，见 settings.rs）。
    // system = 跟随系统：打开强制但 locale 为 null（写入 localeOverride = null，走系统语言）。
    // zh-CN / zh-TW = 强制对应语言包；off = 不修改。
    match settings.codex_app_force_chinese_locale.as_str() {
        "system" => json!({ "enabled": true, "locale": null }),
        "zh-CN" | "zh-TW" => json!({
            "enabled": true,
            "locale": settings.codex_app_force_chinese_locale
        }),
        _ => json!({ "enabled": false, "locale": null }),
    }
}

/// Statsig 已知开关清单（中文说明 + 默认是否覆盖），见 assets/statsig-gates.json。
const STATSIG_GATES_JSON: &str = include_str!("../assets/statsig-gates.json");

/// 已知开关清单：`[{ id, title, description, defaultOverride, risk, note? }]`。
///
/// Feature Lab 的「Statsig 开关」页签按它列出开关；`defaultOverride: true` 的项就是
/// 总开关打开时默认强制打开的闸门。解析失败（只可能是改坏了 JSON）时返回空清单，测试会兜住。
pub fn statsig_gate_catalog() -> Vec<Value> {
    serde_json::from_str::<Value>(STATSIG_GATES_JSON)
        .ok()
        .and_then(|value| value.get("gates").and_then(Value::as_array).cloned())
        .unwrap_or_default()
}

/// Statsig 界面增强的注入配置。
///
/// 只包含「纯客户端」的远程开关：隐藏升级/额度推销、放宽网络与流式超时、补开记忆，
/// 以及原生界面里已经存在但默认灰度不到的功能（消息队列、时间线、侧聊 attach）。
/// 服务端校验的能力（云端任务、真实配额）不在这里，也改不动。
///
/// `gates` 只放默认覆盖项；用户在 Feature Lab 里逐项改的覆盖存在
/// `codexAppStatsigGateOverrides`，页面从后端设置实时读、叠加在 `gates` 上，不用重新注入。
pub fn statsig_overrides_config(settings: &BackendSettings) -> Value {
    let catalog = statsig_gate_catalog();
    let gates = catalog
        .iter()
        .filter(|entry| entry.get("defaultOverride") == Some(&Value::Bool(true)))
        .filter_map(|entry| entry.get("id").and_then(Value::as_str))
        .map(|id| (id.to_string(), Value::Bool(true)))
        .collect::<serde_json::Map<String, Value>>();
    json!({
        "enabled": settings.codex_app_statsig_overrides,
        // 布尔闸门：值为 true 时强制打开（来自清单里 defaultOverride=true 的项）。
        "gates": gates,
        // Feature Lab 用的已知开关清单（中文说明、风险、默认值）。
        "gateCatalog": catalog,
        // 实验按 key 覆盖，未列出的 key 保持远端下发值。
        "experiments": {},
        // Layer 按 key 覆盖（例如 1574672957 的自定义指令层）。
        "layers": {},
        // 动态配置：按 key 覆盖，未列出的 key 保持远端下发值。
        "dynamicConfigs": {
            // 网络重试：更耐心的退避，弱网下少断流
            "3165814200": {
                "MIN_RETRY_INTERVAL": 400,
                "MAX_RETRY_INTERVAL": 8000,
                "RETRY_FACTOR": 1.6,
                "MAX_RETRY_COUNT": 15
            },
            // SSE 首包 / 字节间隔超时
            "3608673692": {
                "sse_initial_open_timeout_ms": 90000,
                "sse_between_bytes_timeout_ms": 90000
            },
            // WebSocket 空闲超时
            "339548201": {
                "websocket_initial_idle_timeout_ms": 15000,
                "websocket_idle_timeout_ms": 45000
            },
            // 记忆：只打开 Statsig 侧开关；Codex 本体的 features.memories 仍需另开
            "2808262316": { "enabled": true }
        }
    })
}

fn renderer_after_document_ready(script: &str) -> String {
    format!(
        "(()=>{{const start=()=>{{{script}\n}};if(document.body)start();else document.addEventListener('DOMContentLoaded',start,{{once:true}});}})();"
    )
}

/// 注入脚本里的皮肤运行时：等文档就绪再安装（#2680）。
///
/// 注入脚本同时登记为新文档脚本，桥接连接总是先发 Page.enable，
/// 所以 Page.reload、启动壳自救重载等每次新文档都会在根节点建立前执行它。这时
/// `document.documentElement` 为空，皮肤 API 引导里的 `root.style.setProperty` 和
/// `observer.observe(document.documentElement)` 直接抛错，整个皮肤运行时没装上，
/// 页面里只剩 Codex++ 的其它增强，看起来就是「重启 Codex 后皮肤不生效」。
/// 实时注入（Runtime.evaluate，body 已在）仍立即执行；没开皮肤时为空串，不加任何包装。
fn dream_skin_target_runtime_after_document_ready(settings: &BackendSettings) -> String {
    let runtime = dream_skin_target_runtime_script(settings, false);
    if runtime.is_empty() {
        return runtime;
    }
    // 皮肤属于可选外观层，运行时异常（如页面尚未挂载 <main> 或上游皮肤脚本异常）
    // 不能冒泡中断桥接安装（check_install_evaluation 会回滚整条桥接，#3894）。
    let guarded = format!(
        "try {{\n{runtime}\n}} catch (error) {{ try {{ console.warn(\"[codex-plus] dream skin runtime failed\", error); }} catch {{}} }}"
    );
    renderer_after_document_ready(&guarded)
}

pub fn injection_script_with_settings(helper_port: u16, settings: &BackendSettings) -> String {
    let helper_url = format!("http://127.0.0.1:{helper_port}");
    let instance_label = std::env::var("CODEX_PLUS_INSTANCE_LABEL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("CODEX_PLUS_INSTANCE_ID")
                .ok()
                .filter(|value| !value.trim().is_empty())
        });
    let instance_identity = instance_label
        .as_deref()
        .and_then(|value| serde_json::to_string(value).ok())
        .map(|value| format!("window.__CODEX_PLUS_INSTANCE_LABEL__ = {value};\n"))
        .unwrap_or_default();
    let dream_skin_art = dream_skin_art_data_uri(settings);
    let (dream_skin_art_signature, dream_skin_theme) = if settings.codex_app_dream_skin_enabled {
        (dream_skin_art_content_signature(settings), dream_skin_theme_json(settings))
    } else {
        (String::new(), "{}".to_string())
    };
    let dream_skin_target_runtime = dream_skin_target_runtime_after_document_ready(settings);
    let paste_fix = paste_fix_enabled_config(settings);
    let force_chinese_locale = force_chinese_locale_config(settings);
    let statsig_overrides = statsig_overrides_config(settings);
    let hide_official_usage_alert = hide_official_usage_alert_config(settings);
    // 注入脚本同时登记为新文档脚本，桥接连接又总是先发 Page.enable（见 bridge::install_bridge），
    // 所以页面每次刷新它都会在根节点建立之前执行一次：DOM 增强必须等文档就绪，不能访问空的根节点。
    // 实时注入时 body 已在，包这一层等于立即执行。以前只在开了原生 Fast / 输入预测时才包（那时才发 Page.enable）。
    let renderer_runtime = renderer_after_document_ready(renderer_for_settings(settings));
    let local_api =
        crate::native_fast::local_api_modes(&crate::codex_home::default_codex_home_dir());
    let stepwise_runtime =
        if settings.codex_app_stepwise_enabled || settings.codex_app_answer_outline_enabled {
            stepwise_script()
        } else {
            ""
        };
    format!(
        "{}window.__CODEX_SESSION_DELETE_HELPER__ = {};\nwindow.__CODEX_PLUS_VERSION__ = {};\nwindow.__CODEX_PLUS_BUILD__ = {};\nwindow.__CODEX_PLUS_EXTERNAL_DREAM_SKIN_RUNTIME__ = true;\nwindow.__CODEX_PLUS_DREAM_SKIN_PLATFORM__ = {};\nwindow.__CODEX_PLUS_DREAM_SKIN_REVISION__ = {};\nwindow.__CODEX_PLUS_DREAM_SKIN_ART__ = {};\nwindow.__CODEX_PLUS_DREAM_SKIN_ART_SIGNATURE__ = {};\nwindow.__CODEX_PLUS_DREAM_SKIN_THEME__ = {};\nwindow.__CODEX_PLUS_PASTE_FIX__ = {};\nwindow.__CODEX_PLUS_FORCE_CHINESE_LOCALE__ = {};\nwindow.__CODEX_PLUS_STATSIG_OVERRIDES__ = {};\nwindow.__CODEX_PLUS_HIDE_OFFICIAL_USAGE_ALERT__ = {};\n{}\n{}\n{}",
        instance_identity,
        serde_json::to_string(&helper_url).expect("helper URL should serialize"),
        serde_json::to_string(crate::version::VERSION).expect("version should serialize"),
        serde_json::to_string(DIAGNOSTIC_BUILD_ID).expect("build id should serialize"),
        serde_json::to_string(dream_skin_platform()).expect("dream skin platform should serialize"),
        serde_json::to_string(DREAM_SKIN_RENDERER_REVISION)
            .expect("dream skin renderer revision should serialize"),
        serde_json::to_string(&dream_skin_art).expect("dream skin art should serialize"),
        serde_json::to_string(&dream_skin_art_signature)
            .expect("dream skin art signature should serialize"),
        dream_skin_theme,
        serde_json::to_string(&paste_fix).expect("paste fix config should serialize"),
        serde_json::to_string(&force_chinese_locale)
            .expect("force Chinese locale config should serialize"),
        serde_json::to_string(&statsig_overrides)
            .expect("statsig overrides config should serialize"),
        serde_json::to_string(&hide_official_usage_alert)
            .expect("usage alert config should serialize"),
        format!(
            "{}\n{}\n{}",
            include_str!("../../../assets/inject/composer-readiness.js"),
            format!(
                "{}\nwindow.__codexPlusNativeFastUnlock.runtime.update({});\n{}\nwindow.__codexPlusNativePredictions.runtime.update({});",
                native_fast_unlock_script(),
                json!(crate::native_fast::runtime_settings(settings, &local_api)),
                native_predictions_script(),
                json!(crate::native_predictions::runtime_settings(
                    settings, &local_api
                )),
            ),
            format!("{}\n{}", NATIVE_THREAD_GOAL_SCRIPT, renderer_runtime)
        ),
        stepwise_runtime,
        dream_skin_target_runtime,
    )
}

pub fn dream_skin_live_update_probe_script() -> String {
    format!(
        "(() => {{ const state = window.__CODEX_DREAM_SKIN_STATE__ || window.__CODEX_GLASS_VISION_SKIN_STATE__; if (window.__CODEX_PLUS_DREAM_SKIN_RUNTIME_REVISION__ !== {} || !state) return null; state.ensure?.(); return JSON.stringify({{ artSignature: String(window.__CODEX_PLUS_DREAM_SKIN_ART_SIGNATURE__ || ''), payloadSignature: String(window.__CODEX_PLUS_DREAM_SKIN_PAYLOAD_SIGNATURE__ || '') }}); }})()",
        serde_json::to_string(DREAM_SKIN_RENDERER_REVISION)
            .expect("dream skin renderer revision should serialize")
    )
}

pub fn dream_skin_live_update_script(settings: &BackendSettings, include_art: bool) -> String {
    dream_skin_target_runtime_script(settings, include_art)
}

pub fn dream_skin_art_content_signature(settings: &BackendSettings) -> String {
    let custom_path = settings.codex_app_dream_skin_image_path.trim();
    if !custom_path.is_empty()
        && crate::dream_skin::is_managed_dream_skin_image(
            Path::new(custom_path),
            &crate::paths::default_app_state_dir(),
        )
        && let Ok(bytes) = match Path::new(custom_path).extension().and_then(|s| s.to_str()) {
            Some(ext) if crate::dream_skin::video_mime(ext).is_some() => crate::dream_skin::read_skin_video(Path::new(custom_path), ext),
            _ => std::fs::read(custom_path).map_err(anyhow::Error::from),
        }
    {
        return dream_skin_content_signature(&bytes);
    }
    dream_skin_content_signature(&dream_skin_default_image().1)
}

pub fn dream_skin_runtime_content_signature(settings: &BackendSettings) -> String {
    let (engine, _, css) = dream_skin_target_assets(settings);
    let adjust_css = dream_skin_wallpaper_adjust_css(settings);
    let full_css = if adjust_css.is_empty() {
        css.to_string()
    } else {
        format!("{css}\n{adjust_css}")
    };
    let theme = dream_skin_theme_json(settings);
    let style_revision = dream_skin_content_signature(full_css.as_bytes());
    dream_skin_target_payload_signature(settings, engine, &style_revision, &theme)
}

fn dream_skin_content_signature(value: &[u8]) -> String {
    let hash = value.iter().fold(2_166_136_261_u32, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(16_777_619)
    });
    format!("{}-{hash:x}", value.len())
}

pub fn paste_fix_enabled_config(settings: &BackendSettings) -> Value {
    json!({ "enabled": settings.codex_app_paste_fix })
}

fn image_data_uri(mime_type: &str, bytes: &[u8]) -> String {
    format!(
        "data:{mime_type};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

pub(crate) fn image_file_data_uri(path: &Path) -> Option<String> {
    let mime_type = image_content_type(path)?;
    let bytes = std::fs::read(path).ok()?;
    Some(image_data_uri(mime_type, &bytes))
}

fn image_content_type(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("webp") => Some("image/webp"),
        Some("gif") => Some("image/gif"),
        Some("bmp") => Some("image/bmp"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_fast_renderer_waits_for_dom_and_reinjection_runs_immediately() {
        let wrapped = renderer_after_document_ready("window.started=(window.started||0)+1;");
        let test = format!(r#"
          const vm=require('node:vm'),assert=require('node:assert/strict');
          for(const ready of [false,true]){{
            let listener;
            const window={{}},document={{body:ready?{{}}:null,addEventListener:(name,callback,options)=>{{
              assert.equal(name,'DOMContentLoaded');assert.equal(options.once,true);listener=callback;
            }}}};
            vm.runInNewContext({},{{window,document}});
            assert.equal(window.started,ready?1:undefined);
            if(!ready){{document.body={{}};listener();assert.equal(window.started,1);}}
          }}
        "#, serde_json::to_string(&wrapped).unwrap());
        let output = std::process::Command::new("node").arg("-e").arg(test).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    /// 桥接连接总是先发 Page.enable，注入脚本每次页面刷新都会在根节点建立之前执行：
    /// 不管开没开原生 Fast / 输入预测，页面脚本都得包在「等文档就绪」里，且只出现这一份。
    /// 没包的话它在空的根节点上直接抛错（实测是 98-avatar-overlay-layout 的 root.toggleAttribute），
    /// 刷新后 window.codexPlus 就没了，要等看门狗重新注入。
    #[test]
    fn renderer_in_injection_always_waits_for_document_ready() {
        let wrapped = renderer_after_document_ready(renderer_script());
        for native_fast in [false, true] {
            let mut settings = BackendSettings::default();
            settings.codex_app_native_fast_unlock = native_fast;
            let script = injection_script_with_settings(57321, &settings);
            assert!(script.contains(&wrapped), "native_fast={native_fast}");
            assert_eq!(script.matches(renderer_script()).count(), 1, "native_fast={native_fast}");
        }
    }

    // 回归 #2680：注入脚本作为新文档脚本执行时根节点还不存在，皮肤运行时必须等文档就绪。
    #[test]
    fn dream_skin_runtime_in_injection_waits_for_document_ready() {
        let mut settings = BackendSettings::default();
        settings.codex_app_dream_skin_enabled = true;
        let runtime = dream_skin_target_runtime_script(&settings, false);
        assert!(!runtime.is_empty());
        let wrapped = dream_skin_target_runtime_after_document_ready(&settings);
        assert!(wrapped.contains("DOMContentLoaded"));
        let script = injection_script_with_settings(57321, &settings);
        assert!(script.contains(&wrapped));
        // 皮肤运行时只出现在包装里，不能另有一份在根节点建立前直接执行。
        assert_eq!(script.matches(runtime.as_str()).count(), 1);

        // 没开或暂停皮肤时不注入任何皮肤运行时，也不加包装。
        for (enabled, paused) in [(false, false), (true, true)] {
            settings.codex_app_dream_skin_enabled = enabled;
            settings.codex_app_dream_skin_paused = paused;
            assert!(dream_skin_target_runtime_after_document_ready(&settings).is_empty());
        }
    }

    // 回归 #3894：codex-snow-skin 上游脚本漏声明 HOME_UTILITY_CLASS 且未判空 shellMain，
    // 导致 2.9.14 的 check_install_evaluation 每次注入均因未捕获异常回滚整个桥接。
    #[test]
    fn snow_skin_runtime_installs_without_reference_error_and_does_not_break_injection() {
        let mut settings = BackendSettings::default();
        settings.codex_app_dream_skin_enabled = true;
        settings.codex_app_dream_skin_theme_config.id = "codex-snow-skin".to_string();
        settings.codex_app_dream_skin_theme_config.style_preset = "codex-snow".to_string();

        let live = dream_skin_live_update_script(&settings, true);
        let injected = dream_skin_target_runtime_after_document_ready(&settings);
        let art_setup = format!(
            "window.__CODEX_PLUS_DREAM_SKIN_ART__ = {};\nwindow.__CODEX_PLUS_DREAM_SKIN_PLATFORM__ = \"windows\";",
            serde_json::to_string(&dream_skin_art_data_uri(&settings)).unwrap(),
        );
        let test = format!(
            r#"
          const vm = require('node:vm'), assert = require('node:assert/strict');
          const makeEl = (tag) => {{
            const classes = new Set(), attrs = new Map();
            const el = {{
              tagName: tag.toUpperCase(), id: '', dataset: {{}},
              style: {{ setProperty() {{}}, removeProperty() {{}}, getPropertyValue: () => '' }},
              classList: {{
                add: (...c) => c.forEach((x) => classes.add(x)),
                remove: (...c) => c.forEach((x) => classes.delete(x)),
                toggle: (c, f) => (f === undefined ? (classes.has(c) ? classes.delete(c) : classes.add(c)) : (f ? classes.add(c) : classes.delete(c))),
              }},
              setAttribute: (k, v) => attrs.set(k, String(v)),
              getAttribute: (k) => attrs.get(k) ?? null,
              removeAttribute: (k) => attrs.delete(k),
              appendChild: (c) => {{ c.parentElement = el; return c; }},
              remove: () => {{ el.parentElement = null; }},
              querySelector: () => null,
              querySelectorAll: () => [],
              getBoundingClientRect: () => ({{ left: 0, top: 0, width: 800, height: 600 }}),
            }};
            return el;
          }};
          const makeEnv = (hasMain) => {{
            const root = makeEl('html'), head = makeEl('head'), body = makeEl('body');
            let mainEl = hasMain ? makeEl('main') : null;
            const byId = new Map();
            const track = (parent) => {{
              const orig = parent.appendChild;
              parent.appendChild = (c) => {{ if (c.id) byId.set(c.id, c); return orig(c); }};
            }};
            track(head); track(body);
            const doc = {{
              documentElement: root, head, body,
              createElement: (tag) => makeEl(tag),
              getElementById: (id) => byId.get(id) || null,
              querySelector: (sel) => sel.includes('main') ? mainEl : null,
              querySelectorAll: () => [],
              addEventListener: () => {{}},
            }};
            const win = {{}};
            const ctx = {{
              window: win, document: doc,
              MutationObserver: class {{ observe() {{}} disconnect() {{}} }},
              URL: {{ createObjectURL: () => 'blob:snow', revokeObjectURL: () => {{}} }},
              Blob: class {{}}, Uint8Array,
              atob: (s) => Buffer.from(s, 'base64').toString('binary'),
              setInterval: () => 1, clearInterval: () => {{}},
              setTimeout: () => 1, clearTimeout: () => {{}},
              console: {{ warn() {{}}, error() {{}} }},
            }};
            return {{ ctx, win, mountMain: () => {{ mainEl = makeEl('main'); }} }};
          }};

          // 1) 页面已就绪时，snow-skin 实时更新脚本不得抛 HOME_UTILITY_CLASS ReferenceError
          const liveEnv = makeEnv(true);
          vm.runInNewContext({art_setup}, liveEnv.ctx);
          const liveRes = vm.runInNewContext({live}, liveEnv.ctx);
          assert.equal(liveRes.installed, true);
          assert.match(liveEnv.win.__CODEX_DREAM_SKIN_STATE__.version, /^codex-plus:windows:snow:/);

          // 2) 页面刚启动尚无 <main> 时，注入脚本里的皮肤运行时不得把异常冒泡给 install_bridge
          const earlyEnv = makeEnv(false);
          vm.runInNewContext({art_setup}, earlyEnv.ctx);
          vm.runInNewContext({injected}, earlyEnv.ctx);
          // 后续 <main> 挂载后再触发 ensure 也能正常完成
          earlyEnv.mountMain();
          earlyEnv.win.__CODEX_DREAM_SKIN_STATE__.ensure();
        "#,
            art_setup = serde_json::to_string(&art_setup).unwrap(),
            live = serde_json::to_string(&live).unwrap(),
            injected = serde_json::to_string(&injected).unwrap(),
        );
        // 脚本含整套皮肤资源，超过 Windows 命令行长度上限，只能走标准输入。
        let mut child = std::process::Command::new("node")
            .arg("-")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), test.as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "snow-skin runtime failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn dream_skin_api_bootstrap_throws_before_root_but_wrapped_installs_after_ready() {
        let bootstrap = dream_skin_skin_api_bootstrap_script(r##"{"colors":{"background":"#102030"}}"##);
        let test = format!(r#"
          const vm=require('node:vm'),assert=require('node:assert/strict');
          const run=(source)=>{{
            let listener=null,observed=null;
            const props={{}};
            const root={{style:{{setProperty:(name,value)=>{{props[name]=value;}}}}}};
            // 与 Chromium 新文档脚本一致：根节点、head、body 都还是 null。
            const document={{documentElement:null,body:null,querySelectorAll:()=>[],
              addEventListener:(name,callback,options)=>{{
                assert.equal(name,'DOMContentLoaded');assert.equal(options.once,true);listener=callback;
              }}}};
            class MutationObserver{{
              observe(node){{if(!node)throw new TypeError("parameter 1 is not of type 'Node'");observed=node;}}
              disconnect(){{}}
            }}
            const window={{}};
            vm.runInNewContext(source,{{window,document,MutationObserver,setTimeout,clearTimeout}});
            return {{document,root,props,ready:()=>{{document.documentElement=root;document.body={{}};listener();}},observed:()=>observed}};
          }};
          // 未包装：新文档阶段直接抛错，整份皮肤运行时就此中断。
          // vm 里抛出的 TypeError 属于另一个 realm，按 name 判断。
          assert.throws(()=>run({raw}),(error)=>error.name==='TypeError');
          // 包装后：新文档阶段不碰 DOM，文档就绪时正常写主题变量、监听根节点。
          const env=run({wrapped});
          assert.deepEqual(env.props,{{}});
          env.ready();
          assert.equal(env.props['--ds-theme-color-background'],'#102030');
          assert.equal(env.observed(),env.root);
        "#,
            raw = serde_json::to_string(&bootstrap).unwrap(),
            wrapped = serde_json::to_string(&renderer_after_document_ready(&bootstrap)).unwrap(),
        );
        let output = std::process::Command::new("node").arg("-e").arg(test).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    // #3233：壁纸透出是 Codex++ 设置里的偏好，注入时作为 userTransparency 并进主题配置。
    #[test]
    fn dream_skin_user_transparency_is_injected_only_when_set() {
        let mut settings = BackendSettings::default();
        settings.codex_app_dream_skin_enabled = true;
        let theme_assignment = |settings: &BackendSettings| {
            format!("window.__CODEX_PLUS_DREAM_SKIN_THEME__ = {};", dream_skin_theme_json(settings))
        };

        // 没设：主题配置原样序列化，字节和签名都与以前一致，现有用户外观不变。
        let plain = serde_json::to_string(&settings.codex_app_dream_skin_theme_config).unwrap();
        assert_eq!(dream_skin_theme_json(&settings), plain);
        assert!(!plain.contains("userTransparency"));
        let unset_signature = dream_skin_runtime_content_signature(&settings);
        assert!(injection_script_with_settings(57321, &settings).contains(&theme_assignment(&settings)));

        settings.codex_app_dream_skin_user_transparency = Some(40);
        let theme: Value = serde_json::from_str(&dream_skin_theme_json(&settings)).unwrap();
        assert_eq!(theme["userTransparency"], 40);
        // 设置里存的主题配置本身不带它：主题库「已修改」比较、导出主题包都不受影响。
        assert!(!settings.codex_app_dream_skin_theme_config.extra_fields.contains_key("userTransparency"));
        // 启动注入和实时更新拿到的是同一份主题配置；签名跟着变，实时应用才会重跑皮肤。
        assert!(injection_script_with_settings(57321, &settings).contains(&theme_assignment(&settings)));
        assert!(dream_skin_live_update_script(&settings, false).contains(&theme_assignment(&settings)));
        assert_ne!(dream_skin_runtime_content_signature(&settings), unset_signature);

        // 设了偏好就盖过主题配置里手写的同名值；没设时那份手写值照旧生效。
        settings
            .codex_app_dream_skin_theme_config
            .extra_fields
            .insert("userTransparency".to_string(), json!(100));
        let theme: Value = serde_json::from_str(&dream_skin_theme_json(&settings)).unwrap();
        assert_eq!(theme["userTransparency"], 40);
        settings.codex_app_dream_skin_user_transparency = None;
        let theme: Value = serde_json::from_str(&dream_skin_theme_json(&settings)).unwrap();
        assert_eq!(theme["userTransparency"], 100);
    }

    #[test]
    fn dream_skin_wallpaper_adjust_css_is_empty_by_default_and_updates_signature() {
        let mut settings = BackendSettings::default();
        settings.codex_app_dream_skin_enabled = true;
        assert!(dream_skin_wallpaper_adjust_css(&settings).is_empty());
        let base_sig = dream_skin_runtime_content_signature(&settings);

        settings.codex_app_dream_skin_wallpaper_blur = Some(12);
        settings.codex_app_dream_skin_wallpaper_scale = Some(125);
        settings.codex_app_dream_skin_wallpaper_offset_x = Some(30);
        settings.codex_app_dream_skin_wallpaper_offset_y = Some(70);
        let css = dream_skin_wallpaper_adjust_css(&settings);
        assert!(css.contains("blur(12px)"));
        assert!(css.contains("scale(1.250)"));
        assert!(css.contains("30% 70%"));
        assert_ne!(dream_skin_runtime_content_signature(&settings), base_sig);
    }

    // 字段名和换算以上游渲染器为准：透出 40% => 面板 alpha .6；没设时回到上游自己的默认。
    #[test]
    fn upstream_dream_skin_renderer_reads_injected_user_transparency() {
        for renderer in [
            include_str!("../../../assets/inject/upstream/dream-skin/macos/renderer-inject.js"),
            include_str!("../../../assets/inject/upstream/dream-skin/windows/renderer-inject.js"),
        ] {
            let start = renderer.find("const userAlpha =").expect("upstream userAlpha");
            let end = renderer[start..].find("const backgroundAlpha").expect("upstream panelAlpha") + start;
            let formula = &renderer[start..end];
            let mut settings = BackendSettings::default();
            settings.codex_app_dream_skin_user_transparency = Some(40);
            let set = dream_skin_theme_json(&settings);
            let test = format!(
                r#"
                  const assert=require('node:assert/strict');
                  const alpha=(THEME)=>{{const explicitAlpha=()=>null;{formula}return panelAlpha;}};
                  assert.equal(alpha({set}),0.6);
                  assert.equal(alpha({{}}),0.7);
                "#,
            );
            let output = std::process::Command::new("node").arg("-e").arg(test).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        }
    }

    #[test]
    fn native_shell_compatibility_is_present_without_managed_safe_css() {
        let temp = tempfile::tempdir().unwrap();
        for image in [String::new(), temp.path().join("selected.png").to_string_lossy().into_owned()] {
            let mut settings = BackendSettings::default();
            settings.codex_app_dream_skin_enabled = true;
            settings.codex_app_dream_skin_image_path = image;
            assert!(managed_dream_skin_css(&settings).is_empty());
            let script = dream_skin_target_runtime_script(&settings, false);
            assert!(script.contains("全尺寸 shell"));
            assert!(script.contains("data-app-shell-surface-backing"));
            assert!(script.contains("data-app-action-sidebar-thread-row"));
            assert!(script.contains("--app-shell-content-fade"));
            assert!(script.contains("after:bg-linear-to-b"));
            settings.codex_app_dream_skin_paused = true;
            assert!(dream_skin_target_runtime_script(&settings, false).is_empty());
        }
    }

    #[test]
    fn injection_does_not_project_retired_plugin_cache() {
        let script = injection_script_with_settings(57321, &BackendSettings::default());
        assert!(!script.contains("window.__CODEX_PLUS_PLUGIN_MARKETPLACES__ ="));
    }

    #[test]
    fn pet_media_is_not_embedded_in_the_injection_script() {
        // 桌宠与大肥鱼改成了 Agent 桌宠拓展：引擎随拓展包发布，素材经 /whale/media 取，注入脚本不再带它们。
        let script = injection_script(57321);
        assert!(!script.contains("__CODEX_PLUS_WHALE_ENGINE__"));
        assert!(!script.contains("__CODEX_PLUS_WHALE_ASSETS__"));
        assert!(!script.contains("__CODEX_PLUS_AGENT_PET_SOUNDS__"));
    }

    #[test]
    fn whale_media_preserves_original_audio_and_animation_bytes() {
        let media = whale_media();
        assert_eq!(media["status"], "ok");
        let values = &media["assets"];
        assert_eq!(values.as_object().unwrap().len(), 10);
        for (name, mime, expected) in WHALE_MEDIA {
            let uri = values[*name].as_str().unwrap();
            let prefix = format!("data:{mime};base64,");
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(uri.strip_prefix(&prefix).unwrap())
                .unwrap();
            assert_eq!(&decoded, expected);
        }
        let image = base64::engine::general_purpose::STANDARD
            .decode(media["image"].as_str().unwrap().strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        assert_eq!(image, WHALE_DEFAULT_IMAGE);
        // 桌宠按压音与大肥鱼内置音效是同一份原样素材。
        let sounds = agent_pet_sounds();
        assert_eq!(sounds["duck"]["press"], values["Ya1.mp3"]);
        assert_eq!(sounds["fx1"]["release"], values["D2.mp3"]);
    }

    #[test]
    fn community_shell_css_only_changes_native_surface_paint_and_insets() {
        let css = DREAM_SKIN_COMMUNITY_COMPAT_CSS;
        assert!(css.contains("[data-codex-os=\"win32\"]"));
        assert!(css.contains("[data-dream-task-mode=\"full\"]"));
        assert!(css.contains("--app-shell-titlebar-height: 0px"));
        assert!(css.contains("[data-app-action-timeline-scroll]"));
        assert!(css.contains("[role=\"menu\"]"));
        for excluded in [
            "opacity:",
            "z-index:",
            "position:",
            "img",
            "canvas",
            "video",
        ] {
            assert!(
                !css.contains(excluded),
                "unexpected media/layer override: {excluded}"
            );
        }
    }

    #[test]
    fn wallpaper_shell_compatibility_is_gated_and_preserves_theme_colors() {
        let css = DREAM_SKIN_COMMUNITY_COMPAT_CSS;
        let wallpaper_rules = css.split("@layer theme {").nth(1).unwrap();
        for rule in wallpaper_rules.split('}').filter(|rule| rule.contains('{')) {
            let selector = rule.split('{').next().unwrap();
            for guard in [
                "[data-dream-skin=\"active\"]",
                "[data-dream-art-ready=\"true\"]",
                "[data-dream-art-wide=\"true\"]",
                "[data-dream-task-mode=\"ambient\"]",
                "[data-dream-task-mode=\"banner\"]",
                "[data-dream-task-mode=\"full\"]",
            ] {
                assert!(
                    selector.contains(guard),
                    "unguarded wallpaper rule: {selector}"
                );
            }
        }
        assert!(wallpaper_rules.contains("_PageSurfaceLayout_"));
        assert!(wallpaper_rules.contains("main[data-app-shell-main-surface]"));
        assert!(wallpaper_rules.contains("background-color: transparent !important"));
        assert!(wallpaper_rules.contains("rgb(var(--ds-panel-rgb) / .68)"));
        assert!(wallpaper_rules.contains("color: var(--ds-text) !important"));
        assert!(wallpaper_rules.contains("[data-app-shell-titlebar=\"true\"]"));
        assert!(wallpaper_rules.contains("#codex-plus-usage-statusline"));
        assert!(wallpaper_rules.contains(".codex-token-usage-badge"));
    }
}
