// Feature Lab（96-feature-lab.js）核心逻辑单元测试：
// 1. 0.174 实验开关目录与 26.1201 推送白名单
// 2. Statsig 开关搜索/风险过滤与一键解锁预设合并
// 3. 推理强度 ultra/persistent 编辑与客户端隐藏设置 persisted-atom 读写/重置
// 4. Mini 浮窗状态查询与指令发送
// 5. openai-bundled 内置插件状态汇总
const assert = require("node:assert/strict");
const fs = require("node:fs");
const test = require("node:test");
const vm = require("node:vm");

const shard = fs.readFileSync(require.resolve("./renderer-inject/96-feature-lab.js"), "utf8");

function loadFeatureLab(overrides = {}) {
  const listeners = new Map();
  const sentMessages = [];
  const win = {
    electronBridge: overrides.electronBridge ?? {
      sendMessageFromView: async (msg) => {
        sentMessages.push(msg);
        if (overrides.onHostMessage) overrides.onHostMessage(msg, emitMessage);
      },
    },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type).add(fn);
    },
    removeEventListener(type, fn) {
      listeners.get(type)?.delete(fn);
    },
  };
  function emitMessage(data) {
    for (const fn of [...(listeners.get("message") || [])]) {
      fn({ data });
    }
  }

  const sandbox = {
    window: win,
    document: { getElementById: () => null, createElement: () => ({}), head: { appendChild() {} } },
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
    Promise,
    Map,
    Set,
    Object,
    Array,
    String,
    Number,
    Boolean,
    Error,
    Symbol,
    structuredClone,
    codexHostServices: overrides.codexHostServices,
    getCodexGlobalState: overrides.getCodexGlobalState,
    setCodexGlobalState: overrides.setCodexGlobalState,
  };
  vm.createContext(sandbox);
  vm.runInContext(
    `(function () {\n${shard}\n` +
      `  globalThis.__lab = {\n` +
      `    catalog: codexPlusFeatureLabCatalog,\n` +
      `    pushed: codexPlusFeatureLabPushedByApp,\n` +
      `    hiddenSpecs: codexPlusFeatureLabHiddenSettingSpecs,\n` +
      `    bundledSpecs: codexPlusFeatureLabBundledPluginSpecs,\n` +
      `    presets: codexPlusStatsigLabPresets,\n` +
      `    mergeGateIdsOn: codexPlusFeatureLabMergeGateIdsOn,\n` +
      `    nextReasoningEfforts: codexPlusFeatureLabNextReasoningEfforts,\n` +
      `    indexBundledPlugins: codexPlusFeatureLabIndexBundledPlugins,\n` +
      `    filterCatalog: codexPlusStatsigLabFilterCatalog,\n` +
      `    readPersistedAtoms: codexPlusFeatureLabReadPersistedAtoms,\n` +
      `    writePersistedAtom: codexPlusFeatureLabWritePersistedAtom,\n` +
      `    queryMiniState: codexPlusFeatureLabQueryMiniState,\n` +
      `    sendHostMessage: codexPlusFeatureLabSendHostMessage,\n` +
      `  };\n` +
      `})();`,
    sandbox,
  );
  return { lab: sandbox.__lab, sentMessages, emitMessage };
}

test("0.174 experimental feature catalog and 26.1201 pushed allowlist are populated", () => {
  const { lab } = loadFeatureLab();
  for (const key of [
    "tui_extensions_statusline",
    "code_mode_host",
    "daemon_auto_start",
    "suppress_model_change_announcements",
    "apply_patch_streaming_events",
    "multi_environment_mcp",
    "restored_history_prewarm",
  ]) {
    assert.ok(lab.catalog[key]?.title, `catalog should document ${key}`);
    assert.ok(lab.catalog[key]?.description, `catalog should describe ${key}`);
  }
  for (const pushedKey of [
    "memories",
    "mcp_shared_repl_cwd",
    "writing_blocks",
    "enable_mcp_apps",
    "guardian_approval",
    "unified_exec",
  ]) {
    assert.ok(lab.pushed.has(pushedKey), `pushed allowlist should include ${pushedKey}`);
  }
});

const plain = (value) => JSON.parse(JSON.stringify(value));

