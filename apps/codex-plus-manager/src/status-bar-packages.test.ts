// 用量状态栏、请求状态条改成了官方拓展包（assets/extensions/usage-statusline、proxy-request-status）。
// 这里按拓展内核加载包的方式（各 renderer 文件拼进同一作用域）把包放进沙箱，给一个最小的 codexPlus / ctx，
// 验证只经公开接口工作：插槽、服务、清单里声明的路由，以及停用时撤干净。
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

const packageSource = (dir: string, files: string[]) =>
  files.map((file) => readFileSync(new URL(`../../../assets/extensions/${dir}/${file}`, import.meta.url), "utf8")).join("\n");

function environment() {
  const styles = new Map<string, { id: string; dataset: Record<string, string>; remove(): void }>();
  const timers = new Map<number, () => void>();
  let timerId = 0;
  const schedule = (handler: () => void) => { timers.set(++timerId, handler); return timerId; };
  const clear = (id: number) => { timers.delete(id); };
  const document = {
    hidden: false,
    head: { appendChild: (node: any) => styles.set(node.id, node) },
    body: {},
    getElementById: (id: string) => styles.get(id) || null,
    createElement: (tag: string) => {
      const node: any = { tag, id: "", dataset: {}, textContent: "", remove: () => styles.delete(node.id) };
      return node;
    },
    querySelector: () => null,
    querySelectorAll: () => [],
  };
  class FakeMutationObserver {
    observed = false;
    observe() { this.observed = true; }
    disconnect() { this.observed = false; }
  }
  // 旧版注入（拆包前）留在页面里的内置运行时：拓展包装上时要先停掉它们。
  const legacyDisposed: string[] = [];
  const window = {
    setTimeout: schedule, setInterval: schedule, clearInterval: clear, clearTimeout: clear,
    __codexPlusUsageStatusLineRuntime: { dispose: () => legacyDisposed.push("usage") },
    __codexPlusProxyRequestStatusRuntime: { dispose: () => legacyDisposed.push("proxy") },
  };
  return { document, window, styles, timers, FakeMutationObserver, clear, legacyDisposed };
}

/** 一个最小的拓展实例：只有这两个包会用到的 ctx 接口；dispose 按登记逆序撤销。 */
function harness(dir: string, files: string[], exportNames: string[], callImpl: (route: string, payload: unknown, options?: unknown) => Promise<unknown>) {
  const env = environment();
  const calls: Array<{ route: string; payload: unknown; options?: unknown }> = [];
  const slots: Array<{ slot: string; render: (args: { container: unknown }) => (() => void) | void }> = [];
  const services = new Map<string, any>();
  const disposers: Array<() => void> = [];
  const listeners = new Map<string, Array<(...args: any[]) => void>>();
  const scans: Array<() => void> = [];
  const ctx = {
    call: (route: string, payload: unknown, options?: unknown) => {
      calls.push({ route, payload, options });
      return callImpl(route, payload, options);
    },
    registerSlot: (definition: any) => { slots.push(definition); },
    effect: (fn: () => (() => void) | void) => { const dispose = fn(); if (typeof dispose === "function") disposers.push(dispose); },
    provide: (name: string, value: unknown) => { services.set(name, value); disposers.push(() => services.delete(name)); },
    on: (event: string, handler: (...args: any[]) => void) => {
      const handlers = listeners.get(event) || [];
      handlers.push(handler);
      listeners.set(event, handlers);
      return () => {
        const current = listeners.get(event) || [];
        listeners.set(event, current.filter((item) => item !== handler));
      };
    },
    onScan: (handler: () => void) => {
      scans.push(handler);
      return () => {
        const index = scans.indexOf(handler);
        if (index >= 0) scans.splice(index, 1);
      };
    },
  };
  const codexPlus = {
    extension: (apply: (value: typeof ctx) => void) => apply(ctx),
    currentSession: () => ({ id: "thread-current-1" }),
    currentSessionId: () => "thread-current-1",
  };
  const scope = new Function(
    "codexPlus", "document", "window", "navigator", "MutationObserver", "clearTimeout", "Element",
    `${packageSource(dir, files)}\nreturn { ${exportNames.join(", ")} };`,
  )(codexPlus, env.document, env.window, { language: "zh-CN" }, env.FakeMutationObserver, env.clear, class {});
  const dispose = () => disposers.splice(0).reverse().forEach((fn) => fn());
  return { ...env, calls, slots, services, listeners, scans, scope, dispose };
}

