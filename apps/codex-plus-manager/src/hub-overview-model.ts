/** 网关总览（Agent → Codex++ → 共享供应商）的纯数据整理，页面只负责画。 */
import {
  glanceAgents,
  maskAccountName,
  memberStatus,
  modelDisplay,
  providerEnabled,
  proxyDisplayAddress,
  type GatewayPayload,
  type MemberStatus,
  type RouteRecordView,
  type UsageCounts,
} from "./gateway-model.ts";
import { flowAgent, flowStatus, type FlowEntry } from "./request-flow-model.ts";

/** 拓扑图左列的一个 Agent。Codex 没接入网关时走直连模式，不经网关的共享供应商。 */
export type HubAgentNode = {
  id: string;
  name: string;
  /** 接入了网关（直连的 Codex 为 false，用 `direct` 表示）。 */
  enabled: boolean;
  direct: boolean;
  /** 副标题：网关模型，或直连的供应商名。 */
  detail: string;
  requests: number;
  live: boolean;
};

export type HubProviderNode = {
  id: string;
  name: string;
  baseUrl: string;
  keyCount: number;
  status: MemberStatus;
  /** 今日调用次数，读不到用量时为 null。 */
  calls: number | null;
  proxyProfileId?: string;
};

export type HubLink = { from: string; to: string; tone: "live" | "idle" | "direct" | "warn" | "off"; weight: number };

export type HubProxyNode = {
  id: string;
  name: string;
  endpoint: string;
};

export type HubFeedItem = {
  agent: string;
  requested: string;
  provider: string;
  model: string;
  elapsedMs: number;
  result: "answered" | "rerouted" | "failed" | "cooling" | "busy";
  finishedAtMs: number;
};

export function hubProxyNodes(payload: GatewayPayload | null): HubProxyNode[] {
  const profiles = payload?.proxyProfiles ?? payload?.gateway.proxyProfiles ?? [];
  const nodes: HubProxyNode[] = [
    { id: "legacy", name: "沿用原设置", endpoint: "默认/系统/供应商原代理" },
    { id: "direct", name: "直连", endpoint: "不经过代理" },
  ];
  nodes.push(...profiles.map((profile) => ({ id: profile.id, name: profile.name, endpoint: proxyDisplayAddress(profile.url) })));
  return nodes;
}

export type CodexSummary = { running: boolean; providerName: string | null };

export function hubAgents(payload: GatewayPayload | null, codex: CodexSummary): HubAgentNode[] {
  const activity = payload?.activity?.agents ?? [];
  // Codex 只出现一次：接入了网关就按网关节点画，否则排第一个、画成直连。
  const codexViaGateway = (payload?.agents ?? []).some((agent) => agent.agent === "codex" && agent.enabled);
  const nodes: HubAgentNode[] = codexViaGateway
    ? []
    : [{ id: "codex", name: "Codex", enabled: false, direct: true, detail: maskAccountName(codex.providerName ?? ""), requests: 0, live: false }];
  for (const agent of glanceAgents(payload?.agents)) {
    if (agent.agent === "codex" && !codexViaGateway) continue;
    const binding = payload?.gateway.bindings[agent.agent];
    const stats = activity.find((item) => item.agent === agent.agent);
    const model = binding?.enabled ? modelDisplay(payload, binding.model, binding.poolExclude ?? []).title : "";
    nodes.push({
      id: agent.agent,
      name: agent.name,
      enabled: agent.enabled,
      direct: false,
      detail: model,
      requests: stats?.requests ?? 0,
      live: agent.enabled && Boolean(stats && (stats.inFlight.length > 0 || stats.requests > 0)),
    });
  }
  return nodes;
}

export function hubProviders(payload: GatewayPayload | null, callsByProvider: Map<string, number> | null): HubProviderNode[] {
  return (payload?.pool ?? []).filter(providerEnabled).map((entry) => ({
    id: entry.id,
    name: maskAccountName(entry.name),
    baseUrl: entry.baseUrl,
    keyCount: entry.keyCount,
    status: memberStatus(payload, entry.id),
    calls: callsByProvider ? callsByProvider.get(entry.id) ?? 0 : null,
    proxyProfileId: entry.proxyProfileId || "",
  }));
}

/** 共享供应商的状态：读取中 / 空池 / 池里有但全部关闭 / 有打开的。总览用它决定右列显示什么。 */
export function hubPoolState(payload: GatewayPayload | null): "loading" | "empty" | "allOff" | "ready" {
  if (!payload) return "loading";
  if (payload.pool.length === 0) return "empty";
  return payload.pool.some(providerEnabled) ? "ready" : "allOff";
}

