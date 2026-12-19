import type { GatewayPoolEntry } from "./gateway-model";

export function subscriptionStatus(entry: GatewayPoolEntry, now: number) {
  const until = entry.subscriptionUntilMs;
  const usage = entry.quota;
  const plan = usage?.planType?.toLowerCase();
  const grace = Boolean(until && until <= now && now - until < 7 * 86400000
    && usage && usage.updatedAtMs >= until && usage.updatedAtMs <= now
    && now - usage.updatedAtMs <= (entry.subscriptionPolicy?.maxAgeSeconds ?? 600) * 1000
    && plan && /^(plus|pro|team|business|enterprise|edu)$/.test(plan));
  return { until, grace };
}

export function subscriptionName(entry: GatewayPoolEntry, name: string) {
  if (entry.account !== "chatgpt" || !entry.plan?.startsWith("ChatGPT ")) return name;
  return name.replace(/^ChatGPT(?: Plus| Pro| Team| Business| Enterprise| Edu| Go| Free)?(?= · [^\s@]+@[^\s@]+$|$)/, entry.plan);
}
