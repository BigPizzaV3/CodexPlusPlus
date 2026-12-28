import { quotaWindowFresh, type ProviderQuota, type QuotaObservation, type QuotaWindow } from "./gateway-model.ts";

export type QuotaSegment = { start: number; end: number; resetAt: number; projected: boolean };

/** 只画官方读数对应的窗口及其后续推算，不把推算伪装成历史记录。 */
export function quotaSegments(window: QuotaWindow, start: number, end: number): QuotaSegment[] {
  const duration = (window.windowMinutes ?? 0) * 60_000;
  const reset = window.resetsAtMs;
  if (!duration || !Number.isFinite(duration) || duration < 0 || reset == null || !Number.isFinite(reset) || end <= start) return [];
  const result: QuotaSegment[] = [];
  const first = Math.max(0, Math.floor((start - reset) / duration) + 1);
  for (let index = first; index < first + 100; index++) {
    const left = reset - duration + index * duration;
    const right = reset + index * duration;
    if (left >= end) break;
    if (right > start) result.push({ start: Math.max(start, left), end: Math.min(end, right), resetAt: right, projected: index > 0 });
  }
  return result;
}

export function quotaPercentLeft(quota: ProviderQuota, window: QuotaWindow, now: number, maxAgeSeconds = 600): number | null {
  return quotaWindowFresh(quota, window, now, maxAgeSeconds) ? Math.round(100 - window.usedPercent) : null;
}

const HOUR = 3_600_000;
const windowHours = (minutes: number | null) => minutes == null ? 30 * 24 : minutes / 60;

/** Percentage-point distance from spending uniformly in this known-length window. */
export function quotaPace(quota: ProviderQuota | null | undefined, minutes: number | null, now: number, maxAgeSeconds = 600): number | undefined {
  const window = quota?.windows.find(item => item.windowMinutes === minutes);
  if (!quota || !window || minutes == null || minutes <= 0 || window.resetsAtMs == null
      || !quotaWindowFresh(quota, window, now, maxAgeSeconds)) return undefined;
  const length = minutes * 60_000;
  const observed = window.observedAtMs ?? quota.updatedAtMs;
  const left = window.resetsAtMs - observed;
  if (left <= 0 || left > length) return undefined;
  return window.usedPercent - (1 - left / length) * 100;
}

