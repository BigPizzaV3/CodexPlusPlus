import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../../../assets/inject/renderer-inject.js", import.meta.url), "utf8");
const functions = [
  "codexPlusNativeBackButton", "restoreCodexPlusPageBackButton",
  "syncCodexPlusPageBackButton", "installCodexPlusPageNavigationCloseHandler",
  "closeCodexPlusPageAfterNativeNavigation",
].map((name) => {
  const match = source.match(new RegExp(`^  function ${name}\\([^]*?^  \\}`, "m"));
  assert.ok(match, name);
  return match[0];
}).join("\n");

class Element {
  attributes = new Map<string, string>();
  title = "";
  button: Element | null = null;
  thread = false;
  backIcon = false;
  constructor(attributes: Record<string, string> = {}) {
    Object.entries(attributes).forEach(([key, value]) => this.attributes.set(key, value));
  }
  getAttribute(name: string) { return this.attributes.get(name) ?? null; }
  setAttribute(name: string, value: string) { this.attributes.set(name, value); }
  removeAttribute(name: string) { this.attributes.delete(name); }
  querySelector(_selector: string) { return this.backIcon ? {} : null; }
  closest(selector: string) {
    if (selector === "button") return this.button;
    if (selector === "[data-thread]") return this.thread ? this : null;
    return null;
  }
}

function harness(disabled = false, label = "返回") {
  let pageOpen = true;
  let pageNode = {};
  let closes = 0;
  let navigations = 0;
  const button = new Element({
    "aria-label": label,
    ...(disabled ? { disabled: "", "aria-disabled": "true", tabindex: "-1", "data-disabled": "" } : {}),
  });
  button.button = button;
  let current: Element | null = button;
  const listeners = new Set<Function>();
  const timers = new Map<number, Function>();
  let timerId = 0;
  const context = vm.createContext({
    setTimeout: (callback: Function) => { navigations++; timers.set(++timerId, callback); return timerId; },
    clearTimeout: (id: number) => timers.delete(id),
    window: {
      addEventListener: (_: string, handler: Function) => listeners.add(handler),
      removeEventListener: (_: string, handler: Function) => listeners.delete(handler),
    }, Element, codexPlusPageClass: "page",
    selectors: { appHeader: ".header, .tint", sidebarThread: "[data-thread]" },
    document: {
      querySelector: () => pageOpen ? pageNode : null,
      querySelectorAll: (selector: string) => {
        assert.equal(selector, ".header button, .tint button");
        return current ? [current] : [];
      },
      addEventListener: (_: string, handler: Function) => listeners.add(handler),
      removeEventListener: (_: string, handler: Function) => listeners.delete(handler),
    },
    closeCodexPlusPage: () => {
      closes++;
      pageOpen = false;
      timers.delete(context.window.__codexPlusPageNavigationCloseTimer);
      context.window.__codexPlusPageNavigationCloseTimer = null;
      vm.runInContext("restoreCodexPlusPageBackButton()", context);
    },
    codexPlusNativePageContext: () => ({}),
  });
  vm.runInContext(functions, context);
  const install = () => vm.runInContext("installCodexPlusPageNavigationCloseHandler()", context);
  const click = (target: Element) => {
    const event = { target, prevented: false, stopped: false,
      preventDefault() { this.prevented = true; },
      stopImmediatePropagation() { this.stopped = true; },
    };
    listeners.forEach((listener) => listener(event));
    return event;
  };
  return { button, install, click, listeners, context,
    flushTimers: () => { const pending = [...timers.values()]; timers.clear(); pending.forEach((callback) => callback()); },
    setPage: (open: boolean) => { pageOpen = open; pageNode = {}; },
    setButton: (next: Element | null) => { current = next; },
    counts: () => ({ closes, navigations }),
  };
}

test("Back closes the page without also executing native history navigation", () => {
  const h = harness();
  h.install();
  const icon = new Element();
  icon.button = h.button;
  const event = h.click(icon);
  assert.ok(event.prevented && event.stopped);
  assert.deepEqual(h.counts(), { closes: 1, navigations: 0 });
  assert.equal(h.click(icon).prevented, false);
});

