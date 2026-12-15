import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../../../assets/inject/renderer-inject/96-daily-ui.js", import.meta.url), "utf8");

interface FakeButton {
  attrs: Record<string, string>;
  getAttribute(name: string): string | null;
}

function makeButton(ariaLabel: string): FakeButton {
  const attrs: Record<string, string> = { "aria-label": ariaLabel };
  return {
    attrs,
    getAttribute(name: string) {
      return Object.prototype.hasOwnProperty.call(attrs, name) ? attrs[name] : null;
    },
  };
}

interface FakeComposerOptions {
  editorText?: string;
  hasLeadingControls?: boolean;
  leadingButtons?: FakeButton[];
  otherButtons?: FakeButton[];
  hasConversationId?: boolean;
  inactiveClosest?: boolean;
  visible?: boolean;
  connected?: boolean;
}

function createComposerRoot(options: FakeComposerOptions = {}) {
  const listeners = new Map<string, Set<(event: any) => void>>();
  const state = {
    editorText: options.editorText ?? "",
    hasLeadingControls: options.hasLeadingControls ?? true,
    leadingButtons: [...(options.leadingButtons ?? [])],
    otherButtons: [...(options.otherButtons ?? [])],
    hasConversationId: options.hasConversationId ?? false,
    inactiveClosest: options.inactiveClosest ?? false,
    visible: options.visible ?? true,
    connected: options.connected ?? true,
  };
  const editor = {
    get textContent() { return state.editorText; },
    set textContent(value: string) { state.editorText = value; },
  };
  const leadingControls = {
    querySelectorAll(selector: string) {
      if (selector === "button[aria-label]") return [...state.leadingButtons];
      return [];
    },
  };
  const root: any = {
    dataset: {} as Record<string, string>,
    get isConnected() { return state.connected; },
    getClientRects() { return state.visible ? [{ width: 400, height: 80 }] : []; },
    closest(selector: string) {
      if (!state.inactiveClosest) return null;
      if (selector.includes("data-app-shell-active-page") || selector.includes("data-codex-inactive-chat-pane") || selector.includes("inert")) {
        return {};
      }
      return null;
    },
    querySelector(selector: string) {
      if (selector === '[data-codex-composer][contenteditable="true"]') return editor;
      if (selector === "[data-composer-leading-controls]") return state.hasLeadingControls ? leadingControls : null;
      if (selector === "[data-composer-leading-controls], button[aria-label]") {
        if (state.hasLeadingControls) return leadingControls;
        return state.otherButtons[0] ?? null;
      }
      if (selector === "[data-above-composer-conversation-id]") return state.hasConversationId ? {} : null;
      return null;
    },
    querySelectorAll(selector: string) {
      if (selector === "button[aria-label]") {
        return [
          ...(state.hasLeadingControls ? state.leadingButtons : []),
          ...state.otherButtons,
        ];
      }
      return [];
    },
    addEventListener(type: string, callback: (event: any) => void) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type)!.add(callback);
    },
    removeEventListener(type: string, callback: (event: any) => void) {
      listeners.get(type)?.delete(callback);
    },
    dispatchEvent(event: any) {
      for (const callback of [...(listeners.get(event.type) ?? [])]) callback(event);
      return true;
    },
  };
  return { root, state };
}

