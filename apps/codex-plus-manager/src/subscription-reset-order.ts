import { codexProviderQuotaRows, poolProviderOn } from "./codex-unified-providers.ts";
import { quotaWindowFresh, subscriptionBlockReason, type GatewayPayload, type GatewayPoolEntry } from "./gateway-model.ts";

function accountReadings(entry: GatewayPoolEntry, now: number) {
  return codexProviderQuotaRows(entry).map(({ quota, primary }) => ({
    quota,
    // 后端返回的拦截原因属于主账号，不能据此排除同一家里的其它账号。
    blocked: subscriptionBlockReason({ ...entry, quota, subscriptionBlockReason: primary ? entry.subscriptionBlockReason : null }, now),
  }));
}

/** 与网关一致，可用且重置时间已知、未知、受限。相同排名保持原顺序。 */
export function subscriptionResetRank(entry: GatewayPoolEntry, now: number): readonly [number, number] {
  const policy = entry.subscriptionPolicy;
  const maxAge = policy?.maxAgeSeconds ?? 600;
  return accountReadings(entry, now).map(({ quota, blocked }): readonly [number, number] => {
    if (blocked) return [2, Infinity];
    if (!quota) return [1, Infinity];
    const fresh = quota.updatedAtMs <= now && now - quota.updatedAtMs <= maxAge * 1000;
    if (fresh && (quota.officialAllowed === false || (quota.officialLimitReached === true && quota.officialAllowed !== true))) return [2, Infinity];
    let uncertain = !fresh;
    let reset: number | null = null;
    for (const window of quota.windows) {
      if (!quotaWindowFresh(quota, window, now, maxAge)) { uncertain = true; continue; }
      const cap = policy?.windowUsedPercentLimits?.[String(window.windowMinutes)] ?? policy?.defaultUsedPercentLimit ?? 100;
      if (window.usedPercent >= cap) return [2, Infinity];
      if (window.windowMinutes === 300) reset = window.resetsAtMs;
    }
    return !uncertain && reset !== null ? [0, reset] : [1, Infinity];
  }).sort((a, b) => a[0] - b[0] || a[1] - b[1])[0] ?? [1, Infinity];
}

/** 只交换已启用的官方订阅槽位，不改变其他供应商的位置。 */
export function orderSubscriptionSlots(items: GatewayPoolEntry[], now: number): GatewayPoolEntry[] {
  const slots = items.flatMap((entry, index) => entry.account === "chatgpt" && entry.enabled !== false
    ? [{ entry, index, rank: subscriptionResetRank(entry, now) }] : []);
  const sorted = [...slots].sort((a, b) => a.rank[0] - b.rank[0] || a.rank[1] - b.rank[1]);
  const result = [...items];
  slots.forEach(({ index }, i) => { result[index] = sorted[i].entry; });
  return result;
}

/** 按具体模型预览新会话的订阅顺序。共享池的拖动列表只展示和写回手动顺序。 */
export function subscriptionResetPreview(payload: GatewayPayload, now: number) {
  const binding = payload.gateway.bindings.codex;
  if (!binding?.subscriptionResetPriority || payload.gateway.autoModels === false) return null;
  const subscriptions = new Map(payload.pool
    .filter(entry => entry.account === "chatgpt" && poolProviderOn(entry, binding.poolExclude ?? []))
    .map(entry => [entry.id, entry]));
  if (subscriptions.size < 2) return null;
  const groups = (payload.autoGroups ?? []).filter(group => !group.hidden && group.mode === "inOrder");
  const isDefault = (name: string) => name.toLowerCase() === binding.model.toLowerCase();
  groups.sort((a, b) => Number(isDefault(b.name)) - Number(isDefault(a.name)));
  for (const group of groups) {
    const permitted: GatewayPoolEntry[] = [];
    for (const member of group.members) {
      const entry = subscriptions.get(member.model.slice(0, -group.name.length - 1));
      if (!entry) continue;
      if (accountReadings(entry, now).some(row => !row.blocked)) permitted.push(entry);
      else if ((entry.subscriptionPolicy?.onLimit ?? "stop") === "stop") break;
    }
    if (permitted.length >= 2) return { model: group.name, entries: orderSubscriptionSlots(permitted, now) };
  }
  return null;
}
