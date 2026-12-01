import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const read = (name: string) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");

test("Key 数量用图标 + 数字，不写「N 个 Key」这种句子", () => {
  // ProviderRowReadings.tsx 的副标题显示在本地服务页、概览、Codex / Claude 列表和「挑选」弹层上。
  for (const name of ["GatewayProviders.tsx", "GatewayPage.tsx", "HubOverview.tsx", "ProviderRowReadings.tsx"]) {
    assert.doesNotMatch(read(name), /tf\("\{0\} 个 Key/, name);
  }
  // 副标题里的 Key 数走 KeyCount，账号数和分配方式照旧写字；也不借道 credentialSummary 把「N 个 Key」带进来。
  const readings = read("ProviderRowReadings.tsx");
  assert.match(readings, /<KeyCount count=\{keys\} \/>/);
  assert.match(readings, /entry\.account \? credentialSummary\(entry, payload\) : ""/);
  assert.match(read("GatewayPage.css"), /:is\(\.shell, \.gw-portal\) \.gw-key-count svg/);
  assert.match(read("gateway-ui.tsx"), /export function KeyCount[\s\S]*?<KeyRound/);
});

test("订阅账号显示套餐", () => {
  const providers = read("GatewayProviders.tsx");
  // 套餐写在名字下面的副标题里（providerRowSubtitle → codexProviderPlan），右边状态列不再重复一遍。
  assert.match(providers, /providerRowSubtitle\(entry, payload\)/);
  assert.match(read("ProviderRowReadings.tsx"), /codexProviderPlan\(entry\)/);
  assert.doesNotMatch(providers, /entry\.account && entry\.plan \? entry\.plan/);
  assert.match(providers, /entry\.account \? t\("套餐"\) : "Key"/);
});
