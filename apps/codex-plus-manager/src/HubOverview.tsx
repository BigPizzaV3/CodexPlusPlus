import { flowProviderSlot } from "./flow-provider-colors";
import "./flow-provider-colors.css";
/** 本地服务总览：任意 Agent → Codex++ → 任意供应商的三列拓扑；最近请求列表。 */
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { ArrowUpRight, ChevronDown, Plus, Network, Eye, EyeOff } from "lucide-react";
import { t, tf } from "./i18n";
import {
  pendingImportCount,
  routeNarrative,
  type GatewayPayload,
  type RouteRecordView,
  allGroups,
} from "./gateway-model";
import { hubAgents, hubLinks, hubPoolState, hubProxyLinks, hubProxyNodes, hubProviders, hubTotals, proxyMiddlewareVisible, routeRecordsByEntry, type CodexSummary, type HubLink } from "./hub-overview-model";
import { APP_LOGO_URL, Avatar, GatewayLoadError, KeyCount, MemberStatusLabel, makeRun, type Notify, type Run } from "./gateway-ui";
import { gatewayJump, publishGatewayPayload, useGatewayPayload, useGatewayState } from "./gateway-store";
// 今日用量与 Agent 图标在 hub-shared.tsx：常驻的页面也要用，不必为它们加载整个网关总览。
import { AgentGlyph, useTodayUsage } from "./hub-shared";
import { AgentConnectDialog } from "./GatewayAgents";
import { agentLinkKey, busyLinks, liveFlowRoutes, flowRoutePosition, flowAgent, providerLinkKey, pulseHops, type FlowEntry, type LiveFlowRoute } from "./request-flow-model";
import { FlowRequestRow, useRequestFlow } from "./RequestFlow";
import { ProviderAdder } from "./GatewayProviders";
import { ProviderRowReadings, providerRowSubtitle } from "./ProviderRowReadings";
import "./HubOverview.css";
import { CxCard, CxEmpty, CxLoading, CxSection } from "./cx-layout";
import { AppSelect } from "./AppSelect";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Button } from "@/components/ui/button";
import "./ProviderFormDialog.css";

const LIVE_REFRESH_MS = 3000;
/** 拓扑图光点和「最近请求」跟着真实请求走，读得勤一些（只读日志末尾，开销很小）。 */
const FLOW_REFRESH_MS = 1500;
/** 「最近请求」列出的条数；更多的去请求日志看。 */
const FEED_LIMIT = 10;

/** 侧栏状态卡、总览、网关页共用的网关数据在 gateway-store 里；这里转出 hook，保持原来的引用路径。 */
export { useGatewayPayload };

