/** 首页「今日」一排数字：调用、成功率、Tokens、估算费用。读取中或还没请求时照样占位，版面不跳。 */
import { CxStats } from "./cx-layout";
import { agentName, cacheHitRate, formatMoney, formatTokens, type UsageSummary } from "./gateway-model";
import { successRate } from "./hub-overview-model";
import { t, tf } from "./i18n";

export function TodayStats({ usage }: { usage: UsageSummary | null }) {
  const totals = usage?.totals;
  const rate = totals ? successRate(totals) : null;
  const cache = totals ? cacheHitRate(totals) : null;
  const cost = (usage?.costs ?? []).filter((item) => item.amount > 0).map((item) => formatMoney(item.amount, item.currency)).join(" + ");
  const empty = !usage ? t("读取中…") : totals?.calls === 0 ? t("今天还没有经过本地服务的请求。") : null;
  const splitText = usage ? agentSplitText(usage) : null;
  return (
    <CxStats
      items={[
        { label: t("调用"), value: totals ? totals.calls : "—", hint: empty ?? (splitText ? <span aria-label={t("按 Agent 拆分")} className="hub-split-text">{splitText}</span> : null), hintTitle: empty ?? splitText ?? undefined },
        { label: t("成功率"), value: rate === null ? "—" : `${(rate * 100).toFixed(1)}%`, hint: totals?.errors ? tf("{0} 次出错", [totals.errors]) : null },
        { label: "Tokens", value: totals?.calls ? formatTokens(totals.inputTokens + totals.outputTokens) : "—", hint: cache === null ? null : tf("缓存命中 {0}%", [Math.round(cache * 100)]) },
        { label: t("估算费用"), value: cost || "—", hint: cost ? null : t("在供应商里填上价格后估算") },
      ]}
    />
  );
}

/** 今日调用按 Agent 拆分，一行文字（「Codex 56% · Claude Code 44%」）。 */
function agentSplitText(usage: UsageSummary): string | null {
  const groups = usage.byAgent;
  const agentTotal = groups.reduce((sum, group) => sum + group.calls, 0) || 1;
  if (!groups.length) return null;
  return groups.map((group) => `${agentName(group.key)} ${Math.round((group.calls / agentTotal) * 100)}%`).join(" · ");
}
