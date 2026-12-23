import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";

const read = (file: string) => readFileSync(new URL(file, import.meta.url), "utf8");

test("Skydive 只在支持的平台由管理器按钮发起，不随页面加载或下发模型列表", () => {
  const ui = read("./SkydiveControl.tsx");
  assert.match(read("./RelayScreen.tsx"), /<SkydiveControl\s+chatgptCompatEnabled=\{normalized\.chatgptCompatEnabled === true\}\s+codexAppSkipCloudSession=\{normalized\.codexAppSkipCloudSession === true\}\s+nativeAuthMode=\{[^}]*nativeAuthSelection\?\.mode\}\s+onComputerUse=\{onComputerUse\}\s+\/>/);
  assert.match(read("./App.tsx"), /onComputerUse=\{\(\) => void navigate\("computerUse"\)\}/);
  assert.match(ui, /enhancementPlatform !== "macos" && enhancementPlatform !== "windows"/);
  assert.match(ui, /invoke<SkydiveStatus>\("check_chatgpt_skydive"\)/);
  assert.match(ui, /invoke<SkydiveStatus>\("open_chatgpt_skydive",/);
  assert.match(ui, /https:\/\/help\.openai\.com\/en\/articles\/20001745/);
  assert.doesNotMatch(ui, /useEffect|providerId|apiKey|accountRef|token|secret/i);
  // 只传不含敏感信息的登录状态标记。
  assert.doesNotMatch(read("./RelayScreen.tsx").match(/<SkydiveControl[\s\S]*?\/>/)![0], /providerId|apiKey|relayProfiles|accountRef/);
  assert.match(read("../src-tauri/src/lib.rs"), /skydive::open_chatgpt_skydive,/);
  const host = read("../src-tauri/src/skydive.rs");
  assert.match(host, /fn open_chatgpt_skydive\(\s*window: tauri::WebviewWindow,\s*allow_alternate: Option<bool>,\s*(?:allow_unverified: Option<bool>,)?\s*\)/);
  assert.match(host, /fn check_chatgpt_skydive\(window: tauri::WebviewWindow\)/);
  assert.equal(host.match(/window\.label\(\) != crate::MAIN_WINDOW_LABEL/g)?.length, 2);
  assert.match(host, /window\.label\(\) != crate::MAIN_WINDOW_LABEL[\s\S]*?return SkydiveStatus::OpenFailed/);
  assert.doesNotMatch(read("../../../assets/inject/renderer-inject/91-extension-api.js"), /skydive/i);
});

const js = ts.transpileModule(read("./SkydiveControl.tsx"), {
  compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2022 },
}).outputText;

type Props = { chatgptCompatEnabled?: boolean; codexAppSkipCloudSession?: boolean; nativeAuthMode?: string };

function mount(platform: string, status: string, props: Props = {}, openResult = "requested") {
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
      return args[0] === "check_chatgpt_skydive" ? status : openResult;
    } },
  };
  const exports: Record<string, any> = {};
  new Function("exports", "require", js)(exports, (id: string) => deps[id] ?? {});
  const render = () => {
    cursor = 0;
    return exports.SkydiveControl({ onComputerUse: () => calls.push(["computerUse"]), ...props });
  };
  // 整块说明收在折叠里，逐层展开成一个列表。
  const kids = (node: any = render()): any[] => [node?.children].flat(Infinity).flatMap((child: any) => child && typeof child === "object" ? [child, ...kids(child)] : []);
  const part = (name: string) => kids().find((child) => child?.["data-skydive"] === name) ?? null;
  const row = () => kids().find((child) => child?.title === "Skydive");
  const computerUse = () => kids().find((child) => child?.title === "第三方模型的电脑操作") ?? null;
  const buttons = () => row().children;
  const text = (node: any): string => [node?.children].flat(Infinity).map((item) => typeof item === "string" ? item : item ? text(item) : "").join("");
  return { calls, render, buttons, part, row, computerUse, text };
}

test("只读检查不打开客户端，显示备用安装后由用户另点打开", async () => {
  const { calls, buttons, computerUse } = mount("macos", "alternateAvailable");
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
  computerUse().children.onClick();
  assert.deepEqual(calls[2], ["computerUse"]);
  assert.equal(calls.length, 3);
});

test("已确认过的另一版本在同一次检查下再次打开不用重复确认，重新检查后作废", async () => {
  const { calls, buttons } = mount("macos", "alternateAvailable");
  buttons()[0].onClick();
  await Promise.resolve();
  buttons()[1].onClick();
  await Promise.resolve();
  buttons()[1].onClick();
  await Promise.resolve();
  assert.deepEqual(calls[2], ["open_chatgpt_skydive", { allowAlternate: true }]);
  buttons()[0].onClick();
  await Promise.resolve();
  assert.equal(buttons()[1].children, "打开另一版本");
});