function createFixture(roots: any[] = [], origin = "app://-") {
  const windowListeners = new Map<string, Set<(event: any) => void>>();
  const timers = new Map<number, { callback: () => void; delay: number }>();
  const rawMessages: any[] = [];
  const acceptedMessages: any[] = [];
  let nextTimerId = 0;

  class MessageEvent {
    type: string;
    data: any;
    source: any;
    origin: string;
    constructor(type: string, init: { data?: any; source?: any; origin?: string } = {}) {
      this.type = type;
      this.data = init.data ?? null;
      this.source = init.source ?? null;
      this.origin = init.origin ?? "";
    }
  }

  const windowObj: any = {
    location: { origin },
    addEventListener(type: string, callback: (event: any) => void) {
      if (!windowListeners.has(type)) windowListeners.set(type, new Set());
      windowListeners.get(type)!.add(callback);
    },
    removeEventListener(type: string, callback: (event: any) => void) {
      windowListeners.get(type)?.delete(callback);
    },
    dispatchEvent(event: any) {
      if (event.type === "message") {
        rawMessages.push(event);
        // 复现 Codex Desktop w5lg 校验：必须 source === window 且 origin 匹配当前页。
        const currentOrigin = windowObj.location.origin;
        const allowed = event.source === windowObj
          && (event.origin === currentOrigin || currentOrigin === "" || currentOrigin === "null");
        if (allowed && event.data && typeof event.data === "object" && typeof event.data.type === "string") {
          acceptedMessages.push(event.data);
        }
      }
      for (const callback of [...(windowListeners.get(event.type) ?? [])]) callback(event);
      return true;
    },
  };

  const documentObj: any = {
    documentElement: { lang: "zh-CN" },
    head: { appendChild() {} },
    createElement(tag: string) {
      return {
        tagName: tag.toUpperCase(),
        dataset: {},
        isConnected: false,
        textContent: "",
        setAttribute() {},
        appendChild() {},
        append() {},
        remove() {},
        addEventListener() {},
      };
    },
    querySelectorAll(selector: string) {
      if (selector === 'main [data-codex-composer-root][data-composer-placement="home"]') {
        return [...roots];
      }
      return [];
    },
  };

  const setTimeoutFn = (callback: () => void, delay = 0) => {
    const id = ++nextTimerId;
    timers.set(id, { callback, delay });
    return id;
  };
  const clearTimeoutFn = (id: number) => {
    timers.delete(id);
  };

  const context = vm.createContext({
    window: windowObj,
    document: documentObj,
    navigator: { language: "zh-CN", platform: "MacIntel" },
    MessageEvent,
    setTimeout: setTimeoutFn,
    clearTimeout: clearTimeoutFn,
    showToast() {},
    closeCodexPlusPage() {},
    currentThreadScroller: () => null,
    normalizedCodexThreadUuid: (v: string) => v || "",
    sessionRows: () => [],
    sessionRefFromRow: () => ({}),
  });
  vm.runInContext(source, context);

  const storageData = new Map<string, any>([["defaultPlan", true]]);
  const scanCallbacks: Array<() => void> = [];
  let effectCleanup: (() => void) | undefined;
  const ctx = {
    storage: {
      get: (key: string, fallback: any = null) => (storageData.has(key) ? storageData.get(key) : fallback),
      set: (key: string, value: any) => { storageData.set(key, value); },
      remove: (key: string) => { storageData.delete(key); },
      keys: () => [...storageData.keys()],
    },
    registerSettingsSection() {},
    registerMessageAction() { return () => {}; },
    onScan(callback: () => void) { scanCallbacks.push(callback); },
    listen(target: any, type: string, callback: (event: any) => void) {
      target.addEventListener?.(type, callback);
    },
    effect(callback: () => (() => void) | void) {
      effectCleanup = callback() || undefined;
    },
  };

  const mount = () => {
    (context as any).codexPlusDailyUiExtension(ctx);
  };
  const scan = () => {
    for (const callback of scanCallbacks) callback();
  };
  const runNextTimer = () => {
    const first = timers.entries().next();
    if (first.done) return false;
    const [id, entry] = first.value;
    timers.delete(id);
    entry.callback();
    return true;
  };

  return {
    context: context as any,
    window: windowObj,
    document: documentObj,
    storageData,
    timers,
    rawMessages,
    acceptedMessages,
    mount,
    scan,
    runNextTimer,
    cleanup: () => effectCleanup?.(),
  };
}

