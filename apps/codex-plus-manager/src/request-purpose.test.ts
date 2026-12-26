import assert from "node:assert/strict";
import test from "node:test";
import { formatByteSize, isPayloadTooLarge, requestDiagnostic, requestDispatch, requestErrorSummary, requestPayloadFacts, requestPurpose } from "./request-purpose.ts";

test("记忆和起名按明确标识显示，普通模型保留未知用途", () => {
  assert.equal(requestPurpose({ model: "gpt-6-luna" }), null);
  assert.equal(requestPurpose({ model: "m", purpose: "memoryExtract" }), "记忆提取");
  assert.equal(requestPurpose({ model: "m", purpose: "memoryConsolidation" }), "记忆整合");
  assert.equal(requestPurpose({ model: "m", purpose: "threadTitle" }), "自动起名");
  assert.equal(requestPurpose({ model: "gpt-6-terra", purpose: "title" }), "自动起名");
  assert.equal(requestPurpose({ model: "cpx-memory/extract" }), "记忆提取");
  assert.equal(requestPurpose({ model: "x", purpose: "memory_consolidation" }), "记忆整合");
});

test("只将有本地拒绝证据的请求标为未发送", () => {
  const base = { statusCode: 400, attempts: 0, relayId: "", relayName: "", upstreamModel: "" };
  assert.equal(requestDispatch(base), "未知");
  assert.equal(requestDispatch({ ...base, locallyRejected: true }), "本地拒绝，未发送");
  assert.equal(requestDispatch({ ...base, state: "running" }), "进行中");
  assert.equal(requestDispatch({ ...base, attempts: 1, relayId: "b" }), "已尝试上游");
  assert.equal(requestDispatch({ ...base, upstreamStartedAtMs: 1 }), "已尝试上游");
});


test("429 以路由证据判别本地冷却、排队超时和上游限流，不用候选名猜", () => {
  const entry = { statusCode: 429, attempts: 0, relayId: "a", relayName: "candidate", upstreamModel: "m" };
  const route = { result: "cooling" as const, steps: [], planned: [], requestedModel: "m", model: "m", finishedAtMs: 1, elapsedMs: 1 };
  assert.equal(requestDispatch({ ...entry, route }), "本地冷却，未发送");
  assert.equal(requestDispatch({ ...entry, route: { ...route, truncated: true } }), "未知");
  const step = { relayId: "a", relayName: "a", model: "m", keyId: "", elapsedMs: 40, outcome: "transport" as const };
  assert.equal(requestDispatch({ ...entry, statusCode: 502, route: { ...route, steps: [step] } }), "已尝试上游");
  const unknown = { ...route, steps: [{ ...step, outcome: "future" as typeof step.outcome, status: 429 }] };
  assert.equal(requestDispatch({ ...entry, route: unknown }), "未知");
  assert.equal(requestDispatch({ ...entry, locallyRejected: true, route: unknown }), "本地限速");
  assert.equal(requestDispatch({ ...entry, locallyRejected: true, route: { ...route, result: "failed" } }), "本地限速，未发送");
  assert.equal(requestDispatch({ ...entry, locallyRejected: true, attempts: 1 }), "尝试上游后本地限速");
  assert.equal(requestDispatch({ ...entry, attempts: 1, upstreamStartedAtMs: 10 }), "上游返回 429");
  assert.equal(requestDispatch(entry), "未知");
});

test("断流诊断只输出必要字段，不带错误原文和用户标识", () => {
  const secret = "private_user_content";
  const summary = requestDiagnostic({
    id: secret, agent: secret, threadTitle: secret, path: secret, relayId: secret, relayName: secret, model: secret,
    upstreamModel: secret, wireApi: secret, streamOutcome: `上游响应流空闲超时 ${secret}`, error: secret,
    method: "POST", statusCode: 200, stream: true, success: false, attempts: 1, autoRetries: 0,
    timestampMs: 10, startedAtMs: 1, durationMs: 9,
  });
  assert.equal(JSON.parse(summary).failure, "stream_idle_timeout");
  assert.equal(summary.includes(secret), false);
});

const OPENRESTY_413 = [
  "上游返回错误 code=413：<html>",
  "<head><title>413 Request Entity Too Large</title></head>",
  "<body>",
  "<center><h1>413 Request Entity Too Large</h1></center>",
  "<hr><center>openresty</center>",
  "</body>",
  "</html>",
].join("\r\n");

