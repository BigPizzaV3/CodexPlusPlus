import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";

const read = (file: string) => readFileSync(new URL(file, import.meta.url), "utf8");

test("Skydive 只在支持的平台由管理器按钮发起，不随页面加载或下发模型列表", () => {
  const ui = read("./SkydiveControl.tsx");
  assert.match(read("./RelayScreen.tsx"), /<SkydiveControl onComputerUse=\{onComputerUse\} \/>/);
  assert.match(read("./App.tsx"), /onComputerUse=\{\(\) => void navigate\("computerUse"\)\}/);
  assert.match(ui, /enhancementPlatform !== "macos" && enhancementPlatform !== "windows"/);
  assert.match(ui, /invoke<SkydiveStatus>\("check_chatgpt_skydive"\)/);
  assert.match(ui, /invoke<SkydiveStatus>\("open_chatgpt_skydive",/);
  assert.match(ui, /https:\/\/help\.openai\.com\/en\/articles\/20001745/);
  assert.doesNotMatch(ui, /useEffect|providerId|apiKey/);
  assert.match(read("../src-tauri/src/lib.rs"), /skydive::open_chatgpt_skydive,/);
  const host = read("../src-tauri/src/skydive.rs");
  assert.match(host, /fn open_chatgpt_skydive\(\s*window: tauri::WebviewWindow,\s*allow_alternate: Option<bool>,?\s*\)/);
  assert.match(host, /fn check_chatgpt_skydive\(window: tauri::WebviewWindow\)/);
  assert.equal(host.match(/window\.label\(\) != crate::MAIN_WINDOW_LABEL/g)?.length, 2);
  assert.match(host, /window\.label\(\) != crate::MAIN_WINDOW_LABEL[\s\S]*?return SkydiveStatus::OpenFailed/);
  assert.doesNotMatch(read("../../../assets/inject/renderer-inject/91-extension-api.js"), /skydive/i);
});

const js = ts.transpileModule(read("./SkydiveControl.tsx"), {
  compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2022 },
}).outputText;

function mount(platform: string, status: string) {
  const calls: unknown[][] = [];
  const jsx = (type: string, props: any) => ({ type, ...props });
  let cursor = 0;
  const state: unknown[] = [];
  const deps: Record<string, unknown> = {
    "react/jsx-runtime": { jsx, jsxs: jsx },
    react: { useState: (initial: unknown) => {
      const index = cursor++;
      return [state[index] ?? initial, (value: unknown) => { state[index] = value; }];
    } },
    "./app-shared": { enhancementPlatform: platform },
    "./i18n": { t: (value: string) => value },
    "@tauri-apps/api/core": { invoke: async (...args: unknown[]) => {
      calls.push(args);
      return args[0] === "check_chatgpt_skydive" ? status : "requested";
    } },
  };
  const exports: Record<string, any> = {};
  new Function("exports", "require", js)(exports, (id: string) => deps[id] ?? {});
  const render = () => {
    cursor = 0;
    return exports.SkydiveControl({ onComputerUse: () => calls.push(["computerUse"]) });
  };
  const buttons = () => render().children[0].children;
  return { calls, render, buttons };
}

test("只读检查不打开客户端，显示备用安装后由用户另点打开", async () => {
  const { calls, buttons, render } = mount("macos", "alternateAvailable");
  assert.equal(buttons()[1].children, "打开 Skydive");
  assert.deepEqual(calls, []);
  buttons()[0].onClick();
  await Promise.resolve();
  assert.deepEqual(calls, [["check_chatgpt_skydive"]]);
  assert.equal(buttons()[1].children, "打开另一版本");
  buttons()[1].onClick();
  await Promise.resolve();
  assert.deepEqual(calls[1], ["open_chatgpt_skydive", { allowAlternate: true }]);
  assert.equal(buttons()[1].children, "打开 Skydive");
  render().children[2].children.onClick();
  assert.deepEqual(calls[2], ["computerUse"]);
  assert.equal(calls.length, 3);
});

test("Windows 不能自动切换安装，且不展示仅限 Mac 的入口", async () => {
  for (const status of ["ready", "unverified", "missingDesktop", "updateApp", "unsupportedOs"]) {
    const { calls, buttons, render } = mount("windows", status);
    buttons()[0].onClick();
    await Promise.resolve();
    assert.equal(render().children[2], null);
    assert.ok(render().children[1].children);
    buttons()[1].onClick();
    await Promise.resolve();
    assert.deepEqual(calls[1], ["open_chatgpt_skydive", { allowAlternate: false }]);
  }
  assert.equal(mount("linux", "ready").render(), null);
});