export function HubOverview({
  codex,
  notify,
  onOpenAgent,
  onNavigate,
}: {
  codex: CodexSummary;
  notify: Notify;
  onOpenAgent: (agent: string) => void;
  /** 跳到网关的某个页签或其它页面。 */
  onNavigate: (target: "gateway" | "gatewayProviders" | "requestLog") => void;
}) {
  const { payload, error } = useGatewayState(LIVE_REFRESH_MS);
  const { summary, error: usageError } = useTodayUsage();
  const usage = usageError ? null : summary;
  const callsByProvider = useMemo(() => {
    if (!usage) return null;
    const totals = new Map<string, number>();
    for (const group of usage.byProvider) {
      const provider = group.activeProviderId ?? group.key;
      totals.set(provider, (totals.get(provider) ?? 0) + group.calls);
    }
    return totals;
  }, [usage]);
  // 侧栏「显示的 Agent」已经不包含 Grok：总览里只在已接入本地服务时展示它，未接入时不再占一行灰项。
  const agents = hubAgents(payload, codex).filter((agent) => agent.id !== "grok" || agent.enabled);
  const providers = hubProviders(payload, callsByProvider);
  // 连线的「活跃」改由真实请求决定：有请求在进行的连线流动，每条请求一颗来回的光点。
  const links = hubLinks(agents, providers).map((link) => (link.tone === "live" ? { ...link, tone: "idle" as const } : link));
  const totals = hubTotals(payload);
  const requestFlow = useRequestFlow(FLOW_REFRESH_MS);
  const flowEntries = requestFlow.entries;
  const flow = useMemo(
    () => ({ busy: busyLinks(flowEntries), routes: liveFlowRoutes(flowEntries) }),
    // 连线随进行中的请求、路由和响应阶段变化。
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [flowEntries.filter((entry) => entry.state === "running").map((entry) => `${entry.id}:${entry.relayId}:${entry.phase}:${entry.firstTokenMs}:${entry.estimatedOutputTokens}`).join("|")],
  );
  const feed = flowEntries.slice(0, FEED_LIMIT);
  const routeRecords = routeRecordsByEntry(payload, feed);
  const connected = agents.filter((agent) => agent.enabled).length;
  // 「接入 Agent」「添加供应商」就地弹窗，不跳到对应页面。
  const [adding, setAdding] = useState<"agent" | "provider" | "import" | null>(null);
  const pendingImports = pendingImportCount(payload);
  const [busy, setBusy] = useState<string | null>(null);
  const run: Run = makeRun(setBusy, publishGatewayPayload, notify);
  const poolState = hubPoolState(payload);
  const proxyVisible = proxyMiddlewareVisible(payload);
  const proxyNodes = hubProxyNodes(payload);
  const topologyLinks = proxyVisible
    ? [
      ...agents.map((agent) => ({
        from: `agent:${agent.id}`,
        to: "hub",
        tone: agent.direct ? "direct" as const : !agent.enabled ? "off" as const : agent.live ? "live" as const : "idle" as const,
        weight: Math.max(0.15, agent.requests / Math.max(1, ...agents.map((item) => item.requests))),
      })),
      ...hubProxyLinks(providers, proxyNodes),
    ]
    : links;
  const currentProxyProfiles = payload?.proxyProfiles ?? payload?.gateway.proxyProfiles ?? [];
  const [proxyEditing, setProxyEditing] = useState(false);
  const saveProxySettings = async (show: boolean) => {
    await run("proxy-settings", "save_gateway_proxy_settings", { show }, t("代理设置"));
  };
  const setProviderProxy = async (providerId: string, profileId: string) => {
    await run(`proxy-wire:${providerId}`, "set_gateway_provider_proxy_profile", { id: providerId, profileId }, t("代理接线"));
  };
  // 点拓扑里的某个 Agent：留在网关里，到「Agent 接入」并展开它那一行；不在网关列表里的才去它自己的页面。
  const openAgent = (id: string) => {
    if (!payload?.agents.some((agent) => agent.agent === id)) {
      onOpenAgent(id);
      return;
    }
    gatewayJump.agent = id;
    onNavigate("gateway");
  };
  // 点拓扑里的某家供应商：到共享供应商并展开、滚到那一家。
  const openProvider = (id: string) => {
    gatewayJump.provider = id;
    onNavigate("gatewayProviders");
  };

  // 一张拓扑卡（任意 Agent → 本地服务 → 多家供应商）加「最近请求」一个列表。今日的汇总数字在首页和「用量」，这里不重复。
  return (
    <div className="hub-page cx-page">
      {/* 网关状态一次都没读到：说明原因、给重试，不再一直「读取中…」。 */}
      {!payload && error ? <GatewayLoadError error={error} /> : null}

      <CxCard className={`hub-topology-card${proxyVisible ? " hub-topology-with-proxy" : ""}`}>
        <div className="hub-proxy-toolbar">
          <span>{t("代理中间件")}</span>
          <button aria-pressed={proxyVisible} className="hub-link" onClick={() => void saveProxySettings(!proxyVisible)} type="button">
            {proxyVisible ? <EyeOff aria-hidden className="h-3.5 w-3.5" /> : <Eye aria-hidden className="h-3.5 w-3.5" />}
            {proxyVisible ? t("隐藏代理中间件") : t("显示代理中间件")}
          </button>
          {proxyVisible ? <button className="hub-link" onClick={() => setProxyEditing(true)} type="button"><Network aria-hidden className="h-3.5 w-3.5" />{t("管理代理档案")}</button> : null}
        </div>
        <HubTopology className={`hub-topology-compact${proxyVisible ? " hub-topology-proxy" : ""}`} flow={flow} links={topologyLinks}>
          <div className="hub-col">
            <div className="hub-col-head"><span>{t("Agent")}</span><span>{t("请求")}</span></div>
            {agents.map((agent) => (
              <AgentNode agent={agent} busy={flow.busy.has(agentLinkKey(agent.id))} key={agent.id} onOpen={() => openAgent(agent.id)} />
            ))}
            <button className="hub-node hub-node-ghost" onClick={() => setAdding("agent")} type="button">
              <Plus aria-hidden="true" className="h-4 w-4" />
              {t("接入 Agent")}
            </button>
          </div>

          <div className="hub-core" data-busy={flow.busy.size > 0 || undefined} data-node="hub" data-running={payload?.helperRunning ?? false}>
            <div className="hub-core-head">
              <img alt="" src={APP_LOGO_URL} />
              <span>
                <strong>Codex++</strong>
                <span className="hub-addr">
                  <i className="hub-dot" data-tone={payload?.helperRunning ? "ok" : "off"} />
                  {payload ? `127.0.0.1:${payload.port}` : error ? t("读取失败") : t("读取中…")}
                </span>
              </span>
            </div>
            {/* 能力说明压成一行小字；完整说明放在悬停提示里，不在页面上再写一段。 */}
            <p
              className="hub-caps"
              title={!payload
                ? t("正在读取本地服务状态…")
                : tf("{0} 个 Agent 通过 Codex++ 共用 {1} 个供应商。请求按模型名路由，Key 冷却或供应商熔断时自动换上游。", [connected, providers.length])}
            >
              {[
                t("按模型名路由"),
                t("协议互转"),
                payload?.gateway.keyPolicy.mode === "roundRobin" ? t("逐请求轮换 Key") : t("会话粘性 Key"),
                ...(allGroups(payload).length ? [tf("{0} 个模型组", [allGroups(payload).length])] : []),
              ].join(" · ")}
            </p>
            <dl>
              <div title={t("本次启动后经过本地服务的近期请求数")}><dt>{t("近期请求")}</dt><dd>{totals.requests}</dd></div>
              <div><dt>{t("换上游")}</dt><dd data-tone={totals.rerouted ? "warn" : undefined}>{totals.rerouted}</dd></div>
              <div><dt>{t("冷却 Key")}</dt><dd data-tone={totals.coolingKeys ? "warn" : undefined}>{totals.coolingKeys}</dd></div>
              <div><dt>{t("熔断")}</dt><dd data-tone={totals.openBreakers ? "err" : undefined}>{totals.openBreakers}</dd></div>
            </dl>
          </div>

          {proxyVisible ? (
            <div className="hub-col hub-proxy-col" data-node="proxy-hub">
              <div className="hub-col-head"><span>{t("代理中间件")}</span><span>{t("接线")}</span></div>
              {proxyNodes.map((node) => (
                <div className="hub-node hub-proxy-node" data-node={`proxy:${node.id}`} key={node.id}>
                  <Network aria-hidden className="h-4 w-4" />
                  <span className="hub-node-text"><strong>{node.name}</strong><small>{node.endpoint}</small></span>
                </div>
              ))}
              {providers.map((provider) => (
                <label className="hub-proxy-wire" key={provider.id}>
                  <span>{provider.name}</span>
                  <AppSelect
                    ariaLabel={tf("{0} 的代理接线", [provider.name])}
                    onChange={(value) => void setProviderProxy(provider.id, value)}
                    options={[
                      { value: "", label: t("未接管（沿用原设置）") },
                      { value: "direct", label: t("直连") },
                      ...proxyNodes.filter((node) => node.id !== "direct" && node.id !== "legacy").map((node) => ({ value: node.id, label: node.name })),
                    ]}
                    size="sm"
                    value={provider.proxyProfileId || ""}
                  />
                </label>
              ))}
            </div>
          ) : null}

          <div className="hub-col">
            <div className="hub-col-head"><span>{t("共享供应商")}</span><span>{t("今日调用")}</span></div>
            {poolState === "loading" ? <p className="hub-empty">{error ? t("读取失败") : t("读取中…")}</p> : null}
            {poolState === "empty" ? <p className="hub-empty">{t("共享供应商还是空的。")}</p> : null}
            {poolState === "allOff" ? <p className="hub-empty">{tf("池里的 {0} 个供应商都已关闭。", [payload?.pool.length ?? 0])}</p> : null}
            {poolState === "empty" && pendingImports ? (
              <button className="hub-node hub-node-ghost hub-node-import" onClick={() => setAdding("import")} type="button">
                {tf("导入直连模式的 {0} 个供应商", [pendingImports])}
              </button>
            ) : null}
            {providers.map((provider) => {
              const entry = payload?.pool.find((item) => item.id === provider.id);
              const providerBusy = flow.busy.has(providerLinkKey(provider.id)) || provider.status.state === "busy";
              return (
              <button className="hub-node" data-busy={providerBusy || undefined} data-node={`provider:${provider.id}`} data-flow-provider={flowProviderSlot(provider.id)} key={provider.id} onClick={() => openProvider(provider.id)} title={provider.name} type="button">
                <i className="flow-provider-mark" aria-hidden="true" />
                <Avatar baseUrl={provider.baseUrl} name={provider.name} size="sm" />
                <span className="hub-node-text">
                  <strong>
                    <span className="hub-node-name">{provider.name}</span>
                    {provider.status.state === "cooling" ? <i className="hub-dot" data-tone="warn" /> : null}
                  </strong>
                  {provider.status.state !== "idle" || !entry ? (
                    <small data-state={provider.status.state}>
                      {provider.status.state === "idle" ? <KeyCount count={provider.keyCount} /> : <MemberStatusLabel status={provider.status} />}
                    </small>
                  ) : null}
                  {entry ? <span className="hub-provider-readings">
                    <span>{providerRowSubtitle(entry, payload)}</span>
                    <ProviderRowReadings entry={entry} />
                  </span> : null}
                </span>
                {provider.calls !== null ? <span className="hub-node-num">{provider.calls}</span> : null}
              </button>
              );
            })}
            <button className="hub-node hub-node-ghost" onClick={() => setAdding("provider")} type="button">
              <Plus aria-hidden="true" className="h-4 w-4" />
              {t("添加供应商")}
            </button>
          </div>
        </HubTopology>
      </CxCard>

      <CxSection
        aside={<button className="hub-link" onClick={() => onNavigate("requestLog")} type="button">{t("请求日志")}<ArrowUpRight className="h-3.5 w-3.5" /></button>}
        title={t("最近请求")}
      >
        <CxCard>
          {!requestFlow.loaded ? (
            <CxLoading rows={3} />
          ) : feed.length === 0 ? (
            <CxEmpty title={t("还没有请求经过本地服务")} detail={t("在已接入的 Agent 里发一条消息试试。")} />
          ) : (
            <ul className="hub-flow-list">{feed.map((entry) => <FeedRow entry={entry} key={entry.id} payload={payload} record={routeRecords.get(entry.id) ?? null} />)}</ul>
          )}
        </CxCard>
      </CxSection>

      {adding === "agent" ? (
        <AgentConnectDialog
          busy={busy}
          notify={notify}
          onClose={() => setAdding(null)}
          onManage={() => { setAdding(null); onNavigate("gateway"); }}
          payload={payload}
          run={run}
        />
      ) : null}
      {adding === "provider" || adding === "import" ? (
        <ProviderAdder busy={busy} notify={notify} onClose={() => setAdding(null)} payload={payload} run={run} startWith={adding === "import" ? "import" : "catalog"} />
      ) : null}
      {proxyEditing ? <ProxyProfilesDialog
        profiles={currentProxyProfiles}
        show={proxyVisible}
        onError={(message) => notify(message, "err")}
        onClose={() => setProxyEditing(false)}
        onSaved={async (profiles, show) => {
          const ok = await run("proxy-settings", "save_gateway_proxy_settings", { show, profiles }, t("代理设置"));
          if (ok) setProxyEditing(false);
          return ok;
        }}
      /> : null}
    </div>
  );
}

