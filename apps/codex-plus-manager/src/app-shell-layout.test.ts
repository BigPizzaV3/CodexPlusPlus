import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import postcss from "postcss";
import ts from "typescript";
import { sessionDeleteSucceeded } from "./session-list-cache.ts";
import { readAppSource } from "./app-source.test-helper.ts";
import { createElement, Fragment } from "react";
import { action, entry as poolEntry, find, gatewayData, gatewayUI, nodes as views, text as words } from "./gateway-ui.test-helper.ts";
import * as gateway from "./gateway-model.ts";
import { runningInstancesForProfile } from "./multi-launch-model.ts";
import { classifyCodexExitNotice, resolveLaunchStatus } from "./launch-status.ts";
import { sessionResumeCommand } from "./management-model.ts";
import { loginIdentityArgs } from "./native-auth-model.ts";
import * as notice from "./notice-model.ts";
import { sessionUndo } from "./session-undo.ts";
import { resolveRouteAlias } from "./route-aliases.ts";
import { installSwitchOnlyClicks } from "./switch-only.ts";
import { TOUR_STEPS } from "./onboarding-model.ts";
import { hasUpdateAsset } from "./update-notification.ts";

const readSource = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8").replace(/\r\n/g, "\n");
const text = readAppSource();
const parse = (source: string) => ts.createSourceFile("app.tsx", source, ts.ScriptTarget.Latest, true);
const app = parse(text);
function component(name: string, source = app) {
  const fn = source.statements.find((node): node is ts.FunctionDeclaration => ts.isFunctionDeclaration(node) && node.name?.text === name);
  assert.ok(fn?.body, name);
  return fn;
}
const functionSource = (name: string) => component(name).getText();
function nodes<T extends ts.Node>(root: ts.Node, accepts: (node: ts.Node) => node is T) {
  const result: T[] = [];
  function visit(node: ts.Node) {
    if (accepts(node)) result.push(node);
    ts.forEachChild(node, visit);
  }
  visit(root);
  return result;
}
const entry = component("App");
const variables = nodes(entry, ts.isVariableDeclaration);
function initial(name: string, root: ts.Node = entry) {
  const bindings = root === entry ? variables : nodes(root, ts.isVariableDeclaration);
  const matches = bindings.filter((item) => item.name.getText() === name);
  assert.equal(matches.length, 1, name);
  return matches[0].initializer!.getText();
}
function tags(root: ts.Node) {
  return nodes(root, (node): node is ts.JsxOpeningLikeElement => ts.isJsxOpeningElement(node) || ts.isJsxSelfClosingElement(node));
}
const mounts = tags(entry);
function prop(tag: string, name: string, root: ts.Node = entry) {
  const attributes = (root === entry ? mounts : tags(root)).filter((node) => node.tagName.getText() === tag)
    .flatMap((node) => node.attributes.properties.filter(ts.isJsxAttribute)).filter((attr) => attr.name.getText() === name);
  assert.equal(attributes.length, 1, `${tag}.${name}`);
  const value = attributes[0].initializer;
  assert.ok(value && ts.isJsxExpression(value) && value.expression);
  return value.expression.getText();
}

// 只运行选中的页面或事件处理器。子组件保留 JSX 属性，宿主命令由用例显式提供。
type Props = Record<string, any>;
const t = (value: string) => value;
const tf = (value: string, args: unknown[]) => value.replace(/\{(\d+)\}/g, (_, index) => String(args[index]));
const noop = () => {};
const react = { useState: (value: unknown) => [value, noop], useRef: (current: unknown) => ({ current }), useEffect: noop, useMemo: (fn: Function) => fn() };
const compilerOptions = { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.React, jsxFactory: "jsx", jsxFragmentFactory: "Fragment", target: ts.ScriptTarget.ES2022 };
function evaluate(expression: string, scope: Props = {}) {
  const env = { t, tf, ...react, ...scope };
  const code = ts.transpileModule(`const result = (${expression});`, { compilerOptions }).outputText;
  return new Function("jsx", "Fragment", ...Object.keys(env), `${code}\nreturn result;`)(createElement, Fragment, ...Object.values(env));
}
const byClass = (tree: any, name: string) => views(tree).filter(({ props }) => props.className?.split(" ").includes(name));
const routes = gatewayUI();
const tools = routes.expandSidebarTools(["codex", "claude"].map((id) => ({ id, name: id, switchable: true })));
function sidebar(userAgent = "Macintosh; Intel Mac OS X", delivery = "full") {
  const calls: any[] = [];
  const api = gatewayUI(async (command) => {
    assert.equal(command, "claude_enhance_status");
    return { status: "ok", delivery, bashTimeout: {} };
  }, { userAgent });
  const props = { tools, activeTool: "codex", codexRun: {}, claudeRun: {}, setupSlotRef: noop,
    onOpenAgent: (...args: unknown[]) => calls.push(args), onNavigate: (next: string) => calls.push(next),
    onOpenSettings: (...args: unknown[]) => calls.push(args) };
  const view = api.mount(api.AppSidebar, props);
  const render = (route: string, options: Props = {}) => {
    Object.assign(props, { route, activeTool: "codex" }, options);
    return view();
  };
  return { api, render, calls };
}

test("主侧栏仅一条，各路由只选中所属入口，引导锚点唯一", () => {
  assert.equal(mounts.filter((node) => node.tagName.getText() === "AppSidebar").length, 1);
  const { render, calls } = sidebar();
  const home = render("home");
  // Computer Use 的平台可见性和顺序由 settings-scope 覆盖。
  const nav = views(home).filter(({ props }) => props["data-nav"] && props["data-nav"] !== "computerUse");
  assert.deepEqual(nav.map(({ props }) => props.title), ["首页", "会话", "用量", "本地服务", "工具与提示词"]);
  nav.forEach(({ props }) => props.onClick());
  assert.deepEqual(calls, ["home", "sessions", "gatewayUsage", "hub", "context"]);
  assert.deepEqual(routes.localServiceRoutes, ["hub", "gateway", "gatewayRouting"]);
  assert.deepEqual(routes.managementNavigationRoutes, ["gatewayUsage", "sessions", "context", "skills", "prompts", "computerUse"]);
  assert.equal(routes.navAliasRoute.requestLog, "gatewayUsage");
  for (const [key, pages] of Object.entries({ home: ["home"], customize: ["context", "skills", "prompts"],
    usage: ["gatewayUsage", "requestLog"], localService: ["hub", "gateway", "gatewayRouting", "gatewaySettings"], sessions: ["sessions"], computerUse: ["computerUse"] })) {
    for (const route of pages) {
      const selected = views(render(route)).filter(({ props }) => props["aria-current"]);
      assert.deepEqual(selected.map(({ props }) => props["data-nav"]), [key], route);
      assert.equal(routes.isLocalServiceRoute(route), key === "localService");
      assert.equal(routes.routeTool(route), undefined);
    }
  }
  for (const { target } of TOUR_STEPS) if (target) assert.equal(views(home).filter(({ props }) => props["data-tour"] === target).length, 1, target);
  assert.equal(byClass(home, "cx-side-setup").length, 1);
  assert.equal(words(views(home).find(({ type }) => type === "kbd")), "⌘K");
  const windows = sidebar("windows").render("home");
  assert.equal(words(views(windows).find(({ type }) => type === "kbd")), "Ctrl K");
  assert.match(entry.getText(), /isLocalServiceRoute\(route\) \? <LocalServiceTabs/);
});

test("当前 Agent 再点只折叠，切换后展开，收起列表不可聚焦；拓展按宿主隔离", () => {
  const { render, calls, api } = sidebar();
  const buttons = (tree: any) => byClass(tree, "cx-side-agent").map(({ props }) => views(props.children)[0].props);
  const pages = (tree: any) => {
    const lists = byClass(tree, "cx-side-subnav-wrap");
    for (const { props } of lists) assert.equal(props.inert, !props["data-open"]);
    return lists.filter(({ props }) => !props.inert).flatMap((item) => byClass(item, "cx-side-subitem").map(({ props }) => props["data-agent-page"]));
  };
  const codex = render("relay");
  assert.equal(buttons(codex).length, 3);
  assert.equal(buttons(codex)[0]["aria-expanded"], true);
  assert.equal(pages(codex)[0], "relay");
  for (const page of ["userScripts", "enhance", "pluginMarket", "weixin", "multiLaunch"]) assert.ok(pages(codex).includes(page), page);
  assert.ok(!pages(codex).includes("claudeExtensions"));
  buttons(codex)[0].onClick();
  const closed = render("relay");
  assert.equal(buttons(closed)[0]["aria-expanded"], false);
  assert.deepEqual(pages(closed), []);
  assert.deepEqual(calls, []);
  buttons(closed)[2].onClick();
  assert.deepEqual(calls, [["claude-desktop"]]);
  const desktop = render("claude", { activeTool: "claude-desktop" });
  assert.deepEqual(pages(desktop), ["claudeDesktopProviders", "claude", "claudeExtensions"]);
  assert.ok(pages(render("claudePatch", { activeTool: "claude-desktop" })).includes("claudePatch"));
  for (const tree of [desktop, codex]) {
    const open = byClass(tree, "cx-side-subnav-wrap").find(({ props }) => !props.inert);
    assert.equal(byClass(open, "cx-side-subitem").filter((item) => words(item) === "万物皆拓展").length, 1);
  }
  const tabs = api.mount(api.CustomizeTabs, { route: "skills", activeTool: "claude", onNavigate: noop })();
  assert.deepEqual(views(tabs).filter(({ props }) => props.role === "tab").map(words), ["MCP", "Skills", "提示词"]);
  assert.equal(routes.visibleActiveTool("grok"), "codex");
  assert.ok(routes.hiddenSidebarTools.has("grok"));
  assert.match(entry.getText(), /!hiddenSidebarTools\.has\(tool\.id\)/);
});

test("接入状态点表示接入方式，不随运行进程改变", () => {
  const { render, api } = sidebar();
  const tones = (running: boolean) => byClass(render("home", { codexRun: { running } }), "side-dot").map(({ props }) => props["data-tone"]);
  assert.deepEqual(tones(true), []);
  const agent = { agent: "claude", enabled: true };
  api.publishGatewayPayload({ ...gatewayData(), agents: [agent] });
  for (const running of [false, true]) assert.deepEqual(tones(running), ["direct", "ok", "off"]);
  api.publishGatewayPayload({ ...gatewayData(), agents: [{ ...agent, enabled: false }] });
  assert.deepEqual(tones(false), []);
});

test("旧深链解析、Agent 首页与上次访问页、跨 Agent 拓展跳转", async () => {
  for (const [id, route] of Object.entries({ codex: "relay", claude: "claudeProviders", "claude-desktop": "claudeDesktopProviders", grok: "gateway" })) {
    assert.equal(routes.agentEntryRoute(id), route);
  }
  const calls: any[] = [];
  const go = (activeTool: string, target: string) => evaluate(initial("navigate"), {
    activeTool, resolveRouteAlias, agentEntryRoute: routes.agentEntryRoute, setRoute: (page: string) => calls.push(page),
    loadRouteData: noop, setSettingsFocus: (id: string) => calls.push(id), setRelayAdvancedOpen: (open: boolean) => { if (open) calls.push("advanced"); },
    switchTool: (...args: unknown[]) => calls.push(args),
  })(target);
  routes.lastAgentRoute.set("codex", "pluginMarket");
  try { await go("codex", "overview"); } finally { routes.lastAgentRoute.clear(); }
  for (const target of ["maintenance", "about", "relayEnvironment", "recommendations", "gatewayProviders", "claudeExtensions"]) await go("codex", target);
  for (const tool of ["claude", "claude-desktop"]) await go(tool, "gatewayProviders");
  assert.deepEqual(calls, ["pluginMarket", "agentSettings", "app-settings-update", "settings", "advanced", "relay", "home", ["codex", "relay"], ["claude-desktop", "claudeExtensions"], "claudeProviders", "claudeDesktopProviders"]);
  assert.match(entry.getText(), /if \(!globalNavigationRoutes\.includes\(route\)\) lastAgentRoute\.set\(activeTool, route\)/);
  for (const host of ["AppSidebar", "HomeScreen"]) {
    const open = evaluate(prop(host, "onOpenAgent"), { switchTool: (...args: string[]) => calls.push(args), agentEntryRoute: routes.agentEntryRoute });
    open("claude");
    assert.deepEqual(calls.at(-1), ["claude", "claudeProviders"]);
  }
});

