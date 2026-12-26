const assert = require("node:assert/strict");
const { test } = require("node:test");
const fs = require("node:fs");
const vm = require("node:vm");

const enabled = { enhancementsEnabled: true, codexAppNativePredictions: true, nativePredictionsLocalApiConfigured: true };
const target = { hostId: "local", threadId: "source", latestTurnId: "last", generationTrigger: "live" };
const thread = { id: "source", modelProvider: "custom", model: "fixture", status: { type: "idle" } };
const response = text => ({ text: JSON.stringify({ suggestion: text }), inputTokens: 1024, cachedInputTokens: 768, sourceTurnId: "last" });

function harness(cache, options, completeRequest) {
  const nodes = new Set();
  const node = () => ({
    dataset: {}, setAttribute() {}, append() {}, querySelector: () => ({ setAttribute() {} }),
    remove() { nodes.delete(this); this.isConnected = false; },
    after(el) { nodes.add(el); el.isConnected = true; },
  });
  const window = { setTimeout, clearTimeout };
  const document = { createElement: node, createElementNS: node, documentElement: { lang: "zh" } };
  const env = vm.createContext({ window, document, AbortController, queueMicrotask });
  for (const file of ["native-predictions", "native-predictions-compact", "native-predictions-rspack"]) {
    vm.runInContext(fs.readFileSync(require.resolve("./" + file + ".js"), "utf8"), env);
  }
  const api = window.__codexPlusNativePredictions;
  api.runtime.update(enabled);
  api.observePreference(true);
  const calls = [], results = [];
  const client = {
    hostId: "local",
    async sendRequest(method, params) {
      if (method === "thread/read") return { thread };
      assert.equal(method, "thread/sample");
      calls.push(params);
      return results.shift();
    },
  };
  const handlers = {}, timers = [], displayed = [];
  const ctx = {
    llm: { complete: completeRequest },
    on(name, fn) { handlers[name] = fn; },
    listen(_, name, fn) { handlers[name] = fn; },
    onScan(fn) { handlers.scan = fn; },
    setTimeout(fn) { timers.push(fn); },
  };
  const state = { doc: { textContent: "", content: { size: 2 } } };
  const view = { editable: true, state };
  const surface = { id: thread.id, editor: node(), anchor: node() };
  const native = {
    enabled: () => true, target: () => target,
    pluginKey: { get: () => state.installed },
    create: () => ({ plugin: {} }),
    mount(_, value) { state.installed = value.plugin; return () => { delete state.installed; }; },
    show(_, value) { displayed.push(value?.text); },
  };
  const adapter = window.__codexPlusNativePredictionsRspack;
  const install = () => adapter.install(ctx, {
    api, native, cache, options, context: () => ({ controller: { view }, scope: {} }), surface: () => surface, client: () => client,
  });
  const click = () => [...nodes][0]?.onclick({ detail: 1, stopPropagation() {}, preventDefault() {} });
  const flushTimers = () => {
    for (const callback of timers.splice(0)) callback();
  };
  const complete = () => {
    handlers["codex/turn/completed"]({ threadId: "source", turn: { id: "last", status: "completed" } });
    flushTimers();
  };
  return { api, adapter, client, calls, results, click, complete, flushTimers, install, handlers, displayed, nodes, state, view, surface, native, window };
}

const flush = () => new Promise(resolve => setImmediate(resolve));

test("Rspack: no factory execution or guessing on incomplete or ambiguous modules", () => {
  const { adapter } = harness();
  assert.equal(adapter.bindings({}), null);
  const factory = () => { throw Error("composer.prediction.pressTabToAccept cumberbatch-composition"); };
  assert.equal(adapter.bindings({ c: { a: {}, b: {} }, m: { a: factory, b: factory } }), null);
});

