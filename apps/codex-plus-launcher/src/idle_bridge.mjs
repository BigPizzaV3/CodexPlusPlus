// 只由同目录的显式 Rust 测试启动。实际读取五条路由，标准输出仅用于沙箱内管道。
import assert from "node:assert/strict";
import { closeSync, mkdirSync, openSync, readFileSync, writeFileSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as wait } from "node:timers/promises";
import vm from "node:vm";

const sandbox = process.env.CODEX_PLUS_TEST_SANDBOX;
assert.ok(sandbox && /^codex-plus-test-home-\d+$/.test(basename(sandbox)), "请从沙箱内的 Rust 测试运行");
const home = join(sandbox, "home");
assert.equal(resolve(process.env.HOME), home);
const database = resolve(process.argv[2]);
assert.equal(dirname(database), join(home, ".codex"));
const seconds = Number(process.env.CODEX_PLUS_IDLE_TEST_SECONDS ?? 600);
const adaptive = process.env.CODEX_PLUS_IDLE_TEST_LEGACY !== "1";
assert.ok(Number.isInteger(seconds) && seconds >= 6 && seconds <= 600);
const sessionCount = Number(process.env.CODEX_PLUS_IDLE_TEST_SESSIONS ?? 1);
assert.ok(Number.isInteger(sessionCount) && sessionCount >= 1 && sessionCount <= 20);
const sessionId = "00000000-0000-4000-8000-000000000007";
const folder = join(dirname(database), "sessions");
mkdirSync(folder);
const rollout = join(folder, "rollout-2026-01-02T12-00-00-" + sessionId + ".jsonl");
const timestamp = "2026-01-02T12:00:00Z";
const usage = { input_tokens: 200, cached_input_tokens: 100, output_tokens: 10, total_tokens: 210 };
// 可单独放大每个会话，测量首刷及缓存保留的宿主 RSS。常规对照仍为每个会话 1,000 条。
const messages = Number(process.env.CODEX_PLUS_IDLE_TEST_MESSAGES ?? 1000);
assert.ok(Number.isInteger(messages) && messages >= 1 && messages <= 12000);
const rows = [{ timestamp, type: "session_meta", payload: { id: sessionId } }];
for (let n = 0; n < messages; n++) {
  rows.push({ timestamp, type: "response_item", payload: { type: "message", id: "u-" + n,
    role: "user", content: [{ type: "input_text", text: "fixture".repeat(128) }] } });
}
rows.push({ timestamp, type: "event_msg", payload: { type: "token_count",
  info: { total_token_usage: usage, last_token_usage: usage, model_context_window: 258400 } } });
writeFileSync(rollout, rows.map((row) => JSON.stringify(row) + "\n").join(""), { flag: "wx" });
closeSync(openSync(database, "wx"));
const db = new DatabaseSync(database);
db.exec("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT, cwd TEXT, archived INTEGER, updated_at INTEGER)");
db.prepare("INSERT INTO threads VALUES (?, ?, ?, ?, 0, ?)").run(sessionId, rollout, "Fixture", folder, Date.parse(timestamp) / 1000);
// 最多 20 个独立会话，覆盖 watcher 的整页首刷，不复用另一条会话的文件。
for (let i = 1; i < sessionCount; i++) {
  const id = "00000000-0000-4000-8000-" + String(7 + i).padStart(12, "0");
  const file = join(folder, "rollout-2026-01-02T12-00-00-" + id + ".jsonl");
  rows[0].payload.id = id;
  writeFileSync(file, rows.map((row) => JSON.stringify(row) + "\n").join(""), { flag: "wx" });
  db.prepare("INSERT INTO threads VALUES (?, ?, ?, ?, 0, ?)").run(id, file, "Fixture", folder, Date.parse(timestamp) / 1000 - i);
}
db.close();

const pending = new Map();
const counts = new Map();
const seen = new Set();
const tails = [];
const startTimes = [];
let peakWindow = 0;
const latency = new Map();
let requestId = 0;
let started = Infinity;
let observeActive;
const reader = createInterface({ input: process.stdin });
reader.on("line", (line) => {
  const [id, result] = JSON.parse(line);
  const { route, name, resolve, sent } = pending.get(id);
  if (!latency.has(name)) latency.set(name, []);
  latency.get(name).push(performance.now() - sent);
  pending.delete(id);
  assert.equal(result.status, "ok", name);
  if (route === "/thread-usage-live") assert.ok(result.events.length > 0);
  if (name === "listSessions") assert.equal(result.result[0].id, sessionId);
  observeActive?.(name, result, sent);
  seen.add(name);
  resolve(result);
});
function bridge(route, payload = {}) {
  const name = route === "/extensions/history" ? payload.method : route;
  if (performance.now() >= started) counts.set(name, (counts.get(name) || 0) + 1);
  const id = ++requestId;
  return new Promise((resolve) => {
    const sent = performance.now();
    if (name === "listEvents") tails.push(sent);
    startTimes.push(sent);
    while (startTimes[0] <= sent - 250) startTimes.shift();
    peakWindow = Math.max(peakWindow, startTimes.length);
    pending.set(id, { name, route, resolve, sent });
    process.stdout.write(JSON.stringify([id, route, payload]) + "\n");
  });
}

