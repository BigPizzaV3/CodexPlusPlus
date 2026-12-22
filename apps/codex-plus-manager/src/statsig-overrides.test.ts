import assert from "node:assert/strict";
import { it } from "node:test";
import { readFile } from "node:fs/promises";

/**
 * 「Statsig 界面增强」。
 *
 * 这层只覆盖纯客户端的远程开关：升级推销、网络/流式超时、记忆开关、消息队列、时间线、侧聊 attach。
 * 这里钉死五条约束：
 *   1. 开关关着（或后端设置没读到）时原样透传，不做任何覆盖；
 *   2. 只覆盖配置里列出的闸门 / 实验 / 层 / 动态配置，其余保持远端值；
 *   3. 对象型配置只合并列出的键，其余键原样保留；
 *   4. getFeatureGate 是 memoized 的共享对象，覆盖时不能就地改；
 *   5. 设置项、内置拓展与页面清单三处登记一致；
 *   6. 逐项覆盖（codexAppStatsigGateOverrides）叠加在默认闸门上，从后端设置实时读；
 *   7. 记录模式在总开关关着时也只记不改，原值读取绕过覆盖；
 *   8. 接管后与覆盖变化时补派发 values_updated（让 Codex 把执行配置重新发布给主进程），没变不派发。
 */

const SHARD_URL = new URL("../../../assets/inject/renderer-inject/34-statsig-overrides.js", import.meta.url);

type ValueObject = {
  name: string;
  value: Record<string, unknown>;
  __value?: Record<string, unknown>;
  __evaluation?: Record<string, unknown>;
  get(key: string, fallback?: unknown): unknown;
};

type GateObject = {
  name: string;
  value: boolean;
  details: { reason: string };
  ruleID: string;
  __evaluation: { value: boolean };
};

function valueObject(name: string, value: Record<string, unknown>, extra: Partial<ValueObject> = {}): ValueObject {
  return {
    name,
    value: { ...value },
    get(key, fallback) {
      return key in this.value ? this.value[key] : fallback;
    },
    ...extra,
  };
}

function fakeClient(
  gates: Record<string, boolean> = {},
  configs: Record<string, Record<string, unknown>> = {},
  experiments: Record<string, Record<string, unknown>> = {},
  layers: Record<string, Record<string, unknown>> = {},
  options: { accountId?: string | null } = {},
) {
  const gateObjects = new Map<string, GateObject>();
  for (const [name, value] of Object.entries(gates)) {
    gateObjects.set(name, { name, value, details: { reason: "Network" }, ruleID: "rule", __evaluation: { value } });
  }
  const configObjects = new Map<string, ValueObject>();
  for (const [name, value] of Object.entries(configs)) configObjects.set(name, valueObject(name, value));
  const experimentObjects = new Map<string, ValueObject>();
  for (const [name, value] of Object.entries(experiments)) {
    experimentObjects.set(name, valueObject(name, value, {
      __evaluation: { value, is_user_in_experiment: false, is_experiment_active: false },
    }));
  }
  const layerObjects = new Map<string, ValueObject>();
  for (const [name, value] of Object.entries(layers)) {
    layerObjects.set(name, {
      name,
      value: undefined as unknown as Record<string, unknown>,
      __value: { ...value },
      get(key, fallback) {
        const source = this.__value ?? {};
        return key in source ? source[key] : fallback;
      },
    });
  }

  const gateCalls: string[] = [];
  const emitted: Array<{ name: string; status: string; values: unknown }> = [];
  const client = {
    gateCalls,
    emitted,
    loadingStatus: "Ready",
    _memoCache: { stale: true } as Record<string, unknown>,
    $emt(event: { name: string; status: string; values: unknown }) {
      emitted.push(event);
    },
    getContext() {
      return {
        values: { source: "network" },
        ...(options.accountId
          ? { user: { customIDs: { account_id: options.accountId } } }
          : {}),
      };
    },
    getFeatureGate(name: string) {
      gateCalls.push(name);
      return gateObjects.get(name) ?? { name, value: false, details: { reason: "Unrecognized" }, ruleID: "", __evaluation: { value: false } };
    },
    checkGate(name: string) {
      return this.getFeatureGate(name).value;
    },
    getDynamicConfig(name: string) {
      const existing = configObjects.get(name);
      if (existing) return existing;
      const created = valueObject(name, {});
      configObjects.set(name, created);
      return created;
    },
    getExperiment(name: string) {
      const existing = experimentObjects.get(name);
      if (existing) return existing;
      const created = valueObject(name, {}, { __evaluation: { value: {}, is_user_in_experiment: false, is_experiment_active: false } });
      experimentObjects.set(name, created);
      return created;
    },
    getLayer(name: string) {
      const existing = layerObjects.get(name);
      if (existing) return existing;
      const created: ValueObject = {
        name,
        value: undefined as unknown as Record<string, unknown>,
        __value: {},
        get(key, fallback) {
          const source = this.__value ?? {};
          return key in source ? source[key] : fallback;
        },
      };
      layerObjects.set(name, created);
      return created;
    },
    gate(name: string) {
      return gateObjects.get(name);
    },
    config(name: string) {
      return configObjects.get(name);
    },
    experiment(name: string) {
      return experimentObjects.get(name);
    },
    layer(name: string) {
      return layerObjects.get(name);
    },
  };
  return client;
}

