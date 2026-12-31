import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { describe, it } from "node:test";
import vm from "node:vm";

const catalog = readFileSync(new URL("../../../assets/inject/renderer-inject/70-model-catalog.js", import.meta.url), "utf8");
const helpers = catalog.slice(catalog.indexOf("  function codexPerModelContextEnabled("),
  catalog.indexOf("  function patchAppServerModelRequestClient("));
const service = readFileSync(new URL("../../../assets/inject/renderer-inject/30-service-tier.js", import.meta.url), "utf8");
const reload = service.slice(service.indexOf("  async function resumeCodexThreadAfterUnload("),
  service.indexOf("  function codexManagedSessionConnection(")) + service.slice(service.indexOf("  function codexThreadReloadParams("),
  service.indexOf("  async function reloadCodexManagedSessionConnection("));

function runtime() {
  const calls: { method: string; params: any; options: any }[] = [];
  const state = {
    relayMode: "aggregate", profileEnabled: true, hostId: "local", status: "idle", turns: 1, fail: "", unloaded: false, ephemeral: false,
    unloadPolls: 0, unsubscribed: false, nativeWindow: 131072, sentWindows: [] as number[],
    threadModel: "", threadModelProvider: "", targetProvider: "", providerSyncEnabled: false,
    nativeCatalog: ["selected", "other"],
    runtime: { status: "ok", models: {
      selected: { model_context_window: 131072, model_auto_compact_token_limit: 117964 },
      other: { model_context_window: 65536, model_auto_compact_token_limit: 50000 },
    } } as any,
  };
  const snapshot = {
    thread: { id: "thread", status: { type: "idle" } }, model: "selected", modelProvider: "fixture",
    cwd: "C:/project", approvalPolicy: "never", approvalsReviewer: "user", reasoningEffort: "high",
    runtimeWorkspaceRoots: ["C:/project", "C:/data"], serviceTier: "default",
    sandbox: { type: "workspaceWrite", writableRoots: ["C:/data"], networkAccess: true,
      excludeTmpdirEnvVar: true, excludeSlashTmp: false },
  };
  const storage = new Map<string, string>();
  const storageApi = {
    get length() { return storage.size; },
    key: (index: number) => [...storage.keys()][index],
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
    removeItem: (key: string) => storage.delete(key),
  };
  const view = {
    id: "thread", label: "Selected", host: "local", placement: "thread",
    // currentSessionRef 的返回值；null 时按 id / host 组一份侧栏里解析出的引用。
    ref: null as null | { session_id: string; title: string; host_id?: string | null },
  };
  const trigger = { getBoundingClientRect: () => ({ width: 80 }), querySelector: () => ({ textContent: view.label }) };
  const newComposer = () => ({ isConnected: true, getBoundingClientRect: () => ({ width: 300 }),
    querySelectorAll: () => [trigger], getAttribute: () => view.placement });
  let composer = newComposer();
  const observers = new Set<() => void>();
  // Codex 换页时整个输入框节点都会换掉。
  const navigate = (placement: string, id: string) => {
    composer.isConnected = false;
    composer = newComposer();
    Object.assign(view, { placement, id });
    for (const notify of [...observers]) notify();
  };
  const events: string[] = [];
  const diagnostics: { event: string; detail: any }[] = [];
  const startNow = Date.now();
  let now = startNow;
  const send = async (method: string, params: any, options: any) => {
    calls.push({ method, params, options });
    if (state.fail === method && (method !== "thread/resume" || params.config)) throw new Error("fixture failure");
    if (method === "thread/read") {
      return {
        thread: {
          ephemeral: state.ephemeral,
          status: { type: state.unloaded ? "notLoaded" : state.status },
          ...(state.threadModel ? { model: state.threadModel } : {}),
          ...(state.threadModelProvider ? { modelProvider: state.threadModelProvider } : {}),
        },
      };
    }
    if (method === "model/list") return { data: state.nativeCatalog.map((model) => ({ model })), nextCursor: null };
    if (method === "thread/turns/list") return { data: state.turns ? [{}] : [] };
    if (method === "thread/unsubscribe") {
      state.unsubscribed = true;
      state.unloaded = state.unloadPolls === 0;
      return { status: "unsubscribed" };
    }
    if (method === "thread/loaded/list") {
      if (state.unsubscribed && state.unloadPolls > 0 && --state.unloadPolls === 0) state.unloaded = true;
      return { data: state.unloaded ? [] : ["thread"] };
    }
    if (method === "thread/resume") {
      if (state.unloaded && params.config) state.nativeWindow = params.config.model_context_window;
      state.unsubscribed = state.unloaded = false;
      return snapshot;
    }
    if (method === "turn/start") state.sentWindows.push(state.nativeWindow);
    return {};
  };
  const context = vm.createContext({
    window: { __codexSessionDeleteBridge: {}, localStorage: storageApi }, Map, Set,
    Date: { now: () => now },
    setTimeout: (callback: () => void, delay: number) => { now += delay; callback(); },
    document: {
      querySelectorAll: () => [composer],
      // 侧栏选中项始终标着本机：归属不能再从它推断。
      querySelector: (selector: string) => selector.includes('data-composer-placement="home"')
        ? (view.placement === "home" ? composer : null) : { getAttribute: () => "local" },
      documentElement: {},
    },
    MutationObserver: class {
      notify: () => void;
      constructor(callback: () => void) { this.notify = () => callback(); }
      observe() { observers.add(this.notify); }
      disconnect() { observers.delete(this.notify); }
    },
    codexPlusCurrentSessionId: () => view.id,
    currentSessionRef: () => view.ref ?? { session_id: view.id, title: "", host_id: view.host },
    normalizedCodexThreadUuid: (value: unknown) => {
      const id = String(value || "").trim().replace(/^local:/i, "");
      return /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(id) ? id : "";
    },
    codexPlusModelMetadata: () => null,
    codexPlusModelPickerNativeLabelKey: (label: string) => label.toLowerCase(),
    codexPlusEmitExtensionEvent: (event: string) => events.push(event),
    codexRemoteSessionActiveProfile: () => state.profileEnabled ? { relayMode: state.relayMode } : null,
    codexRemoteSessionTargetProvider: () => state.targetProvider,
    codexPlusBackendSettings: { get providerSyncEnabled() { return state.providerSyncEnabled; } },
    codexModelCatalog: { get runtimeContext() { return state.runtime; } },
    codexPlusModelCollectionSnapshots: new WeakMap(),
    loadCodexModelCatalog: async () => ({ model: "selected", runtimeContext: state.runtime }),
    codexBridgePreparationReadTimeoutMs: 8000,
    codexManagedSessionRecoveryOptions: () => ({ timeoutMs: 5000 }),
    applyCodexRemoteSessionProviderOverride: (_method: string, params: any) => params,
    applyCodexManagedSessionConnection: (_method: string, params: any) => params,
    modelResponseHostId: (params: any, fallback: string) => params?.hostId || fallback,
    sendCodexPlusDiagnostic(event: string, detail: any) { diagnostics.push({ event, detail }); },
  });
  vm.runInContext(reload + helpers
    + "\nglobalThis.api = { home: codexSetHomeContext, open: preloadCodexThreadColdContext, prepare: prepareCodexThreadContextStart, preload: typeof preloadCodexThreadColdContext === 'function' ? preloadCodexThreadColdContext : null, note: noteCodexThreadRuntimeContext, refresh: refreshCodexThreadModelBeforeTurn, session: codexSessionContextService() };", context);
  const api = context.api;
  const client = { hostId: "local" };
  const turn = { threadId: "thread", collaborationMode: { settings: { model: "selected", reasoning_effort: "max" } } };
  const refresh = () => api.refresh(client, send, "turn/start", turn, { clientUserMessageId: "user-message" });
  return { api, context, calls, state, snapshot, send, client, turn, refresh, view, events, storage, diagnostics, navigate, observers, elapsed: () => now - startNow };
}