function ProxyProfilesDialog({
  profiles,
  show,
  onError,
  onClose,
  onSaved,
}: {
  profiles: NonNullable<GatewayPayload["proxyProfiles"]>;
  show: boolean;
  onError: (message: string) => void;
  onClose: () => void;
  onSaved: (profiles: Array<{ id: string; name: string; url: string; noProxy: string }>, show: boolean) => Promise<boolean>;
}) {
  const [rows, setRows] = useState(() => profiles.map((profile) => ({ ...profile })));
  const [error, setError] = useState("");
  const add = () => setRows((current) => [...current, { id: `proxy-${Date.now().toString(36)}`, name: t("新代理"), url: "", noProxy: "" }]);
  const update = (index: number, patch: Partial<(typeof rows)[number]>) => setRows((current) => current.map((row, i) => i === index ? { ...row, ...patch } : row));
  const save = async () => {
    if (rows.some((row) => !row.name.trim() || !row.url.trim())) {
      const message = t("请填写代理名称和地址");
      setError(message);
      onError(message);
      return;
    }
    if (rows.some((row) => !validProxyUrl(row.url))) {
      const message = t("代理地址要写成 http://主机:端口，也支持 https:// 与 socks4/4a/5/5h://");
      setError(message);
      onError(message);
      return;
    }
    const ok = await onSaved(rows, show);
    if (!ok) onError(t("代理设置保存失败"));
  };
  return (
    <div className="pf-modal-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
      <form className="pf-modal hub-proxy-dialog" onSubmit={(event) => { event.preventDefault(); void save(); }} role="dialog" aria-modal="true" aria-label={t("管理代理档案")}>
        <header className="pf-head">
          <Network aria-hidden className="h-4 w-4" />
          <div><strong>{t("代理档案")}</strong><small>{t("给不同端点复用 HTTP(S) 或 SOCKS 代理")}</small></div>
          <button aria-label={t("关闭")} className="pf-icon" onClick={onClose} type="button">{t("关闭")}</button>
        </header>
        <div className="pf-body">
          {rows.map((row, index) => (
            <section className="pf-section hub-proxy-profile-row" key={row.id}>
              <div className="hub-proxy-profile-grid">
                <Label className="field"><span>{t("名称")}</span><Input onChange={(event) => update(index, { name: event.currentTarget.value })} value={row.name} /></Label>
                <Label className="field"><span>{t("代理地址")}</span><Input aria-label={t("代理地址")} onChange={(event) => update(index, { url: event.currentTarget.value })} placeholder="http://127.0.0.1:7890" value={row.url} /></Label>
                <Label className="field"><span>{t("不使用代理的地址")}</span><Input onChange={(event) => update(index, { noProxy: event.currentTarget.value })} value={row.noProxy} /></Label>
                <button className="hub-link hub-proxy-remove" onClick={() => setRows((current) => current.filter((_, i) => i !== index))} type="button">{t("删除")}</button>
              </div>
            </section>
          ))}
          {!rows.length ? <p className="pf-note">{t("还没有代理档案。添加后可在总览里把供应商接到直连或指定档案。")}</p> : null}
          <button className="hub-link" onClick={add} type="button"><Plus aria-hidden className="h-3.5 w-3.5" />{t("添加代理档案")}</button>
          {error ? <p className="pf-error" role="alert">{error}</p> : null}
        </div>
        <footer className="pf-foot">
          <Button onClick={onClose} size="sm" type="button" variant="secondary">{t("取消")}</Button>
          <Button size="sm" type="submit">{t("保存")}</Button>
        </footer>
      </form>
    </div>
  );
}