function overridesConfig(enabled: boolean) {
  return {
    enabled,
    gates: { "1174206456": true, "2120612410": true },
    experiments: { "3359351081": { enabled: true } },
    layers: { "1574672957": { desktop_context_section: "x" } },
    dynamicConfigs: {
      "3165814200": { MIN_RETRY_INTERVAL: 400, MAX_RETRY_COUNT: 15 },
      "3608673692": { sse_initial_open_timeout_ms: 90000 },
      "2808262316": { enabled: true },
    },
  };
}

async function runtime(
  client: ReturnType<typeof fakeClient>,
  settings: {
    loaded: boolean;
    enabled: boolean;
    configEnabled?: boolean;
    gateOverrides?: Record<string, unknown>;
    recording?: boolean;
    enhancementsEnabled?: boolean;
    chatgptCompatEnabled?: boolean;
    ultraSliderEnabled?: boolean;
    readPersistedAtoms?: () => Promise<Record<string, unknown>>;
    localStorage?: {
      getItem(key: string): string | null;
      setItem(key: string, value: string): void;
      removeItem(key: string): void;
    };
    sessionStorage?: {
      getItem(key: string): string | null;
      setItem(key: string, value: string): void;
      removeItem(key: string): void;
    };
  },
) {
  const source = await readFile(SHARD_URL, "utf8");
  const window: Record<string, unknown> = {
    __STATSIG__: { firstInstance: client, instance: () => client, instances: { a: client } },
    __CODEX_PLUS_STATSIG_OVERRIDES__: overridesConfig(settings.configEnabled ?? settings.enabled),
  };
  if (settings.recording !== undefined) {
    window.__codexPlusStatsigRecording = settings.recording === true;
  }
  if (settings.ultraSliderEnabled !== undefined) {
    window.__codexPlusStatsigUltraSliderEnabled = settings.ultraSliderEnabled === true;
  }
  if (settings.localStorage) {
    window.localStorage = settings.localStorage;
  }
  if (settings.sessionStorage) {
    window.sessionStorage = settings.sessionStorage;
  }
  const backend: {
    codexAppStatsigGateOverrides?: Record<string, unknown>;
    enhancementsEnabled?: boolean;
    chatgptCompatEnabled?: boolean;
  } = {
    codexAppStatsigGateOverrides: settings.gateOverrides,
    enhancementsEnabled: settings.enhancementsEnabled ?? true,
    chatgptCompatEnabled: settings.chatgptCompatEnabled === true,
  };
  const api = new Function(
    "window",
    "codexPlusBackendSettingsLoaded",
    "codexPlusSettings",
    "codexPlusBackendSettings",
    "codexPlusFeatureLabReadPersistedAtoms",
    `${source}\nreturn {
      tick: codexPlusStatsigOverridesTick,
      extension: codexPlusStatsigOverridesExtension,
      effective: codexPlusStatsigEffectiveGates,
      gates: codexPlusStatsigGateOverrides,
      activeGates: typeof codexPlusStatsigActiveGateOverrides === "function" ? codexPlusStatsigActiveGateOverrides : null,
      user: codexPlusStatsigUserGateOverrides,
      native: codexPlusStatsigNativeGateValue,
      recording: codexPlusStatsigRecording,
      setRecording: typeof codexPlusStatsigSetRecording === "function" ? codexPlusStatsigSetRecording : null,
      ultraSlider: typeof codexPlusStatsigUltraSliderEnabled === "function" ? codexPlusStatsigUltraSliderEnabled : null,
      setUltraSlider: typeof codexPlusStatsigSetUltraSliderEnabled === "function" ? codexPlusStatsigSetUltraSliderEnabled : null,
      syncUltraSliderFromHost: typeof codexPlusStatsigSyncUltraSliderFromHost === "function" ? codexPlusStatsigSyncUltraSliderFromHost : null,
    };`,
  )(
    window,
    settings.loaded,
    () => ({ statsigOverrides: settings.enabled }),
    backend,
    settings.readPersistedAtoms,
  ) as {
    tick(): void;
    extension(ctx: {
      setInterval(fn: () => void, ms: number): void;
      setTimeout?(fn: () => void, ms: number): unknown;
      effect?(fn: () => (() => void) | void): void;
      on?(event: string, fn: (...args: unknown[]) => void): void;
    }): void;
    effective(defaults: Record<string, boolean>, user: Record<string, string>): Record<string, boolean>;
    gates(): Record<string, boolean>;
    activeGates: (() => Record<string, boolean>) | null;
    user(): Record<string, string>;
    native(name: string): boolean | null;
    recording(): boolean;
    setRecording: ((next: boolean) => boolean) | null;
    ultraSlider: (() => boolean) | null;
    setUltraSlider: ((next: boolean, options?: { notify?: boolean }) => boolean) | null;
    syncUltraSliderFromHost: (() => Promise<boolean>) | null;
  };
  return { ...api, window, settings, backend };
}