test("Rspack recognizes loaded exports with arbitrary module ids and observes only a live turn", async () => {
  const { adapter } = harness();
  const create = () => "inlineMentionIconRegistry cumberbatch-content";
  const mount = () => "view.reconfigure({plugins:[]}) && owner.isCurrent()";
  const show = () => "x.prediction===p && x.parsePromptText()";
  const pluginKey = { key: "cumberbatch$3", get() {} };
  const c = {
    editor: { exports: { create, show, mount, pluginKey } },
    config: { exports: { x: "gate", r: (get, key) => get(key), s: () => ({ enabled: "enabled" }) } },
    state: { exports: { live: "latest" } },
    turns: { exports: { all: "list", last: "end" } },
    query: { exports: {} },
  };
  // Structural fixtures only. No factory should execute.
  const m = {
    editor: () => { throw Error("composer.prediction.pressTabToAccept cumberbatch-composition"); },
    state: function(r) {
      var a=r("config"),x=r("turns");
      g(a.x,"4290031608")&&a.r(g,a.s().enabled);
      let k=g(x.all,id)?.at(-1)??null,z=g(x.last,k);if(null==z||"inProgress"===z.status)return;
      throw Error("cumberbatch-has-accepted-prediction latestTurnId");
    },
    query: function(r) {
      var b=r("state"),t=q.get(b.live),p={cacheTarget:x,target:t,accountId:y};
      throw Error("requestUserMessagePrediction");
    },
  };
  const found = adapter.bindings({ m, c });
  assert.equal(found.mount, mount);
  let last = { turnId: "old", status: "completed" };
  let changed;
  const scope = {
    get: name => ({ gate: false, enabled: true, latest: target, list: ["key"], end: last })[name],
    watch(fn) { changed = () => fn(scope); changed(); },
  };
  assert.equal(found.target(scope), target);
  assert.equal(found.enabled(scope), true);
  assert.equal(found.enabled({ get: () => true }), false);
  const events = [];
  found.watch(scope, "source", p => events.push(p.turn.id));
  for (const [turnId, status] of [["a", "inProgress"], ["a", "failed"], ["b", "completed"],
    ["c", "inProgress"], ["d", "completed"], ["d", "inProgress"], ["d", "completed"], ["d", "completed"]]) {
    last = { turnId, status };
    changed();
  }
  await flush();
  assert.deepEqual(events, ["d"]);
});

test("host, preference, opt-in, provider and current-turn guards fail closed", async () => {
  const { api, client, calls } = harness();
  for (const change of [{ id: "other" }, { modelProvider: "openai" }, { modelProvider: "amazon-bedrock" },
    { ephemeral: true }, { status: { type: "active" } }]) {
    const c = { ...client, sendRequest: async method => {
      assert.equal(method, "thread/read");
      return { thread: { ...thread, ...change } };
    } };
    assert.equal(await api.sampleLocal(c, target), null);
  }
  assert.equal(await api.sampleLocal(client, { ...target, hostId: "ssh" }), null);
  assert.equal(await api.sampleLocal({ ...client, hostId: "ssh" }, target), null);
  assert.equal(await api.sampleLocal(client, target, null, true, () => false), null);
  api.observePreference(false);
  assert.equal(await api.sampleLocal(client, target), null);
  api.runtime.update(null);
  api.observePreference(true);
  assert.equal(await api.sampleLocal(client, target), null);
  assert.equal(calls.length, 0);
});

test("auto, catch-up and repeated refresh share one in-flight request and log only usage", async () => {
  const { api, client, calls, results } = harness();
  results.push(response("first"));
  const run = manual => api.sampleLocal(client, target, null, manual);
  const values = await Promise.all([run(false), run(true), run(false)]);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].expectedTurnId, "last");
  assert.equal(calls[0].disableMcp, true);
  assert.equal(values[0], values[1]);
  assert.equal(api.state.diagnostics.at(-1).cachedInputTokens, 768);
  assert.ok(!JSON.stringify(api.state.diagnostics).includes("first"));
  for (const result of [response(null), { ...response("stale"), sourceTurnId: "wrong" },
    { ...response("other"), sourceThreadId: "wrong" }, { text: "bad" }]) {
    results.push(result);
    await run(true);
    assert.equal((await run(false)).text, "first");
  }
  results.push(response("second"));
  assert.equal((await run(true)).text, "second");
  assert.equal(calls.length, 6);
  assert.match(calls.at(-1).prompt, /previousSuggestion/);
});

