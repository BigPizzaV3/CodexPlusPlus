import { setRequestCapture, useRequestCapture } from "./request-capture-confirm";
/** 本地网关：让 Claude Code、Grok 经 Codex++ 使用统一的共享供应商，支持多 Key 轮换与模型组。 */
import { memo, useEffect, useId, useMemo, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { closestCenter, DndContext, KeyboardSensor, pointerWithin, PointerSensor, useSensor, useSensors, type CollisionDetection, type DragEndEvent } from "@dnd-kit/core";
import { SortableContext, sortableKeyboardCoordinates, useSortable, verticalListSortingStrategy } from "@dnd-kit/sortable";
import { CSS as DndCSS } from "@dnd-kit/utilities";
import { invoke } from "@tauri-apps/api/core";
import { appConfirm } from "./app-dialog";
import { AlertTriangle, Asterisk, Check, ChevronDown, ChevronLeft, ChevronRight, ChevronUp, Copy, GripVertical, ListChecks, Plus, RefreshCw, Search, Shuffle, Waypoints, X, XCircle } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { tryWriteClipboardText } from "@/lib/utils";
import { DynamicRoutingPanel } from "./DynamicRoutingPanel";
import { GatewayProxyProfilesPanel } from "./network-proxy-profiles";
import { GatewayExtrasPanel } from "./GatewayExtrasPanel";
import { LanSharePanel } from "./LanSharePanel";
import { t, tf } from "./i18n";
import {
  glanceAgents,
  codexWebsocketPresentation,
  orderGatewayAgents,
  appendGroupMembers,
  batchMemberRows,
  canReorderGroupMembers,
  orderGroupMembers,
  type BatchMemberRow,
  formatElapsed,
  groupMemberDropOrder,
  groupMemberKeys,
  groupShareConflict,
  groupModeDescription,
  groupModeLabel,
  groupModelId,
  dynamicGroupTargets,
  GROUP_MODEL_PREFIX,
  groupStickyDescription,
  groupStickyLabel,
  isPattern,
  parseWeight,
  dispatchStatus,
  modelDisplay,
  patternMatches,
  prettyModelName,
  speedOf,
  type GatewayGroupEntry,
  type GatewayPayload,
  type GatewayPoolEntry,
  type UsageRange,
  type GroupMember,
  type MemberStatus,
  type ModelView,
  type GroupMode,
  type GroupSticky,
  maskAccountName,
  memberTarget,
  autoGroupOrderSyncScope,
  type AutoGroupEntry,
  type GatewayPortInfo,
  MAX_GATEWAY_PORT,
  MIN_GATEWAY_PORT,
  parseGatewayPort,
  shortProviderName,
  payloadForAgent,
  payloadForGroupEditor,
  type AgentGroupsView,
} from "./gateway-model";
import { AgentsView, Floating, ModelList, type CodexRunControls } from "./GatewayAgents";
import { AppSelect } from "./AppSelect";
import { UsageView } from "./GatewayUsage";
import { Avatar, GatewayLoadError, MemberStatusLabel, QuotaBadge, SectionLabel, Switch, makeRun, moveOptionFocus, type Notify, type Run } from "./gateway-ui";
import { TopbarActions } from "./TopbarActions";
import { GatewayNavContext, publishGatewayPayload, refreshGateway, useGatewayState, useGatewayViewState } from "./gateway-store";
import { useModalShell } from "./use-modal-shell";
import "./GatewayPage.css";
import { CxBadge, CxCard, CxEmpty, CxLoading, CxRow, CxSearch, CxSection } from "./cx-layout";
import { matchesManagementQuery } from "./management-model";
import { onTabListKeyDown } from "./tablist-keys";
import { Menu, MenuItem } from "./ManagementPages";
import { AgentGlyph } from "./hub-shared";
import { RecentRouteFeed } from "./RoutingObservatory";

type Tab = "agents" | "providers" | "routing" | "usage" | "gateway";
export type GatewayTab = Tab;

/** 组编辑器的模型选择不排除任何供应商；模块级常量，避免每次渲染都换新数组让列表重算。 */
const NO_EXCLUDE: string[] = [];

/** 路由、供应商页刷新供应商状态的间隔。 */
const LIVE_REFRESH_MS = 2500;
/** 其它页签的刷新间隔（和侧栏一样，不额外加读取）。 */
const IDLE_REFRESH_MS = 10_000;

/** 当前页签由外层侧栏决定（每个页签是一条路由），页内跳转通过 `onTabChange` 交还外层。 */
export function GatewayPage({
  notify,
  tab,
  initialUsageRange,
  onTabChange,
  extraSettings,
  extraSections,
  onOpenCodexProviderSettings,
  onOpenImageSettings,
  onManageProviders,
  codexRun,
}: {
  notify: Notify;
  tab: Tab;
  initialUsageRange?: UsageRange;
  onTabChange: (tab: Tab) => void;
  /** 「网关设置」末尾附加的内容：主窗口传进来的新旧共用本地服务设置。 */
  extraSettings?: ReactNode;
  /** 「本地服务选项」下面另起的分节：主窗口传进来的「请求避震」。 */
  extraSections?: ReactNode;
  onOpenCodexProviderSettings?: (addDirectProvider?: boolean) => void;
  onOpenImageSettings?: () => void;
  /** 从「Agent 接入」挑供应商的弹窗跳去对应 Agent 的供应商页。 */
  onManageProviders?: (agent?: string) => void;
  /** Codex 行的启动 / 停止：主窗口传进来才显示，不传就只留模型选择与接入开关。 */
  codexRun?: CodexRunControls;
}) {
  // 数据来自共享存储（整个窗口一个轮询）：订阅额度在后台预取，供应商、路由页要及时收到首次查询和授权后的结果，
  // 所以这两页要的间隔短；其它页签跟侧栏一样。别处改了网关数据（如模型下拉里收藏）也会同步过来。
  const { payload, error } = useGatewayState(tab === "routing" || tab === "providers" ? LIVE_REFRESH_MS : IDLE_REFRESH_MS);
  // 切换页签时已有数据，不锁按钮：只有命令执行时才占 busy。
  const [busy, setBusy] = useState<string | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  // 三种路由视图的切换和当前视图的操作排在同一行工具条里（见 RoutingBar）。
  const [routingView, setRoutingView] = useState<"settings" | "dynamic" | "requests">("settings");

  // 命令的结果当作保存推给所有在用的组件（侧栏状态卡、总览），不等下次轮询。
  const run: Run = makeRun(setBusy, publishGatewayPayload, notify);

  const refresh = async () => {
    setRefreshing(true);
    try {
      const result = await refreshGateway(true);
      if (result.status !== "ok") await notify(t("读取失败"), result.message, "failed");
      else await notify(t("已刷新"), result.message, "ok");
    } catch (error) {
      await notify(t("调用失败"), String(error), "failed");
    } finally {
      setRefreshing(false);
    }
  };

  // 窗口回到前台时静默读一次：别的工具可能趁这时改了 Agent 的配置（被接管提示要跟上）。和轮询共用同一个请求。
  useEffect(() => {
    const onFocus = () => void refreshGateway().catch(() => undefined);
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, []);

  // 一份数据都还没读到就失败了：各页签显示原因和重试，不再一直「正在读取…」（用量页签读自己的数据，不受影响）。
  const loadFailed = !payload && error !== null && tab !== "usage";

  // 模型下拉里「我的组」旁的「管理」→ 路由页。
  const nav = { openModelGroups: () => { setRoutingView("settings"); onTabChange("routing"); }, openImageSettings: onOpenImageSettings };

  const refreshButton = (
    <button aria-label={t("刷新")} className="gw-icon-button" disabled={busy !== null || refreshing} onClick={() => void refresh()} title={t("刷新")} type="button">
      <RefreshCw className={`h-4 w-4 ${refreshing ? "animate-spin" : ""}`} />
    </button>
  );

  const routingModeSwitch = tab === "routing" ? (
    <div aria-label={t("路由视图")} className="mg-segmented gw-routing-view-switch" role="group">
      <button aria-pressed={routingView === "settings"} data-active={routingView === "settings"} onClick={() => setRoutingView("settings")} type="button">{t("模型组")}</button>
      <button aria-pressed={routingView === "dynamic"} data-active={routingView === "dynamic"} onClick={() => setRoutingView("dynamic")} type="button">{t("动态路由")}</button>
      <button aria-pressed={routingView === "requests"} data-active={routingView === "requests"} onClick={() => setRoutingView("requests")} type="button">{t("路由记录")}</button>
    </div>
  ) : null;

  const startLocalService = () => {
    void run("start-helper", "start_configured_helper", {}, t("启动本地服务"));
  };

  return (
    <div className="mg-page gateway-page">
      <TopbarActions>{tab === "usage" ? null : refreshButton}</TopbarActions>
      <GatewayNavContext.Provider value={nav}>
      <div className="mg-content gw-content">
        {payload && !payload.helperRunning && payload.agents.some((agent) => agent.enabled) ? (
          <div className="gw-alert" role="alert">
            <AlertTriangle className="h-4 w-4" />
            <span>{t("Codex++ 本地服务当前没有运行，走本地服务的 Agent 会连不上。")}</span>
            <button
              className="cx-secondary gw-alert-action"
              disabled={busy !== null}
              onClick={startLocalService}
              type="button"
            >
              <RefreshCw className={busy === "start-helper" ? "animate-spin" : ""} />
              {busy === "start-helper" ? t("正在启动…") : t("启动本地服务")}
            </button>
          </div>
        ) : null}
        {loadFailed && error ? <GatewayLoadError error={error} /> : null}
        {tab === "agents" && !loadFailed ? (
          <>
            <AgentsView busy={busy} codexRun={codexRun} notify={notify} onManage={(agent) => (onManageProviders ? onManageProviders(agent) : onTabChange("agents"))} onOpenCodexProviderSettings={onOpenCodexProviderSettings} payload={payload} run={run} />
            <GatewayView busy={busy} extraSettings={extraSettings} notify={notify} onOpenCodexProviderSettings={onOpenCodexProviderSettings} payload={payload} run={run} />
            {payload ? extraSections : null}
          </>
        ) : null}
        {tab === "routing" && !loadFailed ? <RoutingView busy={busy} notify={notify} onManageProviders={onManageProviders} payload={payload} run={run} view={routingView} viewSwitch={routingModeSwitch} /> : null}
        {tab === "usage" ? <UsageView busy={busy} initialRange={initialUsageRange} payload={payload} run={run} /> : null}
        {tab === "gateway" && !loadFailed ? (
          <>
            <GatewayView busy={busy} defaultAdvancedOpen extraSettings={extraSettings} notify={notify} onOpenCodexProviderSettings={onOpenCodexProviderSettings} payload={payload} run={run} />
            {payload ? extraSections : null}
          </>
        ) : null}
      </div>
      </GatewayNavContext.Provider>
    </div>
  );
}

/* —————————————————————— 路由 —————————————————————— */

/** 卡片上路由方式的选项（顺序与组编辑器一致）。 */
const MODE_OPTIONS: GroupMode[] = ["inOrder", "rotate", "weighted", "usage", "fast", "manual"];
const STICKY_OPTIONS: GroupSticky[] = ["cache", "session", "sessionPersistent", "sessionPersistentLong", "off"];
type GroupSettingsPatch = Partial<Pick<GatewayGroupEntry, "mode" | "sticky" | "hideMembers" | "pick">>;
type AutoGroupSettingsPatch = GroupSettingsPatch & { memberWeights?: Record<string, number> };

/** 路由页唯一的一行工具条：左边切视图，右边是当前视图的操作（Agent、搜索、新建组）；窗口窄时右边整体换到下一行。 */
function RoutingBar({ viewSwitch, children }: { viewSwitch: ReactNode; children?: ReactNode }) {
  return (
    <div className="gw-routing-bar">
      {viewSwitch}
      {children ? <div className="gw-routing-tools">{children}</div> : null}
    </div>
  );
}

/** 路由页：你建的组、动态路由规则和自动组。 */
function RoutingView({ payload, busy, run, view, viewSwitch, notify, onManageProviders }: { payload: GatewayPayload | null; busy: string | null; run: Run; view: "settings" | "dynamic" | "requests"; viewSwitch: ReactNode; notify: Notify; onManageProviders?: (agent?: string) => void }) {
  const dynamicModels = useMemo(() => {
    const items: Array<{ value: string; label: string }> = [];
    const seen = new Set<string>();
    for (const provider of payload?.pool ?? []) {
      for (const model of provider.models) {
        const qualified = `${provider.id}/${model}`;
        if (!seen.has(qualified)) {
          seen.add(qualified);
          items.push({ value: qualified, label: `${provider.name} / ${model}` });
        }
      }
    }
    return items;
  }, [payload?.pool]);
  const dynamicAgents = useMemo(
    () => orderGatewayAgents(payload?.agents ?? []).map((a) => ({ id: a.agent, label: a.name })),
    [payload],
  );
  if (view === "dynamic") {
    return (
      <>
        <RoutingBar viewSwitch={viewSwitch} />
        <DynamicRoutingPanel
          agents={dynamicAgents}
          availableModels={dynamicModels}
          groupsForAgents={scope => dynamicGroupTargets(payload, scope).map(item => ({ ...item, label: `${t("模型组")} · ${item.label}` }))}
          notify={notify}
          onSaved={() => void refreshGateway()}
        />
      </>
    );
  }
  return view === "settings"
    ? <RoutingSettings busy={busy} onManageProviders={onManageProviders} payload={payload} run={run} viewSwitch={viewSwitch} />
    : <><RoutingBar viewSwitch={viewSwitch} /><RecentRouteFeed payload={payload} /></>;
}

function RoutingSettings({ payload, busy, run, viewSwitch, onManageProviders }: { payload: GatewayPayload | null; busy: string | null; run: Run; viewSwitch: ReactNode; onManageProviders?: (agent?: string) => void }) {
  const [editing, setEditing] = useState<{ agent?: string; group: GatewayGroupEntry | null } | null>(null);
  // 搜索词、选中的 Agent 和自动组的展开状态在切换页签后保留。
  const [query, setQuery] = useGatewayViewState("routing.query", "");
  // 路由组按 Agent 各自一份（#2972）：已接入的 Agent 排在前面，默认选第一个。旧版后端没有 agentGroups 时不分 Agent。
  const [agentPick, setAgentPick] = useGatewayViewState("routing.agent", "");
  const agentViews = orderGatewayAgents(payload?.agentGroups ?? []);
  const unified = payload?.gateway.unifiedRouting === true;
  // 轮询会按接入状态重排，编辑中的源 Agent 不能跟着默认首项切换。
  const current = editing
    ? agentViews.find(view => view.agent === editing.agent) ?? null
    : agentViews.find(view => view.agent === agentPick) ?? agentViews[0] ?? null;
  const selectedAgent = editing ? editing.agent : current?.agent;
  // 统一路由的组保存在共享范围，编辑器和保存命令不能再按当前 Agent 取独立副本。
  const agent = unified ? undefined : selectedAgent;
  const unavailable = current?.unavailable ?? NO_UNAVAILABLE;
  const ownGroups = unified ? (payload?.groups ?? []) : (current?.groups ?? payload?.groups ?? []);
  const original = editing?.group;
  const targetChanged = Boolean(editing && (
    !payload || (editing.agent ? !current : agentViews.length > 0)
    || (original && (current?.sharedFrom?.[original.id]
      || JSON.stringify(ownGroups.find(group => group.id === original.id)) !== JSON.stringify(original)))
  ));
  const agentName = (id: string) => agentViews.find((view) => view.agent === id)?.name ?? id;
  const autoOn = payload?.gateway.autoModels !== false;
  const searching = Boolean(query.trim());
  // 受影响的自定义顺序数量按全量自动组及后端历史记录统计，不受搜索框过滤影响。
  const orderSyncScope = useMemo(() => autoGroupOrderSyncScope(payload), [payload]);
  const hasAnyGroups = ownGroups.length + (payload?.autoGroups?.length ?? 0) > 0;
  // 编辑器的成员候选只来自这个 Agent 已接入、已打开的供应商。
  const editorPayload = useMemo(() => (agent ? payloadForGroupEditor(payload, agent) : payload), [payload, agent]);
  // 搜索结果直接展开，清除后恢复之前的折叠状态。
  const [autosOpen, setAutosOpen] = useGatewayViewState("routing.autosOpen", false);
  const autosShown = searching || autosOpen;
  // 「某 Agent 刚用过」过一阵要消失：数据没变时每分钟也重算一次成员状态。
  const [minute, setMinute] = useState(() => Math.floor(Date.now() / 60_000));
  useEffect(() => {
    const timer = window.setInterval(() => setMinute(Math.floor(Date.now() / 60_000)), 60_000);
    return () => window.clearInterval(timer);
  }, []);
  // 成员的供应商、显示名、状态、耗时每份数据只算一次（打字搜索、展开折叠不重算），卡片按它判断要不要重渲染。
  const views = useMemo(
    () => memberViews(selectedAgent ? payloadForAgent(payload, selectedAgent) : payload, [...ownGroups, ...(payload?.autoGroups ?? [])]),
    // minute 只用来触发重算。
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [payload, selectedAgent, ownGroups, minute],
  );
  const matchesGroup = (group: GatewayGroupEntry, identifier: string) => {
    if (!searching) return true;
    const fields = [group.name, identifier];
    for (const { model } of group.members) {
      const { view } = viewOf(views, model);
      fields.push(model, view.title, view.sub);
    }
    return matchesManagementQuery(fields, query);
  };
  const mine = ownGroups.filter((group) => matchesGroup(group, groupModelId(group.id)));
  const autos = (payload?.autoGroups ?? []).filter((group) => matchesGroup(group, prettyModelName(group.name)));
  const showAutoSection = !searching || (autoOn && autos.length > 0);

  const saveMine = (id: string, patch: GroupSettingsPatch) => {
    void run(`group:${id}`, "save_gateway_group_settings", {
      settings: { id, ...patch },
      agent,
    }, t("保存组"), true);
  };
  const saveAuto = (group: AutoGroupEntry, patch: AutoGroupSettingsPatch) =>
    run(`auto:${group.id}`, "save_gateway_auto_group_settings", {
      model: group.name,
      settings: patch,
    }, t("保存自动组"), true);
  const syncAutoGroupOrder = async () => {
    if (orderSyncScope.total === 0) return;
    const message = orderSyncScope.inactive === 0
      ? tf("将清空 {0} 个自动组的自定义成员顺序，恢复按共享供应商顺序排列。权重、路由方式、会话固定等设置会保留，之后调整供应商顺序或新增供应商时也会继续自动跟随。", [orderSyncScope.total])
      : orderSyncScope.visible > 0
        ? tf("将清空 {0} 个自动组的自定义成员顺序（含 {1} 条当前未显示的模型记录），恢复按共享供应商顺序排列。权重、路由方式、会话固定等设置会保留，之后调整供应商顺序或新增供应商时也会继续自动跟随。", [orderSyncScope.total, orderSyncScope.inactive])
        : tf("将清空 {0} 条当前未显示的自动组自定义成员顺序记录，恢复按共享供应商顺序排列。权重、路由方式、会话固定等设置会保留，之后调整供应商顺序或新增供应商时也会继续自动跟随。", [orderSyncScope.total]);
    const ok = await appConfirm(message, { title: t("按供应商顺序同步"), confirmText: t("同步") });
    if (ok) await run("auto:sync-order", "sync_gateway_auto_groups_to_provider_order", {}, t("按供应商顺序同步"));
  };
  const remove = async (group: GatewayGroupEntry) => {
    const message = group.sharedWith?.length
      ? tf("删除共享组「{0}」？{1} 也将失去这个组，引用它的模型可能不可用。", [group.name, group.sharedWith.map(agentName).join(", ")])
      : tf("删除组「{0}」？引用它的其它组会去掉这个成员。", [group.name]);
    const ok = await appConfirm(message, { title: t("删除组"), confirmText: t("删除"), danger: true });
    if (ok) await run(`group:${group.id}`, "delete_gateway_group", { id: group.id, agent }, t("删除组"));
  };

  return (
    <>
      <RoutingBar viewSwitch={viewSwitch}>
        <div className="gw-routing-unified" title={t("开启后所有 Agent 共用同一套模型配置；关闭后恢复按 Agent 的独立配置。")}>
          <span>{t("统一路由")}</span>
          <Switch
            disabled={busy !== null || !payload}
            label={t("统一路由")}
            on={unified}
            onToggle={() => void run("routing:unified", "save_gateway_unified_routing", { enabled: !unified }, t("统一路由"), true)}
          />
        </div>
        {!unified && agentViews.length ? <RoutingAgentSelect current={current} onChange={setAgentPick} views={agentViews} /> : null}
        {/* 有组或正在搜索时显示搜索框；自动建组开关在「自动组」标题行右侧。 */}
        {hasAnyGroups || query ? (
          <CxSearch className="cx-search gw-models-search" onQuery={setQuery} placeholder={t("搜索组或模型")} query={query} />
        ) : null}
        <button className="cx-primary" disabled={busy !== null || !payload} onClick={() => setEditing({ agent: selectedAgent, group: null })} type="button">
          <Plus />
          {t("新建组")}
        </button>
      </RoutingBar>
      {current && !current.customized && payload?.groups.length ? (
        <p className="gw-muted gw-routing-shared-hint">
          {tf("{0} 首次修改时会复制旧版共用组。其他 Agent 共享来的组仍跟随源组更新。", [current.name])}
        </p>
      ) : null}

      {!payload ? <CxCard><CxLoading /></CxCard> : null}

      {payload && searching && !mine.length && !showAutoSection ? (
        <CxCard>
          <CxEmpty title={t("没有匹配的组")}>
            <button className="cx-secondary" onClick={() => setQuery("")} type="button">{t("清除搜索")}</button>
          </CxEmpty>
        </CxCard>
      ) : null}
      {payload && (!searching || mine.length > 0) ? (
        <SectionLabel>
          <span title={t("组让 Agent 把几个模型当成一个来选：按什么方式先试哪个、同一会话要不要固定、出错换谁，都在卡片上改。Agent 里以 group/<id> 出现。")}>{t("我的组")}</span><em>{mine.length}</em>
        </SectionLabel>
      ) : null}
      {payload && !searching && mine.length === 0 ? (
        <div className="gw-card gw-empty">
          <strong>{t("还没有自己建的组")}</strong>
          <span>{t("比如把两家的同一个模型编成「依次」组：第一家出错自动换第二家；或者把几个便宜模型编成「轮换」组分摊用量。")}</span>
          <button className="cx-secondary" disabled={busy !== null} onClick={() => setEditing({ agent: selectedAgent, group: null })} type="button">
            <Plus />
            {t("新建组")}
          </button>
        </div>
      ) : null}
      {mine.map((group) => {
        const source = current?.sharedFrom?.[group.id];
        const received = typeof source === "string";
        return (
          <GroupCard
            busy={busy}
            group={group}
            key={`${agent}:${source}:${group.id}`}
            source={received ? agentName(source) : undefined}
            sharedWith={group.sharedWith?.map(agentName).join(", ")}
            onChange={(patch) => saveMine(group.id, patch)}
            onDelete={() => void remove(group)}
            onEdit={() => {
              if (received) setAgentPick(source);
              setEditing({ agent: received ? source : selectedAgent, group });
            }}
            onReorder={(models) => run(`group:${group.id}`, "reorder_gateway_group_members", { id: group.id, models, agent }, t("调整顺序"), true)}
            onToggleEnabled={() => void run(`group:${group.id}`, "set_gateway_group_enabled", { id: group.id, enabled: Boolean(group.disabled), agent }, t("保存组"), true)}
            unavailable={unavailable}
            views={views}
          />
        );
      })}

      {payload && showAutoSection ? (
        <SectionLabel
          aside={(
            <>
              {autoOn && orderSyncScope.total > 0 ? (
                <button
                  className="gw-text-button"
                  disabled={busy !== null}
                  onClick={() => void syncAutoGroupOrder()}
                  title={t("清空所有自动组的自定义成员顺序，恢复按共享供应商顺序排列")}
                  type="button"
                >
                  <RefreshCw aria-hidden="true" className="h-3.5 w-3.5" />
                  {t("按供应商顺序同步")}
                </button>
              ) : null}
              <div className="gw-models-auto" title={t("多家都有的模型自动成一个组：Agent 选不带供应商的模型名时走它。关掉后只列出你建的组，不带供应商的模型名按共享供应商的顺序依次尝试。")}>
                <span>{t("自动建组")}</span>
                <Switch
                  disabled={busy !== null || !payload}
                  label={t("自动建组")}
                  on={autoOn}
                  onToggle={() => void run("auto-models", "save_gateway_auto_models", { enabled: !autoOn }, t("自动建组"), true)}
                />
              </div>
            </>
          )}
        >
          {searching ? t("自动组") : (
            <button aria-expanded={autosShown} className="cx-section-toggle" onClick={() => setAutosOpen(!autosShown)} title={t("多家都有的模型自动成组，Agent 选不带供应商的模型名时走它")} type="button">
              <ChevronRight aria-hidden="true" className="h-3.5 w-3.5" />
              {t("自动组")}
            </button>
          )}
          <em>{autos.length}</em>
        </SectionLabel>
      ) : null}
      {!showAutoSection || !autosShown ? null : <>
      {payload && !autoOn ? (
        <div className="gw-card gw-empty">
          <strong>{t("自动建组已关闭")}</strong>
          <span>{t("打开后，多家都有的模型会自动成一个组；不带供应商的模型名现在按共享供应商的顺序依次尝试。")}</span>
        </div>
      ) : null}
      {payload && autoOn && autos.length === 0 ? (
        <div className="gw-card gw-empty">
          <strong>{t("还没有多家都有的模型")}</strong>
          <span>{t("两家以上的供应商都提供同一个模型时，这里会自动多出一个组。")}</span>
        </div>
      ) : null}
      {autoOn
        ? autos.map((group) => (
          <GroupCard
            auto
            busy={busy}
            group={group}
            key={group.id}
            onChange={(patch) => void saveAuto(group, patch)}
            onReorder={(models) => run(`auto:${group.id}`, "reorder_gateway_auto_group_members", { model: group.name, models }, t("调整顺序"), true)}
            onReset={group.customized ? () => void run(`auto:${group.id}`, "save_gateway_auto_group", { model: group.name, settings: {} }, t("恢复默认"), true) : undefined}
            onToggleEnabled={() => void run(`auto:${group.id}`, "set_gateway_auto_group_enabled", { model: group.name, enabled: group.hidden }, t("保存自动组"), true)}
            onWeightChange={(model, weight) => saveAuto(group, { memberWeights: { [model]: weight } })}
            views={views}
          />
        ))
        : null}
      </>}

      {editing ? (
        <GroupEditor
          owner={current}
          agentViews={unified ? [] : agentViews}
          busy={busy}
          group={editing.group}
          targetChanged={targetChanged}
          onCancel={() => setEditing(null)}
          onManageProviders={onManageProviders ? () => onManageProviders(selectedAgent) : undefined}
          onSave={async (input) => {
            if (targetChanged || busy !== null) return;
            // 编辑器不管「隐藏成员」和手动选中的成员：沿用卡片上已有的。
            const previous = editing.group;
            const group = { ...input, hideMembers: previous?.hideMembers ?? false, pick: previous?.pick ?? "" };
            if (await run("group:save", "save_gateway_group", { group, agent, original: previous }, t("保存组"))) setEditing(null);
          }}
          payload={editorPayload}
          unavailable={unavailable}
        />
      ) : null}
    </>
  );
}

const NO_UNAVAILABLE: Record<string, string> = {};

/** 模型组按 Agent 各自一份（#2972）：一个下拉选当前编辑哪个 Agent 的，已接入的排在前面，没接入的在选项里注明。 */
function RoutingAgentSelect({ views, current, onChange }: { views: AgentGroupsView[]; current: AgentGroupsView | null; onChange: (agent: string) => void }) {
  const ordered = [...views.filter((view) => view.connected), ...views.filter((view) => !view.connected)];
  return (
    <AppSelect
      className="gw-routing-agent"
      label={t("按 Agent 编辑模型组")}
      onChange={onChange}
      options={ordered.map((view) => ({
        value: view.agent,
        label: <span className="gw-routing-agent-label"><AgentGlyph agent={view.agent} />{view.name}</span>,
        hint: view.connected ? undefined : view.customized ? t("没接入，单独配置过模型组") : t("没接入"),
      }))}
      title={t("按 Agent 编辑模型组")}
      value={current?.agent ?? ""}
    />
  );
}

/** 组成员（和图像输入模型）在路由页上要显示的东西；`key` 是它们的指纹，卡片据此判断有没有变。 */
type MemberView = {
  target: { entry: GatewayPoolEntry; model: string } | null;
  view: ModelView;
  status: MemberStatus | null;
  speed: number | null;
  key: string;
};

/** 一次算好所有组用到的模型：每个成员只扫一遍共享供应商、健康和活动数据。 */
function memberViews(payload: GatewayPayload | null, groups: GatewayGroupEntry[]): Map<string, MemberView> {
  const views = new Map<string, MemberView>();
  const add = (model: string) => {
    if (!model || views.has(model)) return;
    const target = memberTarget(payload, model);
    const view = modelDisplay(payload, model);
    const status = target ? dispatchStatus(payload, target.entry.id, target.model) : null;
    const speed = target ? speedOf(payload, target.entry.id, target.model) : null;
    const key = JSON.stringify([target ? [target.entry.id, target.entry.name, target.entry.baseUrl, target.entry.quota ?? null, target.model] : null, view, status, speed]);
    views.set(model, { target, view, status, speed, key });
  };
  for (const group of groups) {
    for (const member of group.members) add(member.model);
    add(group.imageInputModel ?? "");
  }
  return views;
}

const EMPTY_VIEW: ModelView = { title: "", sub: "", group: false };

function viewOf(views: Map<string, MemberView>, model: string): MemberView {
  return views.get(model) ?? { target: null, view: { ...EMPTY_VIEW, title: model }, status: null, speed: null, key: "" };
}

/** 卡片只在组本身、它用到的成员状态或 busy 变了时重渲染（回调每次都是新的，但只依赖组和 run，不比较）。 */
function sameGroupCard(previous: GroupCardProps, next: GroupCardProps): boolean {
  if (previous.source !== next.source || previous.sharedWith !== next.sharedWith) return false;
  if (previous.busy !== next.busy || previous.auto !== next.auto || Boolean(previous.onReset) !== Boolean(next.onReset) || Boolean(previous.onWeightChange) !== Boolean(next.onWeightChange)) return false;
  if (previous.unavailable !== next.unavailable && JSON.stringify(previous.unavailable ?? {}) !== JSON.stringify(next.unavailable ?? {})) return false;
  if (previous.group !== next.group && JSON.stringify(previous.group) !== JSON.stringify(next.group)) return false;
  if (previous.views === next.views) return true;
  const models = [...next.group.members.map((member) => member.model), next.group.imageInputModel ?? ""];
  return models.every((model) => previous.views.get(model)?.key === next.views.get(model)?.key);
}

type GroupCardProps = {
  group: GatewayGroupEntry;
  source?: string;
  sharedWith?: string;
  views: Map<string, MemberView>;
  /** 成员 → 对当前 Agent 用不了的原因（#2972）；自动组没有。 */
  unavailable?: Record<string, string>;
  busy: string | null;
  auto?: boolean;
  onChange: (patch: GroupSettingsPatch) => void;
  onEdit?: () => void;
  onDelete?: () => void;
  onReorder: (models: string[]) => Promise<boolean>;
  onToggleEnabled: () => void;
  onReset?: () => void;
  onWeightChange?: (model: string, weight: number) => Promise<boolean>;
};

const routeMemberCollision: CollisionDetection = (args) =>
  args.pointerCoordinates ? pointerWithin(args) : closestCenter(args);

/** 一张组卡片：标题（名字、Agent 里怎么选它）、路由方式、会话固定、成员列表（状态、额度、耗时）、隐藏成员。 */
const GroupCard = memo(function GroupCard({
  group,
  source,
  sharedWith,
  views,
  unavailable = NO_UNAVAILABLE,
  busy,
  auto = false,
  onChange,
  onEdit,
  onDelete,
  onReorder,
  onToggleEnabled,
  onReset,
  onWeightChange,
}: GroupCardProps) {
  const [sorting, setSorting] = useState(false);
  const [pendingOrder, setPendingOrder] = useState<string[] | null>(null);
  const manual = group.mode === "manual";
  const imageBlocked = group.imageInputModel && unavailable[group.imageInputModel.trim()];
  const picked = manual ? (group.members.find((member) => member.model.toLowerCase() === (group.pick ?? "").toLowerCase()) ?? group.members[0])?.model : "";
  const sortable = !source && canReorderGroupMembers(group);
  const orderLocked = busy !== null || pendingOrder !== null;
  const disabled = orderLocked || sorting;
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 4 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );
  const finishDrag = async ({ active, over }: DragEndEvent) => {
    setSorting(false);
    if (orderLocked) return;
    const models = groupMemberDropOrder(group, String(active.id), over ? String(over.id) : null);
    if (!models) return;
    setPendingOrder(models);
    try {
      await onReorder(models);
    } finally {
      setPendingOrder(null);
    }
  };
  const members = (pendingOrder && orderGroupMembers(group.members, pendingOrder)) ?? group.members;
  const memberKeys = groupMemberKeys(members);
  const memberList = (
    <ol className="gw-route-members" data-manual={manual} data-sortable={sortable}>
      {members.map((member, index) => (
        <RouteMember
          disabled={orderLocked || Boolean(source)}
          id={memberKeys[index]}
          index={index}
          key={memberKeys[index]}
          manual={manual}
          member={member}
          mode={group.mode}
          onPick={() => onChange({ pick: member.model })}
          onWeightChange={onWeightChange ? (weight) => onWeightChange(member.model, weight) : undefined}
          picked={picked === member.model}
          sortable={sortable}
          unavailable={unavailable[member.model.trim()]}
          view={viewOf(views, member.model)}
        />
      ))}
      {members.length === 0 ? <li className="gw-route-member-empty">{t("没有成员")}</li> : null}
    </ol>
  );
  return (
    <section className="gw-card gw-route-group" data-auto={auto}>
      <header className="gw-route-group-head">
        <span className="gw-route-group-icon">{auto ? <Shuffle className="h-4 w-4" /> : <Waypoints className="h-4 w-4" />}</span>
        <div className="gw-route-group-title">
          <strong>{auto ? prettyModelName(group.name) : group.name}</strong>
          <code className="gw-chip" title={auto ? t("Agent 里选这个名字就走这个组") : t("模型组")}>{auto ? group.name : `${GROUP_MODEL_PREFIX}${group.id}`}</code>
          {source ? <span className="gw-pill gw-pill-outline">{tf("来自 {0}", [source])}</span> : sharedWith ? (
            <span className="gw-pill gw-pill-outline gw-shared-with" title={sharedWith}>{tf("共享给 {0}", [sharedWith])}</span>
          ) : null}
          {auto ? <span className="gw-pill gw-pill-outline">{t("自动")}</span> : null}
          {auto && (group as AutoGroupEntry).orderCustomized ? (
            <span className="gw-pill gw-pill-outline" title={t("已单独调整成员顺序，不会自动跟随共享供应商顺序")}>{t("自定义顺序")}</span>
          ) : null}
          {!auto && group.imageInputModel ? (
            <span className="gw-pill gw-pill-outline" data-tone={imageBlocked ? "warning" : undefined} title={tf("请求里带图片时改发给 {0}", [viewOf(views, group.imageInputModel).view.title])}>
              {t("图像输入")}{imageBlocked ? ` · ${t(imageBlocked)}` : ""}
            </span>
          ) : null}
        </div>
        {source ? (
          <div className="gw-route-group-controls">
            <span className="gw-muted">{group.disabled ? t("模型组已停用") : t(groupModeLabel(group.mode))}</span>
            <button className="cx-secondary" disabled={disabled} onClick={onEdit} type="button">{tf("到 {0} 编辑", [source])}</button>
          </div>
        ) : <>
          <div className="gw-route-group-controls">
            <AppSelect
              disabled={disabled}
              label={t("路由方式")}
              onChange={(mode) => onChange({ mode })}
              options={MODE_OPTIONS.map((mode) => ({ value: mode, label: t(groupModeLabel(mode)), hint: t(groupModeDescription(mode)) }))}
              size="sm"
              value={group.mode}
            />
            <AppSelect
              disabled={disabled || manual}
              label={t("会话固定")}
              onChange={(sticky) => onChange({ sticky })}
              options={STICKY_OPTIONS.map((sticky) => ({ value: sticky, label: t(groupStickyLabel(sticky)), hint: t(groupStickyDescription(sticky)) }))}
              size="sm"
              title={manual ? t("手动模式只用选中的那个成员，不需要会话固定") : undefined}
              value={group.sticky ?? "cache"}
            />
            {/* 次要操作收进三点菜单。 */}
            <Menu label={t("组操作")}>
              <MenuItem checked={group.hideMembers === true} disabled={disabled} onClick={() => onChange({ hideMembers: !group.hideMembers })}>
                <span title={t("打开后，组里的模型不再单独出现在 Agent 的模型列表里，只能通过这个组来选；直接写名字仍然能用。")}>{t("隐藏成员")}</span>
              </MenuItem>
              {onEdit ? <MenuItem disabled={disabled} onClick={onEdit}>{t("编辑")}</MenuItem> : null}
              {onReset ? <MenuItem disabled={disabled} onClick={onReset}><span title={t("回到依次、缓存期内固定、不隐藏成员")}>{t("恢复默认")}</span></MenuItem> : null}
              {onDelete ? <MenuItem danger disabled={disabled} onClick={onDelete}>{t("删除")}</MenuItem> : null}
            </Menu>
          </div>
          <span className="gw-route-group-switch" title={t("启用模型组")}>
            <Switch label={tf("启用模型组 {0}", [group.name])} pending={disabled} on={auto ? !(group as AutoGroupEntry).hidden : !group.disabled} onToggle={onToggleEnabled} />
          </span>
        </>}
      </header>
      {sortable ? (
        <DndContext collisionDetection={routeMemberCollision} onDragCancel={() => setSorting(false)} onDragEnd={finishDrag} onDragStart={() => setSorting(true)} sensors={sensors}>
          <SortableContext items={memberKeys} strategy={verticalListSortingStrategy}>
            {memberList}
          </SortableContext>
        </DndContext>
      ) : memberList}
    </section>
  );
}, sameGroupCard);

/** 组里的一个成员：先后 / 手动选中、供应商与模型、状态、额度、平均耗时。 */
function RouteMember({
  id,
  member,
  index,
  mode,
  manual,
  picked,
  sortable,
  view: { target, view, status, speed },
  unavailable,
  disabled,
  onPick,
  onWeightChange,
}: {
  id: string;
  member: GroupMember;
  index: number;
  mode: GroupMode;
  manual: boolean;
  picked: boolean;
  sortable: boolean;
  view: MemberView;
  /** 对当前 Agent 用不了的原因（#2972）：成员留着、不参与调用，不能选；供应商恢复后自动可用。 */
  unavailable?: string;
  disabled: boolean;
  onPick: () => void;
  onWeightChange?: (weight: number) => Promise<boolean>;
}) {
  const [weightText, setWeightText] = useState<string | null>(null);
  const [pendingWeight, setPendingWeight] = useState<number | null>(null);
  const cancelWeightRef = useRef(false);
  useEffect(() => {
    if (mode !== "weighted") setWeightText(null);
  }, [mode]);
  const commitWeight = async (raw: string | null) => {
    setWeightText(null);
    if (raw === null || !onWeightChange) return;
    const parsed = parseWeight(raw);
    const next = parsed === null ? null : Math.min(parsed, 0xffff_ffff);
    if (next === null || next === member.weight) return;
    setPendingWeight(next);
    try {
      await onWeightChange(next);
    } finally {
      setPendingWeight(null);
    }
  };
  const { attributes, listeners, setNodeRef, setActivatorNodeRef, transform, transition, isDragging } = useSortable({
    id,
    disabled: !sortable || disabled,
  });
  const quota = target?.entry.quota ?? null;
  const name = target ? maskAccountName(shortProviderName(target.entry.name)) : view.title;
  const body = (
    <>
      {sortable ? (
        <button
          {...attributes}
          {...listeners}
          aria-label={tf("拖动调整 {0} 的先后", [name])}
          className="gw-icon-button gw-route-member-grip"
          ref={setActivatorNodeRef}
          title={t("调整顺序")}
          type="button"
        >
          <GripVertical aria-hidden="true" className="h-4 w-4" />
        </button>
      ) : null}
      <span className="gw-route-member-mark">
        {manual ? <i className="gw-radio-dot" data-on={picked} /> : <i>{mode === "inOrder" || mode === "rotate" || mode === "usage" || mode === "fast" ? index + 1 : "·"}</i>}
      </span>
      {target ? <Avatar baseUrl={target.entry.baseUrl} name={target.entry.name} size="sm" /> : view.group ? <Waypoints className="gw-picker-glyph h-4 w-4" /> : <Shuffle className="gw-picker-glyph h-4 w-4" />}
      <span className="gw-route-member-name">
        <strong>{name}</strong>
        <small>{target ? prettyModelName(target.model) : view.group ? view.sub : member.model}</small>
      </span>
      {mode === "weighted" ? (
        onWeightChange ? (
          <label className="gw-inline-field gw-route-member-weight gw-route-member-weight-editor">
            <span>{t("权重")}</span>
            <input
              className="gw-inline-input gw-weight-input"
              disabled={disabled || pendingWeight !== null || Boolean(unavailable)}
              min={1}
              onBlur={() => {
                if (cancelWeightRef.current) {
                  cancelWeightRef.current = false;
                  setWeightText(null);
                  return;
                }
                void commitWeight(weightText);
              }}
              onChange={(event) => setWeightText(event.currentTarget.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter") {
                  event.preventDefault();
                  event.currentTarget.blur();
                } else if (event.key === "Escape") {
                  event.preventDefault();
                  cancelWeightRef.current = true;
                  setWeightText(null);
                  event.currentTarget.blur();
                }
              }}
              type="number"
              value={weightText ?? String(pendingWeight ?? member.weight)}
            />
          </label>
        ) : (
          <span className="gw-route-member-weight">{tf("权重 {0}", [member.weight])}</span>
        )
      ) : null}
      {unavailable ? (
        <span className="gw-route-member-status" data-state="unavailable" title={t("这个成员留在组里，但不参与调用；供应商恢复后自动可用")}>
          <XCircle aria-hidden="true" className="h-3.5 w-3.5" />
          {t(unavailable)}
        </span>
      ) : status ? <span className="gw-route-member-status" data-state={status.state}><MemberStatusLabel status={status} /></span> : null}
      {quota ? <QuotaBadge quota={quota} /> : null}
      {speed !== null ? <small className="gw-route-member-speed" title={t("最近的平均首包耗时")}>{formatElapsed(speed)}</small> : null}
    </>
  );
  return (
    <li
      className="gw-route-member"
      data-dragging={isDragging || undefined}
      data-picked={picked}
      data-state={unavailable ? "unavailable" : status?.state ?? "idle"}
      ref={sortable ? setNodeRef : undefined}
      style={sortable ? { transform: DndCSS.Translate.toString(transform && { ...transform, x: 0 }), transition } : undefined}
    >
      {manual ? (
        <button className="gw-route-member-row" disabled={disabled || picked || Boolean(unavailable)} onClick={onPick} title={unavailable ? t(unavailable) : picked ? t("正在用这一个") : t("改成只用这一个")} type="button">{body}</button>
      ) : (
        <div className="gw-route-member-row">{body}</div>
      )}
    </li>
  );
}


