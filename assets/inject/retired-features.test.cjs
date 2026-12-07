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
  assert.equal(fixture.context.window.__codexPlusForceChineseLocaleInstalled, "2:on:zh-CN");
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

test("force Chinese locale reads the legacy managed record written by older builds (#3523)", async () => {
  // 旧版写的是 {applied, previousValue}；只认 appliedLocale 时读出来是「别人的记录」：
  // 关开关既不还原 localeOverride，也不清受管记录，界面一直英文。
  const hostSettings = { localeOverride: "zh-CN" };
  const fixture = installForceChinese(forceChineseContext({
    enabled: false,
    hostSettings,
    managed: { applied: "zh-CN", previousValue: "ja-JP" },
  }));
  await fixture.settled();
  await fixture.settled();
  assert.deepEqual(fixture.hostCalls, [["readAll"], ["write", "localeOverride", "ja-JP"]]);
  assert.equal(hostSettings.localeOverride, "ja-JP");
  assert.equal(fixture.local.has(fixture.managedKey), false);
  assert.deepEqual(fixture.reloads, ["reload"]);
});

test("force Chinese locale reloads once when the i18n gate was patched after first render (#3514)", async () => {
  // Codex 26.1201 把 enable_i18n 按 layer 引用 memo 缓存；首帧读到 false 后不再重算，
  // 补丁晚于首帧时只能重载一次。同一页面会话里不重复刷新，避免刷新循环。
  const hostSettings = { localeOverride: "zh-CN" };
  const fixture = installForceChinese(forceChineseContext({
    enabled: true,
    hostSettings,
    rendered: true,
  }));
  await fixture.settled();
  await fixture.settled();
  assert.deepEqual(fixture.hostCalls, [["readAll"]], "localeOverride 已经是 zh-CN，不重复写");
  assert.deepEqual(fixture.reloads, ["reload"], "补丁晚于首帧时重载一次");

  const again = installForceChinese(forceChineseContext({
    enabled: true,
    hostSettings,
    rendered: true,
    sessionSeed: fixture.session,
  }));
  await again.settled();
  await again.settled();
  assert.deepEqual(again.reloads, [], "同一页面会话只重载一次");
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
function forceChineseContext({ enabled = true, managed = null, current = "en-US", failFirst = 0, hostSettings = null, rendered = false, sessionSeed = null } = {}) {
  const managedKey = "codexPlus.forceChineseLocale.managed.v1";
  const local = new Map(managed ? [[managedKey, JSON.stringify(managed)]] : []);
  const session = sessionSeed ? new Map(sessionSeed) : new Map();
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
    window: {
      __CODEX_PLUS_FORCE_CHINESE_LOCALE__: { enabled, locale: "zh-CN" },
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
    navigator: { userAgent: "test", language: "en-US", languages: ["en-US"] },
    document: { readyState: rendered ? "complete" : "loading" },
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