export function quotaTrend(history: QuotaObservation[], minutes: number | null, now: number, quota?: ProviderQuota | null, maxAgeSeconds = 600, localIntervals?: readonly [number | null, number, number][]) {
  const hours = windowHours(minutes);
  const horizon = Math.min(35 * 24, Math.max(24, hours * 2)) * HOUR;
  const gapLimit = Math.min(18, Math.max(.75, hours / 12)) * HOUR;
  const ordered = history.filter(point => point.windowMinutes === minutes
    && point.observedAtMs >= now - horizon && point.observedAtMs <= now
    && point.usedPercent >= 0 && point.usedPercent <= 100).sort((a, b) => a.observedAtMs - b.observedAtMs);
  const segments: QuotaObservation[][] = [];
  for (const point of ordered) {
    const segment = segments.at(-1);
    const previous = segment?.at(-1);
    // 拟合比绘图严格，不跨回充或过大的采样间隔。
    if (!segment || !previous || quotaCycleBreak(previous, point) || point.usedPercent < previous.usedPercent
        || Math.abs((point.resetsAtMs ?? 0) - (previous.resetsAtMs ?? 0)) > 5 * 60_000
        || point.observedAtMs - previous.observedAtMs > gapLimit) segments.push([point]);
    else segment.push(point);
  }
  const last = ordered.at(-1);
  const recent = segments.at(-1) ?? [];
  const current = quota?.windows.find(item => item.windowMinutes === minutes);
  const reset = last?.resetsAtMs;
  const noForecast = (reason: "insufficient" | "stale" | "flat" | "exhausted" | "unattributed") => ({ segments, last, forecast: undefined, reason });
  if (!last || reset == null || !quota || !current || current.resetsAtMs !== reset) return noForecast("insufficient");
  if (!quotaWindowFresh(quota, current, now, maxAgeSeconds)
      || (now - last.observedAtMs) > Math.max(maxAgeSeconds * 1000, gapLimit / 2)
      || Math.abs(current.usedPercent - last.usedPercent) > .1) return noForecast("stale");
  if (last.usedPercent >= 100) return noForecast("exhausted");
  const cohort = recent.filter(point => last.observedAtMs - point.observedAtMs <= Math.min(120, hours / 2) * HOUR);
  // 排除无本机请求的消耗跳变，保留账号实测值，只使用跳变后连续的样本推算。
  if (localIntervals) {
    const starts = new Map(localIntervals.filter(([window]) => window === minutes).map(([, from, to]) => [to, from]));
    for (let index = cohort.length - 1; index > 0; index--) {
      const point = cohort[index], previous = cohort[index - 1];
      if (point.usedPercent > previous.usedPercent && starts.get(point.observedAtMs) !== previous.observedAtMs) {
        cohort.splice(0, index);
        if (cohort.length < 3) return noForecast("unattributed");
        break;
      }
    }
  }
  const first = cohort[0];
  const span = first ? last.observedAtMs - first.observedAtMs : 0;
  if (cohort.length < 3 || span < Math.min(4, Math.max(.25, hours / 15)) * HOUR) return noForecast("insufficient");
  const delta = last.usedPercent - first.usedPercent;
  if (delta < 1) return noForecast("flat");
  // 用近期全部读数拟合速率，预测线仍从最后一次实测起步。
  const n = cohort.length;
  const meanX = cohort.reduce((sum, point) => sum + (point.observedAtMs - first.observedAtMs) / HOUR, 0) / n;
  const meanY = cohort.reduce((sum, point) => sum + point.usedPercent, 0) / n;
  let covariance = 0;
  let variance = 0;
  for (const point of cohort) {
    const x = (point.observedAtMs - first.observedAtMs) / HOUR - meanX;
    covariance += x * (point.usedPercent - meanY);
    variance += x * x;
  }
  const perHour = covariance / variance;
  if (!(perHour > 0) || !Number.isFinite(perHour)) return noForecast("flat");
  const exhaustedAt = last.observedAtMs + (100 - last.usedPercent) / perHour * HOUR;
  const endAt = Math.min(reset, exhaustedAt, last.observedAtMs + span * 4);
  if (endAt <= now) return noForecast("stale");
  const endLeft = Math.max(0, 100 - last.usedPercent - (endAt - last.observedAtMs) / HOUR * perHour);
  return { segments, last, reason: undefined, forecast: { endAt, endLeft, perHour, endsEmpty: exhaustedAt <= endAt, reachesReset: endAt === reset } };
}

/** Keep a current reading visible even before a second persisted sample arrives. */
export function quotaCycle(history: QuotaObservation[], window: QuotaWindow, updatedAtMs: number, now: number, chatgpt = false) {
  const latest = { ...window, observedAtMs: window.observedAtMs ?? updatedAtMs };

  const saved = history.find(p => p.cardResetAtMs != null && p.windowMinutes === window.windowMinutes && p.observedAtMs === latest.observedAtMs);
  const raw = quotaRecordedCycles([...history, { ...latest, cardResetAtMs: saved?.cardResetAtMs }].filter(point =>
    point.windowMinutes === window.windowMinutes && point.observedAtMs <= now));
  const onDemand = chatgpt && (window.windowMinutes === 300 || window.windowMinutes === 10080);
  const samples = raw.flatMap(group => group.points);
  const { idle, waiting, active } = onDemand ? quotaActivity(samples) : { idle: [], waiting: undefined, active: samples };
  const cycles = onDemand ? quotaRecordedCycles(active) : raw;
  const lastCycle = cycles.at(-1);
  const tail = lastCycle?.points.at(-1);
  // 本地历史偶尔比内存快照更新一步且重置时间存在秒级微漂：只要当前快照已被归入最新周期，仍视为当前周期。
  const latestAccepted = latest.observedAtMs > 0
    && latest.observedAtMs <= now
    && (latest.resetsAtMs == null || latest.observedAtMs <= latest.resetsAtMs)
    && Boolean(lastCycle?.points.some(point =>
      point.observedAtMs === latest.observedAtMs && point.resetsAtMs === latest.resetsAtMs));
  const current = !waiting && tail && (tail.resetsAtMs === window.resetsAtMs || latestAccepted) ? lastCycle : undefined;
  const end = current ? (tail?.resetsAtMs ?? window.resetsAtMs ?? now) : (window.resetsAtMs ?? now);
  const points = current?.points ?? [];
  const start = current?.fullAt ?? points[0]?.observedAtMs ?? end - 60_000;
  const events = quotaEvents(raw).filter(event =>
    !onDemand || event.kind === "card" || event.before.usedPercent !== 0 ||
    event.before.resetsAtMs == null || Math.abs(event.before.resetsAtMs - event.before.observedAtMs
      - (event.before.windowMinutes ?? 0) * 60_000) > 30_000);
  return { points, current, cycles, events, idle, waiting, onDemand, latest: samples.at(-1), start: Math.min(start, end - 60_000), end };
}

