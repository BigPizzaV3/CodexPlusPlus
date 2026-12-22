//! 主窗口主题与底色同步（#3909）：
//! 建窗时按已保存的界面主题偏好（深色 / 浅色 / 跟随系统）提前设置原生窗口与 WebView 底色，
//! 运行期切换主题或系统外观变化时同步更新 HWND（`WM_ERASEBKGND`）和 WebView2（`DefaultBackgroundColor`），
//! 轻量模式销毁重建主窗口时沿用同一份缓存，避免首次显示和最大化时露出不匹配的白色背景帧。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tauri::window::Color;
use tauri::{AppHandle, Manager, Runtime, Theme, WebviewWindow};

/// 深色模式底色：对应 `src/styles.css` `:root.dark` 的 `--background: 240 2% 8.4%`（`#151516`）。
pub const DARK_BACKGROUND_COLOR: Color = Color(21, 21, 22, 255);
/// 浅色模式底色：对应 `src/styles.css` `:root.light` 的 `--background: 0 0% 100%`（`#ffffff`）。
pub const LIGHT_BACKGROUND_COLOR: Color = Color(255, 255, 255, 255);

const THEME_PREFERENCE_FILE: &str = "manager-theme.txt";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowThemePreference {
    System,
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedWindowTheme {
    Dark,
    Light,
}

impl WindowThemePreference {
    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "dark" => Self::Dark,
            "light" => Self::Light,
            _ => Self::System,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

impl ResolvedWindowTheme {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

/// 根据主题偏好与可选的系统深色状态解析实际应显示的明暗主题。
pub fn resolve_window_theme(
    preference: WindowThemePreference,
    system_prefers_dark: Option<bool>,
) -> Option<ResolvedWindowTheme> {
    match preference {
        WindowThemePreference::Dark => Some(ResolvedWindowTheme::Dark),
        WindowThemePreference::Light => Some(ResolvedWindowTheme::Light),
        WindowThemePreference::System => system_prefers_dark.map(|dark| {
            if dark {
                ResolvedWindowTheme::Dark
            } else {
                ResolvedWindowTheme::Light
            }
        }),
    }
}

/// 将已解析的明暗主题映射为与 CSS `--background` 一致的窗口与 WebView 底色。
pub fn background_color_for_theme(theme: ResolvedWindowTheme) -> Color {
    match theme {
        ResolvedWindowTheme::Dark => DARK_BACKGROUND_COLOR,
        ResolvedWindowTheme::Light => LIGHT_BACKGROUND_COLOR,
    }
}

/// 将用户主题偏好映射为 Tauri / Windows 窗口主题参数（跟随系统为 `None`）。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn tauri_theme_preference(preference: WindowThemePreference) -> Option<Theme> {
    match preference {
        WindowThemePreference::System => None,
        WindowThemePreference::Dark => Some(Theme::Dark),
        WindowThemePreference::Light => Some(Theme::Light),
    }
}

/// 将 Tauri 返回的窗口/系统主题映射为内部明暗枚举。
pub fn resolved_theme_from_tauri(theme: Theme) -> ResolvedWindowTheme {
    match theme {
        Theme::Dark => ResolvedWindowTheme::Dark,
        _ => ResolvedWindowTheme::Light,
    }
}

/// 系统主题变化时决定是否需要同步更新底色：只有偏好为「跟随系统」时才跟随系统切换。
pub fn resolve_system_theme_change_color(
    preference: WindowThemePreference,
    system_theme: Theme,
) -> Option<Color> {
    if preference != WindowThemePreference::System {
        return None;
    }
    Some(background_color_for_theme(resolved_theme_from_tauri(
        system_theme,
    )))
}

static CACHED_PREFERENCE: Mutex<Option<WindowThemePreference>> = Mutex::new(None);
static LAST_APPLIED_COLOR: Mutex<Option<Color>> = Mutex::new(None);

fn preference_file_path() -> PathBuf {
    codex_plus_core::paths::default_app_state_dir().join(THEME_PREFERENCE_FILE)
}

fn load_preference_from_path(path: &Path) -> WindowThemePreference {
    std::fs::read_to_string(path)
        .ok()
        .map(|raw| WindowThemePreference::parse(&raw))
        .unwrap_or(WindowThemePreference::System)
}

fn save_preference_to_path(path: &Path, preference: WindowThemePreference) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, preference.as_str());
}

