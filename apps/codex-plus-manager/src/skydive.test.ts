import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const read = (file: string) => readFileSync(new URL(file, import.meta.url), "utf8");

test("Skydive 只在支持的平台由管理器按钮发起，不随页面加载或下发模型列表", () => {
  const ui = read("./SkydiveControl.tsx");
  assert.match(read("./RelayScreen.tsx"), /<SkydiveControl \/>/);
  assert.match(ui, /enhancementPlatform !== "macos" && enhancementPlatform !== "windows"/);
  assert.match(ui, /onClick=\{\(\) => void open\(false\)\}/);
  assert.match(ui, /invoke<SkydiveStatus>\("open_chatgpt_skydive"\)/);
  assert.match(ui, /https:\/\/help\.openai\.com\/en\/articles\/20001745/);
  assert.doesNotMatch(ui, /useEffect|providerId|apiKey/);
  assert.match(read("../src-tauri/src/lib.rs"), /skydive::open_chatgpt_skydive,/);
  const host = read("../src-tauri/src/skydive.rs");
  assert.match(host, /fn open_chatgpt_skydive\(window: tauri::WebviewWindow\)/);
  assert.match(host, /window\.label\(\) != crate::MAIN_WINDOW_LABEL[\s\S]*?return SkydiveStatus::OpenFailed/);
  assert.doesNotMatch(read("../../../assets/inject/renderer-inject/91-extension-api.js"), /skydive/i);
});
