import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { readFile } from "node:fs/promises";

// dsh 前端插件运行时（96-dsh-client.js）：用假的 React 与拓展 ctx 跑 codexPlusRunDshClient，
// 只验证服务桥接、依赖判定、ready 与配置传递，不渲染真组件。
async function runtime(services = new Map()) {
  const source = await readFile(new URL("../../../assets/inject/renderer-inject/96-dsh-client.js", import.meta.url), "utf8");
  // 极简的 React：createElement 只记结构，renderTree 把函数组件 / 类组件递归展开成纯数据，测试读结果。
  const Fragment = Symbol("Fragment");
  const stores: Array<{ subscribe: (notify: () => void) => () => void; get: () => unknown }> = [];
  const effects: Array<() => void> = [];
  const React = {
    Fragment,
    Component: class { props: any; constructor(props: any) { this.props = props; } },
    createElement: (type: unknown, props: Record<string, unknown> | null, ...children: unknown[]) => ({ type, props: { ...(props ?? {}), children } }),
    useMemo: (create: () => unknown) => create(),
    useRef: (current: unknown) => ({ current }),
    useEffect: (run: () => (() => void) | undefined) => { const cleanup = run(); if (cleanup) effects.push(cleanup); },
    useSyncExternalStore: (subscribe: (notify: () => void) => () => void, get: () => unknown) => {
      stores.push({ subscribe, get });
      return get();
    },
  };
  const roots: number[] = [];
  const reactDomClient = {
    createRoot() {
      const index = roots.push(0) - 1;
      return { render: renderTree, unmount() { roots[index]++; } };
    },
  };
  const libs = { react: React, reactDomClient, reactDom: {}, jsxRuntime: {} };
  const view = { sessionId: "s-1" };
  const intervals = new Set<() => void>();
  const themeCalls: string[] = [];
  // 假 document：记下键盘监听，测试用 key() 派发按键事件。
  const documentListeners = new Map<string, Set<(event: any) => void>>();
  const fakeDocument = {
    documentElement: { classList: { contains: () => false } },
    addEventListener: (type: string, listener: (event: any) => void) => {
      if (!documentListeners.has(type)) documentListeners.set(type, new Set());
      documentListeners.get(type)!.add(listener);
    },
    removeEventListener: (type: string, listener: (event: any) => void) => documentListeners.get(type)?.delete(listener),
  };
  const key = (type: string, code: string, init: Record<string, unknown> = {}) => {
    const event = { type, code, key: code.replace(/^Key/, "").toLowerCase(), repeat: false, ctrlKey: false, altKey: false, shiftKey: false, metaKey: false, target: null, prevented: false, composedPath: () => [], preventDefault() { this.prevented = true; }, ...init };
    for (const listener of [...(documentListeners.get(type) ?? [])]) listener(event);
    return event;
  };
  type Runtime = {
    run: (ctx: unknown, modules: unknown[], options?: Record<string, unknown>) => Promise<void>;
    shortcutKey: (binding: unknown) => string;
    slotMap: Record<string, { kind: string; slot?: string }>;
    slotEntries: (name: string) => Array<{ order: number }>;
  };
  const run: Runtime = new Function(
    "codexAppAssetCandidateUrls", "codexPlusServices", "codexPlusCurrentSessionId", "codexPlusIsMacPlatform", "codexPlusThemesService", "document",
    `${source}\ncodexPlusReactModulesPromise = Promise.resolve(arguments[6]);\nreturn { run: codexPlusRunDshClient, shortcutKey: codexPlusDshShortcutKey, slotMap: codexPlusDshSlotMap, slotEntries: codexPlusDshEntriesOf };`,
  )(
    () => [],
    services,
    () => view.sessionId,
    true,
    () => ({ current: null, apply: (id: string) => themeCalls.push(id) }),
    fakeDocument,
    libs,
  );
  const calls: Array<[string, any]> = [];
  const failures: string[] = [];
  const disposers: Array<() => void> = [];
  const events = new Map<string, Set<(value: unknown) => void>>();
  const ctx = {
    id: "dsh-demo",
    disposed: false,
    locale: { current: "zh-CN", register: () => () => {}, bind: () => (key: string) => key, resolve: (text: string) => text },
    fail: (error: Error) => failures.push(error.message),
    effect: (fn: () => () => void) => { const dispose = fn(); disposers.push(dispose); return dispose; },
    on(event: string, handler: (value: unknown) => void) {
      if (!events.has(event)) events.set(event, new Set());
      events.get(event)!.add(handler);
      return () => events.get(event)?.delete(handler);
    },
    emit(event: string, value: unknown) { events.get(event)?.forEach((handler) => handler(value)); },
    setTimeout: () => () => {},
    setInterval: (tick: () => void) => { intervals.add(tick); return () => intervals.delete(tick); },
    ask: async (question: any) => ({ value: question.options[1].value, text: null }),
    registerCommand: (definition: any) => { calls.push(["command", definition]); return () => {}; },
    registerShortcut: (definition: any) => { calls.push(["shortcut", definition]); return () => {}; },
    registerTheme: (definition: any) => { calls.push(["theme", definition]); return () => {}; },
    registerSlot: (definition: any) => { calls.push(["slot", definition]); return () => {}; },
    registerSidePanel: (definition: any) => { calls.push(["sidePanel", definition]); return () => {}; },
    registerToolView: (definition: any) => { calls.push(["toolView", definition]); return () => {}; },
  };
  return { ...run, ctx, calls, failures, themeCalls, key, roots, view, intervals, stores, events, effects, documentListeners };
}

const modules = (plugin: unknown) => [{ id: "demo", factory: () => plugin }];

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}

