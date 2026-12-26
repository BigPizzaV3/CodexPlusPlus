// 供应商卡片上的中转站（sub2api / new-api）倍率 / 余额。直连供应商和网关共享供应商共用：
// 两边只是识别请求不同（直连传整个 profile，网关按 id 由后端取 Key）。
import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { RefreshCw } from "lucide-react";
import { t, tf } from "./i18n";
import type { GatewayPoolEntry, ProviderBalance } from "./gateway-model";
import {
  cachedProviderBalances,
  loadProviderBalances,
  providerBalanceFor,
  subscribeProviderBalances,
} from "./provider-balances";
import {
  mergeRelayBillingResult,
  newApiAccessHint,
  normalizeRelayBillingProbe,
  rememberRelayBillingNegative,
  relayBillingParts,
  relayPlatformLabel,
  relayBillingCacheUsable,
  relayBillingNegativeCached,
  type RelayBillingCacheEntry,
  type RelayBillingProbe,
} from "./relay-billing";

type ProbeResponse = Partial<RelayBillingProbe> & { status?: string };

// 识别结果在内存里缓存（余额会变；请求失败只记几分钟），明确不是的才记进 localStorage。
const probeCache = new Map<string, RelayBillingCacheEntry>();
const probeInflight = new Map<string, Promise<RelayBillingCacheEntry | null | undefined>>();
/** 同一个键在几处同时显示（本地服务页一行、Codex / Claude 列表、概览）：谁查到了都推给其余几处。 */
const probeListeners = new Map<string, Set<(entry: RelayBillingCacheEntry | null) => void>>();

function subscribeProbe(key: string, listener: (entry: RelayBillingCacheEntry | null) => void): () => void {
  const listeners = probeListeners.get(key) ?? new Set();
  listeners.add(listener);
  probeListeners.set(key, listeners);
  return () => {
    listeners.delete(listener);
    if (!listeners.size) probeListeners.delete(key);
  };
}

function storage(): Storage | null {
  try { return window.localStorage; } catch { return null; }
}

/** 返回并入后的缓存项；null 表示明确不是中转站；undefined 表示命令本身失败、没有结论。 */
function requestProbe(key: string, request: () => Promise<ProbeResponse>): Promise<RelayBillingCacheEntry | null | undefined> {
  const pending = probeInflight.get(key);
  if (pending) return pending;
  const next = request()
    .then((result) => {
      // 命令本身失败（如网关里已删掉这个供应商）不算识别结论，下次再试。
      if (result.status && result.status !== "ok") return undefined;
      const { entry, negative } = mergeRelayBillingResult(probeCache.get(key), normalizeRelayBillingProbe(result), Date.now());
      if (entry) probeCache.set(key, entry);
      else probeCache.delete(key);
      if (negative !== "keep") rememberRelayBillingNegative(storage(), key, negative === "remember");
      for (const listener of probeListeners.get(key) ?? []) listener(entry);
      return entry;
    })
    // 识别失败不打扰用户，卡片照常显示，只是没有倍率 / 余额。
    .catch(() => undefined)
    .finally(() => probeInflight.delete(key));
  probeInflight.set(key, next);
  return next;
}

type ProbeState = {
  key: string;
  entry: RelayBillingCacheEntry | null;
  /** 已有结论（识别过、或命中「明确不是」的缓存）：没识别出时据此显示刷新入口。 */
  settled: boolean;
  loading: boolean;
};

/** `key` 为空表示这个供应商不识别；key 变化（换地址 / Key）会重新识别。 */
export function useRelayBillingProbe(key: string, request: () => Promise<ProbeResponse>) {
  const [state, setState] = useState<ProbeState>(() => {
    const entry = key ? probeCache.get(key) ?? null : null;
    return { key, entry, settled: entry !== null, loading: false };
  });
  const requestRef = useRef(request);
  requestRef.current = request;

  const load = useCallback((force: boolean) => {
    if (!key) return;
    const cached = probeCache.get(key);
    if (!force) {
      if (relayBillingCacheUsable(cached, Date.now())) {
        setState({ key, entry: cached ?? null, settled: true, loading: false });
        return;
      }
      if (!cached && relayBillingNegativeCached(storage(), key)) {
        setState({ key, entry: null, settled: true, loading: false });
        return;
      }
    }
    setState((current) => ({
      key,
      entry: cached ?? null,
      settled: current.key === key && current.settled,
      loading: true,
    }));
    void requestProbe(key, () => requestRef.current()).then((entry) => {
      setState((current) => current.key === key
        ? { key, entry: entry === undefined ? current.entry : entry, settled: true, loading: false }
        : current);
    });
  }, [key]);

  useEffect(() => { load(false); }, [load]);
  useEffect(() => key ? subscribeProbe(key, (entry) => {
    setState((current) => current.key === key ? { ...current, entry, settled: true } : current);
  }) : undefined, [key]);

  const current = state.key === key ? state : null;
  return {
    /** 最近一次识别成功的结果（请求失败时仍保留旧值）。 */
    probe: current?.entry?.probe ?? null,
    /** 最近一次请求失败（时间与原因）；成功或明确不是时为 null。 */
    failure: current?.entry?.failure ?? null,
    settled: Boolean(key && current?.settled),
    loading: Boolean(current?.loading),
    refresh: () => load(true),
  };
}

function relayRateSource(probe: RelayBillingProbe): string {
  const { rate } = probe;
  if (probe.platform === "newapi") {
    if (!rate) return t("这个 Key 还没有消费记录，拿不到分组倍率");
    return rate.group
      ? tf("分组倍率取自最近一次消费记录（分组 {0}）", [rate.group])
      : t("分组倍率取自最近一次消费记录");
  }
  return rate ? tf("倍率接口：{0}", [rate.endpoint]) : t("这个 sub2api 版本没有倍率接口");
}