fn current_preference() -> WindowThemePreference {
    let Ok(mut slot) = CACHED_PREFERENCE.lock() else {
        return load_preference_from_path(&preference_file_path());
    };
    if let Some(pref) = *slot {
        return pref;
    }
    let loaded = load_preference_from_path(&preference_file_path());
    *slot = Some(loaded);
    loaded
}

fn update_preference(preference: WindowThemePreference) {
    let changed = if let Ok(mut slot) = CACHED_PREFERENCE.lock() {
        let prev = *slot;
        *slot = Some(preference);
        prev != Some(preference)
    } else {
        true
    };
    if changed {
        save_preference_to_path(&preference_file_path(), preference);
    }
}

#[cfg(windows)]
fn platform_system_prefers_dark() -> Option<bool> {
    codex_plus_core::windows_system_prefers_dark()
}

#[cfg(not(windows))]
fn platform_system_prefers_dark() -> Option<bool> {
    None
}

/// 建窗前读取主题偏好与可提前确定的底色（Windows 上连同跟随系统也能在建窗前读出精确颜色）。
pub fn initial_builder_theme_and_color() -> (WindowThemePreference, Option<Color>) {
    let preference = current_preference();
    let color = resolve_window_theme(preference, platform_system_prefers_dark())
        .map(background_color_for_theme);
    (preference, color)
}

/// 窗口销毁或准备重建前清空已应用底色缓存，避免新窗口跳过同步。
pub fn reset_applied_color_cache() {
    if let Ok(mut slot) = LAST_APPLIED_COLOR.lock() {
        *slot = None;
    }
}

fn apply_background_color_if_changed<R: Runtime>(window: &WebviewWindow<R>, color: Color) {
    let already_applied = LAST_APPLIED_COLOR
        .lock()
        .ok()
        .is_some_and(|slot| *slot == Some(color));
    if already_applied {
        return;
    }
    if window.set_background_color(Some(color)).is_ok()
        && let Ok(mut slot) = LAST_APPLIED_COLOR.lock()
    {
        *slot = Some(color);
    }
}

/// 建窗后立即登记 builder 已设置的底色；若建窗前尚未能确定系统主题（如非 Windows 跟随系统，
/// 或 Windows 缺少注册表项），趁窗口仍处于隐藏状态通过 `window.theme()` 补齐一次底色。
pub fn apply_after_build<R: Runtime>(
    window: &WebviewWindow<R>,
    preference: WindowThemePreference,
    builder_color: Option<Color>,
) {
    if let Ok(mut slot) = LAST_APPLIED_COLOR.lock() {
        *slot = builder_color;
    }
    if builder_color.is_none()
        && let Ok(window_theme) = window.theme()
    {
        let resolved = match preference {
            WindowThemePreference::Dark => ResolvedWindowTheme::Dark,
            WindowThemePreference::Light => ResolvedWindowTheme::Light,
            WindowThemePreference::System => resolved_theme_from_tauri(window_theme),
        };
        apply_background_color_if_changed(window, background_color_for_theme(resolved));
    }
}

/// 收到 `WindowEvent::ThemeChanged` 时同步底色（仅在跟随系统模式下生效）。
pub fn handle_system_theme_changed<R: Runtime>(window: &WebviewWindow<R>, theme: Theme) {
    if let Some(color) = resolve_system_theme_change_color(current_preference(), theme) {
        apply_background_color_if_changed(window, color);
    }
}