// 只模拟插槽所在的消息树，注册、重画、移除检查和页面关闭都走真实的宿主分片。
class MessageNode {
  nodeType = 1;
  dataset: Record<string, string> = {};
  attrs = new Map<string, string>();
  parentElement: MessageNode | null = null;
  children: MessageNode[] = [];
  attached = false;
  get isConnected(): boolean { return this.attached || !!this.parentElement?.isConnected; }
  get lastElementChild() { return this.children.at(-1); }
  set textContent(_value: string) { for (const child of [...this.children]) child.remove(); }
  setAttribute(key: string, value: string) { this.attrs.set(key, value); }
  getAttribute(key: string) { return this.attrs.get(key) ?? null; }
  querySelector() { return new MessageNode(); }
  querySelectorAll(selector: string): MessageNode[] {
    return this.children.flatMap((child) => [
      ...(child.attrs.has(selector.slice(1, -1)) ? [child] : []),
      ...child.querySelectorAll(selector),
    ]);
  }
  appendChild(child: MessageNode) { child.parentElement = this; this.children.push(child); }
  insertBefore(child: MessageNode) { child.remove(); this.appendChild(child); }
  remove() {
    if (this.parentElement) this.parentElement.children.splice(this.parentElement.children.indexOf(this), 1);
    this.parentElement = null;
  }
}

async function extensionHost(bridge = (_path: string, _payload: any): unknown => ({})) {
  const sources = await Promise.all([
    "01-registry", "91-extension-runtime", "91-extension-api", "92-extension-slots", "92-extension-host",
  ].map((name) => readFile(new URL(`../../../assets/inject/renderer-inject/${name}.js`, import.meta.url), "utf8")));
  const message = new MessageNode();
  const info = { id: "m", conversationId: "s", role: "assistant", text: "A" };
  const failures: string[] = [];
  const scope = {
    window: { __codexSessionDeleteBridge: bridge, removeEventListener() {}, setTimeout, clearTimeout, setInterval, clearInterval },
    document: {
      createElement: () => new MessageNode(),
      querySelectorAll: (selector: string) => message.querySelectorAll(selector),
    },
    codexPlusPageClass: "page", codexPlusRailSelector: "rail", codexPlusRailDestinationSelector: "dest",
    actionGroupClass: "actions", moreMenuClass: "menu", escapeHtml: String,
    applyCodexPlusTheme() {}, applyCodexPlusZoom() {}, mountCodexPlusPage() {}, setCodexPlusSidebarNavActive() {},
    restoreCodexPlusPageBackButton() {}, message, info, failures,
  };
  return new Function(...Object.keys(scope), `${sources.join("\n")}
    installCodexPlusCommandHandlers = () => {};
    setCodexPlusExtensionNavActive = () => {};
    const returnFromCodexPlusPage = closeCodexPlusPage;
    codexPlusRefreshExtensionHosts = refreshCodexPlusMessageSlots;
    syncCodexPlusMessageObserver = () => {};
    codexPlusMessageNodes = () => message.attached ? [{ role: info.role, node: message }] : [];
    codexPlusMessageInfo = () => info;
    codexPlusMessageSlotHosts = () => ({ decorationParent: message });
    const ctx = codexPlusCreateExtension(() => {}, { scriptKey: "user:dsh" });
    ctx.fail = (error) => failures.push(error.message);
    return { ctx, failures, message, info, registry: codexPlusRegistry, refresh: refreshCodexPlusMessageSlots,
      prune: () => pruneRemovedCodexPlusUiSlots([{ removedNodes: [message] }]),
      open: () => openCodexPlusModalForExtension(...codexPlusRegistry.pages.entries().next().value),
      close: closeCodexPlusPage };
  `)(...Object.values(scope));
}

/** 把 createElement 记下的结构展开：函数组件调用、类组件 render、Fragment 摊平，最后只剩字符串与宿主元素。 */
function renderTree(node: any): any {
  if (node === null || node === undefined || typeof node === "string" || typeof node === "number") return node;
  if (Array.isArray(node)) return node.map(renderTree).flat().filter((item) => item !== null && item !== undefined);
  const { type, props } = node;
  if (typeof type === "function") {
    if (type.prototype?.render) {
      const instance = new type(props);
      instance.state = type.getDerivedStateFromError ? { failed: false } : {};
      return renderTree(instance.render());
    }
    return renderTree(type(props));
  }
  if (typeof type === "symbol") return renderTree(props.children);
  return { type, children: renderTree(props.children) };
}

