import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const renderer = readFileSync(new URL("../../../assets/inject/renderer-inject.js", import.meta.url), "utf8");
const extract = (name: string) => {
  const body = renderer.match(new RegExp(`^  function ${name}\\([^]*?^  \\}`, "m"))?.[0];
  assert.ok(body, name);
  return body;
};

const sessionId = "thread-12345678";
type Anchor = { key: string; block: number; offset: number };
type Entry = { top: number; scrollHeight: number; clientHeight: number; at: number; atBottom?: boolean; anchor?: Anchor };

function fixture(entry?: Entry) {
  const stored = new Map<string, string>();
  if (entry) stored.set("codexThreadScroll", JSON.stringify({ version: "1", entries: { [sessionId]: entry } }));
  stored.set("settings", JSON.stringify({ threadScrollRestore: true }));
  const timers = new Map<number, { delay: number; run: () => void }>();
  const scrollListeners = new Set<() => void>();
  let nextTimer = 0;
  let currentSessionId = sessionId;
  const scroller = {
    scrollHeight: 20000, clientHeight: 1000, clientWidth: 900, scrollTop: 19000, direction: "column",
    scrollTo({ top }: { top: number }) { this.scrollTop = top; },
    getBoundingClientRect() { return { top: 0, left: 0, width: this.clientWidth, height: this.clientHeight }; },
    offsetHeight: 1000,
    querySelector(selector: string): object | null { return selector === "[data-above-composer-conversation-id]" ? null : {}; },
    closest(_selector: string): object | null { return null; },
    contains(node: unknown) { return node === this; },
    addEventListener(_name: string, listener: () => void) { scrollListeners.add(listener); },
    removeEventListener(_name: string, listener: () => void) { scrollListeners.delete(listener); },
  };
  const context = vm.createContext({
    window: {},
    document: { scrollingElement: {}, documentElement: {}, body: {}, visibilityState: "visible", elementFromPoint: () => null },
    innerWidth: 1920, innerHeight: 1080, CSS: { escape: (value: string) => value },
    localStorage: {
      getItem: (key: string) => stored.get(key) ?? null,
      setItem: (key: string, value: string) => stored.set(key, value),
      removeItem: (key: string) => stored.delete(key),
    },
    codexPlusBackendSettings: { enhancementsEnabled: true } as Record<string, unknown>,
    codexPlusBackendSettingsLoaded: false,
    codexPlusSettingsKey: "settings", conversationViewDefaultWidth: 900,
    codexThreadScrollKey: "codexThreadScroll", codexThreadScrollVersion: "1",
    codexThreadScrollMaxEntries: 120, codexThreadScrollSaveThrottleMs: 120,
    codexThreadScrollRestoreWindowMs: 3200, codexThreadScrollRestoreDelaysMs: [0, 80, 220],
    codexThreadScrollUserIntentWindowMs: 1200, codexThreadScrollStreamGraceMs: 12000,
    codexThreadScrollListenerVersion: "7",
    codexThreadScrollAnchorBlocks: "p, pre, li, h1, h2, h3, h4, h5, h6, table, blockquote",
    sessionKey: (id: string) => id,
    currentSessionRef: () => ({ session_id: currentSessionId }),
    currentThreadScroller: () => scroller,
    getComputedStyle: () => ({ flexDirection: scroller.direction }),
    setTimeout: (run: () => void, delay: number) => {
      const id = ++nextTimer;
      timers.set(id, { delay, run });
      return id;
    },
    clearTimeout: (id: number) => timers.delete(id),
  });
  const settingsStart = renderer.indexOf("  function defaultCodexPlusSettings()");
  const settingsEnd = renderer.indexOf("  // Dream skin runtime", settingsStart);
  assert.ok(settingsStart >= 0 && settingsEnd > settingsStart);
  const names = [
    "finiteNonNegativeNumber", "finiteScrollNumber", "validThreadScrollSessionKey",
    "normalizedCodexThreadUuid", "currentThreadScrollSessionId",
    "markThreadScrollTurnActive", "clearThreadScrollTurnActive", "threadScrollTurnActive",
    "codexEventThreadKey", "clearThreadScrollRestoreForTurnStart", "scrollerViewportTop",
    "readThreadScrollEntries", "writeThreadScrollEntries", "threadScrollRuntime",
    "clearThreadScrollRestoreTimers", "clearThreadScrollSyncTimers", "clearThreadScrollRestoreLock",
    "cancelThreadScrollRestoreForUserIntent", "userScrollIntentActive", "threadScrollRestoreCancelledForSession",
    "activeThreadScrollRestoreLock", "currentThreadScrollRestoreLock", "threadScrollIsReversed", "threadScrollRange",
    "startThreadScrollRestoreLock", "prepareThreadScrollRestoreLock", "threadScrollTargetTop",
    "threadScrollNearBottom", "threadScrollGuardScroller", "shouldBlockThreadScrollAutobottom",
    "shouldBlockThreadScrollIntoView",
    "bindThreadScrollListener", "saveThreadScrollPositionNow", "scheduleThreadScrollSave",
    "restoreThreadScrollAfterProgrammaticScroll",
    "restoreThreadScrollPosition", "scheduleThreadScrollRestore", "syncThreadScrollState",
    "scheduleThreadScrollSyncAttempts", "captureThreadScrollNavigation",
    "handleThreadScrollVisibilityChange", "scheduleThreadScrollSync",
  ];
  if (renderer.includes("  function threadScrollRestoreEnabled(")) names.push("threadScrollRestoreEnabled");
  if (renderer.includes("  function captureThreadScrollAnchor(")) names.push("captureThreadScrollAnchor");
  vm.runInContext([renderer.slice(settingsStart, settingsEnd), ...names.map(extract)].join("\n"), context);
  const flushTimers = () => {
    while (timers.size) {
      const [id, timer] = [...timers.entries()].sort((a, b) => a[1].delay - b[1].delay || a[0] - b[0])[0];
      timers.delete(id);
      timer.run();
    }
  };
  return {
    context, scroller, stored, timers, scrollListeners, flushTimers,
    setSessionId: (value: string) => { currentSessionId = value; },
  };
}