export type IdleInterval = { start: number; end: number };

// Unused ChatGPT quotas report a moving deadline about one window from each poll.
// Only count intervals backed by adjacent samples. Do not bridge offline periods.
function quotaActivity(samples: QuotaObservation[]) {
  const idle: IdleInterval[] = [];
  const active: QuotaObservation[] = [];
  let waiting: "pending" | "idle" | undefined;
  const length = (samples[0]?.windowMinutes ?? 0) * 60_000;
  const maxGap = length === 300 * 60_000 ? 30 * 60_000 : 2 * HOUR;
  const floating = (p: QuotaObservation) => p.usedPercent === 0 && p.resetsAtMs != null
    && Math.abs(p.resetsAtMs - p.observedAtMs - length) <= 30_000;
  for (let i = 0; i < samples.length;) {
    const first = samples[i];
    if (!floating(first)) { active.push(first); i++; continue; }
    let j = i + 1;
    while (j < samples.length && floating(samples[j]) && !samples[j].cardResetAtMs
      && samples[j].observedAtMs - samples[j - 1].observedAtMs <= maxGap) j++;
    const last = samples[j - 1];
    const next = samples[j];
    const prev = samples[i - 1];
    const moved = last.resetsAtMs! - first.resetsAtMs! > 30_000;
    const activation = next?.resetsAtMs != null && next.usedPercent > 0 && !next.cardResetAtMs
      && next.observedAtMs - last.observedAtMs <= maxGap ? next.resetsAtMs - length : undefined;
    const anchored = activation != null && activation >= last.observedAtMs && activation <= next.observedAtMs;
    const end = anchored ? activation : last.observedAtMs;
    if (moved || (anchored && end - first.observedAtMs > 30_000)) {
      const boundary = first.cardResetAtMs ?? (prev && !floating(prev) ? prev.resetsAtMs : undefined);
      const start = boundary != null && boundary <= first.observedAtMs
        && first.observedAtMs - boundary <= maxGap ? boundary : first.observedAtMs;
      idle.push({ start, end });
      if (!next) waiting = "idle";
    } else if (!next) {
      waiting = "pending";
    } else if (Math.abs((next.resetsAtMs ?? 0) - first.resetsAtMs!) <= 30_000) {
      active.push(...samples.slice(i, j));
    }
    i = j;
  }
  return { idle, waiting, active };
}

export function quotaBars(cycle: ReturnType<typeof quotaCycle>, start: number, end: number, count: number) {
  const step = (end - start) / count;
  const bars = Array.from({ length: count }, (_, i) => ({
    start: start + i * step, end: start + (i + 1) * step,
    sample: undefined as QuotaObservation | undefined, idleMs: 0,
  }));
  const index = (at: number) => Math.max(0, Math.min(count - 1, Math.floor((at - start) / step)));
  for (const group of cycle.cycles) for (const point of group.points) {
    if (point.observedAtMs >= start && point.observedAtMs <= end) bars[index(point.observedAtMs)].sample = point;
  }
  for (const interval of cycle.idle) {
    for (let i = index(interval.start); i <= index(interval.end); i++) {
      const bar = bars[i];
      bar.idleMs += Math.max(0, Math.min(interval.end, bar.end) - Math.max(interval.start, bar.start));
    }
  }
  return bars;
}

/** Enlarge the observed part of an active five-hour window, including rolling windows. */
export function quotaShortWindowBand(cycle: ReturnType<typeof quotaCycle>, minutes: number | null, now: number) {
  if (minutes !== 300 || !cycle.current || cycle.end <= now) return undefined;
  const observedStart = cycle.current.fullAt ?? cycle.points[0]?.observedAtMs;
  if (observedStart === undefined || observedStart > now || observedStart >= cycle.end) return undefined;
  return { start: Math.max(observedStart, cycle.end - minutes * 60_000), end: cycle.end };
}

function cardBetween(a: QuotaObservation, b: QuotaObservation) {
  const at = b.cardResetAtMs;
  return at != null && at > a.observedAtMs && at <= b.observedAtMs ? at : undefined;
}