it("开关打开时强制列出的闸门，checkGate 与 getFeatureGate 都能读到", async () => {
  const client = fakeClient({ "1174206456": false, "2120612410": false, "999": false });
  const app = await runtime(client, { loaded: true, enabled: true });
  app.tick();
  assert.equal(client.checkGate("1174206456"), true, "checkGate 覆盖为 true");
  assert.equal(client.getFeatureGate("1174206456").value, true, "getFeatureGate 覆盖为 true");
  assert.equal(client.getFeatureGate("2120612410").value, true, "消息队列闸门");
  assert.equal(client.checkGate("999"), false, "未列出的闸门原样透传");
  assert.equal(client.getFeatureGate("999").value, false);
});

it("覆盖 getFeatureGate 时不就地改 memoized 的共享对象", async () => {
  const client = fakeClient({ "1174206456": false });
  const app = await runtime(client, { loaded: true, enabled: true });
  app.tick();
  client.getFeatureGate("1174206456");
  assert.equal(client.gate("1174206456")!.value, false, "SDK 缓存的对象保持远端值");
});

it("开关关着或后端设置没读到时完全透传", async () => {
  for (const settings of [
    { loaded: true, enabled: false },
    { loaded: false, enabled: true },
    { loaded: true, enabled: true, configEnabled: false },
  ]) {
    const client = fakeClient({ "1174206456": false }, {}, { "3359351081": { enabled: false } }, { "1574672957": { desktop_context_section: "远端" } });
    const app = await runtime(client, settings);
    app.tick();
    assert.equal(client.checkGate("1174206456"), false, JSON.stringify(settings));
    assert.equal(client.getFeatureGate("1174206456").value, false, JSON.stringify(settings));
    assert.equal(client.getExperiment("3359351081").get("enabled", false), false, JSON.stringify(settings));
    assert.equal(client.getLayer("1574672957").get("desktop_context_section"), "远端", JSON.stringify(settings));
  }
});

it("实验只合并列出的键，并让 __evaluation 认为实验生效", async () => {
  const client = fakeClient({}, {}, { "3359351081": { enabled: false, other: 7 } });
  const app = await runtime(client, { loaded: true, enabled: true });
  app.tick();
  const experiment = client.experiment("3359351081")!;
  assert.equal(experiment.get("enabled", false), true, "覆盖值生效");
  assert.equal(experiment.get("other"), 7, "未列出的键保留");
  assert.equal(experiment.value.enabled, true);
  assert.equal(experiment.__evaluation!.is_user_in_experiment, true);
});

it("Layer 合并到 __value 与 get()", async () => {
  const client = fakeClient({}, {}, {}, { "1574672957": { desktop_context_section: "远端", keep: 1 } });
  const app = await runtime(client, { loaded: true, enabled: true });
  app.tick();
  const layer = client.layer("1574672957")!;
  assert.equal(layer.get("desktop_context_section"), "x");
  assert.equal(layer.get("keep"), 1);
  assert.equal(layer.__value!.desktop_context_section, "x");
});

it("动态配置只合并列出的键，其余键原样保留", async () => {
  const client = fakeClient({}, { "3165814200": { MIN_RETRY_INTERVAL: 300, MAX_RETRY_INTERVAL: 5000, RETRY_FACTOR: 1.5, MAX_RETRY_COUNT: 12 } });
  const app = await runtime(client, { loaded: true, enabled: true });
  app.tick();
  const config = client.config("3165814200")!;
  assert.equal(config.get("MIN_RETRY_INTERVAL"), 400, "覆盖值生效");
  assert.equal(config.get("RETRY_FACTOR"), 1.5, "未列出的键保留");
  assert.equal(config.get("MAX_RETRY_COUNT"), 15);
});

it("重复 tick 不会重复包装", async () => {
  const client = fakeClient({ "1174206456": false });
  const app = await runtime(client, { loaded: true, enabled: true });
  app.tick();
  const patchedGate = client.checkGate;
  const patchedFeatureGate = client.getFeatureGate;
  const patchedExperiment = client.getExperiment;
  const patchedLayer = client.getLayer;
  app.tick();
  assert.equal(client.checkGate, patchedGate, "checkGate 只包一层");
  assert.equal(client.getFeatureGate, patchedFeatureGate, "getFeatureGate 只包一层");
  assert.equal(client.getExperiment, patchedExperiment, "getExperiment 只包一层");
  assert.equal(client.getLayer, patchedLayer, "getLayer 只包一层");
  assert.equal(client.checkGate("1174206456"), true);
});

