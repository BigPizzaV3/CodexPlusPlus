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