export type QuotaEvent = {
  kind: "natural" | "card" | "possibleGpt" | "increase" | "rolling" | "expiry";
  at: number; before: QuotaObservation; after: QuotaObservation;
};

function quotaEvents(cycles: QuotaRecordedCycle[]) {
  const events: QuotaEvent[] = [];
  let before: QuotaObservation | undefined;
  for (const cycle of cycles) for (const after of cycle.points) {
    const a = before;
    before = after;
    if (!a) continue;
    const card = cardBetween(a, after);
    const oldEnd = a.resetsAtMs;
    const gain = a.usedPercent - after.usedPercent;
    const newPeriod = after === cycle.points[0];
    if (card != null) {
      events.push({ kind: "card", at: card, before: a, after });
    } else if (oldEnd != null && oldEnd <= after.observedAtMs && oldEnd !== after.resetsAtMs) {
      const confirmed = after.resetsAtMs != null && after.resetsAtMs > oldEnd && !quotaReadingGap(a, after);
      events.push({ kind: confirmed ? "natural" : "expiry", at: oldEnd, before: a, after });
    } else if (gain > 0) {
      const moving = !newPeriod && oldEnd != null && after.resetsAtMs != null
        && after.resetsAtMs > oldEnd && Math.abs(after.resetsAtMs - oldEnd - (after.observedAtMs - a.observedAtMs)) <= 60_000;
      const full = newPeriod && oldEnd != null && oldEnd > after.observedAtMs + 60_000
        && gain > 5 && after.usedPercent <= 1 && !quotaReadingGap(a, after);
      events.push({ kind: moving ? "rolling" : full ? "possibleGpt" : "increase",
        at: after.observedAtMs, before: a, after });
    }
  }
  return events;
}

function quotaCycleBreak(a: QuotaObservation, b: QuotaObservation): boolean {
  if (cardBetween(a, b) != null) return true;
  const refill = a.usedPercent - b.usedPercent > 5;
  if (a.resetsAtMs != null && b.observedAtMs >= a.resetsAtMs) return true;
  if (a.resetsAtMs == null || b.resetsAtMs == null) return a.resetsAtMs !== b.resetsAtMs || refill;
  const drift = b.resetsAtMs - a.resetsAtMs;
  const elapsed = b.observedAtMs - a.observedAtMs;
  const slack = Math.min(5 * 60_000, (a.windowMinutes ?? 300) * 6000);
  // A moving deadline tracking elapsed time is also common on fast refreshes.
  if (drift > 0 && Math.abs(drift - elapsed) <= Math.min(slack, elapsed / 4)) return false;
  if (Math.abs(drift) <= slack) return refill;
  // 滚动窗口的重置时间随采样时间向前移动，不是每次采样都回满。
  if (drift > 0 && Math.abs(drift - elapsed) <= slack) return false;
  // A corrected timestamp alone does not establish a new cycle.
  const start = b.resetsAtMs - (b.windowMinutes ?? 0) * 60_000;
  return refill || (start > a.observedAtMs && start <= b.observedAtMs);
}

export type QuotaRecordedCycle = { points: QuotaObservation[]; fullAt?: number; resetAt?: number; cardAt?: number };

export function quotaCalendarRange(now: number, minutes: number | null, page: number) {
  const left = new Date(now);
  left.setHours(0, 0, 0, 0);
  const mode = minutes === null || minutes > 14 * 1440 ? "month" : minutes <= 1440 ? "day" : "fortnight";
  if (mode === "month") {
    left.setDate(1);
    left.setMonth(left.getMonth() + page);
  } else {
    left.setDate(left.getDate() + (mode === "day" ? page : 14 * page - (left.getDay() + 6) % 7));
  }
  const right = new Date(left);
  if (mode === "month") right.setMonth(right.getMonth() + 1);
  else right.setDate(right.getDate() + (mode === "day" ? 1 : 14));
  const start = left.getTime();
  const end = right.getTime();
  const ticks: number[] = [];
  for (const date = new Date(left); date < right;) {
    ticks.push(date.getTime());
    if (mode === "day") date.setTime(date.getTime() + 3 * HOUR);
    else date.setDate(date.getDate() + (mode === "month" ? 3 : 1));
  }
  return { mode, start, end, ticks };
}