it("扩展按低频复查等待 Statsig / 后端设置就绪", async () => {
  const client = fakeClient({ "1174206456": false });
  const app = await runtime(client, { loaded: true, enabled: true });
  const intervals: number[] = [];
  app.extension({ setInterval: (_fn, ms) => intervals.push(ms) });
  assert.deepEqual(intervals, [3000]);
});

it("设置项、内置拓展和页面清单三处登记一致", async () => {
  const read = (path: string) => readFile(new URL(path, import.meta.url), "utf8");
  const registry = JSON.parse(
    await read("../../../crates/codex-plus-core/assets/enhancement-settings.json"),
  ) as { items: Array<{ key: string; builtin?: string }> };
  const item = registry.items.find((entry) => entry.key === "codexAppStatsigOverrides");
  assert.ok(item, "清单里应有 codexAppStatsigOverrides");
  assert.equal(item.builtin, "statsig-overrides");

  const page = await read("../../../assets/inject/renderer-inject/96-builtin-extensions.js");
  assert.match(page, /id: "statsig-overrides"/);

  const style = await read("../../../assets/inject/renderer-inject/10-style.js");
  assert.match(style, /statsigOverrides: "codexAppStatsigOverrides"/);
  assert.match(style, /statsigOverrides: "statsig-overrides"/);
});

it("逐项覆盖叠加在默认闸门上：on 强开、off 强关、native 取消默认覆盖", async () => {
  const client = fakeClient({ "1174206456": false, "2120612410": false, "983842163": false, "623263923": true });
  const app = await runtime(client, {
    loaded: true,
    enabled: true,
    gateOverrides: { "983842163": "on", "623263923": "off", "2120612410": "native", "bad.key": "on", "111": "maybe" },
  });
  assert.deepEqual(app.user(), { "983842163": "on", "623263923": "off", "2120612410": "native" }, "非法条目被丢掉");
  app.tick();
  assert.equal(client.checkGate("983842163"), true, "on：不在默认表里也能强开");
  assert.equal(client.getFeatureGate("623263923").value, false, "off：强关");
  assert.equal(client.checkGate("2120612410"), false, "native：取消默认强开，回到远端值");
  assert.equal(client.checkGate("1174206456"), true, "没设过的默认项照旧强开");
});

it("合并函数不改入参，未知选择不起作用", async () => {
  const app = await runtime(fakeClient(), { loaded: true, enabled: true });
  const defaults = { "1": true, "2": true };
  const merged = app.effective(defaults, { "2": "native", "3": "off", "4": "weird" });
  assert.deepEqual(merged, { "1": true, "3": false });
  assert.deepEqual(defaults, { "1": true, "2": true });
});

it("总开关关着时逐项覆盖也不生效", async () => {
  const client = fakeClient({ "983842163": false });
  const app = await runtime(client, { loaded: true, enabled: false, gateOverrides: { "983842163": "on" } });
  app.tick();
  assert.equal(client.checkGate("983842163"), false);
});

it("记录模式：总开关关着也接管，只记录原值、不改返回值", async () => {
  const client = fakeClient({ "555": true, "777": false });
  const app = await runtime(client, { loaded: true, enabled: false, recording: true });
  app.tick();
  assert.equal(client.checkGate("555"), true);
  assert.equal(client.getFeatureGate("777").value, false);
  client.checkGate("555");
  const log = app.window.__codexPlusStatsigGateLog as Map<string, { native: boolean | null; count: number }>;
  assert.equal(log.get("555")?.native, true);
  assert.equal(log.get("555")?.count, 2, "checkGate 内部走 getFeatureGate，只记一次");
  assert.equal(log.get("777")?.native, false);
});

it("不在记录模式时不记，也不为了记录去接管客户端", async () => {
  const client = fakeClient({ "555": true });
  const app = await runtime(client, { loaded: true, enabled: false, recording: false });
  app.tick();
  client.checkGate("555");
  const log = app.window.__codexPlusStatsigGateLog as Map<string, unknown>;
  assert.equal(log.size, 0);
  assert.equal((client as Record<string, unknown>).__codexPlusStatsigFeatureGatePatched, undefined);
});

it("读原值绕过覆盖", async () => {
  const client = fakeClient({ "1174206456": false });
  const app = await runtime(client, { loaded: true, enabled: true });
  app.tick();
  assert.equal(client.checkGate("1174206456"), true, "界面读到的是覆盖值");
  assert.equal(app.native("1174206456"), false, "原值仍是远端的 false");
});