test("reasoning effort editor toggles ultra and persistent and keeps at least one effort", () => {
  const { lab } = loadFeatureLab();
  const base = ["low", "medium", "high", "xhigh"];
  const withUltra = plain(lab.nextReasoningEfforts(base, "ultra", true));
  assert.deepEqual(withUltra, ["low", "medium", "high", "xhigh", "ultra"]);
  const withPersistent = plain(lab.nextReasoningEfforts(withUltra, "persistent", true));
  assert.deepEqual(withPersistent, ["low", "medium", "high", "xhigh", "ultra", "persistent"]);
  const withoutLow = plain(lab.nextReasoningEfforts(withPersistent, "low", false));
  assert.deepEqual(withoutLow, ["medium", "high", "xhigh", "ultra", "persistent"]);
  // 最后一个档位不能被清空
  const single = plain(lab.nextReasoningEfforts(["ultra"], "ultra", false));
  assert.deepEqual(single, ["ultra"]);
});

test("Statsig preset merge and catalog filter keep valid numeric IDs only", () => {
  const { lab } = loadFeatureLab();
  const merged = lab.mergeGateIdsOn(
    { "1174206456": "native", "bad-key": "on" },
    lab.presets.bundled.gates,
  );
  assert.equal(merged["1174206456"], "native");
  assert.equal(merged["bad-key"], undefined);
  assert.equal(merged["2791276931"], "on");
  assert.equal(merged["3488289778"], "on");

  const filtered = lab.filterCatalog(
    [
      { id: "2631421850", title: "长会话话题导航轨", description: "rail", risk: "low" },
      { id: "623263923", title: "模型提供商", description: "provider", risk: "high" },
    ],
    "话题",
    "low",
  );
  assert.equal(filtered.length, 1);
  assert.equal(filtered[0].id, "2631421850");
});

test("persisted-atom read uses host sync message, falls back to global state, and writes/resets via bridge", async () => {
  const { lab, sentMessages } = loadFeatureLab({
    onHostMessage(msg, emit) {
      if (msg.type === "persisted-atom-sync-request") {
        emit({ type: "persisted-atom-sync", state: { "toys-audio-visualizer-enabled": true } });
      }
    },
  });
  const atoms = await lab.readPersistedAtoms();
  assert.equal(atoms["toys-audio-visualizer-enabled"], true);

  await lab.writePersistedAtom("show-ultra-in-model-picker-slider", true);
  await lab.writePersistedAtom("show-ultra-in-model-picker-slider", undefined, { deleted: true });
  assert.deepEqual(plain(sentMessages.slice(-2)), [
    { type: "persisted-atom-update", key: "show-ultra-in-model-picker-slider", value: true },
    { type: "persisted-atom-update", key: "show-ultra-in-model-picker-slider", deleted: true },
  ]);

  // 无 electronBridge 时回退到 getCodexGlobalState
  const fallback = loadFeatureLab({
    electronBridge: null,
    getCodexGlobalState: async (key) => (key === "electron-persisted-atom-state" ? { "latex-auto-compile": false } : null),
  });
  const atoms2 = await fallback.lab.readPersistedAtoms();
  assert.equal(atoms2["latex-auto-compile"], false);
});

test("persisted-atom prefers host applicationState RPC when Electron bridge rejects persisted-atom messages (#3677)", async () => {
  const rpcCalls = [];
  let disposedCount = 0;
  const makeRpcOp = (value) => {
    const p = Promise.resolve(value);
    p[Symbol.dispose] = () => {
      disposedCount += 1;
    };
    return p;
  };
  const { lab, sentMessages } = loadFeatureLab({
    electronBridge: {
      sendMessageFromView: async (msg) => {
        sentMessages.push(msg);
        throw new Error(`"${msg.type}" is not implemented in Electron.`);
      },
    },
    codexHostServices: async () => ({
      applicationState: {
        read(key) {
          rpcCalls.push(["read", key]);
          return makeRpcOp({ value: { "show-ultra-in-model-picker-slider": false, existing: 1 } });
        },
        updatePersistedAtom(key, value) {
          rpcCalls.push(["updatePersistedAtom", key, value]);
          return makeRpcOp(undefined);
        },
      },
    }),
  });

  const atoms = await lab.readPersistedAtoms();
  assert.deepEqual(plain(atoms), { "show-ultra-in-model-picker-slider": false, existing: 1 });
  assert.equal(sentMessages.length, 0, "should not call deprecated persisted-atom-sync-request when host applicationState is available");

  await lab.writePersistedAtom("show-ultra-in-model-picker-slider", true);
  await lab.writePersistedAtom("show-ultra-in-model-picker-slider", undefined, { deleted: true });
  assert.equal(sentMessages.length, 0, "should not call deprecated persisted-atom-update when host applicationState is available");
  assert.deepEqual(rpcCalls, [
    ["read", "electron-persisted-atom-state"],
    ["updatePersistedAtom", "show-ultra-in-model-picker-slider", true],
    ["updatePersistedAtom", "show-ultra-in-model-picker-slider", undefined],
  ]);
  assert.equal(disposedCount, 3, "each host RPC operation should be disposed via Symbol.dispose");
});

