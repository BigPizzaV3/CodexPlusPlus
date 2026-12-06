/** 「用量」页顶部的两个页签：统计（按 Agent、供应商、模型汇总）与请求（每条请求的日志）。
 * 两个页签各是一条路由（gatewayUsage / requestLog），侧栏里只有一个「用量」入口。 */
import { t } from "./i18n";
import type { UsageRange } from "./gateway-model";
import { onTabListKeyDown } from "./tablist-keys";

export function requestLogAgent(agent: string | undefined): RequestLogFocus["agent"] {
  const normalized = agent?.trim();
  return normalized ? normalized : undefined;
}

export type UsageRoute = "gatewayUsage" | "requestLog";

/** 统计表里点一行，切到「请求」页签并按它筛选：Agent、供应商（id 与显示名）或模型，时间段跟着统计页。 */
export type RequestLogFocus = {
  agent?: string;
  relayId?: string;
  relayLabel?: string;
  /** 点的是「未知」供应商行（请求没有供应商归属）；relayId 为空时靠它区分于「全部供应商」。 */
  relayUnknown?: boolean;
  model?: string;
  range?: UsageRange;
};

const OPEN_REQUESTS_EVENT = "codexplus:open-requests";

export function openRequestLog(focus: RequestLogFocus) {
  window.dispatchEvent(new CustomEvent<RequestLogFocus>(OPEN_REQUESTS_EVENT, { detail: focus }));
}

export function onOpenRequestLog(
  // 保持与 App.tsx 既有 state 签名的静态类型兼容，同时运行时透传任意非空 agent ID。
  handler: (focus: Omit<RequestLogFocus, "agent"> & { agent?: "codex" | "claude" | "grok" }) => void,
): () => void {
  const listener = (event: Event) => handler(
    ((event as CustomEvent<RequestLogFocus>).detail ?? {}) as Omit<RequestLogFocus, "agent"> & { agent?: "codex" | "claude" | "grok" },
  );
  window.addEventListener(OPEN_REQUESTS_EVENT, listener);
  return () => window.removeEventListener(OPEN_REQUESTS_EVENT, listener);
}

export function UsageTabs({ value, onChange }: { value: UsageRoute; onChange: (next: UsageRoute) => void }) {
  const tabs: Array<{ id: UsageRoute; label: string }> = [
    { id: "gatewayUsage", label: t("统计") },
    { id: "requestLog", label: t("请求") },
  ];
  return (
    <nav aria-label={t("用量")} className="tp-tabs usage-tabs" onKeyDown={onTabListKeyDown} role="tablist">
      {tabs.map((tab) => (
        <button aria-selected={value === tab.id} data-active={value === tab.id} key={tab.id} onClick={() => onChange(tab.id)} role="tab" tabIndex={value === tab.id ? 0 : -1} type="button">
          {tab.label}
        </button>
      ))}
    </nav>
  );
}
