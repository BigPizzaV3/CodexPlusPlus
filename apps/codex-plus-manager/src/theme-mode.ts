import { invoke, isTauri } from "@tauri-apps/api/core";

// 界面主题（#2825）：除了固定深色 / 浅色，还能跟随系统外观。
// 主窗口和托盘面板共用 localStorage 里的同一个键；老用户存的 "dark" / "light" 原样沿用，
// 没存过（新装）的默认跟随系统。

export type ThemePreference = "system" | "dark" | "light";
export type ResolvedTheme = "dark" | "light";

export const THEME_STORAGE_KEY = "codex-plus-theme";
/** 与 styles.css `:root.dark` / `:root.light` 的 `--background` 保持一致（#3909）。 */
export const DARK_WINDOW_BG = "#151516";
export const LIGHT_WINDOW_BG = "#ffffff";
const SYSTEM_DARK_QUERY = "(prefers-color-scheme: dark)";

export function themeBackgroundColor(theme: ResolvedTheme): string {
  return theme === "dark" ? DARK_WINDOW_BG : LIGHT_WINDOW_BG;
}

export function parseThemePreference(raw: string | null | undefined): ThemePreference {
  return raw === "dark" || raw === "light" ? raw : "system";
}

export function resolveTheme(preference: ThemePreference, systemPrefersDark: boolean): ResolvedTheme {
  if (preference === "system") return systemPrefersDark ? "dark" : "light";
  return preference;
}

/** 侧栏 / 命令面板的「切换主题」：按当前看到的颜色切到另一种，并改为固定模式。 */
export function toggledThemePreference(current: ResolvedTheme): ThemePreference {
  return current === "dark" ? "light" : "dark";
}

export function loadThemePreference(): ThemePreference {
  try {
    return parseThemePreference(window.localStorage.getItem(THEME_STORAGE_KEY));
  } catch {
    return "system";
  }
}

export function storeThemePreference(preference: ThemePreference) {
  try {
    window.localStorage.setItem(THEME_STORAGE_KEY, preference);
  } catch {
    // 存不下就只在本次生效。
  }
}

export function systemPrefersDark(): boolean {
  try {
    return window.matchMedia?.(SYSTEM_DARK_QUERY).matches ?? true;
  } catch {
    return true;
  }
}

/** 订阅系统外观变化；返回取消订阅。 */
export function watchSystemTheme(onChange: (prefersDark: boolean) => void): () => void {
  let query: MediaQueryList | undefined;
  try {
    query = window.matchMedia?.(SYSTEM_DARK_QUERY);
  } catch {
    query = undefined;
  }
  if (!query) return () => undefined;
  const listener = (event: MediaQueryListEvent) => onChange(event.matches);
  query.addEventListener("change", listener);
  return () => query?.removeEventListener("change", listener);
}

export function applyResolvedTheme(theme: ResolvedTheme) {
  const root = document.documentElement;
  root.classList.toggle("dark", theme === "dark");
  root.classList.toggle("light", theme === "light");
  root.style.colorScheme = theme;
  root.style.backgroundColor = themeBackgroundColor(theme);
}

/** 同步主题偏好与底色到 Rust 宿主（HWND + WebView2 DefaultBackgroundColor，#3909）。 */
export async function syncMainWindowTheme(
  preference: ThemePreference,
  resolved: ResolvedTheme,
): Promise<ResolvedTheme> {
  try {
    if (!isTauri()) return resolved;
    const effective = await invoke<string>("sync_main_window_theme", { preference, resolved });
    return effective === "dark" || effective === "light" ? effective : resolved;
  } catch {
    return resolved;
  }
}
