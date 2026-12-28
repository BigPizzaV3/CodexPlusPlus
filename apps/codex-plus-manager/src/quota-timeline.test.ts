import assert from "node:assert/strict";
import test from "node:test";
import { quotaBars, quotaHistoryRange, quotaCalendarRange, quotaCalendarSlots, quotaCursorReading, quotaCycle, quotaPace, quotaPercentLeft, quotaRange, quotaSegments, quotaShortWindowBand, quotaTimeScale, quotaTrend } from "./quota-timeline.ts";

test("只绘制官方窗口和后续推算，不编造过去窗口；边界裁剪", () => {
  const window = { windowMinutes: 300, usedPercent: 25, resetsAtMs: 30_000_000 };
  assert.deepEqual(quotaSegments(window, 0, 12_000_000), []);
  const result = quotaSegments(window, 20_000_000, 60_000_000);
  assert.deepEqual(result, [
    { start: 20_000_000, end: 30_000_000, resetAt: 30_000_000, projected: false },
    { start: 30_000_000, end: 48_000_000, resetAt: 48_000_000, projected: true },
    { start: 48_000_000, end: 60_000_000, resetAt: 66_000_000, projected: true },
  ]);
  assert.equal(quotaSegments(window, 30_000_000, 31_000_000)[0].projected, true);
  assert.deepEqual(quotaSegments({ ...window, windowMinutes: null }, 0, 60_000_000), []);
  assert.deepEqual(quotaSegments({ ...window, resetsAtMs: null }, 0, 60_000_000), []);
});

test("剩余比例不把过期、已重置或非法数据当作恢复额度", () => {
  const window = { windowMinutes: 300, usedPercent: 25, resetsAtMs: 1_000_000 };
  const quota = { updatedAtMs: 10_000, windows: [window] };
  assert.equal(quotaPercentLeft(quota, window, 10_001), 75);
  assert.equal(quotaPercentLeft(quota, window, 700_000), null);
  assert.equal(quotaPercentLeft(quota, window, 1_000_000, 2000), null);
  assert.equal(quotaPercentLeft(quota, { ...window, usedPercent: NaN }, 10_001), null);
  assert.equal(quotaPercentLeft(quota, { ...window, usedPercent: 100 }, 10_001), 0);
});

test("仅用同一个窗口新鲜且发生变化的读数推算耗尽", () => {
  const now = 180_000_000;
  const minute = 60_000;
  const point = (ago: number, usedPercent: number, shifts = 0) => ({
    windowMinutes: 300, usedPercent, observedAtMs: now - ago * minute, resetsAtMs: now + (120 + shifts) * minute,
  });
  const current = point(0, 80);
  const quota = { updatedAtMs: now, windows: [current] };
  const forecast = quotaTrend([point(30, 50), point(15, 65), current], 300, now, quota).forecast;
  assert.equal(forecast?.perHour, 60);
  assert.equal(forecast?.endAt, now + 20 * minute);
  assert.ok(forecast?.endsEmpty);
  assert.equal(quotaTrend([point(30, 79.5), point(15, 79.9), current], 300, now, quota).reason, "flat");
  assert.equal(quotaTrend([point(30, 99), point(15, 75), current], 300, now, quota).segments.length, 2);
  assert.equal(quotaTrend([point(30, 50, -30), point(15, 65), current], 300, now, quota).reason, "insufficient");
  assert.equal(quotaTrend([point(30, 50), point(15, 65), current], 300, now + 11 * minute, quota).reason, "stale");
  assert.equal(quotaTrend([point(120, 50), point(15, 65), current], 300, now, quota).reason, "insufficient");
});

test("匀速基线比较在可信周期内的最新观测，而非把它当预测", () => {
  const now = 120_000_000;
  const half = 150 * 60_000;
  const window = { windowMinutes: 300, usedPercent: 65, resetsAtMs: now + half, observedAtMs: now };
  const quota = { updatedAtMs: now, windows: [window] };
  assert.equal(quotaPace(quota, 300, now), 15);
  assert.equal(quotaPace(quota, 300, now + 601_000), undefined);
  assert.equal(quotaPace({ ...quota, windows: [{ ...window, resetsAtMs: now + 3 * half }] }, 300, now), undefined);
  assert.equal(quotaPace(quota, null, now), undefined);
});