test("persisted-atom write falls back to global state read-modify-write when bridge rejects and updatePersistedAtom is unavailable (#3677)", async () => {
  // 场景 A：host.applicationState 存在但 updatePersistedAtom 失败，回退到 applicationState.read/write
  let stored = { "latex-auto-compile": true, "show-ultra-in-model-picker-slider": false };
  const bridgeTried = [];
  const { lab } = loadFeatureLab({
    electronBridge: {
      sendMessageFromView: async (msg) => {
        bridgeTried.push(msg.type);
        throw new Error(`"${msg.type}" is not implemented in Electron.`);
      },
    },
    codexHostServices: async () => ({
      applicationState: {
        read: async (key) => (key === "electron-persisted-atom-state" ? { value: { ...stored } } : { value: null }),
        write: async (key, value) => {
          assert.equal(key, "electron-persisted-atom-state");
          stored = { ...value };
          return { success: true };
        },
        updatePersistedAtom: async () => {
          throw new Error("updatePersistedAtom is not supported");
        },
      },
    }),
  });

  await lab.writePersistedAtom("show-ultra-in-model-picker-slider", true);
  assert.deepEqual(stored, { "latex-auto-compile": true, "show-ultra-in-model-picker-slider": true });
  assert.deepEqual(bridgeTried, ["persisted-atom-update"]);

  await lab.writePersistedAtom("show-ultra-in-model-picker-slider", undefined, { deleted: true });
  assert.deepEqual(stored, { "latex-auto-compile": true });

  // 场景 B：无 codexHostServices，bridge 报未实现，回退到 getCodexGlobalState/setCodexGlobalState
  let legacyStore = { keep: "ok" };
  const fallback = loadFeatureLab({
    electronBridge: {
      sendMessageFromView: async (msg) => {
        throw new Error(`"${msg.type}" is not implemented in Electron.`);
      },
    },
    getCodexGlobalState: async (key) => (key === "electron-persisted-atom-state" ? { ...legacyStore } : null),
    setCodexGlobalState: async (key, value) => {
      assert.equal(key, "electron-persisted-atom-state");
      legacyStore = { ...value };
      return { success: true };
    },
  });
  await fallback.lab.writePersistedAtom("show-ultra-in-model-picker-slider", true);
  assert.deepEqual(legacyStore, { keep: "ok", "show-ultra-in-model-picker-slider": true });
});

test("hidden settings prefer host.settings.readAll/write when applicationState.read returns null (#3822)", async () => {
  // 复现 Codex Desktop 26.1209/26.1212 真实行为：
  // 1. applicationState.read("electron-persisted-atom-state") 因不在全局状态白名单内永远返回 { value: null }；
  // 2. 客户端隐藏设置（含 show-ultra-in-model-picker-slider）已迁移至 host.settings（config.toml [desktop]）；
  // 3. host.settings.write 会做 Zod 校验，恢复默认必须传默认值而不能传 undefined。
  const configured = {};
  const defaults = {
    "show-ultra-in-model-picker-slider": false,
    "enabled-reasoning-efforts": ["low", "medium", "high", "xhigh", "ultra", "persistent"],
  };
  const settingsCalls = [];
  const atomCalls = [];
  let disposedCount = 0;
  const makeRpcOp = (value) => {
    const promise = Promise.resolve(value);
    promise[Symbol.dispose] = () => {
      disposedCount += 1;
    };
    return promise;
  };

  const { lab, sentMessages } = loadFeatureLab({
    electronBridge: {
      sendMessageFromView: async (msg) => {
        sentMessages.push(msg);
        throw new Error(`"${msg.type}" is not implemented in Electron.`);
      },
    },
    codexHostServices: async () => ({
      settings: {
        readAll() {
          settingsCalls.push(["readAll"]);
          return makeRpcOp({
            values: { ...defaults, ...configured },
            configuredValues: { ...configured },
          });
        },
        write(key, value) {
          settingsCalls.push(["write", key, value]);
          if (typeof value !== "boolean" && !Array.isArray(value)) {
            throw new Error(`ZodError: expected non-undefined value for ${key}`);
          }
          configured[key] = value;
          return makeRpcOp(undefined);
        },
      },
      applicationState: {
        read(key) {
          atomCalls.push(["read", key]);
          // 26.1212 主进程 epV 白名单不含 electron-persisted-atom-state，返回 null
          return makeRpcOp({ value: null });
        },
        updatePersistedAtom(key, value) {
          atomCalls.push(["updatePersistedAtom", key, value]);
          return makeRpcOp(undefined);
        },
      },
    }),
  });

  await lab.writePersistedAtom("show-ultra-in-model-picker-slider", true);
  assert.equal(configured["show-ultra-in-model-picker-slider"], true, "should persist through host.settings.write");

  const reloaded = await lab.readPersistedAtoms();
  assert.equal(reloaded["show-ultra-in-model-picker-slider"], true, "should read back saved value instead of empty {}");
  assert.equal(sentMessages.length, 0, "should not touch deprecated electronBridge messages");

  // 恢复默认时应写 spec.defaultValue（false），而不是传 undefined 触发 Zod 校验失败
  await lab.writePersistedAtom("show-ultra-in-model-picker-slider", undefined, { deleted: true });
  assert.equal(configured["show-ultra-in-model-picker-slider"], false);
  assert.ok(disposedCount >= 3, "host RPC operations should be disposed");
  assert.equal(
    atomCalls.some(([op]) => op === "updatePersistedAtom"),
    false,
    "should not bypass host.settings when host.settings.write succeeds",
  );
});

