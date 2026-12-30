import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

import {
  findRelayModelRouteIssue,
  imageCompressEnabled,
  zstdRequestCompressionEnabled,
  modelRouteSaveRequiresRestart,
  PROTOCOL_PROXY_BASE_URL,
  settingsRequireLocalHelper,
  type RelayModelRouteProfile,
  type RelayModelRouteSettings,
} from "./model-routes.ts";
import { readAppSource } from "./app-source.test-helper.ts";

function profile(id: string, patch: Partial<RelayModelRouteProfile> = {}): RelayModelRouteProfile {
  return {
    id,
    name: id.toUpperCase(),
    baseUrl: `https://${id}.example/v1`,
    apiKey: `sk-${id}`,
    protocol: "responses",
    relayMode: "pureApi",
    officialMixApiKey: false,
    modelRoutes: [],
    ...patch,
  };
}

function settings(
  relayProfiles: RelayModelRouteProfile[],
  patch: Partial<RelayModelRouteSettings> = {},
): RelayModelRouteSettings {
  return {
    relayProfilesEnabled: true,
    enhancementsEnabled: false,
    activeRelayId: relayProfiles[0]?.id ?? "",
    relayProfiles,
    ...patch,
  };
}

test("model route inputs keep focus while editing and label the example placeholder", async () => {
  const source = readAppSource();

  assert.match(source, /key=\{`model-route-\$\{index\}`\}/);
  assert.doesNotMatch(source, /key=\{`\$\{route\.model\}-\$\{index\}`\}/);
  assert.match(source, /placeholder=\{t\("例：gpt-5\.6-luna"\)\}/);
  assert.match(source, /relayModelRoutesSettingsValidation\(validationSettings\)/);
  assert.match(
    source,
    /if \(requiresRestart\) \{[\s\S]*?actions\.restart\(true\)[\s\S]*?return;[\s\S]*?actions\.switchRelayProfile\(savedSettings, savedSettings\.activeRelayId\)/,
  );
});

test("saving a route target validates every reverse reference against the proposed settings", () => {
  const source = profile("source", {
    modelRoutes: [{ model: "gpt-5.6-luna", targetRelayId: "target", targetModel: "" }],
  });
  const secondSource = profile("second-source", {
    modelRoutes: [{ model: "gpt-5.6-terra", targetRelayId: "target", targetModel: "" }],
  });

  assert.equal(
    findRelayModelRouteIssue([source, secondSource], [source, secondSource, profile("target")]),
    null,
  );
  assert.equal(
    findRelayModelRouteIssue(
      [source, secondSource],
      [source, secondSource, profile("target", { protocol: "chatCompletions" })],
    )?.kind,
    "targetProtocol",
  );
  assert.equal(
    findRelayModelRouteIssue([source], [source, profile("target", { baseUrl: "" })])?.kind,
    "targetCredentials",
  );
  assert.equal(
    findRelayModelRouteIssue([source], [source, profile("target", { apiKey: "" })])?.kind,
    "targetCredentials",
  );
  assert.equal(
    findRelayModelRouteIssue([
      source,
    ], [source, profile("target", { apiKey: "", noAuth: true })]),
    null,
  );
  assert.equal(
    findRelayModelRouteIssue([
      source,
    ], [source, profile("target", { relayMode: "mixedApi", apiKey: "", noAuth: true })])?.kind,
    "targetCredentials",
  );
  assert.equal(
    findRelayModelRouteIssue([source], [source, profile("target", {
      relayMode: "official",
      officialMixApiKey: false,
    })])?.kind,
    "targetCredentials",
  );
});

test("the first active model route transitions from no helper to a required helper", () => {
  const target = profile("target");
  const source = profile("source");
  const before = settings([source, target]);
  const after = {
    ...before,
    relayProfiles: [
      profile("source", {
        modelRoutes: [{ model: "gpt-5.6-luna", targetRelayId: "target", targetModel: "" }],
      }),
      target,
    ],
  };

  assert.equal(settingsRequireLocalHelper(before), false);
  assert.equal(settingsRequireLocalHelper(after), true);
  assert.equal(modelRouteSaveRequiresRestart(before, after, source.baseUrl), true);
});

test("只为有有效图片预处理规则的直连供应商启动本地代理", () => {
  const source = profile("source");
  const before = settings([source]);
  for (const modelVlm of ["", "{}", "invalid", '["strip"]', '{"":"strip"}', '{"model":"send-as-is"}']) {
    assert.equal(settingsRequireLocalHelper(settings([{ ...source, modelVlm }])), false);
  }
  for (const mode of ["strip", "vlm"]) {
    const modelVlm = JSON.stringify({ another: mode, unknown: 123 });
    const after = settings([{ ...source, modelVlm }]);
    assert.equal(settingsRequireLocalHelper(after), true);
    assert.equal(modelRouteSaveRequiresRestart(before, after, source.baseUrl), true);
    assert.equal(settingsRequireLocalHelper(settings([{ ...source, relayMode: "official", modelVlm }])), false);
  }
});

test("enabling no-auth upstream restarts into the local helper", () => {
  const source = profile("source");
  const before = settings([source]);
  const after = settings([profile("source", { apiKey: "", noAuth: true })]);

  assert.equal(settingsRequireLocalHelper(before), false);
  assert.equal(settingsRequireLocalHelper(after), true);
  assert.equal(modelRouteSaveRequiresRestart(before, after, source.baseUrl), true);
});

test("Anthropic、Gemini 协议和自动审批模型同样需要本地代理", () => {
  const source = profile("source");
  const before = settings([source]);
  for (const patch of [
    { protocol: "anthropicMessages" as const },
    { protocol: "gemini" as const },
    { autoReviewModel: "gpt-6.1" },
  ]) {
    const after = settings([profile("source", patch)]);
    assert.equal(settingsRequireLocalHelper(after), true);
    assert.equal(modelRouteSaveRequiresRestart(before, after, source.baseUrl), true);
    assert.equal(modelRouteSaveRequiresRestart(after, after, PROTOCOL_PROXY_BASE_URL), false);
  }
  assert.equal(settingsRequireLocalHelper(settings([profile("source", { autoReviewModel: "  " })])), false);
  assert.equal(settingsRequireLocalHelper(settings([profile("source", { relayMode: "official", autoReviewModel: "gpt-6.1" })])), false);
  const officialMix = settings([profile("source", {
    relayMode: "official",
    officialMixApiKey: true,
    autoReviewModel: "gpt-6.1",
  })]);
  assert.equal(settingsRequireLocalHelper(officialMix), true);
  assert.equal(modelRouteSaveRequiresRestart(before, officialMix, source.baseUrl), true);
});

test("an interrupted first-route restart remains retryable until live config uses the proxy", () => {
  const target = profile("target");
  const routed = profile("source", {
    modelRoutes: [{ model: "gpt-5.6-luna", targetRelayId: "target", targetModel: "" }],
  });
  const saved = settings([routed, target]);

  assert.equal(modelRouteSaveRequiresRestart(saved, saved, routed.baseUrl), true);
  assert.equal(modelRouteSaveRequiresRestart(saved, saved, PROTOCOL_PROXY_BASE_URL), false);
});

test("the first active route restarts conservatively even when settings claim a helper mode", () => {
  const target = profile("target");
  const routed = profile("source", {
    modelRoutes: [{ model: "gpt-5.6-luna", targetRelayId: "target", targetModel: "" }],
  });
  const routedSettings = settings([routed, target]);

  assert.equal(
    modelRouteSaveRequiresRestart(
      settings([profile("source"), target], { enhancementsEnabled: true }),
      { ...routedSettings, enhancementsEnabled: true },
      routed.baseUrl,
    ),
    true,
  );
  assert.equal(settingsRequireLocalHelper(settings([profile("chat", { protocol: "chatCompletions" })])), true);
  assert.equal(settingsRequireLocalHelper(settings([profile("no-auth", {
    apiKey: "",
    noAuth: true,
  })])), true);
  assert.equal(settingsRequireLocalHelper(settings([profile("mixed", {
    relayMode: "official",
    officialMixApiKey: true,
  })])), true);
  assert.equal(settingsRequireLocalHelper(settings([profile("aggregate", {
    relayMode: "aggregate",
  })])), true);
});

test("disabled provider switching never rewrites live config for a first route", () => {
  const target = profile("target");
  const before = settings([profile("source"), target], { relayProfilesEnabled: false });
  const after = settings([
    profile("source", {
      modelRoutes: [{ model: "gpt-5.6-luna", targetRelayId: "target", targetModel: "" }],
    }),
    target,
  ], { relayProfilesEnabled: false });

  assert.equal(modelRouteSaveRequiresRestart(before, after, profile("source").baseUrl), false);
});


test("compression flags never enable a local proxy on native official direct mode", () => {
  const direct = profile("native", { relayMode: "official", imageCompress: "history", zstdRequestCompression: true });
  assert.equal(imageCompressEnabled(direct), false);
  assert.equal(zstdRequestCompressionEnabled(direct), false);
  assert.equal(imageCompressEnabled({ ...direct, officialMixApiKey: true }), true);
  assert.equal(imageCompressEnabled({ ...direct, officialMixApiKey: true, protocol: "chatCompletions" }), false);
});
