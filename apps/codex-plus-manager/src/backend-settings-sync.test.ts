import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

// Codex 页面里设置开关与后端的同步：原先借会话分享开关测，分享下线后改用 Markdown 导出开关。
const fragment = (name: string) => readFileSync(new URL(`../../../assets/inject/renderer-inject/${name}`, import.meta.url), "utf8");

test("the in-app toggle persists a backend update rather than a temporary local preference", async () => {
  const style = fragment("10-style.js");
  const writes: unknown[] = [];
  const context = vm.createContext({ window: {}, codexPlusBackendSettings: {}, conversationViewDefaultWidth: 900,
    codexPlusSettingsKey: "settings", localStorage: { getItem: () => "{}", setItem: () => { throw new Error("must use backend"); } },
    setBackendSetting: async (key: string, value: unknown) => { writes.push([key, value]); },
    loadBackendSettings: async () => {}, syncStepwisePanel: () => {},
  });
  const start = style.indexOf("  function defaultCodexPlusSettings()");
  const end = style.indexOf("  // Dream skin runtime", start);
  const setterStart = style.indexOf("  function setCodexPlusSetting(");
  const setterEnd = style.indexOf("  function syncStepwisePanel(", setterStart);
  vm.runInContext(`${style.slice(start, end)}\n${style.slice(setterStart, setterEnd)}`, context);
  context.setCodexPlusSetting("markdownExport", false); await Promise.resolve();
  assert.deepEqual(writes, [["codexAppMarkdownExport", false]]);
  // 设置页的开关按清单生成：清单字段映射到本页的 key，由 setCodexPlusSetting 写后端。
  const catalog = JSON.parse(readFileSync(new URL("../../../crates/codex-plus-core/assets/enhancement-settings.json", import.meta.url), "utf8"));
  const item = catalog.items.find((entry: { key: string }) => entry.key === "codexAppMarkdownExport");
  assert.ok(item?.surfaces.includes("codex"));
  assert.match(style, /markdownExport: "codexAppMarkdownExport"/);
});

test("backend refresh notifies builtins and skips failed heartbeat reads", async () => {
  const source = fragment("40-backend-settings.js");
  let loaded = true, toggleSyncs = 0;
  let settingsEvents = 0;
  const context = vm.createContext({ codexPlusSettings: () => ({ conversationView: false }),
    loadBackendSettingsState: async () => loaded, syncOfficialUsagePolicy: () => {},
    emitCodexPlusSettingsLoaded: () => { settingsEvents += 1; },
    renderCodexPlusMenu: () => {}, runScanStep: (fn: () => void) => fn(),
    syncCodexPlusBackendToggleButtons: () => { toggleSyncs += 1; },
  });
  const start = source.indexOf("  let syncBackendSettingsInFlight");
  const end = source.indexOf("  async function setBackendSetting(", start);
  vm.runInContext(source.slice(start, end), context);
  // 心跳读到设置后同步设置页开关（管理器里改的值实时反映到 Codex）；读取失败不动。
  await context.syncBackendSettingsFromHeartbeat(); assert.equal(toggleSyncs, 1);
  assert.equal(settingsEvents, 1);
  loaded = false; await context.syncBackendSettingsFromHeartbeat(); assert.equal(toggleSyncs, 1);
  assert.equal(settingsEvents, 1, "failed reads do not notify builtins (Weixin sync, typing effects…)");
});

