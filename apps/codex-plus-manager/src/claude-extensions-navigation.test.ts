import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import { pageVisibleForTool } from "./page-groups.ts";
import { rebaseSettingsEdits, rebaseSettingsReceipt } from "./settings-rebase.ts";
import {
  claudeParts,
  extensionEnabledForHost,
  extensionHostForTool,
  extensionsForHost,
  extensionStateForHost,
  type ExtensionHost,
} from "./extension-host-model.ts";
import { defaultMarketSort, parseMarketTime, sortMarketScripts } from "./script-market-model.ts";
import { installedExtensions, extensionImages } from "./extension-ecosystem-model.ts";
import { matchesManagementQuery } from "./management-model.ts";
import { readAppSource } from "./app-source.test-helper.ts";

const text = readAppSource();
const app = ts.createSourceFile("App.tsx", text, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);

function declaration(name: string): ts.VariableDeclaration {
  const topLevel = app.statements.flatMap((node) => ts.isVariableStatement(node) ? Array.from(node.declarationList.declarations) : [])
    .find((node) => node.name.getText(app) === name);
  if (topLevel) return topLevel;
  let result: ts.VariableDeclaration | undefined;
  const visit = (node: ts.Node) => {
    if (ts.isVariableDeclaration(node) && node.name.getText(app) === name) result = node;
    ts.forEachChild(node, visit);
  };
  visit(app);
  assert.ok(result, name);
  return result;
}

function functionSource(name: string) {
  const node = app.statements.find(
    (statement): statement is ts.FunctionDeclaration => ts.isFunctionDeclaration(statement) && statement.name?.text === name,
  );
  assert.ok(node, name);
  // 拆分后跨文件用到的函数带 `export`，这里只把它们放进 vm 里当普通函数用。
  return node.getText(app).replace(/^export /, "");
}

const navigationNames = [
  "routes", "routeTool", "globalNavigationRoutes", "gatewayNavigationRoutes", "managementNavigationRoutes",
  "navAliasRoute",
  "settingsModeRoutes", "localServiceRoutes", "customizeRoutes",
];
const navigationSource = navigationNames.map((name) => `const ${declaration(name).getText(app)};`).join("\n");
const icons = [...text.matchAll(/icon: (\w+)/g)].map((match) => match[1]);
const transpile = (source: string) => ts.transpileModule(source, {
  compilerOptions: { jsx: ts.JsxEmit.React, target: ts.ScriptTarget.ES2022 },
}).outputText;

type Element = { type: string | ((...args: any[]) => any); props: Record<string, any> };
function elements(node: any): Element[] {
  if (!node || typeof node !== "object") return [];
  if (Array.isArray(node)) return node.flatMap(elements);
  return [node, ...elements(node.props?.children), ...elements(node.props?.primary), ...elements(node.props?.coverBadge)];
}

function elementText(node: any): string {
  if (Array.isArray(node)) return node.map(elementText).join("");
  if (typeof node === "string" || typeof node === "number") return String(node);
  return node && typeof node === "object" ? elementText(node.props?.children) : "";
}

function harness() {
  const navigations: string[] = [];
  const context = vm.createContext({
    ...Object.fromEntries([...icons, "ChevronDown", "Search", "Plus", "AgentGlyph", "Loader2", "Square", "Play", "Sun", "Moon", "Languages", "ArrowUp", "ArrowLeft"].map((name) => [name, name])),
    React: { createElement: (type: string, props: object, ...children: unknown[]) => ({ type, props: { ...props, children } }) },
    t: (value: string) => value,
    tf: (value: string, args: unknown[]) => value.replace(/\{(\d+)\}/g, (_, index) => String(args[Number(index)])),
    agentName: (value: string) => value,
    pageVisibleForTool,
    useGatewayPayload: () => null,
    useClaudeEnhance: () => null,
    useState: () => [[], () => {}],
    useEffect: () => {},
    // 选中色块只在真实 DOM 里起作用，这里不渲染。
    useRef: () => ({ current: null }),
    useSideIndicator: () => {},
    loadCachedGatewayInUse: () => false,
    storeCachedGatewayInUse: () => {},
    getLanguage: () => "zh",
    paletteShortcut: "Ctrl+K",
    APP_LOGO_URL: "logo.png",
    managerNavPages: () => [],
    // 侧栏模块级的平台判断（Computer Use 只在 macOS 进侧栏）。
    computerUseSupported: true,
  });
  vm.runInContext(transpile(`const Fragment = "Fragment";\nconst navigationSections = [];\nconst agentTabGroups = () => [];\n${navigationSource}\n${functionSource("AppSidebar")}
    globalThis.sidebar = AppSidebar;
    globalThis.routes = routes;
    globalThis.codexLaunchVisible = (route, activeTool) => ${declaration("onCodexPage").initializer!.getText(app)};`), context);
  return {
    context,
    routes: context.routes as Array<{ id: string; tool?: string; tools?: string[] }>,
    navigations,
    sidebar: (activeTool: string) => context.sidebar({
      tools: [{ id: activeTool, name: activeTool, switchable: true, relayCount: 0 }],
      activeTool, route: "relay", theme: "light", version: "test",
      codexRun: { running: true, busy: false, unavailableReason: null, onStart: () => {}, onStop: () => {} },
      claudeRun: { running: false, busy: false, unavailableReason: null, onStart: () => {}, onStop: () => {} },
      onNavigate: (route: string) => navigations.push(route),
    }) as Element,
  };
}

