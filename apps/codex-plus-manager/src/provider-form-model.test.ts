import assert from "node:assert/strict";
import test from "node:test";
import type { ProviderDraft } from "./gateway-model.ts";
import { addModel, autoFetchModelsKey, externalApiEndpoint, modelClientSearch, defaultModel, draftKeys, draftWithPrice, formatPrice, hasPrice, removeModel, withModels } from "./provider-form-model.ts";

const draft = (patch: Partial<ProviderDraft> = {}): ProviderDraft => ({
  name: "X", baseUrl: "https://x", keys: "", protocol: "chatCompletions", model: "", modelList: "",
  priceCurrency: "CNY", priceInput: "", priceCached: "", priceOutput: "", proxy: "", ...patch,
});

test("默认模型：选中的在列表里就用它，否则用第一个", () => {
  assert.equal(defaultModel(draft({ modelList: "a\nb", model: "b" })), "b");
  assert.equal(defaultModel(draft({ modelList: "a\nb", model: "zzz" })), "a");
  assert.equal(defaultModel(draft({ modelList: "", model: "solo" })), "solo");
});

test("增删模型去重；删掉默认模型后回到第一个", () => {
  let next = addModel(draft({ modelList: "a" }), "b\na");
  assert.equal(next.modelList, "a\nb");
  next = { ...next, model: "b" };
  next = removeModel(next, "b");
  assert.equal(next.model, "");
  assert.equal(defaultModel(next), "a");
  assert.equal(withModels(draft({ model: "keep" }), ["x", "keep"]).model, "keep");
});

test("Key 按行拆，至少一行", () => {
  assert.deepEqual(draftKeys(draft()), [""]);
  assert.deepEqual(draftKeys(draft({ keys: "k1\nk2" })), ["k1", "k2"]);
});

test("价格：按匹配结果填美元，数字最多四位小数", () => {
  const next = draftWithPrice(draft(), { providerId: "deepseek", providerName: "DeepSeek", modelId: "m", currency: "USD", input: 0.15, cachedInput: 0.0030001, output: 0.6 });
  assert.deepEqual([next.priceCurrency, next.priceInput, next.priceCached, next.priceOutput], ["USD", "0.15", "0.003", "0.6"]);
  assert.equal(hasPrice(next), true);
  assert.equal(hasPrice(draft({ priceInput: "0" })), false);
  assert.equal(formatPrice(3), "3");
});

test("客户端积分名称只引导至用户自带的 API，普通供应商搜索和获取方式不变", () => {
  for (const search of [" WorkBuddy ", "workbuddy-ai", "work buddy code", "codebuddy"]) {
    assert.equal(modelClientSearch(search), "WorkBuddy");
  }
  for (const search of ["TRAE", "trae cn", "Trae-IDE", "TRAE CLI", "trae solo"]) {
    assert.equal(modelClientSearch(search), "TRAE");
  }
  for (const search of ["", "buddy", "SuperTRAE", "WorkBuddy API Service", "https://trae.cn"]) {
    assert.equal(modelClientSearch(search), null);
  }
  const valid = {
    editing: false, subscriptionEditing: false, baseUrl: "https://api.example.com/v1",
    protocol: "chatCompletions", firstKey: "fixture-key", initialFirstKey: "",
  };
  assert.ok(autoFetchModelsKey(valid));
  assert.equal(autoFetchModelsKey({ ...valid, manualOnly: true }), null);
});

test("只从自定义模型的 HTTPS 完整端点识别协议和基础地址，不提取账户、查询串或本机网关配置", () => {
  const baseUrl = "https://api.example.com:8443/prefix/v1";
  const suffixes = [["chat/completions", "chatCompletions"], ["messages", "anthropicMessages"], ["responses", "responses"]];
  for (const [suffix, protocol] of suffixes) {
    assert.deepEqual(externalApiEndpoint(baseUrl + "/" + suffix + "/"), { baseUrl, protocol });
  }
  assert.deepEqual(externalApiEndpoint(baseUrl + "/Chat/Completions"), { baseUrl, protocol: "chatCompletions" });
  assert.deepEqual(externalApiEndpoint(baseUrl + "/MESSAGES/"), { baseUrl, protocol: "anthropicMessages" });
  assert.deepEqual(externalApiEndpoint(baseUrl + "/Responses"), { baseUrl, protocol: "responses" });
  const geminiBase = "https://generativelanguage.googleapis.com/v1beta";
  assert.deepEqual(
    externalApiEndpoint(geminiBase + "/models/gemini-2.5-flash:generateContent"),
    { baseUrl: geminiBase, protocol: "gemini" },
  );
  assert.deepEqual(
    externalApiEndpoint(geminiBase + "/models/gemini-2.5-pro:streamGenerateContent/"),
    { baseUrl: geminiBase, protocol: "gemini" },
  );
  for (const invalid of [
    baseUrl, baseUrl + "/messages/list", baseUrl + "/responses?apiKey=test", baseUrl + "/responses#test",
    geminiBase + "/models", geminiBase + "/models/gemini-2.5-flash", geminiBase + "/models/gemini-2.5-flash:countTokens",
    "https://user:password@api.example.com/v1/messages", "http://example.com/v1/responses",
    "https://127.0.0.1:57321/gw/claude/v1/messages", "https://localhost/v1/messages",
    "https://[::1]/v1/messages", "https://127.1/responses", "https://bad host/messages",
    '{"url":"https://api.example.com/v1/responses"}', "login-token",
  ]) assert.equal(externalApiEndpoint(invalid), null);
});