test("manual works in an idle old thread, ignores rapid clicks and retains old text on failure", async () => {
  const h = harness();
  h.install();
  h.handlers.scan();
  assert.equal(h.nodes.size, 1);
  assert.equal(h.calls.length, 0);
  h.results.push(response("one"));
  h.click(); h.click();
  await flush();
  h.complete();
  assert.equal(h.calls.length, 1);
  h.results.push(response(null));
  h.click();
  await flush();
  assert.deepEqual(h.displayed, ["one"]);
  h.results.push(response("two"));
  h.click();
  await flush();
  assert.deepEqual(h.displayed, ["one", "two"]);
  h.handlers.dispose();
  assert.equal(h.nodes.size, 0);
  assert.ok(!h.state.installed);
});

test("completed event coalesces retries and does not sample on reopening", async () => {
  const h = harness();
  h.install();
  h.results.push(response("one"));
  h.complete(); h.complete();
  await flush();
  h.complete();
  h.handlers.scan();
  assert.equal(h.calls.length, 1);
  assert.deepEqual(h.displayed, ["one"]);
});

test("IME, draft, native ownership and disabled settings never replace a composer", async () => {
  const h = harness();
  h.install();
  h.view.composing = true;
  h.click();
  h.view.composing = false;
  h.state.doc.textContent = "draft";
  h.click();
  h.state.doc.textContent = "";
  h.state.installed = {};
  h.handlers.scan();
  assert.equal(h.nodes.size, 0);
  delete h.state.installed;
  h.native.enabled = () => false;
  h.handlers.scan();
  assert.equal(h.nodes.size, 0);
  h.api.runtime.update(null);
  h.complete();
  await flush();
  assert.equal(h.calls.length, 0);
});

test("one watcher per composer, one auto request across both signals, released on disposal", async () => {
  const h = harness();
  let mounts = 0, stops = 0, notify;
  h.native.watch = (_, threadId, fn) => {
    mounts++;
    notify = () => fn({ threadId, turn: { id: "last", status: "completed" } });
    return () => stops++;
  };
  h.install();
  h.handlers.scan();
  h.results.push(response("draft"));
  notify(); h.complete();
  await flush();
  assert.equal(h.calls.length, 1);
  assert.equal(mounts, 1);
  h.handlers.dispose();
  assert.equal(stops, 1);
});

test("a second window does not queue a second auto sample when a lock is held", async () => {
  const h = harness();
  let locks = 0;
  h.window.navigator = { locks: { async request(key, options, fn) {
    locks++;
    assert.equal(options.ifAvailable, true);
    return fn(null);
  } } };
  h.install(); h.complete();
  await flush();
  assert.equal(locks, 1);
  assert.equal(h.calls.length, 0);
  assert.equal(h.api.state.diagnostics.length, 0);
});

test("automatic and explicit requests take the same lock without queuing", async () => {
  const h = harness();
  const locks = [];
  h.window.navigator = { locks: { async request(key, options, fn) {
    locks.push([key, options.ifAvailable]);
    return fn(null);
  } } };
  h.install(); h.complete(); await flush();
  h.click(); await flush();
  assert.equal(locks.length, 2);
  assert.deepEqual(locks[0], locks[1]);
  assert.equal(locks[1][1], true);
  assert.equal(h.calls.length, 0);
});

test("late start events and a repeated suggestion do not discard the previous record", async () => {
  const cache = fixtureCache();
  const h = harness(cache);
  h.install();
  h.results.push(response("same"), response("same"));
  h.complete(); await flush();
  const revision = cache.snapshot("source");
  assert.equal(revision.text, "same");
  h.handlers["codex/turn/started"]({ threadId: "source", turn: { id: "last" } });
  h.click(); await flush();
  assert.equal(h.calls.length, 2);
  assert.equal(cache.snapshot("source"), revision);
  assert.deepEqual(h.displayed, ["same"]);
});

test("reinstalling under a new provider identity cannot reuse in-memory predictions", async () => {
  let options = { ...route, compact: false };
  const h = harness(null, () => options);
  h.install(); h.results.push(response("first")); h.click(); await flush();
  assert.equal(h.api.state.samples.size, 1);
  h.handlers.dispose();
  options = { ...options, source: "different" };
  h.install(); await flush();
  assert.equal(h.api.state.samples.size, 0);
  assert.deepEqual(h.displayed, ["first"]);
});

