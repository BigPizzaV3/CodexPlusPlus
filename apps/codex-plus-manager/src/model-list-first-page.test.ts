import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { describe, it } from "node:test";
import vm from "node:vm";

// issue #2910：Codex 的模型菜单只请求一页 `model/list {cursor: null, limit: 100}`，不翻页。
// 网关目录超过 100 条时，第 100 条以后的供应商、自动组、模型组都靠注入层把目录里缺的模型补进这一页；
// 这一页带着非空 nextCursor 也必须补，否则菜单在第 100 条处截断。
const bundle = readFileSync(new URL("../../../assets/inject/renderer-inject.js", import.meta.url), "utf8");

function node() {
  return {
    appendChild() {}, prepend() {}, remove() {}, setAttribute() {}, removeAttribute() {}, toggleAttribute() {},
    addEventListener() {}, querySelector() { return null; }, querySelectorAll() { return []; }, closest() { return null; },
    classList: { add() {}, remove() {}, toggle() {}, contains() { return false; } },
    dataset: {}, style: {}, children: [], isConnected: true, textContent: "", innerHTML: "",
  };
}

function runtime() {
  const store = new Map<string, string>();
  const capturedClicks: Array<(event: unknown) => void> = [];
  const context: Record<string, unknown> = {
    __CODEX_PLUS_TEST_SERVICE_TIER__: true,
    // 产物开头按 `process` 判断是否在 node 测试里，没有它会在非 Codex 页面直接退出。
    process,
    console, setTimeout, clearTimeout, setInterval, clearInterval, queueMicrotask, Promise, URL, JSON, Set,
    capturedClicks,
    addEventListener(type: string, listener: (event: unknown) => void, capture: boolean) {
      if (type === "click" && capture === true) capturedClicks.push(listener);
    },
    removeEventListener() {},
    document: {
      scripts: [], documentElement: node(), body: node(), createElement: () => node(), getElementById: () => null,
      querySelector: () => null, querySelectorAll: () => [], addEventListener() {}, removeEventListener() {},
    },
    localStorage: {
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, value: unknown) => store.set(key, String(value)),
      removeItem: (key: string) => store.delete(key),
    },
    location: { href: "https://codex.test/", pathname: "/", search: "", hash: "" },
    navigator: { userAgent: "node-test" },
    performance: { getEntriesByType: () => [] },
  };
  context.window = context;
  context.globalThis = context;
  vm.runInNewContext(bundle, context);
  return context as any;
}

describe("model/list first page beyond 100 entries (#2910)", () => {
  it("tops up the single native page with every catalog model after the first 100", async () => {
    const window = runtime();
    const api = window.__codexPlusServiceTierTest;
    api.setBackendSettings({
      relayProfilesEnabled: true, codexAppModelWhitelistUnlock: true, activeRelayId: "codex-plus-gateway",
      relayProfiles: [{ id: "codex-plus-gateway", relayMode: "pureApi" }],
    });
    // 网关目录：13 家供应商各 10 个，后面是自动组和模型组，共 132 条。
    const names = [
      ...Array.from({ length: 130 }, (_, index) => `relay${Math.floor(index / 10)}/model-${index}`),
      "deepseek-v4-flash", "group/fallback",
    ];
    api.setModelCatalog({
      status: "ok", model_provider: "codex-plus-gateway", model: names[0], default_model: names[0], models: names,
      sources: [{ id: "relay-profile:codex-plus-gateway" }],
    });
    const requests: unknown[] = [];
    class Client {
      hostId = "local";
      async sendRequest(method: string, params: { includeHidden?: boolean; cursor?: string | null; limit?: number }) {
        requests.push({ method, params });
        const limit = params?.limit ?? 100;
        const start = Number(params.cursor ?? 0);
        return {
          data: names.slice(start, start + limit).map((model) => ({ model, id: model, displayName: model, hidden: false })),
          nextCursor: start + limit < names.length ? String(start + limit) : null,
        };
      }
    }
    window.__codexPlusAppServerClientClass = Client;
    assert.equal(api.installAppServerClientPrototypePatch(), true);

    const page = await new Client().sendRequest("model/list", { includeHidden: true, cursor: null, limit: 100 });

    assert.deepEqual(requests, [{ method: "model/list", params: { includeHidden: true, cursor: null, limit: 100 } }]);
    assert.deepEqual(page.data.map((entry: { model: string }) => entry.model), names);
    assert.equal(page.nextCursor, "100");

    // 新版客户端也可能继续翻页，再把多页拼入本地账号查询。后页仍需保留原生游标和内容。
    const tail = await new Client().sendRequest("model/list", { includeHidden: true, cursor: page.nextCursor, limit: 100 });
    assert.equal(tail.nextCursor, null);
    assert.deepEqual(tail.data.map(entry => entry.model), names.slice(100));
    const query = {
      queryKey: ["models", "list", "local", "chatgpt", 100],
      state: { data: { data: [...page.data, ...tail.data], nextCursor: null } },
    };
    let writes = 0;
    window.__codexQueryClient = {
      getQueryCache: () => ({ findAll: () => [query] }),
      setQueryData(_key: unknown[], data: typeof query.state.data) {
        writes += 1;
        query.state.data = data;
        return data;
      },
    };
    api.syncNativeModelQueries();
    api.syncNativeModelQueries();
    assert.equal(writes, 1);
    assert.deepEqual(Array.from(query.state.data.data, entry => entry.model), names);
  });
});