test("切换会话时用量栏先挂在输入框根节点，插槽就绪后复用同一节点", () => {
  const h = harness("usage-statusline", ["statusline.js", "main.js"], ["codexPlusUsageState", "codexPlusUsageEnsureNode"], async () => ({}));
  const parents: unknown[] = [];
  const node = { isConnected: true, parentElement: {} as unknown, remove() {}, dataset: {} };
  h.scope.codexPlusUsageState.node = node;
  const slot = { isConnected: true, appendChild() { parents.push(slot); node.parentElement = slot; } };
  const root = {
    contains: (item: unknown) => item === slot,
    appendChild() { parents.push(root); node.parentElement = root; },
  };
  const card = { parentElement: {}, closest: () => root };
  const mount = h.scope.codexPlusUsageEnsureNode;
  assert.equal(mount(card), node);
  mount(card);
  h.slots[0].render({ container: slot });
  assert.equal(mount(card), node);
  assert.deepEqual([...parents], [root, slot]);
  const legacy = { parentElement: {}, closest: () => null, insertAdjacentElement: (where: string, child: unknown) => {
    assert.equal(where, "afterend");
    assert.equal(child, node);
    parents.push(legacy);
  } };
  mount(legacy);
  assert.equal(parents.at(-1), legacy);
  h.dispose();
});

test("用量状态栏：经 composer.below 插槽挂载、提供 codexpp.usage，取数只走清单里的只读路由", async () => {
  const live = { status: "ok", events: [] };
  const h = harness("usage-statusline", ["statusline.js", "main.js"], ["codexPlusUsageState", "codexPlusUsageHost"], async () => live);
  assert.deepEqual(h.slots.map((slot) => slot.slot), ["composer.below"]);
  assert.equal(h.scope.codexPlusUsageState.running, true, "拓展装上即开始");
  assert.deepEqual(h.legacyDisposed, ["usage"], "先停掉旧版注入里的内置用量状态栏");
  assert.deepEqual([...h.listeners.keys()].sort(), ["agent/status", "codex/turn/completed"]);
  assert.equal(h.scans.length, 1, "消息节点重建时只走公开的轻量扫描");
  assert.ok(h.styles.has("codex-plus-usage-statusline-style"));
  assert.equal(h.styles.get("codex-plus-usage-statusline-style")!.dataset.codexPlusExt, "usage-statusline", "插入的节点带归属标记");

  // 后端调用、诊断、当前会话都走公开接口。
  await h.scope.codexPlusUsageHost.call("/thread-usage-live", { session_id: "t1" });
  await h.scope.codexPlusUsageHost.diagnose("usage_statusline_probe", { a: 1 });
  assert.deepEqual(h.calls.map((item) => item.route), ["/thread-usage-live", "/diagnostics/log"]);
  assert.deepEqual(h.calls[1].payload, { event: "usage_statusline_probe", detail: { a: 1 } });
  assert.equal(h.scope.codexPlusUsageHost.legacySessionId(), "thread-current-1");

  // 插槽容器登记后状态栏放进去；撤销时移出。
  const container = {};
  const cleanup = h.slots[0].render({ container });
  assert.ok(h.scope.codexPlusUsageState.slotHosts.has(container));
  (cleanup as () => void)();
  assert.equal(h.scope.codexPlusUsageState.slotHosts.size, 0);

  // 服务：默认取当前会话，读的是状态栏缓存的事件。
  const usage = h.services.get("codexpp.usage");
  assert.equal(usage.cached(), null);
  h.scope.codexPlusUsageState.cache.set("thread-current-1", [{ t: new Date().toISOString(), total_tokens: 500, context_window: 1000 }]);
  assert.equal(usage.cached().context, 50);
  assert.equal(usage.cached("other"), null);

  // 停用：停掉轮询、摘掉样式、撤回服务。
  h.dispose();
  assert.equal(h.scope.codexPlusUsageState.running, false);
  assert.equal(h.scope.codexPlusUsageState.timer, 0);
  assert.equal(h.styles.size, 0);
  assert.equal(h.services.has("codexpp.usage"), false);
  assert.equal([...h.listeners.values()].reduce((sum, list) => sum + list.length, 0), 0);
  assert.equal(h.scans.length, 0);
});

