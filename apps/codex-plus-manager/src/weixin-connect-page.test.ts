import assert from "node:assert/strict";
import { test } from "node:test";
import { readFile } from "node:fs/promises";
import { displayWeixinWorkDir } from "./weixin-work-dir-display.ts";

/**
 * Codex 左侧图标栏的「微信连接」页（45-weixin-connect-page.js）：经 bridge 路由 `/weixin-connect`
 * 调管理器登记的宿主路由，动作直接调管理器微信页用的同一组命令函数。
 * 钉死：路由不开放给拓展、分片登记与行数、图标栏入口登记进所有写死内置 id 的地方、
 * 页面关键元素（纯函数渲染）、按键在 window 捕获阶段接、不用原生 select。
 */
const read = (path: string) => readFile(new URL(path, import.meta.url), "utf8");
const shardPath = "../../../assets/inject/renderer-inject/45-weixin-connect-page.js";

type PageState = Record<string, any>;

/** 从实际拼装产物取出微信分片，补上它依赖的页面工具。 */
async function loadShard() {
  const manifest = JSON.parse(await read("../../../assets/inject/renderer-inject/manifest.json"));
  const fragments: Array<{ name: string; lines: number }> = manifest.fragments;
  const index = fragments.findIndex((fragment) => fragment.name === "45-weixin-connect-page.js");
  const start = fragments.slice(0, index).reduce((sum, fragment) => sum + fragment.lines, 0);
  const renderer = await read("../../../assets/inject/renderer-inject.js");
  const source = renderer.split("\n").slice(start, start + fragments[index].lines).join("\n");
  const stubs = `
    const escapeHtml = (value) => String(value).replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;").replaceAll('"', "&quot;").replaceAll("'", "&#39;");
    const codexPlusMenuIcons = { chevron: "<svg data-chevron></svg>", check: "<svg data-check></svg>" };
    const postJson = async () => ({ status: "failed" });
    class Element {
      constructor(value) { this.value = value; }
      closest() { return this; }
      getAttribute() { return "weixinConnectWorkDir"; }
    }
    const codexPlusSectionGroupHtml = (id, html) => \`<div class="codex-plus-settings-group" data-codex-plus-section-group="\${id}">\${html}</div>\`;
  `;
  return new Function(`${stubs}\n${source}
    function changeWorkDir(value) {
      let saved;
      codexPlusWeixinSave = (patch) => { saved = patch; };
      codexPlusWeixinHandleChange({ target: new Element(value) });
      return saved;
    }
    return { codexPlusWeixinPageHtml, codexPlusWeixinPageState, codexPlusWeixinProjectPatch, changeWorkDir };
  `)() as {
    codexPlusWeixinPageHtml: (state: PageState) => string;
    codexPlusWeixinPageState: PageState;
    codexPlusWeixinProjectPatch: (id: string) => PageState;
    changeWorkDir: (value: string) => PageState | undefined;
  };
}

const longAccount = "o9cq80-very-long-account-id-that-would-overflow-the-row@im.bot.weixin.qq.com";
const baseState = (patch: PageState = {}): PageState => ({
  busy: "",
  error: "",
  notice: "",
  copied: false,
  qr: null,
  catalog: {
    models: ["gpt-5.5", "deepseek-v4-pro"],
    model: "gpt-5.5",
    modelMetadata: {
      "gpt-5.5": { displayName: "GPT-5.5", supportedReasoningEfforts: [{ reasoningEffort: "low" }, { reasoningEffort: "high" }] },
    },
  },
  catalogError: "",
  catalogLoading: false,
  projects: null,
  projectsError: "",
  projectsLoading: false,
  resetPeer: "",
  data: {
    status: "ok",
    connection: { state: "running", message: "微信连接运行中。", accountId: longAccount, processedMessages: 7, lastPeerId: "wxid_peer_with_a_really_long_identifier_value@im.wechat" },
    settings: {
      weixinConnectAllowFrom: "me@im.wechat",
      weixinConnectWorkDir: "/Users/me/code/project",
      weixinConnectProjectId: "",
      weixinConnectModel: "",
      weixinConnectReasoningEffort: "high",
      weixinConnectDefaultMode: "jiajia",
      weixinConnectSandbox: "workspace-write",
      weixinConnectPushToWeixin: true,
      weixinConnectAllowOutboundAttachments: false,
      weixinConnectAccountId: longAccount,
      loggedIn: true,
    },
    remoteControlRunning: false,
    weixinFocusEnabled: false,
  },
  ...patch,
});

