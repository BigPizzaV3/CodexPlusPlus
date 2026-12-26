import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test, type TestContext } from "node:test";
import vm from "node:vm";

const asset = (path: string) => readFileSync(new URL("../../../assets/" + path, import.meta.url), "utf8");
const fragment = (name: string) => asset("inject/renderer-inject/" + name + ".js");
const part = (source: string, from: string, to: string) => {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start !== -1 && end > start, from);
  return source.slice(start, end);
};

function fixture(t: TestContext, enabled = true) {
  t.mock.timers.enable({ apis: ["Date", "setTimeout", "setInterval"], now: 1800000000000 });
  const events = new EventTarget();
  const document = Object.assign(events, {
    hidden: false, getElementById: () => null, querySelectorAll: () => [],
  });
  const calls: string[] = [];
  const window = Object.assign(new EventTarget(), {
    __CODEX_PLUS_ADAPTIVE_POLLING__: enabled, __codexPlusBackendGeneration: 1,
    setInterval, setTimeout, clearInterval, clearTimeout,
    __codexSessionDeleteBridge: async (route: string) => {
      calls.push(route);
      return { status: "ok", requests: [], events: [{ t: "2020-01-01" }], entries: [] };
    },
  });
  const ctx = vm.createContext({ window, document, Date, setTimeout, setInterval, clearTimeout, clearInterval,
    codexPlusBackendGeneration: 1, codexPlusBackendFailureCount: 0, codexPlusActiveEntry: () => null,
    checkBackendStatus: () => window.__codexSessionDeleteBridge("/backend/status"),
    codexPlusInjectionStillCurrent: () => true, codexPlusCurrentSessionId: () => "local-a",
    codexPlusWantsSessionWatch: () => true,
    codexPlusSessionQueryService: () => ({
      async listSessions() { calls.push("list"); return [{ id: "local-a", updatedAt: 1 }]; },
      async listEvents() { calls.push("tail"); return []; },
      async readEventsSince() { calls.push("events"); return []; },
    }),
  });
  const evaluate = (source: string) => vm.runInContext(source, ctx);
  const install = () => evaluate(fragment("02-read-scheduler"));
  install();
  // 执行真实的轮询与同参合并代码，只替换数据源和界面绘制。
  const mount = () => {
    evaluate(part(fragment("91-extension-api"), "  const codexPlusExtensionRoutes", "  function codexPlusCurrentExtensionScriptKey"));
    evaluate(part(fragment("40-backend-settings"), "  function scheduleBackendHeartbeat", "  function userScriptStatusLabel"));
    evaluate("let codexPlusSessionWatcher = null, cancelCodexPlusSessionWatcher = null;" + part(fragment("91-extension-runtime"),
      "  function codexPlusEnsureSessionWatcher", "  function codexPlusAgentDescriptor"));
    evaluate(asset("extensions/proxy-request-status/status.js"));
    evaluate(asset("extensions/usage-statusline/statusline.js"));
    evaluate(`
      codexPlusProxyStatusHost.call = codexPlusUsageHost.call = codexPlusExtensionCall;
      codexPlusProxyStatusState.slotHosts.add({});
      codexPlusProxyStatusInstallStyle = codexPlusProxyStatusRender = codexPlusUsageInstallStyle =
        codexPlusUsageObserve = codexPlusUsageSyncDom = codexPlusUsageRender = codexPlusUsageRenderTurnUsage =
        codexPlusUsageMergeLiveTurnUsage = codexPlusUsageNoteDataGaps = () => {};
      codexPlusUsageSyncPlacement = () => ({ threadId: "local-a" });
      scheduleBackendHeartbeat();
      codexPlusEnsureSessionWatcher();
      startCodexPlusProxyStatus();
      startCodexPlusUsageStatusLine();
    `);
  };
  const advance = async (ms: number) => {
    for (let left = ms; left > 0; left -= 75) {
      t.mock.timers.tick(Math.min(75, left));
      await new Promise((resolve) => setImmediate(resolve));
    }
  };
  return { ctx, evaluate, document, window, advance, mount, calls, install };
}