test("走势以完整重置窗为横轴，保留单点并跨采样间隔连接同窗读数", () => {
  const hour = 3_600_000;
  const now = 1000 * hour;
  const reset = now + 2 * hour;
  const window = { windowMinutes: 300, usedPercent: 22, resetsAtMs: reset };
  const point = { ...window, usedPercent: 14, observedAtMs: now - 2 * hour };
  const cycle = quotaCycle([point, { ...point, resetsAtMs: reset - 5 * hour }], window, now, now);
  assert.equal(cycle.start, reset - 5 * hour);
  assert.equal(cycle.end, reset);
  assert.deepEqual(cycle.points.map(sample => sample.usedPercent), [14, 22]);
  assert.equal(cycle.current?.fullAt, cycle.start);
  assert.equal(quotaCycle([], window, now, now).points.length, 1);
  const refill = quotaCycle([{ ...point, usedPercent: 44 }], window, now, now);
  assert.equal(refill.cycles.length, 2);
  assert.equal(refill.current?.fullAt, undefined, "a reported refill alone does not prove 100% at a known time");
});

test("近期趋势拟合使用中间读数，有限外推不被当成重置时读数", () => {
  const hour = 3_600_000;
  const now = 1000 * hour;
  const reset = now + 4 * hour;
  const point = (ago: number, usedPercent: number) => ({
    windowMinutes: 300, usedPercent, observedAtMs: now - ago * hour, resetsAtMs: reset,
  });
  const current = point(0, 24);
  const quota = { updatedAtMs: now, windows: [current] };
  const forecast = quotaTrend([point(.5, 20), point(.4, 20), point(.25, 20), current], 300, now, quota).forecast!;
  assert.notEqual(forecast.perHour, 8, "not the difference between the endpoints");
  assert.equal(forecast.endAt, now + 2 * hour);
  assert.equal(forecast.reachesReset, false);
  assert.ok(Math.abs(forecast.endLeft - (76 - 2 * forecast.perHour)) < 1e-9);
});

test("任意时长的配额窗每次确实重置后重新起笔，满额起点不计入观测", () => {
  const hour = 3_600_000;
  const point = (at: number, reset: number, usedPercent: number) =>
    ({ observedAtMs: at * hour, resetsAtMs: reset * hour, usedPercent, windowMinutes: 180 });
  const samples = [point(11, 13, 20), point(12, 13, 80), point(14, 16, 10), point(15, 16, 20)];
  const cycle = quotaCycle(samples, samples[3], 15 * hour, 15 * hour);
  assert.deepEqual(cycle.cycles.map(item => item.points.map(sample => sample.usedPercent)), [[20, 80], [10, 20]]);
  assert.deepEqual(cycle.cycles.map(item => item.fullAt), [10 * hour, 13 * hour]);
  assert.equal(cycle.points.length, 2);
  assert.equal(cycle.end, 16 * hour);
});

test("滚动窗口和小幅重置时间漂移不断线，也不伪造起点", () => {
  const minute = 60_000;
  const fixed = { observedAtMs: 510 * minute, resetsAtMs: 610 * minute, usedPercent: 28, windowMinutes: 180 };
  const prior = { ...fixed, observedAtMs: 480 * minute, usedPercent: 30 };
  const rolling = { ...prior, resetsAtMs: fixed.resetsAtMs - 30 * minute };
  const rounding = { ...prior, resetsAtMs: fixed.resetsAtMs + 2 * minute };
  for (const previous of [rolling, rounding]) {
    const cycle = quotaCycle([previous], fixed, fixed.observedAtMs, fixed.observedAtMs);
    assert.equal(cycle.cycles.length, 1);
    assert.equal(cycle.points.length, 2);
    assert.equal(cycle.current?.fullAt, undefined);
  }
  const monthly = { ...fixed, windowMinutes: null };
  assert.equal(quotaCycle([], monthly, fixed.observedAtMs, fixed.observedAtMs).current?.fullAt, undefined);
});