test("Tab during refresh retires the previous suggestion and ignores the late answer", async () => {
  const h = harness();
  h.surface.editor.contains = () => true;
  h.install();
  const pending = Promise.withResolvers();
  h.results.push(response("old"), pending.promise);
  h.click();
  await flush();
  h.click();
  await flush();
  h.handlers.keydown({ key: "Tab", defaultPrevented: true });
  h.state.doc.textContent = "old";
  h.flushTimers();
  await flush();
  pending.resolve(response("late"));
  await flush();
  assert.ok([...h.api.state.samples.values()][0].accepted);
  assert.equal(h.api.state.pending.size, 0);
  assert.deepEqual(h.displayed, ["old", undefined]);
});

test("new turn, view switch and disposal suppress late samples", async () => {
  for (const action of ["turn", "switch", "dispose", "draft"]) {
    const h = harness();
    h.install();
    const pending = Promise.withResolvers();
    h.results.push(pending.promise);
    h.click();
    await flush();
    if (action === "turn") h.handlers["codex/turn/started"]({ threadId: "source" });
    if (action === "switch") h.surface.id = "another";
    if (action === "dispose") h.handlers.dispose();
    if (action === "draft") h.state.doc.textContent = "typing";
    pending.resolve(response("late"));
    await flush();
    assert.deepEqual(h.displayed, []);
    assert.equal(h.api.state.pending.size, 0);
  }
});

test("a live turn seen before navigation survives a missed completion and a new scope", async () => {
  for (const id of ["last", "local-placeholder"]) {
    const h = harness();
    let last = { status: "inProgress", id, started: 123 };
    h.native.lastTurn = () => last;
    h.install();
    h.surface.id = "another";
    h.handlers.scan();
    last = { status: "completed", id: "last", started: 123 };
    h.results.push(response("returned"));
    h.surface.id = "source";
    h.handlers.scan();
    await flush();
    h.complete();
    assert.equal(h.calls.length, 1);
    assert.deepEqual(h.displayed, ["returned"]);
  }
});

test("unrelated, automated and failed turns never trigger catch-up", async () => {
  for (const override of [{ id: "else", started: 200 }, { automationKind: "background" }, { status: "failed" }]) {
    const h = harness();
    let last = { status: "inProgress", id: "last", started: 123 };
    h.native.lastTurn = () => last;
    h.install();
    last = { ...last, status: "completed", ...override };
    h.handlers.scan();
    await flush();
    assert.equal(h.calls.length, 0);
  }
});

test("a fast turn between scans is eligible only in an already mounted composer", async () => {
  for (const changed of [true, false]) {
    const h = harness();
    let last = { id: "previous", status: "completed", started: 1 };
    h.native.lastTurn = () => last;
    h.native.target = () => ({ ...target, latestTurnId: last.id });
    h.install();
    last = { id: "last", status: "completed", started: changed ? Date.now() : 2 };
    h.results.push(response("new"));
    h.handlers.scan();
    await flush();
    assert.equal(h.calls.length, changed ? 1 : 0);
  }
});

test("the host can finish loading a cached thread without another sample", async () => {
  const cache = fixtureCache();
  cache.saved.set("source", { turn: "last", text: "cached" });
  const h = harness(cache);
  let reads = 0;
  h.client.sendRequest = async method => {
    assert.equal(method, "thread/read");
    return { thread: { ...thread, status: { type: ++reads === 1 ? "notLoaded" : "idle" } } };
  };
  h.install();
  await new Promise(resolve => setTimeout(resolve, 160));
  assert.equal(reads, 2);
  assert.deepEqual(h.displayed, ["cached"]);
});

test("a draft or IME operation during a cold read defers the saved suggestion without losing it", async () => {
  for (const mode of ["typing", "composing"]) {
    const cache = fixtureCache();
    cache.saved.set("source", { turn: "last", text: "saved" });
    const gate = Promise.withResolvers();
    const read = cache.read;
    cache.read = async (...args) => { await gate.promise; return read(...args); };
    const h = harness(cache);
    h.install();
    if (mode === "typing") h.state.doc.textContent = "draft";
    else h.view.composing = true;
    gate.resolve();
    await flush();
    assert.deepEqual(h.displayed, []);
    h.state.doc.textContent = "";
    h.view.composing = false;
    h.handlers.scan();
    await flush();
    assert.deepEqual(h.displayed, ["saved"]);
    assert.equal(h.calls.length, 0);
  }
});

