import assert from "node:assert/strict";
import { test } from "node:test";
import { readFile } from "node:fs/promises";
import vm from "node:vm";
import ts from "typescript";
import { readAppSource } from "./app-source.test-helper.ts";

/**
 * 「远程控制」页：前端只调一条 `remote_control_request`，按 action 分发；
 * 钉死路由登记、命令名与后端注册一致、文案都有英文。
 */
const read = (path: string) => readFile(new URL(path, import.meta.url), "utf8");

test("隧道重连、跨窗口开关与迟到的状态轮询保持一致", async () => {
  const code = ts.transpileModule(await read("./RemoteControlPage.tsx"), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2022 },
  }).outputText;
  const window = new EventTarget();
  const hooks: any[] = [];
  const controls = new Map<string, any>();
  const requests: Array<{ action: string; resolve: (value: unknown) => void }> = [];
  const exports: Record<string, any> = {};
  let cursor = 0;
  let poll: (() => Promise<void>) | undefined;
  let copied = "";
  const jsx = (_: unknown, props: any) => controls.set(props.label ?? props["aria-label"], props);
  const modules: Record<string, unknown> = {
    react: {
      useRef: (current: unknown) => hooks[cursor++] ??= { current },
      useCallback: (fn: unknown) => hooks[cursor++] ??= fn,
      useState(initial: any) {
        const i = cursor++;
        if (!(i in hooks)) hooks[i] = typeof initial === "function" ? initial() : initial;
        return [hooks[i], (v: any) => { hooks[i] = typeof v === "function" ? v(hooks[i]) : v; }];
      },
      useEffect(fn: () => void) {
        const i = cursor++;
        if (!hooks[i]) { hooks[i] = true; fn(); }
      },
    },
    "react/jsx-runtime": { jsx, jsxs: jsx },
    "./window-visibility": { isWindowVisible: () => true },
    "@tauri-apps/api/event": {
      async listen(event: string, listener: () => void, options: { target: string }) {
        assert.equal(options.target, "main");
        window.addEventListener(event, listener);
        return () => window.removeEventListener(event, listener);
      },
    },
    "./i18n": { t: String, tf: (key: string, args: string[]) => key.replace("{0}", args[0]) },
    "./use-polling": {
      keepIfSame: (_: unknown, next: unknown) => next,
      usePolling(fn: typeof poll, _ms: number, options: { enabled: boolean; immediate?: boolean }) {
        if (options.immediate === false && options.enabled) poll = fn;
      },
    },
    "@tauri-apps/api/core": {
      invoke: (_command: string, { action }: { action: string }) => new Promise(resolve => requests.push({ action, resolve })),
    },
  };
  vm.runInNewContext(code, {
    exports, window, require: (id: string) => modules[id] ?? {}, setTimeout: () => {},
    navigator: { clipboard: { writeText: (text: string) => { copied = text; } } },
  });
  const render = () => {
    controls.clear();
    cursor = 0;
    poll = undefined;
    exports.RemoteControlPage({ running: false, pending: false });
  };
  const reply = async (action: string, next: unknown) => {
    const request = requests.shift();
    assert.equal(request?.action, action);
    request!.resolve(next);
    await new Promise<void>(resolve => setImmediate(resolve));
    render();
  };
  const active = (url: string) => ({
    enabled: true, running: true, tunnel: { enabled: true, mode: "quick", online: !!url, publicUrl: url },
  });
  render();
  await reply("status", active("A"));
  void poll!();
  await reply("status", active(""));
  assert.equal(controls.has("复制地址 A"), false);
  void poll!();
  await reply("status", active("B"));
  controls.get("复制地址 B").onClick();
  assert.equal(copied, "B");
  void poll!();
  const stale = requests.shift()!;
  controls.get("启用远程控制").onToggle();
  await reply("disable", { enabled: false, running: false });
  requests.push(stale);
  await reply("status", active("A"));
  assert.equal(controls.get("启用远程控制").on, false);
  assert.ok(poll, "关闭后仍需发现其他窗口的启用操作");
  window.dispatchEvent(new Event("focus"));
  await reply("status", active("C"));
  assert.equal(controls.get("启用远程控制").on, true);
  assert.ok(controls.has("复制地址 C"));
  window.dispatchEvent(new Event("codex-plus-remote-control-changed"));
  await reply("status", { enabled: false, running: false });
  assert.equal(controls.get("启用远程控制").on, false);
  controls.get("启用远程控制").onToggle();
  window.dispatchEvent(new Event("codex-plus-remote-control-changed"));
  assert.deepEqual(requests.map(r => r.action), ["enable"]);
  await reply("enable", active("D"));
  await reply("status", { enabled: false, running: false });
  assert.equal(controls.get("启用远程控制").on, false);
});