test("请求状态条：经 composer.above 插槽挂载、提供 codexpp.proxyStatus，轮询 /proxy-status 带超时，停用即停", async () => {
  let reply: Promise<unknown> = Promise.resolve({ status: "ok", requests: [{ id: "r1", threadId: "t1" }] });
  const h = harness("proxy-request-status", ["status.js", "main.js"], ["codexPlusProxyStatusState"], () => reply);
  assert.deepEqual(h.slots.map((slot) => slot.slot), ["composer.above"]);
  assert.equal(h.scope.codexPlusProxyStatusState.running, true);
  assert.deepEqual(h.legacyDisposed, ["proxy"], "先停掉旧版注入里的内置请求状态条");
  assert.ok(h.styles.has("codex-plus-proxy-request-status-style"));
  assert.equal(h.timers.size, 2, "轮询与倒计时两个定时器");

  // 装上时立刻问一次；超时交给 ctx.call，不再自己拼 Promise.race。
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(h.calls[0], { route: "/proxy-status", payload: {}, options: { timeout: 2500 } });
  const service = h.services.get("codexpp.proxyStatus");
  assert.deepEqual(service.requests(), [{ id: "r1", threadId: "t1" }]);
  assert.notEqual(service.requests(), h.scope.codexPlusProxyStatusState.requests, "给出去的是副本");

  // fetch 失败时回空数组，不抛给调用方。
  reply = Promise.reject(new Error("调用 /proxy-status 超时"));
  assert.deepEqual(await service.fetch(), []);
  reply = Promise.resolve({ status: "ok", requests: [{ id: "r2" }] });
  assert.deepEqual(await service.fetch(), [{ id: "r2" }]);

  h.dispose();
  assert.equal(h.scope.codexPlusProxyStatusState.running, false);
  assert.equal(h.timers.size, 0, "停用后不再轮询");
  assert.equal(h.styles.size, 0);
  assert.deepEqual(h.scope.codexPlusProxyStatusState.requests, []);
  assert.equal(h.services.has("codexpp.proxyStatus"), false);
});

test("请求状态条空闲时不找输入框、不读布局（#2883 跟进）", () => {
  const source = packageSource("proxy-request-status", ["status.js"]);
  let cardLookups = 0;
  const document = {
    hidden: false,
    head: { appendChild: () => undefined },
    getElementById: () => null,
    createElement: () => ({ dataset: {}, setAttribute: () => undefined }),
    // 找输入框卡片会走到这里；空闲时一次都不该调用。
    querySelectorAll: (selector: string) => { if (selector.includes("data-composer-surface-variant")) cardLookups += 1; return []; },
    querySelector: () => null,
  };
  const window = { setInterval: () => 1, clearInterval: () => undefined, setTimeout: () => 1, clearTimeout: () => undefined };
  const api = new Function("document", "window", `${source}\nreturn { state: codexPlusProxyStatusState, render: codexPlusProxyStatusRender };`)(document, window) as {
    state: { running: boolean; requests: unknown[] };
    render(): void;
  };
  api.state.running = true;
  api.state.requests = [];
  for (let i = 0; i < 20; i += 1) api.render();
  assert.equal(cardLookups, 0, "没有进行中的请求时不该去找输入框（那一步会逐个读布局）");
  // 有请求时照常去找输入框。
  api.state.requests = [{ threadId: "t1", phase: "requesting" }];
  api.render();
  assert.equal(cardLookups, 1);
});

