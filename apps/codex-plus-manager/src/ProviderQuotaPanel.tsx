import { AppSelect } from "./AppSelect";
import { useEffect, useId, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ChartColumn, CalendarDays, ChartLine, RefreshCw } from "lucide-react";
import { Button } from "./components/ui/button";
import { intlLocale, t, tf } from "./i18n";
import { formatRemaining, maskAccountName, quotaWindowLabel, type GatewayPoolEntry, type QuotaObservation, type QuotaWindow } from "./gateway-model";
import { quotaHistoryRange, quotaReadingGap, quotaCursorReading, quotaCycle, quotaPace, quotaPercentLeft, quotaTimeScale, quotaShortWindowBand, quotaTrend } from "./quota-timeline";
import { QuotaHistory } from "./QuotaHistory";
import { QuotaCalendar, QuotaEvents } from "./QuotaCalendar";
import "./ProviderQuotaPanel.css";

function quotaDate(value: number): string {
  return new Date(value).toLocaleString(intlLocale(), { month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", hour12: false });
}

function windowName(window: QuotaWindow): string {
  const label = quotaWindowLabel(window);
  return label.args.length ? tf(label.text, label.args) : t(label.text);
}

/** 允许对系统高精度时钟与渲染端 Date.now() 之间的极小前倾安排短延迟补刷，但绝不信任明显位于未来的异常时间戳。 */
const CLOCK_SKEW_CATCHUP_MAX_MS = 5_000;

function latestQuotaObservedMs(
  entries: readonly GatewayPoolEntry[],
  observations: readonly QuotaObservation[] = [],
): number | undefined {
  let latest: number | undefined;
  const note = (at: number | null | undefined) => {
    if (typeof at === "number" && Number.isFinite(at) && at > 0) {
      latest = latest === undefined ? at : Math.max(latest, at);
    }
  };
  for (const entry of entries) {
    const quota = entry.quota;
    if (!quota) continue;
    note(quota.updatedAtMs);
    for (const window of quota.windows) note(window.observedAtMs);
  }
  for (const point of observations) note(point.observedAtMs);
  return latest;
}

function useQuotaClock(latestObservedMs?: number) {
  const [tick, setTick] = useState(Date.now);
  const now = Math.max(tick, Date.now());
  useEffect(() => {
    const timer = setInterval(() => setTick(Date.now()), 30_000);
    return () => clearInterval(timer);
  }, []);
  const leadMs = latestObservedMs != null
    && latestObservedMs > now
    && latestObservedMs - now <= CLOCK_SKEW_CATCHUP_MAX_MS
    ? latestObservedMs - now
    : null;
  useEffect(() => {
    if (leadMs == null) return;
    const timer = setTimeout(() => setTick(Date.now()), leadMs + 20);
    return () => clearTimeout(timer);
  }, [leadMs, latestObservedMs]);
  return now;
}

/** 在原有供应商详情里补充剩余比例、进度和准确的重置时间。 */
export function AccountQuotaDetails({ entry }: { entry: GatewayPoolEntry }) {
  const now = useQuotaClock(latestQuotaObservedMs([entry]));
  const quota = entry.quota;
  return <div className="gw-account-quota-details">
    <div className="gw-account-windows">
      {quota?.windows.length ? quota.windows.map((window, index) => {
        const name = windowName(window);
        const left = quotaPercentLeft(quota, window, now, entry.subscriptionPolicy?.maxAgeSeconds);
        return <div className="gw-account-window" key={`${window.windowMinutes}:${index}`} data-tone={left === null ? "unknown" : left <= 10 ? "low" : left <= 30 ? "mid" : "ok"}>
          <div><b>{name}</b><strong>{left === null ? t("待刷新") : tf("剩余 {0}%", [left])}</strong></div>
          <div className="gw-account-reset-time">{window.resetsAtMs ? <><time dateTime={new Date(window.resetsAtMs).toISOString()}>{quotaDate(window.resetsAtMs)}</time><span>{window.resetsAtMs > now ? tf("{0} 后重置", [formatRemaining(window.resetsAtMs - now)]) : t("已到重置时间，请刷新")}</span></> : t("未提供重置时间")}</div>
          <div className="gw-account-progress" role="progressbar" aria-label={tf("{0}剩余额度", [name])} aria-valuemin={0} aria-valuemax={100} aria-valuenow={left ?? undefined} aria-valuetext={left === null ? t("待刷新") : undefined}><i style={{ width: `${left ?? 0}%` }} /></div>
        </div>;
      }) : <p className="gw-muted">{entry.account ? t("尚未取得官方用量") : t("尚未取得套餐用量")}</p>}
    </div>
    {entry.account === "chatgpt" ? <span className="gw-muted">{t("Credit 状态")}{t("：")}{quota?.creditsAvailable == null ? t("未知") : quota.creditsAvailable ? t("可用") : t("不可用")}</span> : null}
  </div>;
}

export function QuotaCards({ entries, busy, refresh }: {
  entries: GatewayPoolEntry[];
  busy?: string | null;
  refresh?: (entry: GatewayPoolEntry) => void;
}) {
  const now = useQuotaClock(latestQuotaObservedMs(entries));
  return <div className="gw-quota-cards">{entries.map(entry =>
    <QuotaCard key={entry.id} entry={entry} now={now} busy={busy} refresh={refresh} />
  )}</div>;
}

function useQuotaHistory(entry: GatewayPoolEntry) {
  const [loaded, setLoaded] = useState<{ id: string; data: QuotaObservation[] | null }>();
  useEffect(() => {
    let active = true;
    const id = entry.id;
    invoke<QuotaObservation[]>("load_gateway_quota_history", { id }).then(
      data => { if (active) setLoaded({ id, data }); },
      () => { if (active) setLoaded({ id, data: null }); },
    );
    return () => { active = false; };
  }, [entry.id, entry.quota?.updatedAtMs]);
  return loaded?.id === entry.id ? loaded : undefined;
}

type WindowQuotaValue = {
  windowMinutes: number | null;
  usedPercent: number;
  deltaPercent: number;
  observedCostUsd: number;
  equivalentFullUsd: number;
  remainingUsd: number;
  requestCount: number;
  unpricedRequests: number;
  confidence: "high" | "medium" | "low";
  basis: "interval" | "cycle";
  fromMs: number;
  toMs: number;
  note: string;
};

type QuotaValueSummary = {
  providerId: string;
  windows: WindowQuotaValue[];
  localIntervals: [number | null, number, number][];
};

function useQuotaValue(entry: GatewayPoolEntry) {
  const [loaded, setLoaded] = useState<{ id: string; at?: number; data: QuotaValueSummary }>();
  useEffect(() => {
    let active = true;
    const id = entry.id;
    invoke<QuotaValueSummary>("load_gateway_quota_value", { id }).then(
      summary => { if (active && summary?.providerId === id) setLoaded({ id, at: entry.quota?.updatedAtMs, data: summary }); },
      () => { if (active) setLoaded(undefined); },
    );
    return () => { active = false; };
  }, [entry.id, entry.quota?.updatedAtMs]);
  return loaded?.id === entry.id && loaded.at === entry.quota?.updatedAtMs ? loaded.data : undefined;
}

function formatUsd(value: number): string {
  return value >= 100 ? `$${value.toFixed(0)}` : `$${value.toFixed(2)}`;
}

function QuotaCard({ entry, now, busy, refresh }: {
  entry: GatewayPoolEntry; now: number; busy?: string | null; refresh?: (entry: GatewayPoolEntry) => void;
}) {
  const quota = entry.quota;
  const state = useQuotaHistory(entry);
  const estimate = useQuotaValue(entry);
  const [historyTick, setHistoryTick] = useState(0);
  const history = state?.data ?? [];
  // 异步拉取本地历史返回时 QuotaCards 未必同步重渲染，此处对齐最新本地时间并在极小时钟差下短延迟补刷。
  const currentNow = Math.max(now, historyTick, Date.now());
  const latestObservedMs = latestQuotaObservedMs([entry], history);
  const leadMs = latestObservedMs != null
    && latestObservedMs > currentNow
    && latestObservedMs - currentNow <= CLOCK_SKEW_CATCHUP_MAX_MS
    ? latestObservedMs - currentNow
    : null;
  useEffect(() => {
    if (leadMs == null) return;
    const timer = setTimeout(() => setHistoryTick(Date.now()), leadMs + 20);
    return () => clearTimeout(timer);
  }, [leadMs, latestObservedMs]);
  const windows = new Map<number | null, QuotaWindow>();
  for (const point of [...history].sort((a, b) => a.observedAtMs - b.observedAtMs)) windows.set(point.windowMinutes, point);
  for (const window of quota?.windows ?? []) windows.set(window.windowMinutes, window);
  return <article className="gw-quota-card">
    <div className="gw-quota-card-head">
      <div><h3>{maskAccountName(entry.name)}</h3>{entry.plan && <span>{entry.plan}</span>}</div>
      {refresh && <Button size="icon" variant="ghost" aria-label={t("刷新额度")} title={t("刷新额度")} disabled={busy != null} onClick={() => refresh(entry)}>
        <RefreshCw className={busy === `quota:${entry.id}` ? "animate-spin" : undefined} />
      </Button>}
    </div>
    {state?.data === null && <p className="gw-quota-card-note">{t("无法读取本地额度历史")}</p>}
    {!windows.size && <p className="gw-quota-card-note">{state ? t("等待首次额度采样") : t("读取中…")}</p>}
    {windows.size > 0 && <QuotaChart entry={entry} windows={[...windows.values()]} history={history} values={estimate?.windows ?? []} localIntervals={estimate?.localIntervals ?? []} now={currentNow} />}
  </article>;
}

function QuotaChart({ entry, history, windows, values, localIntervals, now }: { localIntervals?: QuotaValueSummary["localIntervals"]; entry: GatewayPoolEntry; history: QuotaObservation[]; windows: QuotaWindow[]; values: WindowQuotaValue[]; now: number }) {
  const [selected, setSelected] = useState<number | "all">("all");
  const [page, setPage] = useState<"history" | "trend" | "calendar">("history");
  const [range, setRange] = useState(0);
  const [hover, setHover] = useState<number | null>(null);
  const tooltipId = useId();
  const quota = entry.quota;
  const age = entry.subscriptionPolicy?.maxAgeSeconds;
  const locale = intlLocale();
  const percent = (value: number) => value.toLocaleString(locale, { maximumFractionDigits: 2 });
  const chatgpt = entry.account === "chatgpt";
  const series = useMemo(() => [...windows].sort((a, b) => (a.windowMinutes ?? Infinity) - (b.windowMinutes ?? Infinity)).map((window, index) => {
    const minutes = window.windowMinutes;
    const cycle = quotaCycle(history, window, quota?.updatedAtMs ?? 0, now, chatgpt);
    const current = quota?.windows.find(item => item.windowMinutes === minutes);
    return {
      key: minutes ?? -1, tone: index % 5, cycle, minutes,
      name: windowName(window),
      last: cycle.latest,
      fresh: Boolean(quota && current && quotaPercentLeft(quota, current, now, age) !== null),
      trend: quotaTrend(cycle.points, minutes, now, quota, age, localIntervals),
      pace: quotaPace(quota, minutes, now, age),
    };
  }), [windows, history, quota, now, age, chatgpt]);
  const focused = series.find(item => item.key === selected);
  const visible = focused ? [focused] : series;
  const calendarWindow = focused ?? series[0];
  const single = visible.length === 1 ? visible[0] : undefined;
  const days = single ? range : 0;
  const plotted = useMemo(() => visible.map(item => ({
    ...item,
    cycles: quotaHistoryRange(item.cycle, days, now),
  })), [focused, series, days, now]);
  const start = days > 0 ? now - days * 86_400_000 : Math.min(...plotted.map(item => {
    const first = item.cycles[0];
    return Math.min(item.cycle.start, first?.fullAt ?? first?.points[0]?.observedAtMs ?? Infinity);
  }));
  const end = Math.max(...visible.map(item => item.cycle.end), days ? now : 0);
  const short = !focused && visible.length > 1
    ? visible.find(item => quotaShortWindowBand(item.cycle, item.minutes, now))
    : undefined;
  const band = short ? quotaShortWindowBand(short.cycle, short.minutes, now) : undefined;
  const scale = quotaTimeScale(start, end, band);
  const x = (ms: number) => 2 + 476 * scale.position(ms);
  const y = (left: number) => 4 + (100 - left) * .96;
  const path = (points: { at: number; left: number }[]) => {
    const vertices = points.flatMap((point, i) => {
      const before = points[i - 1];
      const joins = before ? scale.breakpoints.filter(at => before.at < at && at < point.at).map(at => ({
        at, left: before.left + (point.left - before.left) * (at - before.at) / (point.at - before.at),
      })) : [];
      return [...joins, point];
    });
    return `M${vertices.map(p => `${x(p.at)},${y(p.left)}`).join(" L")}${vertices.length === 1 ? " h0.01" : ""}`;
  };
  const stops = [...new Set(plotted.flatMap(item => [
    ...item.cycles.flatMap(cycle => [cycle.fullAt, ...cycle.points.map(point => point.observedAtMs)]),
    item.trend.forecast?.endAt,
  ]).filter((at): at is number => at !== undefined))].sort((a, b) => a - b);
  const inspected = hover === null ? [] : plotted.map(item => ({
    ...item, reading: quotaCursorReading(item.cycles, hover, item.trend.forecast),
  }));
  const hasFullStart = plotted.some(item => item.cycles.some(cycle => cycle.fullAt !== undefined && cycle.fullAt < cycle.points[0].observedAtMs));
  const hasProjection = visible.some(item => item.trend.forecast);
  const chooseWindow = (key: number | "all") => { setSelected(key); setRange(0); setHover(null); };
  const choosePage = (next: typeof page) => {
    setHover(null);
    setPage(next);
  };
  return <div className="gw-quota-trend">
    <div className="gw-quota-meters">
      {series.map(({ key, tone, name, last, pace, fresh, minutes }) => {
        // 额度待刷新或新采样的估算尚未返回时，不展示上次读数的美元余额。
        const estimate = fresh && last ? values.find(item => item.windowMinutes === minutes
          && item.toMs === last.observedAtMs && Math.abs(item.usedPercent - last.usedPercent) < .01) : undefined;
        const confidenceLabel = estimate
          ? estimate.confidence === "high" ? t("高置信") : estimate.confidence === "medium" ? t("参考") : t("样本较少")
          : "";
        const estimateTip = estimate
          ? tf("区间消耗 {0}% · 本机实测约 {1}（{2} 笔请求）· {3}", [
              percent(estimate.deltaPercent),
              formatUsd(estimate.observedCostUsd),
              String(estimate.requestCount),
              t(estimate.note),
            ])
          : undefined;
        return <div className="gw-quota-meter" data-series={key} data-tone={tone} key={key}>
          <div><span><i />{name}</span><strong>{last && fresh ? tf("剩余 {0}%", [percent(100 - last.usedPercent)]) : t(last ? "待刷新" : "未知")}</strong></div>
          <div className="gw-account-progress" aria-hidden="true"><i style={{ width: `${last && fresh ? 100 - last.usedPercent : 0}%` }} /></div>
          <small>{last?.resetsAtMs ? `${t("重置")} ${quotaDate(last.resetsAtMs)}` : t("未提供重置时间")}
            {pace != null && ` · ${Math.abs(pace) < 1 ? t("接近匀速基线") : tf(pace > 0 ? "比匀速基线多用 {0} 个百分点" : "比匀速基线少用 {0} 个百分点", [percent(Math.abs(pace))])}`}</small>
          {estimate ? (
            <small className="gw-quota-value" title={estimateTip}>
              <span>{tf("100% 约 {0} · 剩余约 {1}", [formatUsd(estimate.equivalentFullUsd), formatUsd(estimate.remainingUsd)])}</span>
              <em data-confidence={estimate.confidence}>{confidenceLabel}</em>
            </small>
          ) : null}
        </div>;
      })}
    </div>
    <div className="gw-quota-view-controls">
      {series.length > 1 ? <div className="mg-segmented" role="group" aria-label={t("额度窗口")}>
        {(page === "trend" ? [{ key: "all" as const, name: t("总览") }, ...series] : series).map(({ key, name }) => {
          const active = (page !== "trend" ? calendarWindow.key : focused?.key ?? "all") === key;
          return <button key={key} type="button" aria-pressed={active} data-active={active} onClick={() => chooseWindow(key)}>{name}</button>;
        })}
      </div> : <b>{series[0].name}</b>}
      <div className="mg-segmented gw-quota-view-picker" role="tablist" aria-label={t("额度视图")}
        onKeyDown={event => {
          if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
          event.preventDefault();
          const tabs = ["history", "trend", "calendar"] as const;
          const next = tabs[(tabs.indexOf(page) + (event.key === "ArrowRight" ? 1 : 2)) % 3];
          event.currentTarget.querySelector<HTMLButtonElement>(`[data-view="${next}"]`)?.focus();
          choosePage(next);
        }}>
        {([{ id: "history", label: locale === "en-US" ? "History" : "历史", Icon: ChartColumn }, { id: "trend", label: "走势", Icon: ChartLine }, { id: "calendar", label: "日历", Icon: CalendarDays }] as const).map(({ id, label, Icon }) =>
          <button key={id} type="button" role="tab" id={`${tooltipId}-${id}`} data-view={id} aria-selected={page === id}
            aria-controls={`${tooltipId}-panel`} data-active={page === id} tabIndex={page === id ? 0 : -1} onClick={() => choosePage(id)}>
            <Icon aria-hidden="true" />{t(label)}
          </button>)}
      </div>
    </div>
    <div id={`${tooltipId}-panel`} className="gw-quota-view-panel" role="tabpanel" aria-labelledby={`${tooltipId}-${page}`}>
      {page === "history" ? <QuotaHistory key={calendarWindow.key} cycle={calendarWindow.cycle}
        now={now} minutes={calendarWindow.minutes} formatDate={quotaDate} /> : page === "calendar" ? <QuotaCalendar key={calendarWindow.key} entry={entry} minutes={calendarWindow.minutes}
        cycle={calendarWindow.cycle} now={now} formatDate={quotaDate} /> : <>
      <div className="gw-quota-curve-heading">
        <h4>{t("剩余额度走势")}</h4>
        {single && <AppSelect ariaLabel={t("额度图表范围")} value={String(range)}
          onChange={value => { setRange(Number(value)); setHover(null); }}
          options={[
            { value: "0", label: t("本周期") },
            { value: "-1", label: t("最近周期") },
            ...[1, 7, 30, 90, 365].map(n => ({ value: String(n), label: n + (locale === "en-US" ? "d" : " 天") })),
            { value: "-2", label: t("全部") },
          ]} />}
      </div>
    <div className="gw-quota-curve">
      <div className="gw-quota-curve-values" aria-hidden="true"><span>100%</span><span>50%</span><span>0%</span></div>
      <div className="gw-quota-curve-plot">
      <svg viewBox="0 0 480 104" preserveAspectRatio="none" role="img" aria-label={t("剩余额度走势")}
        tabIndex={stops.length ? 0 : undefined} aria-describedby={hover !== null ? tooltipId : undefined}
        onPointerMove={event => {
          const rect = event.currentTarget.getBoundingClientRect();
          if (!rect.width) return;
          const curveX = (event.clientX - rect.left) / rect.width * 480;
          const nearest = stops.reduce<number | undefined>((a, b) =>
            a === undefined || Math.abs(x(b) - curveX) < Math.abs(x(a) - curveX) ? b : a, undefined);
          setHover(nearest !== undefined && Math.abs(x(nearest) - curveX) * rect.width / 480 <= 5
            ? nearest : scale.timeAt((curveX - 2) / 476));
        }} onPointerLeave={() => setHover(null)} onBlur={() => setHover(null)}
        onKeyDown={event => {
          if (event.key === "Escape") { setHover(null); return; }
          if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
          event.preventDefault();
          const next = hover === null ? stops.at(event.key === "ArrowLeft" ? -1 : 0)
            : event.key === "ArrowRight" ? stops.find(at => at > hover)
              : stops.reduce<number | undefined>((previous, at) => at < hover ? at : previous, undefined);
          if (next !== undefined) setHover(next);
        }}>
        {band && short && <g data-tone={short.tone} aria-hidden="true">
          <rect className="gw-quota-focus-band" x={x(band.start)} y="4" width={x(band.end) - x(band.start)} height="96" />
          {[band.start, band.end].map(at => <line key={at} className="gw-quota-focus-edge" x1={x(at)} x2={x(at)} y1="4" y2="100" />)}
        </g>}
        {[0, 50, 100].map(value => <line key={value} x1="2" x2="478" y1={y(value)} y2={y(value)} className="gw-quota-trend-grid" />)}
        {now > start && now < end && <line x1={x(now)} x2={x(now)} y1="4" y2="100" className="gw-quota-curve-now" />}
        {plotted.map(({ key, tone, cycles, last, trend: { forecast } }) => <g data-series={key} data-tone={tone} key={key}>
          {cycles.map(({ points, fullAt, resetAt }) => {
            const first = points[0];
            const segments: QuotaObservation[][] = [];
            for (const point of points) {
              const previous = segments.at(-1)?.at(-1);
              if (!previous || quotaReadingGap(previous, point)) segments.push([point]);
              else segments.at(-1)!.push(point);
            }
            return <g key={first.observedAtMs} data-quota-cycle>
              {resetAt != null && resetAt >= start && resetAt <= end && <line x1={x(resetAt)} x2={x(resetAt)}
                y1="4" y2="100" stroke="currentColor" strokeOpacity=".35" strokeDasharray="2 3">
                <title>{t("重置")} {quotaDate(resetAt)}</title>
              </line>}
              {fullAt !== undefined && fullAt < first.observedAtMs && <>
                <path className="gw-quota-trend-start" d={path([{ at: fullAt, left: 100 }, { at: first.observedAtMs, left: 100 - first.usedPercent }])} />
                <line className="gw-quota-trend-start-dot" x1={x(fullAt)} x2={x(fullAt)} y1={y(100)} y2={y(100)} />
              </>}
              <path className="gw-quota-trend-reading"
                d={segments.map(segment => path(segment.map(point => ({ at: point.observedAtMs, left: 100 - point.usedPercent })))).join(" ")} />
            </g>;
          })}
          {forecast && last && <path className="gw-quota-trend-projection" d={path([
            { at: last.observedAtMs, left: 100 - last.usedPercent }, { at: forecast.endAt, left: forecast.endLeft },
          ])} />}
          {last && cycles.length > 0 && <line className="gw-quota-trend-dot" x1={x(last.observedAtMs)} x2={x(last.observedAtMs)}
            y1={y(100 - last.usedPercent)} y2={y(100 - last.usedPercent)} />}
        </g>)}
        {hover != null && <line x1={x(hover)} x2={x(hover)} y1="4" y2="100" className="gw-quota-curve-crosshair" />}
        {inspected.map(({ key, tone, reading }) => reading && <line key={key} data-tone={tone} data-kind={reading.kind}
          x1={x(reading.at)} x2={x(reading.at)} y1={y(reading.left)} y2={y(reading.left)} className="gw-quota-inspect-point" />)}
      </svg>
      {hover !== null && <div id={tooltipId} className="gw-quota-inspect" role="tooltip" style={{
        left: `clamp(0px, calc(${x(hover) / 4.8}% + ${scale.position(hover) > .6 ? -224 : 8}px), max(0px, calc(100% - 216px)))`,
      }}>
        <time>{quotaDate(hover)}</time>
        {inspected.map(({ key, tone, name, reading }) => <div key={key} className="gw-quota-inspect-row" data-tone={tone}>
          <b><i />{name}</b>{reading ? <>
            <strong>{percent(reading.left)}%</strong>
            <small>{t(reading.kind === "sample" ? "额度实测" : reading.kind === "start" ? "推定满额起点" : "速率推算")}
              {reading.kind !== "forecast" && ` · ${quotaDate(reading.at)}`}</small>
          </> : <small>{t("该时刻无读数")}</small>}
        </div>)}
      </div>}
      </div>
      <div className="gw-quota-trend-axis"><span>{quotaDate(start)}</span><span>{quotaDate(end)}{end > now ? ` · ${t("重置")}` : ""}</span></div>
    </div>
    {band && short && <div className="gw-quota-focus-caption" data-tone={short.tone}>
      <b><i />{short.name}</b>
      <span>{t("开始")} <time>{quotaDate(band.start)}</time></span>
      <span>{t("重置")} <time>{quotaDate(band.end)}</time></span>
      {scale.expanded && <span className="gw-quota-focus-scale">{t("分段时间轴 · 短窗口放大")}</span>}
    </div>}
    <div className="gw-quota-trend-key"><span>{t("额度实测")}</span>
      {hasFullStart && <span data-line="start">{t("推定满额起点")}</span>}
      {hasProjection && <span data-line="projection">{t("速率推算")}</span>}
    </div>
    <div className="gw-quota-curve-readings">
      {plotted.map(({ key, tone, name, last, cycle, trend: { forecast, reason } }) => {
        const eta = cycle.waiting ? (locale === "en-US" ? "Awaiting active window" : "等待窗口启动，暂不预测") : forecast ? (forecast.endsEmpty ? tf("按此速度，约 {0} 用完", [quotaDate(forecast.endAt)])
          : forecast.reachesReset ? tf("重置时预计剩余 {0}%", [percent(forecast.endLeft)])
            : tf("短期推算：{0} 剩余 {1}%", [quotaDate(forecast.endAt), percent(forecast.endLeft)]))
          : !last ? t("等待首次额度采样") : reason === "stale" ? t("最近读数已过期，暂不预测")
            : reason === "unattributed" ? t("本机消耗样本不足，暂不预测")
            : reason === "flat" ? t("消耗变化太小，暂不预测") : reason === "exhausted" ? t("最近实测已用完")
              : tf("已记录 {0} 个样本，暂不预测", [cycle.points.length]);
        return <div className="gw-quota-curve-reading" data-series={key} data-tone={tone} key={key}>
          <b><i />{name}</b><span>{last ? `${percent(100 - last.usedPercent)}% · ${quotaDate(last.observedAtMs)}` : t("未报告")}</span>
          <span data-forecast={Boolean(forecast)} title={forecast ? tf("近期每小时消耗约 {0} 个百分点", [percent(forecast.perHour)]) : undefined}>{eta}</span>
        </div>;
      })}
    </div>
      {single && <QuotaEvents events={single.cycle.events.filter(e => e.at >= start && e.at <= end)} formatDate={quotaDate} />}
      </>}
    </div>
  </div>;
}
