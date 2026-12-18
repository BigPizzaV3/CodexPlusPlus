import assert from "node:assert/strict";
import test from "node:test";
import { orderSubscriptionSlots, subscriptionResetRank } from "./subscription-reset-order.ts";
import type { GatewayPoolEntry } from "./gateway-model.ts";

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
  const sorted = orderSubscriptionSlots(input, entry => entry, entry => entry.enabled !== false, now);
  assert.deepEqual(sorted.map(entry => entry.id), ["early", "api", "late", "disabled", "unknown", "weekly-blocked"]);
  assert.equal(input[0], late, "视图排序不改原始配置顺序");
});

test("过期或陈旧读数不假定恢复，重置时间相同保持原顺序", () => {
  assert.deepEqual(subscriptionResetRank(account("expired", 0), now), [1, Infinity]);
  const stale = account("stale", 1_000);
  stale.quota!.updatedAtMs = now - 601_000;
  assert.deepEqual(subscriptionResetRank(stale, now), [1, Infinity]);
  const items = [account("a", 1_000), account("b", 1_000)];
  assert.deepEqual(orderSubscriptionSlots(items, entry => entry, () => true, now), items);
});
