import assert from "node:assert/strict";
import test from "node:test";
import type { GatewayPayload } from "./gateway-model.ts";
import { hubAgents, hubFeed, hubLinks, hubProxyLinks, hubProxyNodes, hubProviders, hubTotals, proxyMiddlewareVisible, routeRecordsByEntry, successRate } from "./hub-overview-model.ts";

function payload(): GatewayPayload {
  const binding = (model: string) => ({
    enabled: true,
    model,
    extraModels: [],
    claudeRoles: { opus: "", sonnet: "", haiku: "", subagent: "" },
    unknownModel: "mapToDefault" as const,
    claudeEnableEffort: false,
    token: "t",
  });
  return {
    gateway: { version: 1, bindings: { claude: binding("deepseek-v4-pro") }, keyPolicy: { mode: "sticky" }, restoreOnExit: true },
    port: 63130,
    helperRunning: true,
    pool: [
      { id: "ds", name: "DeepSeek", baseUrl: "https://api.deepseek.com", protocol: "chatCompletions", official: true, models: ["deepseek-v4-pro"], keyCount: 2 },
      { id: "kimi", name: "Kimi", baseUrl: "https://api.moonshot.cn/v1", protocol: "chatCompletions", official: true, models: ["kimi-k2"], keyCount: 1 },
      { id: "off", name: "Off", baseUrl: "https://example.com", protocol: "responses", official: false, models: ["x"], keyCount: 1, enabled: false },
    ],
    groups: [],
    agents: [
      { agent: "claude", name: "Claude Code", enabled: true, baseUrl: "", defaultModel: "deepseek-v4-pro", models: [] },
      { agent: "grok", name: "Grok", enabled: false, baseUrl: "", defaultModel: "", models: [] },
    ],
    health: {
      keys: [{ relayId: "kimi", keyId: "k1", state: "cooling" }],
      providers: [{ relayId: "kimi", breakerOpen: true, consecutiveErrors: 3 }],
    },
    activity: {
      agents: [
        {
          agent: "claude",
          requests: 12,
          rerouted: 2,
          errors: 1,
          inFlight: [],
          last: {
            requestedModel: "claude-sonnet",
            model: "deepseek-v4-pro",
            planned: [{ relayId: "kimi", relayName: "Kimi", model: "kimi-k2" }],
            steps: [
              { relayId: "kimi", relayName: "Kimi", keyId: "k1", model: "kimi-k2", outcome: "failed", elapsedMs: 100 },
              { relayId: "ds", relayName: "DeepSeek", keyId: "k2", model: "deepseek-v4-pro", outcome: "answered", elapsedMs: 900 },
            ],
            result: "answered",
            finishedAtMs: 2000,
            elapsedMs: 1000,
          },
        },
      ],
    },
    codexProviders: [],
    claudeProviders: [],
    grokProfiles: [],
  } as GatewayPayload;
}

test("Codex 走直连排在第一位，其余 Agent 按网关绑定显示", () => {
  const agents = hubAgents(payload(), { running: true, providerName: "DeepSeek 官方" });
  assert.deepEqual(agents.map((agent) => agent.id), ["codex", "claude", "grok"]);
  assert.equal(agents[0].direct, true);
  assert.equal(agents[0].detail, "DeepSeek 官方");
  assert.equal(agents[1].enabled, true);
  assert.equal(agents[1].requests, 12);
  assert.equal(agents[1].live, true);
  assert.equal(agents[2].enabled, false);
  assert.equal(agents[2].live, false);
});

test("Codex 接入网关后只画网关节点；在网关列表里但没打开时仍画成直连，不重复", () => {
  const base = payload();
  const codexRow = { agent: "codex", name: "Codex", enabled: true } as (typeof base.agents)[number];
  const connected = { ...base, agents: [codexRow, ...base.agents] } as GatewayPayload;
  const viaGateway = hubAgents(connected, { running: true, providerName: "DeepSeek 官方" });
  assert.deepEqual(viaGateway.map((agent) => agent.id), ["codex", "claude", "grok"]);
  assert.equal(viaGateway[0].direct, false);
  assert.equal(viaGateway[0].enabled, true);

  const off = { ...base, agents: [{ ...codexRow, enabled: false }, ...base.agents] } as GatewayPayload;
  const direct = hubAgents(off, { running: true, providerName: "DeepSeek 官方" });
  assert.deepEqual(direct.map((agent) => agent.id), ["codex", "claude", "grok"]);
  assert.equal(direct[0].direct, true);
  assert.equal(direct[0].detail, "DeepSeek 官方");
});

test("共享供应商只列打开的供应商，带上今日调用量", () => {
  const providers = hubProviders(payload(), new Map([["ds", 40]]));
  assert.deepEqual(providers.map((provider) => provider.id), ["ds", "kimi"]);
  assert.equal(providers[0].calls, 40);
  assert.equal(providers[1].calls, 0);
  assert.equal(providers[1].status.state, "cooling");
  assert.equal(hubProviders(payload(), null)[0].calls, null);
});