describe("gateway Agent default in the native model list", () => {
  it("marks the full Agent default on the local response without mutating native rows", async () => {
    const window = runtime();
    const api = window.__codexPlusServiceTierTest;
    const terra = Object.freeze({ model: "gpt-5.6-terra", isDefault: true });
    const aggregate = { model: "aggregate/model", isDefault: false };
    const localDefault = "provider/model";
    const groupDefault = "group/main";
    const catalog = {
      model_provider: "codex-plus-gateway",
      model: aggregate.model,
      models: [terra.model, aggregate.model, localDefault, groupDefault],
    };
    api.setBackendSettings({
      relayProfilesEnabled: true, codexAppModelWhitelistUnlock: true, activeRelayId: "codex-plus-gateway",
      relayProfiles: [{ id: "codex-plus-gateway", model: aggregate.model, relayMode: "pureApi" }],
    });
    api.setModelCatalog({ ...catalog, default_model: localDefault });
    const localResult = { data: [terra, aggregate], nextCursor: null };
    class Client {
      hostId: string;
      constructor(hostId: string) { this.hostId = hostId; }
      async sendRequest(_method: string, _params: { cursor: null; limit: number }) {
        return this.hostId === "local" ? localResult : { data: [terra, aggregate], nextCursor: null };
      }
    }
    window.__codexPlusAppServerClientClass = Client;
    assert.equal(api.installAppServerClientPrototypePatch(), true);
    const local = new Client("local");
    const params = { cursor: null, limit: 100 };
    const defaults = (result: typeof localResult) => result.data.filter((model) => model.isDefault).map((model) => model.model);
    assert.deepEqual(defaults(await local.sendRequest("model/list", params)), [localDefault]);
    assert.equal(terra.isDefault, true);
    assert.deepEqual(defaults(await new Client("remote").sendRequest("model/list", params)), [terra.model]);

    api.setModelCatalog({ ...catalog, default_model: groupDefault });
    assert.deepEqual(defaults(await local.sendRequest("model/list", params)), [groupDefault]);

    api.setModelCatalog({ ...catalog, default_model: "missing/model" });
    const data = (await local.sendRequest("model/list", params)).data;
    assert.ok(!data.some((model) => model.model === "missing/model" && model.isDefault));
    assert.deepEqual(data.filter((model) => model.isDefault).map((model) => model.model), [terra.model]);

    api.setModelCatalog({ ...catalog, default_model: groupDefault, modelMetadata: { [groupDefault]: { hidden: true } } });
    assert.deepEqual(defaults(await local.sendRequest("model/list", params)), [terra.model]);

    api.setBackendSettings({ relayProfilesEnabled: false });
    api.setModelCatalog({ status: "not_configured" });
    assert.deepEqual(defaults(await local.sendRequest("model/list", params)), [terra.model]);
  });

  it("updates only personal local query data and restores the native rows when leaving the gateway", () => {
    const window = runtime();
    const api = window.__codexPlusServiceTierTest;
    const native = { model: "gpt-5.6-terra", isDefault: true };
    const target = "cpx-route-1234567890abcdef";
    const queries = [["local", "chatgpt"], ["local", "team"], ["remote", "personal"]].map(([host, catalog]) => ({
      queryKey: ["models", "list", host, catalog],
      state: { data: { data: [native], nextCursor: "next" }, dataUpdatedAt: 123 },
    }));
    const writes: string[][] = [];
    window.__codexQueryClient = {
      getQueryCache: () => ({
        findAll: ({ queryKey, predicate }: { queryKey: string[]; predicate: (query: typeof queries[number]) => boolean }) =>
          queries.filter(query => queryKey.every((part, index) => query.queryKey[index] === part) && predicate(query)),
      }),
      setQueryData(key: string[], data: typeof queries[number]["state"]["data"], options: { updatedAt: number }) {
        assert.equal(options.updatedAt, 123);
        assert.equal(data.nextCursor, "next");
        writes.push(key);
        const query = queries.find(query => query.queryKey === key)!;
        query.state.data = { ...data, data: Array.from(data.data, row => ({ ...row })) };
        return query.state.data;
      },
    };
    api.setBackendSettings({
      relayProfilesEnabled: true, codexAppModelWhitelistUnlock: true, activeRelayId: "codex-plus-gateway",
      relayProfiles: [{ id: "codex-plus-gateway", relayMode: "pureApi" }],
    });
    api.setModelCatalog({ model_provider: "codex-plus-gateway", default_model: target, models: [native.model, target] });
    api.syncNativeModelQueries();
    api.syncNativeModelQueries();
    assert.deepEqual(writes, [queries[0].queryKey]);
    assert.deepEqual(queries.map(query => query.state.data.data.find(row => row.isDefault)?.model), [target, native.model, native.model]);

    api.setBackendSettings({ relayProfilesEnabled: false });
    api.setModelCatalog({ status: "not_configured" });
    api.syncNativeModelQueries();
    assert.deepEqual(queries.map(query => query.state.data.data), [[native], [native], [native]]);
  });

  it("keeps display metadata for unlisted groups only while they survive query filtering", () => {
    const window = runtime();
    const api = window.__codexPlusServiceTierTest;
    const native = { model: "native", displayName: "Native" };
    const group = Object.freeze({ model: "group/unlisted", displayName: "group/unlisted", description: "Original description" });
    const alias = Object.freeze({ model: "cpx-route-1234567890abcdef", displayName: "旧名称" });
    const query = {
      queryKey: ["models", "list", "local", "personal"],
      state: { data: { data: [native, group, alias] }, dataUpdatedAt: 123 },
    };
    let writes = 0;
    window.__codexQueryClient = {
      getQueryCache: () => ({ findAll: () => [query] }),
      setQueryData(_key: string[], data: typeof query.state.data) {
        writes++;
        query.state.data = { ...data, data: Array.from(data.data, row => ({ ...row })) };
        return query.state.data;
      },
    };
    api.setBackendSettings({ codexAppModelWhitelistUnlock: true });
    const catalog = {
      model_provider: "codex-plus-gateway",
      models: [native.model],
      modelMetadata: {
        [group.model]: { displayName: "Friendly group", description: "Updated description", hidden: true },
        [alias.model]: { displayName: "中文组", codex_plus_group_id: "codex-plus-gateway-groups" },
        "group/absent": { displayName: "Absent group" },
      },
      sources: [{ id: "relay-profile:codex-plus-gateway" }],
    };
    api.setModelCatalog(catalog);
    api.syncNativeModelQueries();
    api.syncNativeModelQueries();
    assert.equal(writes, 1);
    assert.deepEqual(query.state.data.data.filter(row => row.model.startsWith("group/")), [
      { ...group, displayName: "Friendly group", description: "Updated description" },
    ]);
    assert.equal(query.state.data.data.find(row => row.model === alias.model)?.displayName, "中文组");

    api.setBackendSettings({
      relayProfilesEnabled: true, activeRelayId: "codex-plus-gateway",
      relayProfiles: [{ id: "codex-plus-gateway", relayMode: "pureApi" }],
    });
    api.syncNativeModelQueries();
    assert.deepEqual(query.state.data.data.map(row => row.model), [native.model]);
  });

  it("replaces the real reset click only for the current local personal picker", () => {
    const window = runtime();
    const api = window.__codexPlusServiceTierTest;
    const native = { model: "gpt-5.6-terra", isDefault: true, defaultReasoningEffort: "low" };
    const provider = { model: "provider/model", defaultReasoningEffort: "high" };
    const group = { model: "group/main", defaultReasoningEffort: "medium" };
    const models = [native, provider, group].map(row => ({
      ...row, supportedReasoningEfforts: [{ reasoningEffort: row.defaultReasoningEffort }],
    }));
    const catalog = { model_provider: "codex-plus-gateway", model: native.model, models: models.map(row => row.model) };
    api.setBackendSettings({
      relayProfilesEnabled: true, codexAppModelWhitelistUnlock: true, activeRelayId: "codex-plus-gateway",
      relayProfiles: [{ id: "codex-plus-gateway", relayMode: "pureApi" }],
    });
    api.setModelCatalog({ ...catalog, default_model: provider.model });
    const calls: unknown[] = [];
    let canSelect = true;
    const picker = {
      isTeamCatalog: false, models, modelOptions: models.map(model => ({ model, disabledReason: null as string | null })),
      modelOptionsDisabled: false, daybreak: { isSaving: false },
      onBeforeSelectModel(slug: string) { calls.push(["before", slug]); return canSelect; },
      onSelectModel(slug: string, effort: string) { calls.push(["select", slug, effort]); },
      onSelectDefault() { calls.push(["native", native.model]); },
    };
    const conversation = { executionHostId: "local", modelSelection: {} };
    const listing = { hostId: "local", additionalAvailableModels: new Set(), enabledReasoningEfforts: ["high"] };
    const owner = { updateQueue: { memoCache: { data: [[conversation, listing]] } } };
    const reset = {
      "__reactFiber$test": { return: { memoizedProps: picker, return: owner } },
      matches: () => false,
      closest: (selector: string) => selector === "[data-model-picker-view]" ? {} : null,
    };
    const runClick = (isReset = true) => {
      calls.length = 0;
      let blocked = false;
      const event = {
        defaultPrevented: false,
        target: { closest: (selector: string) => isReset && selector.includes("ResetToDefault-") ? reset : null },
        preventDefault() { this.defaultPrevented = true; },
        stopImmediatePropagation() { blocked = true; },
      };
      for (const listener of window.capturedClicks) listener(event);
      assert.equal(event.defaultPrevented, blocked);
      if (!blocked) picker.onSelectDefault();
      return calls.slice();
    };
    assert.equal(window.__codexPlusGatewayPickerPatchRequested, undefined);
    assert.deepEqual(runClick(), [["before", provider.model], ["select", provider.model, "high"]]);
    api.setModelCatalog({ ...catalog, default_model: group.model });
    assert.deepEqual(runClick(), [["before", group.model], ["select", group.model, "medium"]]);
    canSelect = false;
    assert.deepEqual(runClick(), [["before", group.model]]);
    canSelect = true;
    picker.modelOptionsDisabled = true;
    assert.deepEqual(runClick(), [["native", native.model]]);
    picker.modelOptionsDisabled = false;
    picker.daybreak.isSaving = true;
    assert.deepEqual(runClick(), [["native", native.model]]);
    picker.daybreak.isSaving = false;
    picker.modelOptions[2].disabledReason = "locked";
    assert.deepEqual(runClick(), [["native", native.model]]);
    picker.modelOptions[2].disabledReason = null;
    models[2].supportedReasoningEfforts = [];
    assert.deepEqual(runClick(), [["native", native.model]]);
    models[2].supportedReasoningEfforts = [{ reasoningEffort: group.defaultReasoningEffort }];
    const missingRow = models.pop()!;
    assert.deepEqual(runClick(), [["native", native.model]]);
    models.push(missingRow);
    api.setModelCatalog({ ...catalog, default_model: "missing/model" });
    assert.deepEqual(runClick(), [["native", native.model]]);
    assert.deepEqual(runClick(false), [["native", native.model]]);
    api.setModelCatalog({ ...catalog, default_model: group.model });
    conversation.executionHostId = "remote";
    assert.deepEqual(runClick(), [["native", native.model]]);
    conversation.executionHostId = "local";
    listing.hostId = "remote";
    assert.deepEqual(runClick(), [["native", native.model]]);
    listing.hostId = "local";
    picker.isTeamCatalog = true;
    assert.deepEqual(runClick(), [["native", native.model]]);
    picker.isTeamCatalog = false;
    api.setBackendSettings({ relayProfilesEnabled: false });
    assert.deepEqual(runClick(), [["native", native.model]]);
  });
});