/// 前端启动及运行期切换主题后调用：持久化偏好并同步原生窗口 + WebView2 底色。
/// 返回宿主侧最终解析出的明暗主题（`"dark"` / `"light"`），供跟随系统切换时立刻对齐。
#[tauri::command]
pub fn sync_main_window_theme<R: Runtime>(
    app: AppHandle<R>,
    preference: String,
    resolved: String,
) -> String {
    let pref = WindowThemePreference::parse(&preference);
    update_preference(pref);
    let fallback = ResolvedWindowTheme::parse(&resolved).unwrap_or(ResolvedWindowTheme::Dark);

    let Some(window) = app.get_webview_window(crate::MAIN_WINDOW_LABEL) else {
        let effective =
            resolve_window_theme(pref, platform_system_prefers_dark()).unwrap_or(fallback);
        return effective.as_str().to_string();
    };

    // Windows 上同步窗口级主题（标题栏暗色属性与 WebView2 PreferredColorScheme）；
    // macOS 上 `set_theme` 是全局应用外观，不在这里改动以免影响原生标题栏与系统弹窗。
    #[cfg(windows)]
    let _ = window.set_theme(tauri_theme_preference(pref));

    let effective = match pref {
        WindowThemePreference::Dark => ResolvedWindowTheme::Dark,
        WindowThemePreference::Light => ResolvedWindowTheme::Light,
        WindowThemePreference::System => window
            .theme()
            .ok()
            .map(resolved_theme_from_tauri)
            .or_else(|| {
                platform_system_prefers_dark().map(|dark| {
                    if dark {
                        ResolvedWindowTheme::Dark
                    } else {
                        ResolvedWindowTheme::Light
                    }
                })
            })
            .unwrap_or(fallback),
    };

    apply_background_color_if_changed(&window, background_color_for_theme(effective));
    effective.as_str().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_theme_preference_with_system_fallback() {
        assert_eq!(
            WindowThemePreference::parse("dark"),
            WindowThemePreference::Dark
        );
        assert_eq!(
            WindowThemePreference::parse("light"),
            WindowThemePreference::Light
        );
        assert_eq!(
            WindowThemePreference::parse("system"),
            WindowThemePreference::System
        );
        assert_eq!(
            WindowThemePreference::parse("  light \n"),
            WindowThemePreference::Light
        );
        assert_eq!(
            WindowThemePreference::parse("unknown"),
            WindowThemePreference::System
        );
        assert_eq!(
            WindowThemePreference::parse(""),
            WindowThemePreference::System
        );
    }

    #[test]
    fn resolves_theme_and_background_colors_for_all_modes() {
        assert_eq!(
            resolve_window_theme(WindowThemePreference::Dark, Some(false)),
            Some(ResolvedWindowTheme::Dark)
        );
        assert_eq!(
            resolve_window_theme(WindowThemePreference::Light, Some(true)),
            Some(ResolvedWindowTheme::Light)
        );
        assert_eq!(
            resolve_window_theme(WindowThemePreference::System, Some(true)),
            Some(ResolvedWindowTheme::Dark)
        );
        assert_eq!(
            resolve_window_theme(WindowThemePreference::System, Some(false)),
            Some(ResolvedWindowTheme::Light)
        );
        assert_eq!(
            resolve_window_theme(WindowThemePreference::System, None),
            None
        );

        assert_eq!(
            background_color_for_theme(ResolvedWindowTheme::Dark),
            Color(21, 21, 22, 255)
        );
        assert_eq!(
            background_color_for_theme(ResolvedWindowTheme::Light),
            Color(255, 255, 255, 255)
        );
    }

    #[test]
    fn maps_tauri_theme_and_gates_system_theme_change_updates() {
        assert_eq!(tauri_theme_preference(WindowThemePreference::System), None);
        assert_eq!(
            tauri_theme_preference(WindowThemePreference::Dark),
            Some(Theme::Dark)
        );
        assert_eq!(
            tauri_theme_preference(WindowThemePreference::Light),
            Some(Theme::Light)
        );

        assert_eq!(
            resolve_system_theme_change_color(WindowThemePreference::System, Theme::Light),
            Some(LIGHT_BACKGROUND_COLOR)
        );
        assert_eq!(
            resolve_system_theme_change_color(WindowThemePreference::System, Theme::Dark),
            Some(DARK_BACKGROUND_COLOR)
        );
        // 固定模式不受系统主题切换影响。
        assert_eq!(
            resolve_system_theme_change_color(WindowThemePreference::Dark, Theme::Light),
            None
        );
        assert_eq!(
            resolve_system_theme_change_color(WindowThemePreference::Light, Theme::Dark),
            None
        );
    }

    #[test]
    fn persists_and_reloads_theme_preference_roundtrip() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("nested").join(THEME_PREFERENCE_FILE);

        assert_eq!(
            load_preference_from_path(&path),
            WindowThemePreference::System
        );

        save_preference_to_path(&path, WindowThemePreference::Dark);
        assert_eq!(
            load_preference_from_path(&path),
            WindowThemePreference::Dark
        );

        save_preference_to_path(&path, WindowThemePreference::Light);
        assert_eq!(
            load_preference_from_path(&path),
            WindowThemePreference::Light
        );
    }
}
