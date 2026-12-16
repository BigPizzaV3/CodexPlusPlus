const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { test } = require("node:test");
const vm = require("node:vm");

const fragment = name => readFileSync(`${__dirname}/renderer-inject/${name}`, "utf8");
const adapter = fragment("62-plugin-market-adapter.js");
const navigation = fragment("40-backend-settings.js");
const entryNavigation = fragment("50-navigation.js");
const scheduler = fragment("98-scan-schedule.js");
const extract = (source, name) => source.match(new RegExp(`^  function ${name}\\([^]*?^  \\}`, "m"))?.[0] || "";

class Element {
  constructor(tag, attrs = {}) {
    this.tagName = tag.toUpperCase(); this.nodeType = 1; this.attrs = { ...attrs };
    this.children = []; this.parentElement = null; this.className = ""; this.dataset = {};
    this.textContent = ""; this.listeners = {}; this.visible = true; this.disabled = false; this.clicks = 0;
  }
  get id() { return this.attrs.id || ""; }
  set id(value) { this.attrs.id = value; }
  get isConnected() { return this.tagName === "DOCUMENT" || !!this.parentElement?.isConnected; }
  get nextSibling() { return this.parentElement?.children[this.parentElement.children.indexOf(this) + 1] || null; }
  get firstElementChild() { return this.children[0] || null; }
  setAttribute(key, value) { this.attrs[key] = value; }
  getAttribute(key) { return this.attrs[key] ?? null; }
  hasAttribute(key) { return Object.hasOwn(this.attrs, key); }
  removeAttribute(key) { delete this.attrs[key]; }
  appendChild(node) { node.remove(); this.children.push(node); node.parentElement = this; return node; }
  insertBefore(node, before) {
    if (node === before) return node;
    node.remove(); const index = before ? this.children.indexOf(before) : -1;
    if (index < 0) this.children.push(node); else this.children.splice(index, 0, node);
    node.parentElement = this; return node;
  }
  remove() { if (this.parentElement) this.parentElement.children = this.parentElement.children.filter(child => child !== this); this.parentElement = null; }
  contains(node) { return node === this || this.children.some(child => child.contains(node)); }
  cloneNode(deep) {
    const next = new Element(this.tagName, this.attrs); next.className = this.className; next.textContent = this.textContent;
    next.dataset = { ...this.dataset }; if (deep) this.children.forEach(child => next.appendChild(child.cloneNode(true))); return next;
  }
  matches(selector) {
    return selector.split(",").some(part => {
      const tokens = part.trim().split(/\s+(?![^[]*\])/); const atom = tokens.pop();
      const tag = atom.match(/^[a-z]+/i)?.[0]; if (tag && this.tagName !== tag.toUpperCase()) return false;
      const id = atom.match(/#([\w-]+)/)?.[1]; if (id && this.id !== id) return false;
      for (const match of atom.matchAll(/\.([\w-]+)/g)) if (!this.className.split(/\s+/).includes(match[1])) return false;
      for (const match of atom.matchAll(/\[([\w-]+)(?:([*]?=)["']([^"']*)["'])?\]/g)) {
        const value = match[1] === "class" ? this.className : this.getAttribute(match[1]);
        if (value === null || (match[2] === "=" && value !== match[3]) || (match[2] === "*=" && !value.includes(match[3]))) return false;
      }
      return !tokens.length || !!this.parentElement?.closest(tokens.join(" "));
    });
  }
  closest(selector) { return this.matches(selector) ? this : this.parentElement?.closest(selector) || null; }
  querySelectorAll(selector) { return this.children.flatMap(child => [...(child.matches(selector) ? [child] : []), ...child.querySelectorAll(selector)]); }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  addEventListener(type, listener) { this.listeners[type] = listener; }
  click() { this.clicks += 1; if (this.clicks > 3) throw new Error("recursive fallback navigation"); this.listeners.click?.({ preventDefault() {}, stopPropagation() {} }); }
}

function fixture(layout = "sidebar") {
  const document = new Element("document");
  document.body = document.appendChild(new Element("body"));
  document.getElementById = id => document.querySelector(`#${id}`);
  document.createElement = tag => new Element(tag);
  const aside = document.body.appendChild(new Element("aside")); aside.className = "app-shell-left-panel";
  const nav = aside.appendChild(new Element("nav", layout === "rail" ? { "data-app-navigation-rail": "" } : { role: "navigation" }));
  const anchor = nav.appendChild(new Element("button", { "data-sidebar-destination": "builtin:home", "aria-label": "Home" }));
  const sidebarAnchor = nav.appendChild(new Element("div", { id: "codex-plus-sidebar-nav" }));
  const calls = [];
  let railRefreshes = 0;
  let pageReturns = 0;
  const extension = node => !!node?.closest('[data-codex-plus-ext], [data-codex-plus-rail], .registered-extension');
  // 注入代次：入口按钮记下建它的代次，同一代复用、更新一代遇到旧代按钮就重建（40-backend-settings.js）。
  const context = vm.createContext({ document, window: { __codexPlusBackendGeneration: 1 }, codexPlusBackendGeneration: 1, Element, HTMLElement: Element,
    codexPlusSidebarPluginMarketId: "codex-plus-sidebar-plugin-market", codexPlusRailPluginMarketId: "codex-plus-rail-plugin-market",
    codexPlusSidebarNavId: "codex-plus-sidebar-nav", codexPlusMenuId: "codex-plus-menu", codexPlusPageClass: "codex-plus-page",
    codexPlusRailNavId: "codex-plus-rail-nav", codexPlusRailExtensionsId: "codex-plus-rail-extensions", codexPlusRailSponsorId: "codex-plus-rail-sponsor", codexPlusRailProviderId: "codex-plus-rail-provider", codexPlusRailRemoteId: "codex-plus-rail-remote", codexPlusRailWeixinId: "codex-plus-rail-weixin", codexPlusRailTasksId: "codex-plus-rail-tasks",
    codexPlusRailSelector: 'nav[data-app-navigation-rail]', codexPlusRailDestinationSelector: "[data-sidebar-destination]",
    codexPlusDefaultExtensionIconPath: "", codexPlusExtensionConstants: { extensionAttribute: "data-codex-plus-ext" },
    codexPlusBackendStatus: { status: "ok" }, codexPlusActiveEntry: () => "", setCodexPlusSidebarNavActive() {},
    returnFromCodexPlusPage() { pageReturns++; }, closeCodexPlusPageAfterNativeNavigation() {}, clearPluginMarketplaceQueryCache() {},
    openCodexPlusPage() {}, openCodexPlusExtensions() {}, openCodexPlusSponsor() {}, openCodexPlusProviderPage() {}, openCodexPlusRemoteControlPage() {}, openCodexPlusWeixinConnectPage() {}, openCodexPlusTaskBoardPage() {},
    // 拓展的图标栏入口随内置入口一起补画，这里只记次数。
    refreshCodexPlusRailNavigation: () => { railRefreshes += 1; },
    attachCodexPlusRailTooltip() {},
    // 侧栏收起时的悬浮卡片随入口一起装（document 级 pointermove），这里不测。
    installCodexPlusNavPeek() {},
    // 每轮扫描顺带重量开着的页面，这里没有页面。
    refreshCodexPlusPagePosition() {},
    markCodexPlusExtensionNode: (node, owner) => node.setAttribute("data-codex-plus-ext", owner),
    isExtensionUiNode: extension,
    visibleElement: node => node.isConnected && node.visible,
    postJson: async (path, payload) => { calls.push({ path, payload }); return { status: "ok" }; },
    selectors: { sidebarThread: "[data-app-action-sidebar-thread-id]", threadTitle: ".thread-title", appHeader: "header",
      archiveNav: "[data-archive-nav]", pluginNavButton: 'nav[role="navigation"] button.h-token-nav-row.w-full', pluginSvgPath: "path[data-plugin-icon]", disabledInstallButton: "[data-disabled-install]" },
    codexPluginMarketplacePatchEnabled: () => false, nodeOrAncestorLooksLikeCodexUserBubble: () => false, nodeLooksLikeCodexUserBubble: () => false,
  });
  const functions = [
    extract(adapter, "codexPlusNativePluginNavigationEntry"), extract(adapter, "openCodexPlusNativePluginMarket"),
    extract(fragment("80-session-share.js"), "escapeHtml"),
    ...["codexPlusNavEntrySpecs", "createCodexPlusSidebarButton", "syncCodexPlusSidebarCustomization", "codexPlusRailTemplateButton", "codexPlusRailPrimaryAnchor", "createCodexPlusRailButton", "installCodexPlusRailNavigation", "installCodexPlusSidebarNavigation", "detachCodexPlusSidebarNavigation", "removeCodexPlusRailNavigation", "codexPlusNavEntryReusable", "codexPlusPageIcons"].map(name => extract(navigation, name)),
    extract(entryNavigation, "installCodexPlusNavigationEntries"),
    ...["scanRelevantSelector", "nodeSelfOrAncestorMatchesScanRelevance", "isScanRelevantNode", "isChatContentMutation", "isVirtualizedTurnMutation", "shouldScheduleScan"].map(name => extract(scheduler, name)),
  ].join("\n");
  vm.runInContext(functions, context);
  const install = () => context.installCodexPlusNavigationEntries();
  const fallback = () => document.getElementById(layout === "rail" ? "codex-plus-rail-plugin-market" : "codex-plus-sidebar-plugin-market");
  const native = (attrs = {}) => nav.appendChild(new Element("button", { "data-sidebar-destination": "builtin:plugins", "aria-label": "Plugins", ...attrs }));
  const legacy = (kind = layout, parent = nav) => {
    const wrapper = parent.appendChild(new Element("div", {
      id: kind === "rail" ? "codex-plus-rail-plugin-market" : "codex-plus-sidebar-plugin-market",
      "data-codex-plus-ext": "builtin-plugin-market",
    }));
    wrapper.appendChild(new Element("button", { "aria-label": "Codex 插件市场" }));
    return wrapper;
  };
  return { document, nav, context, calls, install, fallback, native, legacy, railRefreshes: () => railRefreshes, pageReturns: () => pageReturns };
}

for (const layout of ["sidebar", "rail"]) {
  test(`${layout}: retired injected stores stay absent through late native arrival, removal and repeated scans`, () => {
    const f = fixture(layout);
    const oldRail = f.legacy("rail"), oldSidebar = f.legacy("sidebar");
    f.install();
    assert.ok(!oldRail.isConnected && !oldSidebar.isConnected, "both exact legacy IDs are removed even before native navigation appears");
    assert.ok(!f.fallback());
    for (let index = 0; index < 3; index++) f.install();
    assert.ok(!f.fallback(), "scanning must never recreate a duplicate store button");
    const native = f.native(); f.install(); assert.ok(!f.fallback());
    assert.ok(native.isConnected, "native plugin navigation is preserved");
    native.remove(); f.install(); assert.ok(!f.fallback());
    const rebuilt = f.native(); f.install(); assert.ok(!f.fallback());
    assert.equal(rebuilt.clicks, 0, "scanning must not navigate");
  });

  test(`${layout}: rebuilt navigation removes stale stores and preserves the replacement native entry`, () => {
    const f = fixture(layout); f.install();
    const aside = f.nav.parentElement; f.nav.remove();
    const next = aside.appendChild(new Element("nav", layout === "rail" ? { "data-app-navigation-rail": "" } : { role: "navigation" }));
    const anchor = next.appendChild(new Element("button", { "data-sidebar-destination": "builtin:home", "aria-label": "Home" }));
    const entry = next.appendChild(new Element("div", { id: "codex-plus-sidebar-nav" }));
    const stale = f.legacy(layout, next);
    const install = f.install;
    install(); assert.ok(!f.fallback()); assert.equal(stale.isConnected, false);
    const native = next.appendChild(new Element("button", { "data-sidebar-destination": "plugins" }));
    install(); assert.ok(!f.fallback());
    f.context.openCodexPlusNativePluginMarket(); assert.equal(native.clicks, 1);
  });
}

test("extension/self entries cannot impersonate native plugins or cause recursive clicks", () => {
  const f = fixture();
  const owned = f.native({ "data-codex-plus-ext": "example-script" });
  const registered = f.native(); registered.className = "registered-extension";
  f.install(); assert.ok(!f.fallback());
  f.context.openCodexPlusNativePluginMarket();
  assert.equal(owned.clicks, 0); assert.equal(registered.clicks, 0);
  assert.equal(f.pageReturns(), 1);
  assert.equal(f.calls.length, 1); assert.equal(f.calls[0].path, "/manager/open");
  assert.equal(f.calls[0].payload.page, "pluginMarket");
});

test("legacy injected IDs and non-navigation Plugins buttons cannot masquerade as native", () => {
  const f = fixture();
  const fallback = f.legacy(); fallback.removeAttribute("data-codex-plus-ext");
  const button = fallback.querySelector("button"); button.setAttribute("data-sidebar-destination", "plugins"); button.setAttribute("aria-label", "Plugins");
  const outside = f.document.body.appendChild(new Element("button", { "data-sidebar-destination": "plugins", "aria-label": "Plugins" }));
  f.context.openCodexPlusNativePluginMarket();
  assert.equal(button.clicks, 0); assert.equal(outside.clicks, 0); assert.equal(f.calls.length, 1);
});

test("disabled native navigation does not create a duplicate and activation opens the manager", () => {
  const f = fixture(); const native = f.native(); native.disabled = true;
  f.install(); assert.ok(!f.fallback());
  f.context.openCodexPlusNativePluginMarket(); assert.equal(native.clicks, 0); assert.equal(f.calls.length, 1);
});

test("native activation rechecks rebuilt DOM and never clicks a stale or invisible entry", () => {
  const f = fixture("rail"); const first = f.native();
  f.context.openCodexPlusNativePluginMarket(); assert.equal(first.clicks, 1);
  first.remove(); const next = f.native();
  f.context.openCodexPlusNativePluginMarket(); assert.equal(next.clicks, 1); assert.equal(first.clicks, 1);
  next.visible = false;
  f.context.openCodexPlusNativePluginMarket(); assert.equal(next.clicks, 1); assert.equal(f.calls.length, 1);
});

test("classic navigation without destination attributes recognizes Chinese and English native labels", () => {
  for (const label of ["插件", "Plugins"]) {
    const f = fixture(); const native = f.native(); native.removeAttribute("data-sidebar-destination"); native.setAttribute("aria-label", label);
    f.install(); assert.ok(!f.fallback());
    f.context.openCodexPlusNativePluginMarket(); assert.equal(native.clicks, 1);
  }
});

test("native rail mutations schedule reconciliation while owned fallback writes stay ignored", () => {
  const f = fixture("rail"); f.install();
  assert.equal(f.railRefreshes(), 1, "装上内置 rail 入口时一并补画拓展入口");
  const stale = f.legacy();
  assert.equal(f.context.shouldScheduleScan([{ target: f.nav, addedNodes: [stale], removedNodes: [] }]), false);
  f.install(); assert.equal(stale.isConnected, false);
  assert.equal(f.context.shouldScheduleScan([{ target: f.nav, addedNodes: [], removedNodes: [stale] }]), false);
  const native = f.native();
  assert.equal(f.context.shouldScheduleScan([{ target: f.nav, addedNodes: [native], removedNodes: [] }]), true);
  native.remove();
  assert.equal(f.context.shouldScheduleScan([{ target: f.nav, addedNodes: [], removedNodes: [native] }]), true);
});

test("only the native Plugins entry remains: old buttons are cleaned up, the adapter is kept and third parties get no market routes", () => {
  const extensionApi = fragment("91-extension-api.js");
  const manifest = JSON.parse(fragment("manifest.json"));
  assert.doesNotMatch(navigation, /id: codexPlusRailPluginMarketId, label: "Codex 插件市场"/);
  assert.doesNotMatch(navigation, /\[codexPlusRailPluginMarketId, "plugin-market"\]/);
  assert.doesNotMatch(navigation, /installCodexPlusPluginMarketSidebarNavigation\(/);
  assert.match(entryNavigation, /document\.getElementById\(codexPlusRailPluginMarketId\)\?\.remove\(\)/);
  assert.match(entryNavigation, /document\.getElementById\(codexPlusSidebarPluginMarketId\)\?\.remove\(\)/);
  assert.match(adapter, /function codexPlusNativePluginNavigationEntry\(/);
  assert.match(adapter, /function openCodexPlusNativePluginMarket\(/);
  assert.match(adapter, /native\.click\(\)/);
  assert.doesNotMatch(extensionApi, /["']\/plugin-market\/(?:install|list|install-status)["']/);
  // Codex 里装插件走原生插件页（62 的适配层）；以前那个自己画的插件市场页已删掉。
  assert.ok(!manifest.fragments.some((item) => item.name === "61-plugin-market-ui.js"));
});


test("wide chat history and rail use the same registry through late mount, rebuild, replacement and disposal", () => {
  const f = fixture();
  const { document, nav, context } = f;
  const host = fragment("92-extension-host.js");
  const registry = { navEntries: new Map(), pages: new Map([["board", {}]]) };
  const calls = [];
  let active = "";
  Object.assign(context, {
    codexPlusInjectionStillCurrent: () => true, codexPlusRegistry: registry, codexPlusExtensionRailAttribute: "data-codex-plus-ext-rail",
    codexPlusActiveEntry: () => active,
    openCodexPlusExtensionPage(id) { calls.push(id); active = `ext:${id}`; context.setCodexPlusExtensionNavActive(id); },
    runCodexPlusExtensionCallback: (_, __, cb) => cb(), syncCodexPlusRailNativeSelection() {},
    openCodexPlusTaskBoardPage: () => calls.push("tasks"),
  });
  vm.runInContext([
    extract(fragment("01-registry.js"), "codexPlusExtensionItems"),
    ...["refreshCodexPlusRailNavigation", "codexPlusExtensionRailElementId", "codexPlusExtensionIconMarkup", "setCodexPlusExtensionNavActive"].map(name => extract(host, name)),
  ].join("\n"), context);
  nav.removeAttribute("role");
  nav.setAttribute("aria-label", "聊天历史记录");
  nav.parentElement.className = "";
  const native = nav.appendChild(new Element("button", { "aria-label": "新聊天", id: "new-chat" }));
  native.className = "sidebar-item bg-secondary-ghost-hover before:bg-secondary-ghost-hover browser:hover:bg-secondary-ghost-hover";
  native.setAttribute("aria-current", "page");
  registry.navEntries.set("page", { id: "page", label: "插件", scriptKey: "board", order: 2, pageId: "board" });
  registry.navEntries.set("act", { id: "act", label: "<action>", scriptKey: "actions", order: 1, onActivate: () => calls.push("old") });
  const page = () => document.getElementById("codex-plus-ext-rail-page");
  const action = () => document.getElementById("codex-plus-ext-rail-act");
  const sidebar = () => document.getElementById("codex-plus-sidebar-nav");
  assert.ok(context.shouldScheduleScan([{ target: nav.parentElement, addedNodes: [nav], removedNodes: [] }]));
  f.install();
  const first = page();
  assert.deepEqual(sidebar().children.map(n => (n.querySelector("button") || n).getAttribute("aria-label")),
    ["Codex++", "任务面板", "拓展", "推荐内容", "<action>", "插件"]);
  assert.equal(first.parentElement, sidebar());
  for (const item of sidebar().children) {
    const button = item.querySelector("button") || item;
    assert.equal(button.className, "sidebar-item browser:hover:bg-secondary-ghost-hover");
    assert.equal(button.getAttribute("aria-current"), null);
  }
  assert.equal(first.firstElementChild.id, "");
  assert.equal(first.firstElementChild.getAttribute("data-codex-plus-ext"), "board");
  assert.match(action().firstElementChild.innerHTML, /&lt;action&gt;/);
  assert.equal(context.shouldScheduleScan([{ target: nav, addedNodes: [first], removedNodes: [] }]), false);
  sidebar().children[1].click();
  first.firstElementChild.click();
  f.install();
  assert.equal(page(), first);
  assert.equal(first.firstElementChild.getAttribute("aria-current"), "page");
  sidebar().remove(); f.install();
  assert.notEqual(page(), first);
  assert.equal(page().firstElementChild.getAttribute("aria-current"), "page");
  registry.navEntries.set("act", { ...registry.navEntries.get("act"), onActivate: () => calls.push("new") });
  context.refreshCodexPlusRailNavigation(); action().firstElementChild.click();
  const rail = nav.parentElement.appendChild(new Element("nav", { "data-app-navigation-rail": "" }));
  f.install();
  assert.equal(sidebar(), null);
  assert.equal(page().parentElement, rail);
  assert.equal(page().firstElementChild.getAttribute("aria-current"), "page");
  rail.remove(); f.install();
  assert.equal(page().parentElement, sidebar());
  registry.navEntries.clear(); context.refreshCodexPlusRailNavigation();
  assert.equal(page(), null); assert.equal(action(), null);
  assert.deepEqual(calls, ["tasks", "board", "new"]);
});


test("自定义宽栏只允许三个入口参与编辑，旧数据也不能隐藏或移动推荐内容", () => {
  const ids = ["home", "tasks", "extensions", "sponsor"];
  const rows = new Map(ids.map(id => [id, { hidden: id === "sponsor", style: { order: "9" } }]));
  const wrapper = { querySelector: selector => rows.get(selector.split('"')[1]) };
  const list = { querySelector: () => null, append(node) { this.group = node; } };
  const storage = { order: ["sponsor", "tasks", "other", "tasks"], hidden: ["tasks", "sponsor", "other"] };
  const node = () => ({ children: [], dataset: {}, setAttribute() {}, addEventListener() {}, append(...children) { this.children.push(...children); } });
  let saved;
  const sync = vm.runInNewContext(`(${extract(navigation, "syncCodexPlusSidebarCustomization")})`, {
    codexPlusNavEntrySpecs: () => ids.map(id => ({ id, label: id })), codexPlusRailSponsorId: "sponsor",
    createCodexPlusSidebarButton: spec => ({ ...node(), ...spec }),
    localStorage: { getItem: () => JSON.stringify(storage), setItem: (_, value) => { saved = JSON.parse(value); } },
    document: { querySelector: () => list, createElement: node }, window: { addEventListener() {} },
  });
  sync(wrapper, { querySelectorAll: () => [] });
  assert.equal(rows.get("sponsor").hidden, false);
  assert.equal(rows.get("sponsor").style.order, "");
  assert.equal(rows.get("tasks").hidden, true);
  assert.equal(list.group.dataset.codexPlusExt, "sidebar");
  assert.deepEqual(list.group.children.map(row => row.children[0].id), ["tasks", "home", "extensions"]);
  list.group.children[0].children[0].onActivate();
  assert.deepEqual(saved.hidden, []);
  assert.deepEqual(saved.order, ["tasks", "home", "extensions"]);
});
