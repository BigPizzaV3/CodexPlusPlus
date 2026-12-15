import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { averageDuration, costText, niceCeiling, usageDayStats, usageRangeBounds, type UsageDay } from "./gateway-model.ts";

const read = (name: string) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");
const counts = { calls: 0, errors: 0, inputTokens: 0, outputTokens: 0, cachedTokens: 0, reasoningTokens: 0 };
const day = (date: string, calls: number, tokens: number): UsageDay => ({ ...counts, date, calls, inputTokens: tokens });

test("昨天取本地日历零点到今天零点，跨年、闰日和夏令时仍按自然日计算", () => {
  for (const now of [new Date(2026, 0, 1), new Date(2024, 2, 1, 20), new Date(2026, 2, 9, 1), new Date(2026, 10, 2)]) {
    const today = new Date(+now);
    today.setHours(0, 0, 0, 0);
    const yesterday = new Date(+today);
    yesterday.setDate(today.getDate() - 1);
    assert.deepEqual(usageRangeBounds("yesterday", now), { sinceMs: +yesterday, untilMs: +today });
    assert.deepEqual(usageRangeBounds("today", now), { sinceMs: +today, untilMs: null });
    assert.deepEqual(usageRangeBounds("all", now), { sinceMs: null, untilMs: null });
  }
});

test("纵轴取 1 / 2 / 5 × 10ⁿ 的整数上限", () => {
  assert.equal(niceCeiling(0), 1);
  assert.equal(niceCeiling(3_700_000), 5_000_000);
  assert.equal(niceCeiling(11_000_000), 20_000_000);
  assert.equal(niceCeiling(1000), 1000);
});

test("概况：只算有请求的日子，峰值按 token", () => {
  const stats = usageDayStats([day("2026-10-01", 0, 0), day("2026-10-02", 3, 100), day("2026-10-03", 1, 300)]);
  assert.equal(stats.activeDays, 2);
  assert.equal(stats.peak?.date, "2026-10-03");
  assert.equal(stats.dailyAverage, 200);
  assert.equal(usageDayStats([day("2026-10-01", 0, 0)]).peak, null);
});

test("平均耗时只按计过时的请求算；费用跳过 0", () => {
  assert.equal(averageDuration(counts), null);
  assert.equal(averageDuration({ ...counts, calls: 5, durationMs: 6000, timedCalls: 2 }), 3000);
  assert.equal(costText([{ currency: "USD", amount: 0 }]), "");
  assert.equal(costText(undefined), "");
});

test("用量页：费用并进统计格，明细是带表头的表格，没填价格时不占费用列", () => {
  const usage = read("GatewayUsage.tsx");
  // 费用是数字一排（CxStats）的第一格。
  assert.match(usage, /<CxStats\s+items=\{\[\s*\{\s*label: t\("估算费用"\)/);
  assert.doesNotMatch(usage, /gw-usage-cost/);
  assert.match(usage, /gw-usage-row gw-usage-row-head/);
  assert.match(usage, /data-cost=\{anyCost\}/);
  assert.match(usage, /<AgentShare groups=\{summary\.byAgent\} \/>/);
  assert.match(usage, /className="gw-bar-empty"/);
  const css = read("GatewayPage.css");
  assert.match(css, /\.shell \.gw-usage-table\[data-cost="false"\] \.gw-usage-row > :nth-child\(7\)/);
});