it("接管后补派发一次 values_updated，覆盖没变时不再派发", async () => {
  const client = fakeClient({ "1174206456": false });
  const app = await runtime(client, { loaded: true, enabled: true });
  app.tick();
  assert.equal(client.emitted.length, 1, "接管后派发一次");
  assert.deepEqual(client.emitted[0], { name: "values_updated", status: "Ready", values: { source: "network" } });
  assert.deepEqual(client._memoCache, {}, "派发前清 memo");
  app.tick();
  app.tick();
  assert.equal(client.emitted.length, 1, "覆盖没变不重复派发");
});

it("逐项覆盖改了、总开关关了都会再派发；只开记录不派发", async () => {
  const client = fakeClient({ "983842163": false });
  const app = await runtime(client, { loaded: true, enabled: true });
  app.tick();
  assert.equal(client.emitted.length, 1);
  app.backend.codexAppStatsigGateOverrides = { "983842163": "on" };
  app.tick();
  assert.equal(client.emitted.length, 2, "Feature Lab 改了逐项覆盖");
  assert.equal(client.checkGate("983842163"), true);
  app.settings.enabled = false;
  app.tick();
  assert.equal(client.emitted.length, 3, "关掉总开关也通知，回到远端值");
  assert.equal(client.checkGate("983842163"), false);
  app.tick();
  assert.equal(client.emitted.length, 3);

  const recorder = fakeClient({ "555": true });
  const recorded = await runtime(recorder, { loaded: true, enabled: false, recording: true });
  recorded.tick();
  assert.equal(recorder.emitted.length, 0, "只记录、值没变，不打扰 Codex");
});

it("客户端还没就绪时先不派发，就绪后补上", async () => {
  const client = fakeClient({ "1174206456": false });
  client.loadingStatus = "Loading";
  const app = await runtime(client, { loaded: true, enabled: true });
  app.tick();
  assert.equal(client.emitted.length, 0);
  client.loadingStatus = "Ready";
  app.tick();
  assert.equal(client.emitted.length, 1);
});

it("覆盖 getFeatureGate 时保留原对象不变并标记 details.reason 为 LocalOverride (#3885)", async () => {
  const client = fakeClient({});
  const app = await runtime(client, {
    loaded: true,
    enabled: true,
    gateOverrides: { "1186680773": "on" },
  });
  app.tick();
  const overridden = client.getFeatureGate("1186680773");
  assert.equal(overridden.value, true, "1186680773 应覆盖为 true");
  assert.equal(overridden.details.reason, "LocalOverride", "覆盖闸门应标为 LocalOverride 以通过客户端识别判定");
  assert.equal(app.native("1186680773"), false, "远端原值仍保持 false");
});

it("查询记录器通过 sessionStorage 跨页面重载保持开启并能正常关闭 (#3885)", async () => {
  const storage = new Map<string, string>();
  const sessionStorage = {
    getItem(key: string) {
      return storage.has(key) ? storage.get(key)! : null;
    },
    setItem(key: string, value: string) {
      storage.set(key, String(value));
    },
    removeItem(key: string) {
      storage.delete(key);
    },
  };

  const beforeReload = await runtime(fakeClient({ "1186680773": false }), {
    loaded: true,
    enabled: false,
    sessionStorage,
  });
  assert.equal(typeof beforeReload.setRecording, "function", "应提供 codexPlusStatsigSetRecording 持久化记录开关");
  beforeReload.setRecording!(true);
  assert.equal(beforeReload.recording(), true);

  // 模拟 window.location.reload()：全新 window（无 __codexPlusStatsigRecording），保留同一 sessionStorage。
  const reloadedClient = fakeClient({ "1186680773": false });
  const afterReload = await runtime(reloadedClient, {
    loaded: true,
    enabled: false,
    sessionStorage,
  });
  assert.equal(afterReload.recording(), true, "页面重载后记录器应保持开启");
  afterReload.tick();
  assert.equal(reloadedClient.checkGate("1186680773"), false);
  const log = afterReload.window.__codexPlusStatsigGateLog as Map<string, { native: boolean | null; count: number }>;
  assert.equal(log.get("1186680773")?.native, false, "重载后启动阶段查询的 1186680773 应被记录");

  // 停止记录后清理 sessionStorage，下次重载恢复关闭。
  afterReload.setRecording!(false);
  const afterStop = await runtime(fakeClient({ "1186680773": false }), {
    loaded: true,
    enabled: false,
    sessionStorage,
  });
  assert.equal(afterStop.recording(), false, "停止记录后再重载应为关闭");
});