test("同一个空闲会话的四个消费者每分钟最多发 30 次桥请求，唤醒时立即补数", async (t) => {
  const f = fixture(t);
  f.mount();
  await f.advance(30000);
  f.calls.length = 0;
  await f.advance(600000);
  t.diagnostic("空闲十分钟桥调用 " + f.calls.length);
  assert.ok(f.calls.length <= 300);
  for (const route of ["/proxy-status", "/thread-usage-live", "/request-log/recent", "/backend/status", "list", "events"]) {
    assert.ok(f.calls.includes(route), route);
  }
  f.calls.length = 0;
  f.evaluate("window.__codexPlusReadScheduler.noteTurn()");
  await f.advance(450);
  for (const route of ["/proxy-status", "/thread-usage-live", "/request-log/recent", "events"]) {
    assert.ok(f.calls.includes(route), route);
  }
  f.document.hidden = true;
  f.document.dispatchEvent(new Event("visibilitychange"));
  f.calls.length = 0;
  await f.advance(61000);
  assert.ok(f.calls.length <= 6);
  assert.ok(f.calls.every(route => ["list", "events", "/backend/status"].includes(route)));
  f.document.hidden = false;
  f.document.dispatchEvent(new Event("visibilitychange"));
  await f.advance(450);
  assert.equal(f.calls.filter(route => route === "/proxy-status").length, 1);
  f.evaluate("stopCodexPlusProxyStatus(); stopCodexPlusUsageStatusLine()");
  f.calls.length = 0;
  await f.advance(30000);
  assert.ok(!f.calls.some(route => ["/thread-usage-live", "/request-log/recent", "/proxy-status"].includes(route)));
});

test("旧版对照仍能运行，记录相同夹具下的轮询基线", async (t) => {
  const f = fixture(t, false);
  f.mount();
  await f.advance(30000);
  f.calls.length = 0;
  await f.advance(600000);
  t.diagnostic("传统间隔十分钟桥调用 " + f.calls.length);
  assert.ok(f.calls.length > 1000);
});

test("在途唤醒不重叠，超时退避，重新注入后旧任务不再恢复", async (t) => {
  const f = fixture(t);
  let resolve!: (ms: number) => void;
  let reads = 0;
  f.ctx.read = () => {
    reads++;
    if (reads === 1) return new Promise<number>((done) => { resolve = done; });
    throw new Error("offline");
  };
  f.evaluate("let job = window.__codexPlusReadScheduler.watch(read)");
  await f.advance(100);
  f.evaluate("job.schedule(0);job.schedule(0)");
  await f.advance(2000);
  assert.equal(reads, 1);
  resolve(1200);
  await f.advance(300);
  assert.equal(reads, 2);
  await f.advance(29000);
  assert.equal(reads, 2);
  f.install();
  await f.advance(60000);
  assert.equal(reads, 2);
});

test("20 个历史会话分批预热，当前会话优先，失败的末尾读取不从 seq=0 回放", async (t) => {
  const f = fixture(t);
  const sessions = Array.from({ length: 20 }, (_, i) => ({ id: "s" + i, updatedAt: 1 }));
  const tails: string[] = [];
  const reads: Array<{ sessionId: string; seq: number }> = [];
  let fail = true;
  f.ctx.codexPlusCurrentSessionId = () => "s19";
  f.ctx.codexPlusSessionQueryService = () => ({
    async listSessions() { return sessions; },
    async listEvents(id: string) {
      tails.push(id);
      if (fail && id === "s19") throw new Error("offline");
      return [{ seq: 310 }];
    },
    async readEventsSince(query: { sessionId: string; seq: number }) {
      reads.push(query);
      return [];
    },
  });
  f.mount();
  await f.advance(500);
  assert.equal(tails[0], "s19");
  assert.ok(tails.length <= 4, "首批不应把 20 份历史一起交给 helper");
  await f.advance(6000);
  assert.equal(new Set(tails).size, 20);
  assert.equal(tails.length, 20);
  assert.equal(reads.length, 0);
  fail = false;
  await f.advance(25000);
  assert.equal(tails.filter((id) => id === "s19").length, 2);
  assert.ok(reads.length > 0);
  assert.ok(reads.every(({ sessionId, seq }) => sessionId === "s19" && seq === 311));
});