export function quotaCalendarSlots(cycle: ReturnType<typeof quotaCycle>, minutes: number | null, now: number, range: { start: number; end: number }) {
  type Slot = { start?: number; resetAt: number; sample?: QuotaObservation; kind: "current" | "history" | "projected" };
  const slots: Slot[] = [];
  let idleIndex = 0;
  for (const [index, group] of cycle.cycles.entries()) {
    const sample = group.points.at(-1);
    if (sample?.resetsAtMs == null) continue;
    const kind = group === cycle.current ? (sample.resetsAtMs > now ? "current" : "history") : "history";
    // 提前重置时，旧周期按下一周期重新观测到的边界收尾。
    const next = cycle.cycles[index + 1];
    while (idleIndex < cycle.idle.length && cycle.idle[idleIndex].start < sample.observedAtMs) idleIndex++;
    const resetAt = Math.min(sample.resetsAtMs, next?.fullAt ?? next?.points[0].observedAtMs ?? Infinity,
      cycle.idle[idleIndex]?.start ?? Infinity);
    // A drifting reset cannot prove the full start. Still show the interval actually observed.
    const start = group.fullAt ?? (minutes !== null ? group.points[0].observedAtMs : undefined);
    if (start != null && start >= resetAt) continue;
    // Partial refills interrupt forecasting, but do not restart an unchanged calendar window.
    const prior = slots.at(-1);
    if (prior?.sample?.resetsAtMs != null && group.cardAt == null
      && group.points[0].usedPercent > 1 && prior.sample.usedPercent > group.points[0].usedPercent
      && prior.sample.resetsAtMs > group.points[0].observedAtMs
      && Math.abs(prior.sample.resetsAtMs - sample.resetsAtMs) <= 30_000) {
      Object.assign(prior, { resetAt, sample, kind });
    } else {
      slots.push({ start, resetAt, sample, kind });
    }
  }
  const current = slots.at(-1);
  const length = (minutes ?? 0) * 60_000;
  if (!cycle.onDemand && current?.kind === "current" && current.start !== undefined && length > 0) {
    if (length >= (range.end - range.start) / 96) {
      const first = Math.max(current.resetAt, current.resetAt + Math.floor((range.start - current.resetAt) / length) * length);
      for (let start = first; start < range.end; start += length) {
        slots.push({ start, resetAt: start + length, kind: "projected" });
      }
    } else {
      slots.push({ start: current.resetAt, resetAt: current.resetAt + length, kind: "projected" });
    }
  }
  return slots.filter(slot => slot.start === undefined
    ? slot.resetAt >= range.start && slot.resetAt < range.end
    : slot.start < range.end && slot.resetAt > range.start);
}

/** 同一分段轴用于绘制和命中测试；区间外仍按各段线性缩放。 */
export function quotaTimeScale(start: number, end: number, focus?: { start: number; end: number }) {
  const duration = Math.max(1, end - start);
  const minimumShare = .36;
  let time = [start, start + duration];
  let positions = [0, 1];
  if (focus && start <= focus.start && focus.end <= end && focus.end > focus.start
      && (focus.end - focus.start) / duration < minimumShare) {
    const before = focus.start - start;
    const after = end - focus.end;
    const outside = 1 - minimumShare;
    const left = before && after ? Math.max(.12, Math.min(outside - .12, outside * before / (before + after)))
      : before ? outside : 0;
    time = [start, focus.start, focus.end, end];
    positions = [0, left, left + minimumShare, 1];
  }
  const map = (value: number, domain: number[], range: number[]) => {
    if (value <= domain[0]) return range[0];
    for (let i = 1; i < domain.length; i++) {
      if (value <= domain[i] && domain[i] > domain[i - 1]) {
        return range[i - 1] + (value - domain[i - 1]) / (domain[i] - domain[i - 1]) * (range[i] - range[i - 1]);
      }
    }
    return range[range.length - 1];
  };
  return {
    expanded: time.length > 2,
    breakpoints: time.slice(1, -1),
    position: (at: number) => map(at, time, positions),
    timeAt: (fraction: number) => map(fraction, positions, time),
  };
}

export function quotaHistoryRange(cycle: ReturnType<typeof quotaCycle>, days: number, now: number) {
  if (days === 0) return cycle.current ? [cycle.current] : [];
  if (days === -1) return cycle.cycles.slice(-4);
  if (days === -2) return cycle.cycles;
  const cutoff = now - days * 24 * HOUR;
  return cycle.cycles.flatMap(group => {
    const points = group.points.filter(p => p.observedAtMs >= cutoff);
    return points.length ? [{ ...group, points, fullAt: (group.fullAt ?? 0) >= cutoff ? group.fullAt : undefined }] : [];
  });
}