test("请求状态条：同一会话两次请求之间保留占位，输入框不再上下跳（#3236）", () => {
  const source = packageSource("proxy-request-status", ["status.js"]);
  let threadId = "t1";
  const makeNode = () => {
    const node: any = {
      dataset: {}, isConnected: false, nextElementSibling: null, parentElement: null,
      setAttribute: () => undefined, replaceChildren: () => undefined, append: () => undefined, appendChild: () => undefined,
      remove: () => { node.isConnected = false; },
    };
    return node;
  };
  const composerRoot: any = {
    parentElement: {},
    getAttribute: (name: string) => (name === "data-composer-placement" ? "thread" : null),
    querySelector: () => ({ getAttribute: () => threadId }),
    insertAdjacentElement: (_where: string, node: any) => { node.isConnected = true; node.nextElementSibling = composerRoot; },
  };
  const card = {
    isConnected: true,
    getBoundingClientRect: () => ({ width: 600, height: 80 }),
    closest: (selector: string) => (selector === "[data-codex-composer-root]" ? composerRoot : null),
    querySelector: () => ({}),
  };
  const document = {
    hidden: false,
    documentElement: { lang: "zh-CN" },
    head: { appendChild: () => undefined },
    getElementById: () => null,
    createElement: makeNode,
    querySelectorAll: (selector: string) => (selector.includes("data-composer-surface-variant") ? [card] : []),
    querySelector: () => null,
  };
  const window = { setInterval: () => 1, clearInterval: () => undefined, setTimeout: () => 1, clearTimeout: () => undefined };
  const api = new Function("document", "window", `${source}\nreturn { state: codexPlusProxyStatusState, render: codexPlusProxyStatusRender };`)(document, window) as {
    state: { running: boolean; requests: unknown[]; nowMs: number; node: any };
    render(): void;
  };
  const at = (nowMs: number, requests: unknown[]) => {
    api.state.nowMs = nowMs;
    api.state.requests = requests;
    api.render();
    const { hidden, idle } = api.state.node.dataset;
    return idle === "true" ? "占位" : hidden === "false" ? "显示" : "收起";
  };
  api.state.running = true;
  assert.equal(at(1_000, [{ threadId: "t1", phase: "generating" }]), "显示");
  // 工具调用之间没有请求：只隐去内容、保留高度，下一次请求原地接上。
  assert.equal(at(2_000, []), "占位");
  assert.equal(at(3_000, [{ threadId: "t1", phase: "requesting" }]), "显示");
  // 一轮真的结束了：保留期过后收起。
  assert.equal(at(4_000, []), "占位");
  assert.equal(at(60_000, []), "收起");
  // 切到别的会话（原会话还在跑）：立刻收起，不给别的会话留占位，也不显示它的请求。
  assert.equal(at(61_000, [{ threadId: "t1", phase: "generating" }]), "显示");
  threadId = "t2";
  assert.equal(at(61_500, [{ threadId: "t1", phase: "generating" }]), "收起");
});