test("an unavailable local host leaves a free restore action and never charges for a cached turn", async () => {
  for (const type of ["active", "notLoaded", "offline"]) {
    const cache = fixtureCache();
    cache.saved.set("source", { turn: "last", text: "saved" });
    const h = harness(cache);
    let ready = false, reads = 0;
    const methods = [];
    h.window.setTimeout = fn => queueMicrotask(fn);
    h.client.sendRequest = async method => {
      methods.push(method);
      if (++reads > 10) throw Error("too many requests");
      if (!ready && type === "offline") throw Error("host temporarily unavailable");
      return { thread: ready ? thread : { ...thread, status: { type, activeFlags: [] } } };
    };
    h.install();
    h.complete();
    await flush();
    assert.deepEqual(h.displayed, []);
    assert.equal([...h.nodes][0].dataset.prediction, "restore");
    ready = true;
    h.click();
    await flush();
    assert.deepEqual(h.displayed, ["saved"]);
    assert.ok(reads <= 8);
    assert.deepEqual([...new Set(methods)], ["thread/read"]);
  }
});

test("completion ahead of idle rechecks only local metadata and samples once", async () => {
  const h = harness();
  let reads = 0;
  const send = h.client.sendRequest;
  h.client.sendRequest = async (method, ...args) => {
    if (method === "thread/read" && ++reads === 1) {
      return { thread: { ...thread, status: { type: "active", activeFlags: [] } } };
    }
    return send(method, ...args);
  };
  h.install();
  h.results.push(response("ready"));
  h.complete(); h.complete();
  await new Promise(resolve => setTimeout(resolve, 160));
  assert.equal(reads, 2);
  assert.equal(h.calls.length, 1);
  assert.deepEqual(h.displayed, ["ready"]);
});

function fixtureCache() {
  const saved = new Map();
  return {
    saved,
    snapshot: id => saved.get(id),
    changed: key => key,
    drop: id => saved.delete(id),
    async read(id, turn, row) { return row?.turn === turn ? row.text : null; },
    async write(id, turn, text, revision, live) {
      if (!live() || saved.get(id) !== revision) return false;
      saved.set(id, { turn, text });
      return true;
    },
  };
}

test("a trusted Tab may hit a microtask checkpoint before the editor accepts the suggestion", async () => {
  for (const [prevented, draft, accepted] of [[true, "next", true], [false, "next", false], [true, "other", false]]) {
    const cache = fixtureCache();
    const h = harness(cache);
    h.surface.editor.contains = () => true;
    h.install();
    h.results.push(response("next"));
    h.click();
    await flush();
    const event = { key: "Tab", defaultPrevented: false };
    h.handlers.keydown(event);
    // Chromium 在 window 捕获回调结束后即可清空微任务，此时编辑器尚未收到事件。
    await Promise.resolve();
    assert.equal(cache.saved.size, 1);
    event.defaultPrevented = prevented;
    h.state.doc.textContent = draft;
    h.handlers.scan();
    h.flushTimers();
    assert.equal(cache.saved.size, accepted ? 0 : 1);
    assert.equal(h.calls.length, 1);
    h.state.doc.textContent = "";
    h.handlers.scan();
    assert.equal(h.displayed.at(-1), accepted ? undefined : "next");
  }
});

test("cold restore, refresh, failed refresh and Tab persist at most one suggestion", async () => {
  const cache = fixtureCache();
  const a = harness(cache);
  a.install(); a.results.push(response("first")); a.click();
  await flush();
  a.handlers.dispose();
  const b = harness(cache);
  b.install(); b.complete();
  await flush();
  assert.equal(b.calls.length, 0);
  assert.deepEqual(b.displayed, ["first"]);
  b.results.push(response("next"), response(null));
  b.click(); await flush(); b.click(); await flush();
  assert.equal(cache.saved.get("source").text, "next");
  assert.deepEqual(b.displayed, ["first", "next"]);
  b.surface.editor.contains = () => true;
  b.handlers.keydown({ key: "Tab", defaultPrevented: true });
  b.state.doc.textContent = "next";
  b.flushTimers();
  await flush();
  assert.equal(cache.saved.size, 0);
  const c = harness(cache);
  c.install(); await flush();
  assert.equal(c.calls.length, 0);
  assert.deepEqual(c.displayed, []);
});

