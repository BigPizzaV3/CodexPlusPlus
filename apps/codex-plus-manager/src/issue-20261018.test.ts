import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import { parseModelMetadataMap, synchronizeModelMetadataLiteSupport } from "./model-metadata.ts";
import { reasoningParameterMode, setModelReasoningParameterMode } from "./model-reasoning.ts";
import { pureApiImageGenerationEnabled, requestCompatibilityEnabled, settingsRequireLocalHelper, stripImageGenerationToolEnabled } from "./model-routes.ts";
import { APP_SOURCE_FILES, readAppSource } from "./app-source.test-helper.ts";

test("reasoning modes retain level drafts, round trip and require the helper only when opted in", () => {
  const original = JSON.stringify({ model: { custom: "kept", supported_reasoning_levels: [{ effort: "high" }] }, other: { custom: true } });
  const omitted = setModelReasoningParameterMode(original, "model", "omit");
  assert.equal(reasoningParameterMode(parseModelMetadataMap(omitted).model), "omit");
  assert.deepEqual(parseModelMetadataMap(omitted).model.supported_reasoning_levels, [{ effort: "high" }]);
  const reset = setModelReasoningParameterMode(omitted, "model", "auto");
  assert.deepEqual(JSON.parse(reset), JSON.parse(original));
  const profile = { id: "p", name: "p", protocol: "responses" as const, relayMode: "pureApi" as const, officialMixApiKey: false, modelMetadata: original, apiKey: "fixture-only", baseUrl: "https://example.test" };
  const settings = { activeRelayId: "p", relayProfilesEnabled: true, enhancementsEnabled: false, relayProfiles: [profile] };
  assert.equal(settingsRequireLocalHelper(settings), false);
  assert.equal(settingsRequireLocalHelper({ ...settings, relayProfiles: [{ ...profile, modelMetadata: omitted }] }), true);
  assert.equal(requestCompatibilityEnabled({ ...profile, strictResponsesReasoning: true }), true);
  assert.equal(requestCompatibilityEnabled({ ...profile, relayMode: "official", strictResponsesReasoning: true }), false);
  // #228：移除托管生图工具只对第三方 Responses 生效，并要求本地代理。
  const strip = { ...profile, modelMetadata: original, stripImageGenerationTool: true };
  assert.equal(stripImageGenerationToolEnabled(strip), true);
  assert.equal(settingsRequireLocalHelper({ ...settings, relayProfiles: [strip] }), true);
  assert.equal(stripImageGenerationToolEnabled({ ...strip, protocol: "chatCompletions" }), false);
  assert.equal(stripImageGenerationToolEnabled({ ...strip, relayMode: "official" }), false);
  assert.equal(stripImageGenerationToolEnabled({ ...strip, relayMode: "official", officialMixApiKey: true }), true);
  // #1433：纯 API 原生生图只对纯 API 供应商生效，并要求本地代理。
  const imageGen = { ...profile, modelMetadata: original, pureApiImageGeneration: true };
  assert.equal(pureApiImageGenerationEnabled(imageGen), true);
  const imageGenChat = { ...imageGen, protocol: "chatCompletions" as const };
  assert.equal(pureApiImageGenerationEnabled(imageGenChat), true);
  assert.equal(settingsRequireLocalHelper({ ...settings, relayProfiles: [imageGen] }), true);
  const imageGenOfficial = { ...imageGen, relayMode: "official" as const, officialMixApiKey: true };
  assert.equal(pureApiImageGenerationEnabled(imageGenOfficial), false);
  const imageGenAggregate = { ...imageGen, relayMode: "aggregate" as const };
  assert.equal(pureApiImageGenerationEnabled(imageGenAggregate), false);
  const imageGenOff = { ...profile, modelMetadata: original };
  assert.equal(pureApiImageGenerationEnabled(imageGenOff), false);
});

test("Lite controls edit one selected model and preserve the rest of an imported document", () => {
  const original = { models: [{ slug: "one", custom: 42 }, { slug: "two", use_responses_lite: false }] };
  const changed = synchronizeModelMetadataLiteSupport(JSON.stringify(original), "one", "supported");
  assert.ok(changed);
  assert.equal(changed.preview.metadata.use_responses_lite, true);
  assert.deepEqual(JSON.parse(changed.document).models[1], original.models[1]);
  const reset = synchronizeModelMetadataLiteSupport(changed.document, "one", "inherit");
  assert.ok(reset);
  assert.deepEqual(JSON.parse(reset.document), original);
  assert.equal(synchronizeModelMetadataLiteSupport('{"models":[{"slug":"one"},{"slug":"one"}]}', "one", "supported"), null);
});

