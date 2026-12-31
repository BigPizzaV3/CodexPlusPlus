import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { build } from "esbuild";
import * as React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { averageDuration, costText, niceCeiling, usageDayStats, usageRangeBounds, type UsageDay, type UsageSummary } from "./gateway-model.ts";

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
  assert.match(usage, /直连上游、未经过本地服务的请求不会计入/);
  const css = read("GatewayPage.css");
  assert.match(css, /\.shell \.gw-usage-table\[data-cost="false"\] \.gw-usage-row > :nth-child\(10\)/);
});

test("请求日志为空时说明直连上游的记录范围及如何查看新请求", () => {
  const requestLog = read("RequestLogScreen.tsx");
  assert.match(requestLog, /直连上游、未经过本地服务的请求没有日志/);
  assert.match(requestLog, /切换为「聚合」后，经过本地服务的新请求会显示在这里/);
});

async function renderUsageViewWithSummary(summary: UsageSummary, commands: string[] = []): Promise<string> {
  const require = createRequire(import.meta.url);
  const bundled = await build({
    entryPoints: [fileURLToPath(new URL("./GatewayUsage.tsx", import.meta.url))],
    bundle: true,
    write: false,
    platform: "node",
    format: "cjs",
    jsx: "automatic",
    external: ["react", "react/jsx-runtime", "react-dom", "@tauri-apps/api/core"],
    loader: { ".css": "empty" },
    define: { "import.meta.url": JSON.stringify(import.meta.url) },
  });

  let pendingEffects: Array<() => void> | null = [];
  const reactProxy = {
    ...React,
    useEffect(effect: () => void | (() => void)) {
      if (pendingEffects) pendingEffects.push(() => { void effect(); });
    },
    useLayoutEffect() {},
  };
  const customRequire = (id: string) => {
    if (id === "react") return reactProxy;
    if (id === "@tauri-apps/api/core") {
      return {
        invoke: async (command: string) => {
          commands.push(command);
          if (command === "load_gateway_usage") return { status: "ok", message: "", ...summary };
          if (command === "load_gateway_balances") return { status: "ok", balances: [] };
          return { status: "ok", message: "" };
        },
      };
    }
    return require(id);
  };

  const mod = { exports: {} as { UsageView: React.ComponentType<Record<string, unknown>> } };
  new Function("require", "module", "exports", bundled.outputFiles[0].text)(customRequire, mod, mod.exports);

  const props = {
    payload: null,
    busy: null,
    run: async () => true,
    notify: async () => {},
  };
  // 首轮触发 load_gateway_usage 写入模块缓存，再执行真实 SSR 渲染。
  renderToStaticMarkup(React.createElement(mod.exports.UsageView, props));
  const effects = pendingEffects;
  pendingEffects = null;
  for (const runEffect of effects) runEffect();
  await new Promise((resolve) => setTimeout(resolve, 0));
  return renderToStaticMarkup(React.createElement(mod.exports.UsageView, props));
}

test("网关统计为空时仍提供直连用量入口，展开前不读取本机会话 (#3969)", async () => {
  const commands: string[] = [];
  const html = await renderUsageViewWithSummary({
    totals: counts, days: [], byAgent: [], byProvider: [], byModel: [], costs: [],
  }, commands);
  assert.ok(commands.includes("load_gateway_usage"));
  assert.ok(!commands.includes("load_codex_session_usage"));
  assert.match(html, /<button[^>]*aria-expanded="false"[^>]*>本机会话（含直连）/);
});

test("有失败请求时成功率不进位到 100%，极小的非零命中和占比保留方向", async () => {
  const totals = { ...counts, calls: 4096, errors: 1, inputTokens: 100_000, cachedTokens: 99_991 };
  const html = await renderUsageViewWithSummary({
    totals, days: [], byAgent: [], byModel: [], costs: [],
    byProvider: [
      { ...totals, calls: 4095, inputTokens: 99_990, key: "a", label: "A", cachedTokens: 99_990 },
      { ...counts, calls: 1, inputTokens: 10, key: "b", label: "B", cachedTokens: 1 },
    ],
  });
  assert.match(html, /成功 &gt;99\.9% · 1 失败/);
  assert.match(html, /<em>&lt;0\.1%<\/em>/);
  assert.match(html, /<em>&gt;99\.9%<\/em>/);
  assert.match(html, /<span class="gw-usage-num">100%<\/span>/);
  assert.doesNotMatch(html, /成功 100/);
});

test("用量页统计卡片各副标题在省略截断时均提供完整悬浮提示 (#3909)", async () => {
  const html = await renderUsageViewWithSummary({
    totals: {
      calls: 557,
      errors: 48,
      images: 12,
      inputTokens: 1_500_000,
      outputTokens: 250_000,
      cachedTokens: 900_000,
      reasoningTokens: 42_000,
      timedCalls: 500,
      durationMs: 1_500_000,
    },
    costs: [{ currency: "CNY", amount: 12.5 }],
    days: [],
    byProvider: [],
    byModel: [],
    byAgent: [],
  });

  // 「调用」卡片（#3909 截图场景）：成功 91.4% · 48 失败 · 生图 12 次 必须挂在 .cx-stat-hint 的 title 上。
  assert.match(
    html,
    /<span class="cx-stat-hint" title="成功 91\.4% · 48 失败 · 生图 12 次"><span data-tone="err">成功 91\.4% · 48 失败 · 生图 12 次<\/span><\/span>/,
  );
  // 其余可能被单行省略的副标题（Tokens 含推理、缓存命中、平均耗时、估算费用）也具备完整悬浮提示。
  assert.match(html, /<span class="cx-stat-hint" title="未缓存 600K · 缓存读取 900K · 缓存写入 — · 输出 250K · 推理 42K">未缓存 600K · 缓存读取 900K · 缓存写入 — · 输出 250K<\/span>/);
  assert.match(html, /<span class="cx-stat-hint" title="读取 900K">读取 900K<\/span>/);
  assert.match(html, /<span class="cx-stat-hint" title="500 次请求计时">500 次请求计时<\/span>/);
  assert.match(html, /<span class="cx-stat-hint" title="按供应商里填写的价格">按供应商价格估算<\/span>/);
});

test("用量页统计卡片在无费用与无推理 token 时同样保留副标题悬浮提示 (#3909)", async () => {
  const html = await renderUsageViewWithSummary({
    totals: {
      calls: 10,
      errors: 0,
      images: 2,
      inputTokens: 12_345,
      outputTokens: 6_789,
      cachedTokens: 0,
      reasoningTokens: 0,
      timedCalls: 0,
      durationMs: 0,
    },
    costs: [],
    days: [],
    byProvider: [],
    byModel: [],
    byAgent: [],
  });

  assert.match(html, /<span class="cx-stat-hint" title="在供应商里填上价格后估算">设置单价后估算<\/span>/);
  assert.match(html, /<span class="cx-stat-hint" title="未缓存 12K · 缓存读取 0 · 缓存写入 — · 输出 6\.8K">未缓存 12K · 缓存读取 0 · 缓存写入 — · 输出 6\.8K<\/span>/);
  assert.match(html, /<span class="cx-stat-hint" title="全部成功 · 生图 2 次">/);
  assert.match(html, /<span class="cx-stat-hint" title="新请求开始记录">新请求开始记录<\/span>/);
});