test("persisted-atom read falls back to subscribePersistedAtoms when applicationState.read returns null (#3822)", async () => {
  let unsubscribed = 0;
  let disposed = 0;
  const { lab } = loadFeatureLab({
    electronBridge: {
      sendMessageFromView: async (msg) => {
        throw new Error(`"${msg.type}" is not implemented in Electron.`);
      },
    },
    codexHostServices: async () => ({
      applicationState: {
        read: async () => ({ value: null }),
        subscribePersistedAtoms: async (cb) => {
          cb({ state: { "show-ultra-in-model-picker-slider": true, "toys-confetti-enabled": true } });
          return {
            unsubscribe() {
              unsubscribed += 1;
            },
            [Symbol.dispose]() {
              disposed += 1;
            },
          };
        },
      },
    }),
  });

  const atoms = await lab.readPersistedAtoms();
  assert.deepEqual(plain(atoms), {
    "show-ultra-in-model-picker-slider": true,
    "toys-confetti-enabled": true,
  });
  assert.equal(unsubscribed, 1, "should unsubscribe after capturing initial snapshot");
  assert.equal(disposed, 1, "should dispose subscription handle");
});

test("Mini overlay state query and host commands dispatch expected messages", async () => {
  const { lab, sentMessages } = loadFeatureLab({
    onHostMessage(msg, emit) {
      if (msg.type === "avatar-overlay-open-state-request") {
        emit({ type: "avatar-overlay-open-state-changed", isOpen: true });
      }
    },
  });
  const open = await lab.queryMiniState();
  assert.equal(open, true);
  await lab.sendHostMessage({ type: "avatar-overlay-open" });
  await lab.sendHostMessage({ type: "avatar-overlay-close" });
  assert.deepEqual(sentMessages.slice(-2), [
    { type: "avatar-overlay-open" },
    { type: "avatar-overlay-close" },
  ]);
});

test("bundled plugin indexer merges plugin/list and plugin/installed for openai-bundled", () => {
  const { lab } = loadFeatureLab();
  const indexed = lab.indexBundledPlugins(
    {
      marketplaces: [
        {
          name: "openai-bundled",
          path: "/codex/plugins/openai-bundled/.agents/plugins/marketplace.json",
          plugins: [
            { name: "latex", id: "latex@openai-bundled", installed: true, enabled: true },
            { name: "record-and-replay", id: "record-and-replay@openai-bundled", installed: false, enabled: false },
          ],
        },
        {
          name: "other-market",
          path: "/other/marketplace.json",
          plugins: [{ name: "ignore-me", id: "ignore-me@other-market", installed: true, enabled: true }],
        },
      ],
    },
    {
      marketplaces: [
        {
          name: "openai-bundled",
          path: "/codex/plugins/openai-bundled/.agents/plugins/marketplace.json",
          plugins: [
            { name: "visualize", id: "visualize@openai-bundled", installed: true, enabled: false },
          ],
        },
      ],
    },
  );

  assert.equal(indexed.marketplacePath, "/codex/plugins/openai-bundled/.agents/plugins/marketplace.json");
  assert.equal(indexed.plugins.has("ignore-me"), false);
  assert.equal(indexed.plugins.get("latex")?.enabled, true);
  assert.equal(indexed.plugins.get("record-and-replay")?.installed, false);
  assert.equal(indexed.plugins.get("visualize")?.installed, true);
  assert.equal(indexed.plugins.get("visualize")?.enabled, false);
  assert.ok(lab.bundledSpecs.some((s) => s.name === "record-and-replay"));
  assert.ok(lab.bundledSpecs.some((s) => s.name === "computer-history"));
});