test("Codex 内远控页也丢弃开关操作前发出的旧状态快照", async () => {
  const source = await read("../../../assets/inject/renderer-inject/45-remote-control-page.js");
  const requests: Array<(value: unknown) => void> = [];
  const { state, poll, run } = new Function("postJson", "document", `
    ${source}
    renderCodexPlusRemotePage = () => {};
    return { state: codexPlusRemotePageState, poll: codexPlusRemotePoll, run: codexPlusRemoteRun };
  `)(() => new Promise(resolve => requests.push(resolve)), { querySelector: () => ({}) });
  poll();
  poll();
  assert.equal(requests.length, 1);
  const stale = requests.shift()!;
  const close = run("disable");
  requests.shift()!({ status: "ok", enabled: false });
  await close;
  poll();
  stale({ status: "ok", enabled: true });
  await new Promise<void>(resolve => setImmediate(resolve));
  assert.equal(state.data.enabled, false);
  assert.ok(state.pollRequest);
  requests.shift()!({ status: "ok", enabled: true });
  await new Promise<void>(resolve => setImmediate(resolve));
  assert.equal(state.data.enabled, true);
  assert.equal(state.pollRequest, null);
});

test("远程控制页挂在侧栏 Codex 下面、紧跟「微信连接」，⌘K 仍能搜到，并在路由表中渲染", async () => {
  const app = readAppSource();
  assert.match(app, /\| "remoteControl" \|/, "Route 类型里要有 remoteControl");
  // 属于 Codex：只在 Codex 的子项里出现，切到别的 Agent 时不跟过去。
  assert.match(app, /\{ id: "remoteControl", get label\(\) \{ return t\("远程控制"\); \}, icon: Smartphone, tool: "codex" \}/);
  // 侧栏 Codex 子项来自 navigationSections：放在「微信连接」后面（两者都是「在手机上用 Codex」）。
  const sections = app.slice(app.indexOf("const navigationSections"), app.indexOf("const routeTool"));
  assert.match(sections, /"weixin", "remoteControl"/);
  // 不再是全局页：打开它时 Codex 那一行保持展开，子项选中态才看得见；也不再在「工具」里重复出现。
  assert.doesNotMatch(app, /const globalNavigationRoutes: Route\[\] = \[[^\]]*"remoteControl"[^\]]*\];/);
  // ⌘K：Codex 的全部子页面（agentRoutes）都会进命令面板。
  assert.match(app, /agentRoutes\(tool\.id\)\.forEach\(\(routeId\) => pushCommand\(routeCommand\(routeId, tool\.name,/);
  assert.match(app, /\{route === "remoteControl" \? <RemoteControlPage running=\{codexAppRunning\}[^>]+onConnect=/);
  const page = await read("./RemoteControlPage.tsx");
  assert.match(page, /action: "sessionBackend"/);
  assert.match(page, /running && !await appConfirm[\s\S]{0,250}await onConnect/);
  assert.match(app, /remoteControl: t\("/, "页面要有副标题");
});

test("前端调用的命令名与 Tauri 注册一致，动作与后端分发一致", async () => {
  const page = await read("./RemoteControlPage.tsx");
  const commands = await read("../src-tauri/src/remote_control_commands.rs");
  const core = await read("../../../crates/codex-plus-core/src/remote_control/mod.rs");
  const lib = await read("../src-tauri/src/lib.rs");
  assert.match(page, /invoke<RemoteControlStatus>\("remote_control_request", \{ action, args \}\)/);
  assert.match(commands, /pub async fn remote_control_request\(\s*window: tauri::WebviewWindow,\s*action: String,\s*args: Option<Value>,?\s*\)/, "带参数的动作从 args 取并校验主窗口");
  assert.match(commands, /rc::dispatch\(&action, &args\.unwrap_or\(Value::Null\)\)/, "与 Codex 页面共用 core 的分发");
  assert.match(lib, /remote_control_commands::remote_control_request,/);
  assert.match(lib, /remote_control_commands::start_from_saved_state_in_background\(\);/, "管理器启动时按保存的开关拉起");
  assert.match(lib, /codex_plus_core::remote_control::shutdown\(\);/, "管理器退出时停掉服务并禁止重建");
  for (const action of ["status", "enable", "disable", "setWeixinFocus", "resetToken", "enableLan", "disableLan", "enableInternet", "disableInternet", "enableTunnel", "disableTunnel", "configureTunnel", "startPairing", "cancelPairing", "setDeviceRole", "revokeDevice"]) {
    assert.ok(page.includes(`"${action}"`), `前端缺少动作 ${action}`);
    assert.ok(core.includes(`"${action}" =>`), `后端缺少动作 ${action}`);
  }
});

test("远程控制页的文案都有英文", async () => {
  const page = await read("./RemoteControlPage.tsx");
  const en = await read("./i18n-en.ts");
  const keys = [...page.matchAll(/\bt\("([^"]+)"\)/g)].map((match) => match[1]);
  assert.ok(keys.length > 10);
  const missing = [...new Set(keys)].filter((key) => !en.includes(`${JSON.stringify(key)}:`));
  assert.deepEqual(missing, []);
});

test("访问链接显示时把令牌打码", async () => {
  const page = await read("./RemoteControlPage.tsx");
  assert.match(page, /url\.replace\(\/#token=\.\*\/, "#token=…"\)/);
});

test("组装后的 Codex 远程控制页只展示实际可用的局域网地址，逐地址复制不泄露配对码", async () => {
  const renderer = await read("../../../assets/inject/renderer-inject.js");
  const manifest = JSON.parse(await read("../../../assets/inject/renderer-inject/manifest.json"));
  const index = manifest.fragments.findIndex((fragment: { name: string }) => fragment.name === "45-remote-control-page.js");
  assert.ok(index >= 0);
  const offset = manifest.fragments.slice(0, index).reduce((sum: number, fragment: { lines: number }) => sum + fragment.lines, 0);
  const source = renderer.split("\n").slice(offset, offset + manifest.fragments[index].lines).join("\n");
  const panel = { innerHTML: "", closest: () => null };
  const announcement = { textContent: "", isConnected: true };
  const overlay = { querySelector: () => announcement };
  const copied: string[] = [];
  let copyTimeout: (() => void) | undefined;
  let rejectCopy = false;
  class CopyButton {
    disabled = false;
    readonly url: string;
    constructor(url: string) { this.url = url; }
    closest(selector: string) {
      if (selector === ".codex-plus-remote-page") return overlay;
      return selector === "[data-codex-remote-action]" ? this : null;
    }
    getAttribute(name: string) {
      return name === "data-codex-remote-address" ? this.url : name === "data-codex-remote-action" ? "copyAddress" : null;
    }
  }
  const { codexPlusRemotePageState: state, renderCodexPlusRemotePage: render, codexPlusRemoteHandleClick: click } = new Function(
    "document", "Element", "navigator", "setTimeout", "clearTimeout",
    `const escapeHtml = (value) => String(value).replaceAll("&", "&amp;").replaceAll('"', "&quot;");
     const codexPlusSectionGroupHtml = (_id, html) => html;
     ${source}
     return { codexPlusRemotePageState, renderCodexPlusRemotePage, codexPlusRemoteHandleClick };`,
  )(
    { querySelector: () => panel, activeElement: null },
    CopyButton,
    { clipboard: { writeText: async (text: string) => { if (rejectCopy) throw new Error("denied"); copied.push(text); } } },
    (callback: () => void) => { copyTimeout = callback; return 1; },
    () => { copyTimeout = undefined; },
  );
  const addresses = [
    { url: "https://192.168.1.5:50123/", kind: "lan" },
    { url: "https://100.64.0.1:50123/", kind: "tailscale" },
  ];
  state.data = { enabled: true, running: true, url: "http://127.0.0.1:50123/#token=demo-secret",
    lan: { enabled: true, running: true, port: 50123, addresses }, devices: [] };
  render();
  assert.match(panel.innerHTML, /访问设置[\s\S]*前往配对[\s\S]*仅供这台电脑使用/);
  assert.doesNotMatch(panel.innerHTML, /demo-secret/);
  assert.match(panel.innerHTML, /设备配对[\s\S]*允许局域网访问[\s\S]*访问地址/);
  for (const [role, hint] of [["view", "不能发送消息"], ["message", "不能审批命令"], ["full", "请仅授予可信设备"]]) {
    state.pairRole = role;
    render();
    assert.ok(panel.innerHTML.includes(`aria-checked="true" data-codex-remote-role="${role}"`));
    assert.match(panel.innerHTML, new RegExp(`<span aria-live="polite">[^<]*${hint}`));
  }
  for (const address of addresses) {
    assert.ok(panel.innerHTML.includes(`data-codex-remote-address="${address.url}"`));
  }
  assert.doesNotMatch(panel.innerHTML, /class="codex-plus-remote-address">[^]*?role="status"/);
  assert.match(source, /data-codex-remote-copy-status role="status"/);
  rejectCopy = true;
  await click({ target: new CopyButton(addresses[0].url) });
  assert.match(panel.innerHTML, /复制失败：denied/);
  rejectCopy = false;
  await click({ target: new CopyButton(addresses[1].url) });
  assert.deepEqual(copied, [addresses[1].url]);
  assert.match(panel.innerHTML, /data-codex-remote-address="https:\/\/100\.64\.0\.1:50123\/">已复制<\/button>/);
  assert.equal(announcement.textContent, "已复制");
  assert.doesNotMatch(panel.innerHTML, /复制失败/);
  assert.ok(copyTimeout);
  copyTimeout();
  assert.doesNotMatch(panel.innerHTML, />已复制<\/button>/);
  assert.equal(announcement.textContent, "");
  state.data.lan.running = false;
  state.busy = "disableLan";
  render();
  assert.doesNotMatch(panel.innerHTML, /局域网监听未启动/);
  state.busy = "";
  render();
  assert.match(panel.innerHTML, /局域网监听未启动/);
  assert.doesNotMatch(panel.innerHTML, /data-codex-remote-action="copyAddress"/);
  await click({ target: new CopyButton(addresses[0].url) });
  assert.deepEqual(copied, [addresses[1].url]);
  state.data.lan.enabled = false;
  render();
  assert.doesNotMatch(panel.innerHTML, /data-codex-remote-action="copyAddress"|局域网监听未启动/);
});

test("配对前切换权限只更新当前行和说明，不重建页面或改变已配对设备", async () => {
  const source = await read("../../../assets/inject/renderer-inject/45-remote-control-page.js");
  const hint = { textContent: "" };
  class RoleButton {
    role: string;
    checked = "false";
    constructor(role: string) { this.role = role; }
    closest(selector: string): unknown {
      if (selector === "[data-codex-remote-role]") return this;
      return selector === "[data-codex-remote-pair-row]" ? row : null;
    }
    getAttribute(key: string) { return key === "data-codex-remote-role" ? this.role : ""; }
    setAttribute(key: string, value: string) { assert.equal(key, "aria-checked"); this.checked = value; }
  }
  const buttons = ["view", "message", "full"].map(role => new RoleButton(role));
  const row = { querySelectorAll: () => buttons, querySelector: () => hint };
  const { click, state } = new Function("Element", "codexPlusUiWantsTranslation",
    `${source}\nreturn { click: codexPlusRemoteHandleClick, state: codexPlusRemotePageState };`)(RoleButton, () => false);
  for (const button of buttons) {
    await click({ target: button });
    assert.equal(state.pairRole, button.role);
    assert.deepEqual(buttons.filter(item => item.checked === "true"), [button]);
    assert.equal(hint.textContent.includes("可信设备"), button.role === "full");
  }
});

test("前往配对只切换分组，重建导航后聚焦新按钮，不启用网络或请求配对码", async () => {
  const source = await read("../../../assets/inject/renderer-inject/45-remote-control-page.js");
  let selected = false;
  let focused = false;
  const overlay = {
    querySelector(selector: string) {
      assert.equal(selector, '[data-codex-plus-embedded-section="devices"]');
      return selected ? { focus: () => { focused = true; } } : { click: () => { selected = true; } };
    },
  };
  class Button {
    closest(selector: string): unknown {
      if (selector === "[data-codex-remote-action]") return this;
      return selector === ".codex-plus-remote-page" ? overlay : null;
    }
    getAttribute(key: string) { return key === "data-codex-remote-action" ? "showDevices" : null; }
  }
  const { click, nav } = new Function("Element", `${source}\nreturn { click: codexPlusRemoteHandleClick, nav: codexPlusRemoteSectionNav };`)(Button);
  assert.deepEqual(nav.groups.slice(0, 2).map((group: { label: string }) => group.label), ["访问设置", "设备配对"]);
  await click({ target: new Button() });
  assert.ok(selected && focused);
});

test("配对与设备管理：带参数的动作传对参数名，移除设备要确认", async () => {
  const page = await read("./RemoteControlPage.tsx");
  const core = await read("../../../crates/codex-plus-core/src/remote_control/mod.rs");
  assert.match(page, /const toggleInternet = async [\s\S]*?await appConfirm[\s\S]*?if \(confirmed\) void run\(enabled \? "disableInternet" : "enableInternet"/);
  assert.match(page, /run\("startPairing", \{ role: pairRole \}\)/);
  assert.ok(page.includes('copyValue(`pair:${link.address}`, link.url)'), '一次性配对链接必须单独复制');
  assert.ok(page.includes('copyValue(`addr:${address.url}`, address.url)'), '普通访问地址不能携带配对信息');
  assert.match(page, /run\("setWeixinFocus", \{ enabled: !status\?\.weixinFocusEnabled \}\)/);
  assert.match(page, /run\("setDeviceRole", \{ id: device\.id, role \}\)/);
  assert.match(page, /run\("revokeDevice", \{ id: device\.id \}\)/);
  assert.match(core, /"startPairing" => start_pairing\(arg\("role"\)\?\)/);
  assert.match(core, /"setDeviceRole" => set_device_role\(arg\("id"\)\?, arg\("role"\)\?\)/);
  assert.match(core, /"revokeDevice" => revoke_device\(arg\("id"\)\?\)/);
  assert.match(page, /await appConfirm\(t\("移除后这台设备立刻无法访问/, "移除设备前确认");
  // 更换令牌会让已打开的网页全部失效：先确认（danger），确认后才发 resetToken。
  assert.match(page, /const resetToken = async \(\) => \{\n\s*const confirmed = await appConfirm\([\s\S]*?danger: true,[\s\S]*?if \(confirmed\) void run\("resetToken"\);/);
  assert.match(page, /onClick=\{\(\) => void resetToken\(\)\}/);
});

test("Codex 左侧图标栏的「远程控制」入口：登记进所有写死内置 id 的地方，页面经 /remote-control 调同一份分发", async () => {
  const renderer = await read("../../../assets/inject/renderer-inject.js");
  const pageSource = await read("../../../assets/inject/renderer-inject/45-remote-control-page.js");
  const routes = await read("../../../crates/codex-plus-core/src/routes.rs");
  const extensionApi = await read("../../../assets/inject/renderer-inject/91-extension-api.js");
  const core = await read("../../../crates/codex-plus-core/src/remote_control/mod.rs");
  const commands = await read("../src-tauri/src/remote_control_commands.rs");
  assert.match(renderer, /codexPlusRailRemoteId = "codex-plus-rail-remote"/);
  assert.match(renderer, /\{ entry: "remote", label: "远程控制", icon: icons\.remote, open: \(\) => openCodexPlusRemoteControlPage\(\) \}/);
  assert.match(pageSource, /titleHtml: "远程控制",/, "悬浮卡片也使用不带实验标的标题");
  assert.match(renderer, /\[codexPlusRailNavId, \["home", \.\.\.codexPlusFoldedPages\(\)\.map\(\(page\) => page\.entry\)\]\],/, "打开时亮 Codex++ 入口");
  assert.match(pageSource, /mountCodexPlusPage\(overlay, "remote"\);\n(?:\s*\/\/[^\n]*\n)*\s*installCodexPlusEmbeddedNav\(overlay(?:, codexPlus\w+SectionNav)?\);/, "在 Codex++ 页面里面打开：最左边保留 Codex++ 分组栏");
  assert.match(renderer, /if \(tab === codexPlusRemoteControlTab\) return "remote";/);
  // 旧外壳的一处共享图标栏监听排除内置入口。
  assert.equal(renderer.split("#${codexPlusRailSponsorId}, #${codexPlusRailRemoteId}, #${codexPlusRailWeixinId}, #${codexPlusRailTasksId}`)) return;").length - 1, 1);
  assert.match(renderer, /#\$\{codexPlusRailRemoteId\} > button/, "扫描调度排除自己的节点");
  assert.match(pageSource, /data-codex-plus-active-tab="\$\{codexPlusRemoteControlTab\}"/);
  assert.match(pageSource, /postJson\("\/remote-control", \{ action, \.\.\.args \}\)/);
  assert.match(pageSource, /window\.__codexPlusExtensionPageCleanup = \(\) => \{/, "关页时停掉轮询");
  assert.match(pageSource, /await codexPlusAsk\(/, "移除设备前确认");
  assert.match(routes, /"\/remote-control" => \{/);
  assert.ok(!extensionApi.includes(`"/remote-control"`), "不开放给拓展");
  assert.match(core, /if !HOSTED\.load/, "bridge 不在管理器进程里时不起服务");
  assert.match(commands, /rc::mark_hosted_by_this_process\(\);/);
  for (const action of ["enable", "disable", "setWeixinFocus", "resetToken", "enableLan", "disableLan", "startPairing", "cancelPairing", "revokeDevice"]) {
    assert.ok(pageSource.includes(`"${action}"`), `Codex 页面缺少动作 ${action}`);
  }
  assert.match(pageSource, /codexPlusRemoteRun\("setDeviceRole", \{ id: deviceId, role \}\)/);
  assert.match(pageSource, /codexPlusRemoteRun\("setWeixinFocus", \{ enabled: !state\.data\?\.weixinFocusEnabled \}\)/);
});

/** 分片顶层只有常量和函数声明：补上它依赖的工具函数，直接求值拿出渲染函数。 */
async function loadRemoteShard() {
  const source = await read("../../../assets/inject/renderer-inject/45-remote-control-page.js");
  const stubs = `
    const escapeHtml = (value) => String(value).replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;").replaceAll('"', "&quot;");
    const postJson = async () => ({ status: "failed" });
  `;
  return new Function(`${stubs}\n${source}\nreturn { codexPlusRemoteRobotSection, codexPlusRemotePageState };`)() as {
    codexPlusRemoteRobotSection: (data: Record<string, any>) => string;
    codexPlusRemotePageState: Record<string, any>;
  };
}

test("Codex 远程控制页的钉钉与飞书通知：经 /remote-control/robots 调与管理器同一份分发，不开放给拓展", async () => {
  const pageSource = await read("../../../assets/inject/renderer-inject/45-remote-control-page.js");
  const routes = await read("../../../crates/codex-plus-core/src/routes.rs");
  const extensionApi = await read("../../../assets/inject/renderer-inject/91-extension-api.js");
  const core = await read("../../../crates/codex-plus-core/src/remote_control/mod.rs");
  const robots = await read("../../../crates/codex-plus-core/src/remote_control/chat_notifications.rs");
  const commands = await read("../src-tauri/src/remote_control_commands.rs");
  const worker = await read("../src-tauri/src/remote_control_worker.rs");
  assert.match(pageSource, /postJson\("\/remote-control\/robots", \{ action, provider, update \}\)/);
  assert.match(routes, /"\/remote-control\/robots" => \{\s*if let Some\(handler\) = host_route\(path\) \{\s*handler\(payload\.clone\(\)\)\.await\s*\} else \{\s*crate::remote_control::robots_bridge_route\(&payload\)\.await/);
  assert.match(worker, /\("\/remote-control\/robots", Route::Robots\)/);
  assert.match(worker, /Route::Robots => tauri::async_runtime::block_on\(\s*codex_plus_core::remote_control::robots_bridge_route\(payload\)/);
  assert.ok(!extensionApi.includes(`"/remote-control/robots"`), "不开放给拓展");
  assert.match(core, /pub async fn robots_bridge_route[\s\S]*?if !HOSTED\.load/, "bridge 不在管理器进程里时不放行");
  assert.match(core, /chat_notifications::dispatch\(action, provider, update\)\.await/);
  assert.match(commands, /rc::chat_notifications::dispatch\(&action, provider, update\)\.await/, "管理器命令也走同一份分发");
  for (const action of ["status", "save", "clear", "test"]) {
    assert.ok(robots.includes(`("${action}", `), `后端缺少动作 ${action}`);
    assert.ok(pageSource.includes(`"${action}"`), `Codex 页面缺少动作 ${action}`);
  }
  assert.match(pageSource, /window\.addEventListener\("keydown", codexPlusRemoteCaptureKeydown, true\);/, "按键在 window 捕获阶段接");
  assert.match(pageSource, /window\.removeEventListener\("keydown", codexPlusRemoteCaptureKeydown, true\);/);
  assert.doesNotMatch(pageSource, /<select|type="checkbox"/, "不用原生 select / checkbox");
});

test("机器人设置的渲染：没配置时只有「配置机器人」；配置中展开 Webhook、密钥、会话链接；已保存的值不回显", async () => {
  const { codexPlusRemoteRobotSection, codexPlusRemotePageState: state } = await loadRemoteShard();
  const data = { running: true, lan: { running: false } };
  state.robots = {
    dingtalk: { enabled: false, hasWebhook: false, hasSecret: false, linkNetwork: "lan", lastResult: null },
    feishu: { enabled: true, hasWebhook: true, hasSecret: true, linkNetwork: "tailscale", lastResult: "发送成功" },
  };
  let html = codexPlusRemoteRobotSection(data);
  assert.match(html, /aria-label="钉钉与飞书通知"/);
  assert.match(html, /要在手机上打开会话，请启用局域网访问并配对设备。/);
  assert.match(html, /尚未配置机器人/);
  assert.match(html, /发送成功/);
  assert.match(html, /data-codex-remote-action="robotToggle" data-codex-remote-robot="dingtalk" disabled>/, "没 Webhook 不能打开");
  assert.match(html, /aria-checked="true"[^>]*data-codex-remote-action="robotToggle" data-codex-remote-robot="feishu" >/);
  assert.match(html, /data-codex-remote-action="robotTest" data-codex-remote-robot="feishu"/);
  assert.doesNotMatch(html, /data-codex-remote-action="robotTest" data-codex-remote-robot="dingtalk"/);
  assert.doesNotMatch(html, /data-codex-remote-robot-field/);

  state.robotEdit = { provider: "feishu", webhook: "", secret: "", clearSecret: false, network: "tailscale" };
  html = codexPlusRemoteRobotSection(data);
  assert.match(html, /data-codex-remote-action="robotEdit" data-codex-remote-robot="feishu" >取消</);
  assert.match(html, /type="password" data-codex-remote-robot-field="webhook" value="" placeholder="已保存，留空保留"/);
  assert.match(html, /type="password" data-codex-remote-robot-field="secret" value="" placeholder="已保存，留空保留"/);
  assert.match(html, /data-codex-remote-action="robotClearSecret"/);
  assert.match(html, /aria-checked="true" data-codex-remote-robot-network="tailscale"/);
  assert.match(html, /data-codex-remote-action="robotClear"/);
  assert.match(html, /data-codex-remote-action="robotSave"/);
  assert.match(html, /data-codex-remote-action="robotToggle" data-codex-remote-robot="feishu" disabled>/, "配置中不能开关");

  state.robots = null;
  state.robotEdit = null;
  state.robotError = "Codex++ 管理器未运行，暂时不能在 Codex 里设置钉钉与飞书通知；请先打开 Codex++。";
  html = codexPlusRemoteRobotSection({ running: false, lan: {} });
  assert.match(html, /打开远程控制后开始监听任务通知。/);
  assert.match(html, /role="alert">Codex\+\+ 管理器未运行/);
  assert.match(html, /data-codex-remote-action="robotReload">重试</);
});

test("OpenTunnel 单独确认、标明公开域名和身份保留，二维码按实际通道显示", async () => {
  const page = await read("./RemoteControlPage.tsx");
  assert.match(page, /value: "opentunnel", label: t\("OpenTunnel（实验性）"\)/);
  assert.match(page, /公开的证书透明度日志.*配对设备.*保留本机身份/);
  assert.match(page, /changeProvider = \(mode === "opentunnel"\) !== openTunnel/);
  assert.match(page, /run\("enableTunnel", \{ mode: tunnel\?\.mode/);
  assert.match(page, /link\.kind === "opentunnel" \? "OpenTunnel"/);
  const web = await read("../../../crates/codex-plus-core/assets/remote-control/index.html");
  assert.match(web, /opentunnel: "OpenTunnel".*\[me\.connection\]/);
});