test("默认 Plan 模式派发的 run-command 必须携带本页 source 与 origin 以通过 Codex 消息桥校验", () => {
  const { root, state } = createComposerRoot();
  const f = createFixture([root], "app://-");
  f.window.addEventListener("message", (event: any) => {
    if (event.source === f.window && event.origin === "app://-" && event.data?.id === "composer.togglePlanMode") {
      state.leadingButtons.push(makeButton("计划"));
    }
  });

  f.mount();

  assert.equal(f.acceptedMessages.length, 1);
  assert.deepEqual({ ...f.acceptedMessages[0] }, { type: "run-command", id: "composer.togglePlanMode" });
  assert.equal(f.rawMessages[0].source, f.window);
  assert.equal(f.rawMessages[0].origin, "app://-");
  assert.equal(state.leadingButtons.length, 1);
  assert.equal(f.timers.size, 0, "同步生效后应立即收口，无需多余定时器");
  assert.equal(root.dataset.codexPlusDailyDraftSeen, "true");

  // 确认成功后，即使用户后续手动关闭 Plan 模式，也不应再次自动开启。
  f.scan();
  state.leadingButtons.length = 0;
  f.scan();
  while (f.runNextTimer()) {}
  assert.equal(f.acceptedMessages.length, 1);
});

test("启动初期 composer.togglePlanMode 尚未注册时按冷却重试，异步渲染生效后自动收口且不重复切换", () => {
  const { root, state } = createComposerRoot();
  const f = createFixture([root], "app://-");
  let commandReady = false;
  let toggleCalls = 0;
  const pendingRenders: Array<() => void> = [];
  f.window.addEventListener("message", (event: any) => {
    if (event.source !== f.window || event.origin !== "app://-") return;
    if (event.data?.type === "run-command" && event.data?.id === "composer.togglePlanMode") {
      if (!commandReady) return;
      toggleCalls += 1;
      // 模拟 React 异步提交：派发当下 DOM 还未出现 Plan 徽章，稍后才渲染。
      pendingRenders.push(() => {
        if (state.otherButtons.length) state.otherButtons.length = 0;
        else state.otherButtons.push(makeButton("Plan"));
      });
    }
  });

  // 首次挂载时 collaborationMode/list 还在加载，命令未就绪。
  f.mount();
  assert.equal(f.acceptedMessages.length, 1);
  assert.equal(toggleCalls, 0);
  assert.equal(f.timers.size, 1, "首次未生效时应安排退避重试");

  // 冷却期内再次扫描不得立即重发，防止 React 提交前把刚开启的 Plan 切回关闭。
  f.scan();
  assert.equal(f.acceptedMessages.length, 1);

  // 上游模式列表返回后命令注册完成，重试触发；React 尚未提交前再次扫描也不得双击把 Plan 关掉。
  commandReady = true;
  assert.equal(f.runNextTimer(), true);
  assert.equal(toggleCalls, 1);
  assert.equal(f.timers.size, 1);
  f.scan();
  assert.equal(toggleCalls, 1);

  // React 提交把 Plan 徽章渲染到非 leading 控制区后，下一次扫描或定时器确认应立即收口且不再切换。
  for (const render of pendingRenders.splice(0)) render();
  assert.equal(state.otherButtons.length, 1);
  assert.equal(f.runNextTimer(), true);
  assert.equal(toggleCalls, 1);
  assert.equal(f.timers.size, 0);
  assert.equal(root.dataset.codexPlusDailyDraftSeen, "true");

  // 用户手动关闭 Plan 后再扫描，不得重新打开。
  state.otherButtons.length = 0;
  f.scan();
  assert.equal(toggleCalls, 1);
});

test("Plan 徽章位于非 leading 控制区（紧凑或次级控制栏）时也能识别已开启，不会误关", () => {
  const { root } = createComposerRoot({
    hasLeadingControls: false,
    otherButtons: [makeButton("计划")],
  });
  const f = createFixture([root], "app://-");

  f.mount();

  assert.equal(f.acceptedMessages.length, 0);
  assert.equal(f.timers.size, 0);
  assert.equal(root.dataset.codexPlusDailyDraftSeen, "true");
});

