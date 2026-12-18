import { codexProviderQuotaRows } from "./codex-unified-providers.ts";
import { quotaWindowFresh, subscriptionBlockReason, type GatewayPoolEntry, type ProviderQuota } from "./gateway-model.ts";

/** 与网关一致：可用且重置时间已知、未知、受限；相同排名保持原顺序。 */
export function subscriptionResetRank(entry: GatewayPoolEntry, now: number): readonly [number, number] {
  if (subscriptionBlockReason(entry, now)) return [2, Infinity];
  const policy = entry.subscriptionPolicy;
  const rank = (quota: ProviderQuota | null | undefined): readonly [number, number] => {
    if (policy?.defaultUsedPercentLimit === 0) return [2, Infinity];
    if (!quota) return [1, Infinity];
    const maxAge = policy?.maxAgeSeconds ?? 600;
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
  };
  return codexProviderQuotaRows(entry).map(({ quota }) => rank(quota))
    .sort((a, b) => a[0] - b[0] || a[1] - b[1])[0] ?? [1, Infinity];
}

/** 只交换已启用的官方订阅槽位，不改变其他供应商的位置。 */
export function orderSubscriptionSlots<T>(items: T[], entryOf: (item: T) => GatewayPoolEntry | null, enabled: (entry: GatewayPoolEntry) => boolean, now: number): T[] {
  const slots = items.flatMap((item, index) => {
    const entry = entryOf(item);
    return entry?.account === "chatgpt" && enabled(entry) ? [{ item, index, rank: subscriptionResetRank(entry, now) }] : [];
  });
  const sorted = [...slots].sort((a, b) => a.rank[0] - b.rank[0] || a.rank[1] - b.rank[1]);
  const result = [...items];
  slots.forEach(({ index }, i) => { result[index] = sorted[i].item; });
  return result;
}