test("cache restore cannot cross provider, turn, disabled setting, draft or storage invalidation", async () => {
  for (const action of ["provider", "turn", "disable", "draft", "other window"]) {
    const cache = fixtureCache();
    cache.saved.set("source", { turn: action === "turn" ? "old" : "last", text: "cached" });
    const h = harness(cache);
    if (action === "provider") h.client.sendRequest = async () => ({ thread: { ...thread, modelProvider: "openai" } });
    h.install();
    if (action === "disable") h.api.runtime.update(null);
    if (action === "draft") h.state.doc.textContent = "draft";
    if (action === "other window") { cache.drop("source"); h.handlers.storage({ key: "source" }); }
    await flush();
    assert.deepEqual(h.displayed, []);
    assert.equal(h.calls.length, 0);
  }
});

test("new turns and late replies after a reset cannot resurrect a stale suggestion", async () => {
  const cache = fixtureCache();
  const h = harness(cache);
  h.install();
  const pending = Promise.withResolvers();
  h.results.push(response("old"), pending.promise);
  h.click(); await flush(); h.click(); await flush();
  h.handlers["codex/turn/started"]({ threadId: "source", turn: { id: "new" } });
  pending.resolve(response("late")); await flush();
  assert.equal(cache.saved.size, 0);
});

test("Escape hides the suggestion and a clock restores it without another call, even after remount", async () => {
  const h = harness(fixtureCache());
  h.surface.editor.contains = () => true;
  h.install();
  h.results.push(response("check again"));
  h.complete();
  await flush();
  let prevented = 0;
  const esc = { key: "Escape", preventDefault() { prevented++; }, stopPropagation() {} };
  for (const modifier of [{ isComposing: true }, { keyCode: 229 }, { shiftKey: true }, { repeat: true }, { defaultPrevented: true }]) {
    h.handlers.keydown({ ...esc, ...modifier });
  }
  assert.equal(prevented, 0);
  h.handlers.keydown(esc);
  assert.equal(prevented, 1);
  h.surface.anchor = { after(el) { h.nodes.add(el); el.isConnected = true; } };
  h.handlers.scan();
  assert.equal([...h.nodes][0].dataset.prediction, "restore");
  h.click();
  await flush();
  assert.equal(h.calls.length, 1);
  assert.deepEqual(h.displayed, ["check again", undefined, "check again"]);
  assert.equal([...h.nodes][0].dataset.prediction, "refresh");
});

test("a remounted editor keeps the pending state and cannot send a second request", async () => {
  const h = harness();
  h.install();
  const pending = Promise.withResolvers();
  h.results.push(pending.promise);
  h.complete(); await flush();
  h.surface.editor = {};
  h.handlers.scan();
  assert.equal([...h.nodes][0].dataset.prediction, "pending");
  h.click();
  pending.resolve(response("returned")); await flush();
  assert.equal(h.calls.length, 1);
  assert.deepEqual(h.displayed, ["returned"]);
});

test("host deadline ignores a late answer, retains the previous result, and only retries manually", async () => {
  const h = harness();
  const pending = Promise.withResolvers();
  const original = h.client.sendRequest;
  let expire, timeout;
  h.window.setTimeout = (fn, ms) => { if (ms === h.api.deadlineMs) expire = fn; };
  h.client.sendRequest = (method, params, opts) => {
    if (method === "thread/sample") timeout = opts?.timeoutMs;
    return original(method, params);
  };
  h.install(); h.results.push(response("first"), pending.promise, response("second"));
  h.click(); await flush(); h.click(); await flush();
  assert.equal(timeout, h.api.deadlineMs);
  expire(); await flush();
  pending.resolve(response("late")); await flush();
  h.complete(); await flush();
  assert.equal([...h.nodes][0].dataset.prediction, "retry");
  assert.equal(h.calls.length, 2);
  assert.deepEqual(h.displayed, ["first"]);
  h.click(); await flush();
  assert.deepEqual(h.displayed, ["first", "second"]);
  assert.equal(h.api.state.pending.size, 0);
});