test("短窗口局部放大，段间边界及悬停时间可往返映射", () => {
  const scale = quotaTimeScale(0, 168, { start: 55, end: 60 });
  assert.equal(scale.expanded, true);
  assert.deepEqual(scale.breakpoints, [55, 60]);
  assert.ok(Math.abs(scale.position(60) - scale.position(55) - .36) < 1e-9);
  for (const at of [0, 20, 55, 57, 60, 100, 168]) assert.ok(Math.abs(scale.timeAt(scale.position(at)) - at) < 1e-9);
  for (const focus of [{ start: 10, end: 65 }, { start: -1, end: 2 }, undefined]) {
    const linear = quotaTimeScale(0, 100, focus);
    assert.equal(linear.expanded, false);
    assert.equal(linear.timeAt(.52), 52);
  }
  for (const focus of [{ start: 0, end: 5 }, { start: 95, end: 100 }]) {
    const edge = quotaTimeScale(0, 100, focus);
    assert.equal(edge.timeAt(0), 0);
    assert.equal(edge.timeAt(1), 100);
    assert.ok(Math.abs(edge.timeAt(edge.position(97)) - 97) < 1e-9);
  }
});

test("悬停只显示周期内实测、已知起点或预测，不拿别的周期补缺口", () => {
  const point = (observedAtMs: number, usedPercent: number) => ({ observedAtMs, usedPercent, windowMinutes: 300, resetsAtMs: null });
  const cycles = [{ fullAt: 10, points: [point(13, 9), point(15, 20)] }, { points: [point(30, 20), point(38, 50)] }];
  const forecast = { endAt: 46, endLeft: 10 };
  assert.deepEqual(quotaCursorReading(cycles, 11, forecast), { kind: "start", at: 10, left: 100 });
  assert.deepEqual(quotaCursorReading(cycles, 14, forecast), { kind: "sample", at: 13, left: 91 });
  assert.equal(quotaCursorReading(cycles, 20, forecast), undefined);
  assert.deepEqual(quotaCursorReading(cycles, 42, forecast), { kind: "forecast", at: 42, left: 30 });
  assert.equal(quotaCursorReading(cycles, 47, forecast), undefined);
});

test("配额日历按实际窗口选择日、两周或月刻度，翻页衔接", () => {
  const now = new Date(2026, 10, 24, 13).getTime();
  assert.equal(quotaCalendarRange(now, 180, 0).mode, "day");
  assert.equal(quotaCalendarRange(now, 2880, 0).mode, "fortnight");
  assert.equal(quotaCalendarRange(now, null, 0).mode, "month");
  for (const minutes of [180, 2880, null]) {
    const today = quotaCalendarRange(now, minutes, 0);
    assert.ok(today.start <= now && now < today.end);
    assert.equal(today.ticks[0], today.start);
    assert.equal(quotaCalendarRange(now, minutes, -1).end, today.start);
    assert.equal(quotaCalendarRange(now, minutes, 1).start, today.end);
  }
});

test("配额日历只用观测确认历史，区分当前和推算；时长未知时只标重置", () => {
  const hour = 3_600_000;
  const earlier = { windowMinutes: 180, usedPercent: 29, observedAtMs: 12 * hour, resetsAtMs: 13 * hour };
  const current = { ...earlier, usedPercent: 51, observedAtMs: 15 * hour, resetsAtMs: 16 * hour };
  const now = current.observedAtMs;
  const cycle = quotaCycle([earlier], current, now, now);
  const slots = quotaCalendarSlots(cycle, 180, now, { start: 0, end: 20 * hour });
  assert.deepEqual(slots.map(slot => [slot.kind, slot.start! / hour, slot.resetAt / hour]), [
    ["history", 10, 13], ["current", 13, 16], ["projected", 16, 19], ["projected", 19, 22],
  ]);
  assert.deepEqual(quotaCalendarSlots(cycle, 180, now, { start: 0, end: 10 * hour }), []);
  assert.deepEqual(quotaCalendarSlots(cycle, 180, 17 * hour, { start: 16 * hour, end: 20 * hour }), []);
  const monthly = { ...current, windowMinutes: null };
  const markers = quotaCalendarSlots(quotaCycle([], monthly, now, now), null, now, { start: 0, end: 32 * hour });
  assert.equal(markers.length, 1);
  assert.equal(markers[0].kind, "current");
  assert.equal(markers[0].start, undefined);
  assert.equal(markers[0].resetAt, 16 * hour);
});