describe("runtime context refresh", () => {
  it("uses the current warm model for an implicit turn even when the catalog default matches the observed window", async () => {
    const env = runtime();
    env.snapshot.model = "other";
    env.state.threadModel = "selected";
    env.state.runtime.effectiveWindows = { selected: 131072, other: 65536 };
    env.context.window.__codexPlusObservedContextWindows = new Map([["thread", 131072]]);
    const turn = { threadId: "thread", input: [{ type: "text", text: "continue" }] };
    assert.equal(await env.api.refresh(env.client, env.send, "turn/start", turn, {}), true);
    assert.deepEqual(env.calls.map(call => call.method),
      ["thread/read", "thread/turns/list", "thread/resume", "thread/unsubscribe", "thread/loaded/list", "thread/resume"]);
    const reload = env.calls.at(-1)!.params;
    assert.equal(reload.model, "other");
    assert.equal(reload.config.model_context_window, 65536);
    assert.equal(reload.config.model_auto_compact_token_limit, 50000);
    assert.equal("model" in turn, false);
    await env.send("turn/start", turn, {});
    assert.deepEqual(env.state.sentWindows, [65536]);
  });

  it("uses a confirmed cold model but never substitutes the catalog default for an unknown implicit selection", async () => {
    const env = runtime();
    env.state.unloaded = true;
    const turn = { threadId: "thread" };
    assert.equal(await env.api.refresh(env.client, env.send, "turn/start", turn, {}), null);
    assert.deepEqual(env.calls.map(call => call.method), ["thread/read"]);
    env.state.threadModel = "other";
    assert.equal(await env.api.refresh(env.client, env.send, "turn/start", turn, {}), true);
    assert.equal(env.calls.at(-1)!.params.model, "other");
    assert.equal(env.calls.at(-1)!.params.config.model_context_window, 65536);
    env.state.turns = 0;
    env.calls.length = 0;
    assert.equal(await env.api.refresh(env.client, env.send, "turn/start", turn, {}), null);
    assert.deepEqual(env.calls.map(call => call.method), ["thread/read", "thread/turns/list"]);
  });

  it("keeps model discovery under the same thread lock and rejects a different thread's snapshot", async () => {
    const env = runtime();
    const turn = { threadId: "thread" };
    let release!: () => void;
    const blocked = new Promise<void>(resolve => { release = resolve; });
    const delayed = async (method: string, params: any, options: any) => {
      if (method === "thread/read") await blocked;
      return env.send(method, params, options);
    };
    const waiting = env.api.refresh(env.client, delayed, "turn/start", turn, {});
    await assert.rejects(env.refresh(), /正在检查连接/);
    env.snapshot.thread.id = "another";
    release();
    assert.equal(await waiting, null);
    assert.equal(env.context.window.__codexPlusContextRefreshPending.size, 0);
    assert.ok(!env.calls.some(call => call.method === "thread/unsubscribe"));
    env.state.fail = "thread/read";
    assert.equal(await env.api.refresh(env.client, env.send, "turn/start", turn, {}), false);
    assert.equal(env.context.window.__codexPlusContextRefreshPending.size, 0);
  });

  it("uses the changed window for the first native turn after a deferred edit", async () => {
    const env = runtime();
    env.state.status = "active";
    env.state.fail = "thread/read";
    assert.equal((await env.api.session.set("thread", "selected", 320000)).status, "deferred");
    assert.equal(env.api.session.read().config.model_context_window, 320000);
    assert.equal((await env.api.session.set("thread", "selected", 400000)).status, "deferred");
    assert.equal(env.api.session.read().config.model_context_window, 400000);
    assert.deepEqual(env.events, ["sessionContext/changed", "sessionContext/changed"]);
    assert.equal(env.calls.length, 0, "saving must not use the native request queue");
    assert.equal(env.state.nativeWindow, 131072, "the running turn keeps its original window");
    await env.send("turn/interrupt", { threadId: "thread" }, {});
    assert.deepEqual(env.calls.map((call) => call.method), ["turn/interrupt"]);
    env.state.fail = "";
    env.state.status = "idle";
    env.state.unloadPolls = 3;

    await env.refresh();
    await env.send("turn/start", env.turn, {});

    assert.deepEqual(env.state.sentWindows, [400000], "a warm resume ignores config overrides");
    assert.equal(env.calls.filter((call) => call.method === "thread/loaded/list").length, 3);
  });

  it("restores the subscription and sends once on the old window until a cold load", async () => {
    const env = runtime();
    env.state.status = "active";
    await env.api.session.set("thread", "selected", 400000);
    env.state.status = "idle";
    env.state.unloadPolls = Infinity;
    const submit = async () => {
      await env.refresh();
      await env.send("turn/start", env.turn, {});
    };
    await submit();
    assert.equal(env.state.unsubscribed, false);
    assert.equal(env.context.window.__codexPlusThreadContexts.size, 0);
    assert.deepEqual(env.state.sentWindows, [131072]);
    assert.equal(env.api.session.read().override, 400000);
    await submit();
    assert.equal(env.calls.filter(c => c.method === "thread/unsubscribe").length, 1);
    env.state.unloaded = true;
    await submit();
    assert.deepEqual(env.state.sentWindows, [131072, 131072, 400000]);
  });

  it("uses the saved window on a cold desktop open without warming unrelated sessions", async () => {
    const env = runtime();
    const open = (id: string, host = "local") => env.api.open({ conversationId: id }, host,
      async (method: string, params: any, options: any) => {
        const result = await env.send(method, params, options);
        if (method === "thread/read") Object.assign(result.thread!, { id, model: "selected" });
        return result;
      });
    await env.api.session.set("thread", "selected", 500000);
    await open("other", "remote");
    await open("thread", "remote");
    assert.equal(env.calls.length, 0);
    await open("thread");
    assert.deepEqual(env.calls.map(c => c.method), ["thread/read"]);
    env.state.unloaded = true;
    await open("thread");
    assert.equal(env.state.nativeWindow, 500000);
    assert.equal(await env.refresh(), null);
    assert.equal(env.calls.some(c => c.method === "thread/unsubscribe"), false);
  });

  it("checks later loaded pages before accepting a new window", async () => {
    const env = runtime();
    env.state.unloadPolls = Infinity;
    await env.api.session.set("thread", "selected", 500000);
    let nextPages = 0;
    const paged = async (method: string, params: any, options: any) => {
      if (method === "thread/loaded/list") {
        if (!params.cursor) return { data: ["other"], nextCursor: "more" };
        assert.equal(params.cursor, "more");
        nextPages++;
      }
      return env.send(method, params, options);
    };
    assert.equal(await env.api.refresh(env.client, paged, "turn/start", env.turn, {}), false);
    assert.ok(nextPages > 0);
    assert.equal(env.state.unsubscribed, false);
    assert.equal(env.context.window.__codexPlusThreadContexts.size, 0);
    assert.equal(env.state.nativeWindow, 131072);
  });

  it("never sends with a lost or mismatched subscription on timeout", async () => {
    for (const invalid of ["missing", "wrong", "busy", "provider"]) {
      const env = runtime();
      env.state.unloadPolls = Infinity;
      await env.api.session.set("thread", "selected", 500000);
      const send = Object.assign(env.send, {
        restore: async () => {
          if (invalid === "missing") throw new Error("lost subscription");
          return {
            thread: { id: invalid === "wrong" ? "other" : "thread", status: { type: invalid === "busy" ? "active" : "idle" } },
            modelProvider: invalid === "provider" ? "other" : "fixture",
          };
        },
      });
      await assert.rejects(env.api.refresh(env.client, send, "turn/start", env.turn, {}), /lost subscription|无法确认会话/);
      assert.deepEqual(env.state.sentWindows, []);
      assert.equal(env.context.window.__codexPlusContextRefreshPending.size, 0);
    }
  });

  it("rejects sending when the native startup catalog is missing the selected model", async () => {
    const env = runtime();
    env.state.nativeCatalog = ["other"];
    await env.api.session.set("thread", "selected", 400000);
    await assert.rejects(env.refresh(), /尚未加载.*重启/);
    assert.equal(env.api.session.read().override, 400000);
    assert.deepEqual(env.calls.map((call) => call.method), ["thread/read", "model/list"]);
    env.state.nativeCatalog = ["selected", "other"];
    assert.equal(await env.refresh(), true);
  });

  it("sets and resets only the selected local thread and model, without inheriting on fork", async () => {
    const env = runtime();
    const session = env.api.session;
    env.state.runtime.effectiveWindowPercents = { selected: 95 };
    env.state.runtime.effectiveWindows = { selected: 124518 };
    assert.equal(session.read().defaultWindow, 131072);
    assert.equal(session.read().effectiveWindow, 124518);
    assert.equal((await session.set("thread", "selected", 200000)).status, "deferred");
    assert.equal(session.read().effectiveWindow, 190000);
    await env.refresh();
    assert.equal(env.calls.at(-1)!.params.config.model_context_window, 200000);
    assert.equal(env.calls.at(-1)!.params.config.model_auto_compact_token_limit, 179998);
    const fork = await env.api.prepare("thread/fork", { threadId: "thread", model: "selected" }, "local");
    assert.equal(fork.config.model_context_window, 131072);
    env.view.label = "Other";
    assert.equal(session.read().config.model_context_window, 65536);
    await assert.rejects(session.set("thread", "selected", 250000), /已切换/);
    env.view.label = "Selected";
    env.view.id = "other-thread";
    assert.equal(session.read().override, null);
    env.view.id = "thread";
    env.view.host = "remote";
    assert.equal(session.read(), null);
    env.view.host = "local";
    env.view.placement = "home";
    assert.equal(session.read().threadId, "");
    await assert.rejects(session.set("", "selected", 250000), /已切换/);
    env.view.placement = "thread";
    env.state.runtime.models.selected = { model_context_window: 262144, model_auto_compact_token_limit: 235928 };
    env.state.runtime.effectiveWindows.selected = 249036;
    env.context.window.__codexPlusObservedContextWindows = new Map([["thread", 190000]]);
    env.calls.length = 0;
    assert.equal(session.read().defaultWindow, 262144);
    assert.equal(session.read().override, 200000);
    assert.equal(await env.refresh(), null, "a matching native override must not reload on provider changes");
    assert.equal(env.calls.length, 0);
    await session.set("thread", "selected", null);
    assert.equal(env.storage.size, 0);
    assert.equal(session.read().effectiveWindow, 249036);
    assert.equal(env.calls.length, 0, "reset also only writes local state");
    await env.refresh();
    assert.equal(env.calls.at(-1)!.params.config.model_context_window, 262144);
    assert.deepEqual(env.events, ["sessionContext/changed", "sessionContext/changed"]);
  });

  it("does not treat a session with unresolved host as local when the sidebar row is missing", async () => {
    const env = runtime();
    const session = env.api.session;
    const id = "11111111-1111-4111-8111-111111111111";
    env.view.id = id;
    env.view.ref = { session_id: `local:${id}`, title: "", host_id: "local" };
    assert.equal(session.read().threadId, id, "a resolved local ref still counts as local");
    // 侧栏收起或会话不在列表：currentSessionRef 只能从地址取 ID，没有 host_id。
    env.view.ref = { session_id: id, title: "" };
    assert.equal(session.read(), null);
    await assert.rejects(session.set(id, "selected", 250000), /已切换/);
    // 侧栏行解析不出归属（冲突 / 未知）时 host_id 为 null。
    env.view.ref = { session_id: id, title: "", host_id: null };
    assert.equal(session.read(), null);
    // 引用指向别的会话（侧栏选中项滞后），即使那条是本机也不能借用它的归属。
    env.view.ref = { session_id: "22222222-2222-4222-8222-222222222222", title: "", host_id: "local" };
    assert.equal(session.read(), null);
    env.view.ref = { session_id: id, title: "", host_id: "remote-ssh:fixture" };
    assert.equal(session.read(), null);
    assert.equal(env.storage.size, 0);
    assert.equal(env.calls.length, 0);
    // 首页新对话没有会话 ID，仍只读展示目录默认值。
    env.view.placement = "home";
    assert.equal(session.read().threadId, "");
  });

  it("keeps display fallback separate from native stale-window detection", async () => {
    const env = runtime();
    const session = env.api.session;
    await env.refresh();
    env.context.window.__codexPlusObservedContextWindows = new Map([["thread", 124518]]);
    env.calls.length = 0;
    assert.equal(session.read().effectiveWindow, 131072);
    assert.equal(await env.refresh(), null);
    assert.equal(env.calls.length, 0, "an unspecified percentage cannot trigger a mismatch");
    await session.set("thread", "selected", 200000);
    assert.equal(await env.refresh(), true);
    env.context.window.__codexPlusObservedContextWindows.set("thread", 190000);
    env.calls.length = 0;
    await session.set("thread", "selected", 200000);
    assert.equal(await env.refresh(), null);
    assert.equal(env.calls.length, 0);
    await session.set("thread", "selected", 210000);
    env.state.ephemeral = true;
    await assert.rejects(env.refresh(), /临时会话/);
  });

  it("retains a saved reset when the following native preparation fails", async () => {
    const env = runtime();
    const session = env.api.session;
    env.state.status = "active";
    assert.equal((await session.set("thread", "selected", 250000)).status, "deferred");
    assert.equal(env.calls.length, 0);
    env.state.status = "idle";
    assert.equal(await env.refresh(), true);
    assert.equal(env.calls.at(-1)!.params.config.model_context_window, 250000);
    env.state.fail = "thread/read";
    await session.set("thread", "selected", null);
    assert.equal(await env.refresh(), false);
    assert.equal(session.read().override, null);
    env.state.fail = "";
    assert.equal(await env.refresh(), true);
    assert.equal(env.state.nativeWindow, 131072);
    env.state.runtime = { status: "failed", message: "fixture catalog unavailable" };
    await assert.rejects(session.refresh(), /fixture catalog unavailable/);
    assert.equal(session.read(), null);
  });

  it("validates the editable range and reports unsupported writes instead of success", async () => {
    const env = runtime();
    const session = env.api.session;
    for (const value of [1, 7999, 2000000.1, 2000001, Number.MAX_SAFE_INTEGER]) {
      await assert.rejects(session.set("thread", "selected", value), /8K 至 2M/);
    }
    assert.equal(env.storage.size, 0);
    assert.equal(env.calls.length, 0);
    assert.equal((await session.set("thread", "selected", 8000)).status, "deferred");
    assert.equal((await session.set("thread", "selected", 2000000)).status, "deferred");
    env.context.window.__codexSessionDeleteBridge = undefined;
    await assert.rejects(session.set("thread", "selected", 8000), /未启用/);
    env.context.window.__codexSessionDeleteBridge = {};
    env.state.runtime = { status: "unsupported", message: "fixed catalog ceiling" };
    await assert.rejects(session.set("thread", "selected", 2000000), /已切换/);
    await assert.rejects(session.refresh(), /fixed catalog ceiling/);
    assert.equal(env.storage.size, 1);
  });

  it("keeps a late edit pending without blocking the first unsaved turn", async () => {
    const env = runtime();
    env.state.turns = 0;
    await env.api.session.set("thread", "selected", 250000);
    assert.equal(await env.refresh(), false);
    assert.deepEqual(env.calls.map((call) => call.method), ["thread/read", "model/list", "thread/turns/list"]);
    assert.equal(env.api.session.read().override, 250000);
    assert.equal(env.context.window.__codexPlusThreadContexts.size, 0);
    await env.send("turn/start", env.turn, {});
    env.state.turns = 1;
    assert.equal(await env.refresh(), true);
    await env.send("turn/start", env.turn, {});
    assert.deepEqual(env.state.sentWindows, [131072, 250000]);
  });

  it("ignores undated and expired overrides and bounds storage", async () => {
    const env = runtime();
    const session = env.api.session;
    const key = 'codex-plus:thread-context:["thread","selected"]';
    const now = env.context.Date.now();
    env.storage.set(key, "400000");
    assert.equal(session.read().override, null);
    env.storage.set(key, `400000:${now - 90 * 86400000}`);
    assert.equal(session.read().override, null);
    env.storage.set("unrelated", "keep");
    for (let index = 0; index < 256; index++) {
      env.storage.set(`codex-plus:thread-context:["other-${index}","selected"]`, `400000:${now - index - 1}`);
    }
    env.storage.set('codex-plus:thread-context:["expired","selected"]', `400000:${now - 91 * 86400000}`);
    env.storage.set('codex-plus:thread-context:["undated","selected"]', "400000");
    await session.set("thread", "selected", 200000);
    assert.equal(env.storage.size, 257);
    assert.equal(env.storage.get("unrelated"), "keep");
    assert.equal(env.storage.has('codex-plus:thread-context:["expired","selected"]'), false);
    assert.equal(env.storage.has('codex-plus:thread-context:["undated","selected"]'), false);
    assert.equal(env.storage.has('codex-plus:thread-context:["other-255","selected"]'), false);
    assert.equal(session.read().override, 200000);
  });

  it("applies the home choice to the matching local composer only and binds it on success", async () => {
    const env = runtime();
    env.view.placement = "home";
    env.api.home("selected", 650000);
    const prepare = (model: string, host = "local", composer = true) =>
      env.api.prepare("thread/start", { model }, host, null, composer);
    assert.equal((await prepare("selected", "remote")).config, undefined);
    assert.equal((await prepare("other")).config.model_context_window, 65536);
    assert.equal((await prepare("selected", "local", false)).config.model_context_window, 131072);
    const params = await prepare("selected");
    assert.equal(params.config.model_context_window, 650000);
    assert.equal(params.config.thread_unload_delay_secs, 0);
    assert.equal(params.config.model_auto_compact_token_limit, Math.floor(650000 * (117964 / 131072)));
    assert.equal(env.storage.size, 0);
    env.api.note("thread/start", params, { thread: { id: "thread" } }, "local");
    assert.equal((await prepare("selected")).config.model_context_window, 131072);
    env.view.placement = "thread";
    assert.equal(env.api.session.read().override, 650000);
    assert.equal(await env.refresh(), null);
  });

  it("keeps the home choice when sending replaces the home composer before the start request", async () => {
    const env = runtime();
    Object.assign(env.view, { placement: "home", id: "" });
    env.api.home("selected", 700000);
    env.navigate("thread", "");
    const params = await env.api.prepare("thread/start", { model: "selected" }, "local", null, true);
    assert.equal(params.config.model_context_window, 700000);
    env.api.note("thread/start", params, { thread: { id: "thread" } }, "local");
    env.view.id = "thread";
    assert.equal(env.api.session.read().override, 700000);
    env.navigate("thread", "thread");
    assert.equal(env.observers.size, 0, "the finished choice is no longer watched");
  });

  it("drops the home choice after leaving home without sending", async () => {
    const env = runtime();
    const start = async () => (await env.api.prepare("thread/start", { model: "selected" }, "local", null, true))
      .config.model_context_window;
    Object.assign(env.view, { placement: "home", id: "" });
    env.api.home("selected", 700000);
    env.navigate("thread", "existing");
    assert.equal(await start(), 131072, "a start from an existing thread never takes the home choice");
    env.navigate("home", "");
    assert.equal(env.api.session.read().override, null);
    env.navigate("thread", "");
    assert.equal(await start(), 131072, "the next home composer showed the default window");
  });

  it("configures a fresh thread before its first turn without unloading it", async () => {
    const env = runtime();
    const params = await env.api.prepare("thread/start", { model: "selected", config: { unrelated: true } }, "local");
    assert.equal(params.config.unrelated, true);
    assert.equal(params.config.model_context_window, 131072);
    assert.equal(params.config.thread_unload_delay_secs, 0);
    assert.equal(env.api.session.read().config.thread_unload_delay_secs, undefined);
    env.api.note("thread/start", params, { thread: { id: "thread" } }, "local");
    env.state.turns = 0;
    assert.equal(await env.refresh(), null);
    assert.equal(env.calls.length, 0);
  });

  it("preserves explicit unload delays and leaves unmanaged starts untouched", async () => {
    const env = runtime();
    const params = { model: "selected", config: { thread_unload_delay_secs: 12 } };
    const prepared = await env.api.prepare("thread/start", params, "local");
    assert.equal(prepared.config.thread_unload_delay_secs, 12);
    assert.equal(prepared.config.model_context_window, 131072);
    const raw = { model: "selected" };
    assert.equal(await env.api.prepare("thread/start", raw, "remote"), raw);
    const unknown = { model: "unmanaged" };
    assert.equal(await env.api.prepare("thread/start", unknown, "local"), unknown);
    env.state.runtime = null;
    env.state.relayMode = "official";
    assert.equal(await env.api.prepare("thread/start", raw, "local"), raw);
  });

  it("applies same-model increases, decreases and compact-only changes once", async () => {
    const env = runtime();
    for (const [window, compact] of [[131072, 117964], [262144, 200000], [65536, 50000], [65536, 40000]]) {
      env.state.runtime.models.selected = { model_context_window: window, model_auto_compact_token_limit: compact };
      env.calls.length = 0;
      assert.equal(await env.refresh(), true);
      assert.deepEqual(env.calls.map(call => call.method),
        ["thread/read", "thread/turns/list", "thread/resume", "thread/unsubscribe", "thread/loaded/list", "thread/resume"]);
      assert.equal(env.calls.at(-1)!.params.config.model_context_window, window);
      assert.equal(env.calls.at(-1)!.params.config.model_auto_compact_token_limit, compact);
      assert.equal(env.calls.at(-1)!.params.config.thread_unload_delay_secs, 0);
      assert.equal(env.calls[2].params.config, undefined, "the warm snapshot must stay read-only");
      env.calls.length = 0;
      assert.equal(await env.refresh(), null);
      assert.equal(env.calls.length, 0);
    }
  });

  it("keeps equal-context account aliases on the native turn path even after a quota failure", async () => {
    const env = runtime();
    const params = await env.api.prepare("thread/start", { model: "selected" }, "local");
    env.api.note("thread/start", params, { thread: { id: "thread" } }, "local");
    env.state.runtime.models.alias = {
      model_auto_compact_token_limit: 117964, model_context_window: 131072,
    };
    env.state.status = "active";
    for (const model of ["alias", "selected", "alias"]) {
      env.turn.collaborationMode.settings.model = model;
      assert.equal(await env.refresh(), null);
      assert.equal(env.turn.collaborationMode.settings.model, model);
    }
    assert.equal(env.calls.length, 0, "equal limits must not unsubscribe or resume the native thread");
  });

  it("does not trust a matching signature from a previous injection that accepted warm resumes", async () => {
    const env = runtime();
    env.context.window.__codexPlusThreadContexts = new Map([["thread", "[131072,117964]"]]);
    env.state.nativeWindow = 65536;
    assert.equal(await env.refresh(), true);
    await env.send("turn/start", env.turn, {});
    assert.deepEqual(env.state.sentWindows, [131072]);
  });

  it("repairs a stale native window even when the saved context signature matches", async () => {
    const env = runtime();
    env.state.runtime.models.selected = { model_context_window: 500000, model_auto_compact_token_limit: 450000 };
    env.state.runtime.effectiveWindows = { selected: 475000 };
    const params = await env.api.prepare("thread/start", { model: "selected" }, "local");
    env.api.note("thread/start", params, { thread: { id: "thread" } }, "local");
    const observed = env.context.window.__codexPlusObservedContextWindows = new Map([["thread", 258400]]);

    assert.equal(await env.refresh(), true);
    assert.equal(env.calls.at(-1)!.params.config.model_context_window, 500000);
    assert.equal(env.calls.at(-1)!.params.config.model_auto_compact_token_limit, 450000);
    assert.equal(observed.has("thread"), false, "do not treat a pre-resume notification as new evidence");

    env.calls.length = 0;
    observed.set("thread", 258400);
    assert.equal(await env.refresh(), null, "a persistent native mismatch must not reload on every send");
    observed.set("thread", 475000);
    assert.equal(await env.refresh(), null, "compare the effective window, not the configured size");
    assert.equal(env.calls.length, 0);
    observed.set("thread", 258400);
    assert.equal(await env.refresh(), true, "a new mismatch after convergence is eligible for repair");
  });

  it("retries a native mismatch when the cold resume fails", async () => {
    const env = runtime();
    env.state.runtime.effectiveWindows = { selected: 131072 };
    assert.equal(await env.refresh(), true);
    env.context.window.__codexPlusObservedContextWindows = new Map([["thread", 65536]]);
    env.state.fail = "thread/resume";
    // 无手动覆盖时放行发送且不再每轮重复等待；会话自然卸载后重新尝试并修复。
    assert.equal(await env.refresh(), false);
    assert.equal(env.state.unsubscribed, false);
    env.state.fail = "";
    env.state.unloaded = true;
    assert.equal(await env.refresh(), true);

    // 有手动覆盖时仍严格报错，并在下次提交立即重试。
    await env.api.session.set("thread", "selected", 200000);
    env.state.fail = "thread/resume";
    await assert.rejects(env.refresh(), /fixture failure/);
    env.state.fail = "";
    assert.equal(await env.refresh(), true);
  });

  it("still checks thread safety when an account alias changes the actual context limits", async () => {
    const env = runtime();
    const params = await env.api.prepare("thread/start", { model: "selected" }, "local");
    env.api.note("thread/start", params, { thread: { id: "thread" } }, "local");
    env.turn.collaborationMode.settings.model = "other";
    env.state.status = "active";
    assert.equal(await env.refresh(), false);
    assert.deepEqual(env.calls.map(call => call.method), ["thread/read"]);
    env.view.label = "Other";
    await env.api.session.set("thread", "other", 100000);
    env.calls.length = 0;
    await assert.rejects(env.refresh(), /当前回复/);
    assert.deepEqual(env.calls.map(call => call.method), ["thread/read", "model/list"]);
  });

  it("refreshes context after a finished turn leaves a system error status", async () => {
    const env = runtime();
    env.state.status = "systemError";
    env.snapshot.thread.status.type = "systemError";
    assert.equal(await env.refresh(), true);
    assert.deepEqual(env.calls.map(call => call.method),
      ["thread/read", "thread/turns/list", "thread/resume", "thread/unsubscribe", "thread/loaded/list", "thread/resume"]);
    assert.equal(env.calls.at(-1)!.params.config.model_context_window, 131072);
  });

  it("uses collaboration-mode model selection and preserves permissions and workspace settings", async () => {
    const env = runtime();
    env.turn.collaborationMode.settings.model = "other";
    await env.refresh();
    const params = env.calls.at(-1)!.params;
    assert.equal(params.model, "other");
    assert.equal(params.modelProvider, "fixture");
    assert.equal(params.config.model_reasoning_effort, "max");
    assert.equal(params.config.model_context_window, 65536);
    assert.deepEqual(params.runtimeWorkspaceRoots, env.snapshot.runtimeWorkspaceRoots);
    assert.equal(params.cwd, env.snapshot.cwd);
    assert.equal(params.approvalPolicy, "never");
    assert.equal(params.serviceTier, "default");
    assert.equal(params.sandbox, "workspace-write");
    assert.deepEqual(Array.from(params.config.sandbox_workspace_write.writable_roots), ["C:/data"]);
    assert.equal(params.config.sandbox_workspace_write.network_access, true);
    assert.equal(env.calls[0].options.clientUserMessageId, undefined);
  });

  it("never unloads busy or fresh threads and releases its lock after errors", async () => {
    const env = runtime();
    env.state.status = "active";
    assert.equal(await env.refresh(), false);
    assert.deepEqual(env.calls.map(call => call.method), ["thread/read"]);
    assert.equal(env.context.window.__codexPlusContextRefreshPending?.size ?? 0, 0);
    await env.api.session.set("thread", "selected", 250000);
    env.calls.length = 0;
    await assert.rejects(env.refresh(), /当前回复/);
    assert.deepEqual(env.calls.map(call => call.method), ["thread/read", "model/list"]);
    assert.equal(env.context.window.__codexPlusContextRefreshPending?.size ?? 0, 0);
    await env.api.session.set("thread", "selected", null);
    env.state.status = "idle";
    env.state.turns = 0;
    env.calls.length = 0;
    // #3062：没有历史的新线程（26.1106 的 attachToSource 侧聊）放行原生首轮，不卸载、不记签名。
    assert.equal(await env.refresh(), null);
    assert.deepEqual(env.calls.map(call => call.method), ["thread/read", "thread/turns/list"]);
    assert.equal(env.context.window.__codexPlusThreadContexts?.size ?? 0, 0);
    env.state.turns = 1;
    env.calls.length = 0;
    assert.equal(await env.refresh(), true, "the next submission applies the context once history exists");
    assert.equal(env.calls.some(call => call.method === "thread/unsubscribe"), true);
  });

  // #3041：侧边聊天是 ephemeral 分叉，没有历史也不能卸载恢复；不报「尚无历史」，也不重建。
  it("skips ephemeral side-chat forks instead of rejecting them", async () => {
    const env = runtime();
    env.state.ephemeral = true;
    env.state.turns = 0;
    assert.equal(await env.refresh(), null);
    assert.deepEqual(env.calls.map(call => call.method), ["thread/read"]);
    env.calls.length = 0;
    assert.equal(await env.refresh(), null);
    assert.deepEqual(env.calls.map(call => call.method), [], "the fork's signature is remembered");
  });

  it("does not remember failed restores and retries on the next submission", async () => {
    const env = runtime();
    await env.api.session.set("thread", "selected", 250000);
    env.state.fail = "thread/resume";
    await assert.rejects(env.refresh(), /fixture failure/);
    assert.equal(env.context.window.__codexPlusThreadContexts.size, 0);
    assert.equal(env.state.unsubscribed, false);
    env.state.fail = "";
    assert.equal(await env.refresh(), true);

    // 无手动覆盖时失败放行、不记签名，并在自然卸载后重试。
    const defaultEnv = runtime();
    defaultEnv.state.fail = "thread/resume";
    assert.equal(await defaultEnv.refresh(), false);
    assert.equal(defaultEnv.context.window.__codexPlusThreadContexts.size, 0);
    assert.equal(defaultEnv.state.unsubscribed, false);
    defaultEnv.state.fail = "";
    defaultEnv.state.unloaded = true;
    assert.equal(await defaultEnv.refresh(), true);
  });

  it("propagates native unsubscribe errors before restoring or sending a turn", async () => {
    const env = runtime();
    await env.api.session.set("thread", "selected", 250000);
    env.state.fail = "thread/unsubscribe";
    await assert.rejects(env.refresh(), /fixture failure/);
    assert.equal(env.calls.some(call => call.method === "thread/resume" && call.params.config), false);
    assert.equal(env.context.window.__codexPlusThreadContexts.size, 0);

    // 无手动覆盖时同样不发送带 config 的 resume、不记签名，但放行发送。
    const defaultEnv = runtime();
    defaultEnv.state.fail = "thread/unsubscribe";
    assert.equal(await defaultEnv.refresh(), false);
    assert.equal(defaultEnv.calls.some(call => call.method === "thread/resume" && call.params.config), false);
    assert.equal(defaultEnv.context.window.__codexPlusThreadContexts.size, 0);
  });

  it("refreshes a worker's managed catalog when its provider write switch is disabled", async () => {
    const env = runtime();
    env.state.profileEnabled = false;
    const params = await env.api.prepare("thread/start", { model: "selected" }, "local");
    assert.equal(params.config.model_context_window, 131072);
    assert.equal(await env.refresh(), true);
    assert.equal(env.calls.at(-1)!.params.config.model_context_window, 131072);
  });

  it("leaves remote, official and external catalogs alone", async () => {
    const env = runtime();
    env.client.hostId = "remote";
    assert.equal(await env.refresh(), null);
    env.client.hostId = "local";
    env.state.relayMode = "official";
    env.state.runtime = null;
    assert.equal(await env.refresh(), null);
    env.state.relayMode = "aggregate";
    env.state.runtime = null;
    assert.equal(await env.refresh(), null);
    assert.equal(env.calls.length, 0);
  });

  it("surfaces catalog failures and old fixed ceilings before sending anything", async () => {
    const env = runtime();
    for (const status of ["failed", "unsupported"]) {
      env.state.runtime = { status, message: "fixture catalog error" };
      await assert.rejects(env.refresh(), /fixture catalog error/);
    }
    assert.equal(env.calls.length, 0);
  });

  it("resumes a notLoaded thread directly with context config instead of warm-loading and unsubscribing", async () => {
    const env = runtime();
    env.state.unloaded = true;
    env.state.unloadPolls = Infinity;
    env.state.runtime.models.selected = { model_context_window: 262144, model_auto_compact_token_limit: 235928 };

    assert.equal(await env.refresh(), true);
    await env.send("turn/start", env.turn, {});

    assert.deepEqual(
      env.calls.map((call) => call.method),
      ["thread/read", "thread/turns/list", "thread/resume", "turn/start"],
    );
    assert.equal(env.calls[2].params.config.model_context_window, 262144);
    assert.equal(env.calls[2].params.config.model_auto_compact_token_limit, 235928);
    assert.equal(env.calls[2].params.config.thread_unload_delay_secs, 0);
    assert.deepEqual(env.state.sentWindows, [262144]);
  });

  it("skips unloading when an uncached default thread already reports the target effective window", async () => {
    const env = runtime();
    env.state.runtime.effectiveWindows = { selected: 131072 };
    env.context.window.__codexPlusObservedContextWindows = new Map([["thread", 131072]]);
    env.state.unloadPolls = Infinity;

    assert.equal(await env.refresh(), null);
    assert.equal(env.calls.length, 0);
    assert.equal(
      env.context.window.__codexPlusThreadContexts.get("thread"),
      '["native",131072,117964]',
    );

    // Subsequent compact-only catalog change must still trigger a reload.
    env.state.unloadPolls = 0;
    env.state.runtime.models.selected = { model_context_window: 131072, model_auto_compact_token_limit: 100000 };
    assert.equal(await env.refresh(), true);
    const lastCall = env.calls[env.calls.length - 1];
    assert.equal(lastCall?.params?.config?.model_auto_compact_token_limit, 100000);
  });

  it("applies context config on cold native thread/resume so the first turn after restart never waits to unsubscribe", async () => {
    const env = runtime();
    env.state.unloaded = true;
    env.state.unloadPolls = Infinity;
    await env.api.session.set("thread", "selected", 400000);
    env.calls.length = 0;

    const resumeParams = await env.api.prepare("thread/resume", { threadId: "thread" }, "local", env.send);
    assert.equal(resumeParams.config?.model_context_window, 400000);
    assert.equal(resumeParams.config.thread_unload_delay_secs, 0);
    const resumed = await env.send("thread/resume", resumeParams, {});
    env.api.note("thread/resume", resumeParams, resumed, "local");
    env.calls.length = 0;

    // 即使重启后尚未观测到 tokenUsage 通知且存在会话覆盖，首轮发送也无需卸载等待。
    assert.equal(await env.refresh(), null);
    assert.equal(env.calls.length, 0);
    await env.send("turn/start", env.turn, {});
    assert.deepEqual(env.state.sentWindows, [400000]);
  });

  it("reapplies the saved override when reopening an unloaded thread with a cached signature", async () => {
    const env = runtime();
    const start = await env.api.prepare("thread/start", { model: "selected" }, "local");
    env.api.note("thread/start", start, env.snapshot, "local");
    await env.api.session.set("thread", "selected", 271000);
    env.state.unloaded = true;
    const params = await env.api.prepare("thread/resume", { threadId: "thread" }, "local", env.send);
    assert.equal(params.config?.thread_unload_delay_secs, 0);
    assert.equal(params.config.model_context_window, 271000);
    env.api.note("thread/resume", params, await env.send("thread/resume", params, {}), "local");
    assert.equal(await env.refresh(), null);
    assert.equal(env.state.nativeWindow, 271000);
    assert.deepEqual(env.calls.map(call => call.method), ["thread/read", "thread/resume"]);
  });

  it("does not cache context on warm thread/resume or when the resumed thread uses another model", async () => {
    const warm = runtime();
    warm.state.unloaded = false;
    const warmParams = await warm.api.prepare("thread/resume", { threadId: "thread" }, "local", warm.send);
    assert.equal(warmParams.config, undefined);
    warm.api.note("thread/resume", warmParams, warm.snapshot, "local");
    assert.equal(warm.context.window.__codexPlusThreadContexts?.size ?? 0, 0);

    const mismatched = runtime();
    mismatched.state.unloaded = true;
    const mismatchParams = await mismatched.api.prepare("thread/resume", { threadId: "thread" }, "local", mismatched.send);
    assert.equal(mismatchParams.config?.model_context_window, 131072);
    mismatched.api.note("thread/resume", mismatchParams, { ...mismatched.snapshot, model: "other" }, "local");
    assert.equal(mismatched.context.window.__codexPlusThreadContexts?.size ?? 0, 0);
  });

  it("records forked thread context on the new thread id so its first turn skips unloading (#3615)", async () => {
    const env = runtime();
    env.state.unloadPolls = Infinity;
    const forkParams = await env.api.prepare("thread/fork", { threadId: "parent-thread", model: "selected" }, "local");
    assert.equal(forkParams.config?.model_context_window, 131072);
    assert.equal(forkParams.config.thread_unload_delay_secs, 0);
    env.api.note("thread/fork", forkParams, { thread: { id: "side-thread" } }, "local");
    assert.equal(env.context.window.__codexPlusThreadContexts?.get("side-thread"), '["native",131072,117964]');
    assert.equal(env.context.window.__codexPlusThreadContexts?.has("parent-thread"), false);

    env.calls.length = 0;
    const refreshed = await env.api.refresh(
      env.client,
      env.send,
      "turn/start",
      { threadId: "side-thread", model: "selected" },
      {},
    );
    assert.equal(refreshed, null);
    assert.equal(env.calls.length, 0);
  });

  it("inherits parent context signature on experimentalPredictionMode fork without injecting config (#3615)", async () => {
    const env = runtime();
    env.context.window.__codexPlusThreadContexts = new Map([["parent-thread", '["native",131072,117964]']]);
    const raw: { threadId: string; experimentalPredictionMode: boolean; model: string; config?: unknown } = {
      threadId: "parent-thread",
      experimentalPredictionMode: true,
      model: "selected",
    };
    const forkParams = await env.api.prepare("thread/fork", raw, "local");
    assert.equal(forkParams, raw);
    assert.equal(forkParams.config, undefined);
    env.api.note("thread/fork", forkParams, { thread: { id: "side-pred" } }, "local");
    assert.equal(env.context.window.__codexPlusThreadContexts.get("side-pred"), '["native",131072,117964]');
  });

  it("preloads a cold conversation with context config and zero unload delay without clobbering saved model (#3837)", async () => {
    const env = runtime();
    env.state.unloaded = true;
    env.state.unloadPolls = Infinity;
    await env.api.session.set("thread", "selected", 400000);
    env.calls.length = 0;

    assert.equal(typeof env.api.preload, "function", "preloadCodexThreadColdContext must be exported");
    const preloaded = await env.api.preload({ conversationId: "thread", intent: "open" }, "local", env.send);
    assert.equal(preloaded, true);
    assert.deepEqual(env.calls.map((call) => call.method), ["thread/read", "thread/resume"]);
    const resumeCall = env.calls[1].params;
    assert.equal(resumeCall.threadId, "thread");
    assert.equal(resumeCall.excludeTurns, true);
    assert.equal(Object.hasOwn(resumeCall, "model"), false, "must not overwrite saved rollout model");
    assert.equal(Object.hasOwn(resumeCall, "modelProvider"), false, "must not overwrite saved rollout provider");
    assert.equal(resumeCall.config?.model_context_window, 400000);
    assert.equal(resumeCall.config?.thread_unload_delay_secs, 0);
    env.calls.length = 0;

    // 预加载登记了上下文签名，首轮发送无需再走 thread/unsubscribe 等待 60 秒卸载。
    assert.equal(await env.refresh(), null);
    assert.equal(env.calls.length, 0);
    await env.send("turn/start", env.turn, {});
    assert.deepEqual(env.state.sentWindows, [400000]);
  });

  it("skips cold preload for warm, mismatched-provider or failing reads (#3837)", async () => {
    const warm = runtime();
    warm.state.unloaded = false;
    assert.equal(typeof warm.api.preload, "function");
    assert.equal(await warm.api.preload({ conversationId: "thread", intent: "open" }, "local", warm.send), false);
    assert.deepEqual(warm.calls.map((call) => call.method), ["thread/read"]);

    const mismatch = runtime();
    mismatch.state.unloaded = true;
    mismatch.state.providerSyncEnabled = false;
    mismatch.state.threadModelProvider = "openai";
    mismatch.state.targetProvider = "custom";
    assert.equal(await mismatch.api.preload({ conversationId: "thread", intent: "view" }, "local", mismatch.send), false);
    assert.deepEqual(mismatch.calls.map((call) => call.method), ["thread/read"]);

    const failed = runtime();
    failed.state.unloaded = true;
    failed.state.fail = "thread/read";
    assert.equal(await failed.api.preload({ conversationId: "thread", intent: "open" }, "local", failed.send), false);
  });

  it("continues sending, restores subscription and avoids repeated waits when default refresh cannot unload (#3915)", async () => {
    const env = runtime();
    env.state.nativeWindow = 258400;
    env.state.runtime.models.selected = { model_context_window: 512000, model_auto_compact_token_limit: 460800 };
    env.state.unloadPolls = Infinity;

    const first = await env.refresh();
    assert.equal(first, false, "default context refresh failure must fail-open instead of blocking turn/start");
    assert.ok(env.elapsed() <= 5000, `default unload wait must be short, got ${env.elapsed()}ms`);
    assert.equal(env.state.unsubscribed, false, "must re-subscribe after unsubscribe timeout");
    assert.equal(env.context.window.__codexPlusContextRefreshPending?.size ?? 0, 0, "pending lock must be cleared");
    const lastCall = env.calls.at(-1);
    assert.equal(lastCall?.method, "thread/resume");
    assert.equal(lastCall?.params?.threadId, "thread");
    assert.equal(lastCall?.params?.excludeTurns, true);
    assert.equal(lastCall?.params?.config, undefined);
    assert.ok(env.diagnostics.some((entry) => entry.event === "thread_model_context_refresh_failed"
      && entry.detail?.continued === true));
    await env.send("turn/start", env.turn, {});
    assert.deepEqual(env.state.sentWindows, [258400], "must continue sending with the currently loaded config");

    // 同一会话仍在加载中时，下一次发送不能再重复等待卸载。
    const beforeSecond = env.elapsed();
    env.calls.length = 0;
    assert.equal(await env.refresh(), false);
    assert.equal(env.elapsed(), beforeSecond, "subsequent turns on the same loaded session must not wait again");
    assert.equal(env.calls.some((call) => call.method === "thread/unsubscribe"), false);
    assert.equal(env.calls.some((call) => call.method === "thread/loaded/list"), false);

    // 会话自然卸载后，再次发送应能冷恢复并用上新配置。
    env.state.unloaded = true;
    env.calls.length = 0;
    assert.equal(await env.refresh(), true);
    assert.equal(env.calls.some((call) => call.method === "thread/unsubscribe"), false);
    await env.send("turn/start", env.turn, {});
    assert.deepEqual(env.state.sentWindows, [258400, 512000]);
  });

  it("fails open and restores subscription on mid-refresh errors when no override is set (#3915)", async () => {
    for (const stage of ["thread/read", "thread/turns/list", "thread/unsubscribe", "thread/loaded/list", "thread/resume"]) {
      const env = runtime();
      env.state.fail = stage;
      assert.equal(await env.refresh(), false, `${stage} failure must not block default send`);
      assert.equal(env.state.unsubscribed, false, `${stage} failure must not leave client unsubscribed`);
      assert.equal(env.context.window.__codexPlusContextRefreshPending?.size ?? 0, 0);
      assert.ok(env.diagnostics.some((entry) => entry.event === "thread_model_context_refresh_failed"
        && entry.detail?.continued === true), `${stage} must log diagnostic`);
    }

    const active = runtime();
    active.state.status = "active";
    assert.equal(await active.refresh(), false, "active thread without override must fail-open without unloading");
    assert.equal(active.calls.some((call) => call.method === "thread/unsubscribe"), false);
  });

  it("restores an unloaded session on the verified provider and connection, never the old one (#3915)", async () => {
    const env = runtime();
    env.context.applyCodexManagedSessionConnection = (_method: string, params: any) =>
      ({ ...params, modelProvider: "managed", config: { ...params.config, model_provider: "managed" } });
    const restores: any[] = [];
    // 会话已经卸载，但带新配置的恢复失败：重新订阅会把会话冷加载起来。
    const send: any = async (method: string, params: any, options: any) => {
      if (method === "thread/resume" && params.config?.model_context_window) throw new Error("fixture failure");
      return env.send(method, params, options);
    };
    send.restore = async (params: any) => { restores.push(params); env.state.unsubscribed = false; };
    assert.equal(await env.api.refresh(env.client, send, "turn/start", env.turn, {}), false);
    assert.equal(restores.length, 1);
    assert.equal(restores[0].modelProvider, "managed");
    assert.equal(restores[0].config.model_provider, "managed");
    assert.equal(restores[0].config.model_context_window, undefined);
  });

  it("restores subscription and defers the window change when an explicit override cannot unload (#3915)", async () => {
    const env = runtime();
    await env.api.session.set("thread", "selected", 400000);
    env.state.unloadPolls = Infinity;

    assert.equal(await env.refresh(), false);
    assert.equal(env.state.nativeWindow, 131072);
    assert.ok(env.elapsed() <= 10000, `override unload wait must fail quickly, got ${env.elapsed()}ms`);
    assert.equal(env.state.unsubscribed, false, "must restore subscription before continuing");
    assert.equal(env.context.window.__codexPlusContextRefreshPending?.size ?? 0, 0, "pending lock must be cleared");
    assert.equal(env.api.session.read().override, 400000, "override must remain saved for retry or reset");

    // 改回默认后应可立即放行发送，不卡死。
    await env.api.session.set("thread", "selected", null);
    env.calls.length = 0;
    assert.equal(await env.refresh(), false);
    assert.equal(env.state.unsubscribed, false);
    await env.send("turn/start", env.turn, {});
    assert.deepEqual(env.state.sentWindows, [131072]);
  });

  it("avoids repeating unload waits when switching to other models on an unload-blocked session", async () => {
    const env = runtime();
    env.state.unloadPolls = Infinity;

    // 首次切换/发送遇到卸载超时：短等待（<=1500ms）后放行并记下线程级卸载占用标记。
    assert.equal(await env.refresh(), false);
    const firstElapsed = env.elapsed();
    assert.ok(firstElapsed <= 1500, `default unload timeout should stay bounded <=1500ms, got ${firstElapsed}ms`);

    // 同一已加载会话继续切换到另一个不同窗口的模型：直接跳过卸载等待，0ms 放行。
    env.calls.length = 0;
    const otherTurn = { threadId: "thread", collaborationMode: { settings: { model: "other", reasoning_effort: "high" } } };
    const beforeSwitch = env.elapsed();
    assert.equal(await env.api.refresh(env.client, env.send, "turn/start", otherTurn, {}), false);
    assert.equal(env.elapsed(), beforeSwitch, "switching to another model on an unload-blocked session must not wait again");
    assert.equal(env.calls.some((call) => call.method === "thread/unsubscribe"), false);
    assert.equal(env.calls.some((call) => call.method === "thread/loaded/list"), false);

    // 会话自然卸载后，立即冷恢复并用上目标模型窗口。
    env.state.unloaded = true;
    env.calls.length = 0;
    assert.equal(await env.api.refresh(env.client, env.send, "turn/start", otherTurn, {}), true);
    assert.equal(env.calls.some((call) => call.method === "thread/unsubscribe"), false);
    await env.send("turn/start", otherTurn, {});
    assert.deepEqual(env.state.sentWindows, [65536]);
  });
});