test("heartbeat retries settings revisions after failed or overlapping reads", async () => {
  const source = fragment("40-backend-settings.js");
  let revision = "one";
  let weixinRevision: string | null = null;
  let weixinHeartbeats = 0;
  let reads = 0;
  const pending: Array<(value: boolean) => void> = [];
  const context = vm.createContext({
    window: { __codexPlusBackendGeneration: 1 },
    codexPlusBackendGeneration: 1, codexPlusBackendCheckInFlight: false,
    codexPlusBackendCheckSeq: 0, codexPlusBackendFailureCount: 0,
    codexPlusBackendSettingsRevision: "", codexPlusBackendSettingsLoaded: true,
    codexPlusWeixinSyncRevision: null,
    codexPlusWeixinSyncHeartbeat: () => { weixinHeartbeats++; },
    codexPlusBackendSettings: {}, CODEX_PLUS_BACKEND_FAILURE_THRESHOLD: 3,
    postJson: async () => ({
      status: "ok", settingsRevision: revision, weixinDesktopSyncRevision: weixinRevision,
    }),
    loadBackendSettingsState: () => { reads++; return new Promise<boolean>(resolve => pending.push(resolve)); },
    syncOfficialUsagePolicy: () => {}, emitCodexPlusSettingsLoaded: () => {},
    syncCodexPlusBackendToggleButtons: () => {}, renderCodexPlusMenu: () => {},
    renderBackendStatus: () => {},
  });
  vm.runInContext(source.slice(source.indexOf("  let syncBackendSettingsInFlight"),
    source.indexOf("  async function setBackendSetting(")), context);
  vm.runInContext(source.slice(source.indexOf("  async function checkBackendStatus()"),
    source.indexOf("  async function openManagerFromCodex()")), context);
  const settle = async () => { for (let i = 0; i < 8; i++) await Promise.resolve(); };

  await context.checkBackendStatus();
  assert.equal(reads, 1);
  pending.shift()!(false);
  await settle();
  await context.checkBackendStatus();
  assert.equal(reads, 2, "a failed read must retry even when the revision is unchanged");

  revision = "two";
  await context.checkBackendStatus();
  assert.equal(reads, 2, "a later heartbeat must not duplicate an in-flight read");
  pending.shift()!(true);
  await settle();
  await context.checkBackendStatus();
  assert.equal(reads, 3, "a newer revision observed during an in-flight read must be retried");
  pending.shift()!(true);
  await settle();
  await context.checkBackendStatus();
  assert.equal(reads, 3, "a successfully read revision should not trigger another read");
  assert.equal(weixinHeartbeats, 1, "unchanged settings still let Weixin retry");

  weixinRevision = "weixin-turn";
  await context.checkBackendStatus();
  assert.equal(reads, 4, "a Weixin turn refreshes the snapshot without a settings change");
  pending.shift()!(true);
  await settle();
  await context.checkBackendStatus();
  assert.equal(reads, 4);
  assert.equal(weixinHeartbeats, 2);

  revision = "";
  await context.checkBackendStatus();
  pending.shift()!(true);
  await settle();
  await context.checkBackendStatus();
  assert.equal(reads, 6, "old backends without a revision retain per-heartbeat reads");
  pending.shift()!(true);
  await settle();
});

test("optimistic backend writes apply to the page before their response arrives", async () => {
  const source = fragment("40-backend-settings.js");
  const applied: unknown[] = [];
  let finish: (value: unknown) => void = () => {};
  const context = vm.createContext({ codexPlusBackendSettingsSeq: 0, codexPlusBackendSettings: {},
    postJson: () => new Promise((resolve) => { finish = resolve; }),
    refreshCodexPlusBackendToggles: () => { applied.push(context.codexPlusBackendSettings.codexAppMarkdownExport); },
  });
  const start = source.indexOf("  async function setBackendSetting(");
  const end = source.indexOf("  function refreshCodexPlusBackendToggles(", start);
  vm.runInContext(source.slice(start, end), context);
  const saved = context.setBackendSetting("codexAppMarkdownExport", false);
  assert.deepEqual(applied, [false], "开关在响应回来之前已生效");
  finish({ codexAppMarkdownExport: false }); await saved;
  assert.equal(context.codexPlusBackendSettings.codexAppMarkdownExport, false);
});

function settingsWriter() {
  const source = fragment("40-backend-settings.js");
  const events: Array<{ key: string; value: unknown; persisted: boolean }> = [];
  const requests: Array<(response: unknown) => void> = [];
  const errors: string[] = [];
  const timers = new Set<() => void>();
  const context = vm.createContext({
    window: {},
    setTimeout: (fn: () => void) => { timers.add(fn); return fn; },
    clearTimeout: (fn: () => void) => timers.delete(fn),
    document: { querySelector: () => null, querySelectorAll: () => [], activeElement: null },
    codexPlusBackendSettingsSeq: 0, codexPlusBackendSettingsLoaded: true,
    codexPlusBackendSettings: { a: false, b: false, dictation: { baseUrl: "initial", model: "original" } },
    postJson: () => new Promise((resolve) => { requests.push(resolve); }),
    refreshCodexPlusBackendToggles: () => {},
    emitCodexPlusSettingsChanged: (key: string, value: unknown, persisted: boolean) => events.push({ key, value, persisted }),
    showToast: (error: string) => errors.push(error),
  });
  vm.runInContext(source.slice(source.indexOf("  async function setBackendSetting("),
    source.indexOf("  function syncCodexPlusBackendToggleButtons(")), context);
  vm.runInContext(fragment("46-service-settings.js"), context);
  const flush = () => {
    for (const fn of [...timers]) {
      timers.delete(fn);
      fn();
    }
  };
  return { context, events, requests, errors, flush };
}

