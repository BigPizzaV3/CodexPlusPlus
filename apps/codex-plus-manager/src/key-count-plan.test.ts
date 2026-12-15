import assert from "node:assert/strict";
import test from "node:test";
import { renderToStaticMarkup } from "react-dom/server";
import { entry, gatewayUI } from "./gateway-ui.test-helper.ts";

const ui = gatewayUI();
const credentials = ["a", "b"].map(id => ({ id, kind: "key" as const, label: "private-label", settings: {}, plan: "" }));

test("多 Key 的数量只在读数列显示图标和数字，单 Key 不占位，凭据内容不外露", () => {
  const api = entry("api", { credentials });
  const subtitle = ui.providerRowSubtitle(api, null);
  assert.doesNotMatch(subtitle, /个 Key|private-label/);
  const readings = (props: object) => renderToStaticMarkup(ui.mount(ui.ProviderRowReadings, props)());
  const html = readings({ entry: api });
  assert.match(html, /title="2 个 Key"/);
  assert.match(html, /<svg\b/);
  assert.equal(html.replace(/<[^>]+>/g, ""), "2");
  assert.doesNotMatch(html, /private-label/);
  assert.equal(readings({ entry: entry("single") }), "");
  const direct = readings({ profile: { baseUrl: "", upstreamBaseUrl: "", apiKeys: [{ apiKey: "fake-1" }, { apiKey: " " }, { apiKey: "fake-2" }] } });
  assert.match(direct, /title="2 个 Key"/);
  assert.doesNotMatch(direct, /fake-/);
});

test("订阅行副标题去重显示套餐和账号数，不将订阅当作 API Key", () => {
  const account = entry("chat", { account: "chatgpt", plan: "Pro", keyCount: 2,
    credentials: credentials.map(c => ({ ...c, kind: "account", plan: "Pro" })),
  });
  const subtitle = ui.providerRowSubtitle(account, null);
  assert.equal(subtitle.match(/Pro/g)?.length, 1);
  assert.match(subtitle, /2 个账号/);
  assert.doesNotMatch(subtitle, /private-label|个 Key/);
  assert.doesNotMatch(renderToStaticMarkup(ui.mount(ui.ProviderRowReadings, { entry: account })()), /个 Key/);
});