it("总开关关 + 模型滑块 Ultra 档位开：仅覆盖 1186680773 为 true，其余默认覆盖一律不生效 (#3885)", async () => {
  const client = fakeClient(
    { "1186680773": false, "1174206456": false, "2120612410": false, "983842163": false },
    { "3165814200": { MIN_RETRY_INTERVAL: 300, MAX_RETRY_COUNT: 12 } },
    { "3359351081": { enabled: false } },
    { "1574672957": { desktop_context_section: "远端" } },
  );
  const app = await runtime(client, {
    loaded: true,
    enabled: false,
    configEnabled: false,
    gateOverrides: { "983842163": "on", "1186680773": "off" },
    ultraSliderEnabled: true,
  });
  app.tick();
  const ultraGate = client.getFeatureGate("1186680773");
  assert.equal(ultraGate.value, true, "总开关关时，Ultra 滑块设置应使 1186680773 读到 true");
  assert.equal(ultraGate.details.reason, "LocalOverride", "覆盖闸门应标为 LocalOverride");
  assert.equal(client.checkGate("1186680773"), true, "checkGate 也应读到 true");
  assert.equal(app.native("1186680773"), false, "远端原值保持 false");

  // 其它默认闸门、逐项覆盖、动态配置、实验、层一律不得跟着生效
  assert.equal(client.checkGate("1174206456"), false, "默认闸门 1174206456 不得生效");
  assert.equal(client.getFeatureGate("2120612410").value, false, "默认闸门 2120612410 不得生效");
  assert.equal(client.checkGate("983842163"), false, "总开关关时逐项覆盖 983842163 不得生效");
  assert.equal(client.getDynamicConfig("3165814200").get("MAX_RETRY_COUNT"), 12, "动态配置不得生效");
  assert.equal(client.getExperiment("3359351081").get("enabled", false), false, "实验覆盖不得生效");
  assert.equal(client.getLayer("1574672957").get("desktop_context_section"), "远端", "Layer 覆盖不得生效");
  assert.equal(client.emitted.length, 1, "首次生效时补派发一次 values_updated");
  app.tick();
  assert.equal(client.emitted.length, 1, "签名未变不重复派发");
});

it("总开关开时，Statsig 清单对 1186680773 明确选 off/native 优先于 Ultra 滑块设置 (#3885)", async () => {
  const clientOff = fakeClient({ "1186680773": true });
  const appOff = await runtime(clientOff, {
    loaded: true,
    enabled: true,
    gateOverrides: { "1186680773": "off" },
    ultraSliderEnabled: true,
  });
  appOff.tick();
  assert.equal(clientOff.getFeatureGate("1186680773").value, false, "明确选 off 应覆盖为 false");
  assert.equal(clientOff.checkGate("1186680773"), false);

  const clientNative = fakeClient({ "1186680773": false });
  const appNative = await runtime(clientNative, {
    loaded: true,
    enabled: true,
    gateOverrides: { "1186680773": "native" },
    ultraSliderEnabled: true,
  });
  appNative.tick();
  const nativeRes = clientNative.getFeatureGate("1186680773");
  assert.equal(nativeRes.value, false, "明确选 native 应保持远端原值 false");
  assert.equal(nativeRes.details.reason, "Network", "native 不应被标记为 LocalOverride");
  assert.equal(clientNative.checkGate("1186680773"), false);

  // 未显式选择（default）时继承 Ultra 滑块设置 = true
  const clientDefault = fakeClient({ "1186680773": false });
  const appDefault = await runtime(clientDefault, {
    loaded: true,
    enabled: true,
    gateOverrides: {},
    ultraSliderEnabled: true,
  });
  appDefault.tick();
  assert.equal(clientDefault.getFeatureGate("1186680773").value, true, "未显式覆盖时 Ultra 滑块设置生效");
  assert.equal(clientDefault.checkGate("1174206456"), true, "总开关开时其余默认覆盖照常生效");
});

it("拨动 Ultra 滑块设置立即生效与恢复，关闭时派发 values_updated 回到远端值 (#3885)", async () => {
  const storage = new Map<string, string>();
  const localStorage = {
    getItem(key: string) { return storage.has(key) ? storage.get(key)! : null; },
    setItem(key: string, value: string) { storage.set(key, String(value)); },
    removeItem(key: string) { storage.delete(key); },
  };
  const client = fakeClient({ "1186680773": false, "1174206456": false });
  const app = await runtime(client, { loaded: true, enabled: false, localStorage });

  // 初始未开启：不接管、不覆盖、不派发
  app.tick();
  assert.equal(client.checkGate("1186680773"), false);
  assert.equal(client.emitted.length, 0);
  assert.equal((client as Record<string, unknown>).__codexPlusStatsigFeatureGatePatched, undefined);

  // 打开设置：立即接管并派发 values_updated，仅 1186680773 变 true
  assert.equal(typeof app.setUltraSlider, "function", "应暴露 codexPlusStatsigSetUltraSliderEnabled");
  app.setUltraSlider!(true);
  assert.equal(client.getFeatureGate("1186680773").value, true);
  assert.equal(client.checkGate("1174206456"), false);
  assert.equal(client.emitted.length, 1, "开启时立即补派发 values_updated");

  // 关闭设置：立即恢复远端原值并再次派发 values_updated
  app.setUltraSlider!(false);
  assert.equal(client.getFeatureGate("1186680773").value, false, "关闭后应恢复远端原值");
  assert.equal(client.getFeatureGate("1186680773").details.reason, "Network");
  assert.equal(client.emitted.length, 2, "关闭时应再派发一次 values_updated 让 Codex 恢复原值");
  app.tick();
  assert.equal(client.emitted.length, 2, "恢复后不再重复派发");
});

