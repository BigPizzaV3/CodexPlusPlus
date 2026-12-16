import assert from "node:assert/strict";
import test from "node:test";
import { requestDiagnostic, requestDispatch, requestPurpose } from "./request-purpose.ts";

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
