const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { test } = require("node:test");
const vm = require("node:vm");

const fragment = name => readFileSync(`${__dirname}/renderer-inject/${name}`, "utf8");
const backendSettings = fragment("40-backend-settings.js");
const entryNavigation = fragment("50-navigation.js");
const extensionHost = fragment("92-extension-host.js");
const styles = fragment("10-style.js");

const extract = (source, name) => {
  const match = source.match(new RegExp(`^  function ${name}\\([^]*?^  \\}`, "m"));
  assert.ok(match, `missing function ${name}`);
  return match[0];
};

class Element {
  constructor(tag, attrs = {}) {
    this.tagName = tag.toUpperCase();
    this.nodeType = 1;
    this.attrs = { ...attrs };
    this.children = [];
    this.parentElement = null;
    this.className = "";
    this.dataset = {};
    this.textContent = "";
    this.innerHTML = "";
    this.listeners = {};
  }
  get id() { return this.attrs.id || ""; }
  set id(value) { this.attrs.id = value; }
  get isConnected() { return this.tagName === "DOCUMENT" || !!this.parentElement?.isConnected; }
  get nextSibling() { return this.parentElement?.children[this.parentElement.children.indexOf(this) + 1] || null; }
  get firstElementChild() { return this.children[0] || null; }
  setAttribute(key, value) { this.attrs[key] = String(value); }
  getAttribute(key) { return Object.hasOwn(this.attrs, key) ? this.attrs[key] : null; }
  hasAttribute(key) { return Object.hasOwn(this.attrs, key); }
  removeAttribute(key) { delete this.attrs[key]; }
  appendChild(node) { node.remove(); this.children.push(node); node.parentElement = this; return node; }
  insertBefore(node, before) {
    if (node === before) return node;
    node.remove();
    const index = before ? this.children.indexOf(before) : -1;
    if (index < 0) this.children.push(node); else this.children.splice(index, 0, node);
    node.parentElement = this;
    return node;
  }
  remove() {
    if (this.parentElement) this.parentElement.children = this.parentElement.children.filter(child => child !== this);
    this.parentElement = null;
  }
  cloneNode(deep) {
    const next = new Element(this.tagName, this.attrs);
    next.className = this.className;
    next.textContent = this.textContent;
    next.innerHTML = this.innerHTML;
    next.dataset = { ...this.dataset };
    if (deep) this.children.forEach(child => next.appendChild(child.cloneNode(true)));
    return next;
  }
  matches(selector) {
    return selector.split(",").some(part => {
      const tokens = part.trim().split(/\s+(?![^[]*\])/);
      const atom = tokens.pop();
      if (!atom) return false;
      const tag = atom.match(/^[a-z]+/i)?.[0];
      if (tag && this.tagName !== tag.toUpperCase()) return false;
      const id = atom.match(/#([\w-]+)/)?.[1];
      if (id && this.id !== id) return false;
      for (const match of atom.matchAll(/\.([\w-]+)/g)) {
        if (!this.className.split(/\s+/).includes(match[1])) return false;
      }
      for (const match of atom.matchAll(/\[([\w-]+)(?:([*]?=)["']([^"']*)["'])?\]/g)) {
        const value = match[1] === "class" ? this.className : this.getAttribute(match[1]);
        if (value === null || (match[2] === "=" && value !== match[3]) || (match[2] === "*=" && !value.includes(match[3]))) return false;
      }
      return !tokens.length || !!this.parentElement?.closest(tokens.join(" "));
    });
  }
  closest(selector) { return this.matches(selector) ? this : this.parentElement?.closest(selector) || null; }
  querySelectorAll(selector) {
    return this.children.flatMap(child => [
      ...(child.matches(selector) ? [child] : []),
      ...child.querySelectorAll(selector),
    ]);
  }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  addEventListener(type, listener) {
    if (!this.listeners[type]) this.listeners[type] = [];
    this.listeners[type].push(listener);
  }
  dispatchClick() {
    const path = [];
    for (let cur = this; cur; cur = cur.parentElement) path.unshift(cur);
    let stopped = false;
    const event = {
      target: this,
      preventDefault() {},
      stopPropagation() { stopped = true; },
    };
    for (const node of path) {
      for (const fn of node.listeners.click || []) fn(event);
      if (stopped) break;
    }
  }
}

function createHarness() {
  const document = new Element("document");
  document.body = document.appendChild(new Element("body"));
  document.getElementById = id => document.querySelector(`#${id}`);
  document.createElement = tag => new Element(tag);

  const aside = document.body.appendChild(new Element("aside"));
  aside.className = "app-shell-left-panel";
  // 模拟 Codex 26.1212 宽侧栏：无 nav[data-app-navigation-rail]，仅有聊天历史宽侧栏 nav。
  const sidebarNav = aside.appendChild(new Element("nav", { "aria-label": "聊天历史记录" }));
  const nativeGroup = sidebarNav.appendChild(new Element("div"));
  const newChatButton = nativeGroup.appendChild(new Element("button", { "aria-label": "新对话", "data-sidebar-destination": "builtin:home" }));
  newChatButton.className = "h-token-nav-row w-full flex items-center gap-2 px-3 py-2 text-sm native-row";
  const pluginButton = nativeGroup.appendChild(new Element("button", { "aria-label": "插件", "data-sidebar-destination": "builtin:plugins" }));
  pluginButton.className = "h-token-nav-row w-full flex items-center gap-2 px-3 py-2 text-sm native-row";

  const pages = new Map();
  const navEntries = new Map();
  const events = [];
  let activeEntry = "";

  const context = vm.createContext({
    document,
    window: { __codexPlusBackendGeneration: 1 },
    Element,
    HTMLElement: Element,
    codexPlusBackendGeneration: 1,
    codexPlusBackendStatus: { status: "ok" },
    codexPlusSidebarNavId: "codex-plus-sidebar-nav",
    codexPlusSidebarPluginMarketId: "codex-plus-sidebar-plugin-market",
    codexPlusRailPluginMarketId: "codex-plus-rail-plugin-market",
    codexPlusRailNavId: "codex-plus-rail-nav",
    codexPlusRailTasksId: "codex-plus-rail-tasks",
    codexPlusRailExtensionsId: "codex-plus-rail-extensions",
    codexPlusRailSponsorId: "codex-plus-rail-sponsor",
    codexPlusRailProviderId: "codex-plus-rail-provider",
    codexPlusRailRemoteId: "codex-plus-rail-remote",
    codexPlusRailWeixinId: "codex-plus-rail-weixin",
    codexPlusRailSelector: "nav[data-app-navigation-rail]",
    codexPlusRailDestinationSelector: "[data-sidebar-destination]",
    codexPlusMenuId: "codex-plus-menu",
    codexPlusPageClass: "codex-plus-page",
    codexPlusDefaultExtensionIconPath: "",
    codexPlusLogoDataUrl: "",
    codexPlusExtensionConstants: { extensionAttribute: "data-codex-plus-ext" },
    codexPlusExtensionRailAttribute: "data-codex-plus-ext-rail",
    codexPlusRegistry: { pages, navEntries },
    selectors: { pluginSvgPath: "path[data-plugin-icon]", sidebarThread: "[data-thread]" },
    escapeHtml: value => String(value).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;"),
    registerCodexPlusExtensionSelector() {},
    codexPlusExtensionItems: map => Array.from(map.values()).sort((a, b) => (a.order || 0) - (b.order || 0)),
    codexPlusActiveEntry: () => activeEntry,
    syncCodexPlusRailNativeSelection() {},
    refreshCodexPlusPagePosition() {},
    attachCodexPlusRailTooltip() {},
    installCodexPlusNavPeek() {},
    openCodexPlusPage() { activeEntry = "home"; events.push(["open", "home"]); },
    openCodexPlusTaskBoardPage() { activeEntry = "tasks"; events.push(["open", "tasks"]); },
    openCodexPlusExtensions() { activeEntry = "extensions"; events.push(["open", "extensions"]); },
    openCodexPlusSponsor() { activeEntry = "sponsor"; events.push(["open", "sponsor"]); },
    openCodexPlusExtensionPage(pageId) {
      activeEntry = `ext:${pageId}`;
      events.push(["open-ext", pageId]);
      context.setCodexPlusExtensionNavActive(pageId);
    },
    closeCodexPlusPageAfterNativeNavigation() { events.push(["close-native"]); },
    runCodexPlusExtensionCallback(_scriptKey, _label, fn) { fn(); },
  });

  const code = [
    ...["codexPlusFoldedPages", "codexPlusPageIcons", "codexPlusRailTemplateButton", "codexPlusRailPrimaryAnchor",
      "createCodexPlusRailButton", "codexPlusNavEntryReusable", "setCodexPlusSidebarNavActive",
      "installCodexPlusRailNavigation", "installCodexPlusSidebarNavigation",
      "detachCodexPlusSidebarNavigation", "removeCodexPlusRailNavigation"].map(name => extract(backendSettings, name)),
    extract(entryNavigation, "installCodexPlusNavigationEntries"),
    ...["markCodexPlusExtensionNode", "codexPlusExtensionIconMarkup", "setCodexPlusExtensionNavActive",
      "codexPlusExtensionRailElementId", "refreshCodexPlusRailNavigation"].map(name => extract(extensionHost, name)),
  ].join("\n");
  vm.runInContext(code, context);

  return {
    document,
    aside,
    sidebarNav,
    nativeGroup,
    pluginButton,
    newChatButton,
    pages,
    navEntries,
    events,
    context,
    setActiveEntry(value) { activeEntry = value; },
    addRail() {
      const rail = new Element("nav", { "data-app-navigation-rail": "" });
      const tpl = rail.appendChild(new Element("button", { "data-sidebar-destination": "builtin:projects", "aria-label": "Projects" }));
      tpl.className = "rail-btn";
      aside.insertBefore(rail, sidebarNav);
      return rail;
    },
  };
}

test("宽侧栏模式（无 nav[data-app-navigation-rail]）渲染第三方 registerPage 入口并支持点击、选中态与清理 (#3740)", () => {
  const h = createHarness();
  const pageId = "ones:page:board";
  h.pages.set(pageId, { id: pageId, title: "ONES 工作台", scriptKey: "ones" });
  h.navEntries.set("ones:navEntry:board", {
    id: "ones:navEntry:board",
    scriptKey: "ones",
    label: "ONES 工作台",
    icon: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="8"/></svg>',
    pageId,
    order: 1000,
  });
  h.navEntries.set("demo:navEntry:action", {
    id: "demo:navEntry:action",
    scriptKey: "demo",
    label: "快捷动作",
    order: 1001,
    onActivate() { h.events.push(["custom-action"]); },
  });

  h.context.installCodexPlusNavigationEntries();

  const sidebarEntry = h.document.getElementById("codex-plus-sidebar-nav");
  assert.ok(sidebarEntry, "宽侧栏应安装 Codex++ 入口");

  const boardWrapper = h.document.getElementById("codex-plus-ext-rail-ones_navEntry_board");
  const actionWrapper = h.document.getElementById("codex-plus-ext-rail-demo_navEntry_action");
  assert.ok(boardWrapper, "宽侧栏应渲染第三方 registerPage 入口");
  assert.ok(actionWrapper, "宽侧栏应渲染第三方 navEntry 入口");
  assert.equal(boardWrapper.parentElement, h.nativeGroup);
  assert.equal(boardWrapper.getAttribute("data-codex-plus-ext-rail"), "ones:navEntry:board");
  assert.equal(boardWrapper.getAttribute("data-codex-plus-ext-sidebar-nav"), "true");
  assert.equal(boardWrapper.getAttribute("data-codex-plus-ext"), "ones");

  // 顺序：原生插件按钮 -> Codex++ -> ONES 工作台 -> 快捷动作。
  const ids = h.nativeGroup.children.map(child => child.id || child.getAttribute("aria-label"));
  assert.deepEqual(ids, [
    "新对话",
    "插件",
    "codex-plus-sidebar-nav",
    "codex-plus-ext-rail-ones_navEntry_board",
    "codex-plus-ext-rail-demo_navEntry_action",
  ]);

  const boardButton = boardWrapper.querySelector("button");
  assert.ok(boardButton);
  assert.equal(boardButton.getAttribute("aria-label"), "ONES 工作台");
  assert.match(boardButton.innerHTML, /class="codex-plus-sidebar-nav-icon"/);
  assert.match(boardButton.innerHTML, /class="truncate">ONES 工作台<\/span>/);
  assert.equal(boardButton.hasAttribute("data-sidebar-destination"), false);

  // 点击第三方宽侧栏入口应打开对应拓展页，不得被侧栏原生点击监听器误关闭。
  boardButton.dispatchClick();
  assert.deepEqual(h.events, [["open-ext", pageId]]);
  assert.equal(boardWrapper.getAttribute("data-codex-plus-ext-rail-active"), "true");
  assert.equal(boardButton.dataset.active, "true");
  assert.equal(boardButton.getAttribute("aria-current"), "page");

  // 重新扫描宽侧栏后，活跃拓展页的选中态应保留。
  h.context.installCodexPlusNavigationEntries();
  assert.equal(boardWrapper.getAttribute("data-codex-plus-ext-rail-active"), "true");
  assert.equal(boardButton.getAttribute("aria-current"), "page");

  // 点击无 pageId 的自定义 navEntry 应触发 onActivate 且不被误关闭。
  h.events.length = 0;
  actionWrapper.querySelector("button").dispatchClick();
  assert.deepEqual(h.events, [["custom-action"]]);

  // 点击原生侧栏按钮仍正常触发关闭。
  h.events.length = 0;
  h.pluginButton.dispatchClick();
  assert.deepEqual(h.events, [["close-native"]]);

  // 注销后刷新应移除对应入口。
  h.navEntries.delete("ones:navEntry:board");
  h.context.refreshCodexPlusRailNavigation();
  assert.equal(h.document.getElementById("codex-plus-ext-rail-ones_navEntry_board"), null);
  assert.ok(h.document.getElementById("codex-plus-ext-rail-demo_navEntry_action"));
});

test("窄图标栏与宽侧栏动态切换时第三方拓展入口无残留迁移 (#3740)", () => {
  const h = createHarness();
  const pageId = "ones:page:board";
  h.pages.set(pageId, { id: pageId, title: "ONES 工作台", scriptKey: "ones" });
  h.navEntries.set("ones:navEntry:board", {
    id: "ones:navEntry:board",
    scriptKey: "ones",
    label: "ONES 工作台",
    pageId,
    order: 1000,
  });

  // 先宽侧栏模式安装。
  h.context.installCodexPlusNavigationEntries();
  const sidebarExt = h.document.getElementById("codex-plus-ext-rail-ones_navEntry_board");
  assert.ok(sidebarExt);
  assert.equal(sidebarExt.getAttribute("data-codex-plus-ext-sidebar-nav"), "true");

  // 切到图标栏模式：清理宽侧栏节点，迁移进 rail。
  const rail = h.addRail();
  h.context.installCodexPlusNavigationEntries();
  assert.equal(h.document.getElementById("codex-plus-sidebar-nav"), null);
  const railExt = h.document.getElementById("codex-plus-ext-rail-ones_navEntry_board");
  assert.ok(railExt);
  assert.equal(railExt.parentElement, rail);
  assert.equal(railExt.getAttribute("data-codex-plus-ext-sidebar-nav"), null);
  assert.match(railExt.querySelector("button").innerHTML, /codex-plus-rail-icon/);

  // 图标栏消失回退宽侧栏：清理 rail 节点，恢复到宽侧栏。
  rail.remove();
  h.context.installCodexPlusNavigationEntries();
  const backToSidebar = h.document.getElementById("codex-plus-ext-rail-ones_navEntry_board");
  assert.ok(backToSidebar);
  assert.equal(backToSidebar.parentElement, h.nativeGroup);
  assert.equal(backToSidebar.getAttribute("data-codex-plus-ext-sidebar-nav"), "true");
  assert.match(backToSidebar.querySelector("button").innerHTML, /codex-plus-sidebar-nav-icon/);
});

test("样式表为宽侧栏第三方拓展入口复用原生侧栏图标与选中态样式 (#3740)", () => {
  assert.match(styles, /\[data-codex-plus-ext-sidebar-nav="true"\]\s+\.codex-plus-sidebar-nav-icon/);
  assert.match(styles, /\[data-codex-plus-ext-sidebar-nav="true"\]\s+button\[data-active="true"\]/);
});