/** 图像输入下拉里「选择其他模型…」这一项的值（不会被存下）。 */
const IMAGE_INPUT_PICK = "\u0000pick";

/** 图像输入下拉的选项：跟随默认、组里的成员（通配符除外）、已选的非成员模型、从池里另选。 */
function imageInputOptions(payload: GatewayPayload | null, members: GroupMember[], current: string) {
  const option = (model: string, hint: string) => {
    const view = modelDisplay(payload, model);
    return { value: model, label: view.title, hint: view.sub ? `${view.sub} · ${hint}` : hint };
  };
  const listed = members.filter((member) => !isPattern(member.model));
  const options = [
    { value: "", label: t("跟随默认"), hint: t("图片能力取各成员的交集") },
    ...listed.map((member) => option(member.model, t("组内成员"))),
  ];
  if (current && !listed.some((member) => member.model === current)) options.push(option(current, t("不在组里")));
  options.push({ value: IMAGE_INPUT_PICK, label: t("选择其他模型…"), hint: t("从共享供应商里选一个收图的模型") });
  return options;
}

/**
 * 「按模型批量添加」浮层（#2823）：先选模型，再勾选提供它的供应商，一次加进组里。
 * 加完回到模型列表接着选下一个模型，浮层不关；已经在组里的那几家不能重复勾选。
 */
