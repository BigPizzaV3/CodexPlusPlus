// 有余额接口的厂商（DeepSeek、Kimi / Moonshot、OpenRouter、SiliconFlow）的余额：「用量」页和共享供应商卡片
// 共用同一份查询结果（#2793）。后端 `load_gateway_balances` 一次查完池里所有这类供应商，
// 这里只做内存缓存和并发合并：同一时间只有一个请求在路上，几张卡片一起要也只查一次。

import type { GatewayPoolEntry, ProviderBalance } from "./gateway-model";

/** 卡片自动刷新的间隔：余额会变，但没必要每次展开页面都查。 */
export const PROVIDER_BALANCE_TTL_MS = 5 * 60_000;

export type ProviderBalanceCache = {
  /** 最近一次查询结果；还没查过为 null。 */
  balances: ProviderBalance[] | null;
  /** 查询完成的时间。 */
  at: number;
  /** 最近一次请求失败，保留上次成功查询的金额和时间。 */
  failed?: boolean;
  /** 供应商身份变化时，已挂载的卡片和用量页也要重新取数。 */
  poolVersion?: number;
  stale?: boolean;
};

type Loader = () => Promise<{ status?: string; balances?: ProviderBalance[] }>;

let cache: ProviderBalanceCache = { balances: null, at: 0 };
let inflight: Promise<ProviderBalance[]> | null = null;
type BalanceIdentity = Pick<GatewayPoolEntry, "baseUrl" | "balanceRevision">;
type BalanceTarget = BalanceIdentity & { key: string };
let targets: Map<string, BalanceTarget> | null = null;
const listeners = new Set<(balances: ProviderBalance[]) => void>();

export function cachedProviderBalances(): ProviderBalanceCache {
  return cache;
}

function matchesIdentity(balance: ProviderBalance, target: BalanceIdentity): boolean {
  if (target.balanceRevision && target.balanceRevision !== balance.balanceRevision) return false;
  // 注入页只收到 id、版本和金额，不含地址。
  return !balance.baseUrl || target.baseUrl == null || balance.baseUrl.trim() === target.baseUrl.trim();
}

function matchesTarget(balance: ProviderBalance): boolean {
  if (!targets) return true;
  const target = targets.get(balance.providerId);
  return Boolean(target && matchesIdentity(balance, target));
}

/** 只保存核对余额用的字段。即使余额页已卸载，删除、停用或更换授权也立刻作废旧结果。 */
export function syncProviderBalancePool(pool: GatewayPoolEntry[]) {
  const next = new Map<string, BalanceTarget>();
  for (const entry of pool) {
    if (entry.enabled === false) continue;
    const baseUrl = entry.baseUrl?.trim() ?? "";
    const revision = entry.balanceRevision;
    const identity = revision || [
      entry.source, entry.linkedCodexRelay, entry.account, entry.official, entry.effectiveProxy ?? entry.proxy,
      entry.activeKeyId, entry.keyCount, entry.keys, entry.newapiAccess,
    ];
    const key = JSON.stringify([baseUrl, identity]);
    next.set(entry.id, { key, baseUrl, balanceRevision: revision });
  }
  const previous = targets;
  if (previous?.size === next.size && [...next].every(([id, target]) => previous.get(id)?.key === target.key)) return;
  targets = next;
  // 初次加载时，供应商列表与余额可能同时在路上。用首份列表核对回执即可。
  if (!previous && inflight && cache.balances === null) return;
  inflight = null;
  const kept = cache.balances?.filter(balance => matchesTarget(balance)
    && previous?.get(balance.providerId)?.key === next.get(balance.providerId)?.key);
  cache = {
    balances: kept?.length ? kept : null,
    at: kept?.length ? cache.at : 0,
    failed: kept?.length ? cache.failed : false,
    poolVersion: (cache.poolVersion ?? 0) + 1,
    stale: true,
  };
  for (const listener of listeners) listener(cache.balances ?? []);
}

/** 不强制刷新时能否直接用缓存。 */
export function providerBalancesFresh(entry: ProviderBalanceCache, now: number, ttl = PROVIDER_BALANCE_TTL_MS): boolean {
  return !entry.stale && !entry.failed && entry.balances !== null && now - entry.at < ttl;
}

/** 某个供应商的余额；不在结果里（没有余额接口或已关闭）为 null。 */
export function providerBalanceFor(
  balances: ProviderBalance[] | null,
  id: string,
  identity?: BalanceIdentity | null,
): ProviderBalance | null {
  return balances?.find(balance => balance.providerId === id && (!identity || matchesIdentity(balance, identity))) ?? null;
}

/** 切页时也核对当前渲染的供应商快照，避免旧卡片短暂展示新账号的金额，或反过来。 */
export function balancesForPool(balances: ProviderBalance[] | null, pool?: GatewayPoolEntry[]) {
  if (!balances || !pool) return balances;
  const providers = new Map(pool.map(entry => [entry.id, entry]));
  return balances.filter(balance => {
    const entry = providers.get(balance.providerId);
    return entry && entry.enabled !== false && matchesIdentity(balance, entry);
  });
}

/** 有结果时订阅更新（「用量」页刷新后卡片跟着变，反之亦然）；返回取消订阅。 */
export function subscribeProviderBalances(listener: (balances: ProviderBalance[]) => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/**
 * 取余额。`maxAge` 为 null 时只要查过就用缓存（「用量」页的老行为：进页面查一次，点刷新才重查）；
 * 给了毫秒数就超时重查；`force` 一定重查。进行中的请求会被复用，不会重复发。
 */
export function loadProviderBalances(loader: Loader, options: { force?: boolean; maxAge?: number | null } = {}): Promise<ProviderBalance[]> {
  const { force = false, maxAge = PROVIDER_BALANCE_TTL_MS } = options;
  if (inflight) return inflight;
  if (!force && !cache.stale && !cache.failed && cache.balances !== null && (maxAge === null || providerBalancesFresh(cache, Date.now(), maxAge))) {
    return Promise.resolve(cache.balances);
  }
  const request = Promise.resolve().then(loader)
    .then((result) => result.status && result.status !== "ok" ? null : result.balances ?? null)
    .catch(() => null)
    .then((next) => {
      if (inflight !== request) return cache.balances ?? [];
      // 失败不是查到空列表，订阅者需要知道金额是否仍为上一次的结果。
      cache = !Array.isArray(next) || !next.every(matchesTarget)
        ? { ...cache, failed: true }
        : { balances: next, at: Date.now(), poolVersion: cache.poolVersion };
      const balances = cache.balances ?? [];
      for (const listener of listeners) listener(balances);
      return balances;
    })
    .finally(() => {
      if (inflight === request) inflight = null;
    });
  inflight = request;
  return request;
}

/** 测试用：清掉缓存和进行中的请求。 */
export function resetProviderBalancesForTest() {
  cache = { balances: null, at: 0 };
  inflight = null;
  targets = null;
  listeners.clear();
}
