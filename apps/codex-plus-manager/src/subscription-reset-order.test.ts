import assert from "node:assert/strict";
import test from "node:test";
import { action, entry, find, gatewayData, gatewayUI } from "./gateway-ui.test-helper.ts";
import { orderSubscriptionSlots, subscriptionResetPreview, subscriptionResetRank } from "./subscription-reset-order.ts";
import { bindingFromDraft, blankBinding, draftFromBinding, type GatewayPayload, type GatewayPoolEntry } from "./gateway-model.ts";

const now = 10_000_000;
function account(id: string, delay: number | null, weeklyUsed = 20): GatewayPoolEntry {
  return { id, account: "chatgpt", enabled: true, quota: {
    updatedAtMs: now, windowsComplete: true, windows: [
      { windowMinutes: 300, usedPercent: 30, resetsAtMs: delay === null ? null : now + delay },
      { windowMinutes: 10080, usedPercent: weeklyUsed, resetsAtMs: now + 86_400_000 },
    ],
  } } as GatewayPoolEntry;
}

test("官方订阅按可用性和5h重置排序，API与关闭账号的位置保持不动", () => {
  const late = account("late", 3_600_000);
  const api = { id: "api" } as GatewayPoolEntry;
  const unknown = account("unknown", null);
  const weeklyBlocked = account("weekly-blocked", 1_000, 100);
  const early = account("early", 1_800_000);
  const disabled = { ...account("disabled", 500), enabled: false };
  const input = [late, api, weeklyBlocked, disabled, unknown, early];
  const sorted = orderSubscriptionSlots(input, now);
  assert.deepEqual(sorted.map(entry => entry.id), ["early", "api", "late", "disabled", "unknown", "weekly-blocked"]);
  assert.equal(input[0], late, "视图排序不改原始配置顺序");
});

test("过期或陈旧读数不假定恢复，重置时间相同保持原顺序", () => {
  assert.deepEqual(subscriptionResetRank(account("expired", 0), now), [1, Infinity]);
  const stale = account("stale", 1_000);
  stale.quota!.updatedAtMs = now - 601_000;
  assert.deepEqual(subscriptionResetRank(stale, now), [1, Infinity]);
  const items = [account("a", 1_000), account("b", 1_000)];
  assert.deepEqual(orderSubscriptionSlots(items, now), items);
});

function previewPayload(): GatewayPayload {
  const pool = [account("late", 3_600_000), account("early", 1_800_000)];
  const binding = { ...blankBinding(), model: "test/model", subscriptionResetPriority: true };
  return {
    gateway: { bindings: { codex: binding } }, pool,
    autoGroups: [{ name: binding.model, mode: "inOrder", hidden: false,
      members: pool.map(entry => ({ model: `${entry.id}/${binding.model}`, weight: 1 })) }],
  } as GatewayPayload;
}

test("保存接入设置保留读回的订阅偏好，旧配置和关闭状态不排序", () => {
  const payload = previewPayload();
  const binding = payload.gateway.bindings.codex!;
  binding.officialContextPreset = 500_000;
  const saved = bindingFromDraft(draftFromBinding(binding), binding);
  assert.equal(saved.officialContextPreset, 500_000);
  assert.equal(saved.subscriptionResetPriority, true);
  payload.gateway.bindings.codex = saved;
  assert.deepEqual(subscriptionResetPreview(payload, now)?.entries.map(entry => entry.id), ["early", "late"]);
  assert.deepEqual(payload.pool.map(entry => entry.id), ["late", "early"]);
  saved.subscriptionResetPriority = false;
  assert.equal(subscriptionResetPreview(payload, now), null);
  delete saved.subscriptionResetPriority;
  assert.equal(subscriptionResetPreview(payload, now), null);
});

test("预览只覆盖启用的依次自动组，遵守成员排除、Stop 和放行槽位数量", () => {
  const payload = previewPayload();
  const group = payload.autoGroups![0];
  const binding = payload.gateway.bindings.codex!;
  for (const mode of ["weighted", "rotate", "manual", "fast", "usage"] as const) {
    group.mode = mode;
    assert.equal(subscriptionResetPreview(payload, now), null);
  }
  group.mode = "inOrder";
  group.hidden = true;
  assert.equal(subscriptionResetPreview(payload, now), null);
  group.hidden = false;
  binding.poolExclude = ["early"];
  assert.equal(subscriptionResetPreview(payload, now), null);
  binding.poolExclude = [];
  const blocked = account("blocked", 1_000);
  blocked.subscriptionPolicy = { defaultUsedPercentLimit: 0, onLimit: "stop" };
  payload.pool.unshift(blocked);
  group.members.unshift({ model: "blocked/test/model", weight: 1 });
  assert.equal(subscriptionResetPreview(payload, now), null);
  blocked.subscriptionPolicy.onLimit = "nextPermitted";
  assert.deepEqual(subscriptionResetPreview(payload, now)?.entries.map(entry => entry.id), ["early", "late"]);
  payload.gateway.autoModels = false;
  assert.equal(subscriptionResetPreview(payload, now), null);
});

test("一家多个账号时按放行账号的重置时间预览，主账号受限不影响其它账号", () => {
  const payload = previewPayload();
  const entry = payload.pool[0];
  entry.subscriptionPolicy = { onLimit: "stop" };
  entry.subscriptionBlockReason = "主账号已受限";
  entry.credentials = [
    { id: "primary", kind: "account", quota: entry.quota },
    { id: "second", kind: "account", quota: account("second", 300_000).quota },
  ] as GatewayPoolEntry["credentials"];
  assert.deepEqual(subscriptionResetRank(entry, now), [0, now + 300_000]);
  assert.deepEqual(subscriptionResetPreview(payload, now)?.entries.map(item => item.id), ["late", "early"]);
});

test("聚合页的上下文档位和重置排序使用独立的状态与保存命令", () => {
  const ui = gatewayUI();
  const entries = ["a", "b"].map(id => entry(id, { official: true, account: "chatgpt" }));
  const payload = gatewayData(...entries);
  payload.gateway.bindings.codex = { ...blankBinding(), officialContextPreset: 500_000, subscriptionResetPriority: true };
  const calls: unknown[] = [];
  const view = ui.mount(ui.CodexProviderList, {
    mode: "aggregate", entries, profiles: [], payload, form: { relayProfiles: [] }, actions: {}, busy: null,
    run: async (_id: string, command: string, args: unknown) => { calls.push([command, args]); return true; },
  })();
  assert.equal(action(view, "500K")["aria-pressed"], true);
  const priority = find(view, p => p.label === "官方订阅按 5h 重置时间自动排序").props;
  assert.equal(priority.on, true);
  action(view, "240K").onClick();
  action(view, "默认").onClick();
  priority.onToggle();
  assert.deepEqual(calls, [
    ["save_gateway_context_preset", { preset: 240_000 }],
    ["save_gateway_context_preset", { preset: 0 }],
    ["save_gateway_subscription_reset_priority", { enabled: false }],
  ]);
});
