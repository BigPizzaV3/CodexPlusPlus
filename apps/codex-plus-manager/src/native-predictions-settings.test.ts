import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";
import { EN_PLAIN } from "./i18n-en.ts";
import { readAppSource } from "./app-source.test-helper.ts";

const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
const catalog = JSON.parse(read("../../../crates/codex-plus-core/assets/enhancement-settings.json"));
const app = readAppSource();
const settingsPage = read("../../../assets/inject/renderer-inject/40-backend-settings.js");
const serviceTier = read("../../../assets/inject/renderer-inject/30-service-tier.js");
const builtins = read("../../../assets/inject/renderer-inject/96-builtin-extensions.js");

test("native predictions is an experimental opt-in shown only on the Codex settings page that explains cost and scope", () => {
  const item = catalog.items.find((entry: { key: string }) => entry.key === "codexAppNativePredictions");
  assert.ok(item);
  // 输入框里的预测归在「输入与发送」。
  assert.equal(item.group, "input");
  assert.equal(item.control, "bool");
  assert.equal(item.title, "原生输入预测（实验）");
  // 管理器只留增强总开关，内置拓展的开关只在 Codex 里的 Codex++ 设置页里。
  assert.deepEqual(item.surfaces, ["codex"]);
  for (const phrase of ["实验", "默认关闭", "额度", "API Key / 自定义供应商", "本机对话", "混合登录", "独立认证", "可编辑草稿", "重新启动 Codex 后生效"]) {
    assert.ok(item.description.includes(phrase), phrase);
  }
  assert.ok(EN_PLAIN[item.title]);
  assert.match(EN_PLAIN[item.description], /quota/);
  assert.match(app, /codexAppNativePredictions: boolean;/);
  assert.match(app, /codexAppNativePredictions: false,/);
});

test("optional prediction controls are off by default and belong to the native switch", () => {
  for (const key of ["codexAppPredictionManual", "codexAppPredictionCache", "codexAppPredictionCompact"]) {
    const option = catalog.items.find((entry: { key: string }) => entry.key === key);
    assert.equal(option.parent, "native-predictions");
    assert.equal(option.group, "input");
    assert.deepEqual(option.surfaces, ["codex"]);
    assert.ok(app.includes(key + ": false,"));
    assert.ok(EN_PLAIN[option.title]);
    assert.equal(EN_PLAIN[option.description], option.descriptionEn);
    assert.match(option.description, /默认关闭/);
  }
});

test("compact predictions stay unmanaged when the active provider routes models elsewhere", () => {
  const body = builtins.match(/^  function codexPlusNativePredictionCompactManaged\([^]*?^  \}/m)?.[0];
  assert.ok(body, "codexPlusNativePredictionCompactManaged");
  const managed = new Function(`${body}\nreturn codexPlusNativePredictionCompactManaged;`)() as (settings: Record<string, unknown>) => boolean;
  const base = {
    relayProfilesEnabled: true,
    activeRelayId: "relay-a",
    activeRelayCodexProvider: "custom",
    nativePredictionsProvider: "custom",
    activeRelayProfilePublic: { id: "relay-a", aggregate: false, relayMode: "mixedApi", protocol: "responses" },
    relayProfiles: [{ id: "relay-a", modelRoutes: [] }],
  };
  assert.equal(managed(base), true);
  assert.equal(managed({ ...base, relayProfiles: [{ id: "relay-a", modelRoutes: [{ model: "gpt", targetRelayId: "relay-b" }] }] }), false);
  assert.equal(managed({ ...base, relayProfiles: [{ id: "relay-a", modelRoutes: [{ model: " ", targetRelayId: "relay-b" }, { model: "gpt", targetRelayId: " " }] }] }), true);
  assert.equal(managed({ ...base, activeRelayProfilePublic: { ...base.activeRelayProfilePublic, protocol: "chatCompletions" } }), false);
  assert.equal(managed({ ...base, activeRelayProfilePublic: { ...base.activeRelayProfilePublic, aggregate: true } }), false);
  assert.equal(managed({ ...base, nativePredictionsProvider: "other" }), false);
  assert.equal(managed({ ...base, relayProfiles: [] }), false);
  assert.match(builtins, /managed: codexPlusNativePredictionCompactManaged\(s\)/);
});

test("backend loads and saves publish only native prediction flags and the effective provider id", async () => {
  const extract = (fragment: string, name: string) => {
    const body = fragment.match(new RegExp(`^  async function ${name}\\([^]*?^  \\}`, "m"))?.[0];
    assert.ok(body, name);
    return body;
  };
  const publications: Array<Record<string, unknown>> = [];
  let response: Record<string, unknown> = {
    enhancementsEnabled: true, codexAppNativePredictions: true, nativePredictionsLocalApiConfigured: true,
    nativePredictionsProvider: "fixture",
    relayProfiles: [{ configContents: "private backend fixture" }],
  };
  const context = vm.createContext({
    window: {
      __CODEX_PLUS_TEST_SERVICE_TIER__: true,
      __codexPlusNativePredictions: { runtime: { update: (value: Record<string, unknown>) => publications.push({ ...value }) } },
    },
    codexPlusBackendSettings: { enhancementsEnabled: true },
    codexPlusBackendSettingsLoaded: false,
    codexPlusBackendSettingsSeq: 0,
    postJson: async () => response,
    refreshCodexPlusBackendToggles: () => {},
  });
  const setters = settingsPage.slice(settingsPage.indexOf("  async function setBackendSetting("), settingsPage.indexOf("  function syncCodexPlusBackendToggleButtons("));
  vm.runInContext([extract(serviceTier, "loadBackendSettingsState"), setters].join("\n"), context);
  assert.equal(await context.loadBackendSettingsState(), true);
  response = { ...response, codexAppNativePredictions: false };
  await context.setBackendSetting("codexAppNativePredictions", false);
  assert.deepEqual(publications, [
    { enhancementsEnabled: true, codexAppNativePredictions: true, nativePredictionsLocalApiConfigured: true, nativePredictionsProvider: "fixture" },
    { enhancementsEnabled: true, codexAppNativePredictions: false, nativePredictionsLocalApiConfigured: true, nativePredictionsProvider: "fixture" },
  ]);
});