type RelayBillingFailure = { at: number; detail: string } | null;

function relayBillingFailureText(failure: NonNullable<RelayBillingFailure>): string {
  return failure.detail
    ? tf("暂时获取失败，显示的是上次的结果：{0}", [failure.detail])
    : t("暂时获取失败，显示的是上次的结果");
}

function relayBillingTitle(probe: RelayBillingProbe, failure: RelayBillingFailure = null): string {
  return [
    relayRateSource(probe),
    probe.usage ? tf("余额接口：{0}", [probe.usage.endpoint]) : t("余额接口不可用"),
    failure ? relayBillingFailureText(failure) : "",
  ].filter(Boolean).join("\n");
}

export function RelayBillingRefreshButton({
  loading,
  onRefresh,
  className = "",
  title = t("刷新倍率和余额"),
}: {
  loading: boolean;
  onRefresh: () => void;
  className?: string;
  title?: string;
}) {
  return (
    <button
      aria-label={title}
      className={`relay-billing-refresh ${className}`.trim()}
      disabled={loading}
      onClick={(event) => {
        event.stopPropagation();
        onRefresh();
      }}
      onKeyDown={(event) => event.stopPropagation()}
      title={title}
      type="button"
    >
      <RefreshCw className={`h-3 w-3 ${loading ? "animate-spin" : ""}`} />
    </button>
  );
}

/** 没识别出中转站（明确不是或暂时获取失败）时的刷新入口：平时隐藏，悬停卡片才出现。 */
export function RelayBillingRetry({ failure, loading, onRefresh }: { failure: RelayBillingFailure; loading: boolean; onRefresh: () => void }) {
  const title = failure
    ? failure.detail
      ? tf("暂时获取不到倍率和余额，点击重试：{0}", [failure.detail])
      : t("暂时获取不到倍率和余额，点击重试")
    : t("没有识别出 sub2api / new-api 中转站，点击重新识别");
  return <RelayBillingRefreshButton className="relay-billing-retry" loading={loading} onRefresh={onRefresh} title={title} />;
}

export function RelayBillingLine({
  probe,
  failure = null,
  loading,
  onRefresh,
}: {
  probe: RelayBillingProbe;
  failure?: RelayBillingFailure;
  loading: boolean;
  onRefresh: () => void;
}) {
  if (!probe.platform) return null;
  const parts = relayBillingParts(probe);
  return (
    // 卡片上不显示中转站类型（sub2api / new-api），只放在悬停提示里。
    <span className="relay-billing-line" title={`${relayPlatformLabel(probe.platform)}\n${relayBillingTitle(probe, failure)}`}>
      {parts.map((part, index) => (
        <span className="relay-billing-part" data-tone={part.tone} key={index}>{part.text}</span>
      ))}
      {failure ? <span className="relay-billing-part" data-tone="warning">{t("暂时获取失败")}</span> : null}
      <RelayBillingRefreshButton loading={loading} onRefresh={onRefresh} />
    </span>
  );
}

/** 共享供应商 new-api 卡片的余额提示（#2793）：没配访问令牌时说明配了能显示余额，配了但失败时给原因。 */
function newApiAccessText(probe: RelayBillingProbe): { text: string; failed: boolean } | null {
  const hint = newApiAccessHint(probe);
  if (!hint) return null;
  return hint.failed
    ? { text: tf("访问令牌查询余额失败：{0}", [hint.text]), failed: true }
    : { text: t("配置访问令牌后可显示余额（打开这个供应商的编辑弹窗，在「访问令牌」里填写）"), failed: false };
}

/**
 * 有余额接口的厂商（DeepSeek、Kimi 等）在共享供应商卡片上的余额（#2793）：和「用量」页用同一份查询结果，
 * 几张卡片一起要也只查一次；卡片 5 分钟内不重查，点刷新才强制重查。
 */
export function useProviderBalance(entry: GatewayPoolEntry | null, enabled: boolean) {
  const id = entry?.id ?? "";
  const baseUrl = entry?.baseUrl ?? "";
  const balanceRevision = entry?.balanceRevision;
  const { balances, failed, at, poolVersion } = useSyncExternalStore(subscribeProviderBalances, cachedProviderBalances, cachedProviderBalances);
  const [loading, setLoading] = useState(false);
  const latest = useRef(0);
  const load = useCallback((force: boolean) => {
    const request = ++latest.current;
    setLoading(true);
    void loadProviderBalances(() => invoke<{ status: string; balances?: ProviderBalance[] }>("load_gateway_balances"), { force })
      .finally(() => { if (latest.current === request) setLoading(false); });
  }, []);
  useEffect(() => {
    if (!enabled) return;
    // 缓存里没有这家（刚添加、刚打开）时重查一次，其余按缓存时间。
    const cached = cachedProviderBalances().balances;
    load(cached !== null && !providerBalanceFor(cached, id, { baseUrl, balanceRevision }));
  }, [enabled, id, baseUrl, balanceRevision, load, poolVersion]);
  return {
    balance: enabled ? providerBalanceFor(balances, id, entry) : null,
    failed: enabled && Boolean(failed),
    at,
    loading,
    refresh: () => load(true),
  };
}

/** 供应商行上倍率 / 余额那一行的悬停提示：中转站类型、倍率和余额的来源、上次失败的原因、访问令牌提示。 */
export function relayBillingHoverText(probe: RelayBillingProbe | null, failure: RelayBillingFailure = null): string {
  if (!probe?.platform) return failure ? relayBillingFailureText(failure) : "";
  return [relayPlatformLabel(probe.platform), relayBillingTitle(probe, failure), newApiAccessText(probe)?.text ?? ""].filter(Boolean).join("\n");
}
