import assert from "node:assert/strict";
import test from "node:test";
import {
  DARK_WINDOW_BG,
  LIGHT_WINDOW_BG,
  parseThemePreference,
  resolveTheme,
  themeBackgroundColor,
  toggledThemePreference,
} from "./theme-mode.ts";

test("老用户存的固定主题原样沿用，没存过或存坏了默认跟随系统", () => {
  assert.equal(parseThemePreference("dark"), "dark");
  assert.equal(parseThemePreference("light"), "light");
  assert.equal(parseThemePreference("system"), "system");
  assert.equal(parseThemePreference(null), "system");
  assert.equal(parseThemePreference("blue"), "system");
});

test("跟随系统时按系统外观解析，固定模式不受系统影响", () => {
  assert.equal(resolveTheme("system", true), "dark");
  assert.equal(resolveTheme("system", false), "light");
  assert.equal(resolveTheme("dark", false), "dark");
  assert.equal(resolveTheme("light", true), "light");
});

test("快捷切换按当前看到的颜色切到另一种固定模式", () => {
  assert.equal(toggledThemePreference("dark"), "light");
  assert.equal(toggledThemePreference("light"), "dark");
});

test("深浅主题映射到与 CSS --background 一致的窗口底色（#3909）", () => {
  assert.equal(themeBackgroundColor("dark"), DARK_WINDOW_BG);
  assert.equal(themeBackgroundColor("light"), LIGHT_WINDOW_BG);
  assert.equal(DARK_WINDOW_BG, "#151516");
  assert.equal(LIGHT_WINDOW_BG, "#ffffff");
});
