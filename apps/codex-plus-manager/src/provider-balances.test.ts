import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import {
  PROVIDER_BALANCE_TTL_MS,
  cachedProviderBalances,
  loadProviderBalances,
  providerBalanceFor,
  providerBalancesFresh,
  resetProviderBalancesForTest,
  subscribeProviderBalances,
} from "./provider-balances.ts";

const deepseek = { providerId: "deepseek", provider: "DeepSeek", baseUrl: "https://api.deepseek.com", amount: 14.6, currency: "CNY", error: null };

test("厂商余额：几张卡片同时要只查一次，之后在有效期内用缓存（#2793）", async () => {
  resetProviderBalancesForTest();
  let calls = 0;
  let release!: () => void;
  const gate = new Promise<void>((resolve) => { release = resolve; });
  const loader = async () => {
    calls += 1;
    await gate;
    return { status: "ok", balances: [deepseek] };
  };
  const first = loadProviderBalances(loader);
  const second = loadProviderBalances(loader);
  release();
  assert.deepEqual(await first, [deepseek]);
  assert.deepEqual(await second, [deepseek]);
  assert.equal(calls, 1);

  await loadProviderBalances(loader);
  assert.equal(calls, 1, "有效期内不重查");
  await loadProviderBalances(loader, { force: true });
  assert.equal(calls, 2, "点刷新强制重查");
});

test("厂商余额：「用量」页只要查过就用缓存，查不到时保留上次的结果，并通知订阅者", async () => {
  resetProviderBalancesForTest();
  const seen: number[] = [];
  const unsubscribe = subscribeProviderBalances((balances) => seen.push(balances.length));
  await loadProviderBalances(async () => ({ balances: [deepseek] }));
  const cache = cachedProviderBalances();
  cache.at -= PROVIDER_BALANCE_TTL_MS * 10;
  let calls = 0;
  await loadProviderBalances(async () => { calls += 1; return { balances: [] }; }, { maxAge: null });
  assert.equal(calls, 0);
  const kept = await loadProviderBalances(async () => { throw new Error("offline"); }, { force: true });
  assert.deepEqual(kept, [deepseek]);
  assert.deepEqual(seen, [1, 1]);
  assert.equal(cachedProviderBalances().at, cache.at);
  assert.equal(cachedProviderBalances().failed, true);
  assert.equal(providerBalancesFresh(cachedProviderBalances(), cache.at + 1), false);
  assert.deepEqual(await loadProviderBalances(async () => ({ status: "failed", balances: [] })), [deepseek]);
  assert.deepEqual(await loadProviderBalances(async () => ({ status: "ok", balances: [] }), { maxAge: null }), []);
  assert.ok(!cachedProviderBalances().failed);
  assert.deepEqual(seen, [1, 1, 1, 0]);
  unsubscribe();
});

test("首次读取失败不会缓存成成功的空列表，再次进入用量页会重试", async () => {
  resetProviderBalancesForTest();
  await loadProviderBalances(async () => { throw new Error("offline"); });
  assert.deepEqual(cachedProviderBalances(), { balances: null, at: 0, failed: true });
  const balances = await loadProviderBalances(async () => ({ balances: [deepseek] }), { maxAge: null });
  assert.deepEqual(balances, [deepseek]);
  assert.ok(!cachedProviderBalances().failed);
});

test("厂商余额：按供应商 id 取，缓存新鲜度按时间算", () => {
  assert.equal(providerBalanceFor([deepseek], "deepseek"), deepseek);
  assert.equal(providerBalanceFor([deepseek], "kimi"), null);
  assert.equal(providerBalanceFor(null, "deepseek"), null);
  assert.equal(providerBalancesFresh({ balances: [], at: 1000 }, 1000 + PROVIDER_BALANCE_TTL_MS - 1), true);
  assert.equal(providerBalancesFresh({ balances: [], at: 1000 }, 1000 + PROVIDER_BALANCE_TTL_MS), false);
  assert.equal(providerBalancesFresh({ balances: null, at: 1000 }, 1000), false);
});

const providers = readFileSync(new URL("./GatewayProviders.tsx", import.meta.url), "utf8");
const billingLine = readFileSync(new URL("./RelayBillingLine.tsx", import.meta.url), "utf8");
const usage = readFileSync(new URL("./GatewayUsage.tsx", import.meta.url), "utf8");
const extras = readFileSync(new URL("./ProviderExtrasDialog.tsx", import.meta.url), "utf8");
const lib = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
const commands = readFileSync(new URL("../src-tauri/src/gateway_commands.rs", import.meta.url), "utf8");

