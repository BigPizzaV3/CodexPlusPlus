// 输入框下方用量状态栏：口径与取数的行为回归。
//
// cdp_bridge.rs 只守「接线还在不在」，这里把分片里的纯计算函数抠出来放进沙箱真跑，
// 验证三件在真机上不好复现的事：
//   1. 解码速度按请求日志首 token 后的生成时间做 token 加权平均；输出吞吐按
//      「同一轮内相邻事件差」求和后相除（不能等权平均各区间速率，#2636），
//      按真实 turn_id 换轮，过短/过长的间隔不能当样本；
//   2. 缓存命中与上下文占用是 Codex 自己的口径（cached/input、total/context_window），
//      窗口缺失时不能瞎算成 0%；
//   3. 会话 id 只认 composer 上的实时标识，新会话草稿（client-new-thread）没有 rollout，
//      必须当作无会话而不是拿草稿 id 去查；
//   4. 旧版 Codex（26.825 之前，Intel Mac 只能停在旧版）没有新版 composer 标记时，
//      退回旧类名 / 输入框所在 form 挂载，会话退回侧边栏当前行 + 地址栏，挂不上要写诊断（#2753）。
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import ts from "typescript";

// 用量状态栏是官方拓展包（assets/extensions/usage-statusline）；引擎在 statusline.js，
// 后端调用、诊断与 Codex++ 认的当前会话由 main.js 经 codexPlusUsageHost 传入。
const packageDir = path.resolve(import.meta.dirname, "../../../assets/extensions/usage-statusline");
const shardSource = readFileSync(path.join(packageDir, "statusline.js"), "utf8");
const shard = ts.createSourceFile("statusline.js", shardSource, ts.ScriptTarget.Latest, true, ts.ScriptKind.JS);

/** 按名字取分片里的顶层声明源码；找不到就直接失败，避免锚点漂移后静默跳过。 */
function declaration(name: string): string {
  for (const statement of shard.statements) {
    if (ts.isFunctionDeclaration(statement) && statement.name?.text === name) return statement.getText(shard);
    if (ts.isVariableStatement(statement)) {
      const hit = statement.declarationList.declarations.some(
        (item) => ts.isIdentifier(item.name) && item.name.text === name,
      );
      if (hit) return statement.getText(shard);
    }
  }
  assert.fail(`分片里找不到 ${name}`);
}

const sandboxSource = [
  declaration("codexPlusUsageStaleMs"),
  declaration("codexPlusUsagePercent"),
  declaration("codexPlusUsageLatestTurn"),
  declaration("codexPlusUsageMaxIntervalSeconds"),
  declaration("codexPlusUsageDecodeSampleLimit"),
  declaration("codexPlusUsageFirstTokenSampleLimit"),
  declaration("codexPlusUsageMinTimingWindowMs"),
  declaration("codexPlusUsageMaxPlausibleTps"),
  declaration("codexPlusUsageTimingSampleIsPlausible"),
  declaration("codexPlusUsageDecodeRate"),
  declaration("codexPlusUsageCallRate"),
  declaration("codexPlusUsageFirstTokenMs"),
  declaration("codexPlusUsageFormatNumber"),
  declaration("codexPlusUsageText"),
  declaration("codexPlusUsageRate"),
  declaration("codexPlusUsageTurnCache"),
  declaration("codexPlusUsagePutTurnUsage"),
  declaration("codexPlusUsageFinalTurnUsage"),
  declaration("codexPlusUsageMessageUsage"),
  declaration("codexPlusUsageSnapshot"),
  declaration("codexPlusUsageSpeedDisplay"),
  declaration("codexPlusUsageValidThreadId"),
  declaration("codexPlusUsageVisible"),
  declaration("codexPlusUsageVisibleConversationId"),
  declaration("codexPlusUsageHost"),
  // 测试给的 currentSessionRef 相当于 main.js 里的 codexPlus.currentSession()。
  "if (typeof currentSessionRef === \"function\") codexPlusUsageHost.legacySessionId = () => currentSessionRef()?.session_id || \"\";",
  declaration("codexPlusUsageLegacyThreadId"),
  declaration("codexPlusUsageResolveThread"),
  declaration("codexPlusUsageThreadId"),
  "return { codexPlusUsagePercent, codexPlusUsageDecodeRate, codexPlusUsageCallRate, codexPlusUsageFirstTokenMs, codexPlusUsageText, codexPlusUsageRate, codexPlusUsageTurnCache, codexPlusUsageFinalTurnUsage, codexPlusUsageSnapshot, codexPlusUsageSpeedDisplay, codexPlusUsageThreadId, codexPlusUsageResolveThread };",
].join("\n");

type Sandbox = {
  codexPlusUsageSpeedDisplay: (snapshot: unknown) => { value: string; source: "decode" | "throughput" | "none" };
  codexPlusUsagePercent: (numerator: number, denominator: number) => number | null;
  codexPlusUsageDecodeRate: (requests: Array<Record<string, any>>, threadId: string) => number | null;
  codexPlusUsageCallRate: (requests: Array<Record<string, any>>, threadId: string) => number | null;
  codexPlusUsageFirstTokenMs: (requests: Array<Record<string, any>>, threadId: string) => number | null;
  codexPlusUsageText: () => {
    speedTitle: (value: string) => string;
    callTitle: (value: string) => string;
    throughputTitle: (value: string) => string;
  };
  codexPlusUsageRate: (events: Array<Record<string, unknown>>) => number | null;
  codexPlusUsageTurnCache: (events: Array<Record<string, unknown>>) => number | null;
  codexPlusUsageFinalTurnUsage: (history: Array<Record<string, any>>) => Map<string, { usage: { total: number } }>;
  codexPlusUsageSnapshot: (source: unknown) => {
    speed: number | null;
    decodeSpeed: number | null;
    callTps: number | null;
    outputThroughput: number | null;
    cache: number | null;
    context: number | null;
    stale: boolean;
    modelContextWindow: number;
  } | null;
  codexPlusUsageThreadId: (card: unknown) => string;
  codexPlusUsageResolveThread: (card: unknown) => { id: string; source: string; reason: string; placement: string };
};

function sandbox(
  nowMs: number,
  documentStub: unknown = { querySelector: () => null, querySelectorAll: () => [] },
  currentSessionRef?: () => { session_id: string },
): Sandbox {
  // 分片用 Date.now() 判新鲜度，注入一个只改 now 的子类，Date.parse 仍走原生实现。
  class FixedDate extends Date {
    static now() {
      return nowMs;
    }
  }
  const factory = new Function("document", "navigator", "Date", "currentSessionRef", sandboxSource);
  return factory(documentStub, { language: "zh-CN" }, FixedDate, currentSessionRef) as Sandbox;
}

function event(secondsFromStart: number, turnOutputTokens: number, extra: Record<string, unknown> = {}) {
  return {
    t: new Date(Date.UTC(2026, 5, 2, 5, 0, secondsFromStart)).toISOString(),
    turn_output_tokens: turnOutputTokens,
    turn_id: "turn-1",
    input_tokens: 1000,
    cached_input_tokens: 0,
    output_tokens: 0,
    total_tokens: 1000,
    context_window: 100000,
    ...extra,
  };
}

test("输出吞吐按同一轮内相邻事件差计算，换轮时切段", () => {
  const { codexPlusUsageRate } = sandbox(Date.UTC(2026, 5, 2, 5, 1, 0));
  const events = [
    event(0, 100),
    event(10, 600),
    event(20, 1100),
    // 累计输出跨轮仍然递增，只有 turn_id 能确认边界。
    event(30, 2100, { turn_id: "turn-2" }),
    event(40, 2600, { turn_id: "turn-2" }),
  ];
  assert.equal(codexPlusUsageRate(events), 500 / 10);
  assert.equal(codexPlusUsageRate([event(0, 100)]), null, "只有一条事件时算不出速度");
});