test("a disabled native Back becomes available and restores all original attributes on close", () => {
  const h = harness(true, "Back");
  const initial = [...h.button.attributes];
  h.install();
  h.install();
  assert.equal(h.listeners.size, 1);
  assert.equal(h.button.getAttribute("disabled"), null);
  assert.equal(h.button.getAttribute("aria-disabled"), null);
  assert.equal(h.button.getAttribute("tabindex"), null);
  h.click(h.button);
  assert.deepEqual([...h.button.attributes], initial);
});

test("button replacement restores old state and reacquires the new native control", () => {
  const h = harness(true);
  h.install();
  const replacement = new Element({ "aria-label": "Go back" });
  replacement.button = replacement;
  h.setButton(replacement);
  h.install();
  assert.equal(h.button.getAttribute("disabled"), "");
  assert.ok(h.click(replacement).stopped);
  assert.equal(replacement.getAttribute("disabled"), null);
});

test("missing Back, unrelated clicks and thread navigation keep their existing behavior", () => {
  const h = harness();
  h.setButton(null);
  h.install();
  const other = new Element();
  assert.equal(h.click(other).prevented, false);
  other.thread = true;
  assert.equal(h.click(other).prevented, false);
  assert.deepEqual(h.counts(), { closes: 0, navigations: 1 });
});

test("there is one close implementation, including legacy Back restoration", () => {
  assert.equal([...source.matchAll(/^  function closeCodexPlusPage\(/gm)].length, 1);
  assert.match(source.match(/^  function closeCodexPlusPage\([^]*?^  \}/m)?.[0] ?? "", /restoreCodexPlusPageBackButton\(\)/);
});

test("native navigation keeps its new Back state after deferred page close and intervening scans", () => {
  const h = harness(true);
  h.install();
  const thread = new Element();
  thread.thread = true;
  assert.equal(h.click(thread).prevented, false);
  assert.equal(h.button.getAttribute("disabled"), "");
  for (const name of ["disabled", "aria-disabled", "tabindex", "data-disabled"]) h.button.removeAttribute(name);
  h.install();
  assert.equal(h.context.window.__codexPlusPageBackButtonState, null);
  h.flushTimers();
  assert.deepEqual([...h.button.attributes], [["aria-label", "返回"]]);
  assert.deepEqual(h.counts(), { closes: 1, navigations: 1 });
});

test("pending native navigation does not override a replacement Back button", () => {
  const h = harness();
  h.install();
  vm.runInContext("closeCodexPlusPageAfterNativeNavigation()", h.context);
  const replacement = new Element({ "aria-label": "Back", disabled: "", "aria-disabled": "true" });
  h.setButton(replacement);
  h.install();
  h.flushTimers();
  assert.equal(replacement.getAttribute("disabled"), "");
  assert.equal(replacement.getAttribute("aria-disabled"), "true");
});

test("a navigation timer cannot close a replacement page", () => {
  const h = harness(true);
  h.install();
  vm.runInContext("closeCodexPlusPageAfterNativeNavigation()", h.context);
  h.setPage(true);
  h.flushTimers();
  assert.equal(h.counts().closes, 0);
  h.install();
  assert.equal(h.button.getAttribute("disabled"), null);
});

test("closing and reopening a page cancels pending navigation close", () => {
  const h = harness(true);
  h.install();
  vm.runInContext("closeCodexPlusPageAfterNativeNavigation();closeCodexPlusPage()", h.context);
  h.setPage(true);
  h.install();
  assert.equal(h.button.getAttribute("disabled"), null);
  h.flushTimers();
  assert.equal(h.counts().closes, 1);
});

test("localized Back is identified by its native unmirrored arrow", () => {
  for (const label of ["戻る", "Zurück"]) {
    const h = harness(true, label);
    h.button.backIcon = true;
    h.install();
    assert.equal(h.button.getAttribute("disabled"), null);
    assert.equal(h.click(h.button).stopped, true);
    assert.equal(h.button.getAttribute("disabled"), "");
  }
});

test("the shared close implementation cancels timers before reopening", () => {
  for (const implementation of [source]) {
    const h = harness(true);
    const queryAll = h.context.document.querySelectorAll;
    h.context.document.querySelectorAll = (selector: string) => selector === ".page"
      ? [{ remove: () => h.setPage(false) }] : queryAll(selector);
    h.context.closeCodexPlusTypingEffectDropdown = () => {};
    h.context.setCodexPlusSidebarNavActive = () => {};
    vm.runInContext(implementation.match(/^  function closeCodexPlusPage\([^]*?^  \}/m)![0], h.context);
    h.install();
    vm.runInContext("closeCodexPlusPageAfterNativeNavigation();closeCodexPlusPage()", h.context);
    assert.equal(h.context.window.__codexPlusPageNavigationCloseTimer, null);
    h.setPage(true);
    h.install();
    h.flushTimers();
    assert.ok(h.context.document.querySelector(".page"));
    assert.equal(h.button.getAttribute("disabled"), null);
  }
});

test("selectors.appHeader includes [data-app-shell-titlebar] for new shell back navigation", () => {
  const prelude = readFileSync(new URL("../../../assets/inject/renderer-inject/00-prelude.js", import.meta.url), "utf8");
  const match = prelude.match(/appHeader:\s*'([^']+)'/);
  assert.ok(match, "missing selectors.appHeader in 00-prelude.js");
  assert.match(match[1], /\[data-app-shell-titlebar\]/);
});

