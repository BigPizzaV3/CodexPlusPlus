import assert from "node:assert/strict";
import test from "node:test";
import { localProxyReasons, profileHasModelRoutes, profileRequiresLocalProxy, relayProviderView } from "./relay-local-proxy.ts";
import type { RelayProfile } from "./app-types";

/**
 * 直连模式的「需 Codex++」判定必须和后端写 config.toml 时强制换成本地代理
 * base_url 的条件一致（issue #3359）：后端只要供应商开了这些开关就把请求
 * 引到 127.0.0.1 的本地网关，界面却只看协议和模型路由，把这类供应商当成
 * 纯直连显示，用户以为请求直达上游。
 */
const base = {
  id: "relay-test",
  name: "测试",
  relayMode: "pureApi",
  protocol: "responses",
  modelMetadata: "{}",
  webSearchHistoryCompat: false,
  noAuth: false,
} as RelayProfile;

test("纯直连供应商（responses、无开关）不需要本地代理", () => {
  assert.equal(profileRequiresLocalProxy(base), false);
  assert.equal(relayProviderView(base), "direct");
});

test("OpenAI 会话身份单独触发本地转发，保留并列原因，纯官方登录除外", () => {
  const remote = { ...base, sessionProvider: "openai" as const };
  assert.deepEqual(localProxyReasons(remote), ["OpenAI 会话身份"]);
  assert.equal(relayProviderView(remote), "routing");
  assert.deepEqual(localProxyReasons({ ...remote, stripImageGenerationTool: true }, true),
    ["旧版独立代理", "OpenAI 会话身份", "移除生图工具"]);
  assert.deepEqual(localProxyReasons({ ...remote, relayMode: "official", officialMixApiKey: false }), []);
  assert.deepEqual(localProxyReasons({ ...base, sessionProvider: "custom" }), []);
  assert.deepEqual(localProxyReasons({ ...base, modelVlm: '{"another":"strip"}' }), ["图片处理"]);
  assert.deepEqual(localProxyReasons({ ...base, modelVlm: '{"another":"vlm"}' }), ["图片处理"]);
});

test("非 Responses 协议 / 模型路由仍判为需要代理", () => {
  assert.equal(profileRequiresLocalProxy({ ...base, protocol: "chatCompletions" }), true);
  assert.equal(
    profileRequiresLocalProxy({ ...base, modelRoutes: [{ model: "gpt-6", targetRelayId: "relay-a" }] } as RelayProfile),
    true,
  );
});

test("开了会经本地代理转发的兼容开关时要标「需 Codex++」", () => {
  assert.equal(profileRequiresLocalProxy({ ...base, webSearchHistoryCompat: true }), true);
  assert.equal(profileRequiresLocalProxy({ ...base, localCompactionPromptAtEnd: true }), true);
  assert.equal(profileRequiresLocalProxy({ ...base, stripImageGenerationTool: true }), true);
  assert.equal(profileRequiresLocalProxy({ ...base, stripResponsesImageDetail: true }), true);
  assert.equal(profileRequiresLocalProxy({ ...base, stripResponsesOutputEncryptedContent: true }), true);
  assert.equal(profileRequiresLocalProxy({ ...base, strictResponsesReasoning: true }), true);
  assert.equal(profileRequiresLocalProxy({ ...base, autoReviewModel: "gpt-6.1" }), true);
  assert.equal(profileRequiresLocalProxy({ ...base, noAuth: true }), true);
  assert.equal(profileRequiresLocalProxy({ ...base, pureApiImageGeneration: true }), true);
  assert.equal(relayProviderView({ ...base, stripResponsesImageDetail: true }), "routing");
});

test("modelMetadata 里配了 codex_plus_reasoning_parameters（omit/passthrough）要走本地代理", () => {
  const metadata = JSON.stringify({ "gpt-6": { codex_plus_reasoning_parameters: "omit" } });
  assert.equal(profileRequiresLocalProxy({ ...base, modelMetadata: metadata }), true);
  const passthrough = JSON.stringify({ "gpt-6": { codex_plus_reasoning_parameters: "passthrough" } });
  assert.equal(profileRequiresLocalProxy({ ...base, modelMetadata: passthrough }), true);
  const follow = JSON.stringify({ "gpt-6": { codex_plus_reasoning_parameters: "follow" } });
  assert.equal(profileRequiresLocalProxy({ ...base, modelMetadata: follow }), false);
  assert.equal(profileRequiresLocalProxy({ ...base, modelMetadata: "不是 JSON" }), false);
});

test("纯官方登录供应商始终不需要本地代理", () => {
  assert.equal(
    profileRequiresLocalProxy({ ...base, relayMode: "official", officialMixApiKey: false, webSearchHistoryCompat: true }),
    false,
  );
});