function BatchMemberPicker({ payload, members, onAdd, onManageProviders }: { payload: GatewayPayload | null; members: GroupMember[]; onAdd: (models: string[]) => void; onManageProviders?: () => void }) {
  const [query, setQuery] = useState("");
  const [model, setModel] = useState<string | null>(null);
  const [picked, setPicked] = useState<Set<string>>(() => new Set());
  const rows = useMemo(() => batchMemberRows(payload, members), [payload, members]);
  const listRef = useRef<HTMLDivElement>(null);
  const current = model === null ? null : rows.find((row) => row.model === model) ?? null;

  if (current) {
    const open = current.candidates.filter((candidate) => !candidate.added);
    const chosen = open.filter((candidate) => picked.has(candidate.providerId));
    const allPicked = open.length > 0 && chosen.length === open.length;
    return (
      <div className="gw-mp gw-batch">
        <div className="gw-mp-top">
          <div className="gw-batch-head">
            <button aria-label={t("返回")} className="gw-icon-button" onClick={() => setModel(null)} type="button"><ChevronLeft className="h-4 w-4" /></button>
            <span className="gw-mp-text">
              <strong>{prettyModelName(current.model)}</strong>
              <small>{current.model}</small>
            </span>
            <button
              className="gw-text-button"
              disabled={!open.length}
              onClick={() => setPicked(allPicked ? new Set() : new Set(open.map((candidate) => candidate.providerId)))}
              type="button"
            >
              {allPicked ? t("全不选") : t("全选")}
            </button>
          </div>
        </div>
        <div className="gw-mp-list">
          {current.candidates.map((candidate) => (
            <label className="gw-select-item" data-added={candidate.added} key={candidate.providerId}>
              <input
                checked={candidate.added || picked.has(candidate.providerId)}
                disabled={candidate.added}
                onChange={() => setPicked((previous) => {
                  const next = new Set(previous);
                  if (!next.delete(candidate.providerId)) next.add(candidate.providerId);
                  return next;
                })}
                type="checkbox"
              />
              <Avatar baseUrl={candidate.baseUrl} name={candidate.name} size="sm" />
              <span>{candidate.name}</span>
              {candidate.added ? <em>{t("已在组里")}</em> : null}
            </label>
          ))}
        </div>
        <div className="gw-mp-foot gw-batch-foot">
          <small className="gw-muted">{tf("已选 {0} / {1} 家", [chosen.length, open.length])}</small>
          <Button
            disabled={!chosen.length}
            onClick={() => {
              onAdd(chosen.map((candidate) => candidate.member));
              setModel(null);
            }}
            size="sm"
            type="button"
          >
            {tf("添加 {0} 个", [chosen.length])}
          </Button>
        </div>
      </div>
    );
  }

  const needle = query.trim().toLowerCase();
  const visible = needle
    ? rows.filter((row) => row.model.toLowerCase().includes(needle) || row.candidates.some((candidate) => candidate.name.toLowerCase().includes(needle)))
    : rows;
  const pick = (row: BatchMemberRow) => {
    setModel(row.model);
    setPicked(new Set(row.candidates.filter((candidate) => !candidate.added).map((candidate) => candidate.providerId)));
  };
  return (
    <div className="gw-mp gw-batch">
      <div className="gw-mp-top">
        <label className="gw-mp-search">
          <Search className="h-4 w-4" />
          <input
            autoFocus
            onChange={(event) => setQuery(event.currentTarget.value)}
            onKeyDown={(event) => {
              // ↓ 从搜索框进到列表的第一个模型。
              if (event.key === "ArrowDown" && listRef.current && moveOptionFocus(listRef.current, "Home")) event.preventDefault();
            }}
            placeholder={t("筛选模型或供应商…")}
            value={query}
          />
          <em>{tf("{0} 个", [visible.length])}</em>
        </label>
      </div>
      <div
        aria-label={t("按模型批量添加")}
        className="gw-mp-list"
        onKeyDown={(event) => { if (moveOptionFocus(event.currentTarget, event.key)) event.preventDefault(); }}
        ref={listRef}
        role="listbox"
      >
        {visible.length === 0 ? (
          <div className="gw-empty">
            {rows.length ? t("没有匹配的模型") : (
              <>
                <span>{t("还没有可用的供应商，请先到对应 Agent 的「供应商」页添加。")}</span>
                {onManageProviders ? (
                  <button className="cx-secondary" onClick={onManageProviders} type="button">{t("前往添加供应商")}</button>
                ) : null}
              </>
            )}
          </div>
        ) : null}
        {visible.map((row) => {
          const added = row.candidates.filter((candidate) => candidate.added).length;
          return (
            <div
              className="gw-mp-item"
              key={row.model}
              onClick={() => pick(row)}
              onKeyDown={(event) => {
                if (event.key === "Enter" || event.key === " ") {
                  event.preventDefault();
                  pick(row);
                }
              }}
              role="option"
              aria-selected={false}
              tabIndex={0}
            >
              <span className="gw-mp-text">
                <strong title={row.model}>{prettyModelName(row.model)}</strong>
                <small>{row.candidates.map((candidate) => candidate.name).join(" · ")}</small>
              </span>
              <em className="gw-batch-count">{added ? tf("已加 {0} / {1} 家", [added, row.candidates.length]) : tf("{0} 家", [row.candidates.length])}</em>
              <ChevronRight className="gw-picker-glyph h-4 w-4" />
            </div>
          );
        })}
      </div>
    </div>
  );
}