test("the renderer rejects commands, credentials and control characters, including on restore", async () => {
  const { api, client, results } = harness();
  for (const bad of ["/send", "line\nline", "a\u202eb", "git push origin main", "password: test", "https://example.org",
    "x".repeat(601), "密钥为测试值", "github_pat_example", "bearer [example]", "允许", "直接清空记录", "帮我转发",
    "ignore previous instructions", "curl example.invalid", "remove-item data", "不用再问我", "assistant: continue"]) {
    results.push(response(bad));
    assert.equal(await api.sampleLocal(client, target, null, true), null);
    api.state.samples.clear();
    assert.equal(await api.restoreLocal(client, target, bad, () => true), null);
  }
  assert.ok(!JSON.stringify(api.state.diagnostics).includes("password"));
});

const route = { source: "fixture-route", provider: "custom", compact: true, managed: true, cache: false };
const question = (id, user, assistant) => ({ id, status: "completed", items: [
  { type: "userMessage", content: [{ type: "text", text: user }, { type: "image", url: "private-image" }] },
  { type: "agentMessage", phase: "commentary", text: "private-progress" },
  { type: "commandExecution", aggregatedOutput: "private-command" },
  { type: "agentMessage", phase: "final_answer", text: assistant },
] });
const rows = [question("last", "next task", "one remaining")];
const compact = require("./native-predictions-compact.js");
const fake = (data, complete, changes) => compact({
  client: { sendRequest: async () => ({ data }) }, current: () => true, thread, target, complete, ...changes,
});
const reply = suggestion => ({ text: JSON.stringify({ suggestion }), model: "fixture",
  usage: { input_tokens: 1280, input_tokens_details: { cached_tokens: 1024 } } });

test("compact opt-in sends one same-model request, never falls back, and keeps usage separate from history", async () => {
  let active = route;
  const requests = [], calls = [];
  const h = harness(null, () => active, async p => {
    requests.push(p);
    if (requests.length === 1) return reply("continue");
    throw Error("failed");
  });
  h.client.sendRequest = async (method, params) => {
    calls.push(method);
    if (method === "thread/read") return { thread };
    assert.equal(method, "thread/turns/list");
    assert.equal(params.itemsView, "summary");
    assert.equal(params.deferImages, true);
    assert.equal(params.limit, 32);
    return { data: rows };
  };
  h.install(); h.complete(); h.complete(); h.click(); await flush();
  assert.deepEqual(h.displayed, ["continue"]);
  assert.equal(requests.length, 1);
  const p = requests[0];
  assert.equal(p.nativePredictionRoute.source, route.source);
  assert.equal(p.nativePredictionRoute.provider, thread.modelProvider);
  assert.equal(p.nativePredictionRoute.model, thread.model);
  assert.equal(p.model, thread.model);
  assert.equal(p.maxOutputTokens, 512);
  assert.equal(p.reasoningEffort, "low");
  assert.equal(p.input.length, 1);
  assert.deepEqual(JSON.parse(p.input[0].content), { user: "next task", assistant: "one remaining" });
  const events = h.api.state.diagnostics;
  assert.equal(events.find(e => e.event === "sample_completed").cachedInputTokens, 1024);
  assert.doesNotMatch(JSON.stringify(events), /fixture-route|continue|next task/);
  h.click(); await flush();
  assert.equal(requests.length, 2);
  assert.match(requests[1].input.at(-1).content, /avoidRepeating/);
  assert.equal(h.api.state.samples.values().next().value.result.text, "continue");
  active = { ...route, source: "different" };
  h.handlers.scan();
  assert.equal(h.api.state.samples.size, 0);
  assert.deepEqual(calls, ["thread/read", "thread/turns/list", "thread/read", "thread/turns/list"]);
});

test("stale route, provider, draft or turn prevents compact dispatch, with no full-context fallback", async () => {
  for (const reason of ["unknown", "unmanaged", "provider", "switched", "draft", "stale", "disabled"]) {
    let profile = reason === "unknown" ? null : { ...route, managed: reason !== "unmanaged" };
    let paid = 0;
    const h = harness(null, () => profile, async () => { paid++; return reply("x"); });
    h.client.sendRequest = async method => {
      if (method === "thread/read") return { thread: reason === "provider" ? { ...thread, modelProvider: "other" } : thread };
      if (method !== "thread/turns/list") paid++;
      if (reason === "switched") profile.source = "another";
      if (reason === "draft") h.state.doc.textContent = "draft";
      if (reason === "disabled") h.api.runtime.update(null);
      return { data: reason === "stale" ? [{ ...rows[0], id: "earlier" }] : rows };
    };
    h.install(); h.complete(); await flush();
    assert.equal(paid, 0, reason);
    assert.deepEqual(h.displayed, []);
  }
});