it("启动时已存 true 自动生效，支持 localStorage 早期缓存、真值纠偏、失败静默降级且 tick 不重读宿主 (#3885)", async () => {
  const storage = new Map<string, string>();
  const localStorage = {
    getItem(key: string) { return storage.has(key) ? storage.get(key)! : null; },
    setItem(key: string, value: string) { storage.set(key, String(value)); },
    removeItem(key: string) { storage.delete(key); },
  };

  // 场景 1：升级前已在宿主保存 true，localStorage 无缓存 → 启动异步同步后自动生效，后续 tick 不再读宿主
  let readCalls = 0;
  const client1 = fakeClient({ "1186680773": false, "1174206456": false });
  const app1 = await runtime(client1, {
    loaded: true,
    enabled: false,
    localStorage,
    readPersistedAtoms: async () => {
      readCalls += 1;
      return { "show-ultra-in-model-picker-slider": true };
    },
  });
  const intervalFns: Array<() => void> = [];
  app1.extension({ setInterval: (fn) => { intervalFns.push(fn); } });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(readCalls, 1, "启动时异步读取宿主一次");
  assert.equal(client1.getFeatureGate("1186680773").value, true, "读到 true 后 1186680773 自动生效");
  assert.equal(client1.checkGate("1174206456"), false, "总开关关时其它默认覆盖不得生效");
  assert.equal(client1.emitted.length, 1, "生效后派发一次 values_updated");
  // 多次 3 秒 tick 不能再读宿主
  intervalFns[0]?.();
  intervalFns[0]?.();
  app1.tick();
  assert.equal(readCalls, 1, "3 秒 tick 不得反复读取宿主");

  // 场景 2：下次启动（无内存状态，已有 localStorage 缓存）→ 同步首拍即生效；宿主真值若已改为 false，读到真值后恢复
  const client2 = fakeClient({ "1186680773": false });
  let resolveHost!: (value: Record<string, unknown>) => void;
  const app2 = await runtime(client2, {
    loaded: true,
    enabled: false,
    localStorage,
    readPersistedAtoms: () => new Promise((resolve) => { resolveHost = resolve; }),
  });
  app2.extension({ setInterval: () => {} });
  assert.equal(client2.getFeatureGate("1186680773").value, true, "启动早期凭 localStorage 缓存立即覆盖");
  assert.equal(client2.emitted.length, 1);
  resolveHost({ "show-ultra-in-model-picker-slider": false });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(client2.getFeatureGate("1186680773").value, false, "读到宿主真值 false 后以真值为准并恢复");
  assert.equal(client2.emitted.length, 2, "真值纠偏后再次派发 values_updated");

  // 场景 3：读取失败（抛错 / 拒绝）静默降级，绝不向外抛异常
  const client3 = fakeClient({ "1186680773": false });
  const app3 = await runtime(client3, {
    loaded: true,
    enabled: false,
    readPersistedAtoms: async () => { throw new Error("host unavailable"); },
  });
  assert.doesNotThrow(() => app3.extension({ setInterval: () => {} }));
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(client3.checkGate("1186680773"), false);
});

it("虚拟账号（acc-local）在总开关关着时仍将 1625797156 与 1315865107 覆盖为 false，不启用其它默认覆盖 (#3904)", async () => {
  const client = fakeClient(
    { "1625797156": true, "1315865107": true, "1174206456": false, "2120612410": false },
    { "3165814200": { MAX_RETRY_COUNT: 12 } },
    {},
    {},
    { accountId: "acc-local" },
  );
  const app = await runtime(client, {
    loaded: true,
    enabled: false,
    configEnabled: false,
    chatgptCompatEnabled: true,
  });
  app.tick();

  const cloudWorkGate = client.getFeatureGate("1625797156");
  const localExecGate = client.getFeatureGate("1315865107");
  assert.equal(cloudWorkGate.value, false, "虚拟账号下 1625797156 应覆盖为 false，让 Work 回退本地路径");
  assert.equal(cloudWorkGate.details.reason, "LocalOverride");
  assert.equal(client.checkGate("1625797156"), false);
  assert.equal(localExecGate.value, false, "虚拟账号下 1315865107 应覆盖为 false，停止云端本地执行器注册");
  assert.equal(localExecGate.details.reason, "LocalOverride");
  assert.equal(client.checkGate("1315865107"), false);
  assert.equal(app.native("1625797156"), true, "远端原值保持不变");
  assert.equal(app.native("1315865107"), true, "远端原值保持不变");

  // 总开关关着时，其它默认覆盖不得跟着打开
  assert.equal(client.checkGate("1174206456"), false);
  assert.equal(client.checkGate("2120612410"), false);
  assert.equal(client.getDynamicConfig("3165814200").get("MAX_RETRY_COUNT"), 12);
  assert.equal(client.emitted.length, 1, "首次生效补派发一次 values_updated");
  app.tick();
  assert.equal(client.emitted.length, 1, "覆盖未变不重复派发");

  // 关闭虚拟账号开关后，自动恢复远端值并再次通知
  app.backend.chatgptCompatEnabled = false;
  app.tick();
  assert.equal(client.getFeatureGate("1625797156").value, true);
  assert.equal(client.getFeatureGate("1315865107").value, true);
  assert.equal(client.emitted.length, 2, "关闭虚拟账号后应补派发一次 values_updated");
});