test("业务错误仅恢复失败项，拒绝合并错误对象或广播成功", async () => {
  const { context, requests, events, errors } = settingsWriter();
  const a = context.setBackendSetting("a", true);
  const b = context.setBackendSetting("b", true);
  requests[1]({ a: false, b: true });
  assert.equal(await b, true);
  assert.equal(context.codexPlusBackendSettings.a, true, "其他字段的回执不能抹掉在途修改");
  requests[0]({ status: "failed", message: "拒绝写入", a: true });
  assert.equal(await a, false);
  assert.equal(context.codexPlusBackendSettings.a, false);
  assert.equal(context.codexPlusBackendSettings.b, true);
  assert.equal("status" in context.codexPlusBackendSettings, false);
  assert.deepEqual(events.filter((event) => event.persisted).map((event) => event.key), ["b"]);
  assert.deepEqual(events.at(-1), { key: "a", value: false, persisted: false });
  assert.equal(errors.length, 1);
});

test("不同开关乱序成功都通知，同一开关串行失败回到最后一次确认值", async () => {
  const { context, requests, events } = settingsWriter();
  const a = context.setBackendSetting("a", true);
  const b = context.setBackendSetting("b", true);
  requests[1]({ a: true, b: true });
  requests[0]({ a: true, b: false });
  await Promise.all([a, b]);
  assert.deepEqual(events.filter((event) => event.persisted).map((event) => event.key).sort(), ["a", "b"]);
  assert.equal(context.codexPlusBackendSettings.b, true);
  const first = context.setBackendSetting("a", false);
  const later = context.setBackendSetting("a", true);
  assert.equal(requests.length, 3);
  requests[2]({ a: false });
  await first;
  assert.equal(context.codexPlusBackendSettings.a, true);
  requests[3]({ status: "failed" });
  await later;
  assert.equal(context.codexPlusBackendSettings.a, false);
});

test("用量设置与开关并发保存时，旧快照不能覆盖用量，失败回执不能触发成功事件", async () => {
  const { context, requests, events, errors } = settingsWriter();
  const source = fragment("40-backend-settings.js");
  const start = source.indexOf('      const policy = target?.closest("[data-codex-plus-usage-policy]")');
  const end = source.indexOf('      if (typeof handleCodexPlusExtensionConfigChange', start);
  context.syncCodexPlusBackendToggleButtons = () => {};
  context.usagePolicyDisplay = (value: number) => String(value);
  vm.runInContext(`function changePolicy(target) {\n${source.slice(start, end)}\n}`, context);
  const policy = {
    name: "usageHistoryPreciseDays", dataset: { usageScale: "1" }, value: "30", valueAsNumber: 30,
    closest() { return this; }, reportValidity: () => true,
  };
  context.codexPlusBackendSettings.usageHistoryPreciseDays = 60;
  const toggle = context.setBackendSetting("a", true);
  context.changePolicy(policy);
  requests[1]({ a: true, usageHistoryPreciseDays: 30 });
  await new Promise<void>(resolve => setImmediate(resolve));
  requests[0]({ a: true, usageHistoryPreciseDays: 60 });
  await toggle;
  assert.equal(context.codexPlusBackendSettings.usageHistoryPreciseDays, 30);
  policy.value = "15";
  policy.valueAsNumber = 15;
  context.changePolicy(policy);
  requests[2]({ status: "failed", usageHistoryPreciseDays: 15 });
  await new Promise<void>(resolve => setImmediate(resolve));
  assert.equal(policy.value, "30");
  assert.equal(context.codexPlusBackendSettings.usageHistoryPreciseDays, 30);
  assert.deepEqual(events.filter(event => event.key === policy.name), [{ key: policy.name, value: 30, persisted: true }]);
  assert.equal(errors.length, 1);
});

