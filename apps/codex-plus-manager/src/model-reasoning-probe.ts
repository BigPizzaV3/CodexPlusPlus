/** 推理档位验证：结果的类型与展示口径（纯函数，便于 node 测试）。
 *
 * 后端 `probe_gateway_model_reasoning_levels` 逐档发一条最小请求，回的是
 * 「档位 / 状态 / 耗时 / 思考信号」；这里只决定怎么显示、留下哪些档位，不发请求。 */

import type { ProbeHint } from "./provider-test";

/** 单档结果（与 Rust 的 `ReasoningLevelProbe` 一一对应）。 */
export type ReasoningLevelProbe = {
  level: string;
  /** `effective`（生效）/ `accepted`（接受但没观察到思考）/ `rejected`（拒收）。 */
  status: string;
  /** 上游的 HTTP 状态码；请求没发出去时为空。 */
  httpStatus: number | null;
  totalMs: number;
  /** 上游报的思考 token 数；协议里没有这个字段（Anthropic）时为空。 */
  reasoningTokens: number | null;
  /** 流里出现过思考增量。 */
  sawReasoning: boolean;
  /** 观察到的思考文本长度（字符）；没有 token 计数时用它判断档位差别。 */
  reasoningChars: number;
  error: string;
};

/** 一轮验证的结果（与 Rust 的 `ReasoningProbeReport` 一一对应）。 */
export type ReasoningProbeReport = {
  /** 实际发给上游的模型名。 */
  model: string;
  /** 实际和上游说的协议：responses / chat / anthropic。 */
  wireApi: string;
  levels: ReasoningLevelProbe[];
  /** 熔断原因；空串表示所有档位都探完了。 */
  stopped: string;
  /** differentiated / uniform / inconclusive。 */
  verdict: string;
  totalMs: number;
};

/** 状态的展示文字。 */
export function reasoningStatusLabel(status: string): string {
  switch (status) {
    case "effective":
      return "生效";
    case "accepted":
      return "接受但未生效";
    case "rejected":
      return "拒收";
    default:
      return status;
  }
}

/** 一档的说明：失败给原因，成功给「思考信号」的证据。 */
export function reasoningLevelDetail(probe: ReasoningLevelProbe): ProbeHint {
  if (probe.status === "rejected") {
    if (probe.error) return { text: "{0}", args: [probe.error] };
    return probe.httpStatus === null
      ? { text: "请求没有发出去", args: [] }
      : { text: "上游返回 HTTP {0}", args: [String(probe.httpStatus)] };
  }
  if (probe.reasoningTokens !== null && probe.reasoningTokens > 0) {
    return { text: "思考 {0} tokens", args: [String(probe.reasoningTokens)] };
  }
  if (probe.sawReasoning) {
    // 没有有效 token 计数的上游（Anthropic 或显式报 0 但实际有思考内容）给思考文本长度。
    return probe.reasoningChars > 0
      ? { text: "观察到思考（{0} 字符）", args: [String(probe.reasoningChars)] }
      : { text: "观察到思考", args: [] };
  }
  return probe.reasoningTokens !== null
    ? { text: "上游没有报思考 token", args: [] }
    : { text: "没有观察到思考", args: [] };
}

/** 验证后能保留的档位：拒收的去掉，其余保持原有顺序。 */
export function verifiedLevels(report: ReasoningProbeReport): string[] {
  return report.levels
    .filter((probe) => probe.status !== "rejected")
    .map((probe) => probe.level);
}

/** 被拒收的档位（收敛时会被移除）。 */
export function rejectedLevels(report: ReasoningProbeReport): string[] {
  return report.levels
    .filter((probe) => probe.status === "rejected")
    .map((probe) => probe.level);
}

/** 结论提示：只在能下判断时给一句，其余返回 null（不硬下结论）。 */
export function reasoningVerdictHint(report: ReasoningProbeReport): ProbeHint | null {
  if (report.verdict === "uniform") {
    return {
      text: "各档位的思考信号一致，上游可能忽略了档位差异；建议对照官方文档确认。",
      args: [],
    };
  }
  if (report.verdict === "differentiated") {
    return { text: "各档位的思考信号不同，说明上游确实区分了这些档位。", args: [] };
  }
  return null;
}