// 只替换 UI 绘制与 CDP 传输，保留实际调度器、订阅、同参合并、历史分页和空闲检测。
const asset = (path) => readFileSync(new URL("../../../assets/" + path, import.meta.url), "utf8");
const fragment = (name) => asset("inject/renderer-inject/" + name + ".js");
const document = Object.assign(new EventTarget(), {
  hidden: false, getElementById: () => null, querySelectorAll: () => [],
});
const window = Object.assign(new EventTarget(), {
  __CODEX_PLUS_ADAPTIVE_POLLING__: adaptive, __codexPlusBackendGeneration: 1,
  __codexSessionDeleteBridge: bridge, setInterval, clearInterval, setTimeout, clearTimeout,
});
const context = vm.createContext({
  window, document, Date, setTimeout, setInterval, clearTimeout, clearInterval, structuredClone,
  codexPlusBackendGeneration: 1, codexPlusBackendFailureCount: 0, codexPlusActiveEntry: () => null,
  checkBackendStatus: () => bridge("/backend/status"),
  codexPlusInjectionStillCurrent: () => true, codexPlusCurrentSessionId: () => sessionId,
  codexPlusWantsSessionWatch: () => true, sessionId,
});
const run = (source) => vm.runInContext(source, context);
function section(file, from, to) {
  const source = fragment(file);
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start !== -1 && end > start);
  run(source.slice(start, end));
}
run(fragment("02-read-scheduler"));
section("91-extension-api", "  const codexPlusExtensionRoutes", "  function codexPlusCurrentExtensionScriptKey");
section("91-extension-runtime", "  const codexPlusHistoryCoalesceWindowMs", "  const codexPlusSessionMethods");
section("40-backend-settings", "  function scheduleBackendHeartbeat", "  function userScriptStatusLabel");
run("let codexPlusSessionWatcher = null, cancelCodexPlusSessionWatcher = null;");
section("91-extension-runtime", "  function codexPlusEnsureSessionWatcher", "  function codexPlusAgentDescriptor");
run(asset("extensions/proxy-request-status/status.js"));
run(asset("extensions/usage-statusline/statusline.js"));
run([
  "codexPlusProxyStatusHost.call = codexPlusUsageHost.call = codexPlusExtensionCall;",
  "codexPlusProxyStatusState.slotHosts.add({});",
  "codexPlusProxyStatusInstallStyle = codexPlusProxyStatusRender = codexPlusUsageInstallStyle =",
  "codexPlusUsageObserve = codexPlusUsageSyncDom = codexPlusUsageRender = codexPlusUsageRenderTurnUsage =",
  "codexPlusUsageMergeLiveTurnUsage = codexPlusUsageNoteDataGaps = () => {};",
  "codexPlusUsageSyncPlacement = () => ({ threadId: sessionId });",
  "scheduleBackendHeartbeat(); codexPlusEnsureSessionWatcher();",
  "startCodexPlusProxyStatus(); startCodexPlusUsageStatusLine();",
].join("\n"));
await wait(seconds === 600 ? 30000 : 1000);
started = performance.now();
console.error("idle sampling", { adaptive, seconds, messages });
await wait(seconds * 1000);
started = Infinity;
// 结束计数后，等恰好在采样边界发出的读请求被 Rust 回复，避免提前关闭管道。
const drainDeadline = performance.now() + 10000;
while (pending.size && performance.now() < drainDeadline) await wait(10);
assert.equal(pending.size, 0);
const total = [...counts.values()].reduce((a, b) => a + b, 0);
console.error("idle totals", { adaptive, total, seconds, calls: Object.fromEntries(counts) });
const p95Ms = Object.fromEntries([...latency].map(([key, values]) => {
  values.sort((a, b) => a - b);
  return [key, Number(values[Math.ceil(values.length * 0.95) - 1].toFixed(2))];
}));
console.error("bridge burst", JSON.stringify({
  sessionCount, tailReads: tails.length, tailSpanMs: Math.round(tails.at(-1) - tails[0]),
  peakCallsIn250Ms: peakWindow, p95Ms,
}));
assert.equal(tails.length, sessionCount);
for (const route of ["/proxy-status", "/thread-usage-live", "/request-log/recent", "/backend/status", "listSessions", "readEventsSince"]) {
  assert.ok(seen.has(route), route);
  if (seconds === 600) assert.ok(counts.has(route), route);
}
if (seconds === 600) assert.ok(adaptive ? total <= 300 : total > 1000);
if (process.argv[3]) {
  const { exerciseTurns } = await import("./active_bridge.mjs");
  await exerciseTurns({
    port: Number(process.argv[3]), sessionId, adaptive, document, window,
    observe(fn) { observeActive = fn; },
  });
}
process.exit(0);