test("⌘K 和 Ctrl K 切换命令面板，启动向导、导览及附加修饰键不会误触发", () => {
  const handler = initial("onKeyDown");
  for (const [wizardOpen, tourOpen] of [[false, false], [true, false], [false, true]]) {
    let open = false;
    const press = evaluate(handler, { wizardOpen, tourOpen, setPaletteOpen: (update: Function) => { open = update(open); } });
    for (const keys of [{}, { metaKey: true, altKey: true }, { shiftKey: true, ctrlKey: true }, { metaKey: true, key: "j" }]) {
      press({ key: "k", preventDefault: noop, ...keys });
      assert.equal(open, false);
    }
    press({ key: "K", metaKey: true, preventDefault: noop });
    assert.equal(open, !wizardOpen && !tourOpen);
    press({ key: "k", ctrlKey: true, preventDefault: noop });
    assert.equal(open, false);
  }
  assert.equal(prop("CommandPalette", "commands"), "paletteCommands");
  assert.match(entry.getText(), /route === "hub" \? \(\s*<HubOverview/);
});

test("启动键在 Codex 顶栏操作之后，运行时可重启，侧栏可停止，未挂载时改为重启", () => {
  const { render } = sidebar();
  const actions: string[] = [];
  const run = (running: boolean, missing = false, unattached = false, busy = false) => {
    const env = { codexAppRunning: running, launchPending: busy, codexToolEntry: null,
      overview: { codex_app: { status: missing ? "missing" : "found" }, runtime_health: { codex_unattached: unattached } },
      actions: { launch: () => actions.push("start"), restart: () => actions.push("restart"), stopCodex: () => actions.push("stop") } };
    const codexLaunch = evaluate(initial("codexLaunch"), env);
    const codexRun = evaluate(initial("codexRun"), { ...env, codexLaunch });
    const top = routes.mount(routes.CodexLaunchButton, { state: codexLaunch })();
    const [side, desktop] = byClass(render("relay", { codexRun }), "cx-side-run");
    assert.ok(desktop);
    return { top, button: top.props.children, side: side.props };
  };
  const idle = run(false);
  assert.equal(words(idle.button), "启动 Codex");
  assert.equal(idle.button.props.variant, "default");
  idle.button.props.onClick();
  idle.side.onClick();
  const active = run(true);
  assert.equal(words(active.button), "重启 Codex");
  assert.equal(active.side["aria-label"], "停止 Codex");
  active.button.props.onClick();
  active.side.onClick();
  const external = run(true, false, true);
  assert.equal(external.side["aria-label"], "重启并挂载");
  assert.equal(external.side["data-unattached"], true);
  external.side.onClick();
  assert.deepEqual(actions, ["start", "start", "restart", "stop", "restart"]);
  const missing = run(false, true);
  assert.equal(missing.top.props.title, "没有找到 Codex 应用，请先安装 Codex");
  for (const state of [missing, run(false, false, false, true)]) assert.ok(state.button.props.disabled && state.side.disabled);
  const actionsSlot = mounts.find((tag) => tag.attributes.properties.some((attr) => ts.isJsxAttribute(attr) && attr.name.getText() === "data-topbar-actions"));
  const launch = mounts.filter((tag) => tag.tagName.getText() === "CodexLaunchButton");
  assert.equal(launch.length, 1);
  assert.ok(actionsSlot && actionsSlot.pos < launch[0].pos);
  assert.equal(prop("CodexLaunchButton", "state"), "codexLaunch");
  assert.match(entry.getText(), /onCodexPage \? <CodexLaunchButton/);
  for (const route of ["relay", "multiLaunch", "enhance", "dreamSkin", "userScripts", "pluginMarket", "weixin", "agentSettings", "hub", "gateway", "sessions", "claude", "settings"]) {
    assert.equal(evaluate(initial("onCodexPage"), { route, routeTool: routes.routeTool }), !["hub", "gateway", "sessions", "claude", "settings"].includes(route), route);
  }
  for (const host of ["AppSidebar", "GatewayPage"]) assert.equal(prop(host, "codexRun"), "codexRun");
  assert.equal(prop("AgentsView", "codexRun", parse(readSource("./GatewayPage.tsx"))), "codexRun");
  assert.match(entry.getText(), /latest_launch\?\.phase === "user_stopped"/);
  assert.match(readSource("../src-tauri/src/lib.rs"), /commands::stop_codex_plus,/);
});

test("提示卡悬停暂停，失败时才能复制详情，拒绝访问后可以重试", async () => {
  const copied: string[] = [];
  const paused: boolean[] = [];
  let allowed = false;
  let copyResult: boolean | null = null;
  const clipboard = { writeText: async (value: string) => {
    if (!allowed) throw new Error("denied");
    copied.push(value);
  } };
  const write = component("tryWriteClipboardText", parse(readSource("./lib/utils.ts")));
  const dialog = evaluate(functionSource("NoticeDialog").replace(/^export /, ""), {
    ...notice,
    useState: (initial: boolean | null) => initial === null
      ? [copyResult, (value: boolean) => { copyResult = value; }]
      : [initial, (value: boolean) => paused.push(value)],
    tryWriteClipboardText: evaluate(write.getText().replace(/^export /, ""), { navigator: { clipboard } }),
    CircleX: "error", CheckCircle2: "success", Copy: "copy", X: "close",
  });
  const show = (status: string) => dialog({ notice: { status, title: "保存", message: "详情" } });
  const error = show("failed");
  assert.equal(error.props.role, "alert");
  const card = byClass(error, "toast-card")[0].props;
  assert.equal(card["data-tone"], "error");
  card.onMouseEnter(); card.onMouseLeave();
  assert.deepEqual(paused, [true, false]);
  await byClass(error, "toast-action")[0].props.onClick();
  assert.match(words(show("failed")), /复制失败，请检查剪贴板权限/);
  allowed = true;
  await byClass(show("failed"), "toast-action")[0].props.onClick();
  assert.match(words(show("failed")), /已复制/);
  assert.doesNotMatch(words(show("failed")), /复制失败/);
  assert.deepEqual(copied, ["保存\n详情"]);
  assert.equal(byClass(show("ok"), "toast-action").length, 0);
  assert.equal(byClass(error, "toast-progress").length, 0);
});

test("页面操作挂在外壳顶栏，Skills 和缓存清理不再画第二条标题栏", () => {
  const header = component("PageHeader", parse(readSource("./ManagementPages.tsx")));
  const render = evaluate(header.getText().replace(/^export /, ""), { TopbarActions: "topbar" });
  const output = render({ title: "不应重复", actions: "页面操作" });
  assert.equal(output.type, "topbar");
  assert.equal(words(output), "页面操作");
  for (const [file, host] of [["SkillsPage", "PageHeader"], ["agent-cache", "TopbarActions"]]) {
    const elements = tags(parse(readSource(`./${file}.tsx`)));
    assert.ok(elements.some((node) => node.tagName.getText() === host), file);
    assert.ok(!elements.some((node) => node.tagName.getText() === "CardHeader" || node.getText().includes('className="mg-header"')), file);
  }
});

test("会话默认显示 Codex 管理，其他 Agent 使用会话列表；请求日志沿用预选 Agent", () => {
  assert.match(entry.getText(), /useState<SessionTab>\("codex"\)/);
  assert.match(entry.getText(), /route === "sessions" && sessionTab === "codex" \? \(\s*<ProjectSessionPage/);
  assert.match(entry.getText(), /route === "sessions" && sessionTab !== "codex" \? \(/);
  assert.equal(prop("SessionAgentTabs", "value"), "sessionTab");
  assert.equal(prop("SessionsView", "agent"), "sessionTab");
  assert.equal(prop("RequestLogScreen", "initialAgent"), "requestLogAgentFilter");
  const screen = component("RequestLogScreen");
  const requestLogAgent = evaluate(functionSource("requestLogAgent").replace(/^export /, ""));
  const entries = [{ id: "legacy" }, { id: "desktop", agent: "claude" }, { id: "direct", agent: "codex" }];
  for (const [agentFilter, ids] of Object.entries({ all: ["legacy", "desktop", "direct"], codex: ["legacy", "direct"], claude: ["desktop"], grok: [] })) {
    const result = evaluate(initial("filtered", screen), { agentScope: evaluate(initial("agentScope", screen), { agentFilter }),
      entries, filter: "all", sessionFilter: "all", query: "", displayNames: new Map(), requestLogAgent });
    assert.deepEqual(result.map((row: Props) => row.id), ids);
  }
});

const managedId = routes.CODEX_GATEWAY_RELAY_ID;
function relay(enabled = true) {
  const ui = gatewayUI();
  const payload = gatewayData(poolEntry("other", { owner: "claude" }), poolEntry("mine", { owner: "codex", linkedCodexRelay: "mine" }));
  payload.gateway.bindings.codex = { ...gateway.blankBinding(), enabled: true };
  ui.publishGatewayPayload(payload);
  const relayProfiles = [managedId, "mine"].map((id) => ({ id, name: id, protocol: "responses", relayMode: "pureApi", baseUrl: "https://example.test", configContents: "", authContents: "", model: "m" }));
  const calls: unknown[] = [];
  const view = ui.mount(ui.RelayScreen, {
    form: { relayProfiles, relayProfilesEnabled: enabled, activeRelayId: managedId },
    actions: { saveSettingsValue: (next: Props) => calls.push([next.activeRelayId, next.relayProfilesEnabled]) },
    onSwitchDirectFromGateway: evaluate(prop("RelayScreen", "onSwitchDirectFromGateway"), { switchDirectFromGateway: (id: string) => calls.push(id) }),
    onConnectGateway: evaluate(prop("RelayScreen", "onConnectGateway"), { connectCodexGateway: () => calls.push("connect") }),
  });
  return { view, calls, ui, list: () => find(view(), (props) => props.onSwitchProfile).props };
}

test("接管时统一列表不露出托管档案，按归属过滤供应商、计数和模型；切换视图不改绑定", () => {
  const { view, list, ui, calls } = relay();
  const section = () => find(view(), (props) => props.title === "供应商").props;
  const controls = () => find(section().aside, (props) => props.onDirect);
  assert.equal(list().mode, "aggregate");
  assert.deepEqual(list().profiles.map((item: Props) => item.id), ["mine"]);
  assert.equal(section().count, 2);
  action(view(), "显示其他 Agent 的供应商").onClick();
  assert.deepEqual(list().entries.map((item: Props) => item.id), ["mine"]);
  assert.equal(section().count, 1);
  assert.deepEqual(find(ui.mount(controls())(), (props) => props.agentId === "codex").props.hiddenProviders, ["other"]);
  controls().props.onDirect();
  assert.equal(list().mode, "direct");
  assert.equal(section().count, 1);
  assert.ok(!views(ui.mount(controls())()).some(({ props }) => props.agentId === "codex"));
  controls().props.onAggregate();
  assert.equal(list().mode, "aggregate");
  controls().props.onDirect();
  assert.deepEqual(calls, []);
  list().onSwitchProfile("mine");
  assert.deepEqual(calls, ["mine"]);
});

test("直连态点顶部「聚合」只切换查看视图，不立即接入本地服务；点横幅「切换到聚合」才触发接入", () => {
  const ui = gatewayUI();
  const payload = gatewayData(poolEntry("mine", { owner: "codex", linkedCodexRelay: "mine" }));
  payload.gateway.bindings.codex = { ...gateway.blankBinding(), enabled: false };
  ui.publishGatewayPayload(payload);
  const relayProfiles = [{ id: "mine", name: "mine", protocol: "responses", relayMode: "pureApi", baseUrl: "https://example.test", configContents: "", authContents: "", model: "m" }];
  const calls: unknown[] = [];
  const view = ui.mount(ui.RelayScreen, {
    form: { relayProfiles, relayProfilesEnabled: true, activeRelayId: "mine" },
    actions: {},
    onConnectGateway: () => calls.push("connect"),
  });
  const section = () => find(view(), (props) => props.title === "供应商").props;
  const controls = () => find(section().aside, (props) => props.onAggregate);
  const listNode = () => find(view(), (props) => props.onSwitchProfile);
  assert.equal(listNode().props.mode, "direct");
  controls().props.onAggregate();
  assert.equal(listNode().props.mode, "aggregate");
  assert.deepEqual(calls, [], "只切换到聚合视图浏览，不得触发接入");
  assert.ok(!views(ui.mount(controls())()).some(({ props }) => props.agentId === "codex"), "未实际接入聚合时不展示默认模型下拉");
  const renderedList = ui.mount(listNode())();
  assert.ok(views(renderedList).some(({ props }) => props.title === "当前仍处于直连模式，点击右侧按钮即可切换到聚合模式"));
  action(renderedList, "切换到聚合").onClick();
  assert.deepEqual(calls, ["connect"]);
});

test("网关接管时保留导入、添加；总开关关闭后只恢复写入，不改当前供应商", () => {
  const { view } = relay();
  const actions = find(view(), (props) => props.actions && props.title === "连接与供应商").props.actions;
  assert.deepEqual(views(actions).filter(({ type }) => type === "button").map((node) => [words(node), node.props.className, !!node.props.disabled]),
    [["从第三方导入", "cx-secondary", false], ["添加供应商", "cx-primary", false]]);
  assert.ok(!views(view()).some(({ props }) => props.label === "启用供应商配置切换"));
  const off = relay(false);
  assert.ok(!views(off.view()).some(({ props }) => props.onSwitchProfile));
  action(off.view(), "打开配置切换").onClick();
  assert.deepEqual(off.calls, [[managedId, true]]);
  assert.match(functionSource("RelayScreen"), /重新开启只恢复配置写入能力，不会切换直连供应商或断开当前本地服务/);
});

test("孤立托管配置才显示切回直连；普通断开和完整切换都带预览令牌，仅成功后继续切换", async () => {
  const hint = evaluate(functionSource("LegacyRelayGatewayHint").replace(/^export /, ""), {
    CODEX_GATEWAY_RELAY_ID: managedId, useGatewayPayload: () => null, codexGatewayModelCount: () => 0,
    CxCard: "card", CxRow: "row", CxStatusIcon: "status", Waypoints: "icon", Cable: "icon", Menu: "menu", MenuItem: "item",
  });
  let opened = false;
  const onDisconnect = evaluate(prop("LegacyRelayGatewayHint", "onDisconnect"), { setLegacyDisconnectOpen: (open: boolean) => { opened = open; } });
  assert.equal(hint({ form: { activeRelayId: "mine", relayProfiles: [] } }), null);
  assert.equal(hint({ form: { activeRelayId: managedId, relayProfiles: [{ id: managedId }] } }), null);
  action(hint({ form: { activeRelayId: managedId, relayProfiles: [] }, onDisconnect }), "切回直连").onClick();
  assert.equal(opened, true);
  for (const [event, command] of [["onApply", "disable_gateway_binding"], ["onFullSwitch", "disable_gateway_binding_full_switch"]]) {
    for (const status of ["failed", "ok"]) {
      const calls: unknown[] = [];
      const submit = evaluate(prop("AgentDisconnectDialog", event), {
        setDisconnectBusy: noop, showNotice: noop, refreshSettings: noop, publishGatewayPayload: noop,
        invoke: async (...args: unknown[]) => { calls.push(args); return { status }; }, switchAfterDisconnect: () => calls.push("switch"),
      });
      assert.equal(await submit("confirmed"), status === "ok");
      assert.deepEqual(calls, [[command, { agent: "codex", previewToken: "confirmed" }], ...(status === "ok" ? ["switch"] : [])]);
    }
  }
});

test("点直连供应商自动断开时，空令牌或缺少还原授权必须退回预览，不得改绑定", async () => {
  const scenarios = [
    { preview: { canDisconnect: true, previewToken: "  " } },
    { preview: { canDisconnect: false, previewToken: "token" } },
    { preview: { canDisconnect: true, previewToken: " token " }, command: "disable_gateway_binding" },
    { preview: { canDisconnect: false, previewToken: "token", fullSwitch: { relayId: "mine" } }, command: "disable_gateway_binding_full_switch" },
  ];
  for (const { preview, command } of scenarios) {
    const calls: unknown[] = [];
    const pending = { current: null };
    const choose = evaluate(initial("switchDirectFromGateway"), {
      codexConnecting: false, relaySwitching: false, setCodexConnecting: noop, legacyDisconnectThen: pending,
      setLegacyDisconnectOpen: (open: boolean) => calls.push(["dialog", open]), showNotice: noop, publishGatewayPayload: noop,
      isSuccessStatus: (status: string) => status === "ok",
      invoke: async (cmd: string, args: Props) => {
        calls.push([cmd, args]);
        return cmd === "preview_gateway_disconnect" ? { status: "ok", preview } : { status: "failed" };
      },
    });
    await choose("mine");
    assert.deepEqual(calls, [["preview_gateway_disconnect", { agent: "codex" }],
      command ? [command, { agent: "codex", previewToken: "token" }] : ["dialog", true]]);
    assert.equal(pending.current, command ? null : "mine");
  }
});

test("接入本地服务仅更新 Codex，沿用上次的排除项；空池或无效模型不保存", async () => {
  for (const [model, destination] of [["m", ""], ["unknown", "gateway"], ["empty", "relay"]]) {
    const payload = model === "empty" ? gatewayData() : gatewayData(poolEntry("test"));
    payload.gateway.bindings.codex = { ...gateway.blankBinding(), poolExclude: ["skip"] };
    const calls: any[] = [];
    const connect = evaluate(initial("connectCodexGateway"), {
      ...gateway, codexConnecting: false, setCodexConnecting: noop, showNotice: noop, publishGatewayPayload: noop, refreshSettings: noop,
      isSuccessStatus: (status: string) => status === "ok", navigate: (page: string) => calls.push(page),
      invoke: async (cmd: string, args: unknown) => { if (cmd === "load_gateway") return payload; calls.push([cmd, args]); return { status: "ok" }; },
    });
    await connect(model);
    if (destination) assert.deepEqual(calls, [destination]);
    else {
      assert.equal(calls.length, 1);
      const [[cmd, { agent, binding, reconnect }]] = calls;
      assert.deepEqual([cmd, agent, binding.model, binding.poolExclude, binding.enabled, reconnect], ["save_gateway_binding", "codex", "m", ["skip"], true, true]);
    }
  }
});

test("直连切回聚合时旧默认模型失效会自动回退可用模型，并按 Codex 路由组校验 (#3884)", async () => {
  // 1. 无参切回聚合：上次保存的模型已不在当前共享供应商里，自动回退到池里第一个可用模型并清空旧 defaultModelSelection。
  {
    const payload = gatewayData(poolEntry("test"));
    payload.gateway.bindings.codex = {
      ...gateway.blankBinding(),
      model: "old-relay/deepseek-v4",
      defaultModelSelection: {
        providerId: "old-relay",
        providerSource: "relay",
        upstreamModel: "deepseek-v4",
        providerRemoved: true,
      },
      poolExclude: ["skip"],
    };
    const calls: any[] = [];
    const connect = evaluate(initial("connectCodexGateway"), {
      ...gateway, codexConnecting: false, setCodexConnecting: noop, showNotice: noop, publishGatewayPayload: noop, refreshSettings: noop,
      isSuccessStatus: (status: string) => status === "ok", navigate: (page: string) => calls.push(page),
      invoke: async (cmd: string, args: unknown) => { if (cmd === "load_gateway") return payload; calls.push([cmd, args]); return { status: "ok" }; },
    });
    await connect();
    assert.equal(calls.length, 1);
    assert.ok(Array.isArray(calls[0]), `expected save_gateway_binding call, got ${JSON.stringify(calls)}`);
    const [[cmd, { agent, binding, reconnect }]] = calls;
    assert.deepEqual(
      [cmd, agent, binding.model, binding.defaultModelSelection, binding.poolExclude, binding.enabled, reconnect],
      ["save_gateway_binding", "codex", "m", null, ["skip"], true, true],
    );
  }

  // 2. Codex 专属路由组仅存在于 agentGroups["codex"]：切回聚合应直接沿用该路由组，不误报模型缺失。
  {
    const payload: any = gatewayData(poolEntry("test"));
    payload.groups = [];
    payload.agentGroups = [
      { agent: "codex", groups: [{ id: "daily", name: "Daily", mode: "failover", disabled: false, members: [{ provider: "test", model: "m" }] }] },
    ];
    payload.gateway.bindings.codex = { ...gateway.blankBinding(), model: "group/daily" };
    const calls: any[] = [];
    const connect = evaluate(initial("connectCodexGateway"), {
      ...gateway, codexConnecting: false, setCodexConnecting: noop, showNotice: noop, publishGatewayPayload: noop, refreshSettings: noop,
      isSuccessStatus: (status: string) => status === "ok", navigate: (page: string) => calls.push(page),
      invoke: async (cmd: string, args: unknown) => { if (cmd === "load_gateway") return payload; calls.push([cmd, args]); return { status: "ok" }; },
    });
    await connect();
    assert.equal(calls.length, 1);
    assert.ok(Array.isArray(calls[0]), `expected save_gateway_binding call, got ${JSON.stringify(calls)}`);
    const [[cmd, { agent, binding, reconnect }]] = calls;
    assert.deepEqual([cmd, agent, binding.model, binding.enabled, reconnect], ["save_gateway_binding", "codex", "group/daily", true, true]);
  }

  // 3. 池内启用供应商都没有任何模型时无法回退：不保存并跳转 gateway。
  {
    const payload = gatewayData({ ...poolEntry("empty-models"), models: [] });
    payload.gateway.bindings.codex = { ...gateway.blankBinding(), model: "old-relay/deepseek-v4" };
    const calls: any[] = [];
    const connect = evaluate(initial("connectCodexGateway"), {
      ...gateway, codexConnecting: false, setCodexConnecting: noop, showNotice: noop, publishGatewayPayload: noop, refreshSettings: noop,
      isSuccessStatus: (status: string) => status === "ok", navigate: (page: string) => calls.push(page),
      invoke: async (cmd: string, args: unknown) => { if (cmd === "load_gateway") return payload; calls.push([cmd, args]); return { status: "ok" }; },
    });
    await connect();
    assert.deepEqual(calls, ["gateway"]);
  }
});

test("直连引用与旧版副本不提供重复加入，只有当前聚合可以搬成模型组", async () => {
  const calls: unknown[] = [];
  const link = evaluate(functionSource("useCodexPoolLink"), {
    useGatewayPayload: () => ({ pool: [{ linkedCodexRelay: "new" }, { source: "codex:old" }] }),
    importCandidates: () => [{ source: "aggregate", id: "group" }, { source: "aggregate", id: "deleted" }, { source: "codex", id: "direct" }],
    invoke: async (...args: unknown[]) => { calls.push(args); return { status: "ok" }; }, isSuccessStatus: () => true, publishGatewayPayload: noop,
  })({ showMessage: noop }, ["new", "old", "group", "direct"]);
  assert.deepEqual(["new", "old", "group", "deleted", "direct"].map(link.stateOf), ["pooled", "pooled", "aggregate", null, null]);
  const control = evaluate(functionSource("PoolLinkControl"));
  for (const profileId of ["new", "old", "direct"]) assert.equal(control({ link, profileId }), null);
  await link.addAggregate("group");
  assert.deepEqual(calls, [["import_gateway_providers", { items: [{ source: "aggregate", id: "group" }], skipAgents: [] }]]);
});

test("多开和供应商列表删除共用占用检查：拒绝占用、取消无副作用、确认前说明共享与运行实例", async () => {
  const multi = functionSource("CodexMultiLaunchScreen");
  assert.match(multi, /confirmRemoveRelayProfile\(normalized, profile, actions, "multiLaunch"\)/);
  assert.match(functionSource("SortableRelayProfileCard"), /confirmRemoveRelayProfile\(form, profile, actions, "relay"\)/);
  const relayProfiles = ["mine", "other"].map((id) => ({ ...routes.createRelayProfile(routes.defaultSettings), id, name: id }));
  for (const [activeRelayId, accepted] of [["mine", true], ["other", false], ["other", true]] as const) {
    const events: string[] = [];
    const remove = evaluate(functionSource("confirmRemoveRelayProfile").replace(/^export /, ""), {
      relayProfileDeleteIssue: routes.relayProfileDeleteIssue, removeRelayProfile: routes.removeRelayProfile, runningInstancesForProfile,
      getGatewayState: () => ({ payload: { pool: [{ linkedCodexRelay: "mine" }] } }),
      gatewayProviderDeleteImpact: () => "影响 Codex", appConfirm: (message: string, options: Props) => {
        assert.equal(options.danger, true);
        assert.match(message, /1 个多开实例在运行/);
        assert.match(message, /已共享给本地服务与其他 Agent/);
        assert.match(message, /影响 Codex/);
        events.push("confirm"); return accepted;
      },
    });
    const form = { ...routes.defaultSettings, activeRelayId, relayProfiles };
    const result = await remove(form, relayProfiles[0], {
      multiLaunchInstances: [{ profileId: "mine", running: true }], showMessage: () => events.push("blocked"),
    }, "multiLaunch");
    assert.deepEqual(events, activeRelayId === "mine" ? ["blocked"] : ["confirm"]);
    if (activeRelayId === "other" && accepted) assert.deepEqual(result.relayProfiles.map((p: Props) => p.id), ["other"]);
    else assert.equal(result, null);
    assert.equal(form.relayProfiles.length, 2);
  }
  assert.match(multi, /gatewayManaged \? null : \(\s*<Menu label=/);
  assert.match(multi, /onClick=\{gatewayManaged \? undefined : \(\) => setDetailProfileId\(profile\.id\)\}/);
  assert.match(multi, /disabled=\{normalized\.relayProfiles\.length <= 1\}/);
  assert.match(functionSource("RelayProfileDetail"), /isNew \|\| form\.activeRelayId === CODEX_GATEWAY_RELAY_ID \? null/);
  assert.match(prop("CodexMultiLaunchScreen", "onOpenRelay"), /navigate\("relay"\)/);
});

test("直连供应商编辑使用弹窗，多开和连接列表保留在背景，设置和测试入口可达", () => {
  for (const name of ["RelayScreen", "CodexMultiLaunchScreen"]) {
    const body = component(name).body!;
    const returns = body.statements.filter(ts.isReturnStatement);
    assert.equal(returns.length, 1, name);
    const rendered = tags(returns[0]).map((tag) => tag.tagName.getText());
    for (const item of ["RelayProfileDetail", "PageHeader", "CxSection"]) assert.ok(rendered.includes(item), item);
    assert.ok(!body.statements.slice(body.statements.indexOf(returns[0]) + 1).some((node) => nodes(node, ts.isCallExpression).some((call) => /^use[A-Z]/.test(call.expression.getText()))));
  }
  const detail = component("RelayProfileDetail");
  const portal = nodes(detail, ts.isCallExpression).find((call) => call.expression.getText() === "createPortal");
  assert.equal(portal?.arguments[1].getText(), "document.body");
  assert.ok(tags(detail).some((tag) => tag.tagName.getText() === "ProviderTestDialog"));
  const rendered = tags(portal!).map((tag) => tag.tagName.getText());
  for (const item of ["ProviderPriceFields", "ProviderLimitsFields"]) assert.ok(rendered.includes(item), item);
  const classes = nodes(portal!, ts.isJsxAttribute).filter((attr) => attr.name.getText() === "className" && attr.initializer && ts.isStringLiteral(attr.initializer)).map((attr) => (attr.initializer as ts.StringLiteral).text);
  for (const value of ["gw-modal-backdrop gw-portal", "pf-modal relay-edit-modal", "pf-tabs", "pf-foot relay-edit-modal-foot"]) assert.ok(classes.includes(value), value);
  assert.match(functionSource("RelayProfileEditor"), /<ProviderGatewayProxyFields/);
  assert.doesNotMatch(functionSource("RelayProfileEditor"), /<SavedAuthAccountField/);
  for (const cmd of ["save_gateway_provider_extras", "save_gateway_provider_limits"]) assert.ok(nodes(detail, ts.isStringLiteral).some((node) => node.text === cmd));
});

test("Skills 分组与每行共用管理面板的可见列，独立于侧栏隐藏设置", () => {
  const file = parse(readSource("./SkillsPage.tsx"));
  const page = component("SkillsPage", file);
  const hook = nodes(page, ts.isCallExpression).find((call) => call.expression.getText() === "useAgentColumns");
  assert.ok(hook && ts.isVariableDeclaration(hook.parent));
  assert.deepEqual(hook.arguments.slice(0, 3).map(arg => arg.getText()), ['"skills"', "managementAgents", "connected"]);
  assert.match(hook.parent.name.getText(), /columns: agentColumns/);
  assert.doesNotMatch(page.getText(), /hiddenSidebarAgents|filterVisibleMcpAgents/);
  assert.ok(tags(page).some(tag => tag.tagName.getText() === "AgentColumnScroll"));
  assert.equal(prop("SkillRow", "agentColumns", page), "agentColumns");
  for (const [root, control] of [[page, "GroupAgentSelect"], [component("SkillRowView", file), "AgentToggle"]] as const) {
    const map = nodes(root, ts.isCallExpression).find((call) => call.expression.getText() === "agentColumns.map");
    assert.ok(map && tags(map).some((tag) => tag.tagName.getText() === control), control);
  }
});

test("安装维护保留旧深链分组，额外启动参数收在高级，Linux 允许选择无后缀可执行文件", () => {
  const maintenance = component("MaintenanceScreen");
  const ids = tags(maintenance).filter((node) => node.tagName.getText() === "CxSection").flatMap((node) => node.attributes.properties.filter(ts.isJsxAttribute))
    .filter((attr) => attr.name.getText() === "id" && attr.initializer && ts.isStringLiteral(attr.initializer)).map((attr) => (attr.initializer as ts.StringLiteral).text);
  for (const group of ["check", "startup", "takeover", "manual-launch"]) assert.ok(ids.includes(`codex-settings-${group}`), group);
  assert.match(prop("MaintenanceScreen", "advanced"), /<AgentSettingsScreen/);
  assert.match(maintenance.getText(), /actions\.chooseCodexAppPath\("folder"\)/);
  assert.match(maintenance.getText(), /actions\.clearCodexAppPath\(\)/);
  assert.match(maintenance.getText(), /选择可执行文件/);
  assert.match(entry.getText(), /title: t\("选择可执行文件"\)/);
});

test("服务设置与请求避震由本地服务页共用，直连高级页不重复修改", () => {
  assert.equal(prop("SharedServiceSettings", "form"), "settingsForm");
  assert.equal(prop("RequestRetrySettings", "form"), "settingsForm");
  assert.match(functionSource("SharedServiceSettings"), /helperMaxRequestBodyMib/);
  const retry = functionSource("RequestRetrySettings");
  assert.match(retry, /protocolProxyAutoRetryStatusCodes/);
  assert.match(retry, /protocolProxyAutoRetryTotalWaitSeconds/);
  assert.match(retry, /request_max_retries \/ stream_max_retries/);
  assert.doesNotMatch(functionSource("ProxySettingsScreen"), /helperMaxRequestBodyMib|protocolProxyAutoRetryMaxAttempts/);
  assert.match(prop("RelayScreen", "advanced"), /<ProxySettingsScreen/);
  assert.match(functionSource("RelayEnvironmentScreen"), /checks\.filter\(\(check\) => !check\.passed\)/);
});

test("启动轮询和普通概览共用快照版本，旧读取晚到不覆盖运行态，随后退出提示一次", async () => {
  let last = "";
  let status = "running";
  let release!: (value: unknown) => void;
  const pending = new Promise((resolve) => { release = resolve; });
  let first = true;
  const notices: string[] = [];
  const snapshot = (value: string) => ({ status: "ok", latest_launch: { status: value, started_at_ms: 4 }, runtime_health: null });
  const refreshOverview = evaluate(initial("refreshOverview"), {
    overviewRequestSequence: { current: 0 }, prevLaunchStatusRef: { current: null }, handledTerminalLaunchRef: { current: null },
    run: (fn: Function) => fn(), call: async () => {
      if (status === "read_error") return { status: "failed", latest_launch: null };
      if (!first) return snapshot(status);
      first = false;
      return pending;
    },
    classifyCodexExitNotice, setOverview: (result: Props) => { last = result.latest_launch.status; },
    showNotice: (title: string) => notices.push(title),
  });
  const wait = evaluate(initial("waitForLaunchCompletion"), { refreshOverview, resolveLaunchStatus });
  const stale = refreshOverview(true);
  assert.equal((await wait(4)).latest_launch.status, "running");
  release(snapshot("stopped"));
  assert.equal(await stale, null);
  status = "read_error";
  assert.equal(await refreshOverview(true), null);
  assert.equal(last, "running");
  status = "stopped";
  await refreshOverview(true);
  await refreshOverview(true);
  assert.deepEqual(notices, ["Codex 意外停止"]);
});

test("多开重启等待新代回执，列表超时提示未知并允许刷新，迟到回执失效", async (context) => {
  context.mock.timers.enable({ apis: ["setTimeout", "Date"], now: 100000 });
  const api = gatewayUI();
  const flush = () => new Promise<void>((resolve) => setImmediate(resolve));
  const notices: any[][] = [];
  const worker = { instanceId: "demo", generation: 1, startedAtMs: 10, pid: 91, profileId: "demo", status: "running", running: true };
  let read: () => Promise<unknown> = async () => ({ status: "ok", instances: [worker] });
  const call = async (command: string, args: Props) => {
    if (command === "list_codex_multi_instances") return read();
    if (command === "restart_codex_multi_instance") {
      assert.deepEqual(args.request, { instanceId: "demo", generation: 1, startedAtMs: 10, pid: 91 });
    }
    return { status: "ok", message: "worker 已启动", instanceId: "demo", generation: 2 };
  };
  const hook = api.mount(api.useMultiLaunch, { call, run: (fn: Function) => fn(), showNotice: (...args: any[]) => notices.push(args) });
  const restarting = hook().restartMultiLaunchInstance(worker);
  await flush();
  assert.equal(notices.length, 0);
  const receipt = { instanceId: "demo", status: "failed", generation: 2 };
  read = async () => ({ status: "ok", instances: [{ ...worker, ...receipt, running: false, launchResult: receipt }] });
  context.mock.timers.tick(3000);
  await restarting;
  assert.equal(notices.at(-1)?.[2], "failed");

  let late!: (value: unknown) => void;
  read = () => new Promise((resolve) => { late = resolve; });
  const launching = hook().launchMultiInstance({ id: "demo" });
  await flush();
  context.mock.timers.tick(120000);
  await launching;
  assert.equal(notices.at(-1)?.[2], "warning");
  assert.match(notices.at(-1)?.[1], /状态未知/);
  read = async () => ({ status: "ok", instances: [{ ...worker, generation: 3 }] });
  notices.at(-1)?.[3].run();
  await flush();
  late({ status: "ok", instances: [worker] });
  await flush();
  assert.equal(hook().multiLaunchInstances[0].generation, 3);
});

test("主窗口每次切换语言都更新原生菜单和已打开的托盘，包括切回简中", () => {
  const panel = component("TrayPanel", parse(readSource("./TrayPanel.tsx")));
  const listener = nodes(panel, ts.isCallExpression).find((call) =>
    call.expression.getText() === "listen" && call.arguments[0]?.getText() === "TRAY_LANGUAGE_EVENT");
  const broadcast = nodes(entry, ts.isCallExpression).find((call) =>
    call.expression.getText() === "useEffect" && call.arguments[0]?.getText().includes("update_tray_labels"));
  assert.ok(listener && broadcast);
  assert.equal(broadcast.arguments[1].getText(), "[language]");
  const choices: unknown[][] = [];
  const labels: string[] = [];
  const onLanguage = evaluate(listener.arguments[1].getText(), {
    setLanguage: async (...args: unknown[]) => { choices.push(args); },
  });
  for (const language of ["en", "zh-TW", "zh"]) {
    evaluate(broadcast.arguments[0].getText(), {
      language, TRAY_LANGUAGE_EVENT: "language", t: (key: string) => `${language}-${key}`,
      emit: async (event: string, payload: unknown) => { if (event === "language") onLanguage({ payload }); },
      invoke: async (name: string, args: Props) => { if (name === "update_tray_labels") labels.push(args.quitLabel); },
    })();
  }
  assert.deepEqual(choices, [["en", false], ["zh-TW", false], ["zh", false]]);
  assert.deepEqual(labels, ["en-退出程序", "zh-TW-退出程序", "zh-退出程序"]);
});

test("托盘退出先核对最新服务和请求，读取失败或活跃时需要二次确认", async () => {
  const panel = component("TrayPanel", parse(readSource("./TrayPanel.tsx")));
  const reads: Array<(value: unknown) => void> = [];
  const actions: string[] = [];
  const gatewaySequence = { current: 0 };
  let latest: boolean | undefined;
  let confirm = false;
  let active = false;
  const gateway = (helperRunning: boolean) => ({ status: "ok", gateway: {}, pool: [], helperRunning });
  const loadGateway = evaluate(initial("loadGateway", panel), {
    gatewaySequence, setPayload: (data: Props) => { latest = data.helperRunning; },
    invoke: () => new Promise((resolve) => reads.push(resolve)),
  });
  const loadLogs = evaluate(initial("loadLogs", panel), {
    logsSequence: { current: 0 }, setLogs: noop,
    invoke: async () => ({ status: "ok", entries: active ? [{ state: "running" }] : [] }),
  });
  const quit = evaluate(initial("requestQuit", panel), {
    gatewaySequence, checkingQuitRef: { current: false }, setCheckingQuit: noop, setFlash: noop,
    setConfirmingQuit: (next: boolean) => { confirm = next; }, loadGateway, loadLogs,
    window: { setTimeout, clearTimeout }, action: (name: string) => actions.push(name),
  });
  const previous = loadGateway();
  const first = quit();
  await quit();
  assert.equal(reads.length, 2);
  assert.deepEqual(actions, []);
  reads[1](gateway(true));
  await first;
  reads[0](gateway(false));
  await previous;
  assert.equal(latest, true);
  assert.equal(confirm, true);
  for (const status of ["failed", "active", "idle"]) {
    active = status === "active";
    confirm = false;
    const pending = quit();
    reads.at(-1)!({ ...gateway(false), status: status === "failed" ? "failed" : "ok" });
    await pending;
    assert.equal(confirm, status !== "idle");
    assert.deepEqual(actions, status === "idle" ? ["quit"] : []);
  }
});

test("今日用量首读失败可重试，后续刷新失败保留上次成功的时间和用量", async () => {
  const responses = [{ status: "failed", message: "数据库忙" }, { status: "ok", totals: { calls: 11 } }];
  const api = gatewayUI(async (command, args) => {
    assert.equal(command, "load_gateway_usage");
    assert.deepEqual(args, { range: "today" });
    if (!responses.length) throw new Error("读取中断");
    return responses.shift();
  });
  const usage = api.mount(api.useTodayUsage);
  assert.equal(usage().loading, true);
  await usage().retry();
  assert.equal(usage().error, "数据库忙");
  assert.equal(usage().loading, false);
  assert.equal(usage().updatedAt, null);
  await Promise.all([usage().retry(), usage().retry()]);
  const updated = usage();
  assert.equal(updated.error, "");
  assert.ok(updated.updatedAt);
  await updated.retry();
  assert.match(usage().error, /读取中断/);
  assert.equal(usage().summary.totals.calls, 11);
  assert.equal(usage().updatedAt, updated.updatedAt);
});

test("首页先状态与概览、后赞助；置顶去重、排除过期、其余赞助商全部可点", () => {
  const ui = gatewayUI();
  const opened: string[] = [];
  const nav: unknown[] = [];
  const ad = (title: string) => ({ type: "sponsor", title, url: `https://example.test/${title}`, highlights: [] });
  const expired = { ...ad("expired"), expires_at: "2000-01-01" };
  const ads = [ad("top/?from=list"), expired, { ...ad("regular"), type: "other" }, ...["a", "b", "c", "d"].map(ad)];
  const render = (topAds: Props[]) => ui.mount(ui.HomeScreen, { tools, ads: { topAds, ads }, onOpenAgent: (...args: any[]) => nav.push(args),
    actions: { openExternalUrl: (url: string) => opened.push(url) } })();
  const tree = render([ad("top"), expired]);
  assert.deepEqual(views(tree.props.children).filter(({ props }) => ["状态", "今日", "精选推荐", "更多赞助商"].includes(props.title)).map(({ props }) => props.title), ["状态", "今日", "精选推荐", "更多赞助商"]);
  assert.match(words(find(tree, (p) => p.title === "精选推荐").props.aside), /赞助商推荐/);
  assert.equal(byClass(tree, "home-agent-card").length, 2);
  assert.equal(byClass(tree, "home-heroes")[0].props["data-single"], true);
  assert.equal(byClass(render([ad("x"), ad("y")]), "home-heroes")[0].props.style["--hero-cols"], 2);
  assert.equal(byClass(render([]), "home-hero").length, 0);
  for (const link of [...byClass(tree, "home-hero"), ...byClass(tree, "home-sponsor")]) {
    assert.equal(link.type, "div");
    assert.equal(link.props.role, "link");
    link.props.onClick();
  }
  assert.deepEqual(opened, ["top", "a", "b", "c", "d"].map((name) => ad(name).url));
  const links = byClass(tree, "home-agent-link");
  for (const label of ["连接与供应商", "万物皆拓展"]) links.find((node) => words(node).startsWith(label))!.props.onClick();
  assert.deepEqual(nav, [["codex", "relay"], ["codex", "userScripts"]]);
  assert.ok(links.some((node) => words(node).includes("未接入")));
  assert.equal(prop("HomeScreen", "ads"), "ads");
  assert.equal(mounts.filter((tag) => tag.attributes.properties.some((attr) => ts.isJsxAttribute(attr) && attr.name.getText() === "ads")).length, 1);
  assert.match(entry.getText(), /route === "home" \? \(\s*<HomeScreen/);
});

test("齿轮打开通用；深链到日志或诊断只选中对应分类，其他页面不读日志", () => {
  const { render, calls, api } = sidebar();
  action(render("home"), "设置").onClick();
  assert.deepEqual(calls, [["settings", ["app-settings-general"]]]);
  const sectionsFor = evaluate(functionSource("settingsSectionsFor").replace(/^export /, ""), { settingsNavEntries: api.settingsNavEntries });
  const ids = ["general", "config", "proxy", "doctor", "update", "logs", "diagnostics", "about"].map((id) => `app-settings-${id}`);
  const sections = api.settingsNavEntries(true).flatMap((item: Props) => item.sections ?? []);
  assert.deepEqual(sections.sort(), ids.sort());
  const anchors = [component("GlobalSettingsScreen"), component("AboutScreen"), parse(readSource("./ConfigDoctorPanel.tsx"))].flatMap((file) => nodes(file, ts.isJsxAttribute))
    .filter((attr) => attr.name.getText() === "id" && attr.initializer && ts.isStringLiteral(attr.initializer)).map((attr) => (attr.initializer as ts.StringLiteral).text);
  for (const id of ids) {
    assert.equal(anchors.filter((name) => name === id).length, 1, id);
    const settingsSections = sectionsFor(id);
    const log = ["app-settings-logs", "app-settings-diagnostics"].includes(id);
    const page = render("settings", { settingsSections });
    assert.equal(views(page).filter(({ props }) => props["aria-current"] === "page").length, 1);
    assert.equal(evaluate(initial("settingsLogsShown"), { route: "settings", settingsSections }), log);
    assert.equal(evaluate(initial("settingsLogsShown"), { route: "home", settingsSections }), false);
  }
  for (const screen of ["GlobalSettingsScreen", "AboutScreen"]) assert.equal(prop(screen, "sections"), "settingsSections");
  assert.match(entry.getText(), /if \(!settingsLogsShown\) return;\s*void refreshLogs\(true\);\s*void refreshDiagnostics\("silent"\)/);
  assert.match(functionSource("AboutScreen"), /shown\("app-settings-logs"\) \? <div[^>]+id="app-settings-logs"/);
  assert.match(functionSource("GlobalSettingsScreen"), /shown\("app-settings-doctor"\) \? <ConfigDoctorPanel/);
});

test("设置搜索按界面上的设置项名称跳转，并把命中项交给目标页定位", () => {
  const { render, calls } = sidebar();
  const page = () => render("settings", { settingsSections: ["app-settings-general"] });
  const search = () => find(page(), p => p.placeholder === "搜索设置").props;
  search().onQuery("缩放");
  assert.equal(words(find(page(), p => p["data-settings-entry"] === "general")), "通用 · 管理器缩放");
  search().onEnter();
  search().onQuery("Debug 端口");
  find(page(), p => p["data-settings-entry"] === "codex").props.onClick();
  assert.deepEqual(calls, [["settings", ["app-settings-general"], "管理器缩放"], ["agentSettings", undefined, "Debug 端口"]]);
});

test("设置里重开引导重置进度，回到主导航后再导览；向导与更新提示互斥", () => {
  assert.equal(prop("OnboardingSetup", "cardSlot"), "setupSlot");
  assert.equal(prop("AppSidebar", "setupSlotRef"), "setSetupSlot");
  assert.match(entry.getText(), /setupOpen && !setupChecking \? \(\s*<OnboardingSetup/);
  assert.match(entry.getText(), /tourOpen && !wizardOpen \? [^\n]*<OnboardingTour/);
  assert.match(entry.getText(), /updatePrompt && !wizardOpen && !tourOpen/);
  assert.match(entry.getText(), /resolveSetupAutoOpen\(async \(\) => \(await settingsLoad\)\?\.managerAgentFocus\)/);
  assert.match(entry.getText(), /markSetupSeen\(\);\s*setSetupOpen\(true\);\s*setWizardOpen\(true\)/);
  const events: unknown[] = [];
  for (const event of ["onOpenSetup", "onOpenTour"]) {
    const callback = evaluate(prop("GlobalSettingsScreen", event), {
      safeReturnRoute: routes.safeReturnRoute, lastMainRoute: { current: "relay" }, hiddenSidebarAgents: ["codex"],
      navigate: (route: string) => events.push(route), setSetupRun: (next: Function) => events.push(next(1)),
      setSetupOpen: (open: boolean) => events.push(["setup", open]), setWizardOpen: (open: boolean) => events.push(["wizard", open]),
      setTourOpen: (open: boolean) => events.push(["tour", open]),
    });
    callback();
  }
  assert.deepEqual(events, [2, ["setup", true], ["wizard", true], "home", "home", ["tour", true]]);
});

test("更新弹窗和设置均要求完整的本机安装包信息", () => {
  const opened: string[] = [];
  const dialog = evaluate(functionSource("UpdateDialog").replace(/^export /, ""), {
    Button: "button", Toolbar: "toolbar", Download: "download", ReleaseNotes: "notes", TaskProgressBox: "progress",
    hasUpdateAsset,
  });
  const show = (overrides: Props) => dialog({
    update: { currentVersion: "1", latestVersion: "2", assetName: "app.rpm", assetUrl: "https://example.test/app.rpm", ...overrides },
    progress: { active: false }, onUpdate: noop, onOpenUrl: (url: string) => opened.push(url),
  });
  assert.equal(action(show({}), "立即更新").disabled, false);
  const portableReleaseUrl = "https://github.com/BigPizzaV3/CodexPlusPlus/releases/tag/v2.9.20";
  const portable = show({ portableReleaseUrl });
  assert.match(words(portable), /ZIP.*解压覆盖/);
  assert.doesNotMatch(words(portable), /立即更新|暂未提供/);
  action(portable, "前往发布页").onClick();
  assert.deepEqual(opened, [portableReleaseUrl]);
  for (const fields of [{ assetName: null }, { assetUrl: null }, { assetName: " " }, { assetUrl: " " }]) {
    const missing = show(fields);
    assert.match(words(missing), /暂未提供适用于当前系统的安装包/);
    assert.equal(action(missing, "立即更新").disabled, true);
  }
});

test("只有新版本显示安装包和可展开说明，已下载的更新可直接安装", () => {
  const opened: string[] = [];
  const about = evaluate(functionSource("AboutScreen").replace(/^export /, ""), {
    CxSection: "section", CxCard: "article", CxRow: "row", CxBadge: "badge", Switch: "switch", TaskProgressBox: "progress",
    AppSelect: "select", Input: "input", APP_LOGO_URL: "test", RefreshCw: "refresh", Download: "download", ReleaseNotes: "notes",
    hasUpdateAsset,
  });
  const render = (updateAvailable: boolean, downloaded = false, overrides: Props = {}) => about({
    actions: { openExternalUrl: (url: string) => opened.push(url) },
    sections: ["app-settings-update"], form: {}, updateInstallProgress: { active: false }, updateSettingsPending: false,
    update: { updateAvailable, downloaded, latestVersion: "2", assetName: "app.zip", assetUrl: "https://example.test/app.zip", releaseSummary: "changes", ...overrides },
  });
  const current = render(false, true);
  const detail = (tree: any) => words(find(tree, (p) => p.title?.startsWith("Codex++ ")).props.detail);
  assert.equal(detail(current), "已是最新版本");
  assert.equal(byClass(current, "app-update-notes").length, 0);
  for (const downloaded of [true, false]) {
    const next = render(true, downloaded);
    assert.match(detail(next), /app\.zip/);
    assert.equal(byClass(next, "app-update-notes")[0].type, "details");
    assert.equal(action(next, downloaded ? "安装" : "下载并安装").disabled, false);
    assert.ok(find(next, (p) => p.label === "有可用更新时自动下载"));
  }
  for (const overrides of [{ assetName: null }, { assetUrl: null }, { assetUrl: " " }]) {
    const missing = render(true, true, overrides);
    assert.match(detail(missing), /暂未提供适用于当前系统的安装包/);
    assert.equal(action(missing, "下载并安装").disabled, true);
    assert.equal(action(missing, "检查更新").disabled, false);
  }
  assert.match(detail(render(true, true, { autoRestart: true })), /自动重启/);
  assert.match(detail(render(true, true, { autoRestart: false })), /重新打开 Codex\+\+/);
  assert.doesNotMatch(detail(render(true, true)), /自动重启/);
  const portableReleaseUrl = "https://github.com/BigPizzaV3/CodexPlusPlus/releases/tag/v2.9.20";
  const portable = render(true, true, { portableReleaseUrl });
  assert.match(detail(portable), /ZIP.*解压覆盖/);
  assert.doesNotMatch(words(portable), /下载并安装|已下载/);
  assert.ok(!views(portable).some(({ props }) => props.label === "有可用更新时自动下载"));
  action(portable, "前往发布页").onClick();
  assert.deepEqual(opened, [portableReleaseUrl]);
});

test("Computer Use 接入分组：没有已接入项时自动展开；接入与移除只操作选中的客户端", () => {
  const page = parse(readSource("./ComputerUsePage.tsx"));
  const mac = component("ComputerUseMacPage", page);
  for (const [count, open, expected] of [[0, null, true], [1, null, false], [0, false, false], [1, true, true]] as const) {
    assert.equal(evaluate(initial("othersShown", mac), { connectedClients: Array(count), othersOpen: open }), expected);
  }
  const calls: unknown[] = [];
  const client = evaluate(initial("renderClient", mac), { Switch: "switch", CxRow: "row", CxBadge: "badge", AgentGlyph: "icon", cuAgentIcon: { claude: "claude" },
    busy: null, backups: {}, status: {}, locked: false, found: true, installable: evaluate(initial("installable", page)),
    stateLabel: t, elidePath: t, mutateTarget: (...args: unknown[]) => calls.push(args) });
  const row = (state: string) => client({ id: "test", kind: "claude", label: "Claude", configPath: "/test/config",
    target: { state, registered: state === "registered" } });
  assert.equal(row("registered").props.icon.props.agent, "claude");
  assert.equal(row("registered").props.detail.props.title, "/test/config");
  for (const state of ["registered", "missing"]) {
    const toggle = find(row(state), p => p.onToggle).props;
    assert.equal(toggle.disabled, false);
    assert.equal(toggle.on, state === "registered");
    toggle.onToggle();
  }
  assert.deepEqual(calls, [["test", "uninstall"], ["test", "install"]]);
  assert.ok(!views(row("unsupported")).some(({ type }) => type === "switch"));
  assert.match(mac.getText(), /count=\{connectedClients\.length\} title=\{t\("已接入"\)\}/);
  assert.match(mac.getText(), /otherClients\.map\(renderClient\)\}\s*\{renderCustomAdd\(\)/);
  assert.match(mac.getText(), /className="tp-tabs cu-tabs" role="tablist"/);
});

test("全部会话保留后端命中，部分失败仍可翻页，重新进入或重试会从头拉取", async (context) => {
  context.mock.timers.enable({ apis: ["setTimeout"] });
  const reads: Props[] = [];
  const effects: Function[] = [];
  const flush = () => new Promise<void>((resolve) => setImmediate(resolve));
  const api = gatewayUI(async (command, args) => {
    if (command === "list_agent_sessions") {
      assert.ok(args.agent === "claude" || args.agent === "opencode");
      return { status: "ok", sessions: [] };
    }
    assert.equal(command, "list_local_sessions");
    const { request } = args;
    if (!request.query) return { status: "ok", sessions: [] };
    reads.push(request);
    const partial = !request.offset && reads.length < 4;
    const title = request.offset ? "后续命中" : "只在供应商名命中";
    return { status: partial ? "failed" : "ok", message: partial ? "旧库损坏" : "",
      sessions: [{ id: title, title, cwd: "/demo" }], limit: 100, hasMore: !request.offset, totalCount: 101 };
  }, { useEffect: (effect) => { effects.push(effect); } });
  const render = () => api.mount(api.SessionsView, { agent: "all", notify: noop });
  let view = render();
  find(view(), (p) => !!p.onQuery).props.onQuery("provider-X");
  effects.length = 0;
  view();
  const cleanup = effects.splice(0).map((effect) => effect());
  context.mock.timers.tick(300);
  await flush();
  assert.equal(find(view(), (p) => !!p.onCopy).props.title, "只在供应商名命中");
  assert.match(find(view(), (p) => p.tone === "warn").props.detail, /旧库损坏/);
  action(view(), "加载更多 · 已显示 1 / 101").onClick();
  await flush();
  assert.equal(views(view()).filter(({ props }) => props.onCopy).length, 2);
  assert.match(find(view(), (p) => p.tone === "warn").props.detail, /旧库损坏/);
  cleanup.forEach((fn) => fn?.());
  effects.length = 0;
  view = render();
  view();
  effects.splice(0).forEach((effect) => effect());
  context.mock.timers.tick(300);
  await flush();
  action(view(), "重试").onClick();
  await flush();
  assert.equal(views(view()).some(({ props }) => props.role === "alert"), false);
  assert.deepEqual(reads.map((r) => r.offset), [0, 100, 0, 0]);
  assert.ok(reads.every((r) => r.query === "provider-X" && r.archived === null && r.sourceGroupKey === null));
});

test("会话写入刷新两个页签，迟到的旧查询不能恢复已删除的记录", async () => {
  const effects: Function[] = [];
  let finish!: (page: unknown) => void;
  let reads = 0;
  const page = (title: string) => ({ status: "ok", sessions: [{ id: title, title, cwd: "/demo" }], offset: 0, limit: 50 });
  const api = gatewayUI(async (command) => {
    if (command === "list_agent_sessions") return { status: "ok", sessions: [] };
    if (++reads === 1) return new Promise((resolve) => { finish = resolve; });
    return page("写入后");
  }, { useEffect: (effect) => { effects.push(effect); } });
  const management = api.mount(api.useSessionManagement, { call: async () => page("管理页新快照"), sessionsVisible: true });
  const all = api.mount(api.SessionsView, { agent: "all", notify: noop });
  const actions = management();
  all();
  effects.splice(0).forEach((effect) => effect());
  await actions.refreshChangedSessions();
  finish(page("已删除"));
  await new Promise<void>((resolve) => setImmediate(resolve));
  assert.equal(reads, 2);
  assert.equal(find(all(), (p) => !!p.onCopy).props.title, "写入后");
  assert.equal(management().localSessions.sessions[0].title, "管理页新快照");
  assert.equal(prop("SessionsView", "reloadCodex"), "refreshChangedSessions");
  const refresh = evaluate(prop("ProjectSessionPage", "onRefresh"), {
    refreshChangedSessions: () => "全部",
    actions: { refreshLocalSessions: () => "本页" },
  });
  assert.equal(refresh(), "全部"); // 手动刷新、撤销自动清理
  assert.equal(refresh(50), "本页");
  assert.equal(refresh(0, { query: "test" }), "本页");
});

test("OpenCode 会话在单独页签和全部中均能复制恢复命令，保留只读边界", async () => {
  const fixture = { agent: "opencode", id: "ses_abc", title: "OpenCode test", cwd: "/demo/project one", archived: true, path: "/data/opencode.db" };
  for (const agent of ["opencode", "all"]) {
    const effects: Function[] = [];
    const clipboard: string[] = [];
    const api = gatewayUI(async (command, args) => {
      if (command === "list_agent_sessions" && args.agent === "opencode") {
        assert.deepEqual(args, { agent: "opencode", offset: 0, limit: 100, query: "" });
        return { status: "ok", sessions: [fixture], totalCount: 1 };
      }
      return { status: "ok", sessions: [] };
    }, {
      useEffect: (effect) => { effects.push(effect); },
      writeClipboard: async (text) => { clipboard.push(text); },
    });
    const view = api.mount(api.SessionsView, { agent, notify: noop });
    view();
    const cleanup = effects.splice(0).map((effect) => effect());
    await new Promise<void>((resolve) => setImmediate(resolve));
    const row = find(view(), (props) => !!props.onCopy).props;
    assert.equal(row.title, fixture.title);
    assert.match(row.tooltip, /^OpenCode · /);
    assert.match(words(row.badges), /只读/);
    assert.equal(row.onDelete, undefined);
    row.onCopy();
    await new Promise<void>((resolve) => setImmediate(resolve));
    assert.deepEqual(clipboard, ["cd -- '/demo/project one' && opencode --session ses_abc"]);
    cleanup.forEach((fn) => fn?.());
  }
  assert.equal(sessionResumeCommand("opencode", "ses_abc", "D:/demo's", true),
    "if (Set-Location -LiteralPath 'D:/demo''s' -PassThru) { opencode --session ses_abc }");
  assert.equal(sessionResumeCommand("opencode", "ses_abc", "", false), "opencode --session ses_abc");
});

test("会话删除先危险确认，Desktop 提醒退出，按 Agent 使用正确的删除命令和恢复标识", async () => {
  const file = parse(readSource("./AgentSessions.tsx"));
  const screen = component("SessionsView", file);
  const calls: unknown[] = [];
  const copyCommand = evaluate(initial("copyCommand", screen), { sessionResumeCommand, copy: (...args: unknown[]) => { calls.push(args); return true; } });
  const desktop = { id: "desktop-id", agent: "claude", title: "test", surface: "desktop", resumeId: "cli-id" };
  await copyCommand(desktop);
  assert.deepEqual(calls.pop(), ["claude:desktop-id", "claude --resume cli-id"]);
  const dbPath = "/fixture/state_5.sqlite";
  for (const session of [desktop, { ...desktop, agent: "codex", surface: "cli", dbPath }, { ...desktop, agent: "grok", surface: "cli" }]) {
    for (const accepted of [false, true]) {
      const remove = evaluate(initial("remove", screen), { agentName: gateway.agentName,
        appConfirm: (message: string, options: Props) => {
          assert.equal(options.danger, true);
          if (session.surface === "desktop") assert.match(message, /需要先退出 Claude Desktop/);
          return accepted;
        },
        invoke: async (...args: unknown[]) => { calls.push(args); return { status: "ok" }; },
        sessionDeleteSucceeded,
        setDeleting: noop, sessionUndo, reloadCodex: noop, notify: noop, forget: (id: string) => calls.push(id),
      });
      await remove(session);
      const deletion = session.agent === "codex" ? ["delete_local_session", { request: { sessionId: session.id, title: session.title, dbPath } }] : ["delete_agent_session", { agent: session.agent, id: session.id }];
      assert.deepEqual(calls.splice(0), accepted ? [deletion, `${session.agent}:${session.id}`] : []);
    }
  }
  assert.match(screen.getText(), /session\.surface === "desktop" \? <CxBadge[^\n]*>Desktop</);
  assert.match(screen.getText(), /session\.archived \? <CxBadge>\{t\("已归档"\)/);
  assert.doesNotMatch(screen.getText(), /resume_agent_session/);
  const commands = readSource("../src-tauri/src/gateway_commands.rs");
  assert.match(commands, /sessions::claude_session_page\(/);
  assert.match(commands, /"claude" if desktop => \{\s*if codex_plus_core::computer_use::claude_desktop_running\(\)/);
});

test("全部页拒绝只读或缺失来源的删除，部分删除与撤销失败保留备份令牌", async () => {
  const file = parse(readSource("./AgentSessions.tsx"));
  const screen = component("SessionsView", file);
  const session = { agent: "codex", id: "one", title: "第一份", dbPath: "/fixture/state_5.sqlite" };
  const calls: unknown[] = [];
  const actions = {
    sessionUndo, notify: noop, setDeleting: noop,
    sessionDeleteSucceeded,
    appConfirm: () => { calls.push("confirm"); return true; },
    reloadCodex: () => calls.push("reload"),
  };
  const remove = evaluate(initial("remove", screen), {
    ...actions,
    invoke: (command: string) => {
      calls.push(command);
      return { status: "partial", message: "另一份仍在使用", undo_token: "  fixture  " };
    },
  });
  await remove({ ...session, readOnly: true });
  await remove({ ...session, agent: "opencode" });
  await remove({ ...session, dbPath: "" });
  assert.equal(calls.length, 0);
  await remove(session);
  assert.deepEqual(calls.splice(0), ["confirm", "delete_local_session", "reload"]);
  assert.equal(sessionUndo.current()?.warning, "另一份仍在使用");
  sessionUndo.remember("第二份", "second");
  sessionUndo.dismiss("second");
  for (const status of ["failed", "rejected", "undone"]) {
    const undo = sessionUndo.current();
    assert.equal(undo?.token, "fixture");
    assert.equal(undo?.restoring, false);
    const undoDelete = evaluate(initial("undoDelete", screen), {
      ...actions, undo,
      invoke: async (command: string, args: unknown) => {
        calls.push([command, args]);
        if (status === "rejected") throw new Error("IPC");
        return { status, message: status };
      },
    });
    await Promise.all([undoDelete(), undoDelete()]);
    assert.deepEqual(calls.splice(0), [["undo_delete_local_sessions", { token: "fixture" }], "reload"]);
  }
  assert.equal(sessionUndo.current(), undefined);
});

test("Codex 隐藏窗口不查进程，明确的运行状态变化才刷新总览", async () => {
  for (const [visible, running, refresh] of [[false, false, false], [true, true, false], [true, null, false], [true, false, true]] as const) {
    const calls: string[] = [];
    const probe = evaluate(initial("probe"), { disposed: false, isWindowVisible: () => visible, codexAppRunning: true,
      invoke: async (command: string) => { calls.push(command); return running; }, schedule: noop, refreshOverview: () => calls.push("refresh") });
    probe();
    await Promise.resolve();
    assert.deepEqual(calls, visible ? ["codex_app_running", ...(refresh ? ["refresh"] : [])] : []);
  }
});

test("侧栏只有桌面 Agent 能启停，Claude 残留本地进程可停止，补丁模式转到增强页", async () => {
  const { render, calls } = sidebar("Macintosh", "copy");
  const run = (status: Props) => {
    const claudeRunStatus = { supported: true, ...status };
    const claudeAttached = evaluate(initial("claudeAttached"), { claudeRunStatus });
    const claudeRun = evaluate(initial("claudeRun"), { claudeAttached, claudeRunStatus, claudeLocalRunBusy: false, claudeLocalRunAction: (action: string) => calls.push(action) });
    const buttons = byClass(render("relay", { claudeRun }), "cx-side-run");
    assert.equal(buttons.length, 2);
    return buttons[1].props;
  };
  const blocked = run({ claudeRunning: true });
  assert.equal(blocked.disabled, true);
  assert.match(blocked.title, /先完全退出/);
  run({}).onClick();
  run({ localProcess: true }).onClick();
  await new Promise<void>((resolve) => setImmediate(resolve));
  const patch = run({});
  assert.equal(patch["aria-label"], "启动补丁版");
  patch.onClick();
  run({ running: true }).onClick();
  assert.deepEqual(calls, ["launch", "stop", ["claude-desktop", "claude"], "stop"]);
  assert.equal(prop("AppSidebar", "claudeRun"), "claudeRun");
  assert.match(initial("refreshClaudeLocalRun"), /"claude_local_status"/);
  assert.match(initial("claudeLocalRunAction"), /"claude_local_action", \{ action \}/);
  assert.doesNotMatch(initial("refreshClaudeLocalRun"), /setTimeout|setInterval/);
  const memo: Props = {};
  const onStatus = evaluate(prop("ClaudeLocalizationScreen", "onLocalStatus"), { claudeLocalMemo: memo, setClaudeLocalRun: (update: Function) => calls.push(update(null)), sameClaudeRunState: () => false });
  onStatus({ running: true });
  assert.deepEqual(calls.at(-1), { running: true });
  assert.deepEqual(memo.status, calls.at(-1));
});

test("Claude Code 和 Desktop 的订阅券数只在管理按钮显示，点击打开该账号", () => {
  for (const agent of ["claude", "claude-desktop"]) {
    const ui = gatewayUI();
    const account = poolEntry("subscription", {
      account: "chatgpt", resetCredits: { applicableAvailableCount: 2, credits: [], observedAtMs: Date.now() },
    });
    ui.publishGatewayPayload({ ...gatewayData(account), agents: [{ agent, enabled: true }] });
    const screen = ui.mount(ui.ClaudeProviders, { agent, notify: noop });
    const { items, renderRow } = find(screen(), p => p.renderRow).props;
    const row = renderRow(items[0]);
    assert.ok(find(row, p => p.aside).props.aside.props.separateVoucher);
    action(row, "重置券2").onClick();
    assert.deepEqual(find(screen(), p => p.dialog).props.dialog, { kind: "edit", id: account.id, scope: "full" });
  }
});

test("Claude 聚合列表在标题行放默认模型，开关只修改当前 Agent", async () => {
  for (const agent of ["claude", "claude-desktop"]) {
    const calls: unknown[] = [];
    const ui = gatewayUI(async (command, args) => { calls.push([command, args]); return { status: "ok" }; });
    ui.publishGatewayPayload({ ...gatewayData(poolEntry("mine", { protocol: "anthropicMessages" })), agents: [{ agent, enabled: true }] });
    const screen = ui.mount(ui.ClaudeProviders, { agent, notify: noop });
    const tree = screen();
    assert.equal(action(tree, "导入").className, "cx-secondary");
    assert.equal(action(tree, "添加供应商").className, "cx-primary");
    const section = byClass(tree, "claude-providers")[0].props;
    assert.equal(section.count, 1);
    const controls = views(section.aside).filter(({ props }) => props.onDirect || props.agentId);
    assert.equal(controls.at(-1)?.props.agentId, agent);
    assert.deepEqual(controls.at(-1)?.props.hiddenProviders, []);
    if (agent === "claude") {
      controls[0].props.onDirect();
      assert.ok(!views(screen()).some(({ props }) => props.agentId === agent));
    }
    const { items, renderRow } = find(tree, (p) => p.renderRow).props;
    find(renderRow(items[0]), (p) => p.onToggle && p.label?.includes("mine")).props.onToggle();
    await Promise.resolve();
    assert.deepEqual(calls, [["set_gateway_pool_member", { agents: [agent], id: "mine", used: false }]]);
  }
  assert.match(readSource("./ClaudeProviders.tsx"), /onClick=\{\(\) => void useGroup\(group\.id\)\}/);
  assert.match(functionSource("RelayScreen"), /<CodexModelGroupsSection/);
});

test("Claude 与 Codex 供应商页校验与切回聚合按当前 Agent 路由组视角执行", async () => {
  const scopedPayload = (overrides: Record<string, unknown> = {}) => {
    const base = gatewayData(poolEntry("p1", { protocol: "anthropicMessages", models: ["claude-sonnet-4", "gpt-5.4"] }));
    return {
      ...base,
      groups: [],
      agentGroups: [
        { agent: "claude", groups: [{ id: "cc-only", name: "CC 专属组", mode: "failover", disabled: false, members: [{ model: "claude-sonnet-4", weight: 1 }] }] },
        { agent: "claude-desktop", groups: [{ id: "cd-only", name: "CD 专属组", mode: "failover", disabled: false, members: [{ model: "claude-sonnet-4", weight: 1 }] }] },
        { agent: "codex", groups: [{ id: "codex-only", name: "Codex 专属组", mode: "failover", disabled: false, members: [{ model: "gpt-5.4", weight: 1 }] }] },
      ],
      gateway: {
        ...base.gateway,
        bindings: {
          ...base.gateway.bindings,
          claude: { ...gateway.blankBinding(), enabled: true, model: "claude-sonnet-4" },
          "claude-desktop": { ...gateway.blankBinding(), enabled: true, model: "claude-sonnet-4" },
          codex: { ...gateway.blankBinding(), enabled: true, model: "gpt-5.4" },
        },
        ...(overrides.gateway as Record<string, unknown> | undefined),
      },
      agents: [
        { agent: "claude", enabled: true },
        { agent: "claude-desktop", enabled: true },
        { agent: "codex", enabled: true, defaultModel: "gpt-5.4" },
      ],
      ...overrides,
    };
  };

  const results: Record<string, { warnings: unknown[][]; savedModels: unknown[] }> = {};
  const summarize = (calls: Array<[string, Record<string, unknown>]>) =>
    calls.map(([command, args]) => [command, args.agent, (args.binding as { model?: string } | undefined)?.model, args.reconnect ?? null]);

  // (1) ClaudeProviders.useGroup（claude 与 claude-desktop）
  for (const [agent, label] of [
    ["claude", "设为 Claude Code 的默认模型"],
    ["claude-desktop", "设为 Claude Desktop 的默认模型"],
  ] as const) {
    const calls: Array<[string, Record<string, unknown>]> = [];
    const notices: unknown[][] = [];
    const ui = gatewayUI(async (command, args) => { calls.push([command, args]); return { status: "ok", message: "已保存" }; });
    ui.publishGatewayPayload(scopedPayload());
    const screen = ui.mount(ui.ClaudeProviders, { agent, notify: async (...args: unknown[]) => { notices.push(args); } });
    action(screen(), label).onClick();
    await new Promise<void>((resolve) => setImmediate(resolve));
    results[`useGroup:${agent}`] = { warnings: notices.filter(([, , tone]) => tone === "warning"), savedModels: summarize(calls) };
  }

  // (2) ClaudeProviders.connectCodeAggregate：点「聚合」只换视图不连接，点「切换到聚合」才接入并保留 Agent 专属模型组
  {
    const calls: Array<[string, Record<string, unknown>]> = [];
    const notices: unknown[][] = [];
    const ui = gatewayUI(async (command, args) => { calls.push([command, args]); return { status: "ok", message: "已保存" }; });
    const base = scopedPayload();
    ui.publishGatewayPayload({
      ...base,
      gateway: {
        ...base.gateway,
        bindings: {
          ...base.gateway.bindings,
          claude: { ...gateway.blankBinding(), enabled: false, model: "group/cc-only" },
        },
      },
      agents: [
        { agent: "claude", enabled: false },
        { agent: "claude-desktop", enabled: true },
        { agent: "codex", enabled: true, defaultModel: "gpt-5.4" },
      ],
    });
    const screen = ui.mount(ui.ClaudeProviders, { agent: "claude", notify: async (...args: unknown[]) => { notices.push(args); } });
    const switchNode = find(screen(), (p) => typeof p.onAggregate === "function");
    switchNode.props.onAggregate();
    await new Promise<void>((resolve) => setImmediate(resolve));
    assert.deepEqual(calls, [], "点顶部「聚合」只切换视图，不立即接入本地服务");
    assert.ok(!views(screen()).some(({ props }) => props.agentId === "claude"), "未真正切到聚合时不展示默认模型下拉");
    action(screen(), "切换到聚合").onClick();
    await new Promise<void>((resolve) => setImmediate(resolve));
    results.connectCodeAggregate = { warnings: notices.filter(([, , tone]) => tone === "warning"), savedModels: summarize(calls) };
  }

  // (3) CodexModelGroupsSection.useGroup
  {
    const calls: Array<[string, Record<string, unknown>]> = [];
    const notices: unknown[][] = [];
    const ui = gatewayUI();
    const payload = scopedPayload();
    const section = ui.mount(ui.CodexModelGroupsSection, {
      payload,
      busy: null,
      run: async (_key: string, command: string, args: Record<string, unknown>) => { calls.push([command, args]); },
      notify: async (...args: unknown[]) => { notices.push(args); },
    });
    action(section(), "设为 Codex 默认模型").onClick();
    await new Promise<void>((resolve) => setImmediate(resolve));
    results["useGroup:codex"] = { warnings: notices.filter(([, , tone]) => tone === "warning"), savedModels: summarize(calls) };
  }

  assert.deepEqual(results, {
    "useGroup:claude": {
      warnings: [],
      savedModels: [["save_gateway_binding", "claude", "group/cc-only", null]],
    },
    "useGroup:claude-desktop": {
      warnings: [],
      savedModels: [["save_gateway_binding", "claude-desktop", "group/cd-only", null]],
    },
    connectCodeAggregate: {
      warnings: [],
      savedModels: [["save_gateway_binding", "claude", "group/cc-only", null]],
    },
    "useGroup:codex": {
      warnings: [],
      savedModels: [["save_gateway_binding", "codex", "group/codex-only", true]],
    },
  });
});

test("Codex 池开关不更改其他 Agent，保留账号重置券和就地测试入口", () => {
  const { ui, view } = relay();
  const list = find(view(), (p) => p.onSwitchProfile);
  const calls: unknown[] = [];
  const account = poolEntry("account", { account: "chatgpt" });
  const render = ui.mount(list.type, { ...list.props, entries: [...list.props.entries, account], run: (_: string, command: string, args: Props) => calls.push([command, args]) });
  const { items, renderRow } = find(render(), (p) => p.renderRow).props;
  const row = (id: string) => renderRow(items.find((item: Props) => item.poolEntry?.id === id));
  find(row("mine"), (props) => props.onToggle && props.label?.includes("Codex")).props.onToggle();
  assert.deepEqual(calls, [["set_gateway_pool_member", { agents: ["codex"], id: "mine", used: false }]]);
  assert.ok(!words(row("mine")).includes("重置券"));
  assert.ok(find(row("account"), p => p.aside).props.aside.props.separateVoucher);
  action(row("account"), "重置券").onClick();
  for (const count of [0, 2]) {
    const item = items.find((item: Props) => item.poolEntry?.id === "account");
    const poolEntry = { ...item.poolEntry, resetCredits: { availableCount: count, credits: [], observedAtMs: Date.now() } };
    action(renderRow({ ...item, poolEntry }), "重置券" + count).onClick();
  }
  assert.deepEqual(find(render(), (p) => p.dialog).props.dialog, { kind: "edit", id: "account", scope: "full" });
  action(row("account"), "测试").onClick();
  assert.deepEqual(find(render(), (p) => p.dialog).props.dialog, { kind: "test", id: "account" });
  assert.match(readSource("./CodexPoolEditHost.tsx"), /resetCredits=\{entry\.account === "chatgpt" \? <ResetCreditsRow/);
  assert.match(readSource("./ProviderFormDialog.tsx"), /subscriptionEditing \? resetCredits : null/);
  assert.match(entry.getText(), /"set_codex_login_identity", \{ kind: "account", accountRef, accountRevision \}/);
});

test("账号聚合从选中的本机项目新建 Codex 对话，取消选择不启动也不更改登录身份", async () => {
  const auth = component("NativeAuthControl", parse(readSource("./NativeAuthControls.tsx")));
  const available = (overrides: Props) => evaluate(initial("localProjectAvailable", auth), {
    form: { relayProfilesEnabled: true, activeRelayId: managedId }, CODEX_GATEWAY_RELAY_ID: managedId,
    value: "account:fixture", pending: false, ...overrides,
  });
  assert.equal(available({}), true);
  assert.equal(available({ pending: true }), false);
  assert.equal(available({ value: "none" }), false);
  assert.equal(available({ form: { relayProfilesEnabled: true, activeRelayId: "direct" } }), false);
  const calls: unknown[] = [];
  const errors: string[] = [];
  const opening: boolean[] = [];
  let project: string | null = null;
  const start = evaluate(initial("startLocalThread", auth), {
    busy: false, localProjectAvailable: true,
    setOpeningProject: (value: boolean) => opening.push(value),
    setError: (value: string) => errors.push(value),
    open: async () => project,
    invoke: async (command: string, args: Props) => {
      calls.push([command, args]);
      return { status: "failed", message: "打开失败" };
    },
  });
  await start();
  assert.deepEqual(calls, []);
  project = "/tmp/项目 一";
  await start();
  assert.deepEqual(calls, [["open_local_project_thread", { project }]]);
  assert.deepEqual(opening, [true, false, true, false]);
  assert.equal(errors.at(-1), "打开失败");
});

test("Windows 聚合用纯 API 时提示原生 Computer Use 的复测方法，保留登录异常提示优先级（#3742）", () => {
  const auth = component("NativeAuthControl", parse(readSource("./NativeAuthControls.tsx")));
  const notice = (overrides: Props = {}) => evaluate(initial("notice", auth), {
    pending: false, error: "", value: "none", unlocked: false, state: { managed: true },
    enhancementPlatform: "windows", CODEX_GATEWAY_RELAY_ID: managedId,
    form: { relayProfilesEnabled: true, activeRelayId: managedId }, ...overrides,
  })?.text;
  assert.match(notice(), /Computer Use.*中转.*ChatGPT.*应用.*重启/);
  for (const overrides of [
    { enhancementPlatform: "macos" }, { enhancementPlatform: "linux" },
    { form: { relayProfilesEnabled: true, activeRelayId: "direct" } },
    { form: { relayProfilesEnabled: false, activeRelayId: managedId } },
    { value: "account:ref" }, { unlocked: true }, { pending: true },
  ]) assert.doesNotMatch(notice(overrides), /Computer Use/);
  assert.equal(notice({ state: { managed: true, drift: "登录状态不一致" } }), "登录状态不一致");
  assert.equal(notice({ state: { managed: true, restartBlockedReason: "无法重启" } }), "无法重启");
});

test("解锁更多入口是纯 API 下默认关闭的开关，阻止不可用身份，应用选择只提交类型和引用", async () => {
  const file = parse(readSource("./NativeAuthControls.tsx"));
  const auth = component("NativeAuthControl", file);
  const options = prop("AppSelect", "options", auth);
  const items = evaluate(options, { current: "none", state: { accounts: [] } });
  assert.deepEqual(items.map((item: Props) => [item.value, item.label]), [["none", "纯 API"]]);
  // 官方登录供应商下不让打开并写明原因；已经开着的仍可以关。
  const disabled = prop("Switch", "disabled", auth);
  const blocked = { localLoginBlockedReason: "需要官方登录" };
  assert.equal(evaluate(disabled, { state: blocked, busy: false, saving: false, unlocked: false }), true);
  assert.equal(evaluate(disabled, { state: blocked, busy: false, saving: false, unlocked: true }), false);
  assert.equal(evaluate(disabled, { state: {}, busy: false, saving: false, unlocked: false }), false);
  for (const [unlocked, target] of [[false, "local"], [true, "none"]]) {
    const saved: unknown[] = [];
    evaluate(prop("Switch", "onToggle", auth), { unlocked, save: (value: string) => saved.push(value) })();
    assert.deepEqual(saved, [target]);
  }
  // 选了别的身份还没点「应用」、或当前是 ChatGPT 账号时不显示开关。
  const pureApi = initial("pureApi", auth);
  assert.equal(evaluate(pureApi, { value: "none", pending: false }), true);
  assert.equal(evaluate(pureApi, { value: "none", pending: true }), false);
  assert.equal(evaluate(pureApi, { value: "account:ref", pending: false }), false);
  assert.match(auth.getText(), /需要从 Codex\+\+ 启动 Codex/);
  const currentOptions = evaluate(options, { current: "", state: { accounts: [], currentLoginRevision: "test-revision" } });
  assert.equal(currentOptions.find((item: Props) => item.value === "current:test-revision")?.label, "保存并使用当前 ChatGPT 登录");
  const unavailable = evaluate(options, { current: "", state: { accounts: [] } });
  assert.equal(unavailable.some((item: Props) => item.value.startsWith("current:")), false);
  const calls: unknown[] = [];
  for (const value of ["local", "account:ref"]) {
    const save = evaluate(initial("save", auth), { loginIdentityArgs, state: { accounts: [{ id: "ref", email: "private@example.test" }] },
      value, saving: false, loading: false, setSaving: noop, setError: noop, setState: noop, setChosen: noop,
      invoke: async (...args: unknown[]) => { calls.push(args); return { status: "ok" }; } });
    await save();
  }
  assert.deepEqual(calls, [["set_codex_login_identity", { kind: "local", accountRef: null }], ["set_codex_login_identity", { kind: "account", accountRef: "ref" }]]);
  assert.match(auth.getText(), /title=\{t\("Codex 登录身份"\)\}/);
  assert.match(component("SavedAuthAccountField", file).getText(), /供应商登录账号/);
  assert.match(auth.getText(), /unlocked && form && onSave \? <LocalAccountProfile/);
  const lib = readSource("../src-tauri/src/lib.rs");
  for (const cmd of ["set_codex_login_identity", "set_gateway_pool_member", "delete_agent_session"]) assert.ok(lib.includes(`gateway_commands::${cmd},`));
});

test("⌘K 的「全局管理」连成一组：首页、管理页、请求日志在「本地服务」之前，标题不会出现两次", () => {
  const statements = entry.body!.statements;
  const start = statements.findIndex((statement) => ts.isVariableStatement(statement) && statement.declarationList.declarations.some((d) => d.name.getText() === "paletteCommands"));
  const stop = statements.findIndex((statement, index) => index > start && ts.isForOfStatement(statement));
  assert.ok(start >= 0 && stop > start);
  const commands = statements.slice(start, stop).map((statement) => statement.getText()).join("\n");
  const destinations: string[] = [];
  const palette = evaluate(`(() => { ${commands} return paletteCommands; })()`, {
    routes: routes.routes, managementNavigationRoutes: routes.managementNavigationRoutes, gatewayNavigationRoutes: routes.gatewayNavigationRoutes,
    navigate: (route: string) => destinations.push(route),
  });
  for (const command of palette) command.run();
  const management = ["home", ...routes.managementNavigationRoutes, "requestLog"];
  assert.deepEqual(destinations, [...management, ...routes.gatewayNavigationRoutes]);
  assert.deepEqual(palette.map((item: Props) => item.group), [...management.map(() => "全局管理"), ...routes.gatewayNavigationRoutes.map(() => "本地服务")]);
});

test("空池引导打开目录弹窗，关闭后回到原列表", () => {
  const ui = gatewayUI();
  const view = ui.mount(ui.ProvidersView, { payload: gatewayData(), busy: null, notify: noop, run: noop });
  const empty = byClass(view(), "gw-pool-empty")[0];
  action(empty, "添加供应商").onClick();
  const adder = find(view(), (props) => props.startWith === "catalog");
  const modal = ui.mount(adder)();
  assert.ok(views(modal).some(({ props }) => props.onClose));
  assert.match(readSource("./GatewayProviders.tsx"), /className="gw-modal gw-catalog-modal"/);
  adder.props.onClose();
  assert.ok(!views(view()).some(({ props }) => props.startWith));
});

// 只合并同一选择器的普通规则，媒体查询和关键帧单独检查，避免匹配到别的组件。
function stylesheet(file: string) {
  const root = postcss.parse(readSource(file));
  const rules = new Map<string, Record<string, string>>();
  root.walkRules((rule) => {
    if (rule.parent !== root) return;
    for (const selector of rule.selectors) {
      const props = rules.get(selector) ?? {};
      rule.walkDecls((decl) => { props[decl.prop] = decl.value.replace(/\s+/g, " "); });
      rules.set(selector, props);
    }
  });
  const check = (selector: string, properties: Record<string, string | undefined>) => {
    const props = rules.get(selector);
    assert.ok(props, `${file}: ${selector}`);
    for (const [name, value] of Object.entries(properties)) assert.equal(props[name], value, `${selector} ${name}`);
  };
  return { root, rules, check };
}
const styles = stylesheet("./styles.css");
const cursor = stylesheet("./cursor-ui.css");
const gw = stylesheet("./GatewayPage.css");
const market = stylesheet("./PluginMarketScreen.css");

test("两列外壳、管理页无外框；紧凑层和插件页规则带外壳作用域，深浅图标互斥", () => {
  styles.check(".shell", { "grid-template-columns": "220px minmax(0, 1fr)" });
  styles.check(".shell .mg-page", { margin: "0 auto", overflow: "visible", border: "0" });
  styles.check(".shell :is(.gw-content, .cu-content)", { width: "calc(100% + 20px)", "margin-right": "-20px", "padding-right": "20px" });
  cursor.check(":root .shell .sectioned-page", { display: "flex", "flex-direction": "column" });
  cursor.check(':root .shell .screen[data-settings-mode="true"] > *', { width: "min(100%, var(--cx-content-narrow))" });
  const start = styles.root.nodes.findIndex((node) => node.type === "rule" && node.selector === ".shell .topbar-actions");
  assert.ok(start > 0);
  for (const rule of styles.root.nodes.slice(start)) {
    if (rule.type === "rule") for (const selector of rule.selectors) assert.ok(selector.startsWith(".shell "), selector);
  }
  market.root.walkRules((rule) => {
    if (rule.parent?.type === "atrule" && rule.parent.name === "keyframes") return;
    for (const selector of rule.selectors) assert.match(selector, /^\.shell[ .:]/);
  });
  market.check('.shell.dark .plugin-market-icon img[data-variant="light"]', { display: "none" });
  market.check('.shell:not(.dark) .plugin-market-icon img[data-variant="dark"]', { display: "none" });
});

test("缩放后正文能随窗口收窄，标题栏和操作折行后占用实际高度", () => {
  cursor.check(":root .shell .screen", { "grid-template-columns": "minmax(0, 1fr)", "grid-template-rows": "max-content" });
  cursor.check(":root .shell .cx-page-head", { flex: "none", "flex-wrap": "wrap" });
  for (const actions of [".topbar-actions", ".topbar-page-actions"]) {
    cursor.check(`:root .shell .cx-page-head ${actions}`, { "max-width": "100%", "flex-wrap": "wrap" });
  }
});

test("请求日志的断点随 WebKit 字号缩放，最窄时来源和模型共用一列", () => {
  const gateway = stylesheet("./cx-pages-gateway.css");
  const positions = new Map<string, string>();
  gateway.root.walkAtRules("container", (query) => {
    if (!query.params.startsWith("request-logs ")) return;
    assert.match(query.params, /max-width:\s*[\d.]+em\)/);
    query.walkRules((rule) => {
      rule.walkDecls("grid-area", (decl) => { positions.set(rule.selector, decl.value); });
    });
  });
  const row = ":root .shell .request-log-page .request-log-row";
  assert.equal(positions.get(`${row} > :nth-child(3)`), "1 / 3");
  assert.equal(positions.get(`${row} > :nth-child(4)`), "2 / 3");
});

test("开关行只拦截文字点击，图形可操作，整行不显示手型或悬停效果", () => {
  const installs = nodes(parse(readSource("./main.tsx")), ts.isCallExpression).filter((call) => call.expression.getText() === "installSwitchOnlyClicks");
  assert.equal(installs.length, 1);
  let click!: (event: Props) => void;
  installSwitchOnlyClicks({ addEventListener(type: string, fn: typeof click, capture: boolean) {
    assert.equal(type, "click"); assert.equal(capture, true); click = fn;
  } } as unknown as Document);
  const label = { querySelector: () => true, contains: () => true };
  for (const control of [true, false]) {
    let prevented = false;
    click({ target: { closest: (selector: string) => selector === "label" ? label : control }, preventDefault: () => { prevented = true; } });
    assert.equal(prevented, !control);
  }
  styles.check(".toggle-switch-visual", { cursor: "pointer" });
  for (const selector of ["input:disabled ~", ".switch-row.is-disabled", ".feature-toggle.disabled"]) styles.check(`${selector} .toggle-switch-visual`, { cursor: "not-allowed" });
  for (const row of [".switch-row", ".feature-toggle"]) styles.check(row, { cursor: undefined });
  for (const sheet of [styles, cursor, ...["agents", "settings", "gateway", "resources"].map((name) => stylesheet(`./cx-pages-${name}.css`))]) {
    sheet.root.walkRules((rule) => { assert.doesNotMatch(rule.selector, /\.(?:switch-row|feature-toggle)(?:\.[\w-]+)*:hover/); });
  }
});

test("供应商头像不参与伸缩，单色 Agent 图标跟随文字颜色；用量图整列可悬停高亮", () => {
  gw.check("span.gw-avatar[data-size]", { flex: "none" });
  gw.check(".gw-import-item > .gw-avatar", { flex: "none" });
  gw.check(".gw-import-item > span:not(.gw-avatar)", { flex: "1", "min-width": "0" });
  for (const selector of [".gw-select-item span", ".gw-import-item > span"]) assert.equal(gw.rules.get(selector)?.flex, undefined);
  gw.check(".gw-agent-mono", { background: "currentColor", mask: "var(--gw-agent-icon) center / contain no-repeat" });
  for (const file of ["GatewayAgents", "TrayPanel", "GatewayPage"]) assert.doesNotMatch(readSource(`./${file}.tsx`), /src=\{agentIcon\(/);
  const chart = component("UsageChart", parse(readSource("./GatewayUsage.tsx")));
  const hit = tags(chart).find((node) => node.getText().includes('className="gw-bar-hit"'));
  assert.ok(hit);
  const hover: number[] = [];
  const rect = evaluate(hit.getText(), { height: 180, slot: 24, index: 3, drag: { current: false }, setHover: (index: number) => hover.push(index) });
  assert.deepEqual([rect.props.width, rect.props.height, rect.props.x], [24, 180, 72]);
  rect.props.onMouseEnter();
  assert.deepEqual(hover, [3]);
  const tip = tags(chart).find((tag) => tag.getText().includes('className="gw-chart-tip"'));
  assert.ok(tip?.attributes.properties.some((attr) => attr.getText() === 'role="status"'));
  gw.check('.shell .gw-chart[data-hovering="true"] .gw-bar:not([data-active="true"]) :is(.gw-bar-input, .gw-bar-cache, .gw-bar-cache-write, .gw-bar-output)', { opacity: "0.35" });
  gw.check(".shell .gw-usage-row:hover:not(.gw-usage-row-head)", { background: "var(--gw-soft)" });
});

test("换页仅正文淡入，不创建会截断 fixed 弹层的变换容器", () => {
  assert.match(entry.getText(), /<section\s+className=\{`screen [^>]+key=\{route\}/);
  cursor.check(":root .shell .screen > :not(.cx-page-head, .tp-tabs, .cx-float-hint)", { animation: "cx-page-enter 320ms ease-out", "animation-fill-mode": undefined, "will-change": undefined });
  const frames: unknown[] = [];
  cursor.root.walkAtRules("keyframes", (rule) => {
    if (rule.params !== "cx-page-enter") return;
    rule.walkRules((stage) => { stage.walkDecls((decl) => { frames.push([stage.selector, decl.prop, decl.value]); }); });
  });
  assert.deepEqual(frames, [["from", "opacity", "0"]]);
  styles.check(".shell .screen", { animation: "none", transition: "none" });
});

test("折叠侧栏过渡结束后隐藏；选中色块不挡点击，未接管时仍有选中底色", () => {
  const side = (selector: string, props: Record<string, string>) => cursor.check(`:root .shell .cx-side-${selector}`, props);
  side("subnav-wrap", { display: "grid", "grid-template-rows": "0fr", visibility: "hidden", transition: "grid-template-rows 220ms var(--motion-ease), visibility 0s linear 220ms" });
  side('subnav-wrap[data-open="true"]', { "grid-template-rows": "1fr", visibility: "visible" });
  side("subnav-clip", { "min-height": "0", overflow: "hidden" });
  side("indicator", { position: "absolute", "z-index": "-1", background: "hsl(var(--accent))", "pointer-events": "none" });
  side("nav[data-indicator] :is(.cx-side-item.active:not(.has-subnav), .cx-side-subitem.active):hover", { background: "transparent" });
  side("item.active", { background: "hsl(var(--accent))" });
  side('run[data-unattached="true"]:not(:disabled)', { color: "hsl(var(--status-warning))" });
  side("search kbd", { color: "hsl(var(--muted-foreground))" });
  const { render } = sidebar();
  for (const route of ["settings", "relay"]) assert.equal(byClass(render(route), "cx-side-indicator").length, 1);
  const indicator = readSource("./side-indicator.ts");
  assert.match(indicator, /\.cx-side-subnav-wrap\[data-open="false"\]/);
  assert.match(indicator, /prefers-reduced-motion: reduce/);
});

test("标题按钮统一外形保留主次配色，弹窗保留统一遮罩、标题和底栏", () => {
  const actions = ":root .shell .cx-page-head .topbar-actions";
  cursor.check(`${actions} :is(.cx-primary, .cx-secondary, button.bg-primary)`, { height: "var(--control-h)", padding: "0 12px", "border-radius": "var(--radius-md)", "box-shadow": "none", "font-size": "var(--fs-body)", background: undefined, border: undefined, "border-color": undefined, color: undefined });
  cursor.check(`${actions} :is(.mg-icon-button, .gw-icon-button)`, { width: "var(--control-h)", height: "var(--control-h)", "border-radius": "var(--radius-md)" });
  const backdrop = { "backdrop-filter": "blur(4px) saturate(130%)" };
  for (const selector of [".gw-modal-backdrop", ".modal-backdrop", ".palette-backdrop", ".update-dialog::backdrop", ".shell .plugin-market-detail-dialog::backdrop"]) {
    cursor.check(`:root ${selector}`, { ...backdrop, background: "hsl(var(--shadow-color) / 0.55)" });
  }
  for (const selector of [".gw-modal-backdrop", ".modal-backdrop"]) cursor.check(`:root ${selector}`, { padding: "40px 32px 32px" });
  const frame = { "border-radius": "var(--radius-xl)", background: "hsl(var(--surface-raised))" };
  for (const selector of [".gw-modal", ".pf-modal"]) cursor.check(`:root ${selector}`, { ...frame, border: "1px solid hsl(var(--input))", animation: "modal-rise 180ms var(--motion-ease)" });
  gw.check(".gw-modal-backdrop", backdrop);
  gw.check(".gw-portal .gw-disconnect-modal", { "border-radius": "var(--radius-xl)" });
  stylesheet("./ProviderFormDialog.css").check(".pf-modal", frame);
  market.check(".shell .plugin-market-detail-dialog::backdrop", backdrop);
  styles.check(".palette", { "border-radius": "var(--radius-xl)" });
  for (const selector of [".pf-modal > .pf-head strong", ".gw-modal > header strong", ".gw-modal > header h2"]) cursor.check(`:root ${selector}`, { "font-size": "var(--fs-heading)" });
  for (const selector of [".pf-modal > .pf-head > .pf-icon svg", ".gw-modal > header > .gw-icon-button svg"]) cursor.check(`:root ${selector}`, { width: "18px", height: "18px" });
  for (const selector of [".pf-modal > .pf-foot", ".gw-modal > footer"]) cursor.check(`:root ${selector}`, { "justify-content": "flex-end", padding: "12px 18px" });
  const input = [...cursor.rules.keys()].find((selector) => selector.startsWith(":root :is(.pf-modal, .gw-modal, .modal-card) :is(") && selector.includes('input[type="password"]') && selector.endsWith(")"));
  assert.ok(input);
  cursor.check(input, { "border-radius": "var(--radius-sm)", "background-color": "hsl(var(--background) / 0.6)" });
  assert.match(readSource("./AgentConfigEditor.tsx"), /<button aria-label=\{t\("关闭"\)\} className="gw-icon-button"/);
});