test("连线：直连、未接入、熔断各有自己的样式", () => {
  const data = payload();
  const links = hubLinks(hubAgents(data, { running: false, providerName: null }), hubProviders(data, new Map([["ds", 40], ["kimi", 10]])));
  const tone = (from: string, to: string) => links.find((link) => link.from === from && link.to === to)?.tone;
  assert.equal(tone("agent:codex", "hub"), "direct");
  assert.equal(tone("agent:claude", "hub"), "live");
  assert.equal(tone("agent:grok", "hub"), "off");
  assert.equal(tone("hub", "provider:kimi"), "warn");
  assert.equal(links.find((link) => link.to === "provider:ds")?.weight, 1);
});

test("代理节点只显示协议、主机、端口，解析失败也不回显原文", () => {
  for (const [url, expected] of [
    ["http://fixture:example@proxy.test:3128", "http://proxy.test:3128"],
    ["https://fixture%40name:example%23value@proxy.test:8443", "https://proxy.test:8443"],
    ["socks5h://fixture:example@[::1]:1080", "socks5h://[::1]:1080"],
    ["socks4a://fixture@proxy.test:1080", "socks4a://proxy.test:1080"],
    ["http://fixture:example@", "—"],
    ["unknown://fixture:example@proxy.test", "—"],
  ]) {
    const data = payload();
    data.proxyProfiles = [{ id: "p", name: "P", url, noProxy: "" }];
    assert.equal(hubProxyNodes(data).at(-1)?.endpoint, expected);
    assert.equal(data.proxyProfiles[0].url, url);
  }
});

test("代理中间件：显示开关、代理档案和未接管/直连/档案三种接线", () => {
  const data = payload();
  data.showProxyMiddleware = true;
  data.proxyProfiles = [
    { id: "gpt", name: "GPT 代理", url: "socks5h://127.0.0.1:1080", noProxy: "" },
  ];
  data.gateway = {
    ...data.gateway,
    proxyProfiles: data.proxyProfiles,
    showProxyMiddleware: true,
  };
  data.pool[0] = { ...data.pool[0], proxyProfileId: "gpt" };
  data.pool[1] = { ...data.pool[1], proxyProfileId: "direct" };
  const providers = hubProviders(data, new Map());
  const nodes = hubProxyNodes(data);
  assert.equal(proxyMiddlewareVisible(data), true);
  assert.deepEqual(nodes.map((node) => node.id), ["legacy", "direct", "gpt"]);
  const links = hubProxyLinks(providers, nodes);
  assert.ok(links.some((link) => link.from === "proxy:gpt" && link.to === "provider:ds"));
  assert.ok(links.some((link) => link.from === "proxy:direct" && link.to === "provider:kimi"));
  const collapsed = { ...data, showProxyMiddleware: false };
  assert.equal(proxyMiddlewareVisible(collapsed), false);
});

test("路由动态：换过上游的成功请求标成「换上游」，显示最终回答的供应商", () => {
  const [item] = hubFeed(payload());
  assert.equal(item.result, "rerouted");
  assert.equal(item.provider, "DeepSeek");
  assert.equal(item.model, "deepseek-v4-pro");
  assert.equal(item.requested, "claude-sonnet");
});

test("hub 统计与成功率", () => {
  assert.deepEqual(hubTotals(payload()), { requests: 12, rerouted: 2, coolingKeys: 1, openBreakers: 1 });
  assert.deepEqual(hubTotals(null), { requests: 0, rerouted: 0, coolingKeys: 0, openBreakers: 0 });
  assert.equal(successRate({ calls: 10, errors: 1, inputTokens: 0, outputTokens: 0, cachedTokens: 0, reasoningTokens: 0 }), 0.9);
  assert.equal(successRate({ calls: 0, errors: 0, inputTokens: 0, outputTokens: 0, cachedTokens: 0, reasoningTokens: 0 }), null);
});

test("最近请求里能展开路由经过的：每个 Agent 最近一次结束、结束时间对得上网关记录的那条", () => {
  const data = payload();
  const record = data.activity!.agents[0].last!;
  const row = (id: string, timestampMs: number, fields: Record<string, unknown> = {}) => ({ id, agent: "claude", startedAtMs: timestampMs - 1_000, timestampMs, durationMs: 1_000, model: "m", ...fields });
  const matched = routeRecordsByEntry(data, [
    row("running", record.finishedAtMs + 9_000, { state: "running" }),
    row("latest", record.finishedAtMs + 1_200),
    row("older", record.finishedAtMs - 60_000),
    row("grok", record.finishedAtMs, { agent: "grok" }),
  ]);
  assert.deepEqual([...matched.keys()], ["latest"]);
  assert.equal(matched.get("latest"), record);
  // 结束时间对不上（比如网关重启后日志里只剩旧请求）就不给展开。
  assert.equal(routeRecordsByEntry(data, [row("stale", record.finishedAtMs - 60_000)]).size, 0);
  assert.equal(routeRecordsByEntry(null, [row("x", 1)]).size, 0);
});