describe("dsh 前端插件运行时", () => {
  it("失败模块按逆序撤销已有注册、拒绝迟到注册，其他模块仍能收到 ready 和事件", async () => {
    const k = await runtime();
    const host = await extensionHost();
    const seen: string[] = [];
    let failed: any;
    const command = { name: "broken", ui: { kind: "action", run() {} } };
    await k.run(host.ctx, [
      ...modules({ apply(ctx: any) {
        failed = ctx;
        ctx.on("ready", () => seen.push("failed-ready"));
        ctx.on("probe", () => seen.push("failed-event"));
        ctx.effect(() => () => seen.push("first"));
        ctx.on("dispose", () => seen.push("dispose"));
        ctx.effect(function* () { yield () => seen.push("a"); yield () => seen.push("b"); });
        ctx.shortcuts.observeFixedInput(() => seen.push("key"));
        ctx.commandUi.register(command);
        ctx.slots.register({ name: "demo.child" }, () => null);
        throw new Error("broken");
      } }),
      ...modules({ apply(ctx: any) {
        ctx.on("ready", () => seen.push("ready"));
        ctx.on("probe", () => seen.push("event"));
        return () => seen.push("ok-cleanup");
      } }),
    ]);
    failed.on("ready", () => seen.push("late-ready"));
    failed.commandUi.register(command);
    failed.slots.register({ name: "demo.child" }, () => null);
    k.key("keydown", "KeyA");
    host.ctx.emit("probe");
    assert.equal(host.failures.length, 1);
    assert.match(host.failures[0], /broken/);
    assert.equal(host.registry.commands.size, 0);
    assert.deepEqual(k.slotEntries("demo.child"), []);
    await host.ctx.dispose();
    assert.deepEqual(seen, ["b", "a", "dispose", "first", "ready", "event", "ok-cleanup"]);
  });

  it("模块启动或异步 effect 超时后只撤销一次，迟到的 ready 和插槽不会生效", async (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    for (const kind of ["apply", "effect"]) {
      const k = await runtime();
      const gate = deferred<void>();
      const started = deferred<void>();
      const seen: string[] = [];
      const pending = k.run(k.ctx, modules({ apply(ctx: any) {
        ctx.slots.register({ name: "demo.early" }, () => null);
        ctx.on("ready", () => seen.push("early-ready"));
        const late = async () => {
          started.resolve();
          await gate.promise;
          ctx.on("ready", () => seen.push("late-ready"));
          ctx.slots.register({ name: "demo.late" }, () => null);
          return () => seen.push("late-cleanup");
        };
        if (kind === "apply") return late();
        ctx.effect(late);
      } }));
      await started.promise;
      t.mock.timers.tick(15001);
      await pending;
      assert.match(k.failures[0], /超过 15 秒/);
      assert.deepEqual(k.slotEntries("demo.early"), []);
      gate.resolve();
      await new Promise((resolve) => setImmediate(resolve));
      assert.deepEqual(k.slotEntries("demo.late"), []);
      assert.deepEqual(seen, ["late-cleanup"]);
    }
  });

  it("失败模块的撤销函数一直等待时，启动期限过后其他模块仍可 ready", async (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const k = await runtime();
    const host = await extensionHost();
    const started = deferred<void>();
    const gate = deferred<void>();
    let ready = false;
    const run = k.run(host.ctx, [
      ...modules({ apply(ctx: any) {
        ctx.slots.register({ name: "demo.stuck" }, () => null);
        ctx.effect(() => () => { started.resolve(); return gate.promise; });
        throw new Error("failed");
      } }),
      ...modules({ apply(ctx: any) { ctx.on("ready", () => { ready = true; }); } }),
    ]);
    await started.promise;
    assert.deepEqual(k.slotEntries("demo.stuck"), []);
    t.mock.timers.tick(15001);
    await new Promise((done) => setImmediate(done));
    const readyBeforeRelease = ready;
    gate.resolve();
    await run;
    await host.ctx.dispose();
    assert.equal(readyBeforeRelease, true);
    assert.equal(host.failures.length, 1);
  });

  it("失败模块覆盖同名快捷键和插槽工厂时恢复原模块的贡献", async () => {
    const k = await runtime();
    let shortcuts: any;
    let props: any;
    const keys: string[] = [];
    const register = (ctx: any, name: string) => {
      ctx.shortcuts.register({
        id: "shared", label: () => name, defaults: { "web:mac": { code: "KeyJ", secondCode: "KeyK" } },
        resolve: () => ({ status: "handled", run: () => keys.push(name) }),
      });
      ctx.slots.registerFactory({ name: "card" }, () => name);
    };
    await k.run(k.ctx, [
      ...modules({ apply(ctx: any) {
        shortcuts = ctx.shortcuts;
        register(ctx, "ok");
        ctx.slots.register({ name: "conversation.approval.detail" }, (value: any) => { props = value; return null; });
      } }),
      ...modules({ apply(ctx: any) { register(ctx, "failed"); throw new Error("failed"); } }),
    ]);
    k.key("keydown", "KeyJ");
    k.key("keydown", "KeyK");
    k.calls.find(([kind]) => kind === "slot")![1].render({ container: {} });
    assert.deepEqual(keys, ["ok"]);
    assert.equal(shortcuts.catalog.getSnapshot()[0].label, "ok");
    assert.deepEqual(renderTree(props.renderFactorySlot("card", {})), ["ok"]);
    assert.equal(k.failures.length, 1);
  });

  it("同名 remote 方法被覆盖时，回滚新模块不会重新挂载已经撤销的旧方法", async () => {
    const k = await runtime();
    const descriptor = { namespace: "demo", method: "watch", mode: "stream" };
    let revoke!: () => Promise<void>;
    let first: any;
    await k.run(k.ctx, [
      ...modules({ async apply(ctx: any) {
        first = ctx;
        revoke = await ctx.remote.$mount({ descriptors: [descriptor] });
      } }),
      ...modules({ async apply(ctx: any) {
        await ctx.remote.$mount({ descriptors: [descriptor] });
        await revoke();
        throw new Error("failed");
      } }),
    ]);
    assert.equal(k.failures.length, 1);
    assert.equal(first.get("remote.demo"), undefined);
  });

  it("初始化中卸载拓展时等待迟到的清理，正常注册的多项清理也传回异步结果", async () => {
    const k = await runtime();
    const host = await extensionHost();
    const started = deferred<void>();
    const gate = deferred<void>();
    const seen: string[] = [];
    const run = k.run(host.ctx, modules({ apply(ctx: any) {
      ctx.slots.inject("demo", () => [() => seen.push("first"), async () => { await gate.promise; seen.push("second"); }]);
      ctx.effect(async () => {
        started.resolve();
        await gate.promise;
        return () => seen.push("late-cleanup");
      });
    } }));
    await started.promise;
    const disposal = host.ctx.dispose();
    assert.equal(typeof disposal?.then, "function");
    assert.deepEqual(seen, ["first"]);
    gate.resolve();
    await Promise.all([disposal, run]);
    assert.deepEqual(seen, ["first", "second", "late-cleanup"]);
    assert.deepEqual(host.failures, []);
  });

  it("RPC 提前取消不打开，等待 open / pull 及分批 yield 期间取消只关一次并丢弃迟到数据", async () => {
    for (const when of ["before", "open", "pull", "yield"]) {
      const k = await runtime();
      const controller = new AbortController();
      const calls: string[] = [];
      const gate = deferred<void>();
      const started = deferred<void>();
      (k.ctx as any).backend = { async call(method: string, params: any) {
        calls.push(method);
        if ((method === "rpcOpen" && when === "open") || (method === "rpcPull" && when === "pull")) {
          started.resolve();
          await gate.promise;
        }
        if (method === "rpcOpen") return { ok: true, id: "stream" };
        assert.equal(params.id, "stream");
        if (method === "rpcPull") return { items: [1, 2], done: true };
        return { ok: true };
      } };
      let stream: any;
      await k.run(k.ctx, modules({ apply(ctx: any) {
        stream = ctx.connection.rpc.open("/api", "demo", {}, controller.signal);
      } }));
      if (when === "before") controller.abort();
      const first = stream.next();
      if (when === "open" || when === "pull") await started.promise;
      if (when === "yield") assert.deepEqual(await first, { value: 1, done: false });
      controller.abort();
      gate.resolve();
      assert.deepEqual(await (when === "yield" ? stream.next() : first), { value: undefined, done: true });
      await new Promise((resolve) => setImmediate(resolve));
      const expected = when === "before" ? [] : when === "open" ? ["rpcOpen", "rpcClose"] : ["rpcOpen", "rpcPull", "rpcClose"];
      assert.deepEqual(calls, expected, when);
      assert.deepEqual(k.failures, []);
    }
  });

  it("真实拓展在 rpcOpen 期间卸载，等待迟到的 id 对应的 rpcClose 完成才停止后台", async () => {
    const k = await runtime();
    const opened = deferred<void>();
    const closed = deferred<void>();
    const closing = deferred<void>();
    const calls: string[] = [];
    const host = await extensionHost(async (path, payload) => {
      if (path === "/extensions/backend/stop") calls.push("stop");
      if (path !== "/extensions/backend/call") return {};
      calls.push(payload.method);
      if (payload.method === "rpcOpen") {
        await opened.promise;
        return { result: { ok: true, id: "late" } };
      }
      if (payload.method === "rpcClose") {
        closing.resolve();
        assert.equal(payload.params.id, "late");
        await closed.promise;
      }
      return { result: { ok: true } };
    });
    let stream: any;
    await k.run(host.ctx, modules({ apply(ctx: any) { stream = ctx.connection.rpc.open("/api", "watch"); } }));
    const first = stream.next();
    const disposal = host.ctx.dispose();
    assert.deepEqual(calls, ["rpcOpen"]);
    opened.resolve();
    await closing.promise;
    assert.deepEqual(calls, ["rpcOpen", "rpcClose"]);
    closed.resolve();
    await disposal;
    assert.equal((await first).done, true);
    assert.deepEqual(calls, ["rpcOpen", "rpcClose", "stop"]);
    assert.deepEqual(host.failures, []);
  });

  it("remote 流句柄在等待下行时取消，停止上行并丢弃迟到的批次", async () => {
    const k = await runtime();
    const started = deferred<void>();
    const gate = deferred<void>();
    const calls: string[] = [];
    (k.ctx as any).backend = { async call(method: string) {
      calls.push(method);
      if (method === "rpcOpen") return { ok: true, id: "stream" };
      if (method === "rpcPull") {
        started.resolve();
        await gate.promise;
        return { items: ["late"], done: true };
      }
      return { ok: true };
    } };
    let handle: any;
    await k.run(k.ctx, modules({ async apply(ctx: any) {
      await ctx.remote.$mount({ descriptors: [{ namespace: "demo", method: "watch", mode: "stream", uplink: true }] });
      handle = ctx.remote.demo.watch();
    } }));
    const first = handle[Symbol.asyncIterator]().next();
    await started.promise;
    handle.dispose();
    handle.dispose();
    handle.send("late");
    gate.resolve();
    assert.equal((await first).done, true);
    assert.deepEqual(calls, ["rpcOpen", "rpcPull", "rpcClose"]);
    assert.deepEqual(k.failures, []);
  });

  it("remote 上行数据或结束标志发送失败会唤醒下行、停止后续发送并关闭一次", async () => {
    for (const failure of ["reply", "throw", "end", "afterDone"]) {
      const k = await runtime();
      const pushes: unknown[] = [];
      const pull = deferred<any>();
      let closed = 0;
      (k.ctx as any).backend = { async call(method: string, payload: any) {
        if (method === "rpcOpen") return { ok: true, id: "stream" };
        assert.equal(payload.id, "stream");
        if (method === "rpcPull") return pull.promise;
        if (method === "rpcClose") {
          closed++;
          return { ok: true };
        }
        assert.equal(method, "rpcPush");
        pushes.push(payload.end ? "end" : payload.items[0]);
        if (failure === "throw") throw new Error("transport interrupted");
        if (failure === "end" && !payload.end) return { ok: true };
        if (failure === "afterDone") {
          // 下行先报结束，随后已发出的上行才返回失败。
          pull.resolve({ items: [], done: true });
          await new Promise((resolve) => setImmediate(resolve));
        }
        return { ok: false, error: { code: "TRANSPORT", message: "send failed", details: { retryable: true } } };
      } };
      let handle: any;
      await k.run(k.ctx, modules({ async apply(ctx: any) {
        await ctx.remote.$mount({ descriptors: [{ namespace: "demo", method: "watch", mode: "stream", uplink: true }] });
        handle = ctx.remote.demo.watch();
      } }));
      handle.send("a");
      handle.send("b");
      handle.end();
      await assert.rejects(handle[Symbol.asyncIterator]().next(), failure === "throw" ? /transport interrupted/ :
        { message: "send failed", code: "TRANSPORT", details: { retryable: true } });
      handle.dispose();
      pull.resolve({ items: ["late"], done: true });
      assert.deepEqual(pushes, failure === "end" ? ["a", "b", "end"] : ["a"]);
      assert.equal(closed, 1);
      assert.deepEqual(k.failures, []);
    }
  });

  it("下行暂停在已交付的消息处时，上行失败不等待自定义迭代器清理", async () => {
    const k = await runtime();
    const send = deferred<void>();
    const closed = deferred<void>();
    const cleanup = deferred<void>();
    const uplink = (async function* () {
      try {
        await send.promise;
        yield "request";
      } finally {
        await cleanup.promise;
      }
    })();
    (k.ctx as any).backend = { async call(method: string) {
      if (method === "rpcOpen") return { ok: true, id: "stream" };
      if (method === "rpcPull") return { items: ["first", "stale"], done: false };
      if (method === "rpcClose") {
        closed.resolve();
        return { ok: true };
      }
      assert.equal(method, "rpcPush");
      throw new Error("send interrupted");
    } };
    let stream: any;
    await k.run(k.ctx, modules({ apply(ctx: any) {
      stream = ctx.connection.rpc.open("/api", "watch", {}, undefined, uplink);
    } }));
    assert.deepEqual(await stream.next(), { value: "first", done: false });
    send.resolve();
    await closed.promise;
    await assert.rejects(stream.next(), /send interrupted/);
    cleanup.resolve();
    assert.deepEqual(k.failures, []);
  });

  it("原生父子会话传递编队字段，实时状态跨刷新保留，未订阅时不启动监听", async () => {
    const child = { parentId: "parent", origin: "subagent", agentNickname: "Scout", agentRole: "worker", model: "demo", reasoningEffort: "high" };
    const query = { listSessions: async () => [{ id: "parent", title: "Project" }, { id: "child", title: "Review", ...child, internal: "omit" }] };
    const k = await runtime(new Map([["sessionQuery", { value: query }]]));
    let sessions: any;
    await k.run(k.ctx, modules({ apply(ctx: any) { sessions = ctx.sessions; } }));
    await sessions.refresh();
    const list = () => sessions.list.getSnapshot().byId;
    assert.equal(list().parent.title, "Project");
    for (const [key, value] of Object.entries(child)) assert.equal(list().child[key], value, key);
    assert.equal(list().child.internal, undefined);
    assert.equal(k.events.has("agent/status"), false);
    const stop = sessions.list.subscribe(() => {});
    k.ctx.emit("agent/status", { sessionId: "child", status: "running" });
    assert.equal(list().child.running, true);
    assert.equal(list().parent.running, false);
    await sessions.refresh();
    assert.equal(list().child.running, true);
    k.ctx.emit("agent/status", { sessionId: "child", status: "aborted" });
    assert.equal(list().child.running, false);
    stop();
    assert.equal(k.events.get("agent/status")?.size, 0);
    assert.equal(k.intervals.size, 0);
  });

  it("投影只在订阅 tokenUsage 时按会话合并请求；退订重挂丢弃旧响应", async () => {
    const k = await runtime();
    const usage = { uncachedInputTokens: 3, cacheReadTokens: 2, cacheWriteTokens: 0, outputTokens: 1 };
    const slow = deferred<void>();
    const requests: unknown[] = [];
    (k.ctx as any).backend = { async call(method: string, payload: any) {
      requests.push([method, payload]);
      if (requests.length === 1) {
        await slow.promise;
        return { ok: true, value: { values: { tokenUsage: { ...usage, outputTokens: 99 } } } };
      }
      return { ok: true, value: { values: { tokenUsage: usage, privateData: "omit" } } };
    } };
    let props: any;
    await k.run(k.ctx, modules({ apply(ctx: any) {
      ctx.slots.register({ name: "conversation.view" }, (value: any) => { props = value; return null; });
    } }));
    const slot = k.calls.find(([kind]) => kind === "slot")![1];
    slot.render({ container: {}, sessionId: "child" });
    for (const key of ["contextTimeline", "contextPressure", "privateData", "__proto__"]) {
      assert.equal(props.useProjection(key), undefined);
      k.stores.pop()?.subscribe(() => {})();
    }
    assert.equal(props.useProjection("tokenUsage"), undefined);
    const store = k.stores.pop()!;
    assert.ok(store, "投影须接入 React 的订阅");
    assert.deepEqual(requests, []);
    const first = store.subscribe(() => {});
    const second = store.subscribe(() => {});
    k.intervals.forEach((tick) => tick());
    assert.deepEqual(requests, [["rpc", { channel: "/api", endpoint: "$codexpp/session-projections", payload: { sessionId: "child", keys: ["tokenUsage"] } }]]);
    first();
    assert.equal(k.intervals.size, 1);
    second();
    assert.equal(k.intervals.size, 0);
    const current = store.subscribe(() => {});
    await new Promise((done) => setImmediate(done));
    assert.deepEqual(store.get(), usage);
    slow.resolve();
    await new Promise((done) => setImmediate(done));
    assert.deepEqual(props.useProjection("tokenUsage"), usage);
    assert.equal(props.useProjection("privateData"), undefined);
    slot.render({ container: {}, sessionId: "other" });
    assert.equal(props.useProjection("tokenUsage"), undefined);
    current();
    assert.equal(k.intervals.size, 0);
    assert.deepEqual(k.failures, []);
  });

  it("跨包子插槽和工厂使用自己的投影订阅，模块卸载不影响另一包的同名会话", async () => {
    const k = await runtime();
    const calls: string[] = [];
    const backend = (owner: string) => ({ async call(_method: string, params: any) {
      calls.push(`${owner}:${params.payload.sessionId}`);
      return { ok: true, value: { values: { tokenUsage: { outputTokens: owner === "first" ? 1 : 2 } } } };
    } });
    let parent: any;
    let child: any;
    let factory: any;
    await k.run({ ...k.ctx, backend: backend("first") }, modules({ apply(ctx: any) {
      ctx.slots.register({ name: "conversation.view" }, (props: any) => { parent = props; return null; });
    } }));
    const host = await extensionHost(async (path, payload) => path === "/extensions/backend/call"
      ? { result: await backend("second").call(payload.method, payload.params) } : {});
    await k.run(host.ctx, modules({ apply(ctx: any) {
      ctx.slots.register({ name: "demo.child" }, (props: any) => { child = props; return null; });
      ctx.slots.registerFactory({ name: "demo.factory" }, (props: any) => { factory = props; return null; });
    } }));
    k.calls.find(([kind]) => kind === "slot")![1].render({ container: {} });
    renderTree(parent.renderSlot("demo.child", parent));
    renderTree(parent.renderFactorySlot("demo.factory", { ...parent, sessionId: "s-2" }));
    const subscribe = (props: any) => {
      props.useProjection("tokenUsage");
      return k.stores.at(-1)!.subscribe(() => {});
    };
    const stops = [parent, child, factory].map(subscribe);
    try {
      await new Promise((done) => setImmediate(done));
      assert.deepEqual(calls, ["first:s-1", "second:s-1", "second:s-2"]);
      assert.equal(child.useProjection("tokenUsage").outputTokens, 2);
      await host.ctx.dispose();
      assert.equal(child.useProjection("tokenUsage"), undefined);
      subscribe(child)();
      assert.equal(calls.length, 3, "卸载后的回调不能重新开始轮询");
      assert.equal(parent.useProjection("tokenUsage").outputTokens, 1);
    } finally {
      stops.forEach((stop) => stop());
      await host.ctx.dispose();
    }
    assert.deepEqual(host.failures, []);
    assert.equal(k.intervals.size, 0);
  });

  it("插件工厂可 require UI primitives，外部点击监听随组件卸载，未知模块仍拒绝", async () => {
    const k = await runtime();
    let ui: any;
    await k.run(k.ctx, [{ id: "sample", factory(require: any) {
      ui = require("@deepseek-ai/dsh-client-ui-primitives");
      assert.throws(() => require("@deepseek-ai/unknown"), /require/);
      return { apply() {} };
    } }]);
    assert.deepEqual(k.failures, []);
    for (const name of ["Tooltip", "Menu", "StateDot", "MarkdownText", "JsonTree", "useCodeHighlighter", "writeClipboard", "IconUsersOutlineRegular"]) {
      assert.equal(typeof ui[name], "function", name);
    }
    let closed = 0;
    const anchor = { current: { contains: (target: string) => target === "anchor" } };
    const panel = { current: { contains: (target: string) => target === "panel" } };
    ui.useDismissOnOutsidePointer(anchor, true, () => closed++, panel);
    for (const target of ["anchor", "panel", "outside"]) k.documentListeners.get("pointerdown")?.forEach((fn) => fn({ target }));
    assert.equal(closed, 1);
    k.effects.forEach((cleanup) => cleanup());
    assert.equal(k.documentListeners.get("pointerdown")?.size, 0);
  });

  it("会话列表丢弃上轮订阅和主动刷新之前的慢查询，最后退订使在途结果失效", async () => {
    const requests = Array.from({ length: 5 }, () => deferred<any[]>());
    let count = 0;
    const query = { listSessions: () => requests[count++].promise };
    const k = await runtime(new Map([["sessionQuery", { value: query }]]));
    let sessions: any;
    await k.run(k.ctx, modules({ apply(ctx: any) { sessions = ctx.sessions; } }));
    const seen: string[][] = [];
    const subscribe = () => sessions.list.subscribe(() => seen.push(sessions.list.getSnapshot().ids));
    const first = subscribe();
    first();
    const second = subscribe();
    requests[1].resolve([{ id: "new" }]);
    await requests[1].promise;
    requests[0].resolve([{ id: "old" }]);
    await requests[0].promise;
    const older = sessions.refresh();
    const newer = sessions.refresh();
    requests[3].resolve([{ id: "latest" }]);
    await newer;
    requests[2].resolve([{ id: "earlier" }]);
    await older;
    k.intervals.forEach((tick) => tick());
    second();
    requests[4].resolve([{ id: "late" }]);
    await requests[4].promise;
    assert.deepEqual(seen, [["new"], ["latest"]]);
    assert.deepEqual(sessions.list.getSnapshot().ids, ["latest"]);
    assert.equal(k.intervals.size, 0);
    assert.deepEqual(k.failures, []);
  });

  it("当前会话在恢复订阅时立即同步，轮询只通知变化，返回首页时清空", async () => {
    const k = await runtime();
    let selection: any;
    await k.run(k.ctx, modules({ apply(ctx: any) { selection = ctx.uiWorkspace.selection; } }));
    const seen: unknown[] = [];
    const subscribe = () => selection.subscribe(() => seen.push(selection.getSnapshot().sessionId));
    const first = subscribe();
    assert.deepEqual(seen, []);
    assert.equal(k.intervals.size, 1);
    first();
    assert.equal(k.intervals.size, 0);
    k.view.sessionId = "s-2";
    const second = subscribe();
    assert.deepEqual(selection.getSnapshot(), { sessionId: "s-2" });
    assert.deepEqual(seen, ["s-2"]);
    k.intervals.forEach((tick) => tick());
    k.view.sessionId = "";
    k.intervals.forEach((tick) => tick());
    assert.deepEqual(seen, ["s-2", undefined]);
    second();
    assert.equal(k.intervals.size, 0);
  });

  it("消息流式重画、虚拟化移除、重新挂载与注销逐个卸载 React root，同批移动保留", async () => {
    const k = await runtime();
    const host = await extensionHost();
    host.message.attached = true;
    await k.run(host.ctx, modules({ apply(ctx: any) {
      ctx.slots.register({ name: "conversation.chat.assistant-actions" }, () => null);
    } }));
    for (const text of ["AB", "ABC", "ABC"]) {
      host.info.text = text;
      host.refresh();
    }
    host.prune();
    await Promise.resolve();
    assert.deepEqual(k.roots, [1, 1, 0]);
    host.message.attached = false;
    host.prune();
    host.prune();
    await Promise.resolve();
    assert.deepEqual(k.roots, [1, 1, 1]);
    host.message.attached = true;
    host.refresh();
    host.info.conversationId = "other";
    host.refresh();
    await host.ctx.dispose();
    assert.deepEqual(k.roots, [1, 1, 1, 1, 1]);
    assert.deepEqual(host.failures, []);
  });

  it("独立页面切换、关闭与注销各卸载一次，保留 onCleanup 及 render 内同步关闭", async () => {
    const k = await runtime();
    const host = await extensionHost();
    await k.run(host.ctx, modules({ apply(ctx: any) {
      ctx.slots.register({ name: "sidebar.panellist" }, () => null);
    } }));
    let cleaned = 0;
    const page = host.registry.pages.values().next().value;
    page.onCleanup = () => cleaned++;
    host.open();
    host.open();
    host.close();
    host.close();
    const render = page.render;
    page.render = (props: any) => { props.close(); return render(props); };
    host.open();
    page.render = render;
    host.open();
    await host.ctx.dispose();
    assert.equal(cleaned, 4);
    host.close();
    assert.equal(cleaned, 4);
    assert.deepEqual(k.roots, [1, 1, 1, 1]);
    assert.deepEqual(host.failures, []);
  });

  it("可选依赖缺了照样加载，必需依赖缺了不加载；配置交给 apply，全部 apply 后发 ready", async () => {
    const k = await runtime();
    const seen: string[] = [];
    await k.run(k.ctx, [
      ...modules({ inject: { store: { required: false }, slots: true }, apply(ctx: any, config: any) {
        seen.push(`apply:${config.greeting}`);
        ctx.on("ready", () => seen.push("ready"));
        ctx.inject(["store"], () => seen.push("store 段不该激活"));
      } }),
      ...modules({ inject: ["store"], apply() { seen.push("必需依赖缺了不该加载"); } }),
    ], { packageName: "demo", config: { greeting: "hey" } });
    assert.deepEqual(seen, ["apply:hey", "ready"]);
    assert.equal(k.failures.length, 1, k.failures.join("\n"));
    assert.match(k.failures[0], /依赖 store/);
  });

  it("shortcuts / commandUi / theme 桥接到 Codex++ 的快捷键、斜杠命令与主题；inputTriggers 只记说明", async () => {
    const k = await runtime();
    const ran: string[] = [];
    await k.run(k.ctx, modules({ inject: ["shortcuts", "commandUi", "theme", "inputTriggers"], apply(ctx: any) {
      ctx.shortcuts.register({
        id: "demo.toggle",
        label: () => "Toggle",
        defaults: { "web:mac": { code: "KeyK", modifiers: ["primary", "shift"] } },
        resolve: () => ({ status: "handled", run: () => ran.push("shortcut") }),
      });
      ctx.commandUi.register({ name: "hello", available: () => true, ui: { kind: "action", run: ({ sessionId }: any) => ran.push(`action:${sessionId}`) } });
      ctx.commandUi.register({ name: "pick", available: () => true, ui: {
        kind: "popupSelect",
        options: async () => [{ id: "a", label: "A" }, { id: "b", label: "B" }],
        onSelect: (option: any) => ran.push(`picked:${option.id}`),
      } });
      ctx.theme.register({ id: "night", colorScheme: "dark", tokens: { "bg-primary": "#000" } });
      ctx.theme.setTheme("night");
      ctx.inputTriggers.register({ trigger: "@", name: "files" });
    } }), { packageName: "demo" });
    const shortcut = k.calls.find(([kind]) => kind === "shortcut")![1];
    assert.equal(shortcut.key, "Mod+Shift+K");
    shortcut.run({ event: { target: null } });
    const commands = k.calls.filter(([kind]) => kind === "command").map(([, definition]) => definition);
    assert.deepEqual(commands.map((command) => command.name), ["hello", "pick"]);
    await commands[0].run("", { toast() {} });
    await commands[1].run("", { toast() {} });
    assert.deepEqual(ran, ["shortcut", "action:s-1", "picked:b"]);
    assert.deepEqual(k.calls.find(([kind]) => kind === "theme")![1].variables, { "--bg-primary": "#000" });
    assert.deepEqual(k.themeCalls, ["night"]);
    assert.equal(k.failures.length, 1);
    assert.match(k.failures[0], /输入触发源 @files/);
  });

  it("ctx.remote 按宿主半边的 typert 描述调方法（命名参数）；stream 方法经 rpc.open 分批拉取并送上行", async () => {
    const k = await runtime();
    const backendCalls: Array<[string, any]> = [];
    const pulls: any[] = [{ items: [">a"], done: false }, { items: [">b"], done: true }];
    (k.ctx as any).backend = {
      async call(method: string, payload: any) {
        backendCalls.push([method, payload]);
        if (method === "rpc" && payload.endpoint === "$codexpp/typert-descriptors") {
          return { ok: true, value: [
            { namespace: "notes", method: "add", parameters: [{ name: "text", wire: "text" }] },
            { namespace: "notes", method: "watch", mode: "stream", uplink: true, parameters: [{ name: "prefix", wire: "prefix" }] },
          ] };
        }
        if (method === "rpc" && payload.endpoint === "notes/add") return { ok: true, value: `added ${payload.payload.args.text}` };
        if (method === "rpc") return { ok: false, error: { code: "gateway/unknown-endpoint", message: "nope", details: {} } };
        if (method === "rpcOpen") return { ok: true, id: "s1" };
        if (method === "rpcPull") return pulls.shift() ?? { items: [], done: true };
        return { ok: true };
      },
    };
    const seen: unknown[] = [];
    await k.run(k.ctx, modules({ inject: ["remote", "remote.notes"], async apply(ctx: any) {
      seen.push(await ctx.remote.notes.add("hi"));
      try {
        await ctx.remote.other.thing(1, 2);
      } catch (error: any) {
        seen.push(error.code);
      }
      const handle = ctx.remote.notes.watch(">");
      handle.send("a");
      handle.end();
      for await (const item of handle) seen.push(item);
    } }), { packageName: "demo" });
    assert.deepEqual(seen, ["added hi", "gateway/unknown-endpoint", ">a", ">b"], k.failures.join("\n"));
    const other = backendCalls.find(([method, payload]) => method === "rpc" && payload.endpoint === "other/thing");
    assert.deepEqual(other?.[1].payload, { positional: [1, 2] }, "没有描述的 namespace 按位置传参");
    const opened = backendCalls.find(([method]) => method === "rpcOpen");
    assert.deepEqual(opened?.[1], { channel: "/api", endpoint: "notes/watch", payload: { args: { prefix: ">" } } });
    await new Promise((resolve) => setTimeout(resolve, 0));
    assert.ok(backendCalls.some(([method, payload]) => method === "rpcPush" && payload.items[0] === "a"), "上行送上去了");
    assert.ok(!backendCalls.some(([method]) => method === "rpcClose"), "正常结束时宿主已清掉这个流，不必再关");
    assert.deepEqual(k.failures, []);
  });

  it("双键组合（secondCode）由运行时自己的键盘监听匹配；固定序列经 observeFixedInput 交给插件；目录与键帽同 dsh", async () => {
    const k = await runtime();
    const ran: string[] = [];
    let shortcuts: any;
    await k.run(k.ctx, modules({ inject: ["shortcuts"], apply(ctx: any) {
      shortcuts = ctx.shortcuts;
      ctx.shortcuts.register({
        id: "demo.chord",
        label: () => "Chord",
        defaults: { "web:macos": { code: "KeyK", secondCode: "KeyJ", modifiers: [] } },
        regions: ["page"],
        modals: [],
        resolve: () => ({ status: "handled", run: () => ran.push("chord") }),
      });
      ctx.shortcuts.registerFixed({ id: "demo.top", label: () => "Top", keys: ["g", "g"], bindings: [{ code: "KeyG", modifiers: [] }], group: "application" });
      // 插件自己认 `g g`：两次 G 之间没有别的键、没有被 reset 打断。
      let count = 0;
      ctx.shortcuts.observeFixedInput((input: any) => {
        if (input.type === "reset" || input.gesture.code !== "KeyG") {
          count = 0;
          return;
        }
        count += 1;
        if (count === 2) {
          input.consume();
          ran.push("gg");
          count = 0;
        }
      });
    } }), { packageName: "demo" });
    assert.equal(k.calls.filter(([kind]) => kind === "shortcut").length, 0, "双键组合不走 Codex++ 的单键快捷键");
    // 先按住 J 再按 K（顺序无关）。
    k.key("keydown", "KeyJ");
    const chord = k.key("keydown", "KeyK");
    k.key("keyup", "KeyK");
    k.key("keyup", "KeyJ");
    assert.equal(chord.prevented, true);
    // 只按 K 不触发。
    k.key("keydown", "KeyK");
    k.key("keyup", "KeyK");
    // g g：中间被点一下（reset）就作废，重来一次才算。
    k.key("keydown", "KeyG"); k.key("keyup", "KeyG");
    k.key("pointerdown", "");
    k.key("keydown", "KeyG"); k.key("keyup", "KeyG");
    const second = k.key("keydown", "KeyG"); k.key("keyup", "KeyG");
    assert.equal(second.prevented, true);
    assert.deepEqual(ran, ["chord", "gg"]);
    assert.deepEqual(shortcuts.catalog.getSnapshot().map((row: any) => [row.id, row.keys.join("")]), [["demo.chord", "JK"]]);
    assert.deepEqual(shortcuts.fixedCatalog.getSnapshot().map((row: any) => row.id), ["demo.top"]);
    assert.deepEqual(shortcuts.describeBinding({ code: "KeyJ", secondCode: "KeyK", modifiers: ["primary"] }).keys, ["⌘", "J", "K"]);
    assert.equal(shortcuts.stopSequenceMs, 500);
    assert.deepEqual(k.failures, []);
  });

  it("新映射的插槽落到 Codex++ 的位置；双键组合不交给 Codex++ 的单键快捷键", async () => {
    const k = await runtime();
    for (const [name, slot] of [
      ["conversation.approval.detail", "approval"],
      ["conversation.input.activity", "activity.after"],
      ["conversation.hero.workspace", "home.above"],
      ["conversation.session.header.lineage", "header.title"],
    ]) assert.equal(k.slotMap[name]?.slot, slot, name);
    await k.run(k.ctx, modules({ inject: ["slots"], apply(ctx: any) {
      ctx.slots.register({ name: "rightbar.session", label: "Panel" }, () => null);
      ctx.slots.register({ name: "tool.view.cordis", key: "cordis_inspect" }, () => null);
      ctx.slots.register({ name: "conversation.approval.detail" }, () => null);
    } }), { packageName: "demo" });
    assert.deepEqual(k.calls.map(([kind]) => kind), ["sidePanel", "toolView", "slot"]);
    assert.deepEqual(k.calls[1][1].tools, ["cordis_inspect"]);
    assert.equal(k.calls[2][1].slot, "approval");
    assert.equal(k.shortcutKey({ code: "KeyG", secondCode: "KeyH", modifiers: ["primary"] }), "");
    assert.equal(k.shortcutKey({ code: "Digit1", modifiers: ["alt"] }), "Alt+1");
    assert.deepEqual(k.failures, []);
  });

  it("对不上 Codex++ 位置的插槽作为子插槽：父组件 renderSlot / renderSlotChain 渲染，factory 经 renderFactorySlot", async () => {
    const k = await runtime();
    let parentProps: any;
    await k.run(k.ctx, modules({ inject: ["slots"], apply(ctx: any) {
      ctx.slots.register({ name: "conversation.approval.detail" }, (props: any) => { parentProps = props; return null; });
      ctx.slots.register({ name: "demo.child", order: 2 }, (props: any) => `second:${props.label}`);
      ctx.slots.register({ name: "demo.child", order: 1 }, (props: any) => `first:${props.label}`);
      ctx.slots.register({ name: "demo.keyed", key: "bash" }, () => "bash-view");
      ctx.slots.register({ name: "demo.keyed", key: "web" }, () => "web-view");
      ctx.slots.register({ name: "demo.chain", select: (owner: any) => (owner.kind === "quota" ? { left: 3 } : null) }, (props: any) => `quota:${props.matched.left}`);
      ctx.slots.registerFactory({ name: "demo.card", scope: "root", slots: { footer: {} } }, (props: any) => {
        const Footer = props.useFactorySlot("footer", () => "default-footer");
        return [`card:${props.title}`, Footer({})];
      });
    } }), { packageName: "demo" });
    k.calls.find(([kind]) => kind === "slot")![1].render({ container: {} });
    assert.ok(parentProps, "映射到 approval 的父组件拿到了 props");
    assert.deepEqual(renderTree(parentProps.renderSlot("demo.child", { label: "x" })), ["first:x", "second:x"], "按 order 渲染全部条目");
    assert.deepEqual(renderTree(parentProps.renderSlot("demo.keyed", {}, { entryKey: "web" })), ["web-view"], "keyed 按 entryKey 分派");
    assert.equal(renderTree(parentProps.renderSlot("demo.none", {}, { fallback: "empty" })), "empty");
    assert.deepEqual(renderTree(parentProps.renderSlotChain("demo.chain", { kind: "quota" })), ["quota:3"], "chain 取第一个 select 命中的");
    assert.equal(renderTree(parentProps.renderSlotChain("demo.chain", { kind: "other" }, { fallback: null })), null);
    assert.deepEqual(renderTree(parentProps.renderFactorySlot("demo.card", { title: "T" })), ["card:T", "default-footer"]);
    assert.deepEqual(renderTree(parentProps.renderFactorySlot("demo.card", { title: "T" }, { slots: { footer: () => "custom-footer" } })), ["card:T", "custom-footer"]);
    assert.deepEqual(k.slotEntries("demo.child").map((entry: any) => entry.order), [1, 2]);
    assert.deepEqual(k.failures, [], "子插槽有人渲染就不算失败");
  });
});
