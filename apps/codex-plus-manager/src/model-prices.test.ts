import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { providerInput, providerDraftFromEntry, providerDraftFromPreset, type GatewayPoolEntry } from "./gateway-model.ts";
import { applyPublicPrices, modelPricesFromRows, priceFromRow, priceRowFrom, priceRowsWithCurrency } from "./provider-form-model.ts";

test("价格按模型填：只提交填了的行，「其它模型」单独作为默认价", () => {
  const rows = {
    "claude-opus": { input: "15", cached: "1.5", output: "75" },
    "claude-haiku": { input: "", cached: "", output: "" },
    "claude-sonnet": { input: "3", cached: "abc", output: "15" },
  };
  assert.deepEqual(modelPricesFromRows(rows, "USD"), {
    "claude-opus": { currency: "USD", input: 15, cachedInput: 1.5, output: 75 },
    "claude-sonnet": { currency: "USD", input: 3, cachedInput: 0, output: 15 },
  });
  assert.equal(priceFromRow({ input: "0", cached: "", output: "" }, "USD"), null);
  assert.deepEqual(priceRowFrom({ currency: "CNY", input: 2, cachedInput: 0.5, output: 8 }), { input: "2", cached: "0.5", output: "8", currency: "CNY" });
});

test("常规改名保留其它模型 Fast 价，部分命中公开价保留每行币种和倍率", () => {
  const price = { currency: "CNY", input: 10, cachedInput: 4, output: 20, fastMultiplier: 2 };
  const entry = { name: "A", baseUrl: "", models: ["a", "b"], price: { ...price, fastInput: 12 } } as GatewayPoolEntry;
  assert.deepEqual(providerInput({ ...providerDraftFromEntry(entry), name: "B" }).price, entry.price);
  const rows = { a: priceRowFrom(price), b: priceRowFrom(price), "": priceRowFrom(price) };
  const match = { providerId: "example", providerName: "Example", modelId: "a", currency: "USD", input: 1, cachedInput: 0.5, output: 2 };
  const next = applyPublicPrices(rows, [["a", match]]);
  assert.deepEqual(modelPricesFromRows(next, "USD"), {
    a: { currency: "USD", input: 1, cachedInput: 0.5, output: 2, fastMultiplier: 2 }, b: price, "": price,
  });
  assert.equal(priceFromRow(priceRowsWithCurrency(next, "CNY").a, "USD")?.currency, "CNY");
});

test("编辑供应商不带 modelPrices（后端保留原来的）；新添加时带上自动查到的", () => {
  const draft = providerDraftFromPreset(null);
  assert.equal(providerInput(draft).modelPrices, null);
  const priced = { ...draft, modelPrices: { m: { currency: "USD", input: 1, cachedInput: 0, output: 2 } } };
  assert.deepEqual(providerInput(priced).modelPrices, priced.modelPrices);
});

test("价格弹窗按模型列出，提交 modelPrices", () => {
  const dialog = readFileSync(new URL("./ProviderExtrasDialog.tsx", import.meta.url), "utf8");
  // 按模型一行；模型多时可搜索，列的是筛过的。
  assert.match(dialog, /filterModels\(models, query, \(model\) => model\)/);
  assert.match(dialog, /shownModels\.map\(\(model\) => row\(model/);
  assert.match(dialog, /lookup_model_prices", \{ baseUrl, models \}/);
  const providers = readFileSync(new URL("./GatewayProviders.tsx", import.meta.url), "utf8");
  assert.match(providers, /"save_gateway_provider_extras", args/);
  assert.match(providers, /id: entry\.id, price: nextPrice, modelPrices/);
});