export function quotaReadingGap(a: QuotaObservation, b: QuotaObservation) {
  return b.observedAtMs - a.observedAtMs > Math.max(3, Math.min(36, windowHours(a.windowMinutes) / 4)) * HOUR;
}

export function quotaCursorReading(cycles: QuotaRecordedCycle[], at: number, forecast?: { endAt: number; endLeft: number }) {
  for (const { points, fullAt } of cycles) {
    const first = points[0];
    const last = points.at(-1);
    if (!first || !last) continue;
    if (fullAt !== undefined && fullAt <= at && at < first.observedAtMs) {
      return { kind: "start" as const, at: fullAt, left: 100 };
    }
    if (first.observedAtMs <= at && at <= last.observedAtMs) {
      const after = points.findIndex(p => p.observedAtMs >= at);
      if (after > 0 && points[after].observedAtMs !== at && quotaReadingGap(points[after - 1], points[after])) return;
      const nearest = points.reduce((a, b) => Math.abs(at - a.observedAtMs) <= Math.abs(at - b.observedAtMs) ? a : b);
      return { kind: "sample" as const, at: nearest.observedAtMs, left: 100 - nearest.usedPercent };
    }
  }
  const latest = cycles.at(-1)?.points.at(-1);
  if (latest && forecast && latest.observedAtMs < at && at <= forecast.endAt) {
    const left = 100 - latest.usedPercent;
    const progress = (at - latest.observedAtMs) / (forecast.endAt - latest.observedAtMs);
    return { kind: "forecast" as const, at, left: left + (forecast.endLeft - left) * progress };
  }
}

/** 只从读数确认存在的周期；满额起点是参考，不写入读数。 */
function quotaRecordedCycles(history: QuotaObservation[]): QuotaRecordedCycle[] {
  const points = [...new Map(history.filter(point =>
    point.observedAtMs > 0
    && point.usedPercent >= 0 && point.usedPercent <= 100
    && (point.resetsAtMs == null || point.observedAtMs <= point.resetsAtMs),
  ).map(point => [point.observedAtMs, point])).values()].sort((a, b) => a.observedAtMs - b.observedAtMs);
  const groups: QuotaObservation[][] = [];
  for (const point of points) {
    const previous = groups.at(-1)?.at(-1);
    if (!previous || quotaCycleBreak(previous, point)) groups.push([point]);
    else groups.at(-1)!.push(point);
  }
  return groups.map((points, index) => {
    const first = points[0];
    const previous = groups[index - 1]?.at(-1);
    const length = (first.windowMinutes ?? 0) * 60_000;
    // Allow second-scale server clock jitter without turning a rolling deadline into a fixed one.
    const end = points.at(-1)!.resetsAtMs;
    const start = end != null ? Math.min(end - length, first.observedAtMs) : NaN;
    const fullAt = length > 0 && start > 0 && start <= first.observedAtMs
      && end != null && end - length <= first.observedAtMs + 30_000
      && points.every(point => point.resetsAtMs != null && Math.abs(point.resetsAtMs - end) <= 30_000)
      && (!previous || (start > previous.observedAtMs && (previous.resetsAtMs == null
        || previous.resetsAtMs > first.observedAtMs || start >= previous.resetsAtMs)))
      ? start : undefined;
    const cardAt = previous && cardBetween(previous, first);
    const resetAt = previous?.resetsAtMs != null && previous.resetsAtMs <= first.observedAtMs
      ? previous.resetsAtMs : undefined;
    return { points, fullAt: cardAt ?? fullAt, resetAt: cardAt == null ? resetAt : undefined, cardAt };
  });
}

/** 用本地日历对齐日期，避免夏令时切换后午夜错位。 */
export function quotaRange(now: number, mode: "week" | "fiveHour", offset: number) {
  const start = new Date(now);
  start.setHours(0, 0, 0, 0);
  if (mode === "week") start.setDate(start.getDate() - start.getDay() + offset * 14);
  else start.setDate(start.getDate() + offset);
  const ticks = Array.from({ length: mode === "week" ? 15 : 9 }, (_, index) => {
    const date = new Date(start);
    if (mode === "week") date.setDate(date.getDate() + index);
    else date.setHours(index * 3);
    return date.getTime();
  });
  return { start: ticks[0], end: ticks[ticks.length - 1], ticks };
}