test("解码速度取最近十次成功请求，并按首 token 后的输出 token 加权", () => {
  const { codexPlusUsageDecodeRate } = sandbox(Date.UTC(2026, 5, 2, 5, 1, 0));
  const request = (id: string, outputTokens: number, firstTokenMs: number | null, durationMs: number, extra = {}) => ({
    id,
    threadId: "thread-1",
    success: true,
    firstTokenMs,
    durationMs,
    usage: { outputTokens },
    ...extra,
  });
  const requests = [
    request("new-1", 800, 2000, 10_000),
    request("new-2", 400, 1000, 6000),
    // 短请求单算很高，但加权后只能按 200 token / 1 秒计入。
    request("short", 200, 500, 1500),
    // 上游把整段流压缩后，1ms 的“解码窗口”不是有效样本。
    request("buffered", 10_000, 1000, 1001),
    // 刚好超过 50ms 但相当于 20 万 tok/s，仍属于整块回放异常。
    request("impossible-rate", 10_000, 1000, 1050),
    request("failed", 9999, 100, 900, { success: false }),
    request("waiting", 9999, null, 9000),
    request("other-thread", 9999, 100, 900, { threadId: "thread-2" }),
  ];
  // (800 + 400 + 200) / (8 + 5 + 1) = 100。
  assert.equal(codexPlusUsageDecodeRate(requests, "thread-1"), 100);
  assert.equal(codexPlusUsageDecodeRate([], "thread-1"), null);
});

test("模型调用吞吐按完整请求耗时聚合，包含首 token 等待但不要求首 token 时间", () => {
  const { codexPlusUsageCallRate } = sandbox(Date.UTC(2026, 5, 2, 5, 1, 0));
  const request = (id: string, outputTokens: number, firstTokenMs: number | null, durationMs: number, extra = {}) => ({
    id,
    threadId: "thread-1",
    success: true,
    firstTokenMs,
    durationMs,
    usage: { outputTokens },
    ...extra,
  });
  const requests = [
    request("long", 800, 2000, 10_000),
    request("short", 200, null, 5000),
    request("too-short", 9999, 0, 20),
    request("failed", 9999, 100, 900, { success: false }),
    request("other-thread", 9999, 100, 900, { threadId: "thread-2" }),
  ];
  // (800 + 200) / (10 + 5) = 66.67 tok/s；首 token 缺失不影响完整调用耗时的口径。
  assert.ok(Math.abs(codexPlusUsageCallRate(requests, "thread-1")! - 200 / 3) < 1e-9);
  assert.equal(codexPlusUsageCallRate([], "thread-1"), null);
});

test("调用吞吐最多使用最近十次成功请求，异常高速样本不参与聚合", () => {
  const { codexPlusUsageCallRate } = sandbox(Date.UTC(2026, 5, 2, 5, 1, 0));
  const request = (id: string, outputTokens: number, durationMs: number) => ({
    id,
    threadId: "thread-1",
    success: true,
    firstTokenMs: null,
    durationMs,
    usage: { outputTokens },
  });
  const recent = Array.from({ length: 10 }, (_, index) => request(`recent-${index}`, 100, 1000));
  const older = request("older", 10_000, 1000);
  const impossible = request("impossible", 10_000, 50);
  // 只取最近 10 条成功请求，再排除 20 万 tok/s 的异常样本。
  assert.equal(codexPlusUsageCallRate([impossible, ...recent, older], "thread-1"), 100);
});

test("状态栏文案明确区分 decode_tps、call_tps 与近似整轮吞吐", () => {
  const { codexPlusUsageText } = sandbox(Date.UTC(2026, 5, 2, 5, 1, 0));
  const text = codexPlusUsageText();
  assert.match(text.speedTitle("100"), /decode_tps/);
  assert.match(text.speedTitle("100"), /50ms/);
  assert.match(text.speedTitle("100"), /5000 tok\/s/);
  assert.match(text.callTitle("80"), /call_tps/);
  assert.match(text.callTitle("80"), /不含工具执行/);
  assert.match(text.throughputTitle("60"), /近似/);
  assert.match(text.throughputTitle("60"), /不是精确的 e2e_tps/);
});

test("请求日志没有样本时主速度位退回整轮近似吞吐，不永久显示 --", () => {
  const { codexPlusUsageSpeedDisplay } = sandbox(Date.UTC(2026, 5, 2, 5, 1, 0));
  // 有 decode 样本：照常显示 decode_tps。
  assert.deepEqual(codexPlusUsageSpeedDisplay({ decodeSpeed: 199.6, outputThroughput: 40 }), { value: "200", source: "decode" });
  // 直连上游 / 不走本地代理时没有 request-log 样本：退回 rollout 推算的近似吞吐。
  assert.deepEqual(codexPlusUsageSpeedDisplay({ decodeSpeed: null, outputThroughput: 32.8 }), { value: "33", source: "throughput" });
  assert.deepEqual(codexPlusUsageSpeedDisplay({ decodeSpeed: Number.NaN, outputThroughput: 12 }), { value: "12", source: "throughput" });
  // 两者都没有才是占位符。
  assert.deepEqual(codexPlusUsageSpeedDisplay({ decodeSpeed: null, outputThroughput: null }), { value: "--", source: "none" });
  assert.deepEqual(codexPlusUsageSpeedDisplay(null), { value: "--", source: "none" });
});

test("首 token 延迟与解码速度使用同一成功请求窗口，并按输出 token 加权", () => {
  const { codexPlusUsageFirstTokenMs } = sandbox(Date.UTC(2026, 5, 2, 5, 1, 0));
  const request = (id: string, outputTokens: number, firstTokenMs: number | null, extra = {}) => ({
    id,
    threadId: "thread-1",
    success: true,
    firstTokenMs,
    durationMs: 10_000,
    usage: { outputTokens },
    ...extra,
  });
  const requests = [
    request("long", 800, 4000),
    request("short", 200, 500),
    request("failed", 9999, 100, { success: false }),
    request("missing", 9999, null),
    request("other-thread", 9999, 100, { threadId: "thread-2" }),
  ];
  // (4000 × 800 + 500 × 200) / 1000 = 3300 ms。不能用 2250 ms 等权平均。
  assert.equal(codexPlusUsageFirstTokenMs(requests, "thread-1"), 3300);
  assert.equal(codexPlusUsageFirstTokenMs([], "thread-1"), null);
});

test("已完成消息只取该 turn 的最后一条 usage，并忽略没有 turn_id 的记录", () => {
  const { codexPlusUsageFinalTurnUsage } = sandbox(Date.UTC(2026, 5, 2, 5, 1, 0));
  const history = [
    {
      turn_id: "turn-1",
      observed_at: "2026-06-02T05:00:02Z",
      usage: { inputTokens: 200, cachedTokens: 900, outputTokens: 50, totalTokens: 1150 },
    },
    {
      turn_id: "turn-1",
      observed_at: "2026-06-02T05:00:01Z",
      usage: { inputTokens: 100, cachedTokens: 1000, outputTokens: 40, totalTokens: 1140 },
    },
    {
      turn_id: "turn-2",
      observed_at: "2026-06-02T05:00:03Z",
      usage: { inputTokens: 30, cachedTokens: 300, outputTokens: 3, totalTokens: 333 },
    },
    {
      turn_id: "",
      observed_at: "2026-06-02T05:00:04Z",
      usage: { inputTokens: 1, cachedTokens: 1, outputTokens: 1, totalTokens: 3 },
    },
  ];
  const result = codexPlusUsageFinalTurnUsage(history);
  assert.equal(result.size, 2);
  assert.equal(result.get("turn-1")?.usage.total, 1150, "必须按 observed_at 取最后一条，而不是累加");
  assert.equal(result.get("turn-2")?.usage.total, 333);
  assert.equal(result.has(""), false);
});

