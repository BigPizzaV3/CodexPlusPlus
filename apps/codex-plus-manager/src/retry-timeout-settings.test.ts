import assert from "node:assert/strict";
import { test } from "node:test";
import * as EN from "./i18n-en.ts";
import { translatePlain } from "./i18n.ts";
import { normalizeRetryTimeoutSettings } from "./retry-timeout-settings.ts";

test("retry and upstream timeout settings use their documented defaults", () => {
  assert.deepEqual(normalizeRetryTimeoutSettings({}), {
    protocolProxyAutoRetryMaxAttempts: 5,
    protocolProxyAutoRetryIntervalSeconds: 2,
    upstreamConnectTimeoutSecs: 5,
    upstreamStreamIdleTimeoutSecs: 300,
  });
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
