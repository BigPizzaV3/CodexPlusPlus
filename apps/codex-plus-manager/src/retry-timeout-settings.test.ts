import assert from "node:assert/strict";
import { test } from "node:test";
import * as EN from "./i18n-en.ts";
import { translatePlain } from "./i18n.ts";
import { normalizeRetryTimeoutSettings } from "./retry-timeout-settings.ts";

test("retry and upstream timeout settings use their documented defaults", () => {
  assert.deepEqual(normalizeRetryTimeoutSettings({}), {
    protocolProxyAutoRetryMaxAttempts: 5,
    protocolProxyAutoRetryIntervalSeconds: 2,
    protocolProxyAutoRetryTotalWaitSeconds: 120,
    upstreamConnectTimeoutSecs: 5,
    upstreamStreamIdleTimeoutSecs: 300,
  });
});

test("retry wait budget is bounded to 1..3600 seconds", () => {
  assert.equal(
    normalizeRetryTimeoutSettings({ protocolProxyAutoRetryTotalWaitSeconds: 0 }).protocolProxyAutoRetryTotalWaitSeconds,
    1,
  );
  assert.equal(
    normalizeRetryTimeoutSettings({ protocolProxyAutoRetryTotalWaitSeconds: 9000 }).protocolProxyAutoRetryTotalWaitSeconds,
    3600,
  );
  assert.equal(
    normalizeRetryTimeoutSettings({ protocolProxyAutoRetryTotalWaitSeconds: Number.NaN }).protocolProxyAutoRetryTotalWaitSeconds,
    120,
  );
});

test("retry count preserves zero as unlimited and clamps finite values", () => {
  assert.equal(normalizeRetryTimeoutSettings({ protocolProxyAutoRetryMaxAttempts: 0 }).protocolProxyAutoRetryMaxAttempts, 0);
  assert.equal(normalizeRetryTimeoutSettings({ protocolProxyAutoRetryMaxAttempts: -1 }).protocolProxyAutoRetryMaxAttempts, 0);
  assert.equal(normalizeRetryTimeoutSettings({ protocolProxyAutoRetryMaxAttempts: 999 }).protocolProxyAutoRetryMaxAttempts, 20);
  assert.equal(normalizeRetryTimeoutSettings({ protocolProxyAutoRetryMaxAttempts: Number.NaN }).protocolProxyAutoRetryMaxAttempts, 5);
});

test("connect timeout allows zero while stream idle timeout remains within 30..3600 seconds", () => {
  assert.equal(normalizeRetryTimeoutSettings({ upstreamConnectTimeoutSecs: 0 }).upstreamConnectTimeoutSecs, 0);
  assert.equal(normalizeRetryTimeoutSettings({ upstreamConnectTimeoutSecs: 999 }).upstreamConnectTimeoutSecs, 300);
  assert.equal(normalizeRetryTimeoutSettings({ upstreamStreamIdleTimeoutSecs: 0 }).upstreamStreamIdleTimeoutSecs, 30);
  assert.equal(normalizeRetryTimeoutSettings({ upstreamStreamIdleTimeoutSecs: 9999 }).upstreamStreamIdleTimeoutSecs, 3600);
  assert.equal(normalizeRetryTimeoutSettings({ upstreamStreamIdleTimeoutSecs: Infinity }).upstreamStreamIdleTimeoutSecs, 300);
});

test("disabled connect-timeout hint uses its exact English dictionary key", () => {
  const message = "协议代理和网关的模型请求 TCP/TLS 建连不设单独时限；等待上游响应头仍受上方设置约束。";
  assert.equal(
    translatePlain(EN, message),
    "No separate TCP/TLS connect deadline is set for protocol proxy and gateway model requests; waiting for upstream response headers is still governed by the setting above.",
  );
});

test("retry wait budget summaries have English interpolation entries", () => {
  assert.equal(translatePlain(EN, "累计退避等待上限"), "Cumulative backoff wait limit");
  assert.equal(
    translatePlain(EN, "只累计重试之间的退避等待，不含每次上游请求耗时；达到上限后把错误交给 Agent。范围 1～3600 秒。"),
    "Counts only the backoff between retries, not the time spent on each upstream request. When reached, the error is returned to the agent. Range: 1–3600 seconds.",
  );
  assert.equal(EN.EN_TEMPLATE["累计等待上限 {0} 秒"], "Cumulative wait cap: {0}s");
  assert.equal(
    EN.EN_TEMPLATE["上游返回所选状态码或在流里报过载时，由 Codex++ 在本地退避后重发当前这个模型；次数用尽或累计等待达到 {0} 秒后把错误交给 Agent。"],
    "When the upstream returns a selected status code or reports overload in the stream, Codex++ backs off and retries the current model locally. The error is returned to the agent when attempts run out or cumulative wait reaches {0}s.",
  );
});
