import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  fingerprintDecisionLabel,
  fingerprintHints,
  fingerprintVerdict,
  formatFingerprintProbability,
  formatFingerprintScore,
  formatFingerprintTokens,
  modelMatchesFingerprint,
  type FingerprintReport,
} from "./model-fingerprint.ts";

const read = (file: string) => readFileSync(new URL(file, import.meta.url), "utf8");

function makeReport(overrides: Partial<FingerprintReport> = {}): FingerprintReport {
  return {
    ok: true,
    decision: "scored",
    category: "",
    model: "gpt-5.4",
    wireApi: "responses",
    prediction: "gpt-5.4",
    predictionName: "GPT-5.4",
    familyPrediction: "gpt",
    familyPredictionName: "GPT",
    rankingScore: 1.42,
    probability: 0.873,
    probabilityStatus: "reference_calibrated",
    evidenceInsufficient: false,
    evidenceLabel: "",
    evidenceReason: "",
    sequenceModelLike: true,
    candidates: [],
    reportedModels: [],
    rounds: [],
    usedOutputs: 3,
    totalInputTokens: 310,
    totalOutputTokens: 1920,
    totalMs: 4200,
    bankBuiltAt: "2026-12-01T00:00:00Z",
    bankModelCount: 40,
    stopped: "",
    error: "",
    keyId: "key-1",
    keyName: "主 Key",
    keyTail: "9876",
    ...overrides,
  };
}

test("模型指纹：概率、得分、Token 格式化与决策文案", () => {
  assert.equal(formatFingerprintProbability(null), "—");
  assert.equal(formatFingerprintProbability(0.8734), "87.3%");
  assert.equal(formatFingerprintScore(null), "—");
  assert.equal(formatFingerprintScore(1.426), "1.43");
  assert.equal(formatFingerprintTokens(0, 0), null);
  assert.deepEqual(formatFingerprintTokens(310, 1920), { text: "输入 {0} / 输出 {1}", args: ["310", "1920"] });
  assert.equal(fingerprintDecisionLabel("scored"), "已完成打分");
  assert.equal(fingerprintDecisionLabel("partial"), "部分有效（未校准置信度）");
  assert.equal(fingerprintDecisionLabel("unscorable"), "数字样本不足");
  assert.equal(fingerprintDecisionLabel("not_model"), "疑似非模型输出");
  assert.equal(fingerprintDecisionLabel("failed"), "测试失败");
});

test("模型指纹：模型名宽松匹配与判定提示", () => {
  assert.equal(modelMatchesFingerprint("openai/gpt-5.4", "gpt-5.4", "GPT-5.4", "gpt", "GPT"), true);
  assert.equal(modelMatchesFingerprint("claude-sonnet-4-6", "deepseek-v3", "DeepSeek V3", "deepseek", "DeepSeek"), false);

  const ok = fingerprintVerdict(makeReport());
  assert.equal(ok.tone, "ok");
  assert.match(ok.summary.text, /大致一致/);

  const mismatch = fingerprintVerdict(makeReport({
    model: "claude-sonnet-4-6",
    prediction: "deepseek-v3",
    predictionName: "DeepSeek V3",
    familyPrediction: "deepseek",
    familyPredictionName: "DeepSeek",
  }));
  assert.equal(mismatch.tone, "warn");
  assert.match(mismatch.summary.text, /存在差异/);

  const notModel = fingerprintVerdict(makeReport({ decision: "not_model" }));
  assert.equal(notModel.tone, "warn");
  assert.match(notModel.summary.text, /伪随机特征/);

  const authHints = fingerprintHints(makeReport({ ok: false, decision: "failed", category: "auth" }));
  assert.ok(authHints.some((item) => item.text.includes("Key 无效")));
});

test("模型指纹：Tauri 命令已注册、样式带 .gw-portal 前缀、全部新文案有英文翻译", () => {
  const lib = read("../src-tauri/src/lib.rs");
  for (const cmd of [
    "fingerprint_commands::get_fingerprint_bank_status,",
    "fingerprint_commands::refresh_fingerprint_bank,",
    "fingerprint_commands::run_gateway_model_fingerprint,",
    "fingerprint_commands::cancel_gateway_model_fingerprint,",
  ]) {
    assert.ok(lib.includes(cmd), `missing command registration: ${cmd}`);
  }

  const css = read("./ProviderFormDialog.css");
  for (const selector of ["pfp-modal", "pfp-bank-bar", "pfp-candidates", "pfp-rounds"]) {
    assert.match(css, new RegExp(`\\.gw-portal \\.${selector} \\{`), selector);
    assert.doesNotMatch(css, new RegExp(`^\\.${selector}\\b`, "m"), `${selector} 必须带 .gw-portal 前缀`);
  }

  const dictionary = read("./i18n-en.ts");
  const zhTwDictionary = read("./i18n-zh-tw.ts");
  const sources = [read("./model-fingerprint.ts"), read("./ProviderFingerprintDialog.tsx")].join("\n");
  const keys = new Set<string>();
  for (const match of sources.matchAll(/\b(?:t|tf|hint)\("((?:[^"\\]|\\.)+)"/g)) keys.add(match[1]);
  // 额外检查下拉项字面量与后端状态文案
  for (const literal of [
    "3 轮完整（约 2,500 tokens，含置信度）",
    "1 轮快速（约 800 tokens，仅排名）",
    "默认（不指定）",
    "关闭（none）",
    "极低（minimal）",
    "低（low）",
    "中（medium）",
    "高（high）",
    "已完成打分",
    "部分有效（未校准置信度）",
    "数字样本不足",
    "疑似非模型输出",
    "已读取指纹参考库状态。",
    "指纹参考库已更新。",
    "指纹测试完成。",
    "指纹测试未完成。",
    "指纹测试已取消。",
    "没有进行中的指纹测试。",
  ]) {
    keys.add(literal);
  }
  const missing = [...keys].filter((key) => /[一-龥]/.test(key) && !dictionary.includes(`"${key}":`));
  assert.deepEqual(missing, []);
  const missingZhTw = [...keys].filter((key) => /[一-龥]/.test(key) && !zhTwDictionary.includes(`"${key}":`));
  assert.deepEqual(missingZhTw, []);
});
