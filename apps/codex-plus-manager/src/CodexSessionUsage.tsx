import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { formatMoney, formatRequestCost, formatTokens, type UsageCost, type UsageRange } from "./gateway-model";
import { formatUsagePercentValue } from "./usage-visuals-model";
import { intlLocale, t, tf } from "./i18n";

type SessionTotals = {
  recordCount: number;
  inputTokens: number;
  outputTokens: number;
  cachedTokens: number | null;
  pricedTokens: number;
  costs: UsageCost[];
};

type SessionHistory = {
  status: "ok";
  enabled: boolean;
  processing: boolean;
  pendingFiles: number;
  complete: boolean;
  totals: SessionTotals;
  rows: (SessionTotals & { date: string; role: "main" | "subagent" | "unknown"; model: string })[];
};

function Counts({ totals }: { totals: SessionTotals }) {
  const { inputTokens, outputTokens, cachedTokens, recordCount, pricedTokens, costs } = totals;
  const known = cachedTokens !== null && inputTokens > 0;
  const cost = costs.map(item => item.amount === 0 ? formatMoney(0, item.currency) : formatRequestCost(item)).join(" + ");
  const partial = pricedTokens > 0 && pricedTokens < inputTokens + outputTokens;
  return (
    <>
      <td>{recordCount.toLocaleString(intlLocale())}</td>
      <td title={inputTokens.toLocaleString(intlLocale())}>{formatTokens(inputTokens)}</td>
      <td title={outputTokens.toLocaleString(intlLocale())}>{formatTokens(outputTokens)}</td>
      <td title={cachedTokens === null ? t("部分记录缺少缓存计数。") : cachedTokens.toLocaleString(intlLocale())}>
        {known ? `${formatTokens(cachedTokens)} · ${formatUsagePercentValue(cachedTokens / inputTokens)}%` : "—"}
      </td>
      <td title={partial ? tf("可计价 {0} Tokens", [pricedTokens.toLocaleString(intlLocale())]) : undefined}>
        {cost || "—"}{partial ? "*" : ""}
      </td>
    </>
  );
}

const PAGE_SIZE = 20;

/** 只在用户展开时挂载。切换范围、刷新或收起都会释放上一次查询及其定时器。 */
export function CodexSessionUsage({ id, range, onRetry }: { id: string; range: UsageRange; onRetry: () => void }) {
  const [history, setHistory] = useState<SessionHistory | null>(null);
  const [failed, setFailed] = useState(false);
  const [limit, setLimit] = useState(PAGE_SIZE);
  useEffect(() => {
    let cancelled = false;
    let timer: number | undefined;
    const read = async () => {
      try {
        const result = await invoke<SessionHistory | { status: "failed" }>("load_codex_session_usage", { range });
        if (cancelled) return;
        if (result.status !== "ok") {
          setFailed(true);
          return;
        }
        setHistory(result);
        // 索引按批更新。后台一批结束后有 10 秒冷却期，大目录等下一批再读。
        if (result.processing) timer = window.setTimeout(read, 1500);
        else if (result.pendingFiles > 0) timer = window.setTimeout(read, 10500);
      } catch {
        if (!cancelled) setFailed(true);
      }
    };
    void read();
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [range]);

  const roles = { main: t("主会话"), subagent: t("子代理"), unknown: t("未知") };
  return (
    <section aria-label={t("本机会话（含直连）")} className="cx-card gw-session-usage" id={id}>
      {failed ? (
        <div className="gw-session-source" role="alert">
          <span>{t("本机用量历史暂不可用。")}</span>
          <button className="cx-secondary" onClick={onRetry} type="button">{t("重试")}</button>
        </div>
      ) : !history ? <p role="status">{t("正在读取…")}</p> : !history.enabled ? (
        <p>{t("在 Codex 的「Codex++ 设置 → 拓展权限」中开启「本机用量历史」后刷新。此权限也允许拓展读取工具记录。")}</p>
      ) : (
        <>
          <p className="gw-muted">{t("包含本机 Codex 的直连和代理会话，可能与上方统计重叠。一条计量记录可能包含多次调用。")}</p>
          {history.processing ? <p role="status">{t("正在更新本机会话索引…")}</p> : null}
          {!history.processing && history.pendingFiles > 0 ? <p role="status">{tf("还有 {0} 个会话文件等待索引，完成后会自动更新。", [history.pendingFiles])}</p> : null}
          {!history.processing && !history.pendingFiles && !history.complete ? <p role="status">{t("历史记录不完整，仅显示已核实的用量。")}</p> : null}
          {history.rows.length ? (
            <>
              <div className="gw-session-scroll">
                <table aria-label={t("本机用量历史")}>
                  <thead>
                    <tr>
                      <th scope="col">{t("日期")}</th><th scope="col">{t("角色")}</th><th scope="col">{t("模型")}</th>
                      <th scope="col">{t("计量记录")}</th><th scope="col">{t("输入")}</th><th scope="col">{t("输出")}</th>
                      <th scope="col">{t("缓存读取 / 命中率")}</th><th scope="col">{t("估算费用")}</th>
                    </tr>
                  </thead>
                  <tbody>
                    <tr className="gw-session-total">
                      <th colSpan={3} scope="row">{tf("合计 · {0} Tokens", [formatTokens(history.totals.inputTokens + history.totals.outputTokens)])}</th>
                      <Counts totals={history.totals} />
                    </tr>
                    {history.rows.slice(0, limit).map(row => (
                      <tr key={[row.date, row.role, row.model].join(":")}>
                        <td>{row.date}</td><td>{roles[row.role]}</td>
                        <th className="gw-session-model" scope="row" title={row.model}>{row.model || t("未知")}</th>
                        <Counts totals={row} />
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
              {history.totals.costs.length ? <p className="gw-muted">{t("费用按供应商标准价或本机缓存的公开价估算。* 表示只有部分用量可计价。")}</p> : null}
              {history.rows.length > limit ? (
                <button className="cx-secondary" onClick={() => setLimit(value => value + PAGE_SIZE)} type="button">{t("显示更多")}</button>
              ) : null}
            </>
          ) : history.complete && !history.processing ? <p>{t("这段时间没有本机会话用量。")}</p> : null}
        </>
      )}
    </section>
  );
}