test("Windows 不能自动切换安装，且不展示仅限 Mac 的入口", async () => {
  for (const status of ["ready", "unverified", "missingDesktop", "updateApp", "unsupportedOs", "elevatedProcess"]) {
    const { calls, buttons, part, computerUse } = mount("windows", status);
    buttons()[0].onClick();
    await Promise.resolve();
    assert.equal(computerUse(), null);
    assert.ok(part("status").children);
    if (status === "elevatedProcess") {
      assert.match(part("status").children, /管理员/);
    }
    buttons()[1].onClick();
    await Promise.resolve();
    assert.deepEqual(calls[1], ["open_chatgpt_skydive", { allowAlternate: false }]);
  }
  assert.equal(mount("linux", "ready").render(), null);
});

test("无法验证组件时仅 Windows 展示明确确认，确认后才带 allowUnverified", async () => {
  // macOS 不展示无效的「仍尝试打开此版本」确认按钮。
  const macView = mount("macos", "unverified");
  assert.equal(macView.part("confirm"), null);
  macView.buttons()[0].onClick();
  await Promise.resolve();
  assert.equal(macView.part("confirm"), null);
  assert.ok(macView.part("status").children);
  macView.buttons()[1].onClick();
  await Promise.resolve();
  assert.deepEqual(macView.calls[1], ["open_chatgpt_skydive", { allowAlternate: false }]);
  assert.equal(macView.calls.some((call) => JSON.stringify(call[1] ?? {}).includes("allowUnverified")), false);

  // Windows 展示确认区域，且普通「打开 Skydive」不会带上确认标记。
  const winCheck = mount("windows", "unverified");
  assert.equal(winCheck.part("confirm"), null);
  winCheck.buttons()[0].onClick();
  await Promise.resolve();
  const confirm = winCheck.part("confirm");
  assert.ok(confirm);
  assert.match(winCheck.text(confirm), /仍尝试打开此版本/);
  winCheck.buttons()[1].onClick();
  await Promise.resolve();
  assert.deepEqual(winCheck.calls[1], ["open_chatgpt_skydive", { allowAlternate: false }]);
  assert.equal(winCheck.calls.some((call) => JSON.stringify(call[1] ?? {}).includes("allowUnverified")), false);

  const { calls, buttons, part } = mount("windows", "unverified");
  buttons()[0].onClick();
  await Promise.resolve();
  part("confirm").children[1].onClick();
  await Promise.resolve();
  assert.deepEqual(calls[1], ["open_chatgpt_skydive", { allowUnverified: true }]);
  // 已确认并成功发出请求后，再点「打开 Skydive」沿用确认，不再回到确认提示。
  buttons()[1].onClick();
  await Promise.resolve();
  assert.deepEqual(calls[2], ["open_chatgpt_skydive", { allowUnverified: true }]);
  buttons()[0].onClick();
  await Promise.resolve();
  assert.ok(part("confirm"));
});

test("解锁更多入口、纯 API、跳过云会话会提前提示，并保留第三方中转", () => {
  const clean = mount("macos", "ready");
  for (const name of ["compat", "noLogin", "skipCloud"]) assert.equal(clean.part(name), null);
  assert.equal(mount("macos", "ready", { chatgptCompatEnabled: false, nativeAuthMode: "account" }).part("compat"), null);

  const compat = mount("windows", "ready", { chatgptCompatEnabled: true, nativeAuthMode: "local" });
  assert.match(compat.text(compat.part("compat")), /纯 API.*解锁了更多入口.*不会显示或启用 Skydive.*真实 ChatGPT 账号并重启 Codex.*第三方中转仍可继续用于模型对话/);
  assert.equal(compat.part("noLogin"), null);

  const none = mount("macos", "ready", { nativeAuthMode: "none" });
  assert.match(none.text(none.part("noLogin")), /纯 API.*已保存的真实 ChatGPT 账号.*第三方中转仍可继续用于模型对话/);

  const skip = mount("windows", "ready", { codexAppSkipCloudSession: true });
  assert.match(skip.text(skip.part("skipCloud")), /跳过云会话连接.*关闭该选项.*真实 ChatGPT 账号.*第三方中转仍可继续用于模型对话/);
});

test("macOS 与 Windows 都说明 Skydive 不能直连第三方 API，并给出并存和电脑操作两种做法", () => {
  const mac = mount("macos", "ready");
  const win = mount("windows", "ready");
  for (const view of [mac, win]) {
    const guide = view.text(view.part("thirdParty"));
    assert.match(guide, /无法直接连接第三方 Responses \/ Chat API/);
    assert.match(guide, /方案一.*真实 ChatGPT 账号.*第三方中转.*并存/);
    assert.match(guide, /方案二.*Codex 自带的 Computer Use/);
  }
  assert.match(mac.text(mac.part("thirdParty")), /codex-plus-cu/);
  assert.doesNotMatch(win.text(win.part("thirdParty")), /codex-plus-cu/);
  assert.equal(win.computerUse(), null);
});

test("⌘K 搜 skydive 能命中「连接与供应商」页面命令", () => {
  const palette = read("./CommandPalette.tsx");
  assert.match(palette, /routeSearchAliases[^=]*=\s*\{\s*relay:\s*"skydive"\s*\}/);
  assert.match(palette, /filterCommands\(withRouteAliases\(commands\), query\)/);
});