test("万物皆拓展按 Agent 拆成两页：Codex 的 userScripts、Claude Desktop 的 claudeExtensions", () => {
  const h = harness();
  const codex = h.routes.find((route) => route.id === "userScripts");
  const claude = h.routes.find((route) => route.id === "claudeExtensions");
  assert.ok(codex && claude);
  assert.equal(codex.tool, "codex");
  assert.equal(claude.tool, "claude-desktop");
  assert.equal(codex.tools, undefined, "不再是几个 Agent 共用的一页");
  assert.deepEqual(Array.from(h.routes).filter((route) => route.tools).map((route) => route.id), []);
  assert.equal(pageVisibleForTool(codex, "codex"), true);
  assert.equal(pageVisibleForTool(codex, "claude-desktop"), false);
  assert.equal(pageVisibleForTool(claude, "claude-desktop"), true);
  for (const tool of ["codex", "claude", "grok"]) assert.equal(pageVisibleForTool(claude, tool), false, `${tool} 下没有 Claude Desktop 的拓展页`);
});

test("侧栏没有单独的万物皆拓展入口，各 Agent 在自己的页签里", () => {
  for (const activeTool of ["codex", "claude", "claude-desktop"]) {
    const h = harness();
    assert.equal(elements(h.sidebar(activeTool)).some((node) => node.props["data-nav"] === "extensions"), false, activeTool);
  }
  // 从首页、引导、Codex 插件页跳过去时切到它所属的 Agent；switchTool 落页时不再按旧 Agent 判断，免得来回切。
  const navigate = declaration("navigate").getText(app);
  assert.match(navigate, /const extensionsOwner = next === "userScripts" \? "codex" : next === "claudeExtensions" \? "claude-desktop" : null;/);
  assert.match(navigate, /if \(extensionsOwner && !fromSwitch && activeTool !== extensionsOwner\) \{\s*await switchTool\(extensionsOwner, next\);/);
});

test("只有显式 tools 限定的入口按宿主过滤，其余全局管理保持原行为", () => {
  const h = harness();
  const mcp = h.routes.find((route) => route.id === "context")!;
  // 旧入口即使保留主归属，也不因此改变全局管理的可见行为。
  mcp.tool = "codex";
  const entries = elements(h.sidebar("claude"));
  // MCP、Skills 在同一页的胶囊里，会话单独一个入口；都不随宿主隐藏。
  for (const key of ["customize", "sessions"]) {
    assert.ok(entries.some((node) => node.props["data-nav"] === key), key);
  }
});

test("Codex 的拓展页有重启按钮，Claude Desktop 的拓展页没有", () => {
  const { context } = harness();
  assert.equal(context.codexLaunchVisible("userScripts", "codex"), true);
  assert.equal(context.codexLaunchVisible("claudeExtensions", "claude-desktop"), false);
  assert.equal(context.codexLaunchVisible("enhance", "codex"), true);
  assert.equal(context.codexLaunchVisible("relay", "codex"), true);
  assert.equal(context.codexLaunchVisible("claude", "claude"), false);
  assert.match(text, /onRestart: \(\) => void actions\.restart\(\)/);
});

test("tools 限定的页面随侧栏 Agent 过滤", () => {
  const switchTool = declaration("switchTool").getText(app);
  assert.match(switchTool, /if \(!pageVisibleForTool\(currentRoute, toolId\)\)/);
  assert.match(switchTool, /if \(destination\) await navigate\(destination, \{ fromSwitch: true \}\);\s*else if \(globalNavigationRoutes\.includes\(route\)\) await navigate\(agentEntryRoute\(toolId\), \{ fromSwitch: true \}\)/);
  assert.match(text, /if \(currentRoute\?\.tools && !pageVisibleForTool\(currentRoute, activeTool\)\) void navigate\(agentHomeRoute\[activeTool\] \?\? "relay"\)/);
  assert.match(declaration("routeCommand").getText(app), /if \(item\.tools && !pageVisibleForTool\(item, activeTool\)\) return null/);
});

test("只有明确声明 Claude 适配的拓展才显示 Claude Code 宿主标签", () => {
  const row = functionSource("ScriptRow");
  assert.match(row, /pkg\?\.claudeDesktop \? \{ text: "Claude Code" \} : null/);
});

function extensionHarness() {
  const functionNames = ["UserScriptsScreen", "ExtensionsHero", "ScriptRow", "localScriptStateLabel", "localizedPackageText"];
  const source = functionNames.map(functionSource).join("\n");
  const componentNames = [...source.matchAll(/<([A-Z]\w*)\b/g)].map((match) => match[1]);
  const states = new Map<string, unknown[]>();
  let currentFunction = "";
  let cursor = 0;
  const calls: Array<[string, ...unknown[]]> = [];
  const context = vm.createContext({
    ...Object.fromEntries([...icons, ...componentNames, "ClaudePageExtensions"].map((name) => [name, name])),
    useClaudeEnhance: () => null,
    React: {
      Fragment: "Fragment",
      createElement: (type: Element["type"], props: object | null, ...children: unknown[]) => ({ type, props: { ...props, children } }),
    },
    t: (value: string) => value,
    tf: (value: string, args: unknown[]) => value.replace(/\{(\d+)\}/g, (_, index) => String(args[Number(index)])),
    getLanguage: () => "zh",
    useState: (initial: unknown) => {
      const values = states.get(currentFunction) ?? [];
      states.set(currentFunction, values);
      const index = cursor++;
      if (!(index in values)) values[index] = typeof initial === "function" ? initial() : initial;
      return [values[index], (next: unknown) => {
        values[index] = typeof next === "function" ? next(values[index]) : next;
      }];
    },
    useMemo: (compute: () => unknown) => compute(),
    useEffect: () => undefined,
    claudeParts, extensionEnabledForHost, extensionHostForTool, extensionsForHost, extensionStateForHost, matchesManagementQuery,
    defaultMarketSort, parseMarketTime, sortMarketScripts, installedExtensions, extensionImages,
    githubAvatar: (repo: string) => repo,
    formatMarketUpdatedAt: (value: string) => value,
  });
  vm.runInContext(transpile(`const ${declaration("extensionCapabilities").getText(app)};\n${source}`), context);
  const actions = new Proxy({}, {
    get: (_target, action: string) => (...args: unknown[]) => {
      calls.push([action, ...args]);
      return Promise.resolve();
    },
  });
  const render = (name: string, props: object) => {
    currentFunction = name;
    cursor = 0;
    return context[name](props) as Element;
  };
  return { context, actions, calls, render };
}

function extensionScript(key: string, enabled: boolean, claudeEnabled: boolean, claude = true) {
  return {
    key, name: key, source: "user", kind: "package", enabled, claude_enabled: claudeEnabled,
    status: "loaded", error: "",
    package: {
      id: key, version: "1.0.0", description: "", engine: 1, routes: [],
      ...(claude ? { claudeDesktop: { tools: [] } } : {}),
    },
  };
}

function extensionScreenProps(h: ReturnType<typeof extensionHarness>, host: ExtensionHost) {
  return {
    host,
    onHostChange: (next: ExtensionHost) => h.calls.push(["host", next]),
    onOpenClaude: () => h.calls.push(["openClaude"]),
    onOpenRescue: () => h.calls.push(["openRescue"]),
    actions: h.actions,
    settings: {
      user_scripts: {
        enabled: false,
        claude_enabled: true,
        skip_next_start: true,
        scripts: [
          extensionScript("user:codex", true, false, false),
          extensionScript("user:claude-off", true, false),
          extensionScript("user:claude-on", false, true),
        ],
        builtins: [{ id: "codex-builtin", enabled: true }],
      },
    },
    market: {
      market: {
        scripts: [{ id: "market-codex", name: "Codex script", tags: [], installed: false }],
        packages: [{ id: "curated-codex", repo: "owner/curated-codex" }],
      },
    },
  };
}

test("两页各固定一个宿主，页内不再显示宿主切换", () => {
  assert.match(text, /\{route === "userScripts" \? <UserScriptsScreen host="codex" /);
  assert.match(text, /\{route === "claudeExtensions" \? <UserScriptsScreen host="claude" /);
  assert.doesNotMatch(text, /onHostChange=\{setExtensionHost\}|extensionHost/);
  for (const host of ["codex", "claude"] as const) {
    const h = extensionHarness();
    const { onHostChange: _unused, ...props } = extensionScreenProps(h, host);
    const hero = elements(h.render("UserScriptsScreen", props)).find((node) => node.type === h.context.ExtensionsHero);
    assert.ok(hero);
    assert.equal(hero.props.host, host);
    const controls = elements(h.render("ExtensionsHero", hero.props)).filter((node) => node.type === "button" && /^(Codex|Claude)$/.test(elementText(node).trim()));
    assert.deepEqual(controls, [], "没有 Codex / Claude 切换");
  }
  // 还传 onHostChange 的话照旧显示切换（拓展页面自己用得到时）。
  const h = extensionHarness();
  const props = extensionScreenProps(h, "codex");
  const hero = elements(h.render("UserScriptsScreen", props)).find((node) => node.type === h.context.ExtensionsHero)!;
  const claude = elements(h.render("ExtensionsHero", hero.props)).find((node) => node.type === "button" && elementText(node).trim() === "Claude");
  assert.ok(claude);
  claude.props.onClick();
  assert.deepEqual(h.calls, [["host", "claude"]]);
});

test("Claude 页只显示已声明适配的本地包，并按 Claude 开关排序", () => {
  const h = extensionHarness();
  const props = extensionScreenProps(h, "claude");
  // Claude 下「已安装」里两类一起列：页面扩展目录里的（页面扩展组件自己画，胶囊那排也由它出），
  // 下面接着是 Codex++ 拓展目录里适配 Claude 的拓展包。
  let nodes = elements(h.render("UserScriptsScreen", props));
  const page = nodes.find((node) => node.type === "ClaudePageExtensions");
  assert.ok(page);
  assert.equal(page.props.pane, "installed");
  assert.equal(page.props.packageCount, 2, "算进「已安装」的计数里");
  assert.equal(nodes.some((node) => node.type === "CxFilters"), false, "不再有第二排胶囊");
  const rows = nodes.filter((node) => node.type === h.context.ScriptRow);
  assert.deepEqual(rows.map((node) => node.props.script.key), ["user:claude-on", "user:claude-off"]);
  assert.ok(rows.every((node) => node.props.host === "claude" && node.props.globalEnabled === true && node.props.pageStatus === null));
  // 按 Claude 开关分两节。
  const sections = nodes.filter((node) => node.type === "CxSection").map((node) => [node.props.title, node.props.count]);
  assert.deepEqual(sections, [["Codex++ 拓展包", 1], ["Codex++ 拓展包 · 未启用", 1]]);
  // Claude 页面回报过加载结果后，对应的那一行带上它。
  page.props.onPageStatus({ "user:claude-on": { status: "loaded", error: "", unsupported: [], loadedAt: "" } });
  const reported = elements(h.render("UserScriptsScreen", props)).filter((node) => node.type === h.context.ScriptRow);
  assert.deepEqual(reported.map((node) => node.props.pageStatus?.status ?? null), ["loaded", null]);
  // 切到扩展市场时不列已安装的。
  page.props.onPaneChange("market");
  const market = elements(h.render("UserScriptsScreen", props));
  assert.equal(market.find((node) => node.type === "ClaudePageExtensions")?.props.pane, "market", "胶囊那排还在");
  assert.equal(market.some((node) => node.type === h.context.ScriptRow), false);
  for (const component of ["ExtensionCreatorCard", "CuratedPackagesSection", "CommunityExtensionsPanel", "MyPublishedPanel", "DshPluginsPanel", "BuiltinExtensionsSummary"]) {
    assert.equal(nodes.some((node) => node.type === component), false, component);
  }
  assert.equal(nodes.some((node) => node.type === "MenuItem" && elementText(node) === "下次启动跳过拓展"), false);
  assert.equal(nodes.some((node) => node.props.role === "tab"), false);
  assert.equal(nodes.some((node) => node.type === "button" && elementText(node).includes("热重载拓展")), false);
  // 生效方式没读到时按完整功能模式，按钮去 Desktop 增强页；补丁副本时叫「Claude 补丁版」。
  const open = nodes.find((node) => node.type === "button" && elementText(node).includes("Desktop 增强"));
  assert.ok(open);
  open.props.onClick();
  assert.deepEqual(h.calls, [["openClaude"]]);
});

test("本地搜索按本地化名称、作者和内置项筛选，空状态与匹配项互斥", () => {
  const h = extensionHarness();
  const props = extensionScreenProps(h, "codex");
  Object.assign(props.settings.user_scripts.scripts[0].package, {
    author: "Demo Studio", locales: { zh: { title: "专注时钟", description: "休息提醒" } },
  });
  Object.assign(props.settings.user_scripts.builtins[0], { name: "轮次回退", key: "builtin:turn-rewind", description: "" });
  const render = () => elements(h.render("UserScriptsScreen", props));
  const filters = render().find((node) => node.type === "CxFilters")!;
  filters.props.onChange("local");
  const search = (value: string) => {
    filters.props.trailing.props.onQuery(value);
    return render();
  };
  const local = search("Studio 专注时钟 休息");
  assert.equal(local.filter((node) => node.type === h.context.ScriptRow).length, 1);
  assert.ok(!local.some((node) => node.type === "BuiltinExtensionsSummary"));
  const builtin = search("轮次");
  assert.equal(builtin.find((node) => node.type === "BuiltinExtensionsSummary")?.props.builtins.length, 1);
  assert.ok(!builtin.some((node) => node.props.className === "ext-market-empty"));
  const empty = search("no-such-extension");
  assert.ok(!empty.some((node) => node.type === "BuiltinExtensionsSummary"));
  assert.ok(empty.some((node) => node.props.className === "ext-market-empty"));
});

test("切换回 Codex 保留原市场和本地列表，包括只声明旧能力的拓展", () => {
  const h = extensionHarness();
  let props = extensionScreenProps(h, "codex");
  let nodes = elements(h.render("UserScriptsScreen", props));
  const merged = nodes.find((node) => node.type === "CommunityExtensionsPanel")!.props.merged;
  assert.equal(merged({}).type, "CuratedPackagesSection");
  assert.ok(nodes.some((node) => node.type === "ExtensionCreatorCard"));
  // 「下次启动跳过拓展」收进三点菜单，仍然读写同一个设置。
  const skip = nodes.find((node) => node.type === "MenuItem" && elementText(node) === "下次启动跳过拓展");
  assert.ok(skip);
  assert.equal(skip.props.checked, true);
  assert.ok(nodes.some((node) => node.type === "button" && elementText(node).includes("热重载拓展")));
  // 来源筛选是一排胶囊（市场 / 本地 / 我发布的 / dsh 插件），精选与社区合在「市场」。
  const filters = nodes.find((node) => node.type === "CxFilters");
  assert.ok(filters);
  assert.deepEqual(Array.from(filters.props.items, (item: { id: string }) => item.id), ["market", "local", "mine", "dsh"]);
  assert.equal(filters.props.value, "market");
  assert.ok(nodes.some((node) => node.type === "CommunityExtensionsPanel"));
  filters.props.onChange("local");
  nodes = elements(h.render("UserScriptsScreen", props));
  assert.deepEqual(nodes.filter((node) => node.type === h.context.ScriptRow).map((node) => node.props.script.key), [
    "user:codex", "user:claude-off", "user:claude-on",
  ]);
  props = { ...props, host: "claude" };
  h.render("UserScriptsScreen", props);
  nodes = elements(h.render("UserScriptsScreen", { ...props, host: "codex" }));
  assert.ok(nodes.some((node) => node.type === "BuiltinExtensionsSummary"));
  assert.equal(nodes.some((node) => node.type === "CommunityExtensionsPanel"), false, "返回 Codex 保留原先本地页签");
});

test("总开关读取和写入当前宿主，不复用另一个宿主的设置", () => {
  for (const host of ["codex", "claude"] as const) {
    const h = extensionHarness();
    const nodes = elements(h.render("UserScriptsScreen", extensionScreenProps(h, host)));
    // 整体开关收进三点菜单（勾选项）；关着时顶部一条提示带「启用」。
    const control = nodes.find((node) => node.type === "MenuItem" && elementText(node) === (host === "claude" ? "启用 Claude 拓展" : "启用本地拓展"));
    assert.ok(control);
    assert.equal(control.props.checked, host === "claude");
    control.props.onClick();
    assert.deepEqual(h.calls, [["setUserScriptsEnabled", host === "codex", host]]);
    const banner = nodes.find((node) => node.type === "CxBanner");
    assert.equal(Boolean(banner), host === "codex", "只有关着的宿主才显示提示");
    if (banner) {
      const enable = elements(banner.props.children).find((node) => node.type === "button");
      assert.ok(enable);
      enable.props.onClick();
      assert.deepEqual(h.calls.at(-1), ["setUserScriptsEnabled", true, "codex"]);
    }
  }
});

test("清单读取失败时两个宿主都显示错误和重试，禁用整体与单项开关", () => {
  for (const host of ["codex", "claude"] as const) {
    const h = extensionHarness();
    const props = extensionScreenProps(h, host);
    const inventory = { ...props.settings.user_scripts, error: "模拟读取错误" };
    const nodes = elements(h.render("UserScriptsScreen", { ...props, settings: { user_scripts: inventory } }));
    const control = nodes.find((node) => node.type === "MenuItem" && elementText(node).startsWith("启用"));
    assert.equal(control?.props.disabled, true);
    assert.equal(control?.props.checked, undefined);
    const banner = nodes.find((node) => node.type === "CxBanner" && node.props.detail === inventory.error);
    assert.ok(banner);
    const retry = elements(banner.props.children).find((node) => node.type === "button");
    assert.ok(retry);
    retry.props.onClick();
    assert.deepEqual(h.calls, [["refreshUserScriptInventory"]]);
    const row = elements(h.render("ScriptRow", {
      host, script: inventory.scripts[1], globalEnabled: undefined, actions: h.actions,
    }));
    assert.equal(row.find((node) => node.type === "input")?.props.disabled, true);
    const state = row.find((node) => node.props["data-state"] === "unknown");
    assert.ok(state);
    assert.equal(elementText(state), "状态待确认");
  }
});

test("Claude 行不显示 Codex 加载失败，单项开关带 Claude 宿主", () => {
  const h = extensionHarness();
  const script = {
    ...extensionScript("user:both", false, true),
    status: "failed",
    error: "CODEX_ONLY_ERROR",
  };
  let nodes = elements(h.render("ScriptRow", { host: "claude", script, globalEnabled: true, actions: h.actions }));
  const control = nodes.find((node) => node.type === "input");
  assert.ok(control);
  assert.equal(control.props.checked, true);
  control.props.onChange();
  assert.deepEqual(h.calls, [["setUserScriptEnabled", script.key, false, "claude"]]);
  let state = nodes.find((node) => node.props.className === "user-script-state-label");
  assert.ok(state);
  assert.equal(state.props["data-state"], "notLoaded");
  assert.equal(elementText(state), "重启后应用");
  assert.doesNotMatch(String(state.props.title), /CODEX_ONLY_ERROR|Codex/);

  nodes = elements(h.render("ScriptRow", { host: "claude", script, globalEnabled: false, actions: h.actions }));
  state = nodes.find((node) => node.props.className === "user-script-state-label");
  assert.equal(state?.props["data-state"], "globalOff");
  assert.doesNotMatch(String(state?.props.title), /Codex/);
});

test("Claude 行按页面部分显示：刷新后生效、已加载、加载失败带原因", () => {
  const h = extensionHarness();
  const withPage = (mods: boolean) => {
    const base = extensionScript("user:page", false, true);
    const page = { scripts: ["page.js"], styles: [], methods: [] };
    return { ...base, status: "failed", error: "CODEX_ONLY_ERROR", package: { ...base.package, claudeDesktop: mods ? { buttons: [{ id: "count" }], page } : { page } } };
  };
  const stateOf = (props: Record<string, unknown>) =>
    elements(h.render("ScriptRow", { host: "claude", globalEnabled: true, actions: h.actions, ...props }))
      .find((node) => node.props.className === "user-script-state-label");
  // 页面还没回报过：页面部分刷新就生效；同时有 Code 会话那部分时说清楚两头各怎么生效。
  let state = stateOf({ script: withPage(false) });
  assert.deepEqual([state?.props["data-state"], elementText(state!)], ["notLoaded", "刷新后生效"]);
  assert.doesNotMatch(String(state?.props.title), /重新启动|CODEX_ONLY_ERROR/);
  state = stateOf({ script: withPage(true) });
  assert.match(String(state?.props.title), /刷新 Claude 页面后生效.*重新启动 Claude 后加载/);
  // 页面回报的结果：用的是 Claude 页面里的报错，不是 Codex 的。
  const status = (extra: object) => ({ status: "loaded", error: "", unsupported: [], loadedAt: "", ...extra });
  state = stateOf({ script: withPage(false), pageStatus: status({}) });
  assert.equal(state, undefined, "成功加载时只显示状态点，不覆盖来源徽标");
  state = stateOf({ script: withPage(false), pageStatus: status({ status: "failed", error: "CLAUDE_PAGE_ERROR" }) });
  assert.equal(state?.props["data-state"], "failed");
  assert.match(String(state?.props.title), /CLAUDE_PAGE_ERROR/);
  assert.doesNotMatch(String(state?.props.title), /CODEX_ONLY_ERROR/);
});

test("Codex 行保留加载失败详情和自己的单项开关", () => {
  const h = extensionHarness();
  const script = { ...extensionScript("user:both", true, false), status: "failed", error: "CODEX_ONLY_ERROR" };
  const nodes = elements(h.render("ScriptRow", { host: "codex", script, globalEnabled: true, actions: h.actions }));
  const control = nodes.find((node) => node.type === "input");
  assert.ok(control);
  assert.equal(control.props.checked, true);
  control.props.onChange();
  assert.deepEqual(h.calls, [["setUserScriptEnabled", script.key, false, "codex"]]);
  const state = nodes.find((node) => node.props.className === "user-script-state-label");
  assert.equal(state?.props["data-state"], "failed");
  assert.match(String(state?.props.title), /CODEX_ONLY_ERROR/);
});

type ActionResult = {
  status: string;
  settings: { revision: number; claudeAppExtensions: boolean; theme: string; relayProfiles: { id: string; authContents: string }[] };
  user_scripts: { enabled: boolean; claude_enabled: boolean; scripts: Array<Record<string, unknown>> };
};

function extensionActionResult(enabled: boolean, status = "ok"): ActionResult {
  return {
    status,
    settings: {
      revision: 8, claudeAppExtensions: enabled, theme: "saved-theme",
      relayProfiles: [{ id: "profile", authContents: "rotated" }],
    },
    user_scripts: {
      enabled: false,
      claude_enabled: enabled,
      scripts: [{ key: "user:both", enabled: false, claude_enabled: enabled, market_id: "installed", version: "1.0.0" }],
    },
  };
}

function extensionActionHarness(result: ActionResult | null, reloadStatus?: string) {
  const requests: Array<{ command: string; payload: Record<string, unknown> }> = [];
  const events: string[] = [];
  const draft = {
    revision: 7,
    claudeAppExtensions: false,
    theme: "unsaved-theme",
    relayProfiles: [{ id: "profile", authContents: "previous" }],
    customDraft: { keep: "unsaved provider settings" },
  };
  const originalMemo = { status: "ok", extensions: false, appPath: "/test/Claude.app", voiceInput: true };
  const memo: { status: typeof originalMemo | null } = { status: originalMemo };
  const state = {
    settings: null as ActionResult | null,
    form: draft,
    market: {
      market: { scripts: [{ id: "installed", version: "1.1.0", installed: false, installedVersion: "", updateAvailable: false }] },
      user_scripts: null as ActionResult["user_scripts"] | null,
    },
  };
  const context = vm.createContext({
    t: (value: string) => value,
    inventorySequence: { current: 0 },
    settingsRef: { current: { settings: { revision: 7, theme: "saved-theme", relayProfiles: draft.relayProfiles } } },
    normalizeSettings: (value: unknown) => value,
    rebaseSettingsReceipt,
    run: async (operation: () => Promise<unknown>) => operation(),
    call: async (command: string, payload: Record<string, unknown>) => {
      requests.push({ command, payload: structuredClone(payload) });
      return result;
    },
    setSettings: (next: ActionResult) => {
      events.push("settings");
      state.settings = next;
    },
    setScriptMarket: (update: (current: typeof state.market) => typeof state.market) => {
      events.push("market");
      state.market = update(state.market);
    },
    setSettingsForm: (update: (current: typeof draft) => typeof draft) => {
      events.push("form");
      state.form = update(state.form);
    },
    claudeLocalizationMemo: memo,
    reloadUserScripts: async () => { events.push("reload"); return reloadStatus; },
    refreshUserScriptInventory: async () => { events.push("refresh"); },
    showResultNotice: () => { events.push("notice"); },
  });
  const actionNames = ["extensionChangeSaved", "setUserScriptsEnabled", "setUserScriptEnabled"];
  vm.runInContext(transpile([
    functionSource("isSuccessStatus"),
    functionSource("syncMarketInstalledState"),
    ...actionNames.map((name) => `const ${declaration(name).getText(app)}; globalThis.${name} = ${name};`),
  ].join("\n")), context);
  return { context, requests, events, state, draft, memo, originalMemo };
}

test("Codex 保存动作默认省略 host 参数并保留热重载", async () => {
  for (const host of [undefined, "codex"] as const) {
    const h = extensionActionHarness(extensionActionResult(true));
    await h.context.setUserScriptsEnabled(true, host);
    assert.deepEqual(h.requests, [{ command: "set_user_scripts_enabled", payload: { enabled: true } }]);
    assert.ok(h.events.includes("reload"));
    assert.equal(h.state.form, h.draft);
    assert.equal(h.memo.status, h.originalMemo);

    const row = extensionActionHarness(extensionActionResult(false));
    await row.context.setUserScriptEnabled("user:both", false, host);
    assert.deepEqual(row.requests, [{ command: "set_user_script_enabled", payload: { key: "user:both", enabled: false } }]);
    assert.ok(row.events.includes("reload"));
    assert.ok(!row.events.includes("refresh"));
    assert.equal(row.state.form, row.draft);
    assert.equal(row.memo.status, row.originalMemo);
  }
});

test("Codex 单项开关直接采用热重载结果，不重复扫描或覆盖待确认状态", async () => {
  for (const reloadStatus of ["ok", "failed", "warning"]) {
    const h = extensionActionHarness(extensionActionResult(false), reloadStatus);
    await h.context.setUserScriptEnabled("user:both", false, "codex");
    assert.ok(h.events.includes("reload"));
    assert.ok(!h.events.includes("refresh"));
  }
});

test("Claude 总开关保留草稿，跟随新登录和版本并同步补丁版缓存", async () => {
  for (const enabled of [true, false]) {
    const result = extensionActionResult(enabled);
    const h = extensionActionHarness(result);
    h.draft.claudeAppExtensions = !enabled;
    h.originalMemo.extensions = !enabled;
    await h.context.setUserScriptsEnabled(enabled, "claude");
    assert.deepEqual(h.requests, [{
      command: "set_user_scripts_enabled",
      payload: { enabled, host: "claude" },
    }]);
    assert.equal(h.events.includes("reload"), false);
    assert.equal(h.state.settings, result);
    assert.equal(h.state.market.user_scripts, result.user_scripts);
    assert.deepEqual(structuredClone(h.state.market.market.scripts[0]), {
      id: "installed", version: "1.1.0", installed: true, installedVersion: "1.0.0", updateAvailable: true,
    });
    assert.equal(h.state.form.revision, result.settings.revision);
    assert.equal(h.state.form.claudeAppExtensions, enabled);
    assert.equal(h.state.form.relayProfiles[0].authContents, "rotated");
    assert.equal(h.state.form.theme, "unsaved-theme");
    assert.equal(h.state.form.customDraft, h.draft.customDraft);
    assert.equal(h.draft.revision, 7, "不得原地覆盖原始表单草稿");
    assert.equal(h.draft.claudeAppExtensions, !enabled);
    assert.deepEqual(structuredClone(h.memo.status), { ...h.originalMemo, extensions: enabled });
    assert.equal(h.originalMemo.extensions, !enabled, "缓存更新也保留原对象");
    assert.ok(h.events.includes("notice"));
  }
});

test("Claude 单项保存传递 host，刷新库存但不热重载 Codex", async () => {
  const result = extensionActionResult(true);
  const h = extensionActionHarness(result);
  await h.context.setUserScriptEnabled("user:both", true, "claude");
  assert.deepEqual(h.requests, [{
    command: "set_user_script_enabled",
    payload: { key: "user:both", enabled: true, host: "claude" },
  }]);
  assert.equal(h.state.settings, result);
  assert.equal(h.state.market.user_scripts, result.user_scripts);
  assert.equal(h.events.includes("reload"), false);
  assert.ok(h.events.includes("refresh"));
  assert.ok(h.events.includes("notice"));
  assert.equal(h.state.form, h.draft, "单项开关不覆盖设置页草稿");
  assert.equal(h.memo.status, h.originalMemo, "单项开关不改宿主总开关缓存");
});

test("Claude 保存失败或请求无结果时不写入成功状态", async () => {
  const failed = extensionActionHarness(extensionActionResult(true, "failed"));
  await failed.context.setUserScriptsEnabled(true, "claude");
  assert.equal(failed.state.form, failed.draft);
  assert.equal(failed.memo.status, failed.originalMemo);
  assert.equal(failed.events.includes("reload"), false);
  assert.ok(failed.events.includes("notice"));

  const missing = extensionActionHarness(null);
  await missing.context.setUserScriptsEnabled(true, "claude");
  await missing.context.setUserScriptEnabled("user:both", true, "claude");
  assert.deepEqual(missing.events, []);

  const noCachedStatus = extensionActionHarness(extensionActionResult(true));
  noCachedStatus.memo.status = null;
  await noCachedStatus.context.setUserScriptsEnabled(true, "claude");
  assert.equal(noCachedStatus.memo.status, null);
  assert.equal(noCachedStatus.state.form.claudeAppExtensions, true);
});

test("后台设置变更事件同步 Claude 和 Computer Use 字段及 revision，保留其它草稿", async () => {
  const effects: ts.ArrowFunction[] = [];
  const visit = (node: ts.Node) => {
    if (ts.isCallExpression(node) && ts.isIdentifier(node.expression) && node.expression.text === "useEffect") {
      const callback = node.arguments[0];
      if (callback && ts.isArrowFunction(callback)) {
        let listens = false;
        const findListener = (candidate: ts.Node) => {
          if (ts.isCallExpression(candidate)
            && ts.isPropertyAccessExpression(candidate.expression)
            && candidate.expression.name.text === "addEventListener"
            && candidate.arguments[0]
            && ts.isIdentifier(candidate.arguments[0])
            && candidate.arguments[0].text === "BACKEND_SETTINGS_CHANGED_EVENT") listens = true;
          ts.forEachChild(candidate, findListener);
        };
        findListener(callback);
        if (listens) effects.push(callback);
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(app);
  assert.equal(effects.length, 1);

  const changed = {
    computerUseMode: "remote",
    computerUseApproval: "always",
    computerUsePip: true,
    claudeAppVoiceInput: true,
    claudeAppLocalization: true,
    claudeAppExtensions: true,
    claudeAppComputerUse: true,
    claudeAppBashTimeout: 900000,
    claudeDesktopLocal: { enabled: true, model: "claude-test", localization: true, voiceInput: true, computerUse: false, backgroundMode: false },
    // Claude 自动接管的开关由 set_claude_auto_takeover 单独写入。
    claudeAppAutoTakeover: true,
    // #2937：记下使用模式也由后端单独写入，表单要跟上，否则下一次整份保存会写回旧值。
    managerAgentFocus: "enhance",
    nativeAuthSelection: { mode: "account", accountRef: "fixture-b" },
    relayProfiles: [{ id: "p", authContents: "rotated" }],
  };
  const draft = {
    revision: 3,
    computerUseMode: "local",
    computerUseApproval: "never",
    computerUsePip: false,
    claudeAppVoiceInput: false,
    claudeAppLocalization: false,
    claudeAppExtensions: false,
    claudeAppComputerUse: false,
    claudeAppBashTimeout: 60000,
    claudeDesktopLocal: { enabled: false, model: "", localization: true, voiceInput: false, computerUse: false, backgroundMode: false },
    claudeAppAutoTakeover: false,
    managerAgentFocus: "",
    nativeAuthSelection: { mode: "account", accountRef: "fixture-a" },
    relayProfiles: [{ id: "p", authContents: "prior" }],
    theme: "unsaved-theme",
    providerDraft: { model: "unsaved-model" },
  };
  const originalDraft = structuredClone(draft);
  const result = {
    status: "ok",
    settings: { ...changed, revision: 4, theme: "saved-theme", providerDraft: { model: "saved-model" } },
  };
  const eventName = "codex-plus:backend-settings-changed";
  const listeners = new Map<string, () => void>();
  const requests: string[] = [];
  const updates: Array<typeof result> = [];
  let form = draft;
  const context = vm.createContext({
    BACKEND_SETTINGS_CHANGED_EVENT: eventName,
    settingsRequestSeqRef: { current: 0 },
    settingsRef: { current: { settings: { ...draft, theme: "saved-theme", providerDraft: { model: "saved-model" } } } },
    isSuccessStatus: (status: string) => status === "ok",
    rebaseSettingsEdits,
    window: {
      addEventListener: (name: string, handler: () => void) => listeners.set(name, handler),
      removeEventListener: (name: string, handler: () => void) => {
        assert.equal(listeners.get(name), handler);
        listeners.delete(name);
      },
    },
    run: async (operation: () => Promise<unknown>) => operation(),
    call: async (command: string) => {
      requests.push(command);
      return result;
    },
    normalizeSettings: (settings: object) => settings,
    setSettings: (value: typeof result) => updates.push(value),
    setSettingsForm: (update: (current: typeof draft) => typeof draft) => { form = update(form); },
  });
  vm.runInContext(transpile(`globalThis.mount = ${effects[0].getText(app)};`), context);
  const cleanup = context.mount() as () => void;
  assert.deepEqual(Array.from(listeners.keys()), [eventName]);
  listeners.get(eventName)!();
  await new Promise<void>((resolve) => setImmediate(resolve));
  assert.deepEqual(requests, ["load_settings"]);
  assert.deepEqual(updates, [result]);
  assert.deepEqual(structuredClone(form), { ...originalDraft, ...changed, revision: 4 });
  assert.equal(form.providerDraft, draft.providerDraft);
  assert.deepEqual(draft, originalDraft);
  cleanup();
  assert.equal(listeners.size, 0);
});

test("「刷新列表」强制重新下载市场清单，其余刷新走缓存", async () => {
  const h = extensionHarness();
  const nodes = elements(h.render("UserScriptsScreen", extensionScreenProps(h, "codex")));
  const refresh = nodes.find((node) => node.type === "MenuItem" && elementText(node) === "刷新列表");
  assert.ok(refresh);
  refresh.props.onClick();
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(h.calls, [["refreshScriptMarket", false, true], ["refreshUserScriptInventory"]]);
  // 后端：force 省略时为 false（用缓存）。
  const commands = readFileSync(new URL("../src-tauri/src/commands.rs", import.meta.url), "utf8");
  assert.match(commands, /pub async fn refresh_script_market\(force: Option<bool>\)[^{]*\{\s*match script_market::cached_market_manifest\(force\.unwrap_or\(false\)\)/);
  assert.match(text, /call<ScriptMarketResult>\("refresh_script_market", \{ force \}\)/);
});

test("市场页签切回时复用已有清单并静默检查更新，重复点当前页签不刷新", () => {
  const h = extensionHarness();
  const props = extensionScreenProps(h, "codex");
  const render = () => elements(h.render("UserScriptsScreen", props));
  render().find((node) => node.type === "CxFilters")!.props.onChange("local");
  render().find((node) => node.type === "CxFilters")!.props.onChange("market");
  const nodes = render();
  const market = nodes.find((node) => node.type === "CommunityExtensionsPanel")!;
  assert.equal(market.props.merged({}).props.packages[0], props.market.market.packages[0]);
  nodes.find((node) => node.type === "CxFilters")!.props.onChange("market");
  assert.deepEqual(h.calls, [["refreshScriptMarket", true]]);
});

test("社区列表重进合并请求，强制刷新后不接受迟到的旧数据，内容未变不重建", async () => {
  const source = readFileSync(new URL("./CommunityExtensionsPanel.tsx", import.meta.url), "utf8");
  const file = ts.createSourceFile("CommunityExtensionsPanel.tsx", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  const panel = file.statements.find((s): s is ts.FunctionDeclaration => ts.isFunctionDeclaration(s) && s.name?.text === "CommunityExtensionsPanel")!;
  const declarations = [...file.statements, ...panel.body!.statements].filter(ts.isVariableStatement)
    .filter((s) => ["cachedListing", "pendingListing", "listingRevision", "load"].includes(s.declarationList.declarations[0].name.getText(file)));
  const requests: Array<(value: object) => void> = [];
  const updates: object[] = [];
  const loading: boolean[] = [];
  const context = vm.createContext({
    request: () => new Promise<object>((resolve) => requests.push(resolve)),
    useCallback: (f: unknown) => f,
    setListing: (value: object) => updates.push(value),
    setLoading: (value: boolean) => loading.push(value),
    setError: (error: string) => assert.equal(error, ""),
    onEntries: () => {},
    errorText: String,
  });
  const load = vm.runInContext(transpile(`${declarations.map((s) => s.getText(file)).join("\n")}\nload;`), context);
  const old = load(false);
  const same = load(false);
  assert.equal(requests.length, 1);
  const forced = load(true);
  const fresh = { enabled: true, entries: [{ repo: "alice/board" }] };
  requests[1](fresh);
  await forced;
  requests[0]({ enabled: true, entries: [] });
  await Promise.all([old, same]);
  assert.deepEqual(updates, [fresh]);
  loading.length = 0;
  const returning = load(false);
  assert.deepEqual(loading, [], "已有清单时不显示阻塞加载态");
  requests[2](structuredClone(fresh));
  await returning;
  assert.deepEqual(updates, [fresh]);
});