test("输出吞吐按总输出 ÷ 总时长加权，不对各区间速率等权平均（#2636 算例）", () => {
  const { codexPlusUsageRate } = sandbox(Date.UTC(2026, 5, 2, 5, 1, 0));
  // issue 里的三个区间：前两段含工具调用，最后一段是大段回答。
  const at = (ms: number) => new Date(Date.UTC(2026, 5, 2, 5, 0, 0) + ms).toISOString();
  const events = [
    { ...event(0, 1000), t: at(0) },
    { ...event(0, 1221), t: at(21_132) },
    { ...event(0, 1528), t: at(21_132 + 21_752) },
    { ...event(0, 2781), t: at(21_132 + 21_752 + 11_409) },
  ];
  const rate = codexPlusUsageRate(events);
  assert.ok(rate !== null);
  // 旧实现：(10.46 + 14.11 + 109.83) / 3 ≈ 44.8。小输出的工具步骤和大段回答同权，口径错误。
  assert.notEqual(Math.round(rate * 10) / 10, 44.8);
  // 新口径：(221 + 307 + 1253) / (21.132 + 21.752 + 11.409) = 1781 / 54.293 ≈ 32.80。
  assert.equal(Number(rate.toFixed(2)), Number((1781 / 54.293).toFixed(2)));

  // 长停顿区间分子分母一起剔除，不能只丢掉速率而把 token 留在分子里。
  const withPause = [
    ...events,
    { ...event(0, 3781), t: at(21_132 + 21_752 + 11_409 + 200_000) },
  ];
  assert.equal(Number(codexPlusUsageRate(withPause)!.toFixed(2)), Number((1781 / 54.293).toFixed(2)));

  // 重复记录 / 累计输出回落的区间不算样本，也不能把后面的增量算重。
  const withDuplicate = [
    { ...event(0, 1000), t: at(0) },
    { ...event(0, 1221), t: at(21_132) },
    { ...event(0, 1221), t: at(22_000) },
    { ...event(0, 1528), t: at(21_132 + 21_752) },
  ];
  assert.equal(
    Number(codexPlusUsageRate(withDuplicate)!.toFixed(4)),
    Number(((221 + 307) / (21.132 + (21_132 + 21_752 - 22_000) / 1000)).toFixed(4)),
  );
});

test("过短与过长的间隔都不作为速度样本", () => {
  const { codexPlusUsageRate } = sandbox(Date.UTC(2026, 5, 2, 5, 1, 0));
  // 0.2 秒是同一批写入，200 秒说明中间停了很久。
  assert.equal(codexPlusUsageRate([
    { ...event(0, 0), t: "2026-06-02T05:00:00.000Z" },
    { ...event(0, 500), t: "2026-06-02T05:00:00.200Z" },
  ]), null);
  assert.equal(codexPlusUsageRate([
    { ...event(0, 0), t: "2026-06-02T05:00:00.000Z" },
    { ...event(0, 50000), t: "2026-06-02T05:03:20.000Z" },
  ]), null);
});

test("缓存命中与上下文占用按 Codex 的口径取值", () => {
  const now = Date.UTC(2026, 5, 2, 5, 0, 10);
  const { codexPlusUsageSnapshot } = sandbox(now);
  const snapshot = codexPlusUsageSnapshot([
    event(0, 500, { input_tokens: 200000, cached_input_tokens: 199000, total_tokens: 250000, context_window: 1000000 }),
  ]);
  assert.ok(snapshot);
  assert.equal(Number(snapshot.cache?.toFixed(1)), 99.5);
  assert.equal(snapshot.context, 25);
  assert.equal(snapshot.modelContextWindow, 1000000);
  assert.equal(snapshot.stale, false, "刚写入的事件不算过期");

  const withDecode = codexPlusUsageSnapshot({
    threadId: "thread-1",
    events: [event(0, 500)],
    requests: [{
      threadId: "thread-1", success: true, firstTokenMs: 1000, durationMs: 3000,
      usage: { outputTokens: 400 },
    }],
  });
  assert.equal(withDecode?.decodeSpeed, 200);
  assert.ok(Math.abs(withDecode?.callTps! - 400 / 3) < 1e-9);
  assert.equal(withDecode?.speed, null, "旧 speed 字段仍保留输出吞吐口径");

  // 窗口缺失时上下文占用必须是 null，不能算成 0% 骗人。
  const noWindow = codexPlusUsageSnapshot([event(0, 1, { context_window: 0 })]);
  assert.equal(noWindow?.context, null);

  assert.equal(codexPlusUsageSnapshot([]), null);
});

test("同一轮缓存命中率按输入 token 加权，换轮后重新计算", () => {
  const { codexPlusUsageTurnCache } = sandbox(Date.UTC(2026, 5, 2, 5, 0, 10));
  assert.equal(codexPlusUsageTurnCache([
    event(0, 100, { input_tokens: 100, cached_input_tokens: 40 }),
    event(1, 200, { input_tokens: 900, cached_input_tokens: 810 }),
  ]), 85);
  assert.equal(codexPlusUsageTurnCache([
    event(0, 100, { input_tokens: 100, cached_input_tokens: 40 }),
    event(1, 200, { input_tokens: 1000, cached_input_tokens: 100, turn_id: "turn-2" }),
  ]), 10);
});

test("会话累计输出持续增长时，第二轮 0% 不能混成 50%", () => {
  const { codexPlusUsageTurnCache, codexPlusUsageRate } = sandbox(Date.UTC(2026, 5, 2, 5, 0, 10));
  const events = [
    event(0, 100, { cached_input_tokens: 1000 }),
    event(1, 200, { turn_id: "turn-2" }),
  ];
  assert.equal(codexPlusUsageTurnCache(events), 0);
  assert.equal(codexPlusUsageRate(events), null, "新一轮只有一次调用，不能跨轮估算速度");
});

test("缺少真实轮边界的旧记录只取最后一次调用", () => {
  const { codexPlusUsageTurnCache, codexPlusUsageRate } = sandbox(Date.UTC(2026, 5, 2, 5, 0, 10));
  const events = [
    event(0, 100, { cached_input_tokens: 1000, turn_id: undefined }),
    event(1, 200, { turn_id: undefined }),
  ];
  assert.equal(codexPlusUsageTurnCache(events), 0);
  assert.equal(codexPlusUsageRate(events), null);
  assert.equal(codexPlusUsageTurnCache([]), null);
  assert.equal(codexPlusUsageTurnCache([
    event(0, 100, { input_tokens: 0, cached_input_tokens: 100, turn_id: undefined }),
  ]), null);
});

test("最近一条事件超过阈值后标记为过期", () => {
  const observed = Date.UTC(2026, 5, 2, 5, 0, 0);
  const fresh = sandbox(observed + 60_000).codexPlusUsageSnapshot([event(0, 1)]);
  const stale = sandbox(observed + 130_000).codexPlusUsageSnapshot([event(0, 1)]);
  assert.equal(fresh?.stale, false);
  assert.equal(stale?.stale, true);
});

test("三项目作为一组居中，过期只淡化速度项", () => {
  // 布局对齐 DSH 那条：三项居中成组，不是两端对齐。
  // 两端对齐会把「上下文占用」甩到最右边，和速度、缓存拉成两段信息。
  assert.match(shardSource, /justify-content:center/);
  assert.doesNotMatch(shardSource, /data-usage="context"\]\{margin-left:auto\}/);

  // 本轮结束后速度是历史读数，但缓存命中与上下文占用仍是当前值，不能一起变灰。
  const staleRule = shardSource.match(/\[data-stale="true"\][^{]*\{opacity:([^}]*)\}/g) || [];
  assert.equal(staleRule.length, 1, "只应有一条过期样式");
  assert.match(staleRule[0], /data-usage="speed"/);
  // 容器自身不能再挂 opacity：会叠在文字颜色的透明度上，实测掉到 0.36 看不清。
  assert.doesNotMatch(shardSource, /\[data-stale="true"\]\{/);
});