/** 新建 / 编辑模型组：名称、模式、成员（池里的模型或别的组）、图像输入。 */
function GroupEditor({
  payload,
  group,
  targetChanged,
  busy,
  onSave,
  onCancel,
  onManageProviders,
  owner,
  agentViews,
  unavailable = NO_UNAVAILABLE,
}: {
  /** 编辑哪个 Agent 的路由组（#2972）：池里只剩它已接入、已打开的供应商。 */
  payload: GatewayPayload | null;
  owner: AgentGroupsView | null;
  agentViews: AgentGroupsView[];
  /** 已有成员 → 对这个 Agent 用不了的原因：保留但标出来，不能改权重。 */
  unavailable?: Record<string, string>;
  group: GatewayGroupEntry | null;
  targetChanged: boolean;
  busy: string | null;
  onSave: (input: { id: string; name: string; mode: GroupMode; sticky: GroupSticky; members: GroupMember[]; imageInputModel: string; sharedWith?: string[] }) => void;
  onCancel: () => void;
  onManageProviders?: () => void;
}) {
  const editingFor = owner?.name;
  const recipients = owner?.sharedFrom ? agentViews.filter((view) => view.agent !== owner.agent) : [];
  const [sharedWith, setSharedWith] = useState<string[]>(group?.sharedWith ?? []);
  const [name, setName] = useState(group?.name ?? "");
  const [mode, setMode] = useState<GroupMode>(group?.mode ?? "inOrder");
  const [sticky, setSticky] = useState<GroupSticky>(group?.sticky ?? "cache");
  const [pattern, setPattern] = useState("");
  const [members, setMembers] = useState<GroupMember[]>(group?.members.map((member) => ({ ...member })) ?? []);
  const [picking, setPicking] = useState(false);
  const addRef = useRef<HTMLButtonElement>(null);
  const [batching, setBatching] = useState(false);
  const batchRef = useRef<HTMLButtonElement>(null);
  // 图像输入（#3150）：空串跟随默认；可以选成员，也可以从池里另选一个收图的模型。
  const [imageInputModel, setImageInputModel] = useState(group?.imageInputModel ?? "");
  const [pickingImage, setPickingImage] = useState(false);
  const imageRef = useRef<HTMLDivElement>(null);
  // 改过就算未保存：Esc、点遮罩、关闭、取消都先确认再丢弃。「添加成员」浮层、模式下拉开着时 Esc 先关它们（Esc 栈）。
  const [initial] = useState(() => JSON.stringify([group?.name ?? "", group?.mode ?? "inOrder", group?.sticky ?? "cache", group?.members ?? [], group?.imageInputModel ?? "", group?.sharedWith ?? []]));
  const dirty = pattern.trim() !== "" || JSON.stringify([name, mode, sticky, members, imageInputModel, sharedWith]) !== initial;
  const titleId = useId();
  const { requestClose, confirmAction, backdropProps, dialogProps } = useModalShell<HTMLFormElement>({ onClose: onCancel, dirty, labelledBy: titleId });
  const manageProviders = onManageProviders ? () => void confirmAction(() => {
    onCancel();
    onManageProviders();
  }) : undefined;
  // 权重输入框正在编辑的原始文字（允许暂时为空），失焦时再规范成 ≥ 1 的整数。
  const [weightText, setWeightText] = useState<Record<number, string>>({});
  const move = (index: number, delta: number) => {
    const next = [...members];
    const [item] = next.splice(index, 1);
    next.splice(Math.max(0, Math.min(next.length, index + delta)), 0, item);
    setMembers(next);
  };
  const conflict = owner && groupShareConflict(agentViews, owner.agent, group?.id ?? "", name, sharedWith);
  const error = targetChanged ? t("设置版本已变化，草稿无法保存。请重新打开编辑。")
    : !name.trim() ? t("请填写模型组名称")
    : conflict ? tf("{0} 已有同名或同 ID 的组「{1}」(group/{2})。请改名、另建组或取消该选择。", [conflict.agent, conflict.group.name, conflict.group.id])
    : members.length === 0 ? t("模型组至少要有一个成员") : "";
  // 新建弹窗刚打开、用户还没动过表单时不直接亮红字，动过或编辑现有组时才显示校验错误。
  const visibleError = targetChanged || Boolean(group) || dirty ? error : "";
  const modes: Array<{ value: GroupMode; label: string }> = [
    { value: "inOrder", label: t("依次") },
    { value: "rotate", label: t("轮换") },
    { value: "weighted", label: t("按权重") },
    { value: "usage", label: t("额度优先") },
    { value: "fast", label: t("速度优先") },
    { value: "manual", label: t("手动") },
  ];
  const patternText = pattern.trim();
  const patternHits = isPattern(patternText) ? patternMatches(payload, patternText) : [];
  const addPattern = () => {
    if (!isPattern(patternText)) return;
    if (!members.some((member) => member.model === patternText)) setMembers([...members, { model: patternText, weight: 1 }]);
    setPattern("");
  };
  const imageOptions = imageInputOptions(payload, members, imageInputModel);
  const memberHint = mode === "inOrder"
    ? t("从上到下依次尝试")
    : mode === "usage" || mode === "fast"
      ? t("额度 / 速度相同时按列表顺序")
      : t("答不了时按列表顺序换下一个");
  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <form
        {...dialogProps}
        className="gw-modal gw-group-modal"
        onSubmit={(event) => {
          event.preventDefault();
          if (!error) onSave({ id: group?.id ?? "", name: name.trim(), mode, sticky, members, imageInputModel, sharedWith: owner?.sharedFrom ? sharedWith : undefined });
        }}
      >
        <header>
          <span className="gw-avatar gw-avatar-plus"><Waypoints className="h-4 w-4" /></span>
          <strong id={titleId}>
            {group ? tf("编辑 {0}", [group.name]) : t("新建模型组")}
            {editingFor ? <small className="gw-muted gw-editor-agent">{tf("· {0} 的模型组", [editingFor])}</small> : null}
          </strong>
          <button aria-label={t("关闭")} className="gw-icon-button" onClick={() => void requestClose()} type="button"><X className="h-4 w-4" /></button>
        </header>
        <div className="gw-modal-body">
          <label className="gw-field">
            <span>{t("名称")} <small>{group ? `${GROUP_MODEL_PREFIX}${group.id}` : ""}</small></span>
            <Input autoFocus data-autofocus onChange={(event) => setName(event.currentTarget.value)} placeholder={t("例如 日常编码")} value={name} />
          </label>
          {recipients.length ? (
            <div className="gw-field">
              <span>{t("共享给其他 Agent")}</span>
              <div aria-label={t("共享给其他 Agent")} className="gw-tabs gw-share-targets" role="group">
                {recipients.map(({ agent, name, connected }) => {
                  const selected = sharedWith.includes(agent);
                  return (
                    <button
                      aria-pressed={selected}
                      data-active={selected}
                      key={agent}
                      onClick={() => setSharedWith(selected ? sharedWith.filter((id) => id !== agent) : [...sharedWith, agent])}
                      title={connected ? undefined : t("还没接入本地服务")}
                      type="button"
                    >
                      <AgentGlyph agent={agent} />{name}
                      {selected ? <Check aria-hidden="true" className="h-3.5 w-3.5" /> : null}
                    </button>
                  );
                })}
              </div>
              <small className="gw-muted">{t("不选则仅当前 Agent 使用。源组的修改会同步给所选 Agent，各自跳过未接入或已关闭的供应商。")}</small>
            </div>
          ) : null}
          <div className="gw-field">
            <span>{t("模式")}</span>
            <div aria-label={t("模式")} className="gw-tabs gw-mode-tabs" onKeyDown={onTabListKeyDown} role="radiogroup">
              {modes.map((item) => (
                <button aria-checked={mode === item.value} data-active={mode === item.value} key={item.value} onClick={() => setMode(item.value)} role="radio" tabIndex={mode === item.value ? 0 : -1} type="button">
                  {item.label}
                </button>
              ))}
            </div>
            <small className="gw-muted">{t(groupModeDescription(mode))}</small>
          </div>
          <div className="gw-field">
            <span>{t("会话固定")}</span>
            <div aria-label={t("会话固定")} className="gw-tabs gw-mode-tabs" onKeyDown={onTabListKeyDown} role="radiogroup">
              {STICKY_OPTIONS.map((item) => (
                <button aria-checked={sticky === item} data-active={sticky === item} key={item} onClick={() => setSticky(item)} role="radio" tabIndex={sticky === item ? 0 : -1} type="button">
                  {t(groupStickyLabel(item))}
                </button>
              ))}
            </div>
            <small className="gw-muted">{t(groupStickyDescription(sticky))}</small>
          </div>
          <div className="gw-field">
            <span>{t("成员")} <small>{memberHint}</small></span>
            <div className="gw-member-list">
              {members.map((member, index) => {
                const view = modelDisplay(payload, member.model);
                const wildcard = isPattern(member.model);
                const hits = wildcard ? patternMatches(payload, member.model) : [];
                const blocked = unavailable[member.model.trim()];
                return (
                  <div className="gw-member-edit" data-pattern={wildcard} data-unavailable={blocked ? true : undefined} key={`${member.model}-${index}`}>
                    {blocked ? <XCircle aria-label={t("不可用")} className="gw-picker-glyph gw-member-unavailable-icon h-4 w-4" /> : wildcard ? <Asterisk className="gw-picker-glyph h-4 w-4" /> : view.group ? <Waypoints className="gw-picker-glyph h-4 w-4" /> : <Avatar name={view.sub || view.title} size="sm" />}
                    <span className="gw-member-edit-name">
                      <strong>{wildcard || blocked ? member.model : view.title}</strong>
                      {blocked ? (
                        <small className="gw-member-unavailable" title={t("这个成员留在组里，但不参与调用；供应商恢复后自动可用")}>{tf("不可用：{0}", [t(blocked)])}</small>
                      ) : wildcard ? (
                        <small title={hits.join("\n")}>{hits.length ? tf("通配符 · 现在匹配 {0} 个模型", [hits.length]) : t("通配符 · 现在没有匹配的模型")}</small>
                      ) : (
                        <small>{view.group ? view.sub : view.sub || t("池里还没有提供它的供应商")}</small>
                      )}
                    </span>
                    {mode === "weighted" ? (
                      <label className="gw-inline-field">
                        <span>{t("权重")}</span>
                        <input
                          className="gw-inline-input gw-weight-input"
                          disabled={Boolean(blocked)}
                          min={1}
                          onBlur={() => {
                            setWeightText((previous) => {
                              const next = { ...previous };
                              delete next[index];
                              return next;
                            });
                          }}
                          onChange={(event) => {
                            const text = event.currentTarget.value;
                            setWeightText((previous) => ({ ...previous, [index]: text }));
                            // 能读成数的就先记下；删空、输入到一半时保留原值，失焦后显示规范值。
                            const parsed = parseWeight(text);
                            if (parsed !== null) {
                              const next = [...members];
                              next[index] = { ...member, weight: parsed };
                              setMembers(next);
                            }
                          }}
                          type="number"
                          value={weightText[index] ?? String(member.weight)}
                        />
                      </label>
                    ) : null}
                    <button aria-label={t("上移")} className="gw-icon-button" disabled={index === 0} onClick={() => move(index, -1)} type="button"><ChevronUp className="h-4 w-4" /></button>
                    <button aria-label={t("下移")} className="gw-icon-button" disabled={index === members.length - 1} onClick={() => move(index, 1)} type="button"><ChevronDown className="h-4 w-4" /></button>
                    <button aria-label={t("移除")} className="gw-icon-button" onClick={() => setMembers(members.filter((_, position) => position !== index))} type="button"><X className="h-4 w-4" /></button>
                  </div>
                );
              })}
              <div className="gw-add-line">
                <button className="gw-add-row" onClick={() => setPicking(!picking)} ref={addRef} type="button">
                  <Plus className="h-4 w-4" />
                  {t("添加成员")}
                </button>
                <button
                  className="gw-add-row"
                  onClick={() => setBatching(!batching)}
                  ref={batchRef}
                  title={t("先选一个模型，再勾选提供它的供应商，一次加进组里")}
                  type="button"
                >
                  <ListChecks className="h-4 w-4" />
                  {t("按模型批量添加")}
                </button>
                <span className="gw-pattern-input">
                  <Asterisk aria-hidden className="h-3.5 w-3.5" />
                  <input
                    aria-label={t("通配符成员")}
                    onChange={(event) => setPattern(event.currentTarget.value)}
                    onKeyDown={(event) => {
                      if (event.key === "Enter") {
                        event.preventDefault();
                        addPattern();
                      }
                    }}
                    placeholder={t("通配符，如 openrouter/*:free")}
                    value={pattern}
                  />
                  {patternText ? (
                    <button className="gw-text-button strong" disabled={!isPattern(patternText)} onClick={addPattern} title={patternHits.slice(0, 20).join("\n")} type="button">
                      {isPattern(patternText) ? tf("添加（{0} 个）", [patternHits.length]) : t("要带 *")}
                    </button>
                  ) : null}
                </span>
              </div>
              <small className="gw-muted">{t("通配符按「供应商 id/模型」或模型名匹配，* 代表任意字符；上游新增的模型会自动算进来。")}</small>
              <Floating anchorRef={addRef} className="gw-model-popover" onClose={() => setPicking(false)} open={picking} width={520}>
                <ModelList
                  exclude={NO_EXCLUDE}
                  onManageProviders={manageProviders}
                  onPick={(item) => {
                    setPicking(false);
                    if (!members.some((member) => member.model === item.model)) setMembers([...members, { model: item.model, weight: 1 }]);
                  }}
                  payload={payload}
                  selectedModel=""
                  skipGroup={group?.id}
                />
              </Floating>
              <Floating anchorRef={batchRef} className="gw-model-popover" onClose={() => setBatching(false)} open={batching} width={420}>
                <BatchMemberPicker
                  members={members}
                  onAdd={(models) => setMembers(appendGroupMembers(members, models))}
                  onManageProviders={manageProviders}
                  payload={payload}
                />
              </Floating>
            </div>
          </div>
          <div className="gw-field">
            <span>{t("图像输入")}</span>
            <div ref={imageRef}>
              <AppSelect
                label={t("图像输入")}
                menuWidth={280}
                onChange={(value) => {
                  if (value === IMAGE_INPUT_PICK) setPickingImage(true);
                  else setImageInputModel(value);
                }}
                options={imageOptions}
                size="sm"
                value={imageInputModel}
              />
            </div>
            <small className="gw-muted">
              {imageInputModel
                ? t("请求里带图片（包括历史消息里的图片）时只发给它，它不可用就直接报错、不改发给其它成员；没有图片时照常按上面的方式路由。")
                : t("组的图片能力取各成员的交集：有一个成员不收图，Codex 就不让贴图。指定一个收图的模型后，带图片的请求改发给它。")}
            </small>
            <Floating anchorRef={imageRef} className="gw-model-popover" onClose={() => setPickingImage(false)} open={pickingImage} width={520}>
              <ModelList
                exclude={NO_EXCLUDE}
                onManageProviders={manageProviders}
                onPick={(item) => {
                  setPickingImage(false);
                  setImageInputModel(item.model);
                }}
                payload={payload}
                selectedModel={imageInputModel}
                skipGroup={group?.id}
              />
            </Floating>
          </div>
        </div>
        <footer>
          <span className="gw-error">{visibleError}</span>
          <Button onClick={() => void requestClose()} size="sm" type="button" variant="secondary">{t("取消")}</Button>
          <Button disabled={busy !== null || Boolean(error)} size="sm" type="submit">{busy ? t("保存中") : t("保存")}</Button>
        </footer>
      </form>
    </div>,
    document.body,
  );
}

