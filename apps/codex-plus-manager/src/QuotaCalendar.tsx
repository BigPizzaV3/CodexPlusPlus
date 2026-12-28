import { useRef, useState } from "react";
import { ChevronLeft, ChevronRight } from "lucide-react";
import { Button } from "./components/ui/button";
import { type ResetCredit, type GatewayPoolEntry } from "./gateway-model";
import { intlLocale, t, tf } from "./i18n";
import { quotaCalendarRange, quotaCalendarSlots, quotaPercentLeft, type quotaCycle, type QuotaEvent } from "./quota-timeline";
import "./QuotaCalendar.css";

type Range = ReturnType<typeof quotaCalendarRange>;
type Detail = { id: string; dates: string; status: string };
const slotLabel = { current: "当前窗口", history: "已记录窗口", projected: "后续窗口（推算）" } as const;

function percentAt(at: number, range: Range) {
  return `${100 * (at - range.start) / (range.end - range.start)}%`;
}

function resetCardUsable(card: ResetCredit, now: number) {
  return card.usable && card.status === "available" && (card.expiresAtMs == null || card.expiresAtMs > now);
}

const labels = {
  natural: ["自然重置", "Scheduled reset"], card: ["重置卡已使用", "Credit redeemed"],
  possibleGpt: ["疑似 GPT 直接重置", "Possible GPT reset"], increase: ["额度回升", "Quota increased"],
  rolling: ["滚动回补", "Rolling refill"], expiry: ["窗口到期 · 采样中断", "Expiry · sampling gap"],
};

export function QuotaEvents({ events, formatDate }: { events: QuotaEvent[]; formatDate: (at: number) => string }) {
  const [expanded, setExpanded] = useState(false);
  if (!events.length) return null;
  const en = intlLocale() === "en-US";
  const pct = (used: number) => Number((100 - used).toFixed(2)) + "%";
  return <section className="gw-quota-events">
    <div><strong>{en ? "Resets and increases" : "重置与额度回升"}</strong>
      <span>{en ? "Remaining before → after" : "相邻实测剩余"}</span></div>
    {events.slice(expanded ? 0 : -4).reverse().map(({ kind, at, before, after }) => {
      const gain = Number((before.usedPercent - after.usedPercent).toFixed(2));
      const measurements = formatDate(before.observedAtMs) + " → " + formatDate(after.observedAtMs);
      return <div data-event={kind} key={after.observedAtMs} title={measurements}>
        <time>{formatDate(at)}</time>
        <b>{labels[kind][en ? 1 : 0]}</b>
        <span>{pct(before.usedPercent)} → {pct(after.usedPercent)}</span>
        <strong>{gain > 0 ? "+" + gain + (en ? " pp" : " 个百分点") : "—"}</strong>
      </div>;
    })}
    {events.length > 4 && <button type="button" aria-expanded={expanded} onClick={() => setExpanded(!expanded)}>
      {expanded ? (en ? "Collapse" : "收起") : (en ? "Show all" : "查看全部")} · {events.length}
    </button>}
  </section>;
}