test("听写服务保存失败后重放下一条局部修改，保留成功事件与密码投影", async () => {
  const { context, requests, events } = settingsWriter();
  const url = context.setCodexPlusDictationFields({ baseUrl: "rejected" }, true);
  const model = context.setCodexPlusDictationFields({ model: "later" }, true);
  requests[0]({ status: "failed" });
  assert.equal(await url, false);
  assert.equal(context.codexPlusBackendSettings.dictation.baseUrl, "initial");
  assert.equal(context.codexPlusBackendSettings.dictation.model, "later");
  assert.equal(events.length, 0);
  requests[1]({ dictation: { baseUrl: "initial", model: "later" } });
  await model;
  const secret = context.setCodexPlusDictationFields({ apiKey: "fixture" }, true);
  assert.equal("apiKey" in context.codexPlusBackendSettings.dictation, false);
  requests[2]({ dictation: { baseUrl: "initial", model: "later", apiKeyConfigured: true } });
  await secret;
  assert.deepEqual(events.map((event) => event.key), ["dictation", "dictation"]);
  assert.equal(JSON.stringify(events).includes("fixture"), false);
});

test("异步回执等待当前字段失焦再重绘，不打断输入、选区和原生 change", async () => {
  const { context, requests, flush } = settingsWriter();
  let deferred: (() => void) | undefined;
  const active = {
    value: "later", selectionStart: 1, selectionEnd: 4,
    matches: (selector: string) => selector === ".codex-plus-service-input",
    addEventListener: (name: string, fn: () => void) => {
      assert.equal(name, "focusout");
      assert.equal(deferred, undefined);
      deferred = fn;
    },
  };
  let redraws = 0;
  const section = {
    contains: (node: unknown) => node === active, isConnected: true,
    insertAdjacentHTML: () => { redraws++; }, remove: () => {},
  };
  context.document.querySelectorAll = () => [section];
  context.renderCodexPlusDictationServiceSection = () => "";
  const url = context.setCodexPlusDictationFields({ baseUrl: "saved" }, true);
  assert.equal(redraws, 0, "从地址移到模型的 change 事件期间不能替换输入框");
  context.document.activeElement = active;
  flush();
  requests[0]({ dictation: { baseUrl: "saved", model: "original" } });
  await url;
  flush();
  context.refreshCodexPlusServiceSection("dictation");
  assert.equal(redraws, 0);
  assert.deepEqual([active.value, active.selectionStart, active.selectionEnd], ["later", 1, 4]);
  const model = context.setCodexPlusDictationFields({ model: active.value }, true);
  context.document.activeElement = null;
  deferred!();
  assert.equal(redraws, 0);
  flush();
  assert.equal(redraws, 1);
  requests[1]({ dictation: { baseUrl: "saved", model: "later" } });
  await model;
  assert.equal(context.codexPlusBackendSettings.dictation.model, "later");
});