const reading: Entry = { top: 2000, scrollHeight: 6000, clientHeight: 1000, at: 1 };
const bottom: Entry = { top: 5000, scrollHeight: 6000, clientHeight: 1000, at: 1 };

test("mounted conversation identity wins while the sidebar still selects the previous thread", () => {
  const { context, scroller } = fixture(reading);
  const mounted = "11111111-1111-4111-8111-111111111111";
  scroller.querySelector = (selector) => selector === "[data-above-composer-conversation-id]"
    ? { getAttribute: () => mounted } : null;
  assert.equal(context.currentThreadScrollSessionId(), mounted);
});

test("a newly mounted thread restores synchronously, before timer-driven scans", () => {
  const { context, scroller, flushTimers } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  assert.equal(scroller.scrollTop, reading.top);
  flushTimers();
  assert.equal(scroller.scrollTop, reading.top);
});

test("native middle-position compensation is corrected in the scroll frame, but user intent wins", () => {
  const { context, scroller, scrollListeners, flushTimers } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  flushTimers();
  scroller.scrollTop = reading.top - 189;
  for (const listener of scrollListeners) listener();
  assert.equal(scroller.scrollTop, reading.top, "no delayed second visible position");
  context.cancelThreadScrollRestoreForUserIntent(sessionId);
  scroller.scrollTop = reading.top - 120;
  for (const listener of scrollListeners) listener();
  assert.equal(scroller.scrollTop, reading.top - 120);
});

test("post-scroll correction is scoped to the active scroller and preserves native return values", () => {
  const { context, scroller, flushTimers } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  flushTimers();
  scroller.scrollTop = 1811;
  context.restoreThreadScrollAfterProgrammaticScroll({});
  assert.equal(scroller.scrollTop, 1811);
  context.restoreThreadScrollAfterProgrammaticScroll(scroller);
  assert.equal(scroller.scrollTop, reading.top);
  context.threadScrollRuntime().applyingRestore = true;
  scroller.scrollTop = 1811;
  context.restoreThreadScrollAfterProgrammaticScroll(scroller);
  assert.equal(scroller.scrollTop, 1811, "our own scrollTo must not recurse");
  assert.match(extract("installThreadScrollProgrammaticScrollGuard"), /const result = originals\.elementScrollTo\.apply\(this, args\);\s*if \(top != null\) window\.__codexThreadScrollHandlers\?\.didScroll\?\.\(this\);\s*return result;/);
});

function anchorFixture(entry?: Entry) {
  const result = fixture(entry);
  const { context, scroller } = result;
  const geometry = { top: 2050, scale: 1, mounted: true };
  const block = {
    getBoundingClientRect: () => ({ top: (geometry.top - scroller.scrollTop) * geometry.scale, height: 100 * geometry.scale }),
  };
  const unit = {
    getAttribute: () => "message-123",
    querySelectorAll: () => [block],
    contains: (element: unknown) => element === block,
    getBoundingClientRect: block.getBoundingClientRect,
  };
  const hit = { closest: (selector: string) => selector === "[data-content-search-unit-key]" ? unit : block };
  scroller.contains = (element) => element === scroller || element === unit;
  scroller.querySelector = (selector) => selector === "[data-above-composer-conversation-id]"
    ? null : geometry.mounted ? unit : null;
  scroller.getBoundingClientRect = () => ({ top: 0, left: 0, width: 900 * geometry.scale, height: 1000 * geometry.scale });
  context.document.elementFromPoint = () => geometry.mounted ? hit : null;
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  return { ...result, geometry };
}

test("reading anchor survives storage, lock creation and content growth above the paragraph", () => {
  const { context, scroller, geometry, flushTimers } = anchorFixture({
    ...reading, anchor: { key: "message-123", block: 0, offset: 50 },
  });
  geometry.top += 1200;
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(scroller.scrollTop, 3200);
  geometry.top += 430;
  context.restoreThreadScrollPosition(sessionId);
  assert.equal(scroller.scrollTop, 3630, "later reflow inside the same message preserves its paragraph");
});

test("DOM synchronization corrects an active anchor without renewing its restore lock", () => {
  const { context, scroller, geometry, flushTimers } = anchorFixture({
    ...reading, anchor: { key: "message-123", block: 0, offset: 50 },
  });
  context.syncThreadScrollState();
  flushTimers();
  const lock = context.threadScrollRuntime().restoreLock;
  geometry.top += 136;
  context.syncThreadScrollState();
  assert.equal(scroller.scrollTop, 2136);
  assert.equal(context.threadScrollRuntime().restoreLock, lock);
});

test("resume captures the current paragraph and accounts for window zoom", () => {
  for (const scale of [1, 1.25]) {
    const { context, scroller, geometry, stored, flushTimers } = anchorFixture();
    geometry.scale = scale;
    context.syncThreadScrollState();
    context.cancelThreadScrollRestoreForUserIntent(sessionId);
    scroller.scrollTop = 2000;
    context.document.visibilityState = "hidden";
    context.handleThreadScrollVisibilityChange();
    const saved = JSON.parse(stored.get("codexThreadScroll")!).entries[sessionId];
    assert.deepEqual(saved.anchor, { key: "message-123", block: 0, offset: 50 });
    geometry.top += 700;
    scroller.scrollTop = 0;
    context.document.visibilityState = "visible";
    context.handleThreadScrollVisibilityChange();
    flushTimers();
    assert.equal(scroller.scrollTop, 2700);
    context.cancelThreadScrollRestoreForUserIntent(sessionId);
    scroller.scrollTop = 2600;
    geometry.top += 500;
    context.restoreThreadScrollPosition(sessionId);
    assert.equal(scroller.scrollTop, 2600, "manual scrolling cancels content correction too");
  }
});