test("language switches notify React without reload or storing drafts", async () => {
  const source = readFileSync(new URL("./i18n.ts", import.meta.url), "utf8");
  const saved = new Map(); let reloads = 0; let calls = 0;
  const exports: Record<string, any> = {};
  const context = vm.createContext({ exports, require: (id: string) => id === "./i18n-zh-tw"
    ? { TW_PLAIN: { "概览": "概覽" }, TW_TEMPLATE: {} }
    : { EN_PLAIN: { "概览": "Overview" }, EN_BACKEND: {}, EN_BACKEND_PATTERNS: [], EN_TEMPLATE: {} },
    window: { localStorage: { getItem: (k: string) => saved.get(k), setItem: (k: string, v: string) => saved.set(k, v) }, location: { reload: () => { reloads++; } } } });
  vm.runInContext(ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 } }).outputText, context);
  const unsubscribe = exports.subscribeLanguage(() => { calls++; });
  assert.equal(exports.t("概览"), "概览");
  // 繁中词典尚未到达就选回简中，旧请求不能覆盖最后一次选择或写入设置。
  const pending = exports.setLanguage("zh-TW");
  await exports.setLanguage("zh");
  await pending;
  assert.equal(exports.getLanguage(), "zh");
  assert.equal(calls, 0);
  assert.equal(saved.size, 0);
  // 英文词典按需加载：切换先等词典到了再通知界面。
  await exports.setLanguage("en"); assert.equal(exports.t("概览"), "Overview");
  await exports.setLanguage("en"); assert.equal(calls, 1);
  await exports.setLanguage("zh"); assert.equal(exports.t("概览"), "概览");
  unsubscribe(); await exports.setLanguage("en"); assert.equal(calls, 2);
  await exports.setLanguage("zh-TW");
  assert.equal(exports.t("概览"), "概覽");
  assert.equal(exports.intlLocale(), "zh-TW");
  assert.equal(saved.get("codex-plus-lang"), "zh-TW");
  // 托盘从其他窗口同步语言，不能把较早请求的语言回写给主窗口。
  saved.set("codex-plus-lang", "en");
  await exports.syncStoredLanguage("theme");
  assert.equal(exports.getLanguage(), "zh-TW");
  const incoming = exports.syncStoredLanguage("codex-plus-lang");
  saved.set("codex-plus-lang", "zh");
  await exports.syncStoredLanguage();
  await incoming;
  assert.equal(exports.getLanguage(), "zh");
  await exports.setLanguage("en", false);
  assert.equal(exports.t("概览"), "Overview");
  assert.equal(saved.get("codex-plus-lang"), "zh");
  assert.equal(reloads, 0);
  assert.deepEqual([...saved.keys()], ["codex-plus-lang"]);
  const app = readAppSource();
  assert.match(app, /useSyncExternalStore\(subscribeLanguage, getLanguage, getLanguage\)/);
  for (const name of [...APP_SOURCE_FILES, "components/ProviderPresetSelector.tsx"]) {
    const isApp = name !== "components/ProviderPresetSelector.tsx";
    const file = ts.createSourceFile(name, readFileSync(new URL(`./${name}`, import.meta.url), "utf8"), ts.ScriptTarget.Latest, true);
    const visit = (node: ts.Node) => {
      if (ts.isCallExpression(node) && node.expression.getText(file) === "t") {
        let p: ts.Node | undefined = node.parent; let lazy = false;
        while (p && !ts.isSourceFile(p)) { if (ts.isFunctionLike(p)) { lazy = true; break; } p = p.parent; }
        // 默认供应商名称是配置数据，保持创建时快照；导航/提示标签才需动态翻译。
        const defaultName = node.arguments[0] && ts.isStringLiteral(node.arguments[0]) && node.arguments[0].text === "默认中转";
        if (isApp && defaultName) assert.ok(ts.isPropertyAssignment(node.parent), "配置名称不能变成动态 getter");
        const dataSnapshot = isApp && ts.isPropertyAssignment(node.parent)
          && node.parent.name.getText(file) === "name" && defaultName;
        assert.equal(lazy || dataSnapshot, true, `${name} contains a frozen UI label`);
      }
      ts.forEachChild(node, visit);
    }; visit(file);
  }
});