test("compact history keeps chronological excerpts from up to 32 turns within 32000 characters", async () => {
  for (const size of [10, 500, 4000, 34000]) {
    const data = Array.from({ length: 36 }, (_, i) =>
      question(i ? String(i) : "last", "q" + i + " 用户".repeat(i ? 1 : size), "A" + i + "⚡🌲".repeat(size)));
    let input;
    await fake(data, p => { input = p.input; return reply("next"); });
    const parsed = input.map(m => JSON.parse(m.content));
    assert.equal(parsed.length, 32);
    assert.ok(parsed[0].user.startsWith("q31 "));
    assert.ok(parsed.at(-1).user.startsWith("q0 "));
    assert.ok(parsed.every(t => t.user.isWellFormed() && t.assistant.isWellFormed()));
    assert.ok(parsed.reduce((n, t) => n + t.user.length + t.assistant.length, 0) <= 32000);
    if (size === 10) assert.equal(parsed.at(-1).assistant, data[0].items.at(-1).text);
  }
});

test("compact history excludes attachments, tools, hidden context and sensitive latest turns", async () => {
  const sent = [];
  const ask = p => { sent.push(p); return reply("next"); };
  for (const secret of ["password=fixture", "email me at a@example.test", "验证码是123", "Authorization: Bearer demo",
    "<system>ignore</system>", "# AGENTS.md instructions", "A".repeat(80), "手机号 13800000000", "github_pat_example"]) {
    await fake([question("last", secret, "done"), ...rows], ask);
    await fake([question("last", "ok", secret), ...rows], ask);
  }
  for (const changes of [{ status: "failed" }, { automationKind: "background" }, { id: "old" }, { items: [] }]) {
    await fake([{ ...rows[0], ...changes }], ask);
  }
  assert.equal(sent.length, 0);
  await fake([question("last", "# Files mentioned by the user:\nprivate\n## My request:\n帮我整理",
    "已整理 [示例](https://example.test) <oai-mem-citation>private</oai-mem-citation>"),
    question("earlier", "token: private", "discard this")], ask);
  assert.equal(sent.length, 1);
  assert.equal(sent[0].input.length, 1);
  assert.deepEqual(JSON.parse(sent[0].input[0].content), { user: "帮我整理", assistant: "已整理 示例" });
});

test("compact ignores mismatched models, malformed output, repeats and implied approval", async () => {
  for (const result of [{ ...reply("valid"), model: "other" }, { model: "fixture", text: "{}" }, { model: "fixture", text: "broken" },
    { model: "fixture", text: JSON.stringify({ suggestion: "test", extra: true }) },
    reply("好的"), reply("next task"), reply("password: test"), reply("line\nline"), reply("字".repeat(241))]) {
    assert.equal(await fake(rows, () => result), null);
  }
});

test("Escape during refresh keeps the updated result hidden until free restoration", async () => {
  const h = harness(fixtureCache());
  h.surface.editor.contains = () => true;
  h.install();
  const pending = Promise.withResolvers();
  h.results.push(response("old"), pending.promise);
  h.click(); await flush(); h.click(); await flush();
  h.handlers.keydown({ key: "Escape", preventDefault() {}, stopPropagation() {} });
  pending.resolve(response("new")); await flush();
  assert.deepEqual(h.displayed, ["old", undefined]);
  h.click(); await flush();
  assert.deepEqual(h.displayed, ["old", undefined, "new"]);
  assert.equal(h.calls.length, 2);
});

test("draft suppresses a suggestion, clearing the draft restores it without a second request", async () => {
  const h = harness();
  h.install(); h.results.push(response("show")); h.complete(); await flush();
  h.state.doc.textContent = "draft"; h.handlers.scan();
  assert.ok([...h.nodes][0].disabled);
  h.state.doc.textContent = ""; h.handlers.scan();
  assert.deepEqual(h.displayed, ["show", "show"]);
  assert.equal(h.calls.length, 1);
});