test("两周和日视图可前后导航并回到今天", () => {
  const now = new Date(2026, 10, 17, 15).getTime();
  const week = quotaRange(now, "week", 0);
  assert.equal(new Date(week.start).getDay(), 0);
  assert.equal(week.ticks.length, 15);
  assert.equal(quotaRange(now, "week", 1).start, week.end);
  const day = quotaRange(now, "fiveHour", 0);
  assert.equal(day.ticks.length, 9);
  assert.equal(new Date(day.start).getHours(), 0);
  assert.equal(quotaRange(now, "fiveHour", -1).end, day.start);
});

test("the five-hour band uses real bounds for a fixed or rolling window", () => {
  const now = 100_000_000;
  const end = now + 60_000;
  const first = now - 10 * 60_000;
  const reading = { windowMinutes: 300, usedPercent: 40, observedAtMs: first, resetsAtMs: end };
  const cycle = quotaCycle([], reading, first, now);
  assert.deepEqual(quotaShortWindowBand(cycle, 300, now), { start: end - 300 * 60_000, end });
  const rolling = { ...cycle, current: { points: [reading] } };
  assert.deepEqual(quotaShortWindowBand(rolling, 300, now), { start: first, end });
  assert.equal(quotaShortWindowBand(rolling, 10_080, now), undefined);
  assert.equal(quotaShortWindowBand(rolling, 300, end), undefined);
  assert.equal(quotaShortWindowBand({ ...cycle, current: undefined }, 300, now), undefined);
});


test("跨设备的额度跳变仍显示，推算只采用后续有本机请求的区间", () => {
  const now = 180_000_000, minute = 60_000;
  const points = [5, 10, 70, 75, 80].map((usedPercent, i) => ({
    windowMinutes: 300, observedAtMs: now - (4 - i) * 15 * minute, usedPercent, resetsAtMs: now + 120 * minute,
  }));
  const quota = { updatedAtMs: now, windows: [points[4]] };
  const interval = (i: number): [number, number, number] => [300, points[i - 1].observedAtMs, points[i].observedAtMs];
  const local = quotaTrend(points, 300, now, quota, 600, [interval(1), interval(3), interval(4)]);
  assert.equal(local.segments[0].length, 5);
  assert.equal(local.forecast?.perHour, 20);
  assert.equal(local.forecast?.endAt, now + 60 * minute);
  for (const evidence of [[], [interval(3)], [interval(3), [10080, ...interval(4).slice(1)] as [number, number, number]]]) {
    assert.equal(quotaTrend(points, 300, now, quota, 600, evidence).reason, "unattributed");
  }
});

test("本地历史领先当前快照且同周期重置时间微漂时仍保留当前周期，未来读数仍拦截", () => {
  const hour = 3_600_000;
  const now = 1000 * hour;
  const reset = now + 2 * hour;
  const earlier = { windowMinutes: 300, usedPercent: 14, observedAtMs: now - 30 * 60_000, resetsAtMs: reset };
  const snapshot = { windowMinutes: 300, usedPercent: 20, observedAtMs: now - 5_000, resetsAtMs: reset };
  const newerInSameCycle = { windowMinutes: 300, usedPercent: 24, observedAtMs: now - 1_000, resetsAtMs: reset + 1_000 };
  const cycle = quotaCycle([earlier, newerInSameCycle], snapshot, snapshot.observedAtMs, now);
  assert.ok(cycle.current, "同周期历史领先快照 1 秒漂移时不应清空当前周期");
  assert.deepEqual(cycle.points.map(sample => sample.usedPercent), [14, 20, 24]);
  assert.equal(cycle.end, reset + 1_000);

  // 未来时间戳且历史只有旧周期时仍应拦截，不能把旧周期误当当前周期。
  const oldCyclePoint = { windowMinutes: 300, usedPercent: 80, observedAtMs: now - 6 * hour, resetsAtMs: reset - 5 * hour };
  const futureWindow = { windowMinutes: 300, usedPercent: 10, observedAtMs: now + 60_000, resetsAtMs: reset };
  const blocked = quotaCycle([oldCyclePoint], futureWindow, futureWindow.observedAtMs, now);
  assert.equal(blocked.current, undefined);
  assert.deepEqual(blocked.points, []);
});