test("bottom alignment takes priority over an anchor", () => {
  const { context, scroller, flushTimers } = anchorFixture({
    ...bottom, atBottom: true, anchor: { key: "message-123", block: 0, offset: 50 },
  });
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(scroller.scrollTop, 19000);
});

test("an unmounted anchor uses saved pixels until its message returns", () => {
  const { context, scroller, geometry, flushTimers } = anchorFixture({
    ...reading, anchor: { key: "message-123", block: 0, offset: 50 },
  });
  geometry.mounted = false;
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(scroller.scrollTop, 2000);
  geometry.mounted = true;
  geometry.top += 700;
  context.restoreThreadScrollPosition(sessionId);
  assert.equal(scroller.scrollTop, 2700);
});

test("unchanged scroll geometry still refreshes a moved reading anchor", () => {
  const { context, scroller, geometry, stored } = anchorFixture();
  scroller.scrollTop = 2000;
  context.saveThreadScrollPositionNow(sessionId, scroller);
  geometry.top += 30;
  context.saveThreadScrollPositionNow(sessionId, scroller);
  assert.equal(JSON.parse(stored.get("codexThreadScroll")!).entries[sessionId].anchor.offset, 80);
});

test("invalid persisted anchors do not discard valid legacy positions", () => {
  for (const anchor of [null, {}, { key: "message-123", block: -2, offset: 50 },
    { key: "message-123", block: 0, offset: "50" }]) {
    const { context, scroller, flushTimers } = anchorFixture({ ...reading, anchor } as Entry);
    context.syncThreadScrollState();
    flushTimers();
    assert.equal(scroller.scrollTop, 2000);
  }
});

test("resume preserves the pre-hide position across the observed zero-width collapse", () => {
  for (const top of [66699, 12000]) {
    const { context, scroller, stored, flushTimers } = fixture();
    context.codexPlusBackendSettingsLoaded = true;
    context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
    context.syncThreadScrollState();
    context.cancelThreadScrollRestoreForUserIntent(sessionId);
    Object.assign(scroller, { scrollHeight: 67631, clientHeight: 932, scrollTop: top });
    context.document.visibilityState = "hidden";
    context.handleThreadScrollVisibilityChange();
    Object.assign(scroller, { scrollHeight: 32, clientHeight: 32, clientWidth: 0, scrollTop: 0 });
    context.saveThreadScrollPositionNow();
    context.document.visibilityState = "visible";
    context.currentThreadScroller = () => null;
    context.handleThreadScrollVisibilityChange();
    flushTimers();
    assert.equal(JSON.parse(stored.get("codexThreadScroll")!).entries[sessionId].top, top);
    Object.assign(scroller, { scrollHeight: 124844, clientHeight: 932, clientWidth: 1531 });
    context.currentThreadScroller = () => scroller;
    context.saveThreadScrollPositionNow();
    context.syncThreadScrollState();
    flushTimers();
    assert.equal(scroller.scrollTop, top === 66699 ? 123912 : top);
    assert.equal(context.threadScrollRuntime().resumeSessionId, "");
  }
});

test("new user intent cancels pending resume recovery", () => {
  const { context, scroller, flushTimers } = fixture();
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  context.document.visibilityState = "hidden";
  context.handleThreadScrollVisibilityChange();
  context.document.visibilityState = "visible";
  context.currentThreadScroller = () => null;
  context.handleThreadScrollVisibilityChange();
  context.cancelThreadScrollRestoreForUserIntent(sessionId);
  context.currentThreadScroller = () => scroller;
  scroller.scrollTop = 1234;
  flushTimers();
  context.syncThreadScrollState();
  assert.equal(scroller.scrollTop, 1234);
});

test("resume does not restore another session or run while disabled", () => {
  for (const mode of ["navigate", "disabled"]) {
    const { context, scroller, setSessionId, flushTimers } = fixture();
    context.codexPlusBackendSettingsLoaded = true;
    context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
    context.syncThreadScrollState();
    context.document.visibilityState = "hidden";
    context.handleThreadScrollVisibilityChange();
    if (mode === "navigate") setSessionId("thread-87654321");
    else context.codexPlusBackendSettings.codexAppThreadScrollRestore = false;
    context.document.visibilityState = "visible";
    scroller.scrollTop = 1234;
    context.handleThreadScrollVisibilityChange();
    context.syncThreadScrollState();
    flushTimers();
    assert.equal(scroller.scrollTop, 1234);
    assert.equal(context.threadScrollRuntime().resumeSessionId, "");
  }
});

test("navigation waits for a visible scroller even when it mounts after restore retries", () => {
  const { context, scroller, flushTimers } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.currentThreadScroller = () => null;
  context.syncThreadScrollState();
  flushTimers();
  context.currentThreadScroller = () => scroller;
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(scroller.scrollTop, reading.top);
});

test("temporarily hiding the active scroller does not create another navigation", () => {
  const { context, scroller, flushTimers } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  flushTimers();
  context.clearThreadScrollRestoreLock();
  scroller.scrollTop = 17000;
  context.currentThreadScroller = () => null;
  context.syncThreadScrollState();
  context.currentThreadScroller = () => scroller;
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(scroller.scrollTop, 17000);
  assert.equal(context.threadScrollRuntime().restoreLock, null);
});

