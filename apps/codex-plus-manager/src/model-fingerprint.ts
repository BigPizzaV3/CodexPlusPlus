/** 共享供应商的「模型数字指纹测试」：后端结果类型、判定解读、耗时与 Token 格式化。
 *
 * 后端只回脱敏后的 Key 标识、名称与末 4 位，Key 原文与账号令牌不进界面。
 * 这里不直接翻译（便于 node 测试）：提示以「中文原文 + 参数」返回，界面用 `t` / `tf` 显示。 */
import { probeHints, type ProbeHint } from "./provider-test.ts";

export type FingerprintBankStatus = {
  ready: boolean;
  builtAt: string;
  modelCount: number;
  detectorSha256: string;
  updatedAtMs: number | null;
  source: string;
};

export type FingerprintCandidate = {
  model: string;
  displayName: string;
  family: string;
  familyName: string;
  score: number;
  probability: number | null;
};

export type FingerprintRoundResult = {
  index: number;
  expectedCount: number;
  parsedNumbers: number;
  minimumNumbers: number;
  accepted: boolean;
  outOfRangeCount: number;
  httpStatus: number | null;
  firstTokenMs: number | null;
  totalMs: number;
  inputTokens: number | null;
  outputTokens: number | null;
  completed: boolean;
  error: string;
};

export type FingerprintReport = {
  ok: boolean;
  decision: "scored" | "partial" | "unscorable" | "not_model" | "failed" | string;
  category: string;
  model: string;
  wireApi: string;
  prediction: string;
  predictionName: string;
  familyPrediction: string;
  familyPredictionName: string;
  rankingScore: number | null;
  probability: number | null;
  probabilityStatus: "reference_calibrated" | "unavailable" | string;
  evidenceInsufficient: boolean;
  evidenceLabel: string;
  evidenceReason: string;
  sequenceModelLike: boolean | null;
  candidates: FingerprintCandidate[];
  reportedModels: { source: string; model: string }[];
  rounds: FingerprintRoundResult[];
  usedOutputs: number;
  totalInputTokens: number;
  totalOutputTokens: number;
  totalMs: number;
  bankBuiltAt: string;
  bankModelCount: number;
  stopped: string;
  error: string;
  keyId: string;
  keyName: string;
  keyTail: string;
};

export type FingerprintVerdict = {
  tone: "ok" | "warn" | "error" | "neutral";
  summary: ProbeHint;
  detail?: ProbeHint;
};

const hint = (text: string, args: string[] = []): ProbeHint => ({ text, args });

export function formatFingerprintProbability(probability: number | null | undefined): string {
  if (probability === null || probability === undefined || !Number.isFinite(probability)) return "—";
  const pct = Math.max(0, Math.min(100, probability * 100));
  return `${pct.toFixed(1)}%`;
}

export function formatFingerprintScore(score: number | null | undefined): string {
  if (score === null || score === undefined || !Number.isFinite(score)) return "—";
  return score.toFixed(2);
}

export function formatFingerprintTokens(input: number, output: number): ProbeHint | null {
  const safeIn = Number.isFinite(input) && input > 0 ? Math.round(input) : 0;
  const safeOut = Number.isFinite(output) && output > 0 ? Math.round(output) : 0;
  if (!safeIn && !safeOut) return null;
  return hint("输入 {0} / 输出 {1}", [String(safeIn), String(safeOut)]);
}

export function fingerprintDecisionLabel(decision: string): string {
  switch (decision) {
    case "scored":
      return "已完成打分";
    case "partial":
      return "部分有效（未校准置信度）";
    case "unscorable":
      return "数字样本不足";
    case "not_model":
      return "疑似非模型输出";
    default:
      return "测试失败";
  }
}

/** 规范化模型名以便做宽松比对：去厂商前缀（openai/、anthropic/ 等）与常见分隔符。 */
function normalizeModelToken(name: string): string {
  const trimmed = name.trim().toLowerCase();
  const withoutVendor = trimmed.includes("/") ? trimmed.slice(trimmed.lastIndexOf("/") + 1) : trimmed;
  return withoutVendor.replace(/[^a-z0-9]+/g, "");
}