test("校时与快速滚动不算重置，跨截止点才标记，筛选不补造历史", () => {
  const m = 60_000;
  const p = (at: number, end: number, usedPercent: number) =>
    ({ windowMinutes: 300, observedAtMs: at * m, resetsAtMs: end * m, usedPercent });
  const points = [p(10, 300, 90), p(12, 302, 70), p(14, 280, 71), p(281, 580, 75), p(2000, 2250, 20)];
  const cycle = quotaCycle(points, points[4], 2000 * m, 2000 * m);
  assert.deepEqual(cycle.cycles.map(c => c.resetAt), [undefined, 280 * m, 580 * m]);
  assert.equal(quotaHistoryRange(cycle, 1, 2000 * m).length, 1);
  assert.equal(quotaHistoryRange(cycle, -2, 2000 * m).length, 3);
  assert.equal(quotaHistoryRange(cycle, 0, 2000 * m)[0], cycle.current);
});

test("长时间断采不显示虚构的悬停读数", () => {
  const a = { windowMinutes: 300, observedAtMs: 1, resetsAtMs: 18_000_000, usedPercent: 2 };
  const b = { ...a, observedAtMs: 16_000_000 };
  assert.equal(quotaCursorReading([{ points: [a, b] }], 8_000_000), undefined);
});

test("提前回满只能推测来源，用卡凭据优先，部分回补保留前后读数", () => {
  const m = 60000;
  const p = (at: number, end: number, usedPercent: number, cardResetAtMs?: number) =>
    ({windowMinutes: 300, observedAtMs: at*m, resetsAtMs: end*m, usedPercent, cardResetAtMs});
  const points = [p(590,600,92),p(602,900,4),p(640,900,61),p(650,950,0),
    p(680,950,40),p(690,950,37),p(700,950,59),p(710,1010,1,705*m)];
  const latest = {...points[7],cardResetAtMs:undefined};
  const cycle = quotaCycle(points,latest,710*m,710*m);
  assert.deepEqual(cycle.events.map(e=>e.kind), ["natural","possibleGpt","increase","card"]);
  assert.equal(cycle.events.at(-1)?.at,705*m);
  assert.equal(cycle.current?.fullAt,705*m);
  const rolling = [p(200,500,40),p(203,503,2)];
  assert.equal(quotaCycle(rolling,rolling[1],203*m,203*m).events[0].kind,"rolling");
});

test("日历跨午夜和离线后秒级漂移仍保留实际区间", () => {
  const m = 60000, midnight = 1440*m;
  const p = (at: number, end: number, usedPercent: number, jitter: number) =>
    ({windowMinutes:300, observedAtMs:midnight+at*m, resetsAtMs:midnight+end*m+jitter,usedPercent});
  const points = [p(-107,192,0,3000),p(159,192,100,0),p(632,932,0,8000),p(637,934,12,1000),p(657,934,14,0)];
  const now = points[4].observedAtMs;
  const cycle = quotaCycle(points,points[4],now,now);
  const slots = quotaCalendarSlots(cycle,300,now,{start:midnight,end:midnight*2});
  assert.equal(slots[0].kind,"history");
  assert.ok(slots[0].start! < midnight);
  assert.equal(slots[1].kind,"current");
  assert.equal(slots[1].start,midnight+632*m);
  assert.equal(slots[1].resetAt,midnight+934*m);
  assert.equal(slots[2].kind,"projected");
  assert.equal(cycle.events[0].kind,"expiry");
});

