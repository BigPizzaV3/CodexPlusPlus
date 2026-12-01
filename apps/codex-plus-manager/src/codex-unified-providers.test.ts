import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { buildCodexUnifiedProviders, codexItemSupportsAggregate, codexItemSupportsDirect, codexProviderKeyPreview, enabledProvidersFirst, keepListOrder, codexProviderListSections, codexProviderPlan, codexProviderQuotaRows } from "./codex-unified-providers.ts";

/**
 * Codex 统一供应商列表的规则：管理器「连接与供应商」页和 Codex 里的供应商页用同一份
 * （后者经 42 分片打包，挂在 codexPlusProviderEditing.unified 下）。
 */
const profile = (id: string, extra: Record<string, unknown> = {}) => ({ id, name: id.toUpperCase(), relayMode: "pureApi", officialMixApiKey: false, baseUrl: `https://${id}.example/v1`, ...extra }) as any;
const entry = (id: string, extra: Record<string, unknown> = {}) => ({ id, name: id.toUpperCase(), baseUrl: `https://${id}.example/v1`, protocol: "responses", models: [], ...extra }) as any;

test("直连供应商在前，连着它的共享供应商并进同一行；其余共享供应商排在后面", () => {
  const items = buildCodexUnifiedProviders(
    [profile("a"), profile("b")],
    [entry("gw-b", { linkedCodexRelay: "b" }), entry("gw-c"), entry("gw-a", { source: "codex:a" })],
  );
  assert.deepEqual(items.map((item) => item.key), ["relay:a", "relay:b", "pool:gw-c"]);
  assert.equal(items[0].poolEntry?.id, "gw-a", "source 为 codex:<id> 也算连着");
  assert.equal(items[1].poolEntry?.id, "gw-b");
});

test("有 ChatGPT 账号时不再列纯官方空壳，除非正以池外的登录用着它", () => {
  const profiles = [profile("official", { relayMode: "official", baseUrl: "" }), profile("a")];
  const entries = [entry("chatgpt-1", { account: "chatgpt", baseUrl: "" })];
  assert.deepEqual(buildCodexUnifiedProviders(profiles, entries).map((item) => item.key), ["relay:a", "pool:chatgpt-1"]);
  assert.deepEqual(
    buildCodexUnifiedProviders(profiles, entries, { activeOfficialExternalId: "official" }).map((item) => item.key),
    ["relay:official", "relay:a", "pool:chatgpt-1"],
  );
  assert.deepEqual(buildCodexUnifiedProviders(profiles, []).map((item) => item.key), ["relay:official", "relay:a"], "没有账号时照常列");
});

test("能不能在聚合 / 直连里用", () => {
  const [direct, linked, linkedNoUrl, pool, chatgpt] = [
    { key: "relay:a", name: "A", baseUrl: "", profile: profile("a"), poolEntry: null },
    { key: "relay:b", name: "B", baseUrl: "", profile: profile("b"), poolEntry: entry("gw-b", { linkedCodexRelay: "b" }) },
    { key: "relay:c", name: "C", baseUrl: "", profile: profile("c"), poolEntry: entry("gw-c", { linkedCodexRelay: "c", baseUrl: " " }) },
    { key: "pool:d", name: "D", baseUrl: "", profile: null, poolEntry: entry("d") },
    { key: "pool:e", name: "E", baseUrl: "", profile: null, poolEntry: entry("e", { account: "chatgpt", baseUrl: "" }) },
  ];
  assert.deepEqual([direct, linked, linkedNoUrl, pool, chatgpt].map(codexItemSupportsAggregate), [false, true, false, true, true]);
  assert.deepEqual([direct, linked, linkedNoUrl, pool, chatgpt].map(codexItemSupportsDirect), [true, true, true, false, true]);
});

