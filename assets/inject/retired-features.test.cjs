const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { test } = require("node:test");
const vm = require("node:vm");
const source = readFileSync(`${__dirname}/renderer-inject.js`, "utf8");

test("retired project enhancements have no UI, dispatch or scanner entry", () => {
  assert.doesNotMatch(source, /data-codex-plus-setting="(?:zedRemoteOpen|upstreamWorktreeCreate)"/);
  assert.doesNotMatch(source, /data-codex-upstream-worktree-open/);
  assert.doesNotMatch(source, /(?:postJson|bridgeCall)\("\/(?:zed-remote|upstream-worktree)\//);
  assert.doesNotMatch(source, /function (?:installUpstream\w+|openUpstreamWorktreeDialog|refreshZedRemote\w+|scheduleZedRemote\w+)\(/);
  assert.doesNotMatch(source, /upstreamBranchDefaultsCache|codexUpstreamBranchSelection|codexUpstreamProjectContext/);

  // 已发布的类名只保留兼容声明，没有入口或事件处理。
  assert.match(source, /zedRemoteButtonClass = "codex-zed-remote-button"/);
  assert.match(source, /upstreamWorktreeDialogClass = "codex-upstream-worktree-dialog"/);
  assert.match(source, /function installCodexRemoteSessionRecoveryListener\(/);
  assert.match(source, /sessionShareButtonClass = "codex-session-share-button"/);
  // 会话分享（按钮、导入监听、开关）已整体下线。
  assert.doesNotMatch(source, /function (?:installSessionShareButton|createSessionShare|installSessionShareImportListener)\(/);
  // 会话行「…」菜单里的原地复制 / 自动重命名已整体下线，函数与入口都不该回来。
  assert.doesNotMatch(source, /function (?:activateSessionCopyMenuItem|activateSessionAutoRenameMenuItem)\(/);
});

test("old backend switches cannot enable retired features", () => {
  const style = readFileSync(`${__dirname}/renderer-inject/10-style.js`, "utf8");
  const begin = style.indexOf("  function defaultCodexPlusSettings()");
  const end = style.indexOf("  // Dream skin runtime", begin);
  assert.ok(begin >= 0 && end > begin);
  const context = vm.createContext({
    window: {}, localStorage: { getItem: () => "{}" },
    conversationViewDefaultWidth: 900, codexPlusSettingsKey: "fixture",
    codexPlusBackendSettings: {
      enhancementsEnabled: true,
      codexAppZedRemoteOpen: true, codexAppUpstreamWorktreeCreate: true,
      codexAppNativeMenuTranslation: true, codexAppSessionShare: true,
      codexAppNativeMenuPlacement: false, codexAppStepwiseEnabled: true,
    },
  });
  vm.runInContext(`${style.slice(begin, end)}\nglobalThis.result = codexPlusSettings();`, context);
  for (const key of ["zedRemoteOpen", "upstreamWorktreeCreate", "nativeMenuTranslation", "sessionShare"]) {
    assert.equal(Object.hasOwn(context.result, key), false, key);
  }
  assert.equal(context.result.nativeMenuPlacement, false, "menu placement keeps its independent mapping");
  assert.equal(context.result.stepwise, true, "Stepwise remains available");
});

function installForceChinese(fixture) {
  const prelude = readFileSync(`${__dirname}/renderer-inject/00-prelude.js`, "utf8");
  const begin = prelude.indexOf("  function installCodexPlusForceChineseLocale()");
  const end = prelude.indexOf("  const helperBase =", begin);
  assert.ok(begin >= 0 && end > begin);
  // 读写 localeOverride 用的是 20-menu.js 里真实的宿主服务 / state API 双通道。
  const menu = readFileSync(`${__dirname}/renderer-inject/20-menu.js`, "utf8");
  const menuBegin = menu.indexOf("  function codexHostServicesFromModule(");
  const menuEnd = menu.indexOf("  function codexAmbientSuggestionsDescription(", menuBegin);
  assert.ok(menuBegin >= 0 && menuEnd > menuBegin);
  vm.runInContext(
    `${menu.slice(menuBegin, menuEnd)}\n${prelude.slice(begin, end)}\nglobalThis.install = installCodexPlusForceChineseLocale;`,
    fixture.context,
  );
  fixture.context.install();
  return fixture;
}

test("renderer startup forces zh-CN through the native locale setting", async () => {
  const fixture = installForceChinese(forceChineseContext({ enabled: true }));
  const { context, calls } = fixture;
  assert.equal(context.navigator.language, "zh-CN");
  // languages 是沙箱 realm 里造的数组，摊平到本 realm 再比，否则 deepStrictEqual 会
  // 因为 Array.prototype 不同而判「结构相同但非同一引用」。
  assert.deepEqual([...context.navigator.languages], ["zh-CN", "zh", "en-US", "en"]);
  await fixture.settled();
  assert.equal(context.window.localStorage.getItem(fixture.managedKey),
    JSON.stringify({ appliedLocale: "zh-CN", previousValue: "en-US" }),
    "the native value it overwrites is remembered so it can be restored");
  assert.deepEqual(calls.map(call => [call.method, call.params.key, call.params.value]), [
    ["get-setting", "localeOverride", undefined],
    ["set-setting", "localeOverride", "zh-CN"],
  ]);
  // 菜单汉化仍未恢复，这两个入口都不该回来。
  assert.doesNotMatch(source, /codexMenuLocalizationMap|function localizeCodexMenus\(/);
});

test("force Chinese locale installs once per configuration", async () => {
  const fixture = installForceChinese(forceChineseContext({ enabled: true }));
  await fixture.settled();
  const afterFirst = fixture.calls.length;
  fixture.context.install();
  await fixture.settled();
  assert.equal(fixture.calls.length, afterFirst, "re-running with the same config does not resync");
  assert.equal(fixture.context.window.__codexPlusForceChineseLocaleInstalled, "3:on:zh-CN");
});

test("renderer startup can force zh-TW through the native locale setting", async () => {
  const fixture = installForceChinese(forceChineseContext({ enabled: true, locale: "zh-TW" }));
  const { context } = fixture;
  assert.equal(context.navigator.language, "zh-TW");
  assert.deepEqual([...context.navigator.languages], ["zh-TW", "zh", "en-US", "en"]);
  await fixture.settled();
  assert.equal(context.window.localStorage.getItem(fixture.managedKey),
    JSON.stringify({ appliedLocale: "zh-TW", previousValue: "en-US" }));
  assert.deepEqual(fixture.calls.map(call => [call.method, call.params.key, call.params.value]), [
    ["get-setting", "localeOverride", undefined],
    ["set-setting", "localeOverride", "zh-TW"],
  ]);
});

test("system mode clears a foreign override and leaves navigator alone", async () => {
  // 跟随系统（locale 为 null）：把别人写过的 localeOverride 清回默认 null，
  // 但不覆写 navigator.language / languages，App 按真实系统语种渲染。
  const hostSettings = { localeOverride: "zh-CN" };
  const fixture = installForceChinese(forceChineseContext({
    enabled: true, locale: null, hostSettings,
  }));
  const { context } = fixture;
  assert.equal(context.navigator.language, "en-US");
  assert.deepEqual(context.navigator.languages, ["en-US"]);
  assert.equal(context.window.__codexPlusForceChineseLocaleInstalled, "3:on:null");
  await fixture.settled();
  await fixture.settled();
  assert.equal(hostSettings.localeOverride, null);
  assert.equal(context.window.localStorage.getItem(fixture.managedKey),
    JSON.stringify({ appliedLocale: null, previousValue: "zh-CN" }));
  assert.deepEqual(fixture.reloads, ["reload"]);
});

test("system mode is a no-op while no override is set", async () => {
  // 用户本来就没有 localeOverride（Codex 默认 null）时，跟随系统什么都不用写。
  const fixture = installForceChinese(forceChineseContext({
    enabled: true, locale: null, hostSettings: {},
  }));
  await fixture.settled();
  await fixture.settled();
  assert.deepEqual(fixture.hostCalls, [["readAll"]]);
  assert.deepEqual(fixture.writes, []);
  assert.deepEqual(fixture.reloads, []);
});

test("switching off restores the pre-system override recorded with a null appliedLocale", async () => {
  // 受管记录 appliedLocale 为 null（跟随系统写回默认值）时，关闭仍要还原原值。
  const hostSettings = { localeOverride: null };
  const fixture = installForceChinese(forceChineseContext({
    enabled: false,
    hostSettings,
    managed: { appliedLocale: null, previousValue: "ja-JP" },
  }));
  await fixture.settled();
  await fixture.settled();
  assert.deepEqual(fixture.hostCalls, [["readAll"], ["write", "localeOverride", "ja-JP"]]);
  assert.equal(hostSettings.localeOverride, "ja-JP");
  assert.equal(fixture.local.has(fixture.managedKey), false);
  assert.deepEqual(fixture.reloads, ["reload"]);
});

test("switching modes refreshes a stale managed record without losing the rollback value", async () => {
  // zh-CN 模式切到跟随系统：受管记录里的原始回滚值 ja-JP 要保留，只换 appliedLocale。
  const hostSettings = { localeOverride: "zh-CN" };
  const fixture = installForceChinese(forceChineseContext({
    enabled: true, locale: null, hostSettings,
    managed: { appliedLocale: "zh-CN", previousValue: "ja-JP" },
  }));
  await fixture.settled();
  await fixture.settled();
  assert.equal(hostSettings.localeOverride, null);
  assert.equal(fixture.local.get(fixture.managedKey),
    JSON.stringify({ appliedLocale: null, previousValue: "ja-JP" }));
  assert.deepEqual(fixture.reloads, ["reload"]);
});

test("switching off only clears the record when the value is already the rollback target", async () => {
  // 当前值已等于要还原的值（都是 null）：只清受管记录，不写设置也不刷新。
  const hostSettings = { localeOverride: null };
  const fixture = installForceChinese(forceChineseContext({
    enabled: false,
    hostSettings,
    managed: { appliedLocale: null, previousValue: null },
  }));
  await fixture.settled();
  await fixture.settled();
  assert.deepEqual(fixture.hostCalls, [["readAll"]], "no host write when nothing to restore");
  assert.equal(hostSettings.localeOverride, null);
  assert.deepEqual(fixture.writes, [[fixture.managedKey, null]], "only the managed record is removed");
  assert.deepEqual(fixture.reloads, []);
});

test("force Chinese locale leaves everything alone while it is switched off", async () => {
  const fixture = installForceChinese(forceChineseContext({ enabled: false }));
  const { context } = fixture;
  assert.equal(context.navigator.language, "en-US");
  assert.deepEqual(context.navigator.languages, ["en-US"]);
  await fixture.settled();
  assert.deepEqual(fixture.calls, [], "no native read or write without a managed marker");
  assert.deepEqual(fixture.writes, []);
});

test("force Chinese locale retries while the Codex state API is still unavailable", async () => {
  // 注入早于 App asset 就绪时，state API 的头几次调用必然失败；重试要把它救回来，
  // 否则第一次失败会被永久缓存的 promise 记住，语言包再也打不上。
  const fixture = installForceChinese(forceChineseContext({ enabled: true, failFirst: 3 }));
  await fixture.settled();
  await fixture.settled();
  const methods = fixture.calls.map(call => call.method);
  assert.deepEqual(methods, ["get-setting", "get-setting", "get-setting", "get-setting", "set-setting"],
    "three failed reads are retried before the write lands");
  assert.equal(fixture.current(), "zh-CN");
  assert.deepEqual(fixture.reloads, ["reload"]);
});

test("force Chinese locale writes through Codex host services when the state API is gone (#2755)", async () => {
  // Codex 26.10+ 已没有 get-setting / set-setting，设置只能经宿主服务 settings.write 写入；
  // 只走 state API 时 localeOverride 永远写不进去，也不会刷新，界面一直是英文。
  const hostSettings = {};
  const fixture = installForceChinese(forceChineseContext({ enabled: true, hostSettings }));
  await fixture.settled();
  await fixture.settled();
  assert.deepEqual(fixture.calls, [], "the retired state API is not needed");
  assert.deepEqual(fixture.hostCalls, [["readAll"], ["write", "localeOverride", "zh-CN"]]);
  assert.equal(hostSettings.localeOverride, "zh-CN");
  assert.equal(fixture.local.get(fixture.managedKey),
    JSON.stringify({ appliedLocale: "zh-CN", previousValue: null }),
    "an unset localeOverride is remembered as null so switching off clears it again");
  assert.deepEqual(fixture.reloads, ["reload"], "the page reloads once so the locale takes effect");

  // 已经是 zh-CN 时不再写入、不再刷新。
  const again = installForceChinese(forceChineseContext({ enabled: true, hostSettings }));
  await again.settled();
  await again.settled();
  assert.deepEqual(again.hostCalls, [["readAll"]]);
  assert.deepEqual(again.reloads, []);
});

test("switching force Chinese off restores the previous locale through host services", async () => {
  const hostSettings = { localeOverride: "zh-CN" };
  const fixture = installForceChinese(forceChineseContext({
    enabled: false,
    hostSettings,
    managed: { appliedLocale: "zh-CN", previousValue: "ja-JP" },
  }));
  await fixture.settled();
  await fixture.settled();
  assert.deepEqual(fixture.hostCalls, [["readAll"], ["write", "localeOverride", "ja-JP"]]);
  assert.equal(hostSettings.localeOverride, "ja-JP");
  assert.equal(fixture.local.has(fixture.managedKey), false);
  assert.deepEqual(fixture.reloads, ["reload"]);
});

test("force Chinese locale handles legacy managed record and late Statsig patch reload (#3514 / #3523)", async () => {
  // 1. 旧版 managed 记录使用 `applied` 键名，关闭强制中文时仍能正确恢复原语言并清理晚重载标记。
  const legacyHost = { localeOverride: "zh-CN" };
  const legacyFixture = installForceChinese(forceChineseContext({
    enabled: false,
    hostSettings: legacyHost,
    managed: { applied: "zh-CN", previousValue: "en-US" },
    sessionSeed: [["codexPlus.forceChineseLocale.latePatchReload.v1", JSON.stringify("zh-CN")]],
  }));
  await legacyFixture.settled();
  await legacyFixture.settled();
  assert.equal(legacyHost.localeOverride, "en-US");
  assert.equal(legacyFixture.local.has(legacyFixture.managedKey), false);
  assert.equal(legacyFixture.session.has("codexPlus.forceChineseLocale.latePatchReload.v1"), false);
  assert.deepEqual(legacyFixture.reloads, ["reload"]);

  // 2. Statsig 已在补丁前初始化且 enable_i18n 为 false，但 localeOverride 已是 zh-CN：受控重载一次。
  const lateHost = { localeOverride: "zh-CN" };
  const lateClient = {
    getLayer: (name) => ({
      __value: { enable_i18n: false },
      get: (key, fallback) => (name === "72216192" && key === "enable_i18n" ? false : fallback),
    }),
    getDynamicConfig: () => ({ value: {}, get: (_k, fb) => fb }),
  };
  const lateFixture = installForceChinese(forceChineseContext({
    enabled: true,
    hostSettings: lateHost,
    statsig: { firstInstance: lateClient },
  }));
  await lateFixture.settled();
  await lateFixture.settled();
  assert.deepEqual(lateFixture.reloads, ["reload"]);
  assert.equal(
    lateFixture.session.get("codexPlus.forceChineseLocale.latePatchReload.v1"),
    JSON.stringify("zh-CN"),
  );

  // 同会话带着晚重载标记再次遇到未生效状态时，不再循环重载。
  const guardedFixture = installForceChinese(forceChineseContext({
    enabled: true,
    hostSettings: lateHost,
    statsig: {
      firstInstance: {
        getLayer: () => ({ __value: { enable_i18n: false }, get: (_k, fb) => fb }),
        getDynamicConfig: () => ({ value: {}, get: (_k, fb) => fb }),
      },
    },
    sessionSeed: [["codexPlus.forceChineseLocale.latePatchReload.v1", JSON.stringify("zh-CN")]],
  }));
  await guardedFixture.settled();
  await guardedFixture.settled();
  assert.deepEqual(guardedFixture.reloads, []);

  // 3. 若补丁安装前 enable_i18n 已为 true 且页面已正常渲染中文（非英文首帧），不触发重载并清理晚重载标记。
  const alreadyOnFixture = installForceChinese(forceChineseContext({
    enabled: true,
    hostSettings: { localeOverride: "zh-CN" },
    bodyText: "跳转到内容 新聊天 项目 最近 我们要构建什么？",
    statsig: {
      firstInstance: {
        getLayer: () => ({ __value: { enable_i18n: true }, get: (k, fb) => (k === "enable_i18n" ? true : fb) }),
        getDynamicConfig: () => ({ value: {}, get: (_k, fb) => fb }),
      },
    },
    sessionSeed: [["codexPlus.forceChineseLocale.latePatchReload.v1", JSON.stringify("zh-CN")]],
  }));
  await alreadyOnFixture.settled();
  await alreadyOnFixture.settled();
  assert.deepEqual(alreadyOnFixture.reloads, []);
  assert.equal(alreadyOnFixture.session.has("codexPlus.forceChineseLocale.latePatchReload.v1"), false);

  // 4. 若 Statsig 在首帧后自行把 enable_i18n 翻成 true，但页面仍卡在英文首帧，同样受控重载一次。
  const stuckEnglishFixture = installForceChinese(forceChineseContext({
    enabled: true,
    hostSettings: { localeOverride: "zh-CN" },
    bodyText: "Skip to content New chat Projects Recents What should we build?",
    statsig: {
      firstInstance: {
        getLayer: () => ({ __value: { enable_i18n: true }, get: (k, fb) => (k === "enable_i18n" ? true : fb) }),
        getDynamicConfig: () => ({ value: {}, get: (_k, fb) => fb }),
      },
    },
  }));
  await stuckEnglishFixture.settled();
  await stuckEnglishFixture.settled();
  assert.deepEqual(stuckEnglishFixture.reloads, ["reload"]);
  assert.equal(
    stuckEnglishFixture.session.get("codexPlus.forceChineseLocale.latePatchReload.v1"),
    JSON.stringify("zh-CN"),
  );
});

test("avatar overlay layout survives document_start when documentElement is null (#3514 / #3523)", () => {
  const shard = readFileSync(`${__dirname}/renderer-inject/98-avatar-overlay-layout.js`, "utf8");
  const listeners = [];
  const attrs = new Map();
  const appended = [];
  const doc = {
    documentElement: null,
    head: null,
    getElementById: () => null,
    createElement: () => ({ id: "", dataset: {}, textContent: "" }),
    addEventListener: (name, fn) => listeners.push([name, fn]),
  };
  const ctx = vm.createContext({
    document: doc,
    globalThis: {},
    codexPlusSettings: () => ({ activityOverlayRight: true }),
  });
  // Page.addScriptToEvaluateOnNewDocument 触发时 documentElement / head 均为 null，不能抛 TypeError 中断后续启动项。
  assert.doesNotThrow(() => vm.runInContext(shard, ctx));
  assert.equal(listeners.length, 1);
  assert.equal(listeners[0][0], "DOMContentLoaded");

  doc.documentElement = {
    toggleAttribute: (k, v) => attrs.set(`toggle:${k}`, v),
    setAttribute: (k, v) => attrs.set(k, v),
    appendChild: (node) => appended.push(node),
  };
  doc.head = { appendChild: (node) => appended.push(node) };
  listeners[0][1]();
  assert.equal(attrs.get("data-codex-plus-activity-overlay-right"), "true");
  assert.equal(appended.length, 1);
});

test("retired fast startup flags cannot change native fetch or Statsig initialization", () => {
  const prelude = readFileSync(`${__dirname}/renderer-inject/00-prelude.js`, "utf8");
  const end = prelude.indexOf("  const helperBase =");
  assert.ok(end > 0);
  const fetch = async () => "native response";
  const initializeAsync = async () => "native initialization";
  const unexpectedCalls = [];
  const client = {
    initializeAsync,
    loadingStatus: "Loading",
    $emt: (...args) => unexpectedCalls.push(args),
  };
  const window = {
    __CODEX_PLUS_FAST_STARTUP__: { enabled: true, statsigTimeoutMs: 100 },
    __STATSIG__: { firstInstance: client },
    fetch,
    setTimeout: (...args) => unexpectedCalls.push(args),
    setInterval: (...args) => unexpectedCalls.push(args),
  };
  vm.runInNewContext(`${prelude.slice(0, end)}\n})();`, {
    window,
    navigator: { userAgent: "test" },
    process: { versions: { node: "fixture" } },
  });
  assert.equal(window.fetch, fetch);
  assert.equal(client.initializeAsync, initializeAsync);
  assert.equal(client.loadingStatus, "Loading");
  assert.deepEqual(unexpectedCalls, []);
  assert.doesNotMatch(source, /installCodexPlusFastStartup|__CODEX_PLUS_FAST_STARTUP__|__codexPlusFastStartup|statsigTimeoutMs/);
  // 模型白名单仍依赖原生 Statsig 动态配置，与已撤下的启动超时无关。
  assert.match(source, /function patchStatsigModelDynamicConfig\(/);
  assert.match(source, /function patchStatsigModelWhitelist\(/);
  assert.match(source, /patchStatsigModelWhitelist\(\);/);
});

// hostSettings 模拟 Codex 26.10+：设置只能经 app-shared 导出的宿主服务读写，state API 已不存在。
function forceChineseContext({ enabled = true, locale = "zh-CN", managed = null, current = "en-US", failFirst = 0, hostSettings = null, statsig = null, sessionSeed = [], bodyText = "", navigatorLanguage = "en-US" } = {}) {
  const managedKey = "codexPlus.forceChineseLocale.managed.v1";
  const local = new Map(managed ? [[managedKey, JSON.stringify(managed)]] : []);
  const session = new Map(sessionSeed);
  const calls = [];
  const hostCalls = [];
  const writes = [];
  const reloads = [];
  const host = hostSettings && {
    applicationState: {},
    settings: {
      readAll: async () => {
        hostCalls.push(["readAll"]);
        return { values: { ...hostSettings } };
      },
      write: async (key, value) => {
        hostCalls.push(["write", key, value]);
        hostSettings[key] = value;
      },
    },
  };
  const context = vm.createContext({
    document: { body: { innerText: bodyText } },
    window: {
      __CODEX_PLUS_FORCE_CHINESE_LOCALE__: { enabled, locale },
      ...(statsig ? { __STATSIG__: statsig } : {}),
      localStorage: {
        getItem: (key) => local.get(key) ?? null,
        setItem: (key, value) => { writes.push([key, value]); local.set(key, value); },
        removeItem: (key) => { writes.push([key, null]); local.delete(key); },
      },
      sessionStorage: {
        getItem: (key) => session.get(key) ?? null,
        setItem: (key, value) => session.set(key, value),
        removeItem: (key) => session.delete(key),
      },
      location: { reload: () => reloads.push("reload") },
      setInterval: () => 0,
      clearInterval: () => {},
      // 重试退避靠 window.setTimeout：夹具里立刻回调，否则用例会一直等真实计时。
      setTimeout: (callback) => { callback(); return 0; },
      clearTimeout: () => {},
    },
    navigator: { userAgent: "test", language: navigatorLanguage, languages: [navigatorLanguage] },
    loadCodexAppModule: async (assetPrefix) => {
      // 宿主服务对象挂在压缩后的导出名上（实际产物里是活绑定）。
      if (host && assetPrefix === "app-shared-") return { Qot: host, tst: () => {} };
      throw Error(`未找到 Codex App asset: ${assetPrefix}`);
    },
    codexStateCall: async (method, { params }) => {
      if (host) throw Error("Codex 状态 API 不可用 (app-shared-: state export unavailable)");
      calls.push({ method, params });
      // failFirst 用来模拟注入早于 asset 就绪：state API 头几次调用必然失败。
      if (calls.length <= failFirst) throw Error("Codex 状态 API 不可用 (test)");
      if (method === "get-setting") return { value: current };
      assert.equal(method, "set-setting");
      assert.equal(params.key, "localeOverride");
      current = params.value;
      return null;
    },
  });
  return {
    context, calls, hostCalls, writes, reloads, local, session, managedKey,
    current: () => current,
    // 安装函数里同步读设置是 fire-and-forget，等微任务清空后再断言。
    settled: () => new Promise((resolve) => setImmediate(resolve)),
  };
}