export function QuotaCalendar({ entry, minutes, cycle, now, formatDate: quotaDate }: {
  entry: GatewayPoolEntry; minutes: number | null; cycle: ReturnType<typeof quotaCycle>; now: number; formatDate: (at: number) => string;
}) {
  const [offset, setOffset] = useState(0);
  const [hovered, setHovered] = useState<Detail>();
  const [locked, setLocked] = useState<Detail>();
  const inspected = locked ?? hovered;
  const drag = useRef<{ id: number; x: number; y: number } | null>(null);
  const range = quotaCalendarRange(now, minutes, offset);
  const locale = intlLocale();
  const date = (at: number) => new Date(at).toLocaleDateString(locale, { month: "2-digit", day: "2-digit" });
  const hour = (at: number) => new Date(at).toLocaleTimeString(locale, { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
  const inRange = now >= range.start && now < range.end;
  const move = (page: number) => { setOffset(page); setHovered(undefined); setLocked(undefined); };
  const toggleLock = (detail: Detail) => setLocked(current => current?.id === detail.id ? undefined : detail);
  const idle = cycle.idle.filter(span => span.start < range.end && span.end > range.start);
  const idleLabel = locale === "en-US" ? "Estimated idle" : "推定空转";
  const slots = quotaCalendarSlots(cycle, minutes, now, range);
  const quota = entry.quota;
  const window = quota?.windows.find(window => window.windowMinutes === minutes);
  const left = quota && window ? quotaPercentLeft(quota, window, now, entry.subscriptionPolicy?.maxAgeSeconds) : null;
  const hasReset = cycle.cycles.some(group => group.points.at(-1)?.resetsAtMs != null);
  const resetToCurrent = range.mode === "day" ? "回到本日" : "回到本期";
  const currentPeriod = range.mode === "day" ? "本日" : "本期";

  return <div className="gw-quota-calendar" data-range={range.mode}>
    <div className="gw-quota-calendar-toolbar">
      <div className="gw-quota-calendar-range" aria-live="polite" title={t("拖动日期翻页")}
        onPointerDown={event => {
          if (!event.isPrimary || event.button !== 0) return;
          drag.current = { id: event.pointerId, x: event.clientX, y: event.clientY };
          event.currentTarget.setPointerCapture(event.pointerId);
        }}
        onPointerUp={event => {
          const origin = drag.current;
          if (origin?.id !== event.pointerId) return;
          drag.current = null;
          if (event.currentTarget.hasPointerCapture(event.pointerId)) {
            event.currentTarget.releasePointerCapture(event.pointerId);
          }
          const distance = event.clientX - origin.x;
          if (Math.abs(distance) >= 40 && Math.abs(distance) > Math.abs(event.clientY - origin.y)) {
            move(offset + (distance < 0 ? 1 : -1));
          }
        }}
        onPointerCancel={event => {
          if (drag.current?.id === event.pointerId) drag.current = null;
          if (event.currentTarget.hasPointerCapture(event.pointerId)) {
            event.currentTarget.releasePointerCapture(event.pointerId);
          }
        }}
        onLostPointerCapture={event => {
          if (drag.current?.id === event.pointerId) drag.current = null;
        }}>
        <strong>{date(range.start)}{range.mode !== "day" && ` – ${date(range.end - 1)}`}</strong>
        <span>{Intl.DateTimeFormat().resolvedOptions().timeZone}</span>
      </div>
      <div className="gw-quota-calendar-nav">
        <Button variant="ghost" size="icon" aria-label={t("上一时段")} title={t("上一时段")} onClick={() => move(offset - 1)}><ChevronLeft /></Button>
        {offset === 0 ? <span>{t(currentPeriod)}</span> : <Button variant="ghost" onClick={() => move(0)}>{t(resetToCurrent)}</Button>}
        <Button variant="ghost" size="icon" aria-label={t("下一时段")} title={t("下一时段")} onClick={() => move(offset + 1)}><ChevronRight /></Button>
      </div>
    </div>
    <div className="gw-quota-calendar-scroll">
      <div className="gw-quota-calendar-grid" role="group" aria-label={t("窗口日历")}>
        <div className="gw-quota-calendar-axis">
          {range.ticks.map(at => <span key={at} data-edge={at > range.end - (range.end - range.start) * .06 || undefined}
            style={{ left: percentAt(at, range) }}>
            {range.mode === "day" ? hour(at) : date(at)}
          </span>)}
        </div>
        <div className="gw-quota-calendar-track">
          {range.ticks.slice(1).map(at => <i key={at} aria-hidden="true" className="gw-quota-calendar-tick" style={{ left: percentAt(at, range) }} />)}
          {inRange && <i className="gw-quota-calendar-now" aria-hidden="true" style={{ left: percentAt(now, range) }} />}
          {idle.map(span => {
            const from = Math.max(span.start, range.start);
            const to = Math.min(span.end, range.end);
            const title = idleLabel + " · " + quotaDate(span.start) + " – " + quotaDate(span.end);
            return <span className="gw-quota-idle" key={span.start} title={title} aria-label={title}
              style={{ left: percentAt(from, range), width: ((to - from) / (range.end - range.start) * 100) + "%" }}>
              {(to - from) / (range.end - range.start) > .12 && idleLabel}
            </span>;
          })}
          {slots.map((slot, index) => {
            const marker = slot.start === undefined;
            const remaining = slot.kind === "current" ? left : slot.kind === "history" && slot.sample
              ? Math.round(100 - slot.sample.usedPercent) : null;
            const from = Math.max(slot.start ?? slot.resetAt, range.start);
            const to = Math.min(slot.resetAt, range.end);
            const dates = marker ? quotaDate(slot.resetAt) : `${quotaDate(slot.start!)} – ${quotaDate(slot.resetAt)}`;
            const label = t(slotLabel[slot.kind]);
            const reading = remaining !== null ? tf("剩余 {0}%", [remaining]) : slot.kind === "current" ? t("待刷新") : "";
            const status = [label, slot.kind === "history" && slot.sample && remaining !== null
              ? tf("{0} 实测剩余 {1}%", [quotaDate(slot.sample.observedAtMs), remaining]) : reading].filter(Boolean).join(" · ");
            const itemKey = `${slot.kind}:${slot.resetAt}:${index}`;
            const detail: Detail = { id: itemKey, dates, status };
            const isLocked = locked?.id === itemKey;
            return <button type="button" className="gw-quota-calendar-slot" key={itemKey}
              data-kind={slot.kind} data-marker={marker || undefined} data-stale={slot.kind === "current" && left === null || undefined}
              data-locked={isLocked || undefined} aria-pressed={isLocked}
              style={{ left: percentAt(from, range), width: marker ? undefined : `${100 * (to - from) / (range.end - range.start)}%` }}
              title={`${status} · ${dates}`} aria-label={`${status} · ${dates}`}
              onPointerEnter={() => setHovered(detail)} onPointerLeave={() => setHovered(current => current?.id === itemKey ? undefined : current)}
              onFocus={() => setHovered(detail)} onBlur={() => setHovered(current => current?.id === itemKey ? undefined : current)}
              onClick={() => toggleLock(detail)}>
              {!marker && <span>{reading || (slot.kind === "projected" ? t("预计") : label)}</span>}
            </button>;
          })}
          {!idle.length && !slots.length && <span className="gw-quota-calendar-empty">{t(hasReset ? "此时段无已知窗口" : "未提供重置时间")}</span>}
          {(entry.resetCredits?.credits ?? []).filter(card => resetCardUsable(card, now) &&
            card.expiresAtMs != null && card.expiresAtMs >= range.start && card.expiresAtMs < range.end).map(card => {
            const at = card.expiresAtMs!;
            const dates = quotaDate(at);
            const status = t("主动重置到期");
            const itemKey = `expiry:${card.id}`;
            const detail: Detail = { id: itemKey, dates, status };
            const isLocked = locked?.id === itemKey;
            return <button key={card.id} type="button" className="gw-quota-calendar-expiry" style={{ left: percentAt(at, range) }}
              data-locked={isLocked || undefined} aria-pressed={isLocked}
              aria-label={`${status} · ${dates}`} title={`${status} · ${dates}`}
              onPointerEnter={() => setHovered(detail)} onPointerLeave={() => setHovered(current => current?.id === itemKey ? undefined : current)}
              onFocus={() => setHovered(detail)} onBlur={() => setHovered(current => current?.id === itemKey ? undefined : current)}
              onClick={() => toggleLock(detail)} />;
          })}
        </div>
      </div>
    </div>
    <div className="gw-quota-calendar-footer">
      <div className="gw-quota-calendar-key">
        {Object.entries(slotLabel).filter(([kind]) => kind !== "projected" || !cycle.onDemand).map(([kind, label]) => <span key={kind}><i data-kind={kind} />{t(label)}</span>)}
        {cycle.onDemand && <span><i className="gw-idle-pattern" />{idleLabel}</span>}
        <span><i data-kind="expiry" />{t("主动重置到期")}</span>
        {inRange && <span><i data-kind="now" />{t("当前时间")}</span>}
      </div>
      {inspected && <div className="gw-quota-calendar-detail"><b>{inspected.dates}</b><span>{inspected.status}</span></div>}
    </div>
    <QuotaEvents events={cycle.events.filter(e => e.at >= range.start && e.at < range.end)} formatDate={quotaDate} />
  </div>;
}
