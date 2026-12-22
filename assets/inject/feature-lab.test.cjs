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

  const makeFakeDom = () => {
    class FakeNode {
      constructor(tag) {
        this.tagName = String(tag || "").toUpperCase();
        this.children = [];
        this.attrs = new Map();
        this.dataset = {};
        this.listeners = new Map();
        this.className = "";
        this.textContent = "";
        this.disabled = false;
        this.type = "";
        this.value = "";
        this.isConnected = true;
      }
      set innerHTML(html) {
        this._innerHTML = String(html || "");
        this.children = [];
        // 为 hidden settings 根模板建立最小占位元素映射。
        const classes = [...this._innerHTML.matchAll(/class="([^"]+)"/g)].map((m) => m[1]);
        for (const cls of classes) {
          const el = new FakeNode("div");
          el.className = cls;
          this.children.push(el);
        }
      }
      get innerHTML() {
        return this._innerHTML || "";
      }
      setAttribute(name, val) {
        this.attrs.set(name, String(val));
      }
      getAttribute(name) {
        return this.attrs.has(name) ? this.attrs.get(name) : null;
      }
      appendChild(child) {
        if (child && child._isFragment) {
          for (const item of child.children) this.children.push(item);
          child.children = [];
        } else if (child) {
          this.children.push(child);
        }
        return child;
      }
      append(...nodes) {
        for (const node of nodes) this.appendChild(node);
      }
      replaceChildren(...nodes) {
        this.children = [];
        this.append(...nodes);
      }
      addEventListener(type, fn) {
        if (!this.listeners.has(type)) this.listeners.set(type, []);
        this.listeners.get(type).push(fn);
      }
      click() {
        if (this.disabled) return;
        for (const fn of this.listeners.get("click") || []) fn({ target: this });
      }
      _matches(selector) {
        if (selector.startsWith(".")) {
          const cls = selector.slice(1);
          return this.className.split(/\s+/).includes(cls);
        }
        const attrMatch = selector.match(/^\[([^=\]]+)="([^"]*)"\]$/);
        if (attrMatch) {
          const [, name, val] = attrMatch;
          if (name.startsWith("data-")) {
            const camel = name.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
            return this.dataset[camel] === val || this.getAttribute(name) === val;
          }
          return this.getAttribute(name) === val;
        }
        return this.tagName === selector.toUpperCase();
      }
      querySelectorAll(selector) {
        const out = [];
        const walk = (node) => {
          for (const child of node.children || []) {
            if (child._matches && child._matches(selector)) out.push(child);
            walk(child);
          }
        };
        walk(this);
        return out;
      }
      querySelector(selector) {
        return this.querySelectorAll(selector)[0] || null;
      }
    }
    return {
      FakeNode,
      document: {
        getElementById: () => null,
        createElement: (tag) => new FakeNode(tag),
        createDocumentFragment: () => {
          const frag = new FakeNode("#fragment");
          frag._isFragment = true;
          return frag;
        },
        head: { appendChild() {} },
      },
    };
  };

  const fakeDom = makeFakeDom();
  if (overrides.statsig) win.__STATSIG__ = overrides.statsig;

  const sandbox = {
    window: win,
    document: fakeDom.document,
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
    codexPlusBackendSettings: overrides.backendSettings,
    postJson: overrides.postJson,
    codexPlusStatsigSetUltraSliderEnabled: overrides.setUltraSliderEnabled,
    codexPlusCreateSelectMenu: ({ value, options }) => {
      const el = fakeDom.document.createElement("div");
      el.className = "codex-plus-menu-mock";
      el.dataset.value = String(value ?? "");
      el.dataset.options = String(options?.length ?? 0);
      return { element: el };
    },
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
      `    ensureUltraInReasoningEfforts: typeof codexPlusFeatureLabEnsureUltraInReasoningEfforts === "function" ? codexPlusFeatureLabEnsureUltraInReasoningEfforts : null,\n` +
      `    indexBundledPlugins: codexPlusFeatureLabIndexBundledPlugins,\n` +
      `    filterCatalog: codexPlusStatsigLabFilterCatalog,\n` +
      `    readPersistedAtoms: codexPlusFeatureLabReadPersistedAtoms,\n` +
      `    writePersistedAtom: codexPlusFeatureLabWritePersistedAtom,\n` +
      `    queryMiniState: codexPlusFeatureLabQueryMiniState,\n` +
      `    sendHostMessage: codexPlusFeatureLabSendHostMessage,\n` +
      `    renderHiddenSettings: codexPlusFeatureLabRenderClientSettings,\n` +
      `  };\n` +
      `})();`,
    sandbox,
  );
  return { lab: sandbox.__lab, sentMessages, emitMessage, createContainer: () => fakeDom.document.createElement("div") };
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