test("a resume light scan does not replay an old position or renew its restore lock", () => {
  const { context, scroller, stored, flushTimers } = fixture(reading);
  const scans: Array<() => void> = [];
  let now = 10000;
  Object.assign(context, {
    Date: { now: () => now },
    updateThreadScrollHandlers() {},
    installThreadScrollProgrammaticScrollGuard() {},
    installThreadScrollNavigationCapture() {},
    installThreadScrollUserIntentCapture() {},
    installThreadScrollRouteHooks() {},
    scheduleDeferredScan() {},
    runScanStep: (fn: () => void) => fn(),
  });
  vm.runInContext([
    extract("scheduleThreadScrollSync"), extract("codexPlusAlignWith"),
    extract("codexPlusThreadScrollRestoreExtension"),
  ].join("\n"), context);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.codexPlusThreadScrollRestoreExtension({
    onScan: (fn: () => void) => scans.push(fn),
    on() {},
    effect: (fn: () => () => void) => fn(),
  });
  scans[0]();
  flushTimers();
  assert.equal(scroller.scrollTop, reading.top, "initial navigation still restores");
  const expiresAt = context.threadScrollRuntime().restoreLock.expiresAt;
  now += 1000;
  scans[0]();
  flushTimers();
  assert.equal(context.threadScrollRuntime().restoreLock.expiresAt, expiresAt, "scans cannot extend navigation ownership");
  now += 5000;
  scroller.scrollTop = 17000;
  // A resume scan can run before the throttled scroll save.
  scans[0]();
  flushTimers();
  assert.equal(scroller.scrollTop, 17000);
  context.saveThreadScrollPositionNow();
  assert.equal(JSON.parse(stored.get("codexThreadScroll")!).entries[sessionId].top, 17000);
});

function scrollClickFixture(context: vm.Context, scroller: ReturnType<typeof fixture>["scroller"]) {
  const listeners = new Map<string, (event: object) => void>();
  const root = {};
  const otherRoot = {};
  const footer = {};
  scroller.closest = (selector) => selector === "[data-request-input-activity-root]" ? root : null;
  context.document.addEventListener = (name: string, handler: (event: object) => void) => listeners.set(name, handler);
  context.document.removeEventListener = () => {};
  context.selectors = { sidebarThread: "[data-sidebar-thread]" };
  vm.runInContext([
    extract("eventTargetsActiveThreadScroller"), extract("markThreadScrollUserIntent"),
    extract("installThreadScrollNavigationCapture"),
  ].join("\n"), context);
  context.window.__codexThreadScrollHandlers = {
    markUserIntent: context.markThreadScrollUserIntent,
    captureNavigation: () => {},
  };
  context.installThreadScrollNavigationCapture();
  const target = ({ sameRoot = true, inFooter = true, arrow = true, dialog = false, icon = false } = {}) => {
    const button = {
      classList: { contains: (name: string) => arrow && name === "group/scroll-to-bottom" },
      closest: (selector: string) => {
        if (selector === "[data-request-input-activity-root]") return sameRoot ? root : otherRoot;
        if (selector === "[data-thread-scroll-footer], .conversation-footer") return inFooter ? footer : null;
        if (selector === "dialog, [role='dialog']") return dialog ? {} : null;
        if (selector === "button") return button;
        return null;
      },
    };
    return icon ? { closest: (selector: string) => selector === "button" ? button : null } : button;
  };
  return {
    click: (element: object) => listeners.get("click")!({ type: "click", target: element }),
    target,
  };
}

test("native bottom-button clicks cancel pending restores and persist the bottom", () => {
  for (const icon of [false, true]) {
    const { context, scroller, stored, scrollListeners, flushTimers } = fixture(reading);
    context.codexPlusBackendSettingsLoaded = true;
    context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
    const { click, target } = scrollClickFixture(context, scroller);
    context.syncThreadScrollState();
    assert.ok(context.threadScrollRuntime().restoreLock);
    click(target({ icon }));
    assert.equal(context.threadScrollRuntime().restoreLock, null);
    assert.equal(context.shouldBlockThreadScrollAutobottom(scroller, 19000), false);
    scroller.scrollTo({ top: 19000 });
    for (const listener of scrollListeners) listener();
    flushTimers();
    context.syncThreadScrollState(true);
    flushTimers();
    assert.equal(scroller.scrollTop, 19000);
    assert.equal(JSON.parse(stored.get("codexThreadScroll")!).entries[sessionId].atBottom, true);
  }
});

test("clicks on unrelated controls or another pane leave the pending restore intact", () => {
  for (const options of [{ arrow: false }, { inFooter: false }, { sameRoot: false }, { dialog: true }]) {
    const { context, scroller, flushTimers } = fixture(reading);
    context.codexPlusBackendSettingsLoaded = true;
    context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
    const { click, target } = scrollClickFixture(context, scroller);
    context.syncThreadScrollState();
    click(target(options));
    assert.ok(context.threadScrollRuntime().restoreLock, JSON.stringify(options));
    flushTimers();
    assert.equal(scroller.scrollTop, reading.top, JSON.stringify(options));
  }
});

test("a bottom-button click cancels the visible session even while the previous session is active", () => {
  const nextId = "thread-87654321";
  const { context, scroller, stored, setSessionId, flushTimers } = fixture(reading);
  stored.set("codexThreadScroll", JSON.stringify({ version: "1", entries: {
    [sessionId]: reading, [nextId]: reading,
  } }));
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  const { click, target } = scrollClickFixture(context, scroller);
  context.syncThreadScrollState();
  setSessionId(nextId);
  click(target({ icon: true }));
  scroller.scrollTo({ top: 19000 });
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(scroller.scrollTop, 19000);
  assert.equal(context.threadScrollRuntime().userCancelledRestoreSessionId, nextId);
});

test("bottom-button clicks respect unloaded settings and inactive enhancements", () => {
  for (const state of ["waiting", "disabled", "enhancements", "builtin"]) {
    const { context, scroller, flushTimers } = fixture(reading);
    if (state === "disabled") {
      context.codexPlusBackendSettingsLoaded = true;
      context.codexPlusBackendSettings.codexAppThreadScrollRestore = false;
    } else if (state === "enhancements") {
      context.codexPlusBackendSettings.enhancementsEnabled = false;
    } else if (state === "builtin") {
      context.__codexPlusBuiltinInactive = new Set(["thread-scroll-restore"]);
    }
    const { click, target } = scrollClickFixture(context, scroller);
    context.syncThreadScrollState();
    click(target({ icon: true }));
    if (state === "disabled" || state === "enhancements" || state === "builtin") {
      assert.equal(context.threadScrollRuntime().userScrollIntentUntil, 0, state);
      continue;
    }
    assert.equal(context.threadScrollRuntime().userCancelledRestoreSessionId, sessionId, state);
    scroller.scrollTo({ top: 19000 });
    if (state === "waiting") {
      context.codexPlusBackendSettingsLoaded = true;
      context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
    }
    context.syncThreadScrollState(true);
    flushTimers();
    assert.equal(scroller.scrollTop, 19000, state);
  }
});