test("两个慢读占满时不继续堆请求，恢复可见也不会跳过失败退避", async (t) => {
  const f = fixture(t);
  const resolvers: Array<(delay: number) => void> = [];
  let failures = 0;
  f.ctx.slow = () => new Promise<number>((resolve) => resolvers.push(resolve));
  f.ctx.offline = async () => { failures++; throw new Error("offline"); };
  f.evaluate("const scheduler = window.__codexPlusReadScheduler; scheduler.watch(slow); scheduler.watch(slow); scheduler.watch(offline)");
  await f.advance(2000);
  assert.equal(resolvers.length, 2);
  assert.equal(failures, 0);
  resolvers[0](60000);
  await f.advance(500);
  assert.equal(failures, 1);
  for (let i = 0; i < 10; i++) f.document.dispatchEvent(new Event("visibilitychange"));
  f.evaluate("scheduler.noteTurn()");
  await f.advance(10000);
  assert.equal(failures, 1);
  f.install();
  resolvers[1](0);
  await f.advance(60000);
  assert.equal(failures, 1);
});

test("桥接返回失败后的冷却优先于反复唤醒和可见性补刷，冷却结束仍能恢复", async (t) => {
  const f = fixture(t);
  let calls = 0;
  f.ctx.request = async () => {
    calls++;
    if (calls === 1) return { retryMs: 15000 };
    if (calls === 2) throw new Error("bridge offline");
    return 60000;
  };
  f.evaluate("const s = window.__codexPlusReadScheduler; const watcher = s.watch(request)");
  await f.advance(150);
  for (const [expected, delay] of [[1, 15000], [2, 30000]]) {
    assert.equal(calls, expected);
    for (let n = 0; n < 5; n++) {
      f.document.hidden = true;
      f.document.dispatchEvent(new Event("visibilitychange"));
      f.document.hidden = false;
      f.document.dispatchEvent(new Event("visibilitychange"));
      f.evaluate("s.noteTurn(); watcher.schedule(0)");
    }
    await f.advance(delay - 500);
    assert.equal(calls, expected);
    await f.advance(600);
    assert.equal(calls, expected + 1);
  }
  f.evaluate("watcher.stop()");
  await f.advance(90000);
  assert.equal(calls, 3);
});

test("连续轮次开始与完成立即刷新代理状态，重复通知和单条 item 不额外刷", async (t) => {
  const f = fixture(t);
  f.mount();
  await f.advance(30000);
  f.evaluate("const s = window.__codexPlusReadScheduler");
  const count = () => f.calls.filter((r) => r === "/proxy-status").length;
  for (const method of ["turn/started", "turn/completed", "turn/started"]) {
    f.calls.length = 0;
    for (let n = 0; n < 5; n++) f.evaluate("s.noteTurn(" + JSON.stringify(method) + ")");
    await f.advance(375);
    assert.equal(count(), 1, method);
    for (let n = 0; n < 8; n++) f.evaluate("s.noteTurn('item/started')");
    await f.advance(75);
    assert.equal(count(), 1);
  }
  f.calls.length = 0;
  await f.advance(1200);
  assert.equal(count(), 1, "活动中可在下一个 1.2 秒轮询取到新状态");
  f.calls.length = 0;
  f.document.hidden = true;
  f.document.dispatchEvent(new Event("visibilitychange"));
  f.evaluate("s.noteTurn('turn/completed')");
  await f.advance(225);
  assert.equal(count(), 0);
  f.document.hidden = false;
  f.document.dispatchEvent(new Event("visibilitychange"));
  await f.advance(450);
  assert.equal(count(), 1);
});

test("跨轮次的在途代理请求仍共享，结束后调度器只补读一次", async (t) => {
  const f = fixture(t);
  let release!: () => void;
  const bridge = f.window.__codexSessionDeleteBridge;
  f.window.__codexSessionDeleteBridge = async (route: string) => {
    const result = await bridge(route);
    if (route === "/proxy-status" && !release) await new Promise<void>((resolve) => { release = resolve; });
    return result;
  };
  f.mount();
  await f.advance(450);
  const count = () => f.calls.filter((r) => r === "/proxy-status").length;
  assert.equal(count(), 1);
  f.evaluate("window.__codexPlusReadScheduler.noteTurn('turn/started'); void codexPlusExtensionCall('/proxy-status', {})");
  await f.advance(450);
  assert.equal(count(), 1);
  release();
  await f.advance(450);
  assert.equal(count(), 2);
  await f.advance(450);
  assert.equal(count(), 2);
});