test("skips zero-sized placeholder titlebar Back button and unlocks the visible one", () => {
  const h = harness(true, "后退");
  const ghost = new Element({ "aria-label": "后退", disabled: "", "aria-disabled": "true" });
  ghost.button = ghost;
  (ghost as unknown as { getBoundingClientRect: () => Record<string, number> }).getBoundingClientRect =
    () => ({ left: 0, top: 0, width: 0, height: 0, right: 0, bottom: 0 });
  (h.button as unknown as { getBoundingClientRect: () => Record<string, number> }).getBoundingClientRect =
    () => ({ left: 48, top: 8, width: 28, height: 28, right: 76, bottom: 36 });
  h.context.document.querySelectorAll = () => [ghost, h.button];
  h.install();
  assert.equal(ghost.getAttribute("disabled"), "", "0x0 ghost titlebar button should remain untouched");
  assert.equal(h.button.getAttribute("disabled"), null, "visible titlebar Back button should be unlocked");
  const event = h.click(h.button);
  assert.ok(event.prevented && event.stopped);
  assert.deepEqual(h.counts(), { closes: 1, navigations: 0 });
  assert.equal(h.button.getAttribute("disabled"), "");
});

test("mounting a legacy page immediately unlocks Back without waiting for another scan", () => {
  const h = harness(true);
  const parent = { appendChild() {} };
  Object.assign(h.context, { markCodexPlusExtensionNode() {}, observeCodexPlusPageLayout() {} });
  h.context.document.body = parent;
  h.context.document.querySelector = (selector: string) => selector === ".page" ? {} : null;
  vm.runInContext(source.match(/^  function mountCodexPlusPage\([^]*?^  \}/m)![0], h.context);
  h.context.mountCodexPlusPage({ dataset: {}, getAttribute: () => null }, "home");
  assert.equal(h.button.getAttribute("disabled"), null);
});