test("selects the visible thread scroller when a hidden conversation remains mounted", () => {
  const hidden = { isConnected: true, clientWidth: 0, clientHeight: 0 };
  const visible = { isConnected: true, clientWidth: 900, clientHeight: 720 };
  const document = {
    querySelector: () => hidden,
    querySelectorAll: () => [hidden, visible],
  };
  const context = vm.createContext({ document });
  vm.runInContext(extract("currentThreadScroller"), context);
  assert.equal(context.currentThreadScroller(), visible);
  document.querySelectorAll = () => [hidden];
  assert.equal(context.currentThreadScroller(), null);
});

test("identifies the visible conversation when its sidebar row is absent", () => {
  const { context, scroller, flushTimers, setSessionId } = fixture(reading);
  const visibleId = "01a18420-78e4-79c1-8ef2-9e0ce9fc61aa";
  const marker = (id: string, width: number) => ({
    getAttribute: () => id,
    closest: () => ({ getBoundingClientRect: () => ({ width }) }),
  });
  context.document.querySelectorAll = () => [
    marker("01a18420-78e4-79c1-8ef2-9e0ce9fc61ab", 0),
    marker(visibleId, 900),
  ];
  vm.runInContext([extract("normalizedCodexThreadUuid"), extract("codexPlusCurrentSessionId")].join("\n"), context);
  setSessionId("");
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = false;
  scroller.scrollTop = 2000;
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(context.threadScrollRuntime().activeSessionId, visibleId);
  assert.equal(scroller.scrollTop, 2000);
});

test("restores a saved reading position when the visible composer identifies the conversation", () => {
  const { context, scroller, stored, flushTimers, setSessionId } = fixture();
  const visibleId = "01a18420-78e4-79c1-8ef2-9e0ce9fc61aa";
  stored.set("codexThreadScroll", JSON.stringify({ version: "1", entries: { [visibleId]: reading } }));
  context.document.querySelectorAll = () => [{
    getAttribute: () => visibleId,
    closest: () => ({ getBoundingClientRect: () => ({ width: 900 }) }),
  }];
  vm.runInContext([extract("normalizedCodexThreadUuid"), extract("codexPlusCurrentSessionId")].join("\n"), context);
  setSessionId("");
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(context.threadScrollRuntime().activeSessionId, visibleId);
  assert.equal(scroller.scrollTop, reading.top);
});

test("does not use a hidden composer to identify the current conversation", () => {
  const { context, setSessionId } = fixture(reading);
  context.document.querySelectorAll = () => [{
    getAttribute: () => "01a18420-78e4-79c1-8ef2-9e0ce9fc61aa",
    closest: () => ({ getBoundingClientRect: () => ({ width: 0 }) }),
  }];
  vm.runInContext([extract("normalizedCodexThreadUuid"), extract("codexPlusCurrentSessionId")].join("\n"), context);
  setSessionId("");
  context.syncThreadScrollState();
  assert.equal(context.threadScrollRuntime().activeSessionId, "");
});

test("missing, partial, or disabled backend settings cannot restore, save, or block native scrolling", () => {
  for (const [loaded, setting] of [[false, undefined], [true, undefined], [true, false]] as const) {
    const { context, scroller, stored, flushTimers } = fixture(reading);
    context.codexPlusBackendSettingsLoaded = loaded;
    if (setting !== undefined) context.codexPlusBackendSettings.codexAppThreadScrollRestore = setting;
    context.syncThreadScrollState(true);
    flushTimers();
    assert.equal(scroller.scrollTop, 19000, `loaded=${loaded} setting=${setting}`);
    context.startThreadScrollRestoreLock(sessionId, reading);
    assert.equal(context.shouldBlockThreadScrollAutobottom(scroller, 19000), false);
    scroller.scrollTop = 1234;
    context.saveThreadScrollPositionNow(sessionId, scroller);
    assert.equal(JSON.parse(stored.get("codexThreadScroll")!).entries[sessionId].top, reading.top);
  }
});

test("disabled restoration leaves positions unchanged when switching conversations", () => {
  const { context, scroller, flushTimers, setSessionId } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = false;
  scroller.scrollTop = 2000;
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(scroller.scrollTop, 2000);

  context.captureThreadScrollNavigation("thread-87654321");
  setSessionId("thread-87654321");
  scroller.scrollTop = 1500;
  context.syncThreadScrollState(true);
  flushTimers();
  assert.equal(scroller.scrollTop, 1500);
});

test("disabling restoration cancels a pending restore", () => {
  const { context, scroller, flushTimers } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = false;
  context.syncThreadScrollState();
  scroller.scrollTop = 1500;
  flushTimers();
  assert.equal(scroller.scrollTop, 1500);
  assert.equal(context.shouldBlockThreadScrollAutobottom(scroller, 19000), false);
});

test("a delayed restore cannot move the previous session's position into a new conversation", () => {
  const { context, scroller, setSessionId } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  setSessionId("thread-87654321");
  scroller.scrollTop = 1500;
  context.restoreThreadScrollPosition(sessionId);
  assert.equal(scroller.scrollTop, 1500);
});

test("disabled enhancements or an inactive builtin do not restore a position", () => {
  for (const inactive of [false, true]) {
    const { context, scroller, flushTimers } = fixture(reading);
    context.codexPlusBackendSettingsLoaded = true;
    context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
    if (inactive) {
      context.__codexPlusBuiltinInactive = new Set(["thread-scroll-restore"]);
    } else {
      context.codexPlusBackendSettings.enhancementsEnabled = false;
    }
    scroller.scrollTop = 2000;
    context.syncThreadScrollState();
    flushTimers();
    assert.equal(scroller.scrollTop, 2000);
  }
});