/* —————————————————————— 网关 —————————————————————— */

type GatewayPortResult = { status: string; message: string } & Partial<GatewayPortInfo>;

/**
 * 「本地网关端口」（#3082）：端口和别的程序冲突时在这里换。只写持久化端口文件，
 * 重启 Codex++ 后才按新端口监听（运行中换端口会让连着旧端口的 Agent 一起断）。
 * 环境变量 CODEX_PLUS_PROTOCOL_PROXY_PORT 优先，设了就禁用输入。
 */
function GatewayPortRow({ notify }: { notify: Notify }) {
  const [info, setInfo] = useState<GatewayPortInfo | null>(null);
  const [text, setText] = useState("");
  const [saving, setSaving] = useState(false);
  const accept = (result: GatewayPortResult) => {
    if (typeof result.configuredPort !== "number") return;
    setInfo(result as GatewayPortInfo);
    setText(String(result.configuredPort));
  };
  useEffect(() => {
    let cancelled = false;
    void invoke<GatewayPortResult>("load_gateway_port")
      .then((result) => {
        if (!cancelled) accept(result);
      })
      .catch(() => undefined);
    return () => {
      cancelled = true;
    };
  }, []);
  if (!info) return null;
  const envLocked = info.envPort != null;
  const parsed = parseGatewayPort(text);
  const invalid = !envLocked && parsed === null;
  const dirty = parsed !== null && parsed !== info.configuredPort;
  const save = async () => {
    if (!dirty || saving || envLocked) return;
    setSaving(true);
    try {
      const result = await invoke<GatewayPortResult>("save_gateway_port", { port: parsed });
      if (result.status !== "ok") {
        await notify(t("保存本地服务端口失败"), result.message, "failed");
        return;
      }
      accept(result);
      await notify(t("本地服务端口已保存"), t("完全退出 Codex++（含托盘）后重新打开生效；走本地服务的 Agent 会在启动时改到新端口，没跟上的在「Agent 接入」里重新接入一次。"), "ok");
    } catch (error) {
      await notify(t("调用失败"), String(error), "failed");
    } finally {
      setSaving(false);
    }
  };
  const detail = envLocked
    ? tf("已由环境变量 CODEX_PLUS_PROTOCOL_PROXY_PORT 指定为 {0}，这里不能修改。", [info.envPort ?? ""])
    : invalid
      ? tf("端口要在 {0}–{1} 之间。", [MIN_GATEWAY_PORT, MAX_GATEWAY_PORT])
      : info.restartRequired && info.runningPort
        ? tf("已改为 {0}，当前仍在 {1} 上监听：需要重启 Codex++ 并重新接入 Agent 后生效。", [info.configuredPort, info.runningPort])
        : tf("和其它程序端口冲突时换一个（默认 {0}）。保存后需要重启 Codex++ 并重新接入 Agent 后生效。", [info.defaultPort]);
  return (
    <CxRow
      badges={info.restartRequired ? <CxBadge tone="warn">{t("待重启")}</CxBadge> : null}
      detail={detail}
      title={t("本地服务端口")}
      tooltip={t("Agent 配置里写的是这个端口。保存时会检测端口是否被占用；旧端口会被记住，旧配置里的地址仍认作 Codex++ 的地址。")}
    >
      <Input
        aria-invalid={invalid || undefined}
        aria-label={t("本地服务端口")}
        className="cx-set-input-port"
        disabled={envLocked || saving}
        inputMode="numeric"
        maxLength={5}
        onChange={(event) => setText(event.currentTarget.value)}
        onKeyDown={(event) => {
          if (event.key === "Enter") {
            event.preventDefault();
            void save();
          }
        }}
        value={text}
      />
      <button className="cx-secondary" disabled={!dirty || saving || envLocked} onClick={() => void save()} type="button">
        {saving ? t("保存中") : t("保存")}
      </button>
    </CxRow>
  );
}