test("迁入 composer.below 插槽后不叠加上间距，旧版直接挂载仍保留间距", () => {
  const styles: Array<{ textContent: string; dataset: Record<string, string> }> = [];
  const document = {
    getElementById: () => null,
    createElement: () => ({ textContent: "", dataset: {} }),
    head: { appendChild: (style: typeof styles[number]) => styles.push(style) },
  };
  new Function("document", [
    declaration("codexPlusUsageOwner"), declaration("codexPlusUsageStatusLineId"),
    declaration("codexPlusUsageStyleId"), declaration("codexPlusUsageInstallStyle"),
    "codexPlusUsageInstallStyle();",
  ].join("\n"))(document);
  assert.equal(styles.length, 1);
  assert.match(styles[0].textContent, /#codex-plus-usage-statusline\{[^}]*margin:6px 0 0/);
  assert.match(styles[0].textContent,
    /\[data-codex-plus-ui-slot="composer\.below"\] #codex-plus-usage-statusline\{margin-top:0\}/);
});

test("会话 id 只认 composer 上的实时标识，新会话草稿视为无会话", () => {
  const card = (composerId: string | null, placement = "thread") => ({
    closest: () => ({
      getAttribute: () => placement,
      querySelector: () => (composerId === null ? null : { getAttribute: () => composerId }),
    }),
  });
  const sidebar = (sidebarId: string | null) => ({
    querySelector: (selector: string) => {
      assert.match(selector, /data-app-action-sidebar-thread-selected/);
      return sidebarId === null ? null : { getAttribute: () => sidebarId };
    },
  });

  const { codexPlusUsageThreadId } = sandbox(Date.now(), sidebar(null));
  assert.equal(
    codexPlusUsageThreadId(card("local:01a1352f-f8a9-71f2-9ae4-f2de48a74d8d")),
    "01a1352f-f8a9-71f2-9ae4-f2de48a74d8d",
    "去掉 local: 前缀后交给宿主",
  );
  assert.equal(
    codexPlusUsageThreadId(card("01a1352f-f8a9-71f2-9ae4-f2de48a74d8d")),
    "01a1352f-f8a9-71f2-9ae4-f2de48a74d8d",
    "没有前缀时原样使用",
  );
  // thread 里 composer 没带标识时回落侧边栏选中行。
  assert.equal(
    sandbox(Date.now(), sidebar("local:01a133b6-fec1-7641-a1d1-f27100cee5b6"))
      .codexPlusUsageThreadId(card(null)),
    "01a133b6-fec1-7641-a1d1-f27100cee5b6",
  );
  // 首页 composer 是 placement=home，侧边栏这时仍选中着上一个 thread，
  // 兜底会把上一个会话的读数挂到新会话上，必须拒绝。
  assert.equal(
    sandbox(Date.now(), sidebar("local:01a133b6-fec1-7641-a1d1-f27100cee5b6"))
      .codexPlusUsageThreadId(card(null, "home")),
    "",
  );
  assert.equal(codexPlusUsageThreadId(card("local:client-new-thread:dac7b41a-c092-4147-827e-9010f1ba7600")), "", "新会话草稿没有 rollout");
  assert.equal(codexPlusUsageThreadId(card("__proto__")), "");
  assert.equal(codexPlusUsageThreadId(card("short")), "");
  assert.equal(codexPlusUsageThreadId(undefined), "");
});

test("composer 标识缺失时用当前可见 assistant 的会话，而不是 Codex++ 的旧会话", () => {
  const visibleAssistant = (conversation: string, visible: boolean) => ({
    getAttribute: (name: string) => (name === "data-response-annotation-conversation" ? conversation : null),
    getBoundingClientRect: () => ({ width: visible ? 100 : 0, height: visible ? 20 : 0 }),
  });
  const documentStub = {
    querySelectorAll: (selector: string) => {
      assert.equal(selector, "[data-response-annotation-conversation]");
      return [
        visibleAssistant("01a1d892-b5ca-7e53-8661-f43cbc138055", true),
        visibleAssistant("01a1d900-ab26-7553-96e3-4f106a9efc79", true),
        visibleAssistant("01a1dead-dead-7ead-9ead-deaddeaddead", false),
      ];
    },
    querySelector: () => null,
  };
  const card = {
    closest: () => ({
      getAttribute: () => "thread",
      querySelector: () => null,
    }),
  };
  const runtime = sandbox(
    Date.now(),
    documentStub,
    () => ({ session_id: "01a1d825-5278-7442-92c7-a2a5d1c0e824" }),
  );
  assert.deepEqual(runtime.codexPlusUsageResolveThread(card), {
    id: "01a1d900-ab26-7553-96e3-4f106a9efc79",
    source: "visible-assistant",
    reason: "",
    placement: "thread",
  });
});

class FakeTurnBadge {
  parentElement: any = null;
  nextElementSibling: any = null;
  dataset: Record<string, string> = {};
  attributes: Record<string, string> = {};
  textContent = "";
  removed = false;

  setAttribute(name: string, value: string) {
    this.attributes[name] = value;
  }

  remove() {
    if (this.parentElement) {
      const index = this.parentElement.children.indexOf(this);
      if (index >= 0) this.parentElement.children.splice(index, 1);
    }
    this.removed = true;
    this.parentElement = null;
  }
}

class FakeActionRow {
  children: any[] = [];
  parentElement = null;
  nextElementSibling = null;
  textContent = "";
  turnId: string;
  hasTime: boolean;
  finalAssistant: boolean;
  responseTurnId: string;

  constructor(
    turnId: string,
    hasTime = true,
    options: { finalAssistant?: boolean; responseTurnId?: string } = {},
  ) {
    this.turnId = turnId;
    this.hasTime = hasTime;
    this.finalAssistant = options.finalAssistant === true;
    this.responseTurnId = options.responseTurnId || "";
    if (hasTime) this.appendChild({ marker: "time" });
  }

  appendChild(node: any) {
    node.parentElement = this;
    this.children.push(node);
    return node;
  }

  insertBefore(node: any, reference: any) {
    if (node.parentElement) node.remove();
    const index = reference ? this.children.indexOf(reference) : -1;
    if (index < 0) this.children.push(node);
    else this.children.splice(index, 0, node);
    node.parentElement = this;
    node.nextElementSibling = reference || null;
    return node;
  }

  querySelector(selector: string) {
    if (selector === "[data-assistant-message-sent-time]") {
      return this.hasTime ? this.children.find((node) => node.marker === "time") || null : null;
    }
    if (selector === "[data-codex-plus-turn-usage]") {
      return this.children.find((node) => "codexPlusTurnUsage" in node.dataset) || null;
    }
    return null;
  }

  querySelectorAll(selector: string) {
    if (selector === "[data-codex-plus-turn-usage]") {
      return this.children.filter((node) => node?.dataset && "codexPlusTurnUsage" in node.dataset);
    }
    return [];
  }

  closest(selector: string) {
    if (selector === "[data-content-search-turn-key]") {
      return this.turnId ? { getAttribute: () => this.turnId } : null;
    }
    if (selector === "[data-local-conversation-final-assistant]") {
      return this.finalAssistant ? this : null;
    }
    if (selector === "[data-response-update-turn]") {
      return this.responseTurnId ? { getAttribute: () => this.responseTurnId } : null;
    }
    return null;
  }
}

test("消息 token 角标只挂在真实 turn 的最后一个 assistant 动作栏", () => {
  const oldRow = new FakeActionRow("turn-1");
  const latestRow = new FakeActionRow("turn-1");
  const otherRowWithoutUsage = new FakeActionRow("turn-2");
  const rowWithoutTime = new FakeActionRow("turn-1", false);
  const rows = [oldRow, latestRow, otherRowWithoutUsage, rowWithoutTime];
  const documentStub = {
    documentElement: { lang: "en-US" },
    querySelectorAll: (selector: string) => (selector === ".turn-action-controls" ? rows : []),
    createElement: () => new FakeTurnBadge(),
  };
  const source = [
    ...["codexPlusUsageOwner", "codexPlusUsageState", "codexPlusUsageText",
      "codexPlusUsageFormatNumber", "codexPlusUsageRenderTurnUsage"].map(declaration),
    "return { state: codexPlusUsageState, render: codexPlusUsageRenderTurnUsage };",
  ].join("\n");
  const runtime = new Function("document", "navigator", source)(
    documentStub,
    { language: "en-US" },
  ) as {
    state: { turnUsage: Map<string, unknown> };
    render: (threadId: string) => void;
  };
  runtime.state.turnUsage.set("thread-1", {
    byTurn: new Map([
      ["turn-1", {
        usage: { total: 1150, input: 200, cached: 900, output: 50, reasoning: 0, contextLimit: 257000 },
      }],
    ]),
  });

  runtime.render("thread-1");
  assert.equal(oldRow.querySelectorAll("[data-codex-plus-turn-usage]").length, 0);
  assert.equal(otherRowWithoutUsage.querySelectorAll("[data-codex-plus-turn-usage]").length, 0);
  assert.equal(rowWithoutTime.querySelectorAll("[data-codex-plus-turn-usage]").length, 0);
  const badges = latestRow.querySelectorAll("[data-codex-plus-turn-usage]");
  assert.equal(badges.length, 1);
  assert.equal((badges[0] as FakeTurnBadge).textContent, "1,150 tokens");
  assert.match((badges[0] as FakeTurnBadge).attributes.title, /This message used 1,150 tokens/);
  assert.equal(latestRow.children.indexOf(badges[0]), 0, "角标应在原生时间前");

  // 重新渲染不能叠出第二个角标。
  runtime.render("thread-1");
  assert.equal(latestRow.querySelectorAll("[data-codex-plus-turn-usage]").length, 1);
});

test("新版 Codex 回复没有时间戳节点时，最终回复操作栏按 data-response-update-turn 关联回合显示角标（#3391）", () => {
  const finalRow = new FakeActionRow("", false, {
    finalAssistant: true,
    responseTurnId: "turn-9",
  });
  const nonFinalRow = new FakeActionRow("", false, {
    responseTurnId: "turn-9",
  });
  const rows = [finalRow, nonFinalRow];
  const documentStub = {
    documentElement: { lang: "en-US" },
    querySelectorAll: (selector: string) => (selector === ".turn-action-controls" ? rows : []),
    createElement: () => new FakeTurnBadge(),
  };
  const source = [
    ...["codexPlusUsageOwner", "codexPlusUsageState", "codexPlusUsageText",
      "codexPlusUsageFormatNumber", "codexPlusUsageRenderTurnUsage"].map(declaration),
    "return { state: codexPlusUsageState, render: codexPlusUsageRenderTurnUsage };",
  ].join("\n");
  const runtime = new Function("document", "navigator", source)(
    documentStub,
    { language: "en-US" },
  ) as {
    state: { turnUsage: Map<string, unknown> };
    render: (threadId: string) => void;
  };
  runtime.state.turnUsage.set("thread-1", {
    byTurn: new Map([
      ["turn-9", {
        usage: { total: 730, input: 100, cached: 600, output: 30, reasoning: 0, contextLimit: 257000 },
      }],
    ]),
  });

  runtime.render("thread-1");
  assert.equal(nonFinalRow.querySelectorAll("[data-codex-plus-turn-usage]").length, 0);
  const badges = finalRow.querySelectorAll("[data-codex-plus-turn-usage]");
  assert.equal(badges.length, 1);
  const badge = badges[0] as FakeTurnBadge;
  assert.equal(badge.textContent, "730 tokens");
  assert.equal(badge.dataset.codexPlusTurnUsage, "turn-9");
  assert.equal(finalRow.children.indexOf(badge), 0, "无时间戳节点时角标仍在操作栏内");

  // 重新渲染不能叠出第二个角标。
  runtime.render("thread-1");
  assert.equal(finalRow.querySelectorAll("[data-codex-plus-turn-usage]").length, 1);
});

test("历史按会话缓存，旧会话的迟到响应不能刷新当前界面", async () => {
  const source = [
    ...["codexPlusUsageState", "codexPlusUsageTurnUsageCacheMs", "codexPlusUsageValidThreadId",
      "codexPlusUsagePutTurnUsage", "codexPlusUsageFinalTurnUsage", "codexPlusUsageMessageUsage",
      "codexPlusUsageRememberTurnUsage",
      "codexPlusUsageRefreshTurnUsage"].map(declaration),
    "return { state: codexPlusUsageState, refresh: codexPlusUsageRefreshTurnUsage };",
  ].join("\n");
  let calls = 0;
  let resolveHistory: (value: unknown) => void = () => {};
  const rendered: string[] = [];
  const runtime = new Function(
    "codexPlusUsageHost",
    "codexPlusUsageDiagnoseOnce",
    "codexPlusUsageRenderTurnUsage",
    source,
  )(
    {
      call: (route: string) => {
        assert.equal(route, "/thread-usage-history");
        calls += 1;
        return new Promise((resolve) => { resolveHistory = resolve; });
      },
      diagnose: () => {},
    },
    () => {},
    (threadId: string) => rendered.push(threadId),
  ) as {
    state: {
      running: boolean;
      threadId: string;
      turnUsage: Map<string, any>;
      turnUsageInFlight: Map<string, Promise<unknown>>;
    };
    refresh: (threadId: string) => Promise<any>;
  };
  runtime.state.running = true;
  runtime.state.threadId = "thread-a-123";
  const pending = runtime.refresh("thread-a-123");
  assert.equal(calls, 1);

  runtime.state.threadId = "thread-b-123";
  resolveHistory({
    status: "ok",
    history: [{
      turn_id: "turn-a",
      observed_at: "2026-06-02T05:00:00Z",
      usage: { inputTokens: 10, cachedTokens: 80, outputTokens: 10, totalTokens: 100 },
    }],
  });
  await pending;
  assert.deepEqual(rendered, [], "旧线程响应不能写当前线程的 DOM");
  assert.equal(runtime.state.turnUsage.get("thread-a-123")?.byTurn.get("turn-a")?.usage.total, 100);

  runtime.state.threadId = "thread-a-123";
  await runtime.refresh("thread-a-123");
  assert.equal(calls, 1, "五秒级轮询不能重复整读历史，缓存期内直接复用");
  assert.deepEqual(rendered, ["thread-a-123"]);
});

test("完成轮次只补轻量尾部：最后一条 turn 记录生效且不延长完整历史缓存", async () => {
  const source = [
    ...["codexPlusUsageState", "codexPlusUsageValidThreadId", "codexPlusUsageMessageUsage",
      "codexPlusUsagePutTurnUsage", "codexPlusUsageLiveTurnUsage", "codexPlusUsageRememberTurnUsage", "codexPlusUsageMergeLiveTurnUsage",
      "codexPlusUsageRenderTurnUsage", "codexPlusUsageRefreshLiveTurnUsage"].map(declaration),
    "return { state: codexPlusUsageState, refresh: codexPlusUsageRefreshLiveTurnUsage };",
  ].join("\n");
  const calls: string[] = [];
  let resolveLive: (value: unknown) => void = () => {};
  const runtime = new Function(
    "codexPlusUsageHost",
    "document",
    source,
  )(
    {
      call: (route: string) => {
        calls.push(route);
        return new Promise((resolve) => { resolveLive = resolve; });
      },
    },
    { querySelectorAll: () => [] },
  ) as {
    state: {
      running: boolean;
      threadId: string;
      turnUsage: Map<string, any>;
      turnUsageLiveInFlight: Map<string, Promise<unknown>>;
    };
    refresh: (threadId: string) => Promise<any>;
  };
  const loadedAt = 123;
  runtime.state.running = true;
  runtime.state.threadId = "thread-a-123";
  runtime.state.turnUsage.set("thread-a-123", {
    byTurn: new Map([["old-turn", { usage: { total: 50 } }]]),
    loadedAt,
    failed: false,
  });

  const first = runtime.refresh("thread-a-123");
  const duplicate = runtime.refresh("thread-a-123");
  assert.deepEqual(calls, ["/thread-usage-live"], "同一轮并发完成事件只补一次尾部");
  resolveLive({
    status: "ok",
    events: [
      { t: "2026-06-02T05:00:01Z", turn_id: "turn-a", input_tokens: 90, output_tokens: 10, total_tokens: 100, context_window: 257000 },
      { t: "2026-06-02T05:00:02Z", turn_id: "turn-a", input_tokens: 180, output_tokens: 20, total_tokens: 200, context_window: 257000 },
      { t: "2026-06-02T05:00:03Z", turn_id: "turn-b", input_tokens: 270, output_tokens: 30, total_tokens: 300, context_window: 257000 },
    ],
  });
  await Promise.all([first, duplicate]);

  const bundle = runtime.state.turnUsage.get("thread-a-123");
  assert.equal(bundle.byTurn.get("old-turn").usage.total, 50, "尾部窗口外的旧消息保留");
  assert.equal(bundle.byTurn.get("turn-a").usage.total, 200, "同轮最后一条模型调用覆盖较早记录");
  assert.equal(bundle.byTurn.get("turn-b").usage.total, 300);
  assert.equal(bundle.loadedAt, loadedAt, "增量角标不能延长完整历史缓存");
  assert.ok(Number.isFinite(bundle.liveUpdatedAt));
  assert.deepEqual(calls, ["/thread-usage-live"], "完成路径不能请求整份历史");
  assert.equal(runtime.state.turnUsageLiveInFlight.size, 0);
});

function turnUsageRequests() {
  const row = new FakeActionRow("turn-1");
  const document = {
    documentElement: { lang: "en-US" },
    getElementById: () => null,
    querySelectorAll: (selector: string) => selector === ".turn-action-controls" ? [row] : row.querySelectorAll(selector),
    createElement: () => new FakeTurnBadge(),
  };
  const pending: Array<{ resolve: (value: unknown) => void; reject: (error: Error) => void }> = [];
  const runtime = new Function("document", shardSource + `
    return { state: codexPlusUsageState, host: codexPlusUsageHost, stop: stopCodexPlusUsageStatusLine,
      refresh: codexPlusUsageRefresh, live: codexPlusUsageRefreshLiveTurnUsage, history: codexPlusUsageRefreshTurnUsage };
  `)(document);
  runtime.host.call = (route: string) => route === "/request-log/recent"
    ? Promise.resolve({ status: "ok", entries: [] })
    : new Promise((resolve, reject) => pending.push({ resolve, reject }));
  runtime.state.threadId = "thread-a-123";
  runtime.state.running = true;
  return { ...runtime, pending, badges: () => row.querySelectorAll("[data-codex-plus-turn-usage]").map((node) => node.textContent) };
}

test("停用后再启动，旧轮询、尾读和历史都不能写角标或清除新请求", async () => {
  const ui = turnUsageRequests();
  const id = ui.state.threadId;
  const request = () => [ui.refresh(id), ui.live(id), ui.history(id)];
  const old = request();
  ui.stop();
  ui.state.running = true;
  const next = request();
  const live = { status: "ok", events: [event(3, 10, { total_tokens: 300 })] };
  const history = { status: "ok", history: [{ turn_id: "turn-1", usage: { totalTokens: 100 } }] };
  ui.pending[0].resolve(live);
  ui.pending[1].resolve(live);
  ui.pending[2].resolve(history);
  await Promise.all(old);
  assert.deepEqual(ui.badges(), []);
  assert.equal(ui.state.turnUsage.size, 0);
  assert.equal(ui.state.inFlight, true);
  assert.equal(ui.state.turnUsageLiveInFlight.get(id), next[1]);
  assert.equal(ui.state.turnUsageInFlight.get(id), next[2]);
  ui.pending[3].resolve(live);
  ui.pending[4].resolve(live);
  ui.pending[5].resolve(history);
  await Promise.all(next);
  assert.deepEqual(ui.badges(), ["300 tokens"]);
  ui.stop();
  assert.deepEqual(ui.badges(), []);
});

for (const status of ["ok", "failed", "reject"]) {
  test(`历史返回 ${status} 时保留查询期间到达的较新角标`, async () => {
    const ui = turnUsageRequests();
    const id = ui.state.threadId;
    const history = ui.history(id);
    const live = ui.live(id);
    ui.pending[1].resolve({ status: "ok", events: [
      event(3, 10, { total_tokens: 300 }),
      event(2, 10, { total_tokens: 200 }),
    ] });
    await live;
    assert.deepEqual(ui.badges(), ["300 tokens"]);
    if (status === "reject") ui.pending[0].reject(new Error("temporary"));
    else ui.pending[0].resolve({ status, history: [
      { turn_id: "turn-1", observed_at: event(1, 10).t, usage: { totalTokens: 100 } },
      { turn_id: "turn-2", observed_at: event(1, 10).t, usage: { totalTokens: 50 } },
    ] });
    await history;
    assert.equal(ui.state.turnUsage.get(id).byTurn.get("turn-1").usage.total, 300);
    if (status === "ok") assert.equal(ui.state.turnUsage.get(id).byTurn.get("turn-2").usage.total, 50);
    assert.deepEqual(ui.badges(), ["300 tokens"]);
    ui.stop();
  });
}

function lifecycle() {
  const node = { isConnected: true, previousElementSibling: null as unknown, dataset: {} as Record<string, string> };
  let current = { id: "thread-a-123", card: {} };
  const renders: any[] = [];
  let resolveRequest: (value: unknown) => void = () => {};
  let rejectRequest: (error: Error) => void = () => {};
  let nextRequestLog: unknown = { status: "ok", entries: [] };
  const source = [
    ...["codexPlusUsageState", "codexPlusUsageStaleMs", "codexPlusUsageIdleIntervalMs",
      "codexPlusUsageActiveIntervalMs", "codexPlusUsageWarmupIntervalMs", "codexPlusUsageFailureLimit",
      "codexPlusUsagePercent", "codexPlusUsageLatestTurn", "codexPlusUsageMaxIntervalSeconds",
      "codexPlusUsageDecodeSampleLimit", "codexPlusUsageFirstTokenSampleLimit", "codexPlusUsageMinTimingWindowMs",
      "codexPlusUsageMaxPlausibleTps", "codexPlusUsageTimingSampleIsPlausible",
      "codexPlusUsageDecodeRate", "codexPlusUsageCallRate",
      "codexPlusUsageFirstTokenMs", "codexPlusUsageRate", "codexPlusUsageTurnCache", "codexPlusUsageSnapshot",
      "codexPlusUsageHide", "codexPlusUsageShow", "codexPlusUsageSyncPlacement", "codexPlusUsageSlotHost", "codexPlusUsageNodePlaced",
      "codexPlusUsageDiagnosticLimit", "codexPlusUsageDiagnoseOnce", "codexPlusUsageNoteDataGaps",
      "codexPlusUsageRemember", "codexPlusUsageValidThreadId", "codexPlusUsageMessageUsage",
      "codexPlusUsagePutTurnUsage", "codexPlusUsageLiveTurnUsage", "codexPlusUsageRememberTurnUsage",
      "codexPlusUsageMergeLiveTurnUsage", "codexPlusUsageRefresh", "codexPlusUsageTick", "codexPlusUsageHost"].map(declaration),
    // main.js 装上时做的事：接上后端调用与诊断，标记为运行中。
    "codexPlusUsageHost.call = hostCall; codexPlusUsageHost.diagnose = hostDiagnose; codexPlusUsageState.running = true;",
    "return { state: codexPlusUsageState, sync: codexPlusUsageSyncPlacement, tick: codexPlusUsageTick, remember: codexPlusUsageRemember };",
  ].join("\n");
  const diagnostics: Array<{ event: string; detail: any }> = [];
  const runtime = new Function("document", "codexPlusUsageEnabled", "codexPlusUsageComposerCard",
    "codexPlusUsageResolveThread", "codexPlusUsageReportPlacement", "codexPlusUsageEnsureNode", "codexPlusUsageRender",
    "codexPlusUsageSchedule", "codexPlusUsageRenderTurnUsage", "codexPlusUsageRefreshTurnUsage",
    "hostCall", "hostDiagnose", source)(
    { hidden: false }, () => true, () => ({ card: current.card, source: "surface-variant" }),
    () => ({ id: current.id, source: current.id ? "composer" : "", reason: current.id ? "" : "home", placement: "" }),
    () => {},
    (card: unknown) => { node.previousElementSibling = card; return node; },
    (value: unknown) => renders.push(value), () => {}, () => {}, () => Promise.resolve(null),
    (route: string) => route === "/request-log/recent"
      ? nextRequestLog instanceof Error
        ? Promise.reject(nextRequestLog)
        : Promise.resolve(nextRequestLog)
      : new Promise((resolve, reject) => { resolveRequest = resolve; rejectRequest = reject; }),
    (event: string, detail: unknown) => diagnostics.push({ event, detail }),
  );
  runtime.state.node = node;
  return {
    ...runtime, node, renders, diagnostics,
    switchTo(id: string) { current = { id, card: {} }; },
    respond(events: unknown[]) { resolveRequest({ status: "ok", events }); },
    respondStatus(status: string, message: string) { resolveRequest({ status, message, events: [] }); },
    fail() { rejectRequest(new Error("bridge unavailable")); },
    setRequestLog(value: unknown) { nextRequestLog = value; },
  };
}

test("数据请求完成前就显示栏位，切换会话立即恢复各自缓存", async () => {
  const ui = lifecycle();
  const pending = ui.tick();
  assert.notEqual(ui.node.dataset.hidden, "true");
  assert.equal(ui.renders.at(-1), null);
  ui.respond([event(0, 100, { total_tokens: 27000 })]);
  await pending;
  assert.equal(ui.renders.at(-1).context, 27);
  const original = ui.state.node;
  ui.switchTo("thread-b-123");
  ui.sync();
  assert.equal(ui.renders.at(-1), null, "不能沿用其他会话的数字");
  ui.switchTo("thread-a-123");
  ui.sync();
  assert.equal(ui.renders.at(-1).context, 27);
  assert.equal(ui.state.node, original, "会话切换复用同一栏位");
});

test("旧请求返回不能覆盖当前会话，也不能在新建或设置页面重新显示", async () => {
  const ui = lifecycle();
  const pending = ui.tick();
  ui.switchTo("thread-b-123");
  ui.sync();
  ui.respond([event(0, 100, { total_tokens: 27000 })]);
  await pending;
  assert.equal(ui.renders.at(-1), null);
  assert.equal(ui.state.threadId, "thread-b-123");
  const other = ui.tick();
  ui.switchTo("");
  ui.sync();
  ui.respond([event(0, 100)]);
  await other;
  assert.equal(ui.node.dataset.hidden, "true");
  assert.equal(ui.state.threadId, "");
});

test("空数据及连续失败仍保留已有会话栏位，缓存有界", async () => {
  const ui = lifecycle();
  const pending = ui.tick();
  ui.respond([]);
  await pending;
  assert.notEqual(ui.node.dataset.hidden, "true");
  for (let i = 0; i < 5; i++) {
    const failed = ui.tick();
    ui.fail();
    await failed;
  }
  assert.equal(ui.state.failures, 5);
  assert.notEqual(ui.node.dataset.hidden, "true", "桥接不可用仍保留栏位");
  for (let i = 0; i < 40; i++) ui.remember(`thread-${i}`, [event(0, i)]);
  assert.equal(ui.state.cache.size, 32);
  assert.equal(ui.state.cache.has("thread-0"), false);
});

test("TPS 按会话隔离，并在请求日志失败或暂时为空时保留最近有效值", async () => {
  const ui = lifecycle();
  const request = (threadId: string, outputTokens: number) => ({
    threadId,
    success: true,
    firstTokenMs: 1000,
    durationMs: 3000,
    usage: { outputTokens },
  });

  ui.setRequestLog({ status: "ok", entries: [request("thread-a-123", 400)] });
  const threadA = ui.tick();
  ui.respond([event(0, 500, { total_tokens: 27000 })]);
  await threadA;
  assert.equal(ui.renders.at(-1).decodeSpeed, 200);

  // 轮次完成时 request-log 可能还没落盘；空结果和失败都不能把上一拍的有效 TPS 抹掉。
  ui.setRequestLog({ status: "ok", entries: [] });
  const completedEmpty = ui.tick();
  ui.respond([event(5, 700, { total_tokens: 27500 })]);
  await completedEmpty;
  assert.equal(ui.renders.at(-1).decodeSpeed, 200);

  ui.setRequestLog(new Error("temporary request-log failure"));
  const completedFailed = ui.tick();
  ui.respond([event(10, 900, { total_tokens: 28000 })]);
  await completedFailed;
  assert.equal(ui.renders.at(-1).decodeSpeed, 200);

  // 新请求落盘后必须替换旧样本，不能把保留值永久冻住。
  ui.setRequestLog({ status: "ok", entries: [request("thread-a-123", 800)] });
  const refreshed = ui.tick();
  ui.respond([event(15, 1300, { total_tokens: 28500 })]);
  await refreshed;
  assert.equal(ui.renders.at(-1).decodeSpeed, 400);

  ui.switchTo("thread-b-123");
  ui.sync();
  assert.equal(ui.renders.at(-1), null, "新会话不能继承线程 A 的 TPS");
  ui.setRequestLog({ status: "ok", entries: [request("thread-b-123", 100)] });
  const threadB = ui.tick();
  ui.respond([event(0, 300, { total_tokens: 12000 })]);
  await threadB;
  assert.equal(ui.renders.at(-1).decodeSpeed, 50);

  ui.switchTo("thread-a-123");
  ui.sync();
  assert.equal(ui.renders.at(-1).decodeSpeed, 400, "切回线程 A 恢复它自己的 TPS");
});

test("宿主没有数据或记录缺字段时照样显示，只各记一次诊断（#2753）", async () => {
  const ui = lifecycle();
  for (let i = 0; i < 2; i++) {
    const pending = ui.tick();
    ui.respondStatus("not_found", "Thread not found in local storage");
    await pending;
  }
  assert.notEqual(ui.node.dataset.hidden, "true", "没数据也保留占位栏位");
  assert.deepEqual(ui.diagnostics.map((item: { event: string }) => item.event), ["usage_statusline_data_unavailable"]);
  assert.equal(ui.diagnostics[0].detail.status, "not_found");

  // 旧版 Codex 的 rollout 没有窗口与轮 id：上下文占用显示 --，并记下缺了什么。
  const partial = ui.tick();
  ui.respond([event(0, 100, { context_window: undefined, turn_id: undefined })]);
  await partial;
  assert.equal(ui.renders.at(-1).context, null);
  const gap = ui.diagnostics.find((item: { event: string }) => item.event === "usage_statusline_data_partial");
  assert.deepEqual(gap?.detail.missing, ["context_window", "turn_id"]);
});

/**
 * 极简 DOM 桩：按选择器原文查表。分片里的选择器是常量，查表比引一个 DOM 实现更直接，
 * 选择器改了这里会立刻失配报错。
 */
function fakeElement(options: { editor?: boolean; form?: unknown; root?: unknown; visible?: boolean } = {}) {
  return {
    visible: options.visible !== false,
    querySelector: (selector: string) => (selector.includes("ProseMirror") && options.editor ? {} : null),
    closest: (selector: string) => {
      if (selector === "form") return options.form || null;
      if (selector === "[data-codex-composer-root]") return options.root || null;
      return null;
    },
  };
}

function composerSandbox(table: Record<string, unknown[]>) {
  const source = [
    ...["codexPlusUsageState", "codexPlusUsageCardSelector", "codexPlusUsageLegacyCardSelector",
      "codexPlusUsageEditorSelector", "codexPlusUsageComposerCard"].map(declaration),
    "return { state: codexPlusUsageState, find: codexPlusUsageComposerCard };",
  ].join("\n");
  // 逗号分隔的选择器按各部分合并，和浏览器一致（否则组合选择器永远命中不到，测不出误判）。
  const all = (selector: string) => table[selector] || selector.split(/,\s*/).flatMap((part) => table[part] || []);
  const documentStub = {
    querySelectorAll: all,
    querySelector: (selector: string) => all(selector)[0] || null,
  };
  return new Function("document", "codexPlusUsageVisible", source)(
    documentStub, (element: { visible?: boolean }) => element?.visible !== false,
  );
}

test("旧版 Codex 没有 data-composer-surface-variant 时退回旧类名与输入框所在 form（#2753）", () => {
  const modern = fakeElement({ editor: true });
  assert.deepEqual(
    composerSandbox({ "[data-composer-surface-variant]": [modern] }).find(),
    { card: modern, source: "surface-variant" },
  );

  const decorative = fakeElement();
  const chrome = fakeElement({ editor: true });
  assert.deepEqual(
    composerSandbox({ '.composer-surface-chrome, [class*="_ComposerLayoutRoot_"]': [decorative, chrome] }).find(),
    { card: chrome, source: "legacy-chrome" },
    "旧类名必须真的包着输入框",
  );

  const form = fakeElement();
  const editor = fakeElement({ form });
  assert.deepEqual(
    composerSandbox({ '.ProseMirror[contenteditable="true"]': [editor] }).find(),
    { card: form, source: "editor-form" },
  );

  // 新版 Codex 停在没有输入卡片的页面：不能退回旧版兜底，把别处的 form 当输入框。
  const modernPage = composerSandbox({
    "[data-composer-surface-variant]": [fakeElement({ visible: false })],
    '.ProseMirror[contenteditable="true"]': [editor],
  });
  assert.equal(modernPage.find(), null);
  assert.equal(modernPage.state.modernDom, true);
  assert.equal(composerSandbox({}).find(), null);
});

test("旧版 Codex 已有 composer 根标记、还没有新版卡片标记时仍走旧版兜底（#2753 Intel Mac 日志）", () => {
  // 日志：surfaceVariant=0、composerRoot=1、legacyChrome=1、editors=1。
  const root = fakeElement({ editor: true });
  const chrome = fakeElement({ editor: true, root });
  const page = composerSandbox({
    "[data-codex-composer-root]": [root],
    '.composer-surface-chrome, [class*="_ComposerLayoutRoot_"]': [chrome],
  });
  assert.deepEqual(page.find(), { card: chrome, source: "legacy-chrome" });
  assert.equal(page.state.modernDom, false, "只有根标记不算新版");

  // 没有旧类名时挂在包着输入框的根节点上。
  assert.deepEqual(composerSandbox({ "[data-codex-composer-root]": [root] }).find(), { card: root, source: "composer-root" });
  // 根节点没包输入框（例如装饰容器）不算。
  assert.equal(composerSandbox({ "[data-codex-composer-root]": [fakeElement()] }).find(), null);
});

test("旧版 Codex 的 composer 没有根标记与会话标识时，会话退回侧边栏当前行 + 地址栏（#2753）", () => {
  const legacyCard = fakeElement();
  const uuid = "019a1352-f8a9-71f2-9ae4-f2de48a74d8d";
  const withRef = (id: string) => sandbox(Date.now(), { querySelector: () => null }, () => ({ session_id: id }));

  assert.deepEqual(
    withRef(`local:${uuid}`).codexPlusUsageResolveThread(legacyCard),
    { id: uuid, source: "legacy", reason: "", placement: "" },
  );
  assert.equal(withRef("").codexPlusUsageResolveThread(legacyCard).reason, "no-thread-id");
  assert.equal(withRef("local:client-new-thread:dac7b41a").codexPlusUsageThreadId(legacyCard), "");
  // 拿不到 Codex++ 认的当前会话：按缺失处理，不能抛错。
  assert.equal(sandbox(Date.now()).codexPlusUsageResolveThread(legacyCard).reason, "no-thread-id");

  const rooted = (placement: string) => fakeElement({
    root: { getAttribute: () => placement, querySelector: () => null },
  });
  // 新版 thread 里两处标识都缺时也能用兜底；首页与其它 placement 仍然拒绝。
  assert.equal(withRef(uuid).codexPlusUsageThreadId(rooted("thread")), uuid);
  assert.equal(withRef(uuid).codexPlusUsageResolveThread(rooted("home")).reason, "home");
  assert.equal(withRef(uuid).codexPlusUsageResolveThread(rooted("side-chat")).reason, "other-placement");
});

function reportSandbox(table: Record<string, unknown[]> = {}) {
  const sent: Array<{ event: string; detail: any }> = [];
  const source = [
    ...["codexPlusUsageState", "codexPlusUsageCardSelector", "codexPlusUsageDiagnosticLimit",
      "codexPlusUsageDiagnoseOnce", "codexPlusUsageDomProbe", "codexPlusUsageVisibleEditor",
      "codexPlusUsageReportPlacement", "codexPlusUsageHost", "codexPlusUsageLegacyThreadId"].map(declaration),
    "codexPlusUsageHost.diagnose = hostDiagnose;",
    "return { report: codexPlusUsageReportPlacement };",
  ].join("\n");
  const documentStub = { querySelectorAll: (selector: string) => table[selector] || [] };
  const runtime = new Function("document", "codexPlusUsageVisible", "hostDiagnose", source)(
    documentStub, () => true, (event: string, detail: any) => sent.push({ event, detail }),
  );
  return { ...runtime, sent };
}

test("挂载结果写进诊断：旧版兜底与挂不上各记一次，首页和草稿不记（#2753）", () => {
  const ui = reportSandbox({
    ".composer-surface-chrome": [{}],
    '.ProseMirror[contenteditable="true"]': [{ closest: () => null }],
  });
  const card = { card: {}, source: "legacy-chrome" };
  ui.report(card, { id: "019a1352-f8a9", source: "legacy", reason: "", placement: "" });
  ui.report(card, { id: "019a1352-f8a9", source: "legacy", reason: "", placement: "" });
  ui.report({ card: {}, source: "surface-variant" }, { id: "x", source: "composer", reason: "", placement: "thread" });
  ui.report(card, { id: "", source: "", reason: "home", placement: "home" });
  ui.report(card, { id: "", source: "", reason: "draft", placement: "home" });
  ui.report(card, { id: "", source: "", reason: "no-thread-id", placement: "" });
  ui.report(null, { id: "", source: "", reason: "no-card", placement: "" });

  assert.deepEqual(ui.sent.map((item: { event: string }) => item.event), [
    "usage_statusline_fallback_mount",
    "usage_statusline_mount_missing",
    "usage_statusline_mount_missing",
  ]);
  assert.deepEqual(
    { card: ui.sent[0].detail.card, thread: ui.sent[0].detail.thread },
    { card: "legacy-chrome", thread: "legacy" },
  );
  assert.equal(ui.sent[1].detail.reason, "no-thread-id");
  assert.equal(ui.sent[2].detail.reason, "no-composer-card");
  // DOM 快照只有计数与布尔值，不带会话 id。
  assert.equal(ui.sent[0].detail.dom.legacyChrome, 1);
  assert.equal(ui.sent[0].detail.dom.surfaceVariant, 0);
  assert.ok(Object.values(ui.sent[0].detail.dom).every((value) => typeof value !== "string"));

  // 没有输入框的页面（设置页等）找不到卡片不算异常。
  const empty = reportSandbox();
  empty.report(null, { id: "", source: "", reason: "no-card", placement: "" });
  assert.equal(empty.sent.length, 0);
});

test("侧栏虚拟滚动不会反复量输入框，切换时每帧合并，卸载取消待办", () => {
  let changed: (records: unknown[]) => void;
  const frames = new Map<number, () => void>();
  let placements = 0;
  class Observer {
    constructor(callback: typeof changed) { changed = callback; }
    observe() {}
    disconnect() {}
  }
  const win = {
    requestAnimationFrame(callback: () => void) { frames.set(1, callback); return 1; },
    cancelAnimationFrame(id: number) { frames.delete(id); },
  };
  const stop = new Function("MutationObserver", "window", "document", "onPlacement", [
    shardSource,
    "codexPlusUsageState.running = true; codexPlusUsageSyncPlacement = onPlacement;",
    "codexPlusUsageObserve(); return stopCodexPlusUsageStatusLine;",
  ].join("\n"))(Observer, win, { body: {}, querySelectorAll: () => [], getElementById: () => null }, () => { placements++; });
  const id = "data-app-action-sidebar-thread-id";
  const attr = (attributeName: string, selected = false) => changed([{
    type: "attributes", attributeName, target: { matches: () => selected, closest: () => null },
  }]);
  for (let i = 0; i < 90; i++) attr(id);
  assert.equal(placements, 0);
  assert.equal(frames.size, 0);
  attr(id, true);
  assert.equal(frames.size, 1);
  for (const key of ["data-composer-placement", "data-app-action-sidebar-thread-active", "aria-current"]) attr(key);
  const run = frames.get(1)!;
  frames.clear();
  run();
  assert.equal(placements, 1);
  attr("data-app-action-sidebar-thread-selected");
  assert.equal(frames.size, 1);
  stop();
  assert.equal(frames.size, 0);
});

test("长会话从最后一条可见有效消息取 id，找到后不再量历史消息", () => {
  let measures = 0;
  const row = (id: string, visible = true) => ({
    getAttribute: () => id,
    getBoundingClientRect: () => { measures++; return { width: 10, height: visible ? 10 : 0 }; },
  });
  const nodes = [row("skip-this-row"), row("active-thread"), row("short"), row("hidden-row", false)];
  const resolve = new Function("document", [
    declaration("codexPlusUsageVisible"), declaration("codexPlusUsageValidThreadId"),
    declaration("codexPlusUsageVisibleConversationId"), "return codexPlusUsageVisibleConversationId;",
  ].join("\n"))({ querySelectorAll: () => nodes });
  assert.equal(resolve(), "active-thread");
  assert.equal(measures, 3);
});