test("部分回升显示事件，但不把同一截止时间拆成两个日历窗口", () => {
  const a = { windowMinutes: 300, observedAtMs: 12_000_000, resetsAtMs: 24_000_000, usedPercent: 45 };
  const b = { ...a, observedAtMs: 12_300_000, usedPercent: 29 };
  const cycle = quotaCycle([a], b, b.observedAtMs, b.observedAtMs);
  assert.equal(cycle.events[0].kind, "increase");
  const slots = quotaCalendarSlots(cycle, 300, b.observedAtMs, {start: 0, end: 24_000_000});
  assert.equal(slots.length, 1);
  assert.equal(slots[0].kind, "current");
  assert.equal(slots[0].start, 6_000_000);
});

test("ChatGPT 满额截止时间随采样平移，空转在第一次使用时结束", () => {
  const m = 60000;
  const p = (at: number, reset: number, usedPercent: number) =>
    ({ observedAtMs: at*m, resetsAtMs: reset*m, usedPercent, windowMinutes: 300 });
  const samples = [p(599,600,90), p(601,901,0), p(606,906,0), p(611,911,0), p(616,914,7)];
  const cycle = quotaCycle(samples,samples[4],616*m,616*m,true);
  assert.deepEqual(cycle.idle,[{start:600*m,end:614*m}]);
  assert.equal(cycle.current?.fullAt,614*m);
  assert.equal(cycle.events.length,1);
  assert.equal(cycle.events[0].kind,"natural");
  assert.equal(quotaBars(cycle,605*m,616*m,11).reduce((n,b)=>n+b.idleMs,0),9*m);
  const range = {start:590*m,end:1500*m};
  assert.deepEqual(quotaCalendarSlots(cycle,300,616*m,range).map(s=>s.kind),["history","current"]);
  const waiting = quotaCycle(samples.slice(0,3),samples[3],611*m,650*m,true);
  assert.equal(waiting.waiting,"idle");
  assert.equal(waiting.idle[0].end,611*m);
  assert.equal(waiting.current,undefined);
  assert.deepEqual(quotaCalendarSlots(waiting,300,650*m,range).map(s=>s.kind),["history"]);
  assert.equal(quotaCycle(samples,samples[4],616*m,616*m).idle.length,0);
});

test("单点、固定期限满额与长时间离线不累计空转；确认用卡不丢事件", () => {
  const m=60000;
  const p=(at:number,end:number,usedPercent=0)=>({observedAtMs:at*m,resetsAtMs:end*m,usedPercent,windowMinutes:300});
  const a=p(500,800), b=p(505,800), c=p(900,1200), d=p(906,1206);
  assert.equal(quotaCycle([],a,500*m,500*m,true).waiting,"pending");
  assert.deepEqual(quotaCycle([a],b,505*m,505*m,true).idle,[]);
  assert.deepEqual(quotaCycle([a],c,900*m,900*m,true).idle,[]);
  const card = quotaCycle([p(890,1000,90),{...c,cardResetAtMs:899*m}],d,906*m,906*m,true);
  assert.equal(card.events[0].kind,"card");
  assert.equal(quotaCalendarSlots(card,300,906*m,{start:800*m,end:1100*m})[0].resetAt,899*m);
  assert.equal(quotaCycle([a],c,900*m,900*m,true).events.length,0);
  assert.deepEqual(card.idle,[{start:899*m,end:906*m}]);
});

test("周窗口连续满额才推定空转，活动期内用量持平仍算活动", () => {
  const m = 60000;
  const a = {windowMinutes:10080, observedAtMs:5*m, resetsAtMs:10085*m, usedPercent:0};
  const b = {...a, observedAtMs:35*m, resetsAtMs:10115*m};
  assert.equal(quotaCycle([a],b,35*m,35*m,true).waiting,"idle");
  assert.equal(quotaCycle([{...a,usedPercent:22}],{...b,usedPercent:22},35*m,35*m,true).idle.length,0);
});
