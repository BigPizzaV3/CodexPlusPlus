import { AppSelect } from "./AppSelect";
import { useMemo, useState } from "react";
import { getLanguage } from "./i18n";
import { QuotaEvents } from "./QuotaCalendar";
import { quotaBars, type quotaCycle } from "./quota-timeline";
import "./QuotaHistory.css";

export function QuotaHistory({ cycle, now, minutes, formatDate }: {
  cycle: ReturnType<typeof quotaCycle>; now: number; minutes: number | null; formatDate: (time: number) => string;
}) {
  const en = getLanguage() === "en";
  const [days, setDays] = useState(minutes === 300 ? 2 : 30);
  const [index, setIndex] = useState<number>();
  const first = Math.min(cycle.cycles[0]?.points[0].observedAtMs ?? now, cycle.idle[0]?.start ?? now, cycle.events[0]?.at ?? now);
  const start = days ? now - days * 86400000 : Math.min(first, now - 3600000);
  const pct = (at: number) => 100 * (at - start) / (now - start);
  const bars = useMemo(() => quotaBars(cycle, start, now, 64), [cycle, start, now]);
  const events = cycle.events.filter(e => e.at >= start && e.at <= now);
  const resets = events.filter(e => ["card", "natural", "possibleGpt", "expiry"].includes(e.kind));
  const idleMinutes = Math.round(bars.reduce((sum, b) => sum + b.idleMs, 0) / 60000);
  const duration = en ? Math.floor(idleMinutes / 60) + " h " + idleMinutes % 60 + " min"
    : Math.floor(idleMinutes / 60) + " 小时 " + idleMinutes % 60 + " 分钟";
  const selected = index == null ? undefined : bars[index];
  const reading = selected ? selected.sample : cycle.latest;
  const idleText = en ? "Estimated idle" : "推定空转";
  const unknown = en ? "No sample" : "无采样";
  const name = en ? "Remaining quota" : "剩余额度";
  let lastLabel = -10;
  return <div className="gw-quota-history">
    <div className="qh-head">
      <div aria-live="polite">
        <strong>{reading ? Number((100 - reading.usedPercent).toFixed(2)) + "%" : selected?.idleMs ? idleText : "—"}</strong>
        <div>{reading ? name + " · " + formatDate(reading.observedAtMs) : selected
          ? formatDate(selected.start) + " – " + formatDate(selected.end) + (selected.idleMs ? "" : " · " + unknown) : unknown}</div>
      </div>
      <AppSelect ariaLabel={en ? "History range" : "历史范围"} value={String(days)}
        onChange={value => { setIndex(undefined); setDays(Number(value)); }}
        options={[1, 2, 7, 30, 90, 365, 0].map(d => ({
          value: String(d),
          label: d === 0 ? (en ? "All" : "全部") : d === 2 ? (en ? "48 hours" : "48 小时") : d + (en ? " days" : " 天"),
        }))} />
    </div>
    <div className="qh-plot" tabIndex={0} role="group" aria-label={name}
      onPointerLeave={() => setIndex(undefined)} onBlur={() => setIndex(undefined)}
      onKeyDown={e => {
        if (e.key === "Escape") setIndex(undefined);
        if (e.key !== "ArrowRight" && e.key !== "ArrowLeft") return;
        e.preventDefault();
        setIndex(Math.max(0, Math.min(63, (index ?? 63) + (e.key === "ArrowRight" ? 1 : -1))));
      }}>
      {[0,50,100].map(n => <div className="qh-grid" key={n} style={{bottom:n+"%"}}><span>{n}%</span></div>)}
      {cycle.idle.filter(s => s.end > start && s.start < now).map(s => {
        const left = Math.max(0,pct(s.start));
        return <i key={s.start} className="gw-idle-pattern" style={{left:left+"%",width:(pct(s.end)-left)+"%"}} />;
      })}
      {bars.map(({sample, idleMs, start: at, end}, i) =>
        <div className="qh-cell" key={i} data-hover={i === index || undefined}
          title={formatDate(at) + " – " + formatDate(end) + (idleMs ? " · " + idleText + " " + Math.round(idleMs/60000) + " min" : "")}
          onPointerEnter={() => setIndex(i)} onPointerDown={() => setIndex(i)}>
          {sample && <i style={{height:(100 - sample.usedPercent)+"%"}} />}
        </div>)}
      {resets.map(e => {
        const x = pct(e.at);
        if (x - lastLabel < 8) return null;
        lastLabel = x;
        const label = e.kind === "card" ? (en ? "Card" : "用卡") : e.kind === "possibleGpt" ? (en ? "GPT?" : "疑似 GPT")
          : e.kind === "expiry" ? (en ? "Expiry" : "到期") : (en ? "Reset" : "重置");
        return <div className="qh-reset" key={e.at} style={{left:x+"%"}}>
          <span style={{transform:x < 4 ? "none" : x > 96 ? "translateX(-100%)" : undefined}}>{label}</span>
        </div>;
      })}
    </div>
    <div className="qh-axis"><span>{formatDate(start)}</span><span>{formatDate((start+now)/2)}</span><span>{en ? "Now" : "现在"}</span></div>
    <div className="qh-key">
      <span><i />{en ? "Last sample per bar" : "每柱末次实测"}</span>
      {cycle.onDemand && <span><i className="gw-idle-pattern" />{idleText} · {duration}</span>}
      <span><i />{unknown}</span>
    </div>
    <QuotaEvents events={events} formatDate={formatDate} />
  </div>;
}