function validProxyUrl(value: string): boolean {
  try {
    const url = new URL(value.trim());
    return ["http:", "https:", "socks4:", "socks4a:", "socks5:", "socks5h:"].includes(url.protocol)
      && Boolean(url.hostname)
      && (!url.pathname || url.pathname === "/")
      && !url.search
      && !url.hash;
  } catch {
    return false;
  }
}

/** 左列一个 Agent：名字和当前模型同排，一行一个，省出纵向空间多放几个。 */
function AgentNode({ agent, busy = false, onOpen }: { agent: ReturnType<typeof hubAgents>[number]; busy?: boolean; onOpen: () => void }) {
  const detail = agent.direct
    ? (agent.detail ? tf("直连 · {0}", [agent.detail]) : t("直连模式"))
    : agent.enabled ? agent.detail || t("已接入") : t("未接入本地服务");
  return (
    <button className="hub-node" data-busy={busy || undefined} data-node={`agent:${agent.id}`} data-off={!agent.enabled && !agent.direct} onClick={onOpen} title={`${agent.name} · ${detail}`} type="button">
      <span className="hub-node-icon"><AgentGlyph agent={agent.id} /></span>
      <span className="hub-node-text">
        <strong>
          <span className="hub-node-name">{agent.name}</span>
          <i className="hub-dot" data-tone={agent.direct ? "direct" : agent.enabled ? "ok" : "off"} />
        </strong>
        <small>{detail}</small>
      </span>
      {agent.enabled ? <span className="hub-node-num">{agent.requests}</span> : null}
    </button>
  );
}