test("微信工作目录只在显示时隐藏 Windows 扩展前缀，未编辑不保存", async () => {
  const { codexPlusWeixinPageHtml, codexPlusWeixinPageState, changeWorkDir } = await loadShard();
  for (const [raw, display] of [
    ["", ""],
    ["D:\\work", "D:\\work"],
    ["\\\\?\\D:\\", "D:\\"],
    ["\\\\?\\D:\\work with spaces", "D:\\work with spaces"],
    ["\\\\?\\unc\\server\\share\\work", "\\\\server\\share\\work"],
    ["\\\\?\\Volume{abc}\\work", "\\\\?\\Volume{abc}\\work"],
    ["\\\\.\\COM1", "\\\\.\\COM1"],
    ["/home/me/path?name", "/home/me/path?name"],
  ]) {
    const state = baseState();
    state.data.settings.weixinConnectWorkDir = raw;
    codexPlusWeixinPageState.data = state.data;
    assert.equal(displayWeixinWorkDir(raw), display);
    const input = codexPlusWeixinPageHtml(state).match(/<input[^>]*data-codex-weixin-field="weixinConnectWorkDir"[^>]*>/)?.[0];
    assert.ok(input);
    assert.ok(input.includes(`value="${display}"`));
    assert.ok(input.includes(`title="${display}"`));
    assert.equal(changeWorkDir(display), undefined);
    assert.equal(codexPlusWeixinPageState.data.settings.weixinConnectWorkDir, raw);
  }
  assert.deepEqual(changeWorkDir("D:\\another directory"), { weixinConnectWorkDir: "D:\\another directory" });
});