test("Codex 里的供应商页用的是同一份规则（打包进 42 分片）", async () => {
  const script = await readFile(new URL("../../../scripts/assemble-provider-editing.mjs", import.meta.url), "utf8");
  assert.match(script, /export \* as unified from \\"\.\/codex-unified-providers\.ts\\"/);
  const page = await readFile(new URL("../../../assets/inject/renderer-inject/43-provider-page.js", import.meta.url), "utf8");
  assert.match(page, /codexPlusProviderEditingApi\.unified\.buildCodexUnifiedProviders\(/);
  assert.match(page, /codexPlusProviderEditingApi\.unified\.codexProviderListSections\(/);
});

test("a provider with multiple accounts keeps each account's actual quota windows", () => {
  const primary = { windows: [{ windowMinutes: 300, usedPercent: 100 }, { windowMinutes: 10080, usedPercent: 40 }] };
  const weekly = { windows: [{ windowMinutes: 10080, usedPercent: 75 }] };
  const provider = entry("login", {
    account: "chatgpt", quota: primary,
    credentials: [
      { id: "weekly", kind: "account", label: "second", quota: weekly },
      { id: "official", kind: "account", label: "first", quota: null },
      { id: "unknown", kind: "account", label: "third", quota: null },
    ],
  });
  const rows = codexProviderQuotaRows(provider);
  assert.deepEqual(rows.map((row) => row.quota), [weekly, primary, null]);
  assert.deepEqual(rows.map((row) => row.primary), [false, true, false]);
  assert.deepEqual(codexProviderQuotaRows(entry("plain-api")), []);
});

test("API summaries mask the selected direct key and accept server-provided masked pool keys", () => {
  const [direct, pool, account] = buildCodexUnifiedProviders(
    [profile("a", { activeApiKeyId: "second", apiKeys: [
      { id: "first", apiKey: "never-select-this-key" },
      { id: "second", apiKey: "abc-secret-wxyz" },
    ] })],
    [entry("api", { activeKeyId: "second", keys: [{ id: "first", masked: "sk-…1111" }, { id: "second", masked: "sk-…4321" }] }),
      entry("official", { account: "chatgpt", keys: [{ id: "primary", masked: "not-an-api-row" }] })],
  );
  assert.equal(codexProviderKeyPreview(direct), "abc…wxyz");
  assert.equal(codexProviderKeyPreview(pool), "sk-…4321");
  assert.equal(codexProviderKeyPreview(account), "");
  direct.profile!.apiKeys![1] = { ...direct.profile!.apiKeys![1], apiKey: "", preview: "abc…wxyz" } as any;
  assert.equal(codexProviderKeyPreview(direct), "abc…wxyz");
});

test("enabled providers precede both globally disabled and per-agent excluded providers without mutating pool order", () => {
  const items = buildCodexUnifiedProviders(
    [profile("relay"), profile("standalone")],
    [entry("excluded", { linkedCodexRelay: "relay" }), entry("disabled", { enabled: false }),
      entry("chatgpt", { account: "chatgpt" }), entry("api")],
  );
  const before = items.map((item) => item.key);
  const grouped = codexProviderListSections(items, "aggregate", { excludedIds: ["excluded"] });
  assert.deepEqual(grouped.primary.map((item) => item.key), ["pool:chatgpt", "pool:api", "relay:relay", "pool:disabled"]);
  assert.deepEqual(grouped.folded.map((item) => item.key), ["relay:standalone"]);
  assert.equal(codexProviderListSections(items, "direct", { activeAccountRef: "chatgpt" }).primary[0].key, "pool:chatgpt");
  assert.deepEqual(items.map((item) => item.key), before);
});

test("lists actual distinct subscription plans, never plans inferred from quota or a display name", () => {
  assert.equal(codexProviderPlan(entry("chat", { account: "chatgpt", plan: "ChatGPT Team", credentials: [
    { kind: "account", plan: "ChatGPT Team" }, { kind: "account", plan: "ChatGPT Pro" }, { kind: "key", plan: "Plus" },
  ] })), "ChatGPT Team / ChatGPT Pro");
  assert.equal(codexProviderPlan(entry("chat", { account: "chatgpt", name: "Renamed Pro" })), "");
});

test("enabled-first order is taken once: toggling a row keeps it in place, adding or removing a row re-sorts", () => {
  const ids = (rows: { id: string }[]) => rows.map((row) => row.id);
  const pool = [{ id: "a" }, { id: "b" }, { id: "c" }];
  const first = keepListOrder(enabledProvidersFirst(pool, (row) => row.id !== "a"), (row) => row.id, null);
  assert.deepEqual(ids(first.items), ["b", "c", "a"]);
  // 关掉 b：重新算的「启用优先」会把 b 挪到底，沿用上次的顺序则原地不动。
  const toggled = keepListOrder(enabledProvidersFirst(pool, (row) => row.id === "c"), (row) => row.id, first.order);
  assert.deepEqual(ids(toggled.items), ["b", "c", "a"]);
  assert.deepEqual(toggled.order, first.order);
  const added = keepListOrder(enabledProvidersFirst([...pool, { id: "d" }], (row) => row.id === "c"), (row) => row.id, toggled.order);
  assert.deepEqual(ids(added.items), ["c", "a", "b", "d"]);
  assert.deepEqual(ids(keepListOrder(pool.slice(1), (row) => row.id, first.order).items), ["b", "c"]);
});