const flushAsync = async (turns = 6) => {
  for (let i = 0; i < turns; i += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
};

test("virtual account hidden settings reads/writes compat account reasoning effort visibility instead of local atom (#3859)", async () => {
  const localAtomWrites = [];
  const bridgeCalls = [];
  // 模拟兼容账号偏好：基线含 none/max 且已自定义关闭 ultra，不含 persistent（与本地默认含 persistent 相反）。
  let accountVisibility = {
    enabled: ["none", "low", "medium", "high", "xhigh", "max"],
    source: "migrated",
    uses_defaults: false,
  };
  const { lab, createContainer } = loadFeatureLab({
    backendSettings: { chatgptCompatEnabled: true },
    statsig: { firstInstance: { getContext: () => ({ user: { customIDs: { account_id: "acc-local" } } }) } },
    codexHostServices: async () => ({
      applicationState: {
        read: async () => ({ value: { "enabled-reasoning-efforts": ["low", "medium", "high", "xhigh", "ultra", "persistent"] } }),
        updatePersistedAtom: async (key, value) => {
          localAtomWrites.push([key, value]);
        },
      },
    }),
    onHostMessage(msg, emit) {
      if (msg.type === "avatar-overlay-open-state-request") {
        emit({ type: "avatar-overlay-open-state-changed", isOpen: false });
      }
    },
    postJson: async (route, payload) => {
      bridgeCalls.push([route, plain(payload)]);
      if (route === "/chatgpt-compat/reasoning-effort-visibility/get") {
        return { status: "ok", active: true, visibility: plain(accountVisibility) };
      }
      if (route === "/chatgpt-compat/reasoning-effort-visibility/set") {
        const next = new Set(accountVisibility.enabled);
        for (const [effort, val] of Object.entries(payload.patch || {})) {
          if (val === true) next.add(effort);
          else if (val === false) next.delete(effort);
        }
        accountVisibility = { enabled: [...next], source: "user", uses_defaults: false };
        return { status: "ok", active: true, visibility: plain(accountVisibility) };
      }
      throw new Error(`unexpected route: ${route}`);
    },
  });

  const container = createContainer();
  lab.renderHiddenSettings({ container });
  await flushAsync();

  const effortsRow = container.querySelector('[data-atom-key="enabled-reasoning-efforts"]');
  assert.ok(effortsRow, "enabled-reasoning-efforts row should render");
  const findChip = (label) =>
    effortsRow.querySelectorAll(".cpl-chip").find((chip) => chip.textContent === label);

  // 即使本地 atom 已含 persistent，虚拟账号模式下必须以实际生效的账号偏好为准：Persistent=false、Ultra=false。
  assert.equal(findChip("Persistent")?.getAttribute("aria-pressed"), "false");
  assert.equal(findChip("Ultra")?.getAttribute("aria-pressed"), "false");

  // 点击 Persistent 开启：只对 persistent 发局部 patch，不写本地 atom，也不覆盖 Ultra=false 等其他档位。
  findChip("Persistent").click();
  await flushAsync();
  assert.equal(localAtomWrites.length, 0, "should not write local enabled-reasoning-efforts in virtual account mode");
  const setCall1 = bridgeCalls.find(([route]) => route === "/chatgpt-compat/reasoning-effort-visibility/set");
  assert.deepEqual(setCall1, [
    "/chatgpt-compat/reasoning-effort-visibility/set",
    { patch: { persistent: true } },
  ]);
  assert.deepEqual(accountVisibility.enabled, ["none", "low", "medium", "high", "xhigh", "max", "persistent"]);
  const refreshedRow1 = container.querySelector('[data-atom-key="enabled-reasoning-efforts"]');
  assert.equal(
    refreshedRow1.querySelectorAll(".cpl-chip").find((c) => c.textContent === "Persistent")?.getAttribute("aria-pressed"),
    "true",
  );
  assert.equal(
    refreshedRow1.querySelectorAll(".cpl-chip").find((c) => c.textContent === "Ultra")?.getAttribute("aria-pressed"),
    "false",
  );

  // 再次点击 Persistent 关闭：显式保存 persistent=false 并回读。
  refreshedRow1.querySelectorAll(".cpl-chip").find((c) => c.textContent === "Persistent").click();
  await flushAsync();
  const setCalls = bridgeCalls.filter(([route]) => route === "/chatgpt-compat/reasoning-effort-visibility/set");
  assert.deepEqual(setCalls[1], [
    "/chatgpt-compat/reasoning-effort-visibility/set",
    { patch: { persistent: false } },
  ]);
  const refreshedRow2 = container.querySelector('[data-atom-key="enabled-reasoning-efforts"]');
  assert.equal(
    refreshedRow2.querySelectorAll(".cpl-chip").find((c) => c.textContent === "Persistent")?.getAttribute("aria-pressed"),
    "false",
  );
});

test("real ChatGPT login disables ineffective local reasoning effort chips with native settings hint (#3859)", async () => {
  const localAtomWrites = [];
  const { lab, createContainer } = loadFeatureLab({
    backendSettings: { chatgptCompatEnabled: false },
    statsig: { firstInstance: { getContext: () => ({ user: { customIDs: { account_id: "acct_real_user" } } }) } },
    codexHostServices: async () => ({
      applicationState: {
        read: async () => ({ value: {} }),
        updatePersistedAtom: async (key, value) => {
          localAtomWrites.push([key, value]);
        },
      },
    }),
    onHostMessage(msg, emit) {
      if (msg.type === "avatar-overlay-open-state-request") {
        emit({ type: "avatar-overlay-open-state-changed", isOpen: false });
      }
    },
    postJson: async (route) => {
      if (route === "/chatgpt-compat/reasoning-effort-visibility/get") {
        return { status: "ok", active: false, visibility: null };
      }
      throw new Error(`unexpected route: ${route}`);
    },
  });

  const container = createContainer();
  lab.renderHiddenSettings({ container });
  await flushAsync();

  const effortsRow = container.querySelector('[data-atom-key="enabled-reasoning-efforts"]');
  const chips = effortsRow.querySelectorAll(".cpl-chip");
  assert.ok(chips.length > 0);
  for (const chip of chips) {
    assert.equal(chip.disabled, true, `${chip.textContent} should be disabled under real account`);
  }
  const hint = effortsRow.querySelector(".cpl-hint")?.textContent || "";
  assert.ok(hint.includes("设置 → 常规 → 持续模式"), `expected native settings hint, got: ${hint}`);
  chips[0].click();
  await flushAsync();
  assert.equal(localAtomWrites.length, 0);
});

test("enabling show-ultra-in-model-picker-slider patches stored enabled-reasoning-efforts with ultra and syncs gate 1186680773 (#3885)", async () => {
  // 场景 1：enabled-reasoning-efforts 已被存成不含 ultra 的列表 → 打开 Ultra 滑块时自动补入 ultra；关闭时不动它
  const writes1 = [];
  const ultraCalls1 = [];
  const stored1 = {
    "show-ultra-in-model-picker-slider": false,
    "enabled-reasoning-efforts": ["low", "medium", "high", "xhigh"],
  };
  const { lab: lab1, createContainer: createContainer1 } = loadFeatureLab({
    setUltraSliderEnabled: (val) => ultraCalls1.push(val),
    codexHostServices: async () => ({
      settings: {
        readAll: async () => ({ configuredValues: { ...stored1 }, values: { ...stored1 } }),
        write: async (key, value) => {
          writes1.push([key, plain(value)]);
          stored1[key] = plain(value);
        },
      },
    }),
    onHostMessage(msg, emit) {
      if (msg.type === "avatar-overlay-open-state-request") {
        emit({ type: "avatar-overlay-open-state-changed", isOpen: false });
      }
    },
  });

  assert.equal(typeof lab1.ensureUltraInReasoningEfforts, "function", "应提供 codexPlusFeatureLabEnsureUltraInReasoningEfforts");
  assert.equal(lab1.ensureUltraInReasoningEfforts(undefined), null, "未存过时不生成补丁");
  assert.equal(lab1.ensureUltraInReasoningEfforts(["low", "ultra"]), null, "已含 ultra 时不重复写入");
  assert.deepEqual(
    plain(lab1.ensureUltraInReasoningEfforts(["low", "medium", "high", "xhigh", "persistent"])),
    ["low", "medium", "high", "xhigh", "ultra", "persistent"],
    "不含 ultra 时插入到 persistent 之前",
  );
  assert.deepEqual(
    plain(lab1.ensureUltraInReasoningEfforts(["none", "low", "high"])),
    ["none", "low", "high", "ultra"],
    "保留其它原生档位并补入 ultra",
  );

  const container1 = createContainer1();
  lab1.renderHiddenSettings({ container: container1 });
  await flushAsync();

  const toggleOn = container1.querySelector('[data-atom-key="show-ultra-in-model-picker-slider"]')?.querySelector(".cpl-switch");
  assert.ok(toggleOn, "show-ultra-in-model-picker-slider switch should render");
  toggleOn.click();
  await flushAsync();

  assert.deepEqual(writes1, [
    ["show-ultra-in-model-picker-slider", true],
    ["enabled-reasoning-efforts", ["low", "medium", "high", "xhigh", "ultra"]],
  ]);
  assert.equal(ultraCalls1.at(-1), true, "打开设置时立即通知 Statsig 联动为 true");

  // 关闭设置时不动 enabled-reasoning-efforts，并通知 Statsig 联动为 false
  const toggleOff = container1.querySelector('[data-atom-key="show-ultra-in-model-picker-slider"]')?.querySelector(".cpl-switch");
  toggleOff.click();
  await flushAsync();
  assert.deepEqual(writes1.slice(2), [["show-ultra-in-model-picker-slider", false]]);
  assert.equal(ultraCalls1.at(-1), false, "关闭设置时立即通知 Statsig 联动为 false");

  // 场景 2：enabled-reasoning-efforts 从未存过 → 打开 Ultra 滑块时绝不额外写入 enabled-reasoning-efforts
  const writes2 = [];
  const ultraCalls2 = [];
  const stored2 = {};
  const { lab: lab2, createContainer: createContainer2 } = loadFeatureLab({
    setUltraSliderEnabled: (val) => ultraCalls2.push(val),
    codexHostServices: async () => ({
      settings: {
        readAll: async () => ({ configuredValues: { ...stored2 }, values: { "show-ultra-in-model-picker-slider": false } }),
        write: async (key, value) => {
          writes2.push([key, plain(value)]);
          stored2[key] = plain(value);
        },
      },
    }),
    onHostMessage(msg, emit) {
      if (msg.type === "avatar-overlay-open-state-request") {
        emit({ type: "avatar-overlay-open-state-changed", isOpen: false });
      }
    },
  });

  const container2 = createContainer2();
  lab2.renderHiddenSettings({ container: container2 });
  await flushAsync();

  const toggle2 = container2.querySelector('[data-atom-key="show-ultra-in-model-picker-slider"]')?.querySelector(".cpl-switch");
  toggle2.click();
  await flushAsync();
  assert.deepEqual(writes2, [["show-ultra-in-model-picker-slider", true]], "未存过 enabled-reasoning-efforts 时不应写入");
  assert.equal(ultraCalls2.at(-1), true);
});