test("请求状态条固定单行高度且流式更新原地改文案，不再每秒拆建 DOM（#3611）", () => {
  const source = packageSource("proxy-request-status", ["status.js"]);
  assert.match(source, /flex-wrap:nowrap;.*height:17px;.*overflow:hidden/);
  let replaceCount = 0;
  let appendCount = 0;
  const makeNode = () => {
    const node: any = {
      dataset: {}, isConnected: false, nextElementSibling: null, parentElement: null,
      textContent: "", hidden: false, title: "",
      setAttribute: () => undefined,
      replaceChildren: () => { replaceCount += 1; },
      append: () => { appendCount += 1; },
      appendChild: () => undefined,
      remove: () => { node.isConnected = false; },
    };
    return node;
  };
  const composerRoot: any = {
    parentElement: {},
    getAttribute: (name: string) => (name === "data-composer-placement" ? "thread" : null),
    querySelector: () => ({ getAttribute: () => "t1" }),
    insertAdjacentElement: (_where: string, node: any) => { node.isConnected = true; node.nextElementSibling = composerRoot; },
  };
  const card = {
    isConnected: true,
    getBoundingClientRect: () => ({ width: 600, height: 80 }),
    closest: (selector: string) => (selector === "[data-codex-composer-root]" ? composerRoot : null),
    querySelector: () => ({}),
  };
  const document = {
    hidden: false,
    documentElement: { lang: "zh-CN" },
    head: { appendChild: () => undefined },
    getElementById: () => null,
    createElement: makeNode,
    querySelectorAll: (selector: string) => (selector.includes("data-composer-surface-variant") ? [card] : []),
    querySelector: () => null,
  };
  const window = { setInterval: () => 1, clearInterval: () => undefined, setTimeout: () => 1, clearTimeout: () => undefined };
  const api = new Function("document", "window", `${source}\nreturn { state: codexPlusProxyStatusState, render: codexPlusProxyStatusRender };`)(document, window) as {
    state: { running: boolean; requests: unknown[]; nowMs: number; node: any };
    render(): void;
  };
  api.state.running = true;
  for (let sec = 1; sec <= 5; sec += 1) {
    api.state.nowMs = 1_000 + sec * 1_000;
    api.state.requests = [{ threadId: "t1", phase: "generating", model: "gpt-6.2", startedAtMs: 1_000, estimatedOutputTokens: sec * 100 }];
    api.render();
  }
  assert.equal(replaceCount, 1, "首次渲染建一次子节点，后续流式跳秒不应再 replaceChildren");
  assert.equal(appendCount, 1);
  assert.match(api.state.node._codexPlusParts.metaNode.textContent, /~500 tok/);
  const { metaNode, errorNode } = api.state.node._codexPlusParts;
  const current = { threadId: "t1", phase: "waiting", model: "gpt-6.2" };
  api.state.requests = [{ ...current, threadId: "other", relayName: "Other" }, { ...current, relayName: "alpha01@example.org" }];
  api.render();
  assert.equal(metaNode.textContent, "al****01 · gpt-6.2");
  api.state.requests = [{ ...current, relayName: "bravo02@example.org", model: "bravo02@example.org/gpt-6.2",
    attemptDetails: [{ message: "quota for alpha01@example.org" }] }];
  api.render();
  assert.equal(metaNode.textContent, "br****02 · gpt-6.2");
  assert.equal(errorNode.title, "quota for al****01");
  api.state.requests = [{ ...current, relayName: "ChatGPT · ex****01@example.test", accountTag: "123abc",
    model: "ChatGPT · ex****01@example.test/gpt-6.2",
    attemptDetails: [{ message: "账号「ChatGPT · account8」：请检查 alpha01@example.org，额度已满" }] }];
  api.render();
  assert.equal(metaNode.textContent, "ChatGPT · ex****01 #123abc · gpt-6.2");
  assert.equal(errorNode.title, "账号「ChatGPT · ac****t8」：请检查 al****01，额度已满");
  for (const accountTag of ["123abc", "234bcd"]) {
    api.state.requests = [{ ...current, relayName: "ChatGPT · account8", accountTag }];
    api.render();
    assert.equal(metaNode.textContent, "ChatGPT · ac****t8 #" + accountTag + " · gpt-6.2");
  }
  api.state.requests = [{ ...current, relayName: "Codex++ 本地服务" }];
  api.render();
  assert.equal(metaNode.textContent, "gpt-6.2");
  api.state.requests = [{ ...current, attempts: 2 }];
  api.render();
  assert.equal(metaNode.textContent, "gpt-6.2 · 第 2 次");
  // 英文界面的尝试次数也要跟着界面语言，不能混进中文。
  document.documentElement.lang = "en-US";
  api.render();
  assert.equal(api.state.node._codexPlusParts.phaseNode.textContent, "Waiting for upstream");
  assert.equal(metaNode.textContent, "gpt-6.2 · attempt 2");
  assert.equal(appendCount, 1);
});