test("user input does not activate scroll handling when restoration is disabled", () => {
  for (const inactive of ["setting", "enhancements", "builtin"]) {
    const { context, scroller } = fixture(reading);
    context.codexPlusBackendSettingsLoaded = true;
    context.codexPlusBackendSettings.codexAppThreadScrollRestore = inactive !== "setting";
    if (inactive === "enhancements") context.codexPlusBackendSettings.enhancementsEnabled = false;
    if (inactive === "builtin") context.__codexPlusBuiltinInactive = new Set(["thread-scroll-restore"]);
    context.eventTargetsActiveThreadScroller = () => true;
    vm.runInContext(extract("markThreadScrollUserIntent"), context);
    context.markThreadScrollUserIntent({ target: scroller });
    assert.equal(context.threadScrollRuntime().userScrollIntentUntil, 0);
  }
});

test("enabled restoration preserves an actual reading position", () => {
  const { context, scroller, flushTimers } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState(true);
  flushTimers();
  assert.equal(scroller.scrollTop, 2000);
  assert.equal(context.shouldBlockThreadScrollAutobottom(scroller, 19000), true);
});

test("a formerly bottom-aligned legacy or new record follows a growing bottom", () => {
  for (const entry of [bottom, { ...bottom, atBottom: true }]) {
    const { context, scroller, flushTimers } = fixture(entry);
    context.codexPlusBackendSettingsLoaded = true;
    context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
    context.syncThreadScrollState(true);
    flushTimers();
    assert.equal(scroller.scrollTop, 19000);
    assert.equal(context.shouldBlockThreadScrollAutobottom(scroller, 19000), false);
    scroller.scrollHeight = 24000;
    context.restoreThreadScrollPosition(sessionId);
    assert.equal(scroller.scrollTop, 23000);
  }
});

test("a reversed scroller records and restores its bottom", () => {
  const { context, scroller, stored, flushTimers } = fixture();
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  scroller.direction = "column-reverse";
  scroller.scrollTop = 0;
  context.saveThreadScrollPositionNow(sessionId, scroller);
  assert.equal(JSON.parse(stored.get("codexThreadScroll")!).entries[sessionId].atBottom, true);
  scroller.scrollTop = -5000;
  context.syncThreadScrollState(true);
  flushTimers();
  assert.equal(scroller.scrollTop, 0);
});

test("zero-size measurements neither replace good entries nor restore stale ones", () => {
  const { context, scroller, stored } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  scroller.scrollHeight = 0;
  scroller.clientHeight = 0;
  scroller.scrollTop = 0;
  context.saveThreadScrollPositionNow(sessionId, scroller);
  assert.equal(JSON.parse(stored.get("codexThreadScroll")!).entries[sessionId].top, reading.top);
  const invalid = { top: 0, scrollHeight: 0, clientHeight: 0, at: 2 };
  context.window.__codexThreadScrollEntries = { [sessionId]: invalid };
  assert.equal(context.readThreadScrollEntries()[sessionId], undefined, "cached entries survive reinjection");
  context.window.__codexThreadScrollEntries = null;
  stored.set("codexThreadScroll", JSON.stringify({ version: "1", entries: { [sessionId]: invalid } }));
  assert.equal(context.readThreadScrollEntries()[sessionId], undefined, "persisted entries are also ignored");
});

test("an unloaded non-scrollable conversation does not overwrite a saved reading position", () => {
  const { context, scroller, stored } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  scroller.scrollHeight = 1000;
  scroller.clientHeight = 1000;
  scroller.scrollTop = 0;
  scroller.querySelector = () => null;
  context.saveThreadScrollPositionNow(sessionId, scroller);
  assert.deepEqual(JSON.parse(stored.get("codexThreadScroll")!).entries[sessionId], reading);
});

test("a loaded short conversation can replace an older saved position", () => {
  const { context, scroller, stored } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  scroller.scrollHeight = 1000;
  scroller.clientHeight = 1000;
  scroller.scrollTop = 0;
  context.saveThreadScrollPositionNow(sessionId, scroller);
  const entry = JSON.parse(stored.get("codexThreadScroll")!).entries[sessionId];
  assert.equal(entry.top, 0);
  assert.equal(entry.atBottom, true);
});

test("disabling restoration removes the active scroll listener", () => {
  const { context, scrollListeners } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState(true);
  assert.equal(scrollListeners.size, 1);
  vm.runInContext(extract("stopThreadScrollRestore"), context);
  context.stopThreadScrollRestore();
  assert.equal(scrollListeners.size, 0);
});

test("a late settings load starts restoration once, without repeating it on each heartbeat", () => {
  const { context } = fixture(reading);
  const listeners = new Map<string, () => void>();
  let starts = 0;
  let stops = 0;
  Object.assign(context, {
    runScanStep: (fn: () => void) => fn(),
    scheduleDeferredScan: () => {},
    stopThreadScrollRestore: () => { stops++; },
    scheduleThreadScrollSyncAttempts: () => { starts++; },
  });
  vm.runInContext([extract("codexPlusAlignWith"), extract("codexPlusThreadScrollRestoreExtension")].join("\n"), context);
  context.codexPlusThreadScrollRestoreExtension({
    onScan() {},
    on: (name: string, handler: () => void) => listeners.set(name, handler),
    effect: (fn: () => () => void) => fn(),
  });
  assert.equal(starts, 0);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  listeners.get("settings/loaded")!();
  listeners.get("settings/loaded")!();
  assert.equal(starts, 1);
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = false;
  listeners.get("settings/loaded")!();
  assert.ok(stops > 0);
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  listeners.get("settings/changed")!();
  assert.equal(starts, 1, "re-enabling does not restore over the current reading position");
});

