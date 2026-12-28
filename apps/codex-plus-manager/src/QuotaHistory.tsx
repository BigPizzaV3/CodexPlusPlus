import { AppSelect } from "./AppSelect";
import { useMemo, useState } from "react";
import { t, tf } from "./i18n";
import { QuotaEvents } from "./QuotaCalendar";
import { quotaBars, type quotaCycle } from "./quota-timeline";
import "./QuotaHistory.css";

export function QuotaHistory({ cycle, now, minutes, formatDate }: {
  cycle: ReturnType<typeof quotaCycle>; now: number; minutes: number | null; formatDate: (time: number) => string;
}) {
  const [days, setDays] = useState(minutes === 300 ? 2 : 30);
  const [index, setIndex] = useState<number>();
  const first = Math.min(cycle.cycles[0]?.points[0].observedAtMs ?? now, cycle.idle[0]?.start ?? now, cycle.events[0]?.at ?? now);
  const start = days ? now - days * 86400000 : Math.min(first, now - 3600000);
  const pct = (at: number) => 100 * (at - start) / (now - start);
  const bars = useMemo(() => quotaBars(cycle, start, now, 64), [cycle, start, now]);
  const events = cycle.events.filter(e => e.at >= start && e.at <= now);
  const resets = events.filter(e => ["card", "natural", "possibleGpt", "expiry"].includes(e.kind));
  const idleMinutes = Math.round(bars.reduce((sum, b) => sum + b.idleMs, 0) / 60000);
  const duration = tf("{0} 小时 {1} 分钟", [Math.floor(idleMinutes / 60), idleMinutes % 60]);
  const selected = index == null ? undefined : bars[index];
  const reading = selected ? selected.sample : cycle.latest;
  const idleText = t("推定空转");
  const unknown = t("无采样");
  const name = t("剩余额度");
  let lastLabel = -10;
  return <div className="gw-quota-history">
    <div className="qh-head">
      <div aria-live="polite">
        <strong>{reading ? Number((100 - reading.usedPercent).toFixed(2)) + "%" : selected?.idleMs ? idleText : "—"}</strong>
        <div>{reading ? name + " · " + formatDate(reading.observedAtMs) : selected
          ? formatDate(selected.start) + " – " + formatDate(selected.end) + (selected.idleMs ? "" : " · " + unknown) : unknown}</div>
      </div>
      <AppSelect ariaLabel={t("历史范围")} value={String(days)}
        onChange={value => { setIndex(undefined); setDays(Number(value)); }}
        options={[1, 2, 7, 30, 90, 365, 0].map(d => ({
          value: String(d),
          label: d === 0 ? t("全部") : d === 2 ? tf("{0} 小时", [48]) : tf("{0} 天", [d]),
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
          title={formatDate(at) + " – " + formatDate(end) + (idleMs ? " · " + idleText + " " + tf("{0} 分钟", [Math.round(idleMs / 60000)]) : "")}
          onPointerEnter={() => setIndex(i)} onPointerDown={() => setIndex(i)}>
          {sample && <i style={{height:(100 - sample.usedPercent)+"%"}} />}
        </div>)}
      {resets.map(e => {
        const x = pct(e.at);
        if (x - lastLabel < 8) return null;
        lastLabel = x;
        const label = e.kind === "card" ? t("用卡") : e.kind === "possibleGpt" ? t("疑似 GPT")
          : e.kind === "expiry" ? t("到期") : t("重置");
        return <div className="qh-reset" key={e.at} style={{left:x+"%"}}>
          <span style={{transform:x < 4 ? "none" : x > 96 ? "translateX(-100%)" : undefined}}>{label}</span>
        </div>;
      })}
    </div>
    <div className="qh-axis"><span>{formatDate(start)}</span><span>{formatDate((start+now)/2)}</span><span>{t("现在")}</span></div>
    <div className="qh-key">
      <span><i />{t("每柱末次实测")}</span>
      {cycle.onDemand && <span><i className="gw-idle-pattern" />{idleText} · {duration}</span>}
      <span><i />{unknown}</span>
    </div>
    <QuotaEvents events={events} formatDate={formatDate} />
  </div>;
}