/** 连线：Agent → hub、hub → 供应商。粗细按请求量 / 今日调用量归一。 */
export function hubLinks(agents: HubAgentNode[], providers: HubProviderNode[]): HubLink[] {
  const maxRequests = Math.max(1, ...agents.map((agent) => agent.requests));
  const maxCalls = Math.max(1, ...providers.map((provider) => provider.calls ?? 0));
  const links: HubLink[] = agents.map((agent) => ({
    from: `agent:${agent.id}`,
    to: "hub",
    tone: agent.direct ? "direct" : !agent.enabled ? "off" : agent.live ? "live" : "idle",
    weight: agent.requests / maxRequests,
  }));
  for (const provider of providers) {
    const state = provider.status.state;
    links.push({
      from: "hub",
      to: `provider:${provider.id}`,
      tone: state === "busy" || state === "answered" ? "live" : state === "cooling" ? "warn" : "idle",
      weight: (provider.calls ?? 0) / maxCalls,
    });
  }
  return links;
}

export function proxyMiddlewareVisible(payload: GatewayPayload | null): boolean {
  return Boolean(payload?.showProxyMiddleware ?? payload?.gateway.showProxyMiddleware);
}

/** 总览代理中间件接线。未接管沿用原行为，只在代理接点内展示。 */
export function hubProxyLinks(providers: HubProviderNode[], profiles: HubProxyNode[]): HubLink[] {
  const links: HubLink[] = [];
  for (const provider of providers) {
    const profileId = provider.proxyProfileId || "legacy";
    const node = profiles.find((profile) => profile.id === profileId) ?? profiles[0];
    if (!node) continue;
    links.push({
      from: "hub",
      to: `proxy:${node.id}`,
      tone: provider.proxyProfileId ? "idle" : "direct",
      weight: 0.5,
    });
    links.push({
      from: `proxy:${node.id}`,
      to: `provider:${provider.id}`,
      tone: provider.proxyProfileId ? "idle" : "direct",
      weight: 0.5,
    });
  }
  return links;
}

/** 路由动态：每个 Agent 最近一次请求 + 正在进行的，按时间倒序。 */
export function hubFeed(payload: GatewayPayload | null): HubFeedItem[] {
  const items: HubFeedItem[] = [];
  for (const agent of payload?.activity?.agents ?? []) {
    if (agent.last) items.push(feedItem(agent.agent, agent.last));
  }
  return items.sort((left, right) => right.finishedAtMs - left.finishedAtMs);
}

function feedItem(agent: string, record: RouteRecordView): HubFeedItem {
  const answered = [...record.steps].reverse().find((step) => step.outcome === "answered");
  const target = answered ?? record.steps[record.steps.length - 1] ?? record.planned[0];
  const rerouted = record.result === "answered" && record.steps.length > 1;
  return {
    agent,
    // 老记录或直接转发的请求可能没记请求的模型名，退回实际发出的模型。
    requested: record.requestedModel || record.model,
    provider: maskAccountName(target?.relayName ?? ""),
    model: target?.model ?? record.model,
    elapsedMs: record.elapsedMs,
    result: rerouted ? "rerouted" : record.result,
    finishedAtMs: record.finishedAtMs,
  };
}

/** 网关记下的「最后一次路由」和请求日志里那条请求的结束时间最多差这么多，才算同一条。 */
const ROUTE_MATCH_MS = 5_000;

/**
 * 总览「最近请求」里哪几条能展开看路由经过：网关为每个 Agent 记着最后一次路由，
 * 对应日志里这个 Agent 最近一次结束的请求（结束时间对得上才算）。返回 请求 id → 路由记录。
 */
export function routeRecordsByEntry(payload: GatewayPayload | null, entries: FlowEntry[]): Map<string, RouteRecordView> {
  const records = new Map<string, RouteRecordView>();
  for (const agent of payload?.activity?.agents ?? []) {
    const record = agent.last;
    if (!record) continue;
    const entry = entries
      .filter((item) => flowAgent(item) === agent.agent && flowStatus(item) !== "running")
      .sort((left, right) => right.timestampMs - left.timestampMs)[0];
    if (entry && Math.abs(entry.timestampMs - record.finishedAtMs) <= ROUTE_MATCH_MS) records.set(entry.id, record);
  }
  return records;
}

/** hub 卡片上的四个数：请求、换上游、冷却中的 Key、熔断中的供应商。 */
export function hubTotals(payload: GatewayPayload | null) {
  const activity = payload?.activity?.agents ?? [];
  return {
    requests: activity.reduce((sum, item) => sum + item.requests, 0),
    rerouted: activity.reduce((sum, item) => sum + item.rerouted, 0),
    coolingKeys: (payload?.health.keys ?? []).filter((key) => key.state !== "ok").length,
    openBreakers: (payload?.health.providers ?? []).filter((item) => item.breakerOpen).length,
  };
}

export function successRate(counts: UsageCounts): number | null {
  return counts.calls > 0 ? (counts.calls - counts.errors) / counts.calls : null;
}
