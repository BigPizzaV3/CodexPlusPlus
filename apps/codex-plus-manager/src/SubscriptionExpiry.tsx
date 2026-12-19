import { useState } from "react";
import { createPortal } from "react-dom";
import type { GatewayPoolEntry } from "./gateway-model";
import { maskAccountName } from "./gateway-model";
import { subscriptionName, subscriptionStatus } from "./subscription-display";
import { t } from "./i18n";

export function GraceBadge({ entry }: { entry: GatewayPoolEntry }) {
  return subscriptionStatus(entry, Date.now()).grace
    ? <span className="subscription-grace">{t("套餐已过期 · 挽留期")}</span> : null;
}

export function SubscriptionExpiry({ entry }: { entry: GatewayPoolEntry }) {
  const { until } = subscriptionStatus(entry, Date.now());
  return <span className="subscription-expiry">
    {entry.plan} · {t("订阅截止")} {until ? new Date(until).toLocaleString() : t("未知")}
    <GraceBadge entry={entry} />
  </span>;
}

export function SubscriptionName({ entry, name }: { entry: GatewayPoolEntry; name: string }) {
  const [position, setPosition] = useState<DOMRect | null>(null);
  return <span onMouseEnter={event => setPosition(event.currentTarget.getBoundingClientRect())}
    onMouseLeave={() => setPosition(null)}>
    {maskAccountName(subscriptionName(entry, name))}
    {position && createPortal(<span role="tooltip" className="subscription-tip" style={{
      left: Math.max(8, Math.min(position.left, window.innerWidth - 340)),
      ...(position.bottom + 90 < window.innerHeight ? { top: position.bottom + 6 } : { bottom: window.innerHeight - position.top + 6 }),
    }}><SubscriptionExpiry entry={entry} /></span>, document.body)}
  </span>;
}