/** 一条最近请求；对得上网关路由记录的那条能点开，列出这次怎么走的：计划、每次尝试、最后谁回答。 */
function FeedRow({ entry, record, payload }: { entry: FlowEntry; record: RouteRecordView | null; payload: GatewayPayload | null }) {
  const [open, setOpen] = useState(false);
  const agent = flowAgent(entry);
  return (
    <li data-open={open}>
      <button aria-expanded={open} className="hub-flow-toggle" disabled={!record} onClick={() => setOpen(!open)} type="button">
        <FlowRequestRow entry={entry} payload={payload} />
        <ChevronDown aria-hidden className="hub-feed-chevron h-3.5 w-3.5" />
      </button>
      {open && record ? (
        <ol className="hub-feed-trace">
          {routeNarrative(agent, record, payload).map((line, index) => (
            <li data-tone={line.tone} key={index}>{tf(line.text, line.args.map((arg) => (typeof arg === "object" ? t(arg.zh) : arg)))}</li>
          ))}
        </ol>
      ) : null}
    </li>
  );
}

type Path = { d: string; tone: HubLink["tone"]; weight: number; key: string; x1: number; y1: number; x2: number; y2: number };

/** 真实请求驱动的连线动画：当前进行中的路线驱动连续光流，完成结果只在请求行展示。 */
export type TopologyFlow = { busy: Set<string>; routes: LiveFlowRoute[] };

