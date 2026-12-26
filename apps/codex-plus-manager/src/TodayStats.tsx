/** 首页「今日」一排数字：调用、成功率、Tokens、估算费用。读取中或还没请求时照样占位，版面不跳。 */
import { CxStats } from "./cx-layout";
import { agentName, cacheHitRate, formatMoney, formatTokens, type UsageSummary } from "./gateway-model";
import { formatUsagePercentValue } from "./usage-visuals-model";
import { successRate } from "./hub-overview-model";
import { t, tf } from "./i18n";

export function TodayStats({ usage }: { usage: UsageSummary | null }) {
  const totals = usage?.totals;
  const rate = totals ? successRate(totals) : null;
  const cache = totals ? cacheHitRate(totals) : null;
  const cost = (usage?.costs ?? []).filter((item) => item.amount > 0).map((item) => formatMoney(item.amount, item.currency)).join(" + ");
  const empty = !usage ? t("读取中…") : totals?.calls === 0 ? t("今天还没有经过本地服务的请求。") : null;
  const groups = usage?.byAgent ?? [];
  const agentTotal = groups.reduce((sum, group) => sum + group.calls, 0) || 1;
  const shares = groups.map((group) => ({
    agent: group.key, label: `${agentName(group.key)} ${formatUsagePercentValue(group.calls / agentTotal)}%`,
  }));
  return (
    <CxStats
      items={[
        {
          label: t("调用"), value: totals ? totals.calls : "—",
          hint: empty ?? (shares.length ? (
            <span aria-label={t("按 Agent 拆分")} className="hub-split-text">
              {shares.map(({ agent, label }) => <span key={agent}>{label}</span>)}
            </span>
          ) : null),
          hintTitle: empty ?? shares.map(({ label }) => label).join(" · "),
        },
        { label: t("成功率"), value: rate === null ? "—" : `${formatUsagePercentValue(rate, 1)}%`, hint: totals?.errors ? tf("{0} 次出错", [totals.errors]) : null },
        { label: "Tokens", value: totals?.calls ? formatTokens(totals.inputTokens + totals.outputTokens) : "—", hint: cache === null ? null : tf("缓存命中 {0}%", [formatUsagePercentValue(cache)]) },
        { label: t("估算费用"), value: cost || "—", hint: cost ? null : t("设置单价后估算"), hintTitle: cost ? undefined : t("在供应商里填上价格后估算") },
      ]}
    />
  );
}