test("DeepSeek 等厂商的卡片余额和「用量」页共用一份查询，样式与中转站余额一致", () => {
  assert.match(providers, /useProviderBalance\(entry\.id, enabled && Boolean\(entry\.balanceApi\)\)/);
  // 余额只在名字下面那一行显示一次（ProviderRowReadings），右边只留刷新入口。
  assert.doesNotMatch(providers, /ProviderBalancePoolBadge|RelayBillingPoolBadge|RelayBillingPoolLabel/);
  assert.match(providers, /if \(entry\.balanceApi\) vendorBalance\.refresh\(\);/);
  assert.match(readFileSync(new URL("./ProviderRowReadings.tsx", import.meta.url), "utf8"), /useProviderBalance\(entry\?\.id \?\? "", /);
  // 卡片和「用量」页都走共享缓存，不各自直接调后端。
  assert.match(billingLine, /loadProviderBalances\(\(\) => invoke<[^>]+>\("load_gateway_balances"\), \{ force \}\)/);
  assert.match(usage, /loadProviderBalances\(\r?\n?\s*\(\) => invoke<[^>]+>\("load_gateway_balances"\),\r?\n?\s*\{ force, maxAge: null \},/);
  assert.doesNotMatch(usage, /memo\.balances/);
  assert.match(commands, /balance_api: codex_plus_core::gateway::balance::has_balance_api\(relay\),/);
});

test("new-api 访问令牌：详情里可设置，弹窗用密码框、只显示打码，命令已注册", () => {
  assert.match(providers, /billing\.probe\?\.platform === "newapi" \|\| Boolean\(entry\.newapiAccess\)/);
  assert.match(providers, /"save_gateway_provider_newapi_access", \{ id: entry\.id, token, userId, clear \}/);
  assert.match(providers, /<code className="gw-chip">\{entry\.newapiAccess\.masked\}<\/code>/);
  assert.match(extras, /export function ProviderNewApiAccessDialog[\s\S]*?className="gw-modal-backdrop gw-portal"[\s\S]*?type=\{showToken \? "text" : "password"\}/);
  assert.match(lib, /gateway_commands::save_gateway_provider_newapi_access,/);
  // 没配置时悬停提示说明配置后可显示余额。
  assert.match(billingLine, /配置访问令牌后可显示余额/);
});

test("new-api 访问令牌：入口在共享供应商编辑弹窗里，管理器各处打开的弹窗都能填（#3330）", () => {
  const host = readFileSync(new URL("./CodexPoolEditHost.tsx", import.meta.url), "utf8");
  const form = readFileSync(new URL("./ProviderFormDialog.tsx", import.meta.url), "utf8");
  const relayEditor = readFileSync(new URL("./RelayEditor.tsx", import.meta.url), "utf8");
  // 行组件：按识别结果和已存令牌决定显示，识别结果和行上读数共用缓存键；已存的只显示打码。
  assert.match(extras, /export function ProviderNewApiAccessField[\s\S]*?useRelayBillingProbe\(\s*relayBillingGatewayCacheKey\(entry\)/);
  assert.match(extras, /newApiAccessVisibility\(entry, probe\?\.platform\)/);
  assert.match(extras, /<code className="gw-chip">\{saved\.masked\}<\/code>/);
  assert.match(extras, /<ProviderNewApiAccessDialog/);
  // 令牌弹窗叠在编辑弹窗（也是 form）上：提交不能冒泡到外层表单。
  assert.match(extras, /export function ProviderNewApiAccessDialog[\s\S]*?event\.preventDefault\(\);[\s\S]*?event\.stopPropagation\(\);/);
  // 「常规」页：接在 API Key 下面；引用直连的只有价格 / 代理 / 限速，放在价格页。
  assert.match(host, /"save_gateway_provider_newapi_access",\s*\{ id: entry\.id, token, userId, clear \}/);
  assert.match(host, /accessField=\{accessField\("field"\)\}/);
  assert.match(host, /accessField=\{dialog\.kind === "price" && tabScope === "gateway" \? accessField\("section"\) : undefined\}/);
  assert.match(form, /\{editing \? accessField : null\}/);
  assert.match(extras, /\{section === "price" \? accessField : \(/);
  // Codex 直连供应商（带网关引用）的编辑弹窗：价格页下面。
  assert.match(relayEditor, /"save_gateway_provider_newapi_access", \{ id: poolEntry\.id, token, userId, clear \}/);
  assert.match(relayEditor, /<ProviderNewApiAccessField [^>]*entry=\{poolEntry\} onSave=\{saveNewApiAccess\} variant="section" \/>/);
  // 悬停提示指向的位置要存在。
  assert.match(billingLine, /打开这个供应商的编辑弹窗，在「访问令牌」里填写/);
});