test("路由不开放给拓展；routes.rs 有专门的分支，管理器没跑时照实提示", async () => {
  const extensionApi = await read("../../../assets/inject/renderer-inject/91-extension-api.js");
  const routes = await read("../../../crates/codex-plus-core/src/routes.rs");
  const page = await read("../../../crates/codex-plus-core/src/connect/page.rs");
  assert.ok(!extensionApi.includes(`"/weixin-connect"`), "不开放给拓展");
  assert.match(page, /pub const BRIDGE_ROUTE: &str = "\/weixin-connect";/);
  assert.match(routes, /crate::connect::page::BRIDGE_ROUTE => match host_route\(path\) \{/);
  assert.match(routes, /Codex\+\+ 管理器未运行，暂时不能在 Codex 里操作微信连接/);
});

test("宿主路由在管理器登记，每个动作调管理器微信页同一组命令函数，不另写一份", async () => {
  const lib = await read("../src-tauri/src/lib.rs");
  const bridge = await read("../src-tauri/src/weixin_connect_bridge.rs");
  const worker = await read("../src-tauri/src/remote_control_worker.rs");
  assert.match(lib, /register_host_route\(codex_plus_core::connect::page::BRIDGE_ROUTE, weixin\);/);
  assert.ok(worker.includes("(codex_plus_core::connect::page::BRIDGE_ROUTE, Route::Weixin)"));
  assert.match(worker, /Route::Weixin => tauri::async_runtime::block_on\(\s*crate::weixin_connect_bridge::bridge_request/);
  for (const call of [
    "commands::weixin_connect_qr_start(",
    'commands::weixin_connect_qr_status(payload["qrGeneration"].as_u64())',
    "commands::weixin_connect_start()",
    "commands::weixin_connect_stop()",
    "commands::weixin_connect_status()",
    "commands::weixin_connect_catalog()",
    "commands::weixin_connect_projects(None, None)",
    "commands::weixin_connect_reset_session(peer_id, account_id)",
    "commands::save_settings(settings, None, None)",
  ]) {
    assert.ok(bridge.includes(call), `应复用 ${call}`);
  }
  // 设置只合并白名单字段；改完通知管理器界面重新读取。
  assert.match(bridge, /page::apply_page_settings\(&mut settings, patch\)\?;/);
  assert.match(bridge, /notify_external_settings_change\(\)/);
  assert.match(bridge, /"setWeixinFocus" => tokio::task::spawn_blocking\(move \|\| \{\s*codex_plus_core::remote_control::bridge_route\(&payload\)\?/);
  // 页面拿不到登录凭据。
  assert.doesNotMatch(await read("../../../crates/codex-plus-core/src/connect/page.rs"), /"weixinConnectToken":/);
});

test("分片登记进清单，行数与文件一致；页面的动作都在后端分发里", async () => {
  const manifest = JSON.parse(await read("../../../assets/inject/renderer-inject/manifest.json"));
  const fragments: Array<{ name: string; lines: number }> = manifest.fragments;
  const names = fragments.map((fragment) => fragment.name);
  const index = names.indexOf("45-weixin-connect-page.js");
  assert.ok(index > 0, "分片登记进清单");
  assert.equal(names[index - 1], "45-remote-control-page.js", "紧跟远程控制页");
  const source = await read(shardPath);
  assert.equal(fragments[index].lines, source.split("\n").length - 1);
  const bridge = await read("../src-tauri/src/weixin_connect_bridge.rs");
  for (const action of ["state", "save", "setWeixinFocus", "qrStart", "qrStatus", "start", "stop", "catalog", "projects", "resetSession"]) {
    assert.ok(source.includes(`"${action}"`), `页面缺少动作 ${action}`);
    assert.ok(bridge.includes(`"${action}"`), `后端缺少动作 ${action}`);
  }
  assert.match(source, /postJson\("\/weixin-connect", \{ action, \.\.\.args \}\)/);
});

test("微信专注开关按独立授权显示，不随网页入口开关变化", async () => {
  const { codexPlusWeixinPageHtml } = await loadShard();
  const state = baseState();
  assert.match(codexPlusWeixinPageHtml(state), /aria-checked="false"[^>]*data-codex-weixin-toggle="weixinFocusEnabled"/);
  state.data.weixinFocusEnabled = true;
  const html = codexPlusWeixinPageHtml(state);
  assert.match(html, /aria-checked="true"[^>]*data-codex-weixin-toggle="weixinFocusEnabled"/);
  assert.match(html, /远程控制未开/);
});

test("Codex 左侧图标栏的「微信连接」入口：紧跟远程控制，登记进所有写死内置 id 的地方", async () => {
  const renderer = await read("../../../assets/inject/renderer-inject.js");
  const source = await read(shardPath);
  assert.match(renderer, /codexPlusRailWeixinId = "codex-plus-rail-weixin"/);
  assert.match(renderer, /codexPlusWeixinConnectTab = "weixin-connect"/);
  assert.match(renderer, /openCodexPlusRemoteControlPage\(\) \},\n\s*\{ entry: "weixin", label: "微信连接", icon: icons\.weixin, open: \(\) => openCodexPlusWeixinConnectPage\(\) \}/);
  assert.match(renderer, /\[codexPlusRailNavId, \["home", \.\.\.codexPlusFoldedPages\(\)\.map\(\(page\) => page\.entry\)\]\],/, "打开时亮 Codex++ 入口");
  assert.match(source, /mountCodexPlusPage\(overlay, "weixin"\);\n(?:\s*\/\/[^\n]*\n)*\s*installCodexPlusEmbeddedNav\(overlay(?:, codexPlus\w+SectionNav)?\);/, "在 Codex++ 页面里面打开：最左边保留 Codex++ 分组栏");
  assert.match(renderer, /if \(tab === codexPlusWeixinConnectTab\) return "weixin";/);
  // 旧外壳的一处共享图标栏监听排除内置入口。
  assert.equal(renderer.split("#${codexPlusRailRemoteId}, #${codexPlusRailWeixinId}, #${codexPlusRailTasksId}`)) return;").length - 1, 1);
  assert.match(renderer, /#\$\{codexPlusRailWeixinId\} > button/, "扫描调度排除自己的节点");
  assert.match(renderer, /for \(const \{ id \} of codexPlusNavEntrySpecs\(\)\) \{[\s\S]{0,250}cursor = node;[\s\S]{0,80}entries\.forEach/, "两种侧栏都将第三方入口排在内置入口之后");
  assert.match(source, /data-codex-plus-active-tab="\$\{codexPlusWeixinConnectTab\}"/);
  assert.match(source, /markCodexPlusExtensionNode\(overlay, "builtin-weixin-connect"\)/);
  assert.match(source, /setCodexPlusSidebarNavActive\(true, "weixin"\)/);
});

test("按键在 window 捕获阶段接，关页时移除并停掉轮询；不用原生 select", async () => {
  const source = await read(shardPath);
  assert.match(source, /window\.addEventListener\("keydown", codexPlusWeixinCaptureKeydown, true\);/);
  assert.match(source, /window\.removeEventListener\("keydown", codexPlusWeixinCaptureKeydown, true\);/);
  assert.match(source, /window\.__codexPlusExtensionPageCleanup = \(\) => \{\n\s*clearInterval\(state\.pollTimer\);/);
  assert.match(source, /state\.qrGeneration \+= 1;/, "关页时停掉扫码轮询");
  assert.doesNotMatch(source, /<select/);
  assert.match(source, /class="codex-plus-menu-trigger"/);
  assert.match(source, /class="codex-plus-menu-popover codex-plus-weixin-menu-popover"/);
});

test("管理器带入项目保留原生项目 ID，带入会话只改目录", async () => {
  const source = await read("./WeixinPage.tsx");
  assert.match(source, /id: `project:\$\{project\.id\}`, projectId: project\.id/);
  assert.match(source, /weixinConnectWorkDir: source\.cwd \|\| (?:form|current)\.weixinConnectWorkDir,\s+weixinConnectProjectId: source\.projectId \?\? (?:form|current)\.weixinConnectProjectId/);
  assert.doesNotMatch(source, /id: `session:\$\{session\.id\}`,\s+projectId:/);
});

test("管理器等待二维码请求结束，旧轮询迟到时保留新码，失败卡片可刷新", async () => {
  const { gatewayUI, action, text } = await import("./gateway-ui.test-helper.ts");
  let poll!: () => void;
  const ui = gatewayUI(undefined, {
    useEffect: (effect, deps) => {
      if (deps?.[0] === "weixin") poll = effect;
    },
  });
  Object.assign(ui.document, { visibilityState: "visible" });
  const starts: Array<(value: unknown) => void> = [];
  const polls: Array<(value: unknown) => void> = [];
  const hook = ui.mount(ui.useWeixin, {
    route: "weixin", settingsForm: ui.defaultSettings,
    showResultNotice() {},
    call: (command: string, args: any) => new Promise((resolve) => {
      if (command === "weixin_connect_qr_start") starts.push(resolve);
      else {
        assert.equal(command, "weixin_connect_qr_status");
        assert.equal(args.qrGeneration, polls.length + 1);
        polls.push(resolve);
      }
    }),
  });
  const page = () => {
    const { weixinQr, weixinQrLoading, beginWeixinQrLogin } = hook();
    return ui.mount(ui.WeixinConnectScreen, {
      form: ui.defaultSettings, status: null, sessions: [], qr: weixinQr, qrLoading: weixinQrLoading,
      onQrLogin: beginWeixinQrLogin,
    })();
  };
  const first = hook().beginWeixinQrLogin();
  await hook().beginWeixinQrLogin();
  assert.equal(starts.length, 1);
  assert.equal(action(page(), "正在获取二维码…").disabled, true);
  starts[0]({ status: "ok", qrStatus: "wait", qrGeneration: 1, qrContent: "first" });
  await first;
  hook();
  poll();
  const second = hook().beginWeixinQrLogin();
  starts[1]({ status: "ok", qrStatus: "wait", qrGeneration: 2, qrContent: "second" });
  await second;
  polls[0]({ status: "failed", qrStatus: "failed", qrGeneration: 1, message: "stale" });
  await Promise.resolve();
  assert.equal(hook().weixinQr.qrContent, "second");
  poll();
  polls[1]({ status: "failed", qrStatus: "failed", qrGeneration: 2, qrContent: "second", message: "fixture failure" });
  await Promise.resolve();
  const failed = page();
  assert.match(text(failed), /fixture failure/);
  assert.doesNotMatch(text(failed), /打开登录链接|使用手机微信扫描/);
  assert.equal(action(failed, "刷新二维码").disabled, false);

  const third = hook().beginWeixinQrLogin();
  starts[2]({ status: "ok", qrStatus: "wait", qrGeneration: 3, qrContent: "third" });
  await third;
  hook();
  poll();
  polls[2](Promise.reject(new Error("fixture poll disconnected")));
  await new Promise<void>((resolve) => setImmediate(resolve));
  assert.match(text(page()), /fixture poll disconnected/);

  const retry = hook().beginWeixinQrLogin();
  starts[3](Promise.reject(new Error("fixture start failed")));
  await retry;
  assert.match(text(page()), /fixture start failed/);
  assert.equal(action(page(), "刷新二维码").disabled, false);
});

test("带入目录的校验不能覆盖新策略、已卸载页面或更新的项目", async () => {
  const source = await read("./WeixinPage.tsx");
  const { transpile, ScriptTarget } = await import("typescript");
  const logic = source.slice(source.indexOf("const importRequest ="), source.indexOf("const gatewayPayload ="));
  const form = { weixinConnectWorkDir: "before", weixinConnectProjectId: "old",
    weixinConnectAllowFrom: "user", weixinConnectAllowOutboundAttachments: false, weixinConnectOutboundScope: "workspace" };
  let current = { ...form };
  let cleanup!: () => void;
  let finish!: () => void;
  let fail!: (error: string) => void;
  const errors: unknown[] = [];
  const select = new Function("form", "onFormChange", "useLayoutEffect", "invoke", "setImportError", `
    const useRef = current => ({current}), t = value => value;
    const setImportPending = () => {}, setSelectedSessionId = () => {};
    ${transpile(logic, { target: ScriptTarget.ES2022 })}
    return importWorkDir;
  `)(form, (update: (value: typeof form) => typeof form) => { current = update(current); },
    (effect: () => () => void, deps: unknown[]) => {
      assert.deepEqual(deps, Object.values(form));
      cleanup = effect();
    },
    () => new Promise<void>((resolve, reject) => { finish = resolve; fail = reject; }),
    (error: unknown) => { if (error) errors.push(error); });
  const sourceDir = { id: "session:a", cwd: "new" };
  const pending = select(sourceDir);
  current.weixinConnectAllowOutboundAttachments = true;
  finish();
  await pending;
  assert.equal(current.weixinConnectWorkDir, "before");
  current = { ...form };
  const stale = select(sourceDir);
  await select({ id: "project:b", projectId: "b", cwd: "" });
  fail("stale");
  await stale;
  assert.deepEqual(errors, []);
  assert.deepEqual(current, { ...form, weixinConnectProjectId: "b" });
  current = { ...form };
  const leaving = select(sourceDir);
  cleanup();
  finish();
  await leaving;
  assert.deepEqual(current, form);
});

test("样式：引用 Codex 变量、长文本省略号截断、行内控件可收缩", async () => {
  const style = await read("../../../assets/inject/renderer-inject/10-style.js");
  assert.match(style, /\.codex-plus-weixin-ellipsis \{ display: block; min-width: 0; max-width: 100%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; \}/);
  assert.match(style, /\.codex-plus-weixin-page \.codex-plus-row > :not\(:first-child\) \{ max-width: 60%; min-width: 0; \}/);
  assert.match(style, /\.codex-plus-weixin-qr-link \{[^}]*text-overflow: ellipsis; white-space: nowrap; \}/);
  assert.match(style, /data-codex-plus-active-tab="weixin-connect"\] \{\n\s*background: var\(--codex-plus-settings-page-bg, var\(--codex-plus-bg-primary\)\) !important;/);
});

test("已登录、运行中：状态、停止 / 重新登录、对话、加加、权限、更多设置都在；长 ID 省略号截断", async () => {
  const { codexPlusWeixinPageHtml } = await loadShard();
  const html = codexPlusWeixinPageHtml(baseState());
  assert.match(html, /data-codex-weixin-state="running"[^>]*>运行中</);
  assert.match(html, /data-codex-weixin-action="stop"/);
  assert.match(html, /data-codex-weixin-action="qrStart"[^>]*>重新登录</);
  assert.doesNotMatch(html, /data-codex-weixin-action="start"/);
  // 账号、联系人 ID 截断，完整值放在 title 里。
  assert.match(html, new RegExp(`<code class="codex-plus-weixin-ellipsis" title="${longAccount.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}">`));
  assert.match(html, /已处理消息 <b>7<\/b>/);
  assert.match(html, /data-codex-weixin-field="weixinConnectAllowFrom" value="me@im\.wechat"/);
  assert.match(html, /data-codex-weixin-field="weixinConnectWorkDir" value="\/Users\/me\/code\/project"/);
  // 模型：继承默认（带显示名）；推理强度跟着继承的模型走。
  assert.match(html, /data-codex-weixin-menu="weixinConnectModel" data-value=""/);
  assert.match(html, /继承 Codex 默认模型 \(GPT-5\.5\)/);
  assert.match(html, /data-codex-weixin-menu="weixinConnectReasoningEffort" data-value="high"/);
  assert.match(html, /data-codex-weixin-menu="weixinConnectDefaultMode" data-value="jiajia"[^>]*aria-label="微信默认模式：加加"/);
  assert.match(html, /data-codex-weixin-remote="false">远程控制未开</);
  assert.match(html, /data-codex-weixin-action="openRemote"/, "远程控制没开时给个直达入口");
  assert.match(html, /aria-checked="true" data-enabled="true"[^>]*data-codex-weixin-toggle="weixinConnectPushToWeixin"/);
  assert.match(html, /data-codex-weixin-menu="weixinConnectSandbox" data-value="workspace-write"[^>]*aria-label="沙箱权限：允许修改工作目录"/);
  assert.match(html, /data-codex-weixin-toggle="weixinConnectAllowOutboundAttachments" >/, "填了白名单和目录时能打开附件回传");
  assert.match(html, /电脑端主动添加的附件始终随会话同步。/);
  assert.match(html, /data-codex-weixin-menu="weixinConnectOutboundScope" data-value="workspace"[^>]*aria-label="回传范围：仅工作目录"/);
  assert.match(html, /data-codex-weixin-action="openManager">打开管理工具</);
  assert.match(html, /登录凭据、连接参数、Codex CLI 路径/);
  // 新会话项目：没读过项目列表时只有「不归属项目」，提示点刷新；重置联系人会话在页内。
  assert.match(html, /data-codex-weixin-menu="weixinConnectProjectId" data-value=""[^>]*aria-label="新会话项目：不归属项目"/);
  assert.match(html, /点「刷新」读取项目列表/);
  assert.match(html, /data-codex-weixin-action="projects"/);
  assert.match(html, /data-codex-weixin-field="resetPeer" value=""[^>]*placeholder="wxid_peer_with/);
  assert.match(html, /data-codex-weixin-action="resetSession" >重置</);
  for (const title of ["连接", "对话", "加加", "权限", "更多设置"]) assert.match(html, new RegExp(`aria-label="${title}"`));
  // 左栏分组（installCodexPlusSectionNav）：每组一页，更多设置跟在连接后面；页面名在左栏，右边没有重复的页头。
  const groups = [...html.matchAll(/data-codex-plus-section-group="([^"]+)"/g)].map((match) => match[1]);
  assert.deepEqual(groups, ["connection", "session", "jiajia", "permission"]);
  assert.match(html, /data-codex-plus-section-group="connection"><section class="codex-plus-settings-section" aria-label="连接">[\s\S]*aria-label="更多设置"[\s\S]*data-codex-plus-section-group="session"/);
  assert.doesNotMatch(html, /codex-plus-modal-header/);
  assert.doesNotMatch(html, /<select/);
  assert.doesNotMatch(html, /weixinConnectToken/, "页面里没有登录凭据");
});

test("所有文件不依赖工作目录，仍须明确接收人", async () => {
  const { codexPlusWeixinPageHtml } = await loadShard();
  const state = baseState();
  state.data.settings.weixinConnectWorkDir = "";
  assert.match(codexPlusWeixinPageHtml(state), /data-codex-weixin-toggle="weixinConnectAllowOutboundAttachments" disabled>/);
  state.data.settings.weixinConnectOutboundScope = "all";
  const html = codexPlusWeixinPageHtml(state);
  assert.match(html, /aria-label="回传范围：所有文件"/);
  assert.match(html, /data-codex-weixin-toggle="weixinConnectAllowOutboundAttachments" >/);
  state.data.settings.weixinConnectAllowFrom = "*";
  assert.match(codexPlusWeixinPageHtml(state), /data-codex-weixin-toggle="weixinConnectAllowOutboundAttachments" disabled>/);
});

test("没登录：主操作是扫码登录；二维码在页内显示，链接截断；附件回传缺条件时置灰", async () => {
  const { codexPlusWeixinPageHtml } = await loadShard();
  const state = baseState();
  state.data.settings = { ...state.data.settings, loggedIn: false, weixinConnectAllowFrom: "*", weixinConnectAccountId: "" };
  state.data.connection = { state: "stopped", message: "微信连接未启动。", accountId: "", processedMessages: 0, lastPeerId: "" };
  state.data.remoteControlRunning = true;
  state.qr = { qrStatus: "scaned", qrContent: "https://liteapp.weixin.qq.com/q/abc?qrcode=1234567890", qrSvg: "<svg data-qr></svg>" };
  const html = codexPlusWeixinPageHtml(state);
  assert.match(html, /data-primary="true" data-codex-weixin-action="qrStart"[^>]*>扫码登录</);
  assert.doesNotMatch(html, /重新登录|data-codex-weixin-action="stop"/);
  assert.match(html, /账号 <code class="codex-plus-weixin-ellipsis" title="未登录">未登录<\/code>/);
  assert.match(html, /已扫码，请在手机上确认/);
  assert.match(html, /<div class="codex-plus-remote-qr codex-plus-weixin-qr" data-codex-weixin-qr="true"><svg data-qr><\/svg><\/div>/);
  assert.match(html, /<code class="codex-plus-weixin-qr-link" title="https:\/\/liteapp/);
  for (const action of ["openQr", "copyQr", "cancelQr"]) assert.match(html, new RegExp(`data-codex-weixin-action="${action}"`));
  assert.match(html, /data-codex-weixin-remote="true">远程控制已开</);
  assert.doesNotMatch(html, /data-codex-weixin-action="openRemote"/);
  assert.match(html, /data-codex-weixin-toggle="weixinConnectAllowOutboundAttachments" disabled>/, "白名单是 * 时不能打开附件回传");
});

test("还没读到状态：读取中 / 失败时给重试；出错信息进横幅", async () => {
  const { codexPlusWeixinPageHtml } = await loadShard();
  assert.match(codexPlusWeixinPageHtml(baseState({ data: null, busy: "load" })), /正在读取…/);
  const failed = codexPlusWeixinPageHtml(baseState({ data: null, error: "Codex++ 管理器未运行，暂时不能在 Codex 里操作微信连接；请先打开 Codex++。" }));
  assert.match(failed, /role="alert">Codex\+\+ 管理器未运行/);
  assert.match(failed, /data-codex-weixin-action="reload">重试</);
});

test("新会话项目：列出读到的项目，已选的不在列表里标「不可用」；选项目时工作目录换成它的第一个目录", async () => {
  const { codexPlusWeixinPageHtml, codexPlusWeixinPageState, codexPlusWeixinProjectPatch } = await loadShard();
  const projects = [
    { id: "p1", name: "项目一", roots: [{ path: "/Users/me/p1" }] },
    { id: "p2", name: "", roots: [] },
  ];
  const state = baseState({ projects });
  state.data.settings = { ...state.data.settings, weixinConnectProjectId: "gone" };
  const html = codexPlusWeixinPageHtml(state);
  assert.match(html, /data-codex-weixin-menu="weixinConnectProjectId" data-value="gone"/);
  assert.match(html, /gone \(不可用\)/);
  assert.match(html, /当前项目已不在项目列表中，请重新选择。/);
  assert.match(html, /项目一/);
  const failed = codexPlusWeixinPageHtml(baseState({ projectsError: "读取微信连接项目失败：boom" }));
  assert.match(failed, /读取微信连接项目失败：boom/);

  codexPlusWeixinPageState.projects = projects;
  assert.deepEqual(codexPlusWeixinProjectPatch("p1"), { weixinConnectProjectId: "p1", weixinConnectWorkDir: "/Users/me/p1" });
  assert.deepEqual(codexPlusWeixinProjectPatch("p2"), { weixinConnectProjectId: "p2" }, "项目没有目录时不动工作目录");
  assert.deepEqual(codexPlusWeixinProjectPatch(""), { weixinConnectProjectId: "" });
});

test("没登录时不能重置联系人会话", async () => {
  const { codexPlusWeixinPageHtml } = await loadShard();
  const state = baseState();
  state.data.settings = { ...state.data.settings, loggedIn: false };
  assert.match(codexPlusWeixinPageHtml(state), /data-codex-weixin-action="resetSession" disabled>重置</);
});

test("模型不在目录里时标「不可用」并提示；目录读失败时显示原因", async () => {
  const { codexPlusWeixinPageHtml } = await loadShard();
  const state = baseState();
  state.data.settings = { ...state.data.settings, weixinConnectModel: "retired-model" };
  const html = codexPlusWeixinPageHtml(state);
  assert.match(html, /retired-model \(不可用\)/);
  assert.match(html, /当前模型已不在可用模型目录中，请重新选择。/);
  const broken = codexPlusWeixinPageHtml(baseState({ catalog: null, catalogError: "读取模型目录失败。" }));
  assert.match(broken, /读取模型目录失败。/);
});