test("enabling restoration after it was disabled does not move the reader", () => {
  for (const scanned of [false, true]) {
    const { context, scroller, scrollListeners, flushTimers } = fixture(reading);
    const listeners = new Map<string, () => void>();
    Object.assign(context, {
      runScanStep: (fn: () => void) => fn(),
      scheduleDeferredScan: () => {},
    });
    vm.runInContext([
      extract("stopThreadScrollRestore"), extract("scheduleThreadScrollSync"),
      extract("codexPlusAlignWith"), extract("codexPlusThreadScrollRestoreExtension"),
    ].join("\n"), context);
    context.codexPlusBackendSettingsLoaded = true;
    context.codexPlusBackendSettings.codexAppThreadScrollRestore = false;
    context.codexPlusThreadScrollRestoreExtension({
      onScan() {},
      on: (name: string, handler: () => void) => listeners.set(name, handler),
      effect: (fn: () => () => void) => fn(),
    });
    if (scanned) context.syncThreadScrollState();
    scroller.scrollTop = 1500;
    context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
    listeners.get("settings/changed")!();
    flushTimers();
    assert.equal(scroller.scrollTop, 1500);
    assert.equal(scrollListeners.size, 1);
  }
});

test("a user scroll before settings load is not overwritten by late restoration", () => {
  const { context, scroller, scrollListeners, flushTimers } = fixture(reading);
  const listeners = new Map<string, () => void>();
  Object.assign(context, {
    runScanStep: (fn: () => void) => fn(),
    scheduleDeferredScan: () => {},
  });
  vm.runInContext([
    extract("stopThreadScrollRestore"), extract("scheduleThreadScrollSync"),
    extract("markThreadScrollUserIntent"), extract("codexPlusAlignWith"),
    extract("codexPlusThreadScrollRestoreExtension"),
  ].join("\n"), context);
  context.codexPlusThreadScrollRestoreExtension({
    onScan() {},
    on: (name: string, handler: () => void) => listeners.set(name, handler),
    effect: (fn: () => () => void) => fn(),
  });
  context.syncThreadScrollState();
  scroller.scrollTop = 1500;
  context.eventTargetsActiveThreadScroller = () => true;
  context.markThreadScrollUserIntent({ target: scroller });
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  listeners.get("settings/loaded")!();
  flushTimers();
  assert.equal(scroller.scrollTop, 1500);
  assert.equal(scrollListeners.size, 1);
});

test("an in-flight turn stops mid-answer restoration from fighting native output scrolling (#3611)", () => {
  const { context, scroller, flushTimers } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.markThreadScrollTurnActive();
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(context.threadScrollTurnActive(), true);
  assert.notEqual(scroller.scrollTop, reading.top, "reading position must not be yanked while the model is streaming");
});

test("turn completion re-enables restoration of the saved reading position", () => {
  const { context, scroller, flushTimers } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.markThreadScrollTurnActive();
  context.clearThreadScrollTurnActive();
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(context.threadScrollTurnActive(), false);
  assert.equal(scroller.scrollTop, reading.top);
});

test("an in-flight turn keeps native bottom-follow unblocked", () => {
  const { context, scroller, flushTimers } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  flushTimers();
  context.markThreadScrollTurnActive();
  const bottomTop = scroller.scrollHeight - scroller.clientHeight;
  assert.equal(context.shouldBlockThreadScrollAutobottom(scroller, bottomTop), false, "streaming must never be blocked");
  assert.equal(context.threadScrollTurnActive(), true);
});

test("turn activity is isolated per threadId so background turns do not free the foreground thread", () => {
  const { context, scroller, setSessionId, flushTimers } = fixture(reading);
  const background = "thread-98765432";
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  flushTimers();
  context.markThreadScrollTurnActive(background);
  assert.equal(context.threadScrollTurnActive(background), true);
  assert.equal(context.threadScrollTurnActive(sessionId), false, "background turn must not leak into the foreground thread");
  setSessionId(background);
  assert.equal(context.threadScrollTurnActive(), true, "current-session lookup follows the active thread");
  setSessionId(sessionId);
  scroller.scrollTop = reading.top - 300;
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(scroller.scrollTop, reading.top, "foreground restoration still works while a background turn streams");
  context.clearThreadScrollTurnActive(sessionId);
  assert.equal(context.threadScrollTurnActive(sessionId), false);
  assert.equal(context.threadScrollTurnActive(background), true, "clearing one thread must not clear the other");
});

test("legacy entries without atBottom fall back to bottom proximity like threadScrollTargetTop", () => {
  const { context, scroller } = fixture({ top: 5000, scrollHeight: 6000, clientHeight: 1000, at: 1 });
  scroller.scrollHeight = 6000;
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  assert.equal(scroller.scrollTop, 5000, "at-bottom entries without the atBottom field still restore to the bottom");
});

test("during an active turn even atBottom entries are left to native scrolling", () => {
  const { context, scroller, flushTimers } = fixture({ top: 5000, scrollHeight: 6000, clientHeight: 1000, at: 1, atBottom: true });
  scroller.scrollHeight = 6000;
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(scroller.scrollTop, 5000);
  context.markThreadScrollTurnActive(sessionId);
  scroller.scrollTop = 1000;
  context.scheduleThreadScrollRestore(sessionId);
  flushTimers();
  assert.equal(scroller.scrollTop, 1000, "the plugin must not keep scrollTo-ing against native output scrolling");
});

