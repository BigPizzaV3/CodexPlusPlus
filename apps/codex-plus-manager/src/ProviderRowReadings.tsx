import { useEffect, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { RelayBillingRefreshButton, relayBillingHoverText, useProviderBalance, useRelayBillingProbe } from "./RelayBillingLine";
import { formatRelayAmount, newApiAccessHint, relayBillingCacheKey, relayBillingGatewayCacheKey, relayBillingParts, relayBillingProbeEligible, type RelayBillingProbe } from "./relay-billing";
import { createResetCreditsAutoRefresh, soonestResetCardExpiry, usableResetCardCount } from "./reset-card-operation";
import { codexProviderPlan, codexProviderQuotaRows } from "./codex-unified-providers";
import { maskAccountName, presetHost, protocolLabel, type GatewayPayload, type GatewayPoolEntry, type GatewayResult } from "./gateway-model";
import { publishGatewayPayload } from "./gateway-store";
import { credentialRotationText, credentialSummary } from "./ProviderCredentials";
import { KeyCount, QuotaWindows } from "./gateway-ui";
import type { RelayProfile } from "./app-types";
import { t, tf } from "./i18n";

/**
 * 行上名字下面那句：类型 · 套餐 · 地址 · 模型数 · 账号概要 / 多 Key 轮换策略。
 * Key 数量改在右侧读数列用钥匙图标 + 数字（KeyCount）展示，不在列表行暴露 Key 内容。
 */
export function providerRowSubtitle(entry: GatewayPoolEntry, payload: GatewayPayload | null): ReactNode {
  const keys = entry.account ? 0 : Math.max(entry.credentials?.length ?? 0, entry.keyCount);
  const rotation = keys >= 2 ? credentialRotationText(entry, payload) : "";
  return [
    entry.account ? t("官方订阅") : protocolLabel(entry.protocol),
    codexProviderPlan(entry), presetHost(entry.baseUrl), tf("{0} 个模型", [entry.models.length]),
    entry.account ? credentialSummary(entry, payload) : "",
    rotation,
  ].filter(Boolean).join(" · ");
}

function providerKeyCount(entry: GatewayPoolEntry | null, profile: RelayProfile | null): number {
  if (entry?.account) return 0;
  const fromEntry = entry ? Math.max(entry.credentials?.length ?? 0, entry.keys?.length ?? 0, entry.keyCount) : 0;
  if (fromEntry > 0) return fromEntry;
  const profileKeys = (profile?.apiKeys ?? []).filter((item) => item.apiKey.trim()).length;
  if (profileKeys > 0) return profileKeys;
  return profile?.apiKey?.trim() ? 1 : 0;
}

/** 行上自动查重置卡：返回的网关数据立刻发布（券数马上显示），查过 1 分钟内不再自动打上游。 */
const refreshResetCredits = createResetCreditsAutoRefresh(
  (id) => invoke<GatewayResult>("refresh_gateway_reset_credits", { id }),
  publishGatewayPayload,
);

export function providerResetVoucher(entry: GatewayPoolEntry, onClick?: () => void) {
  if (entry.account !== "chatgpt") return null;
  const cards = usableResetCardCount(entry);
  const expiry = cards ? soonestResetCardExpiry(entry) : null;
  const title = expiry ? tf("最近到期 {0}", [new Date(expiry).toLocaleString()]) : undefined;
  if (onClick) {
    return (
      <button className="cx-secondary gw-reset-button" onClick={onClick} title={title} type="button">
        {t("重置券")}
        {cards !== null && <span data-tone={cards ? "ok" : "none"}>{cards}</span>}
      </button>
    );
  }
  return cards === null ? null : <span className="gw-reset-chip" data-tone={cards ? "ok" : "none"} title={title}>{tf("重置券 {0}", [String(cards)])}</span>;
}

function ProviderRowQuota({ entry, separateVoucher }: { entry: GatewayPoolEntry; separateVoucher?: boolean }) {
  const chatgpt = entry.account === "chatgpt";
  const hasCards = Boolean(entry.resetCredits);
  useEffect(() => {
    if (chatgpt && !hasCards && entry.enabled !== false) {
      refreshResetCredits(entry.id);
    }
  }, [chatgpt, hasCards, entry.id, entry.enabled]);
  const rows = codexProviderQuotaRows(entry);
  const multi = rows.length > 1;
  return rows.map(({ id, label, quota, primary }) => {
    return (
      <span className="gw-provider-reading-line gw-provider-quota" data-multi={multi ? "" : undefined} key={id}>
        {label ? <span>{maskAccountName(label)}</span> : null}
        {quota ? <QuotaWindows compact maxAgeSeconds={entry.subscriptionPolicy?.maxAgeSeconds} quota={quota} /> : t("额度待刷新")}
        {primary && !separateVoucher && providerResetVoucher(entry)}
      </span>
    );
  });
}

function useRowBilling(entry: GatewayPoolEntry | null, profile: RelayProfile | null) {
  const linked = Boolean(entry?.baseUrl.trim());
  const probeKey = entry?.enabled === false ? ""
    : linked && entry ? relayBillingGatewayCacheKey(entry)
    : profile && relayBillingProbeEligible(profile) ? relayBillingCacheKey(profile) : "";
  // 和本地服务页那一行、RelayScreen 用同一个缓存键：同一家只查一次，谁刷新了几处一起变。
  const billing = useRelayBillingProbe(probeKey, () =>
    invoke<Partial<RelayBillingProbe> & { status: string }>(
      linked ? "probe_gateway_provider_billing" : "probe_relay_billing",
      linked ? { id: entry?.id } : { profile },
    ));
  const balances = useProviderBalance(entry, Boolean(entry?.balanceApi && entry.enabled !== false));
  return { billing, balances };
}

export function ProviderBillingRefresh({ entry, profile }: { entry: GatewayPoolEntry | null; profile: RelayProfile | null }) {
  const { billing, balances } = useRowBilling(entry, profile);
  if (!billing.probe && !billing.failure && !entry?.balanceApi) return null;
  return <RelayBillingRefreshButton loading={billing.loading || balances.loading} onRefresh={() => {
    billing.refresh();
    if (entry?.balanceApi) balances.refresh();
  }} />;
}

function ProviderRowBilling({ entry, profile, keys }: { entry: GatewayPoolEntry | null; profile: RelayProfile | null; keys: number }) {
  const { billing: { probe, failure }, balances: { balance, failed, at } } = useRowBilling(entry, profile);
  const parts = probe ? relayBillingParts(probe) : [];
  const access = probe ? newApiAccessHint(probe) : null;
  const balanceAmount = typeof balance?.amount === "number" && Number.isFinite(balance.amount) ? balance.amount : null;
  const balanceError = failed ? t("余额查询失败，请稍后重试。") : balance?.error;
  const showKeyCount = keys >= 2;
  if (!showKeyCount && !parts.length && balanceAmount === null && !balanceError && !access?.failed && !failure) return null;
  return (
    <span className="gw-provider-reading-line" title={relayBillingHoverText(probe, failure) || undefined}>
      {showKeyCount ? <KeyCount count={keys} /> : null}
      {parts.map(({ text, tone }) => <span data-tone={tone} key={text}>{text}</span>)}
      {balanceAmount !== null && balance
        ? <span data-tone={failed ? "warning" : balanceAmount <= 0 ? "danger" : undefined} title={failed ? `${t("余额刷新失败，当前显示上次读取的余额。")} ${new Date(at).toLocaleString()}` : undefined}>
            {failed ? tf("上次余额 {0}", [formatRelayAmount(balanceAmount, balance.currency)]) : tf("余额 {0}", [formatRelayAmount(balanceAmount, balance.currency)])}
          </span>
        : balanceError ? <span data-tone="warning" title={t(balanceError)}>{t("余额查询失败")}</span> : null}
      {access?.failed ? <span data-tone="warning" title={access.text}>{t("余额查询失败")}</span> : null}
      {failure && <span data-tone="warning">{t("暂时获取失败")}</span>}
    </span>
  );
}

export function ProviderRowReadings({ entry = null, profile = null, separateVoucher }: { entry?: GatewayPoolEntry | null; profile?: RelayProfile | null; separateVoucher?: boolean }) {
  const keys = providerKeyCount(entry, profile);
  return (
    <>
      {entry ? <ProviderRowQuota entry={entry} separateVoucher={separateVoucher} /> : null}
      {!entry?.account && (keys > 0 || entry?.balanceApi) ? <ProviderRowBilling entry={entry} keys={keys} profile={profile} /> : null}
    </>
  );
}