/**
 * 三列布局 + 一层 SVG 连线。连线端点按真实节点位置量出来，窗口或内容变化时重画。Computer Use 页也用它。
 * 传了 `flow` 时不再画循环的装饰光点，改由真实请求驱动；`ports` 在连线两端画小圆点。
 * `vertical` 时节点上下排（托盘用）：连线从上面节点的底边连到下面节点的顶边。
 */
export function HubTopology({
  links,
  children,
  flow,
  ports = false,
  vertical = false,
  className = "",
}: {
  links: HubLink[];
  children: React.ReactNode;
  flow?: TopologyFlow;
  ports?: boolean;
  vertical?: boolean;
  className?: string;
}) {
  const root = useRef<HTMLDivElement>(null);
  const pathRefs = useRef(new Map<string, SVGPathElement>());
  const [paths, setPaths] = useState<Path[]>([]);
  const signature = links.map((link) => `${link.from}>${link.to}:${link.tone}:${link.weight.toFixed(2)}`).join("|");

  useLayoutEffect(() => {
    const element = root.current;
    if (!element) return;
    const measure = () => {
      const box = element.getBoundingClientRect();
      const next: Path[] = [];
      for (const link of links) {
        const from = element.querySelector(`[data-node="${link.from}"]`);
        const to = element.querySelector(`[data-node="${link.to}"]`);
        if (!from || !to) continue;
        const a = from.getBoundingClientRect();
        const b = to.getBoundingClientRect();
        const x1 = vertical ? a.left + a.width / 2 - box.left : a.right - box.left;
        const y1 = vertical ? a.bottom - box.top : a.top + a.height / 2 - box.top;
        const x2 = vertical ? b.left + b.width / 2 - box.left : b.left - box.left;
        const y2 = vertical ? b.top - box.top : b.top + b.height / 2 - box.top;
        const d = vertical
          ? `M${x1},${y1} C${x1},${(y1 + y2) / 2} ${x2},${(y1 + y2) / 2} ${x2},${y2}`
          : `M${x1},${y1} C${(x1 + x2) / 2},${y1} ${(x1 + x2) / 2},${y2} ${x2},${y2}`;
        next.push({ d, tone: link.tone, weight: link.weight, key: `${link.from}>${link.to}`, x1, y1, x2, y2 });
      }
      setPaths(next);
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
    // 连线只随签名变化重算。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [signature, vertical]);

  return (
    <div className={`hub-topology ${className}`.trim()} data-vertical={vertical || undefined} ref={root}>
      <svg aria-hidden="true" className="hub-links">
        {paths.map((path, index) => {
          const busy = flow?.busy.has(path.key) ?? false;
          return (
            <g key={path.key}>
              <path
                d={path.d}
                data-busy={busy || undefined}
                data-tone={path.tone}
                id={`hub-link-${index}`}
                ref={(element) => {
                  if (element) pathRefs.current.set(path.key, element);
                  else pathRefs.current.delete(path.key);
                }}
                style={{ strokeWidth: 1.25 + path.weight * 3 }}
              />
              {ports
                ? [[path.x1, path.y1], [path.x2, path.y2]].map(([cx, cy], end) => (
                  <circle className="hub-port" cx={cx} cy={cy} data-busy={busy || undefined} data-tone={path.tone} key={end} r={3.5} />
                ))
                : null}
              {!flow && path.tone === "live"
                ? [0, 1].map((k) => (
                  // 第二个点延迟出发；延迟期间它会停在 SVG 原点（拓扑图左上角），先隐藏，动画开始时再显示。
                  <circle data-tone="live" key={k} r={2.2 + path.weight * 1.4} visibility="hidden">
                    <set attributeName="visibility" begin={`${k * 1.1}s`} to="visible" />
                    <animateMotion begin={`${k * 1.1}s`} dur="2.2s" repeatCount="indefinite">
                      <mpath href={`#hub-link-${index}`} />
                    </animateMotion>
                  </circle>
                ))
                : null}
            </g>
          );
        })}
        {flow ? <FlowStreamLayer pathRefs={pathRefs} routes={flow.routes} paths={paths} /> : null}
      </svg>
      {children}
    </div>
  );
}

/** 整条路线共用时钟和像素速度；经过 hub 的间隙也计入路程，光流在节点下穿过。 */
function FlowStreamLayer({ routes, paths, pathRefs }: {
  routes: LiveFlowRoute[];
  paths: Path[];
  pathRefs: React.MutableRefObject<Map<string, SVGPathElement>>;
}) {
  const root = useRef<SVGGElement>(null);
  const epoch = useRef(performance.now());
  const signature = routes.map((route) => route.key).join("|");
  const visible = routes.filter((route) => pulseHops({ ...route, kind: "out" }).every((hop) => paths.some((path) => path.key === hop.key)));

  useEffect(() => {
    const element = root.current;
    if (!element) return;
    const motion = window.matchMedia("(prefers-reduced-motion: reduce)");
    let frame = 0;
    const tracks = visible.map((route) => {
      const hops = pulseHops({ ...route, kind: route.reverse ? "back" : "out" });
      const segments: Array<{ length: number; point: (distance: number) => { x: number; y: number } }> = [];
      for (const hop of hops) {
        const path = pathRefs.current.get(hop.key)!;
        const length = path.getTotalLength();
        const point = (distance: number) => path.getPointAtLength(hop.reverse ? length - distance : distance);
        if (segments.length) {
          const previous = segments[segments.length - 1];
          const a = previous.point(previous.length);
          const b = point(0);
          const gap = Math.hypot(b.x - a.x, b.y - a.y);
          segments.push({ length: gap, point: (distance) => {
            const t = gap ? distance / gap : 0;
            return { x: a.x + (b.x - a.x) * t, y: a.y + (b.y - a.y) * t };
          } });
        }
        segments.push({ length, point });
      }
      const lengths = segments.map((segment) => segment.length);
      const total = lengths.reduce((a, b) => a + b, 0);
      const group = [...element.children].find((child) => child.getAttribute("data-route") === route.key);
      return { segments, lengths, total, packets: group ? [...group.children] : [] };
    });
    const draw = (now: number) => {
      for (const track of tracks) {
        const sample = (distance: number) => {
          const position = flowRoutePosition(track.lengths, distance);
          return position ? track.segments[position.segment].point(position.progress * track.lengths[position.segment]) : null;
        };
        track.packets.forEach((packet, index) => {
          const cycle = track.total + 32;
          const head = (((now - epoch.current) * 0.075 + index * cycle / 2) % cycle);
          [...packet.children].forEach((mark, tail) => {
            const point = sample(head - tail * 2.5);
            mark.setAttribute("visibility", point ? "visible" : "hidden");
            if (point) mark.setAttribute("transform", `translate(${point.x} ${point.y})`);
          });
        });
      }
      if (!motion.matches) frame = requestAnimationFrame(draw);
    };
    const restart = () => {
      cancelAnimationFrame(frame);
      if (!motion.matches && tracks.length) frame = requestAnimationFrame(draw);
    };
    restart();
    motion.addEventListener("change", restart);
    return () => { cancelAnimationFrame(frame); motion.removeEventListener("change", restart); };
    // 路线按稳定签名更新，轮询相同数据时不重启动画。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [signature, paths, pathRefs]);

  return <g className="hub-streams" ref={root}>
    {visible.map((route) => <g data-flow-provider={flowProviderSlot(route.relayId)} data-route={route.key} data-direction={route.reverse ? "back" : "out"} key={route.key}>
      {[0, 1].map((packet) => <g key={packet}>
        {Array.from({ length: 10 }, (_, tail) => <circle className="hub-stream-dot" key={tail}
          r={tail === 0 ? 3.5 : 3 - tail * 0.22} opacity={1 - tail / 11} visibility="hidden" />)}
      </g>)}
    </g>)}
  </g>;
}