test("HTML 413 错误页提取为可读的单行摘要，不再显示裸 <html>", () => {
  const summary = requestErrorSummary(OPENRESTY_413);
  assert.equal(summary, "上游返回错误 code=413：413 Request Entity Too Large（openresty）");
  assert.ok(!summary.includes("<"));
  assert.ok(!summary.includes("\n"));
  // 没有前缀、没有 title 时回退到 h1 / 纯文本。
  assert.equal(requestErrorSummary("<!DOCTYPE html><html><body><h1>Bad Gateway</h1></body></html>"), "Bad Gateway");
  assert.equal(requestErrorSummary("<html><body>just text</body></html>"), "just text");
});

test("错误摘要对 JSON 与普通文本保持原行为", () => {
  assert.equal(requestErrorSummary('{"error":{"message":" boom "}}'), "boom");
  assert.equal(requestErrorSummary("first line\nsecond"), "first line");
});

test("音频暂不可用只匹配明确的错误码，脱敏诊断保留分类", () => {
  const diagnosis = (error: string) => JSON.parse(requestDiagnostic({
    id: "r", path: "/v1/responses", relayId: "a", relayName: "a", model: "m", upstreamModel: "m", wireApi: "responses",
    method: "POST", statusCode: 200, stream: true, success: false, attempts: 1, autoRetries: 0,
    timestampMs: 10, startedAtMs: 1, durationMs: 9, streamOutcome: "response.failed", error,
  })).failure;
  for (const error of [
    "code=audio_processing_unavailable，message=Audio processing is temporarily unavailable.",
    '{"error":{"code":"audio_processing_unavailable","message":"temporarily unavailable"}}',
  ]) {
    assert.equal(diagnosis(error), "audio_processing_unavailable");
  }
  for (const error of ["code=audio_processing_unavailable_forever", "audio input is not supported by this model", "temporarily unavailable"]) {
    assert.equal(diagnosis(error), "stream_failed");
  }
});

test("HTTP 413 诊断分类为 payload_too_large，并带上请求体字节数", () => {
  const entry = {
    statusCode: 413, success: false, stream: true, durationMs: 120, attempts: 1, autoRetries: 0,
    relayId: "r", relayName: "r", upstreamModel: "m", wireApi: "responses", error: OPENRESTY_413,
    requestBodyBytes: 13002342, inlineImageCount: 18, inlineImageBytes: 10276044, payloadShrunk: true,
  } as unknown as Parameters<typeof requestDiagnostic>[0];
  assert.equal(isPayloadTooLarge(entry), true);
  const parsed = JSON.parse(requestDiagnostic(entry));
  assert.equal(parsed.failure, "payload_too_large");
  assert.equal(parsed.status, 413);
  assert.equal(parsed.bodyBytes, 13002342);
  assert.equal(parsed.imageCount, 18);
  assert.equal(parsed.payloadShrunk, true);
  assert.ok(!requestDiagnostic(entry).includes("openresty"));
  // 旧日志没有体积字段：不输出这些键。
  const legacy = JSON.parse(requestDiagnostic({ ...entry, requestBodyBytes: undefined, inlineImageCount: undefined, inlineImageBytes: undefined, payloadShrunk: undefined } as never));
  assert.equal(legacy.failure, "payload_too_large");
  assert.ok(!("bodyBytes" in legacy));
  // 成功的 413（不会出现）与其它状态码不受影响。
  assert.equal(JSON.parse(requestDiagnostic({ ...entry, statusCode: 502 } as never)).failure, "stream_failed");
});

test("请求体与内联图片体积格式化", () => {
  assert.equal(formatByteSize(512), "512 B");
  assert.equal(formatByteSize(2048), "2.0 KiB");
  assert.equal(formatByteSize(Math.round(12.4 * 1048576)), "12.4 MiB");
  assert.deepEqual(requestPayloadFacts({ requestBodyBytes: Math.round(12.4 * 1048576), inlineImageCount: 18, inlineImageBytes: Math.round(9.8 * 1048576), payloadShrunk: true }), {
    bodySize: "12.4 MiB", imageCount: 18, imageSize: "9.8 MiB", shrunk: true,
  });
  assert.deepEqual(requestPayloadFacts({ requestBodyBytes: 1024 }), { bodySize: "1.0 KiB", imageCount: 0, imageSize: null, shrunk: false });
  assert.equal(requestPayloadFacts({}), null);
});