test("starting a new turn clears leftover restore timers of a short previous turn", () => {
  const { context, scroller, scrollListeners, timers, flushTimers } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  flushTimers();
  assert.equal(scroller.scrollTop, reading.top);
  // 短回合已结束、用户滚到别处，导航捕获又排了一轮带 forceRestore 的 syncTimers。
  scroller.scrollTop = 500;
  context.scheduleThreadScrollSyncAttempts(true);
  assert.ok(timers.size > 0, "navigation capture must have queued delayed sync timers");
  const revisionBefore = context.window.__codexThreadScrollSyncRevision;
  context.clearThreadScrollRestoreForTurnStart(sessionId);
  assert.ok((context.window.__codexThreadScrollSyncRevision ?? 0) > (revisionBefore ?? 0),
    "turn start must invalidate queued sync timers via the revision counter");
  assert.equal(timers.size, 0, "turn start must clear both restore timers and queued sync timers");
  assert.equal(context.threadScrollRuntime().restoreLock, null);
  context.markThreadScrollTurnActive(sessionId);
  flushTimers();
  assert.equal(scroller.scrollTop, 500, "cancelled timers must never fire during the new turn");
  // 用户停留的位置已在 turn 期间保存，completed 后恢复的也是这个位置，而不是旧位置。
  scroller.scrollTop = 500;
  for (const listener of scrollListeners) listener();
  flushTimers();
  context.clearThreadScrollTurnActive(sessionId);
  context.syncThreadScrollState(true);
  flushTimers();
  assert.equal(scroller.scrollTop, 500, "turn/completed must not yank the page back to the old position");
});

test("shouldBlockThreadScrollIntoView lets native scrollIntoView follow streaming output", () => {
  const { context, scroller, flushTimers } = fixture(reading);
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  context.syncThreadScrollState();
  flushTimers();
  const child = { getBoundingClientRect: () => ({ top: 17800, bottom: 17900 }) };
  scroller.contains = (node: unknown) => node === scroller || node === child;
  // 恢复锁仍在、当前无 turn：靠近底部的 scrollIntoView 必须被拦截。
  assert.equal(context.shouldBlockThreadScrollIntoView(child), true,
    "an element near the bottom is blocked from yanking the reader while no turn is active");
  context.markThreadScrollTurnActive(sessionId);
  assert.equal(context.shouldBlockThreadScrollIntoView(child), false, "streaming output relies on native scrollIntoView");
  context.clearThreadScrollTurnActive(sessionId);
  context.cancelThreadScrollRestoreForUserIntent(sessionId);
  assert.equal(context.shouldBlockThreadScrollIntoView(child), false);
});

test("event bridge wiring keys turn activity by threadId and clears stale restore state on turn start", () => {
  const { context } = fixture(reading);
  const start = renderer.indexOf("// 按会话（threadId/conversationId）记录流式输出窗口");
  const end = renderer.indexOf("codex/turn/completed", start);
  assert.ok(start >= 0 && end > start, "wiring block must exist in the bundle");
  const wiring = renderer.slice(start, renderer.indexOf("\n", end) + 1);
  const handlers = new Map<string, (params: unknown) => void>();
  const wired = vm.runInContext(`
    (function (ctx) {
      ${wiring}
      return ctx;
    })
  `, context);
  wired({ on: (event: string, handler: (params: unknown) => void) => { handlers.set(event, handler); } });
  assert.deepEqual([...handlers.keys()], [
    "codex/turn/started", "codex/item/started", "codex/item/agentMessage/delta",
    "codex/item/completed", "codex/error", "codex/turn/completed",
  ]);
  handlers.get("codex/turn/started")!({ threadId: sessionId });
  assert.equal(context.threadScrollTurnActive(sessionId), true);
  handlers.get("codex/item/started")!({ threadId: sessionId });
  handlers.get("codex/error")!({ threadId: sessionId });
  assert.equal(context.threadScrollTurnActive(sessionId), true, "tool/reasoning events keep the grace window alive");
  handlers.get("codex/turn/completed")!({ threadId: sessionId });
  assert.equal(context.threadScrollTurnActive(sessionId), false);
  handlers.get("codex/turn/started")!({ conversationId: sessionId });
  assert.equal(context.threadScrollTurnActive("thread-98765432"), false, "other threads stay untouched");
});


test("sidebar wheel and touch input do not cancel a focused conversation or resolve its rows (#3858)", () => {
  const { context, scroller } = fixture();
  vm.runInContext(extract("eventTargetsActiveThreadScroller") + "\n" + extract("markThreadScrollUserIntent"), context);
  context.document.activeElement = scroller;
  context.selectors = { sidebarScrollRoot: "nav.sidebar-foreground" };
  const runtime = context.threadScrollRuntime();
  runtime.activeSessionId = sessionId;
  runtime.activeScroller = scroller;
  let lookups = 0;
  context.currentThreadScrollSessionId = () => { lookups++; return sessionId; };
  const sidebar = { closest: (selector: string) => selector.includes("nav.sidebar-foreground") ? {} : null };
  for (const type of ["wheel", "touchmove"]) context.markThreadScrollUserIntent({ type, target: sidebar });
  assert.equal(lookups, 0);
  assert.equal(runtime.userScrollIntentUntil, 0);
  context.markThreadScrollUserIntent({ type: "wheel", target: scroller });
  assert.equal(lookups, 1);
  assert.equal(runtime.userCancelledRestoreSessionId, sessionId);
});

test("the sidebar comparison switch restores original scroll dispatch (#3858)", () => {
  const { context, scroller } = fixture();
  Object.assign(context.window, { __CODEX_PLUS_SIDEBAR_SCROLL_OPTIMIZATION__: false });
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  let saves = 0;
  context.scheduleThreadScrollSave = () => { saves++; };
  context.bindThreadScrollListener(scroller);
  context.threadScrollRuntime().scrollListener({ target: {} });
  assert.equal(saves, 1);
});

test("nested scroll events do not schedule saving the conversation (#3858)", () => {
  const { context, scroller } = fixture();
  context.codexPlusBackendSettingsLoaded = true;
  context.codexPlusBackendSettings.codexAppThreadScrollRestore = true;
  let saves = 0;
  context.scheduleThreadScrollSave = () => { saves++; };
  context.bindThreadScrollListener(scroller);
  const listener = context.threadScrollRuntime().scrollListener;
  listener({ target: {} });
  assert.equal(saves, 0);
  listener({ target: scroller });
  assert.equal(saves, 1);
});