it("真实 ChatGPT 账号与不登录态完全不受虚拟账号 Work 本地守护影响 (#3904)", async () => {
  for (const scenario of [
    { accountId: "acct_real_user_01", chatgptCompatEnabled: false, enabled: false },
    { accountId: "acct_real_user_01", chatgptCompatEnabled: true, enabled: false },
    { accountId: "acct_real_user_01", chatgptCompatEnabled: true, enabled: true },
    { accountId: null, chatgptCompatEnabled: true, enabled: false },
  ]) {
    const client = fakeClient(
      { "1625797156": true, "1315865107": true, "1174206456": false },
      {},
      {},
      {},
      { accountId: scenario.accountId },
    );
    const app = await runtime(client, {
      loaded: true,
      enabled: scenario.enabled,
      chatgptCompatEnabled: scenario.chatgptCompatEnabled,
    });
    app.tick();
    assert.equal(client.getFeatureGate("1625797156").value, true, JSON.stringify(scenario));
    assert.equal(client.checkGate("1625797156"), true, JSON.stringify(scenario));
    assert.equal(client.getFeatureGate("1315865107").value, true, JSON.stringify(scenario));
    assert.equal(client.checkGate("1315865107"), true, JSON.stringify(scenario));
    assert.equal(client.getFeatureGate("1625797156").details.reason, "Network", JSON.stringify(scenario));
    if (!scenario.enabled) {
      assert.equal(client.emitted.length, 0, `非虚拟账号且总开关关着时不派发：${JSON.stringify(scenario)}`);
      assert.equal((client as Record<string, unknown>).__codexPlusStatsigFeatureGatePatched, undefined);
    }
  }
});

it("虚拟账号总开关开着时叠加默认覆盖，且后端 settings/loaded 事件会立即触发接管 (#3904)", async () => {
  const client = fakeClient(
    { "1625797156": true, "1315865107": true, "1174206456": false },
    {},
    {},
    {},
    { accountId: "acc-local" },
  );
  const app = await runtime(client, {
    loaded: true,
    enabled: true,
    chatgptCompatEnabled: false,
  });
  const handlers = new Map<string, Array<(...args: unknown[]) => void>>();
  app.extension({
    setInterval: () => {},
    on: (event, fn) => {
      const list = handlers.get(event) ?? [];
      list.push(fn);
      handlers.set(event, list);
    },
  });
  assert.equal(client.checkGate("1174206456"), true, "总开关开时默认闸门照常生效");
  assert.equal(client.checkGate("1625797156"), true, "未启用虚拟账号前不覆写 1625797156");
  assert.equal(client.emitted.length, 1);

  // 模拟启动异步读回 chatgptCompatEnabled=true 并派发 settings/loaded
  app.backend.chatgptCompatEnabled = true;
  for (const fn of handlers.get("settings/loaded") ?? []) fn({ reason: "startup" });
  assert.equal(client.checkGate("1625797156"), false, "settings/loaded 后应立即覆写 1625797156=false");
  assert.equal(client.checkGate("1315865107"), false, "settings/loaded 后应立即覆写 1315865107=false");
  assert.equal(client.checkGate("1174206456"), true, "其余默认闸门保持开启");
  assert.equal(client.emitted.length, 2, "覆盖集合变化应立即派发 values_updated");
});

it("虚拟账号下查询其它开关不读客户端上下文，避免拖慢高频路径 (#3904)", async () => {
  const client = fakeClient({ "1625797156": true, "555": true }, {}, {}, {}, { accountId: "acc-local" });
  const app = await runtime(client, { loaded: true, enabled: false, configEnabled: false, chatgptCompatEnabled: true });
  app.tick();
  const original = client.getContext;
  let reads = 0;
  client.getContext = () => {
    reads += 1;
    return original.call(client);
  };
  for (let index = 0; index < 50; index += 1) {
    assert.equal(client.checkGate("555"), true);
    assert.equal(client.getFeatureGate("555").value, true);
  }
  assert.equal(reads, 0, "其它开关不应触发身份判断");
  assert.equal(client.checkGate("1625797156"), false);
  assert.ok(reads > 0, "只有受保护的开关才判断身份");
});