/** 宽松判断请求的模型名与指纹预测（模型 ID / 展示名 / 家族）是否处于同一模型系。 */
export function modelMatchesFingerprint(
  requestedModel: string,
  prediction: string,
  predictionName: string,
  familyPrediction: string,
  familyPredictionName: string,
): boolean {
  const req = normalizeModelToken(requestedModel);
  if (!req) return false;
  const targets = [prediction, predictionName, familyPrediction, familyPredictionName]
    .map(normalizeModelToken)
    .filter(Boolean);
  for (const target of targets) {
    if (req === target || req.includes(target) || target.includes(req)) {
      return true;
    }
  }
  return false;
}

/** 给出面向用户的指纹结果解读（始终标注「仅供参考」的证据边界）。 */
export function fingerprintVerdict(report: FingerprintReport): FingerprintVerdict {
  if (!report.ok && report.decision === "failed") {
    return {
      tone: "error",
      summary: hint("未能完成数字指纹探测，请检查下方错误与排查提示。"),
    };
  }
  if (report.decision === "not_model") {
    return {
      tone: "warn",
      summary: hint("回复数字序列呈规则化或伪随机特征，不像真实语言模型直接生成。"),
      detail: hint("可能被脚本、规则拦截器或外部工具改写，建议复测并核对上游返回。"),
    };
  }
  if (report.decision === "unscorable" || !report.prediction) {
    return {
      tone: "warn",
      summary: hint("有效整数样本不足，无法生成可靠的指纹排名。"),
      detail: hint("每轮需要至少 55%（且不少于 80 个）1–355 整数；可尝试 3 轮完整模式或降低思考档位后重试。"),
    };
  }

  const label = report.predictionName || report.prediction;
  const familyLabel = report.familyPredictionName || report.familyPrediction;
  const matched = modelMatchesFingerprint(
    report.model,
    report.prediction,
    report.predictionName,
    report.familyPrediction,
    report.familyPredictionName,
  );

  const partialDetail = report.decision === "partial" || report.evidenceInsufficient
    ? hint("当前有效轮次不足 3 轮或样本证据偏弱，建议跑满 3 轮后结合多轮结果综合判断。")
    : undefined;

  if (matched) {
    return {
      tone: "ok",
      summary: hint("指纹最接近「{0}」，与请求模型大致一致（仅在参考库范围内排名，仅供参考）。", [label]),
      detail: partialDetail,
    };
  }

  return {
    tone: "warn",
    summary: familyLabel
      ? hint("指纹最接近「{0}」（家族：{1}），与请求的「{2}」存在差异。", [label, familyLabel, report.model])
      : hint("指纹最接近「{0}」，与请求的「{1}」存在差异。", [label, report.model]),
    detail: partialDetail ?? hint("若请求的模型尚未收录在当前参考库中，其他模型也会排第一；建议多测几轮并结合上游报告模型核对。"),
  };
}

/** 失败或熔断时的排查提示（复用共享供应商测试的分类文案）。 */
export function fingerprintHints(report: FingerprintReport, account = false): ProbeHint[] {
  if (report.ok && !report.stopped) return [];
  const hints: ProbeHint[] = [];
  if (report.category) {
    hints.push(
      ...probeHints(
        {
          ok: false,
          category: report.category,
          httpStatus: report.rounds.find((item) => item.httpStatus !== null)?.httpStatus ?? null,
          model: report.model,
          wireApi: report.wireApi,
          firstTokenMs: null,
          totalMs: report.totalMs,
          reply: "",
          replyTruncated: false,
          error: report.error,
          keyId: report.keyId,
          keyName: report.keyName,
          keyTail: report.keyTail,
        },
        account,
      ),
    );
  }
  if (report.stopped && !hints.length) {
    hints.push(hint("探测提前中止：{0}", [report.stopped]));
  }
  return hints;
}
