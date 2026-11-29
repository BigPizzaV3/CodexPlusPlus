// Codex 统一供应商列表的纯函数：直连供应商和共享供应商合成一份，直连 / 聚合两种模式共用。
// 管理器「连接与供应商」页和 Codex 里的供应商页（经 42 分片打包，scripts/assemble-provider-editing.mjs）用同一份规则。
import type { RelayProfile } from "./app-types";
import { providerEnabled, quotaSupported, type GatewayPoolEntry } from "./gateway-model.ts";

export type CodexUnifiedProvider = {
  key: string;
  name: string;
  baseUrl: string;
  profile: RelayProfile | null;
  poolEntry: GatewayPoolEntry | null;
};

/** 合并 Codex 直连供应商和共享供应商为同一份列表（按 linkedCodexRelay 去重，保持原顺序）。
 *  当列表里已经有 ChatGPT 订阅账号时，纯空壳的「OpenAI Official」（非混合 API、且当前不是以外部登录在使用）
 *  不再重复占一行，由具体的 ChatGPT 账号同时承接聚合与直连。 */
export function buildCodexUnifiedProviders(
  profiles: RelayProfile[],
  entries: GatewayPoolEntry[],
  options?: {
    activeOfficialExternalId?: string | null;
  },
): CodexUnifiedProvider[] {
  const byRelayId = new Map<string, GatewayPoolEntry>();
  const hasChatgptAccount = entries.some((entry) => entry.account === "chatgpt");
  for (const entry of entries) {
    const relayId = entry.linkedCodexRelay ?? (entry.source?.startsWith("codex:") ? entry.source.slice(6) : null);
    if (relayId && !byRelayId.has(relayId)) byRelayId.set(relayId, entry);
  }
  const matchedPoolIds = new Set<string>();
  const result: CodexUnifiedProvider[] = [];
  for (const profile of profiles) {
    const isPureOfficial = profile.relayMode === "official" && !profile.officialMixApiKey;
    if (isPureOfficial && hasChatgptAccount && options?.activeOfficialExternalId !== profile.id) {
      continue;
    }
    const poolEntry = byRelayId.get(profile.id) ?? null;
    if (poolEntry) matchedPoolIds.add(poolEntry.id);
    result.push({
      key: `relay:${profile.id}`,
      name: profile.name || poolEntry?.name || profile.id,
      baseUrl: profile.baseUrl || poolEntry?.baseUrl || "",
      profile,
      poolEntry,
    });
  }
  for (const entry of entries) {
    if (matchedPoolIds.has(entry.id)) continue;
    result.push({
      key: `pool:${entry.id}`,
      name: entry.name,
      baseUrl: entry.baseUrl,
      profile: null,
      poolEntry: entry,
    });
  }
  return result;
}

/** 这一项能否在聚合模式里启用（订阅账号，或有有效地址的共享供应商）。 */
export function codexItemSupportsAggregate(item: CodexUnifiedProvider): boolean {
  const entry = item.poolEntry;
  if (!entry) return false;
  if (entry.account) return true;
  if (entry.linkedCodexRelay && !entry.baseUrl.trim()) return false;
  return true;
}

/** 这一项能否在直连模式里选用（Codex 直连供应商，或可直接写入 ~/.codex/auth.json 的 ChatGPT 订阅账号）。 */
export function codexItemSupportsDirect(item: CodexUnifiedProvider): boolean {
  return item.profile !== null || item.poolEntry?.account === "chatgpt";
}

export function poolProviderOn(entry: GatewayPoolEntry | null, excludedIds: readonly string[]) {
  return Boolean(entry && providerEnabled(entry) && !excludedIds.includes(entry.id));
}

export function enabledProvidersFirst<T>(items: T[], on: (item: T) => boolean): T[] {
  const active: T[] = [];
  const inactive: T[] = [];
  for (const item of items) (on(item) ? active : inactive).push(item);
  return [...active, ...inactive];
}

/**
 * 「启用优先」只在列表出现时排一次：之后开关、勾选、切换「使用」只改这一行的状态，不让它在指针下跳走。
 * `previous` 是上次排好的键顺序；条目有增删（键的集合变了）时才按 `sorted` 重新排。
 */
export function keepListOrder<T>(sorted: T[], keyOf: (item: T) => string, previous: readonly string[] | null | undefined): { items: T[]; order: string[] } {
  const keys = sorted.map(keyOf);
  if (previous && previous.length === keys.length) {
    const position = new Map(previous.map((key, index) => [key, index]));
    if (position.size === keys.length && keys.every((key) => position.has(key))) {
      return { items: [...sorted].sort((a, b) => position.get(keyOf(a))! - position.get(keyOf(b))!), order: [...previous] };
    }
  }
  return { items: sorted, order: keys };
}

/** Only reorder the view. Keep relative order within each group. */
export function codexProviderListSections(
  items: CodexUnifiedProvider[],
  mode: "aggregate" | "direct",
  { excludedIds = [], activeProfileId, activeAccountRef }: {
    excludedIds?: readonly string[]; activeProfileId?: string | null; activeAccountRef?: string | null;
  } = {},
) {
  const supports = mode === "aggregate" ? codexItemSupportsAggregate : codexItemSupportsDirect;
  const primary = enabledProvidersFirst(items.filter(supports), ({ profile, poolEntry }) => mode === "aggregate"
    ? poolProviderOn(poolEntry, excludedIds)
    : profile ? profile.id === activeProfileId : poolEntry?.account === "chatgpt" && poolEntry.id === activeAccountRef);
  return { primary, folded: items.filter((item) => !supports(item)) };
}

export function codexProviderPlan(entry: GatewayPoolEntry): string {
  if (!entry.account) return "";
  const plans = [entry.plan, ...(entry.credentials?.filter((item) => item.kind === "account").map((item) => item.plan) ?? [])];
  return [...new Set(plans.map((plan) => plan?.trim()).filter(Boolean))].join(" / ");
}

/** Do not combine windows from different accounts or infer missing windows from the plan. */
export function codexProviderQuotaRows(entry: GatewayPoolEntry) {
  if (!quotaSupported(entry)) return [];
  const accounts = entry.credentials?.filter((item) => item.kind === "account") ?? [];
  if (accounts.length < 2) return [{ id: entry.id, label: "", quota: entry.quota ?? accounts[0]?.quota, primary: true }];
  const primary = accounts.find((account) => account.id === "official" || account.id === "primary") ?? accounts[0];
  return accounts.map((account) => ({
    id: account.id,
    label: account.label,
    quota: account.quota ?? (account === primary ? entry.quota : null),
    primary: account === primary,
  }));
}

export function codexProviderKeyPreview(item: Pick<CodexUnifiedProvider, "poolEntry" | "profile">): string {
  const { poolEntry, profile } = item;
  if (poolEntry?.account) return "";
  const masked = poolEntry?.keys?.find((key) => key.id === poolEntry.activeKeyId)?.masked;
  if (masked) return masked;
  const keys = profile?.apiKeys ?? [];
  const selected = (keys.find((key) => key.id === profile?.activeApiKeyId) ?? keys[0]) as
    (typeof keys[number] & { preview?: string }) | undefined;
  if (selected?.preview) return selected.preview;
  const raw = (selected?.apiKey || profile?.apiKey || "").trim();
  if (raw) {
    const chars = Array.from(raw);
    return chars.length <= 8 ? "••••" : `${chars.slice(0, 3).join("")}…${chars.slice(-4).join("")}`;
  }
  return poolEntry?.keys?.[0]?.masked ?? "";
}