test("heartbeat reports changed keys and relay events for settings changed outside the page", async () => {
  const source = fragment("40-backend-settings.js");
  const events: Array<[string, any]> = [];
  // 事件参数是沙箱里建的对象，原型不同，转成普通 JSON 再比。
  const plain = () => JSON.parse(JSON.stringify(events));
  const profile = (id: string) => ({ id, name: id.toUpperCase(), model: "m", contextWindow: "", autoCompactLimit: "" });
  let next: Record<string, unknown> = {};
  const context: any = vm.createContext({
    codexPlusSettings: () => ({ conversationView: false }),
    syncOfficialUsagePolicy: () => {}, renderCodexPlusMenu: () => {}, syncCodexPlusBackendToggleButtons: () => {},
    loadCodexModelCatalog: async () => {},
    codexPlusEmitExtensionEvent: (event: string, [detail]: unknown[]) => events.push([event, detail]),
    codexPlusBackendSettingsLoaded: false,
    codexPlusBackendSettings: {},
  });
  context.loadBackendSettingsState = async () => {
    context.codexPlusBackendSettings = { ...context.codexPlusBackendSettings, ...next };
    context.codexPlusBackendSettingsLoaded = true;
    return true;
  };
  vm.runInContext(source.slice(source.indexOf("  function emitCodexPlusSettingsLoaded("), source.indexOf("  /**\n   * 在 Codex 页面里改了一项设置后")), context);
  vm.runInContext(source.slice(source.indexOf("  let syncBackendSettingsInFlight"), source.indexOf("  async function setBackendSetting(")), context);

  // 第一次读到设置：不带 changedKeys，也不发供应商事件。
  next = { relayProfilesEnabled: true, activeRelayId: "a", activeRelayProfilePublic: profile("a"), modelCatalogFingerprint: "f1" };
  await context.syncBackendSettingsFromHeartbeat();
  assert.deepEqual(plain(), [["settings/loaded", { reason: "heartbeat" }]]);

  // 没变：changedKeys 为空数组。
  events.length = 0;
  await context.syncBackendSettingsFromHeartbeat();
  assert.deepEqual(plain(), [["settings/loaded", { reason: "heartbeat", changedKeys: [] }]]);

  // 管理器里换了供应商：只报字段名，再发 relayProfile/switched 与 modelCatalog/changed。
  events.length = 0;
  next = { activeRelayId: "b", activeRelayProfilePublic: profile("b"), modelCatalogFingerprint: "f2" };
  await context.syncBackendSettingsFromHeartbeat();
  assert.deepEqual(events.map(([event]) => event), ["settings/loaded", "relayProfile/switched", "modelCatalog/changed"]);
  assert.deepEqual(plain()[0][1].changedKeys.sort(), ["activeRelayId", "activeRelayProfilePublic", "modelCatalogFingerprint"]);
  assert.equal(events[1][1].previous.id, "a");
  assert.equal(events[1][1].profile.id, "b");
  assert.equal(events[2][1].profile.id, "b");

  // 同一供应商只改了模型列表：只发 modelCatalog/changed。
  events.length = 0;
  next = { modelCatalogFingerprint: "f3" };
  await context.syncBackendSettingsFromHeartbeat();
  assert.deepEqual(events.map(([event]) => event), ["settings/loaded", "modelCatalog/changed"]);
});

test("backend heartbeat checks immediately, then at five-second intervals", () => {
  const source = fragment("40-backend-settings.js");
  const window = { __codexPlusBackendGeneration: 2 };
  const intervals: Array<{ tick: () => void; delay: number }> = [];
  let checks = 0;
  const context = vm.createContext({ window, codexPlusBackendGeneration: 2,
    setInterval: (tick: () => void, delay: number) => intervals.push({ tick, delay }),
    checkBackendStatus: () => { checks++; },
  });
  vm.runInContext(source.slice(source.indexOf("  function scheduleBackendHeartbeat("),
    source.indexOf("  function userScriptStatusLabel(")) + "\nscheduleBackendHeartbeat(); scheduleBackendHeartbeat();", context);
  assert.equal(checks, 1);
  assert.equal(intervals.length, 1);
  assert.equal(intervals[0].delay, 5000);
  intervals[0].tick();
  assert.equal(checks, 2);
});

test("heartbeat forces a native model catalog refresh only when its fingerprint changes", async () => {
  const source = fragment("40-backend-settings.js");
  const refreshes: boolean[] = [];
  let fingerprint = "before";
  let loaded = true;
  const context: any = vm.createContext({
    codexPlusBackendSettingsLoaded: true,
    codexPlusBackendSettings: { modelCatalogFingerprint: fingerprint },
    codexPlusSettings: () => ({ conversationView: false }),
    syncOfficialUsagePolicy: () => {}, renderCodexPlusMenu: () => {},
    syncCodexPlusBackendToggleButtons: () => {}, emitCodexPlusSettingsLoaded: () => {},
    loadCodexModelCatalog: async (force: boolean) => { refreshes.push(force); },
  });
  context.loadBackendSettingsState = async () => {
    if (loaded) context.codexPlusBackendSettings = { modelCatalogFingerprint: fingerprint };
    return loaded;
  };
  vm.runInContext(source.slice(source.indexOf("  let syncBackendSettingsInFlight"), source.indexOf("  async function setBackendSetting(")), context);
  await context.syncBackendSettingsFromHeartbeat();
  assert.deepEqual(refreshes, []);
  fingerprint = "after";
  await context.syncBackendSettingsFromHeartbeat();
  assert.deepEqual(refreshes, [true]);
  await context.syncBackendSettingsFromHeartbeat();
  assert.deepEqual(refreshes, [true]);
  loaded = false;
  fingerprint = "unavailable";
  await context.syncBackendSettingsFromHeartbeat();
  assert.deepEqual(refreshes, [true]);
});
