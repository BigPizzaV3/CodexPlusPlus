// 聚合模式共享池供应商「最大输出 tokens」：
// - 输入解析与校验（空串 = 沿用默认；支持正整数及 8k / 64k / 1M 写法；0、负数、超上限或非法文本拦截）
// - ProviderDraft / providerInput 双向转换（空串提交 0 清除、未携带省略、非法值拦在 validateProviderDraft）
// - 窗口弹窗按部分模型保存时，保留未列出模型的 modelMaxOutputTokens
// - ProviderFormDialog / ProviderWindowsDialog / GatewayProviders / CodexPoolEditHost 接线与英/繁词条完备
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  parseMaxOutputTokens,
  providerDraftFromEntry,
  providerDraftFromPreset,
  providerInput,
  validateProviderDraft,
  withUnlistedMaxOutputTokens,
  type GatewayPoolEntry,
} from "./gateway-model.ts";
import { EN_PLAIN, EN_TEMPLATE } from "./i18n-en.ts";
import { TW_PLAIN, TW_TEMPLATE } from "./i18n-zh-tw.ts";

const read = (name: string) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");

test("最大输出 tokens 解析：空串沿用默认，支持正整数与 k/M 写法，非法值返回 NaN", () => {
  assert.equal(parseMaxOutputTokens(""), null);
  assert.equal(parseMaxOutputTokens("   "), null);
  assert.equal(parseMaxOutputTokens("8192"), 8192);
  assert.equal(parseMaxOutputTokens("64000"), 64000);
  assert.equal(parseMaxOutputTokens("8k"), 8000);
  assert.equal(parseMaxOutputTokens("64K"), 64000);
  assert.equal(parseMaxOutputTokens("1.5k"), 1500);
  assert.equal(parseMaxOutputTokens("1M"), 1000000);
  assert.equal(parseMaxOutputTokens("2M"), 2000000);
  for (const bad of ["0", "-100", "2500000", "3M", "abc", "8192 tokens", "16g"]) {
    assert.ok(Number.isNaN(parseMaxOutputTokens(bad)), `expected NaN for ${bad}`);
  }
});

test("ProviderDraft 与 providerInput 正确往返 maxOutputTokens 并校验非法值", () => {
  const entry: GatewayPoolEntry = {
    id: "claude-relay",
    name: "Claude Relay",
    baseUrl: "https://relay.example.com",
    protocol: "anthropicMessages",
    official: false,
    models: ["claude-sonnet-4-6"],
    keyCount: 1,
    maxOutputTokens: 16384,
  };
  const draft = providerDraftFromEntry(entry);
  assert.equal(draft.maxOutputTokens, "16384");
  assert.equal(validateProviderDraft(draft, true), null);
  assert.equal(providerInput(draft).maxOutputTokens, 16384);

  // 清空输入框时传 0 告知后端清除，而不是静默保留旧值。
  const cleared = { ...draft, maxOutputTokens: "" };
  assert.equal(validateProviderDraft(cleared, true), null);
  assert.equal(providerInput(cleared).maxOutputTokens, 0);

  // 支持 k 写法并在提交时换算为整数。
  const shortForm = { ...draft, maxOutputTokens: "32k" };
  assert.equal(validateProviderDraft(shortForm, true), null);
  assert.equal(providerInput(shortForm).maxOutputTokens, 32000);

  // 非法输入在保存前拦截。
  const invalid = { ...draft, maxOutputTokens: "0" };
  assert.equal(
    validateProviderDraft(invalid, true),
    "最大输出 tokens 要写成正整数，或 8k / 64k 这样的写法",
  );

  // 预设草稿默认留空，不强行写入非零上限。
  const presetDraft = providerDraftFromPreset(null);
  assert.equal(presetDraft.maxOutputTokens, "");
  assert.equal(providerInput(presetDraft).maxOutputTokens, 0);
});

test("编辑弹窗按部分模型保存最大输出 tokens 时，保留未列出模型的原有配置", () => {
  const entry = {
    modelMaxOutputTokens: { "hidden-a": 16384, "shown-b": 8192 },
    maxOutputTokens: 4096,
  } as unknown as GatewayPoolEntry;
  const merged = withUnlistedMaxOutputTokens(entry, ["shown-b", "new-c"], {
    models: { "shown-b": 32768, "new-c": 12000 },
    fallback: 8192,
  });
  assert.deepEqual(merged, {
    models: { "hidden-a": 16384, "shown-b": 32768, "new-c": 12000 },
    fallback: 8192,
  });
  assert.deepEqual(
    withUnlistedMaxOutputTokens({} as GatewayPoolEntry, ["a"], { models: { a: 8192 }, fallback: null }),
    { models: { a: 8192 }, fallback: null },
  );
});

test("供应商编辑弹窗、窗口弹窗与宿主都已接通最大输出 tokens，且英/繁词条齐全", () => {
  const form = read("ProviderFormDialog.tsx");
  assert.match(form, /t\("最大输出 tokens"\)/);
  assert.match(form, /draft\.maxOutputTokens/);
  assert.match(form, /draft\.protocol === "anthropicMessages" \? "8192"/);

  const windows = read("ProviderWindowsDialog.tsx");
  assert.match(windows, /t\("最大输出 tokens"\)/);
  assert.match(windows, /parseMaxOutputTokens\(maxOutputs\[FALLBACK\]/);
  assert.match(windows, /invalidMaxOutput\.length > 0/);

  const providers = read("GatewayProviders.tsx");
  assert.match(providers, /maxOutputTokens: withUnlistedMaxOutputTokens\(editingEntry, formWindows, maxOutputTokens\)/);
  assert.match(providers, /"save_gateway_provider_windows", \{\s*id: entry\.id, windows: modelWindows, fallback, autoCompact, maxOutputTokens, synced, original: providerWindowSnapshot\(entry\)/);

  const host = read("CodexPoolEditHost.tsx");
  assert.match(host, /maxOutputTokens: withUnlistedMaxOutputTokens\(entry, formWindows, maxOutputTokens\)/);
  assert.match(host, /"save_gateway_provider_windows", \{\s*id: entry\.id, windows: modelWindows, fallback, autoCompact, maxOutputTokens, synced, original: providerWindowSnapshot\(entry\)/);

  const plainKeys = [
    "最大输出 tokens",
    "可选，留空沿用默认",
    "留空按默认",
    "单次回复最大输出 tokens，如 8192、64k；留空沿用默认",
    "最大输出 tokens 要写成正整数，或 8k / 64k 这样的写法",
    "留空的模型用「其它模型」那一行；都不填就用模型自带的资料。最大输出 tokens 和自动压缩阈值均可按模型填写，留空沿用默认。",
  ];
  for (const key of plainKeys) {
    assert.ok(EN_PLAIN[key], `i18n-en.ts 缺少 EN_PLAIN["${key}"]`);
    assert.ok(TW_PLAIN[key], `i18n-zh-tw.ts 缺少 TW_PLAIN["${key}"]`);
  }
  assert.ok(EN_TEMPLATE["最大输出 {0}"], `i18n-en.ts 缺少 EN_TEMPLATE["最大输出 {0}"]`);
  assert.ok(TW_TEMPLATE["最大输出 {0}"], `i18n-zh-tw.ts 缺少 TW_TEMPLATE["最大输出 {0}"]`);
});