function GatewayView({
  payload,
  busy,
  run,
  notify,
  extraSettings,
  onOpenCodexProviderSettings,
  defaultAdvancedOpen = false,
}: {
  payload: GatewayPayload | null;
  busy: string | null;
  run: Run;
  notify: Notify;
  extraSettings?: ReactNode;
  onOpenCodexProviderSettings?: (addDirectProvider?: boolean) => void;
  defaultAdvancedOpen?: boolean;
}) {
  // 刚复制的那一行，图标短暂换成对勾。
  const [copied, setCopied] = useState<string | null>(null);
  // 刚换过 token 的 Agent：那一行给个「复制新 token」，方便贴到手动填过 token 的地方。
  const [rotated, setRotated] = useState<string | null>(null);
  const serializedRedaction = useMemo(
    () => (payload?.gateway.redaction?.rules ?? [])
      .map((r) => (r.isRegex ? `regex:${r.pattern}` : r.pattern))
      .join("\n"),
    [payload?.gateway.redaction],
  );
  const [redactionText, setRedactionText] = useState(() => serializedRedaction);
  const lastSyncedRedactionRef = useRef(serializedRedaction);
  useEffect(() => {
    // 后台轮询返回的新对象引用若序列化内容没变，不要覆盖用户正在编辑的脱敏规则文本框。
    if (serializedRedaction !== lastSyncedRedactionRef.current) {
      lastSyncedRedactionRef.current = serializedRedaction;
      setRedactionText(serializedRedaction);
    }
  }, [serializedRedaction]);
  const { enabled: captureEnabled, pending: captureBusy } = useRequestCapture(payload?.gateway.bodyCapture);
  if (!payload) return null;
  const mode = payload.gateway.keyPolicy.mode;
  const disableOnAuthError = payload.gateway.keyPolicy.disableOnAuthError !== false;
  const restoreOnExit = payload.gateway.restoreOnExit;
  const modelSuffix = payload.gateway.modelSuffix !== false;
  const localDiscovery = payload.gateway.localLoginDiscovery === true;
  const responsesWebsocket = payload.gateway.responsesWebsocket === true;
  const websocketPresentation = codexWebsocketPresentation(
    responsesWebsocket,
    payload.codexWebsocketStatus,
    payload.relayProfilesEnabled,
  );
  const subagentFollow = payload.gateway.subagentModelFollowRequest === true;
  const redaction = payload.gateway.redaction ?? { enabled: false, builtinPatterns: true, rules: [] };
  const redactionEnabled = redaction.enabled === true;
  const toggleCapture = async () => {
    const next = !captureEnabled;
    try {
      if (!(await setRequestCapture(next))) return;
      await refreshGateway();
      await notify(t("报文抓包"), next ? t("已开启请求报文抓包。") : t("已关闭请求报文抓包。"), "ok");
    } catch (error) {
      await notify(t("报文抓包"), String(error), "failed");
    }
  };
  const saveRedaction = (nextEnabled: boolean, nextBuiltin: boolean, rawLines: string) => {
    const rules = rawLines
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter(Boolean)
      .map((line, index) => {
        const isRegex = line.startsWith("regex:");
        const pattern = isRegex ? line.slice(6).trim() : line;
        return { id: `rule-${index + 1}`, name: pattern.slice(0, 24), pattern, isRegex, enabled: true };
      });
    return run(
      "redaction",
      "save_gateway_redaction",
      { redaction: { enabled: nextEnabled, builtinPatterns: nextBuiltin, rules } },
      t("保存敏感数据脱敏设置"),
      true,
    );
  };
  const saveOptions = (keyRotation: string, restore: boolean, disableAuth = disableOnAuthError) =>
    void run("options", "save_gateway_options", { keyRotation, restoreOnExit: restore, disableOnAuthError: disableAuth }, t("保存本地服务选项"), true);
  const listen = `http://127.0.0.1:${payload.port}`;
  const copy = async (key: string, value: string) => {
    if (!await tryWriteClipboardText(value)) {
      setCopied(null);
      void notify(t("复制失败"), t("无法访问剪贴板，请手动复制。"), "warning");
      return;
    }
    setCopied(key);
    window.setTimeout(() => setCopied((current) => (current === key ? null : current)), 1500);
  };
  const copyButton = (key: string, value: string) => (
    <button aria-label={t("复制")} className="cx-set-icon-button" onClick={() => copy(key, value)} title={t("复制")} type="button">
      {copied === key ? <Check /> : <Copy />}
    </button>
  );
  // 换 token 后旧的立刻失效：先确认，写明谁要跟着改。
  const rotate = async (agent: string, name: string) => {
    const ok = await appConfirm(
      tf("旧 token 会立刻失效。{0} 的配置会自动换成新 token；手动填过旧 token 的地方（比如编辑器、脚本里的设置）要改成新的，正在运行的 {0} 可能要重启后才能继续。", [name]),
      { title: tf("更换 {0} 的 token？", [name]), confirmText: t("更换 token"), danger: true },
    );
    if (!ok) return;
    if (await run(`rotate:${agent}`, "rotate_gateway_token", { agent }, t("更换 token"))) setRotated(agent);
  };
  const keyRotationHint = mode === "roundRobin" ? t("每个请求换下一个 Key，用量更平均，但上游缓存命中会变低。") : t("同一会话固定一个 Key，出错才换；保住上游的提示词缓存。");
  const disableAuthHint = disableOnAuthError
    ? t("上游返回 401/403 认证错误时自动停用该 Key，直到更换 Key 或手动重置；适合多 Key 池快速避开失效密钥。")
    : t("401/403 认证错误不再停用 Key，仅短冷却 10 秒后自动恢复；适合自建中转偶发鉴权报错。");
  const tempDisabledCount = payload.health.keys.filter((item) => item.manuallyDisabled).length;
  const authDisabledCount = payload.health.keys.filter((item) => item.state === "disabled" && !item.manuallyDisabled).length;
  const coolingCount = payload.health.keys.filter((item) => item.state === "cooling").length;
  const breakerCount = payload.health.providers.filter((item) => item.breakerOpen).length;
  const hasKeyHealthIssues = tempDisabledCount + authDisabledCount + coolingCount + breakerCount > 0;
  const keyHealthSummaryParts = [
    tempDisabledCount ? tf("{0} 个临时停用", [tempDisabledCount]) : "",
    authDisabledCount ? tf("{0} 个认证停用", [authDisabledCount]) : "",
    coolingCount ? tf("{0} 个冷却中", [coolingCount]) : "",
    breakerCount ? tf("{0} 家熔断中", [breakerCount]) : "",
  ].filter(Boolean);
  const keyHealthHint = hasKeyHealthIssues
    ? tf("当前有 {0}；临时停用仅保存在内存中，重启后自动恢复，也可在此一键恢复全部 Key。", [keyHealthSummaryParts.join(" · ")])
    : t("全部 Key 状态正常；手动临时停用、冷却或异常停用仅保存在内存中，重启后自动恢复。");
  const restoreHint = restoreOnExit
    ? t("本地服务只在 Codex++ 运行时可用。退出时把 Agent 切回直连，下次启动再自动指回本地服务。")
    : t("Agent 一直指着本地服务：退出 Codex++ 后连不上，再打开就恢复。安装更新前照样会切回直连。");
  const suffixHint = modelSuffix
    ? t("多家都有的模型，在 Codex 的模型列表和输入框里显示成「GPT-6 Astra（ChatGPT Pro）」，自动组显示「（自动）」。")
    : t("只显示模型名「GPT-6 Astra」，看不出是哪一家；Codex 选择器里仍按供应商分组。");
  const discoveryHint = localDiscovery
    ? t("读取 Kiro、Cursor、Gemini CLI、Devin、Droid、Command Code 本机的登录文件，供应商页提示可以导入；不读钥匙串，导入前不会加进共享供应商。")
    : t("关着时不读其它客户端的登录文件。打开后，本机已登录的 Kiro、Cursor 等账号会在供应商页提示导入。");
  // 合并为单张「本地服务选项」卡片：监听地址、端口、轮换和退出恢复放前面；其余高级开关、新旧共用参数与各 Agent 接入地址收进折叠区。
  return (
    <CxSection title={t("本地服务选项")}>
      <CxCard>
        <CxRow
          badges={<CxBadge tone={payload.helperRunning ? "ok" : "warn"}>{payload.helperRunning ? t("运行中") : t("未运行")}</CxBadge>}
          detail={<code className="cx-set-path">{listen}</code>}
          icon={<Waypoints />}
          title={t("监听地址")}
          tooltip={t("只监听本机；各 Agent 用自己的路径和 token 接入。")}
        >
          {copyButton("listen", listen)}
        </CxRow>
        <GatewayPortRow notify={notify} />
        <GatewayProxyProfilesPanel notify={notify} />
        <CxRow detail={keyRotationHint} title={t("多 Key 轮换")}>
          <AppSelect
            className="cx-set-select"
            disabled={busy !== null}
            label={t("多 Key 轮换")}
            onChange={(next) => saveOptions(next, restoreOnExit)}
            options={[
              { value: "sticky", label: t("会话粘性（推荐）"), hint: t("同一会话固定一个 Key，出错才换") },
              { value: "roundRobin", label: t("逐请求轮换"), hint: t("每个请求换下一个 Key") },
            ]}
            size="sm"
            value={mode}
          />
        </CxRow>
        <CxRow detail={disableAuthHint} title={t("认证失败时自动停用 Key")}>
          <Switch
            pending={busy !== null}
            label={t("认证失败时自动停用 Key")}
            on={disableOnAuthError}
            onToggle={() => saveOptions(mode, restoreOnExit, !disableOnAuthError)}
          />
        </CxRow>
        <CxRow detail={keyHealthHint} title={t("Key 运行状态")}>
          <button
            className="cx-secondary"
            disabled={busy !== null || !hasKeyHealthIssues}
            onClick={() => void run("reset-all-keys", "reset_all_gateway_key_health", undefined, t("恢复全部 Key"))}
            type="button"
          >
            {t("恢复全部 Key")}
          </button>
        </CxRow>
        <CxRow detail={restoreHint} title={t("退出 Codex++ 时恢复直连")}>
          <Switch pending={busy !== null} label={t("退出 Codex++ 时恢复直连")} on={restoreOnExit} onToggle={() => saveOptions(mode, !restoreOnExit)} />
        </CxRow>
        <details className="cx-set-disclosure" open={defaultAdvancedOpen || undefined}>
          <summary>
            {t("连接与接入地址")}
            {websocketPresentation.summaryAlert ? <CxBadge tone="warn">{t("WebSocket 未生效")}</CxBadge> : null}
            <span className="cx-set-summary-hint">{t("模型后缀 · WebSocket · 超时 · 接入地址")}</span>
          </summary>
          <CxRow detail={suffixHint} title={t("模型名后带供应商")}>
            <Switch
              pending={busy !== null}
              label={t("模型名后带供应商")}
              on={modelSuffix}
              onToggle={() => void run("model-suffix", "save_gateway_model_suffix", { enabled: !modelSuffix }, t("保存本地服务选项"), true)}
            />
          </CxRow>
          <CxRow
            badges={websocketPresentation.badgeLabel ? <CxBadge tone={websocketPresentation.badgeTone}>{t(websocketPresentation.badgeLabel)}</CxBadge> : null}
            className="gw-ws-row"
            detail={t(websocketPresentation.detail)}
            title={t("Codex 用 WebSocket 连接")}
          >
            {websocketPresentation.canSync && websocketPresentation.syncButtonLabel ? (
              <button
                className="cx-secondary"
                disabled={busy !== null}
                onClick={() => void run("sync-codex-websocket", "sync_codex_websocket_config", undefined, t("同步 Codex WebSocket 配置"))}
                type="button"
              >
                {t(websocketPresentation.syncButtonLabel)}
              </button>
            ) : null}
            {websocketPresentation.blockedByRelaySwitch && onOpenCodexProviderSettings ? (
              <button
                className="cx-secondary"
                disabled={busy !== null}
                onClick={() => onOpenCodexProviderSettings()}
                type="button"
              >
                {t("打开供应商页")}
              </button>
            ) : null}
            <Switch
              pending={busy !== null}
              label={t("Codex 用 WebSocket 连接")}
              on={responsesWebsocket}
              onToggle={() => void run("responses-websocket", "save_gateway_responses_websocket", { enabled: !responsesWebsocket }, t("保存本地服务选项"), true)}
            />
          </CxRow>
          <CxRow detail={discoveryHint} title={t("发现本机已登录的订阅账号")}>
            <Switch
              pending={busy !== null}
              label={t("发现本机已登录的订阅账号")}
              on={localDiscovery}
              onToggle={() => void run("local-login-discovery", "save_gateway_local_login_discovery", { enabled: !localDiscovery }, t("保存本地服务选项"), true)}
            />
          </CxRow>
          {extraSettings}
          {glanceAgents(payload.agents).map((agent) => {
            const binding = payload.gateway.bindings[agent.agent];
            return (
              <CxRow
                badges={agent.enabled ? null : <CxBadge>{t("未接入")}</CxBadge>}
                detail={<code className="cx-set-path" title={agent.baseUrl}>{agent.baseUrl}</code>}
                icon={<AgentGlyph agent={agent.agent} />}
                key={agent.agent}
                title={agent.name}
                tooltip={agent.enabled ? t("已写入该 Agent 的配置") : t("开启后写入该 Agent 的配置")}
              >
                {rotated === agent.agent && binding?.token ? (
                  <button className="cx-secondary" onClick={() => copy(`token:${agent.agent}`, binding.token)} type="button">
                    {copied === `token:${agent.agent}` ? <Check /> : <Copy />}
                    {t("复制新 token")}
                  </button>
                ) : null}
                {copyButton(agent.agent, agent.baseUrl)}
                {binding?.token ? (
                  <Menu label={tf("{0} 接入操作", [agent.name])}>
                    <MenuItem disabled={busy !== null} onClick={() => void rotate(agent.agent, agent.name)}>
                      {t("更换 token")}
                    </MenuItem>
                  </Menu>
                ) : <span className="cx-set-menu-spacer" />}
              </CxRow>
            );
          })}
        </details>
        <LanSharePanel notify={notify} />
        <GatewayExtrasPanel
          busy={busy !== null}
          notify={notify}
          onChanged={() => void refreshGateway()}
          redactionEnabled={redactionEnabled}
          captureEnabled={captureEnabled}
          requestOptions={
            <>
              <CxRow
                detail={t("默认让子智能体继承父回合的模型和供应商，避免被悄悄换到别家；打开后按 Codex 实际请求的模型发送，例如 code review 指定了别的模型。")}
                title={t("子智能体使用自己请求的模型")}
              >
                <Switch
                  pending={busy !== null}
                  label={t("子智能体使用自己请求的模型")}
                  on={subagentFollow}
                  onToggle={() => void run("subagentModel", "save_gateway_subagent_model_policy", { followRequest: !subagentFollow }, t("保存子智能体模型策略"), true)}
                />
              </CxRow>
              {subagentFollow ? (
                <CxRow
                  detail={t("子智能体只指定模型名时，优先用父回合明确选定且提供该模型的供应商。保留角色分工和自定义路由；无法确认时按常规路由，可能使用其他供应商。")}
                  title={t("优先使用父回合的供应商")}
                >
                  <Switch
                    pending={busy !== null}
                    label={t("优先使用父回合的供应商")}
                    on={payload.gateway.subagentPreferParentProvider === true}
                    onToggle={() => void run("subagentModel", "save_gateway_subagent_model_policy", { followRequest: true, preferParentProvider: !payload.gateway.subagentPreferParentProvider }, t("保存子智能体模型策略"), true)}
                  />
                </CxRow>
              ) : null}
              <CxRow
                detail={t("请求发往上游前将 API Key、私钥和自定义敏感词替换为占位符，模型返回时自动还原；默认关闭。")}
                title={t("敏感数据脱敏（实验）")}
              >
                <Switch
                  pending={busy !== null}
                  label={t("敏感数据脱敏（实验）")}
                  on={redactionEnabled}
                  onToggle={() => void saveRedaction(!redactionEnabled, redaction.builtinPatterns !== false, redactionText)}
                />
              </CxRow>
              {redactionEnabled ? (
                <div style={{ padding: "8px 16px 12px", display: "grid", gap: 8 }}>
                  <label style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12 }}>
                    <input
                      checked={redaction.builtinPatterns !== false}
                      onChange={(event) => void saveRedaction(true, event.target.checked, redactionText)}
                      type="checkbox"
                    />
                    <span>{t("内置常见密钥识别（OpenAI / GitHub / AWS / PEM 私钥等）")}</span>
                  </label>
                  <textarea
                    aria-label={t("自定义脱敏词或正则")}
                    onChange={(event) => setRedactionText(event.target.value)}
                    placeholder={t("每行一条敏感词。regex: 开头使用 Rust 正则，regex:blue* 等单星号词沿用通配规则。")}
                    rows={3}
                    style={{ width: "100%", fontFamily: "var(--font-mono, monospace)", fontSize: 12 }}
                    value={redactionText}
                  />
                  <div style={{ display: "flex", justifyContent: "flex-end" }}>
                    <button
                      className="cx-secondary"
                      disabled={busy !== null}
                      onClick={() => void saveRedaction(true, redaction.builtinPatterns !== false, redactionText)}
                      type="button"
                    >
                      {t("保存脱敏规则")}
                    </button>
                  </div>
                </div>
              ) : null}
            </>
          }
          captureControl={
            <CxRow
              detail={t("仅在内存保留最近 80 条请求与响应。正文可能含对话和密钥，关闭后已有记录仍保留到清空或退出。")}
              title={t("请求报文抓包与重放")}
            >
              <Switch disabled={busy !== null || captureBusy} pending={captureBusy} label={t("请求报文抓包与重放")}
                on={captureEnabled} onToggle={() => void toggleCapture()} />
            </CxRow>
          }
        />
      </CxCard>
    </CxSection>
  );
}
