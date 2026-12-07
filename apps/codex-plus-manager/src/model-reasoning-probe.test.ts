import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  reasoningLevelDetail,
  reasoningStatusLabel,
  reasoningVerdictHint,
  rejectedLevels,
  verifiedLevels,
  type ReasoningLevelProbe,
  type ReasoningProbeReport,
} from "./model-reasoning-probe.ts";

function level(overrides: Partial<ReasoningLevelProbe>): ReasoningLevelProbe {
  return {
    level: "high",
    status: "effective",
    httpStatus: 200,
    totalMs: 1200,
    reasoningTokens: 96,
    sawReasoning: true,
    reasoningChars: 120,
    error: "",
    ...overrides,
  };
}

function report(overrides: Partial<ReasoningProbeReport>): ReasoningProbeReport {
  return {
    model: "glm-5.3",
    wireApi: "chat",
    levels: [],
    stopped: "",
    verdict: "inconclusive",
    totalMs: 0,
    ...overrides,
  };
}

test("推理档位验证：三档状态的展示文字", () => {
  assert.equal(reasoningStatusLabel("effective"), "生效");
  assert.equal(reasoningStatusLabel("accepted"), "接受但未生效");
  assert.equal(reasoningStatusLabel("rejected"), "拒收");
  // 后端以后加了新状态时原样显示，不要吞掉。
  assert.equal(reasoningStatusLabel("unknown"), "unknown");
});

test("推理档位验证：拒收给原因，能读到 token 就给数字", () => {
  assert.deepEqual(reasoningLevelDetail(level({ status: "rejected", error: "HTTP 400 bad effort" })), {
    text: "{0}",
    args: ["HTTP 400 bad effort"],
  });
  assert.deepEqual(
    reasoningLevelDetail(level({ status: "rejected", error: "", httpStatus: 502 })),
    { text: "上游返回 HTTP {0}", args: ["502"] },
  );
  assert.deepEqual(reasoningLevelDetail(level({ status: "rejected", error: "", httpStatus: null })), {
    text: "请求没有发出去",
    args: [],
  });
  assert.deepEqual(reasoningLevelDetail(level({ reasoningTokens: 128 })), {
    text: "思考 {0} tokens",
    args: ["128"],
  });
  assert.deepEqual(reasoningLevelDetail(level({ reasoningTokens: 0, sawReasoning: false })), {
    text: "上游没有报思考 token",
    args: [],
  });
  // 显式报 0 但确实观察到了思考文本时，优先按思考字符数展示，避免与「生效」徽章矛盾。
  assert.deepEqual(reasoningLevelDetail(level({ reasoningTokens: 0, sawReasoning: true, reasoningChars: 120 })), {
    text: "观察到思考（{0} 字符）",
    args: ["120"],
  });
  // Anthropic 没有 reasoning token 字段，靠思考增量 + 文本长度判断。
  assert.deepEqual(
    reasoningLevelDetail(level({ reasoningTokens: null, sawReasoning: true, reasoningChars: 88 })),
    { text: "观察到思考（{0} 字符）", args: ["88"] },
  );
  assert.deepEqual(
    reasoningLevelDetail(level({ reasoningTokens: null, sawReasoning: true, reasoningChars: 0 })),
    { text: "观察到思考", args: [] },
  );
  assert.deepEqual(reasoningLevelDetail(level({ reasoningTokens: null, sawReasoning: false })), {
    text: "没有观察到思考",
    args: [],
  });
});

test("推理档位验证：收敛只留没被拒的档位", () => {
  const result = report({
    levels: [
      level({ level: "low" }),
      level({ level: "high", status: "accepted", sawReasoning: false, reasoningTokens: 0 }),
      level({ level: "max", status: "rejected", error: "HTTP 400" }),
    ],
  });
  assert.deepEqual(verifiedLevels(result), ["low", "high"]);
  assert.deepEqual(rejectedLevels(result), ["max"]);
  // 顺序按原样保留，便于写回时和勾选顺序一致。
  assert.deepEqual(
    verifiedLevels(report({ levels: [level({ level: "max" }), level({ level: "low" })] })),
    ["max", "low"],
  );
});

test("推理档位验证：只在能下判断时给结论", () => {
  assert.deepEqual(reasoningVerdictHint(report({ verdict: "uniform" })), {
    text: "各档位的思考信号一致，上游可能忽略了档位差异；建议对照官方文档确认。",
    args: [],
  });
  assert.deepEqual(reasoningVerdictHint(report({ verdict: "differentiated" })), {
    text: "各档位的思考信号不同，说明上游确实区分了这些档位。",
    args: [],
  });
  assert.equal(reasoningVerdictHint(report({ verdict: "inconclusive" })), null);
});

test("推理档位验证：接在思考等级弹窗里，且保留「会花 token」的提示与二次确认", () => {
  const read = (file: string) => readFileSync(new URL(file, import.meta.url), "utf8");
  const dialog = read("./ProviderReasoningDialog.tsx");
  assert.match(dialog, /import \{ ModelReasoningVerify \} from "\.\/ModelReasoningVerify"/);
  assert.match(dialog, /<ModelReasoningVerify/);
  const panel = read("./ModelReasoningVerify.tsx");
  // 手动触发 + 事先说明会产生 token 消耗。
  assert.match(panel, /probe_gateway_model_reasoning_levels/);
  assert.match(panel, /可能产生少量 Token 消耗/);
  // 收敛档位必须二次确认，中止用独立的取消命令，运行中要给「取消验证」。
  assert.match(panel, /appConfirm/);
  assert.match(panel, /cancel_gateway_model_reasoning_probe/);
  assert.match(panel, /取消验证/);
  // 新文案都得进英文词典，否则英文模式下整块是中文。
  const dictionary = read("./i18n-en.ts");
  for (const key of [
    "验证档位",
    "取消验证",
    "按结果收敛档位",
    "观察到思考（{0} 字符）",
    "将向上游依次发送 {0} 条最小测试请求（每个档位一条），可能产生少量 Token 消耗；不计入路由、限速与统计。",
    "验证已取消。",
    "没有可验证的档位。",
  ]) {
    assert.ok(dictionary.includes(JSON.stringify(key)), `英文词典缺少：${key}`);
  }
});