test("等待重试期间用户主动交互或输入草稿后立即放弃重试", () => {
  const { root } = createComposerRoot();
  const f = createFixture([root], "app://-");

  f.mount();
  assert.equal(f.acceptedMessages.length, 1);
  assert.equal(f.timers.size, 1);

  root.dispatchEvent({ type: "pointerdown", isTrusted: true });
  assert.equal(f.timers.size, 0);
  assert.equal(root.dataset.codexPlusDailyDraftSeen, "true");
  f.scan();
  assert.equal(f.acceptedMessages.length, 1);
});

test("书签跳转本地会话消息同样携带本页 source 与 origin", () => {
  const f = createFixture([], "app://-");
  const ok = f.context.dailyUiNavigateToMark({
    thread: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
    host: "local",
  });
  assert.equal(ok, true);
  assert.equal(f.acceptedMessages.length, 1);
  assert.deepEqual({ ...f.acceptedMessages[0] }, {
    type: "navigate-to-route",
    path: "/local/aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
  });
  assert.equal(f.rawMessages[0].source, f.window);
  assert.equal(f.rawMessages[0].origin, "app://-");
});

test("模式不支持 Plan 时达到重试上限后自动停止且不无限循环", () => {
  const { root } = createComposerRoot();
  const f = createFixture([root], "app://-");

  f.mount();
  let ticks = 0;
  while (f.runNextTimer()) {
    ticks += 1;
    assert.ok(ticks <= 10, "重试次数必须有明确上限");
  }

  assert.equal(ticks, 5);
  assert.equal(f.acceptedMessages.length, 6);
  assert.equal(f.timers.size, 0);
  assert.equal(root.dataset.codexPlusDailyDraftSeen, "true");
});

test("关闭默认 Plan 开关或卸载拓展时清理待执行重试", () => {
  const { root } = createComposerRoot();
  const f = createFixture([root], "app://-");

  f.mount();
  assert.equal(f.timers.size, 1);

  f.storageData.set("defaultPlan", false);
  f.scan();
  assert.equal(f.timers.size, 0);
  assert.equal(root.dataset.codexPlusDailyDraftSeen, undefined);

  // 重新打开开关后仍可对该空白草稿再次尝试开启。
  f.storageData.set("defaultPlan", true);
  f.scan();
  assert.equal(f.acceptedMessages.length, 2);
  assert.equal(f.timers.size, 1);

  f.cleanup();
  assert.equal(f.timers.size, 0);
});

test("推荐内容常驻侧栏，旧隐藏偏好不能生成隐藏规则或恢复开关", () => {
  const code = source.slice(source.indexOf("function dailyUiSidebarSelector("), source.indexOf("function dailyUiProjectPath("));
  const { choices, selector } = vm.runInNewContext(`${code}; ({ choices: dailyUiSidebarChoices(), selector: dailyUiSidebarSelector })`, {
    document: { querySelectorAll: () => [] }, codexPlusRailSponsorId: "codex-plus-rail-sponsor",
  });
  assert.equal(choices.has("codex-plus:sponsor"), false);
  assert.equal(choices.get("section:projects"), "项目列表");
  assert.equal(choices.get("section:recents"), "最近会话");
  const hidden = { "codex-plus:sponsor": "推荐内容", "builtin:skills": "插件" };
  assert.deepEqual(Object.keys(hidden).map(selector).filter(Boolean), [selector("builtin:skills")]);
  assert.match(selector("builtin:skills"), /data-sidebar-destination="builtin:skills"/);
  for (const id of ["builtin:settings", "builtin:home", "codex-plus:tasks", "codex-plus:sponsor", "codex-plus:sponsor, body"]) {
    assert.equal(selector(id), "");
  }
});