test("removing the entire workspace cleans detached sections once without a new route", () => {
  const h = harness();
  h.setPage(false);
  const detached = { isConnected: false };
  const cleaned: unknown[] = [];
  h.context.window.__codexPlusPageLayoutTargets = { overlay: detached };
  h.context.document.querySelectorAll = () => [];
  h.context.unmountCodexPlusSettingsSections = (root: unknown) => cleaned.push(root);
  h.context.setCodexPlusSidebarNavActive = () => {};
  vm.runInContext(source.match(/^  function closeCodexPlusPage\([^]*?^  \}/m)![0], h.context);
  const observer = source.match(/window\.__codexSessionDeleteObserver = new MutationObserver\(\(mutations\) => \{([^]*?)\/\/ 先同步藏起/)![1];
  const notify = new Function("window", "runScanStep", "closeCodexPlusPage", "mutations", observer);
  for (let i = 0; i < 2; i++) {
    notify(h.context.window, (step: () => void) => step(), h.context.closeCodexPlusPage, [{ addedNodes: [] }]);
  }
  assert.deepEqual(cleaned, [detached]);
  assert.equal(h.context.window.__codexPlusPageLayoutTargets, null);
});

const extract = (name: string) => source.match(new RegExp(`^  function ${name}\\([^]*?^  \\}`, "m"))![0];
const routeConstants = source.match(/^  const (?:codexPlusNativeActivePage|codexPlusPageVisitHook|codexPlusPagePath) = .*;$/gm)!;

test("the active native memory route is the single source of truth for pages", () => {
  let overlay: { dataset: { codexPlusRoute: string } } | null = null;
  let sequence = 0;
  let closes = 0;
  let pageState = false;
  let location = { pathname: "/", search: "", key: "initial" };
  const render = (entry: string) => { overlay = { dataset: { codexPlusRoute: entry } }; };
  const messages: { type: string; path?: string }[] = [];
  const marker = {
    dataset: { railHomeVisit: location.key },
    "__reactFiber$test": { return: { memoizedProps: { value: { location } } } },
  };
  const context = vm.createContext({
    URLSearchParams, MessageEvent: class { data: unknown; constructor(_: string, init: { data: unknown }) { this.data = init.data; } },
    window: { location: { origin: "app://-" }, dispatchEvent(event: MessageEvent) { messages.push(event.data); },
      removeEventListener() {} },
    document: { querySelector: (selector: string) => selector === ".page" ? overlay : marker,
      documentElement: { matches: () => pageState }, removeEventListener() {} },
    codexPlusPageClass: "page",
    closeCodexPlusPage: () => { closes++; overlay = null; pageState = false; },
    restoreCodexPlusPageBackButton: () => {},
    openCodexPlusPage: () => render("home"), openCodexPlusTaskBoardPage: () => render("tasks"),
    codexPlusExtensionsTab: "extensions", openCodexPlusModal: () => render("extensions"),
    openCodexPlusExtensionPage: (id: string) => { render(`ext:${id}`); return true; },
  });
  const currentEntry = () => overlay?.dataset.codexPlusRoute ?? null;
  vm.runInContext([...routeConstants, ...["codexPlusNativePageContext", "codexPlusPageRoute", "installCodexPlusRailHistory", "navigateCodexPlusPage",
    "syncCodexPlusPageRoute", "installCodexPlusPageNavigationCloseHandler", "returnFromCodexPlusPage"].map(extract)].join("\n"), context);
  const commit = (path: string) => {
    const url = new URL(path, "https://example.com");
    location = { pathname: url.pathname, search: url.search, key: `visit-${++sequence}` };
    marker.dataset.railHomeVisit = location.key;
    marker["__reactFiber$test"].return.memoizedProps.value.location = location;
    vm.runInContext("installCodexPlusPageNavigationCloseHandler()", context);
  };
  for (const entry of ["home", "tasks", "extensions", "ext:example"]) {
    assert.equal(vm.runInContext(`navigateCodexPlusPage(${JSON.stringify(entry)})`, context), true);
    assert.deepEqual({ ...messages.at(-1) }, { type: "navigate-to-route", path: `/?codexPlusPage=${encodeURIComponent(entry)}` });
    commit(messages.at(-1)!.path!);
    assert.equal(currentEntry(), entry);
    assert.equal(vm.runInContext(`navigateCodexPlusPage(${JSON.stringify(entry)})`, context), false);
  }
  for (const [path, entry] of [
    ["/?codexPlusPage=tasks", "tasks"],
    ["/projects", null],
    ["/?codexPlusPage=home", "home"],
    ["/", null],
    ["/plugins/?codexPlusPage=home", null],
    ["/plugins?codexPlusPage=home", null],
    ["/plugins", null],
  ] as const) {
    commit(path);
    assert.equal(currentEntry(), entry);
  }
  commit("/?codexPlusPage=tasks");
  vm.runInContext("returnFromCodexPlusPage()", context);
  assert.equal(messages.at(-1)?.type, "navigate-back");
  assert.equal(currentEntry(), "tasks", "原生历史提交前不直接拆页");
  commit("/settings/general-settings");
  overlay = null;
  for (const state of ["root", "__codexPlusExtensionPageCleanup", "__codexPlusPageLayoutObserver"]) {
    const before = closes;
    pageState = state === "root";
    if (!pageState) context.window[state] = {};
    commit("/plugins");
    assert.equal(closes, before + 1, state);
    delete context.window[state];
    commit("/plugins");
    assert.equal(closes, before + 1, "后续原生扫描不重复清理");
  }
  assert.match(source, /runScanStep\(installCodexPlusPageNavigationCloseHandler\)/);
  assert.match(source, /node\.matches\(codexPlusNativeActivePage\) \|\|\s*\(node\.childElementCount > 0 && node\.querySelector\(codexPlusNativeActivePage\)\)/);
  assert.match(source, /attributeFilter: \[[^\]]*"data-rail-home-visit", "data-app-shell-active-page", "data-tab-id"\]/);
});

test("宽侧栏无 visit 标记时订阅原生历史，连续前进后退不依赖 DOM 变化", () => {
  const listeners = new Set<() => void>();
  const history = {
    active: { history: {} }, navigationOptions() {},
    location: { pathname: "/local/example", search: "" },
    subscribe(callback: () => void) { listeners.add(callback); return () => listeners.delete(callback); },
  };
  const page = { dataset: {}, "__reactFiber$test": { memoizedProps: { value: history } } };
  let overlay: { dataset: { codexPlusRoute: string } } | null = null;
  const current = () => overlay?.dataset.codexPlusRoute ?? null;
  const context = vm.createContext({
    URLSearchParams, codexPlusPageClass: "page", codexPlusExtensionsTab: "extensions",
    document: { querySelector: (s: string) => s === ".page" ? overlay : s === '[data-app-shell-active-page="true"]' ? page : null,
      documentElement: { matches: () => false }, removeEventListener() {} },
    window: { removeEventListener() {} }, runScanStep: (step: () => void) => step(),
    restoreCodexPlusPageBackButton() {},
    closeCodexPlusPage() { overlay = null; },
    openCodexPlusPage() { overlay = { dataset: { codexPlusRoute: "home" } }; },
    openCodexPlusModal() { overlay = { dataset: { codexPlusRoute: "extensions" } }; },
  });
  vm.runInContext([...routeConstants, ...["codexPlusNativePageContext", "codexPlusPageRoute",
    "syncCodexPlusPageRoute", "installCodexPlusPageNavigationCloseHandler"].map(extract)].join("\n"), context);
  context.installCodexPlusPageNavigationCloseHandler();
  context.installCodexPlusPageNavigationCloseHandler();
  assert.equal(listeners.size, 1);
  for (const [path, expected] of [
    ["/?codexPlusPage=home", "home"], ["/local/example", null],
    ["/?codexPlusPage=home", "home"], ["/plugins", null],
    ["/?codexPlusPage=extensions", "extensions"], ["/plugins", null],
    ["/?codexPlusPage=home", "home"], ["/local/example", null],
  ]) {
    const { pathname, search } = new URL(path!, "https://example.org");
    history.location = { pathname, search };
    listeners.forEach(fn => fn());
    assert.equal(current(), expected);
  }
  const next = new Set<() => void>();
  page.__reactFiber$test.memoizedProps.value = { ...history,
    subscribe(callback: () => void) { next.add(callback); return () => next.delete(callback); } };
  context.installCodexPlusPageNavigationCloseHandler();
  assert.equal(listeners.size, 0);
  assert.equal(next.size, 1);
});

test("原生入口与功能页共用访问顺序，恢复入口不会带回旧的前进分支", () => {
  const entry = (pathname: string, search = "") => ({ pathname, search, key: crypto.randomUUID() });
  const root = (destinationId: string, pathname: string) => ({
    destinationId, history: { entries: [entry(pathname)], index: 0, popDelta: 0 },
  });
  const home = root("builtin:home", "/thread/example");
  const scheduled = root("builtin:automations", "/scheduled");
  const plugins = root("builtin:customize", "/plugins");
  const history = {
    roots: [home, scheduled, plugins], active: home,
    selection: { active: home, history: home.history },
    get location() { return this.active.history.entries[this.active.history.index]; },
    publish() { this.selection = { active: this.active, history: this.active.history }; },
  };
  const install = new Function([...routeConstants, extract("codexPlusPageRoute"),
    extract("installCodexPlusRailHistory"), "return installCodexPlusRailHistory;"].join("\n"))();
  install(history);
  install(history);
  const visit = (destination: typeof home) => {
    history.active = destination;
    history.publish();
  };
  const push = (page: string) => {
    const { entries, index } = history.active.history;
    history.active.history = { entries: [...entries.slice(0, index + 1), entry("/", `?codexPlusPage=${page}`)], index: index + 1, popDelta: 0 };
    history.publish();
  };
  const go = (delta: number) => {
    const stack = history.active.history;
    history.active.history = { ...stack, index: stack.index + delta, popDelta: delta };
    history.publish();
    return history.location;
  };
  visit(scheduled);
  push("home");
  push("tasks");
  push("extensions");
  visit(plugins);
  visit(home);
  assert.equal(history.location.pathname, "/thread/example");
  visit(scheduled);
  const { entries, index } = history.active.history;
  assert.deepEqual(entries.map(e => e.search || e.pathname), [
    "/thread/example", "/scheduled", "?codexPlusPage=home", "?codexPlusPage=tasks",
    "?codexPlusPage=extensions", "/plugins", "/thread/example", "/scheduled",
  ]);
  assert.equal(index, entries.length - 1);
  assert.equal(new Set(entries.map(e => e.key)).size, entries.length);
  for (let i = index - 1; i >= 0; i--) assert.equal(go(-1), entries[i]);
  assert.equal(history.active, home);
  for (let i = 1; i <= index; i++) assert.equal(go(1), entries[i]);
  assert.equal(go(-2).pathname, "/plugins");
  assert.equal(history.active, plugins);
  visit(scheduled);
  assert.equal(history.active.history.entries.length, 7);
  assert.equal(history.active.history.index, 6);
  assert.equal(history.location.pathname, "/scheduled");
  const railStack = history.active.history;
  const tab = root("", "/thread/other");
  history.roots.push(tab);
  visit(tab);
  visit(scheduled);
  assert.equal(scheduled.history, railStack, "独立标签页不截断侧栏历史");
  assert.equal(tab.history.entries.length, 1);
});

test("a failing cleanup callback cannot leave the old page active", () => {
  const calls: unknown[] = [];
  const cleanupError = new Error("cleanup");
  const railError = new Error("rail cleanup");
  const window = {
    __codexPlusExtensionPageCleanup: () => { throw cleanupError; },
    __codexPlusExtensionRailClickCleanup: () => { throw railError; },
    __codexPlusPageLayoutObserver: { disconnect: () => calls.push("disconnect") },
    removeEventListener() {},
  };
  const close = new Function("window", "document", "console", "codexPlusPageClass",
    "setCodexPlusSidebarNavActive", "restoreCodexPlusPageBackButton", `
    ${source.match(/^  function closeCodexPlusPage\([^]*?^  \}/m)![0]}
    return closeCodexPlusPage;
  `)(window, { querySelectorAll: () => [] }, { error: (_: string, error: Error) => calls.push(error) },
    "page", (active: boolean) => calls.push(active), () => calls.push("restore"));
  close();
  assert.deepEqual(calls, [cleanupError, railError, "disconnect", false, "restore"]);
  assert.equal(window.__codexPlusExtensionPageCleanup, null);
  assert.equal(window.__codexPlusExtensionRailClickCleanup, null);
  assert.equal(window.__codexPlusPageLayoutObserver, null);
});