test("慢预热或首次失败只补发订阅后到来的事件，跨页且不重复", async (t) => {
  const f = fixture(t);
  const startedAt = Date.now();
  const sessions = Array.from({ length: 20 }, (_, i) => ({ id: "t" + i, updatedAt: 1 }));
  const recent = Array.from({ length: 72 }, (_, seq) => ({
    seq, time: new Date(startedAt + (seq < 2 ? -5000 : 500)).toISOString(),
  }));
  const seen = new Map<string, number[]>();
  const history = (id: string) => (id === "t19" || id === "t0") ? recent : [{ seq: 0, time: "" }];
  let failing = true;
  f.ctx.codexPlusSessionQueryService = () => ({
    async listSessions() { return sessions; },
    async listEvents(id: string, options: { fromEnd?: boolean; offset?: number; limit: number }) {
      if (id === "t0" && failing) {
        failing = false;
        throw new Error("offline");
      }
      const events = history(id);
      const offset = options.fromEnd ? Math.max(0, events.length - options.limit) : options.offset || 0;
      return events.slice(offset, offset + options.limit);
    },
    async readEventsSince({ sessionId, seq }: { sessionId: string; seq: number }) {
      return history(sessionId).slice(seq);
    },
  });
  f.ctx.codexPlusEmitExtensionEvent = (name: string, [e, { sessionId }]: [{ seq: number }, { sessionId: string }]) => {
    if (name === "session/event") seen.set(sessionId, [...(seen.get(sessionId) || []), e.seq]);
  };
  f.ctx.codexPlusSessionStatusOf = () => null;
  f.ctx.codexPlusEmitSessionNotices = () => {};
  f.mount();
  await f.advance(33000);
  assert.deepEqual(Array.from(seen.keys()).sort(), ["t0", "t19"]);
  for (const id of ["t0", "t19"]) assert.deepEqual(seen.get(id), recent.slice(2).map((e) => e.seq));
});

test("后台会话缺少时间或同一秒内发生毫秒更新时仍读增量", async (t) => {
  const f = fixture(t);
  let timestamp = 1766600000.001;
  const counts = new Map<string, number>();
  const seen: string[] = [];
  f.ctx.codexPlusSessionQueryService = () => ({
    async listSessions() {
      return [{ id: "legacy", updatedAt: null }, { id: "ms", updatedAt: timestamp }];
    },
    async listEvents() { return [{ seq: 0, time: "" }]; },
    async readEventsSince({ sessionId, seq }: { sessionId: string; seq: number }) {
      return Array.from({ length: (counts.get(sessionId) || 0) - seq + 1 }, (_, i) => ({ seq: seq + i }));
    },
  });
  f.ctx.codexPlusEmitExtensionEvent = (name: string, [event, { sessionId }]: [{ seq: number }, { sessionId: string }]) => {
    if (name === "session/event") seen.push(sessionId + "/" + event.seq);
  };
  f.ctx.codexPlusSessionStatusOf = () => null;
  f.ctx.codexPlusEmitSessionNotices = () => {};
  f.mount();
  await f.advance(3000);
  counts.set("legacy", 1);
  counts.set("ms", 1);
  timestamp = 1766600000.002;
  await f.advance(30000);
  assert.deepEqual(seen.sort(), ["legacy/1", "ms/1"]);
});

test("已订阅会话截短后不重放历史，也不等新序号追上旧游标", async (t) => {
  const f = fixture(t);
  let updatedAt = 1;
  let events = Array.from({ length: 101 }, (_, seq) => ({ seq, time: new Date(Date.now() - 60000).toISOString() }));
  const seen: number[] = [];
  f.ctx.codexPlusSessionQueryService = () => ({
    async listSessions() { return [{ id: "local-a", updatedAt }]; },
    async listEvents(_id: string, options: { fromEnd?: boolean; offset?: number; limit: number }) {
      const offset = options.fromEnd ? Math.max(0, events.length - options.limit) : options.offset || 0;
      return events.slice(offset, offset + options.limit);
    },
    async readEventsSince({ seq }: { seq: number }) { return events.slice(seq); },
  });
  f.ctx.codexPlusEmitExtensionEvent = (name: string, [e]: [{ seq: number }]) => {
    if (name === "session/event") seen.push(e.seq);
  };
  f.ctx.codexPlusSessionStatusOf = () => null;
  f.ctx.codexPlusEmitSessionNotices = () => {};
  f.mount();
  await f.advance(3000);
  events = [events[0], { seq: 1, time: new Date().toISOString() }];
  updatedAt++;
  await f.advance(16000);
  events.push({ seq: 2, time: new Date().toISOString() });
  updatedAt++;
  await f.advance(16000);
  assert.deepEqual(seen, [1, 2]);
});
