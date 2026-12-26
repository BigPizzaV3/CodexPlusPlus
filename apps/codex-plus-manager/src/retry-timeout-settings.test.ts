import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { buildSync } from "esbuild";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import * as EN from "./i18n-en.ts";
import * as TW from "./i18n-zh-tw.ts";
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

function loadRetrySettingsModule() {
  const bundle = buildSync({
    entryPoints: [fileURLToPath(new URL("./SettingsScreens.tsx", import.meta.url))],
    bundle: true,
    write: false,
    platform: "node",
    format: "cjs",
    jsx: "automatic",
    packages: "external",
    loader: { ".css": "empty" },
    define: { "import.meta.url": JSON.stringify(import.meta.url) },
  });
  const mod = { exports: {} as typeof import("./SettingsScreens") };
  const require = createRequire(import.meta.url);
  new Function("require", "module", "exports", bundle.outputFiles[0].text)(
    (name: string) => name === "@tauri-apps/api/core" ? { invoke: async () => false } : require(name),
    mod,
    mod.exports,
  );
  return mod.exports;
}

test("添加重试码整批校验，拒绝无效格式、重复项和会挤掉已有项的超限输入", () => {
  const { retryStatusCodeUpdate } = loadRetrySettingsModule();
  assert.deepEqual(retryStatusCodeUpdate([429], "599, 400，429 503 503"), { codes: [400, 429, 503, 599] });
  for (const input of ["408 600", "399", "4e2", "403.0", "err", ",，", "429"]) {
    assert.ok("error" in retryStatusCodeUpdate([429], input), input);
  }
  const current = Array.from({ length: 20 }, (_, i) => 500 + i);
  assert.ok("error" in retryStatusCodeUpdate(current, "408"));
  assert.ok("error" in retryStatusCodeUpdate(current, "429,500,502,503,504"));
  assert.deepEqual(retryStatusCodeUpdate(current.slice(1), "408"), { codes: [408, ...current.slice(1)] });
});

test("non-transient 4xx retry codes show inline caution hint and have EN/ZH-TW translations (#3952)", () => {
  const { RequestRetrySettings, nonTransientRetryStatusCodes } = loadRetrySettingsModule();
  assert.deepEqual(nonTransientRetryStatusCodes([]), []);
  assert.deepEqual(nonTransientRetryStatusCodes([429, 500, 502, 503, 504]), []);
  assert.deepEqual(nonTransientRetryStatusCodes([502, 422, 400, 404, 403, 400]), [400, 403, 404, 422]);

  const baseForm = {
    protocolProxyAutoRetry: true,
    protocolProxyAutoRetryMaxAttempts: 5,
    protocolProxyAutoRetryTotalWaitSeconds: 120,
    protocolProxyAutoRetryIntervalSeconds: 2,
    protocolProxyAutoRetryMode: "streaming",
    protocolProxyAutoRetryCommitDelayMs: 0,
    protocolProxyAutoRetryStatusCodes: [429, 502, 503],
  } as any;

  const cleanHtml = renderToStaticMarkup(createElement(RequestRetrySettings, {
    form: baseForm,
    onFormChange: () => {},
  }));
  assert.doesNotMatch(cleanHtml, /data-retry-caution="non-transient-4xx"/);

  const warnedHtml = renderToStaticMarkup(createElement(RequestRetrySettings, {
    form: { ...baseForm, protocolProxyAutoRetryStatusCodes: [400, 403, 429] },
    onFormChange: () => {},
  }));
  assert.match(warnedHtml, /data-retry-caution="non-transient-4xx"/);
  assert.match(warnedHtml, /已包含 400, 403/);
  assert.match(warnedHtml, /Codex 自动审批/);

  const templateKey = "已包含 {0}：400/403/404/422 通常属于请求参数、权限或路由错误，重试一般无法恢复，反而会消耗重试预算并导致客户端（如 Codex 自动审批）超时。";
  assert.ok(EN.EN_TEMPLATE[templateKey], "missing EN_TEMPLATE entry for non-transient 4xx retry caution");
  assert.ok(TW.TW_TEMPLATE[templateKey], "missing TW_TEMPLATE entry for non-transient 4xx retry caution");
});
