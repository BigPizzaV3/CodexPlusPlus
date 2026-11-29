import { useEffect, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { relayBillingHoverText, useProviderBalance, useRelayBillingProbe } from "./RelayBillingLine";
import { formatRelayAmount, newApiAccessHint, relayBillingCacheKey, relayBillingGatewayCacheKey, relayBillingParts, relayBillingProbeEligible, type RelayBillingProbe } from "./relay-billing";
import { createResetCreditsAutoRefresh, soonestResetCardExpiry, usableResetCardCount } from "./reset-card-operation";
import { codexProviderKeyPreview, codexProviderPlan, codexProviderQuotaRows } from "./codex-unified-providers";
import { maskAccountName, presetHost, protocolLabel, type GatewayPayload, type GatewayPoolEntry, type GatewayResult } from "./gateway-model";
import { publishGatewayPayload } from "./gateway-store";
import { credentialRotationText, credentialSummary } from "./ProviderCredentials";
import { KeyCount, QuotaWindows } from "./gateway-ui";
import type { RelayProfile } from "./app-types";
import { t, tf } from "./i18n";

/**
 * 行上名字下面那句：类型 · 套餐 · 地址 · 模型数 · 账号 / Key。
 * Key 数和别处一样用钥匙图标 + 数字（KeyCount），不写「N 个 Key」这种句子；账号数仍写「N 个账号」。
 */
export function providerRowSubtitle(entry: GatewayPoolEntry, payload: GatewayPayload | null): ReactNode {
  const text = [
    entry.account ? t("官方订阅") : protocolLabel(entry.protocol),
    codexProviderPlan(entry), presetHost(entry.baseUrl), tf("{0} 个模型", [entry.models.length]),
    entry.account ? credentialSummary(entry, payload) : "",
  ].filter(Boolean).join(" · ");
  const keys = entry.account ? 0 : Math.max(entry.credentials?.length ?? 0, entry.keyCount);
  if (keys < 2) return text;
  const rotation = credentialRotationText(entry, payload);
  return <>{text}{" · "}<KeyCount count={keys} />{rotation ? ` · ${rotation}` : ""}</>;
}

/** 行上自动查重置卡：返回的网关数据立刻发布（券数马上显示），查过 1 分钟内不再自动打上游。 */
const refreshResetCredits = createResetCreditsAutoRefresh(
  (id) => invoke<GatewayResult>("refresh_gateway_reset_credits", { id }),
  publishGatewayPayload,
);

export function ProviderRowQuota({ entry }: { entry: GatewayPoolEntry }) {
  const chatgpt = entry.account === "chatgpt";
  const hasCards = Boolean(entry.resetCredits);
  useEffect(() => {
    if (chatgpt && !hasCards && entry.enabled !== false) {
      refreshResetCredits(entry.id);
    }
  }, [chatgpt, hasCards, entry.id, entry.enabled]);
  const cards = chatgpt ? usableResetCardCount(entry) : null;
  const expiry = cards ? soonestResetCardExpiry(entry) : null;
  return codexProviderQuotaRows(entry).map(({ id, label, quota, primary }) => {
    const voucher = primary && cards !== null
      ? <span className="gw-reset-chip" data-tone={cards ? "ok" : "none"} title={expiry ? tf("最近到期 {0}", [new Date(expiry).toLocaleString()]) : undefined}>{tf("重置券 {0}", [String(cards)])}</span> : null;
    return (
      <span className="gw-provider-reading-line" key={id}>
        {label ? <span>{maskAccountName(label)}</span> : null}
        {quota ? <QuotaWindows compact maxAgeSeconds={entry.subscriptionPolicy?.maxAgeSeconds} quota={quota} trailing={voucher} />
          : <span className="gw-provider-quota-tail">{t("额度待刷新")}{voucher}</span>}
      </span>
    );
  });
}

function ProviderRowBilling({ entry, profile, preview }: { entry: GatewayPoolEntry | null; profile: RelayProfile | null; preview: string }) {
  const linked = Boolean(entry?.baseUrl.trim());
  const probeKey = entry?.enabled === false ? ""
    : linked && entry ? relayBillingGatewayCacheKey(entry)
    : profile && relayBillingProbeEligible(profile) ? relayBillingCacheKey(profile) : "";
  // 和本地服务页那一行、RelayScreen 用同一个缓存键：同一家只查一次，谁刷新了几处一起变。
  const { probe, failure } = useRelayBillingProbe(probeKey, () =>
    invoke<Partial<RelayBillingProbe> & { status: string }>(
      linked ? "probe_gateway_provider_billing" : "probe_relay_billing",
      linked ? { id: entry?.id } : { profile },
    ));
  const { balance } = useProviderBalance(entry?.id ?? "", Boolean(entry?.balanceApi && entry.enabled !== false));
  const parts = probe ? relayBillingParts(probe) : [];
  const access = probe ? newApiAccessHint(probe) : null;
  return (
    <span className="gw-provider-reading-line" title={relayBillingHoverText(probe, failure) || undefined}>
      {preview ? <code>{preview}</code> : null}
      {parts.map(({ text, tone }) => <span data-tone={tone} key={text}>{text}</span>)}
      {typeof balance?.amount === "number" && Number.isFinite(balance.amount)
        ? <span data-tone={balance.amount <= 0 ? "danger" : undefined}>{tf("余额 {0}", [formatRelayAmount(balance.amount, balance.currency)])}</span>
        : balance?.error ? <span data-tone="warning" title={t(balance.error)}>{t("余额查询失败")}</span> : null}
      {access?.failed ? <span data-tone="warning" title={access.text}>{t("余额查询失败")}</span> : null}
      {failure && <span data-tone="warning">{t("暂时获取失败")}</span>}
    </span>
  );
}

export function ProviderRowReadings({ entry = null, profile = null }: { entry?: GatewayPoolEntry | null; profile?: RelayProfile | null }) {
  const preview = codexProviderKeyPreview({ poolEntry: entry, profile });
  return (
    <>
      {entry ? <ProviderRowQuota entry={entry} /> : null}
      {!entry?.account && (preview || entry?.balanceApi) ? <ProviderRowBilling entry={entry} profile={profile} preview={preview} /> : null}
    </>
  );
}
