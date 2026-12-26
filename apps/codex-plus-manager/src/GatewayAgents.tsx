/** 本地网关 · 智能体：每个 Agent 一行，接入后共享供应商里的模型都出现在它自己的模型列表里，也可以在这里直接选。 */
import { useContext, useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type CSSProperties, type ReactNode, type RefObject } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { AlertTriangle, Check, ChevronDown, ChevronRight, Copy, FolderOpen, LayoutGrid, List, Loader2, Play, RotateCcw, Search, Shuffle, Square, Star, Waypoints, X } from "lucide-react";
import { t, tf } from "./i18n";
import { appConfirm } from "./app-dialog";
import { modelSlugFromRowName } from "./model-metadata";
import { AgentDisconnectDialog } from "./AgentDisconnectDialog";
import { AgentConfigButton, OpenAgentConfig } from "./AgentConfigEditor";
import { agentDiagnosticPresentation, canReconnectAgent, diagnosticErrorLabel, diagnosticEvidenceLabel } from "./gateway-agent-safety";
import {
  agentModels,
  matchesGatewayAgent,
  agentPoolProviders,
  GROUP_MODEL_PREFIX,
  groupDisplayName,
  bindingFromDraft,
  disabledGroup,
  strictTargetAvailable,
  memoryTargetFromPicker,
  type MemoryTarget,
  draftFromBinding,
  modelDisplay,
  orderGatewayAgents,
  ownPickerSection,
  parseContextWindow,
  visibleOwnModels,
  pickerSections,
  providerEnabled,
  qualifiedProvider,
  servingProviders,
  validateDraft,
  type BindingDraft,
  type DefaultModelSelection,
  type GatewayAgentId,
  type GatewayAgentView,
  type GatewayPayload,
  type PickerItem,
  type PickerSection,
  maskAccountName,
  relativeTime,
  isFavoriteModel,
  toggleFavoriteModel,
  type GatewayResult,
  type OwnModels,
  shortProviderName,
  isVsCodeChat,
  payloadForAgent,
} from "./gateway-model";
import { AppSelect } from "./AppSelect";
import { GatewayNavContext, publishGatewayPayload, saveGatewayAgentOrder, takeGatewayJump, useGatewayViewState } from "./gateway-store";
import { SortableRows, type SortableRowProps } from "./SortableRows";
import { useEscapeLayer } from "./use-escape-layer";
import { useModalShell } from "./use-modal-shell";
import { CxBadge, CxCard, CxEmpty, CxLoading, CxSection, CxStatusIcon, CxToolbar } from "./cx-layout";
import { AutoTag, Avatar, ModelViewGlyph, Switch, avatarOf, loadFavorites, moveOptionFocus, saveFavorites, type Notify, type Run, AgentIcon } from "./gateway-ui";
import { ProviderRowReadings, providerRowSubtitle } from "./ProviderRowReadings";
import { enabledProvidersFirst, keepListOrder, poolProviderOn } from "./codex-unified-providers";

/** Codex 行的启动 / 停止：和侧栏 `cx-side-run` 用的同一份 App 状态（`App` 里只建一份，两处共用）。 */
export type CodexRunControls = {
  running: boolean;
  busy: boolean;
  unavailableReason: string | null;
  onStart: () => void;
  onStop: () => void;
};

/**
 * `claude_local_status` / `claude_local_action` 的返回：`CommandResult` 把状态字段 flatten 到顶层，
 * 失败时只有 `{ status, message }`，所以每个字段都可能缺。
 */
type ClaudeLocalRunStatus = {
  status: string;
  message?: string;
  running?: boolean;
  localProcess?: boolean;
  supported?: boolean;
  claudeRunning?: boolean;
  nodeAvailable?: boolean;
  config?: { enabled?: boolean };
};

/** 主列表里的 Agent：Codex++ 专注做增强的这几个，其余通用 Agent 算实验。 */
const CORE_AGENTS = new Set<string>(["codex", "claude", "claude-desktop", "grok"]);

export function AgentsView({
  payload,
  busy,
  run,
  notify,
  onManage,
  onOpenCodexProviderSettings,
  codexRun,
  embedded = false,
}: {
  payload: GatewayPayload | null;
  busy: string | null;
  run: Run;
  notify: Notify;
  onManage: (agent?: string) => void;
  onOpenCodexProviderSettings?: (addDirectProvider?: boolean) => void;
  /** Codex 行的启动 / 停止：不传（比如总览里的接入弹窗）就不显示那个键。 */
  codexRun?: CodexRunControls;
  /** 嵌在别的页面的弹窗里：展开状态不和「Agent 接入」页共用。 */
  embedded?: boolean;
}) {
  const [search, setSearch] = useState("");
  const agents = payload?.agents ?? [];
  // 展开的那一行、「未接入」折叠状态在切换页签后保留；嵌在弹窗里时不和页面共用。
  // 从总览点某个 Agent 跳过来：展开那一行并滚到它（没接入的先展开「未接入」）。
  const [jumped] = useState(() => (embedded ? null : takeGatewayJump("agent")));
  const [expanded, setExpanded] = useGatewayViewState<string | null>(embedded ? null : "agents.expanded", null, jumped ?? undefined);
  const connected = orderGatewayAgents(agents.filter((agent) => agent.enabled));
  // 没接入的通用 Agent（Codex / Claude / Grok 之外）收进「更多 Agent（实验）」：不再新增，已接入的照常在「已接入」里。
  const others = agents.filter((agent) => !agent.enabled && CORE_AGENTS.has(agent.agent));
  const experimental = agents.filter((agent) => !agent.enabled && !CORE_AGENTS.has(agent.agent));
  const [othersOpen, setOthersOpen] = useGatewayViewState<boolean | null>(
    embedded ? null : "agents.othersOpen",
    null,
    jumped && others.some((agent) => agent.agent === jumped) ? true : undefined,
  );
  const [experimentalOpen, setExperimentalOpen] = useGatewayViewState<boolean>(
    embedded ? null : "agents.experimentalOpen",
    false,
    jumped && experimental.some((agent) => agent.agent === jumped) ? true : undefined,
  );
  useEffect(() => {
    if (jumped) document.querySelector(`[data-agent-row="${CSS.escape(jumped)}"]`)?.scrollIntoView({ block: "center" });
  }, [jumped]);
  const othersShown = othersOpen ?? connected.length === 0;
  const row = (agent: GatewayAgentView, sortable?: SortableRowProps) => (
    <AgentRow
      agent={agent}
      busy={busy}
      codexRun={codexRun}
      expanded={expanded === agent.agent}
      key={agent.agent}
      notify={notify}
      onManage={onManage}
      onOpenCodexProviderSettings={onOpenCodexProviderSettings}
      onToggleExpand={() => setExpanded(expanded === agent.agent ? null : agent.agent)}
      payload={payload}
      run={run}
      sortable={sortable}
    />
  );
  const reorder = (ids: string[]) => {
    try {
      saveGatewayAgentOrder(ids);
    } catch (error) {
      if (!(error instanceof DOMException)) throw error;
      void notify(t("保存失败"), String(error), "failed");
    }
  };
  // 参照 Cursor 的 Customize：「已接入」「未接入」两节，每个 Agent 一行；选模型 + 打开开关就算接入，详情在行下展开。
  const list = (items: GatewayAgentView[]) => <CxCard className="gw-agent-card">{items.map((agent) => row(agent))}</CxCard>;
  const toolbar = payload && !embedded ? (
    <CxToolbar query={search} onQuery={setSearch} placeholder={t("搜索 Agent，如 DeepSeek Harness 或 dsh")} />
  ) : null;
  if (toolbar && search.trim()) {
    // 单独渲染搜索结果，清空查询后恢复折叠与排序，避免在子集上重排隐藏的 Agent。
    const matches = agents.filter((agent) => matchesGatewayAgent(agent, search));
    const harness = matchesGatewayAgent({ agent: "dsh", name: "DeepSeek Harness" }, search);
    return (
      <div className="gw-agents cx-page">
        {toolbar}
        {matches.length ? list(matches) : (
          <CxCard>
            <CxEmpty
              title={t("未找到匹配的 Agent")}
              detail={harness
                ? t("请先运行一次 dsh，确认配置在 ~/.dsh 或 DSH_HOME 指向的目录，或将 dsh 加入 PATH，再点击右上角刷新。")
                : t("检查 Agent 是否已安装，再点击右上角刷新。")}
            />
          </CxCard>
        )}
      </div>
    );
  }
  return (
    <div className="gw-agents cx-page">
      {toolbar}
      {!payload ? <CxCard><CxLoading rows={4} /></CxCard> : null}
      {payload && agents.length === 0 ? (
        <CxCard>
          <CxEmpty
            detail={t("安装 Codex、Claude Code、Claude Desktop 或其他支持的 Agent 后，点击右上角刷新即可检测并接入。")}
            title={t("未检测到已安装的 Agent")}
          />
        </CxCard>
      ) : null}
      {connected.length ? (
        <CxSection count={connected.length} title={t("已接入")}>
          {connected.length > 1 ? (
            <CxCard className="gw-agent-card">
              <SortableRows getId={(agent) => agent.agent} items={connected} onReorder={reorder} renderRow={row} />
            </CxCard>
          ) : list(connected)}
        </CxSection>
      ) : null}
      {/* 未接入的默认折叠，点标题展开；一个都没接入时直接展开，新用户不用再点一下。 */}
      {others.length ? (
        <CxSection
          className="gw-agents-others"
          title={(
            <button aria-expanded={othersShown} className="cx-section-toggle" onClick={() => setOthersOpen(!othersShown)} type="button">
              <ChevronRight aria-hidden="true" className="h-3.5 w-3.5" />
              {t("未接入")}
              <span className="cx-section-count">{others.length}</span>
            </button>
          )}
        >
          {othersShown ? list(others) : null}
        </CxSection>
      ) : null}
      {experimental.length ? (
        <CxSection
          className="gw-agents-others"
          title={(
            <button aria-expanded={experimentalOpen} className="cx-section-toggle" onClick={() => setExperimentalOpen(!experimentalOpen)} title={t("Codex++ 专注 Codex 与 Claude 的增强，这些 Agent 的接入不再扩充；已经接入的照常可用。")} type="button">
              <ChevronRight aria-hidden="true" className="h-3.5 w-3.5" />
              {t("更多 Agent（实验）")}
              <span className="cx-section-count">{experimental.length}</span>
            </button>
          )}
        >
          {experimentalOpen ? list(experimental) : null}
        </CxSection>
      ) : null}
    </div>
  );
}

/** 在别的页面（总览）里直接接入 Agent：弹窗里就是「Agent 接入」的列表，不用跳页。
 * 列表的样式挂在 `.shell` 下，所以弹窗就地渲染（固定定位），不挂到 body。 */
export function AgentConnectDialog({
  payload,
  busy,
  run,
  notify,
  onManage,
  onOpenCodexProviderSettings,
  onClose,
}: {
  payload: GatewayPayload | null;
  busy: string | null;
  run: Run;
  notify: Notify;
  onManage: (agent?: string) => void;
  onOpenCodexProviderSettings?: (addDirectProvider?: boolean) => void;
  onClose: () => void;
}) {
  // Esc 栈：里面的下拉、确认框开着时 Esc 先关它们，不会连带关掉这个弹窗。每次改动立即保存，没有未保存的状态。
  const titleId = useId();
  const { backdropProps, dialogProps } = useModalShell<HTMLDivElement>({ onClose, labelledBy: titleId });
  const openConfig = useContext(OpenAgentConfig);
  return (
    <div className="gw-modal-backdrop" {...backdropProps}>
      <div {...dialogProps} className="gw-modal gw-agent-modal">
        <header>
          <strong id={titleId}>{t("接入 Agent")}</strong>
          <button aria-label={t("关闭")} className="gw-icon-button" onClick={onClose} type="button"><X className="h-4 w-4" /></button>
        </header>
        <div className="gw-modal-body gw-agent-modal-body">
          <OpenAgentConfig.Provider value={openConfig && (target => {
            if (target.agent === "codex") onClose();
            openConfig(target);
          })}>
            <AgentsView busy={busy} embedded notify={notify} onManage={onManage} onOpenCodexProviderSettings={onOpenCodexProviderSettings} payload={payload} run={run} />
          </OpenAgentConfig.Provider>
        </div>
      </div>
    </div>
  );
}

function AgentRow({
  agent,
  payload,
  busy,
  expanded,
  onToggleExpand,
  onManage,
  onOpenCodexProviderSettings,
  run,
  notify,
  codexRun,
  sortable,
}: {
  agent: GatewayAgentView;
  payload: GatewayPayload | null;
  busy: string | null;
  codexRun?: CodexRunControls;
  sortable?: SortableRowProps;
  expanded: boolean;
  onToggleExpand: () => void;
  onManage: (agent?: string) => void;
  onOpenCodexProviderSettings?: (addDirectProvider?: boolean) => void;
  run: Run;
  notify: Notify;
}) {
  // 路由组按 Agent 各自一份（#2972）：这一行的模型列表、默认模型只看这个 Agent 的路由组。
  const allAgents = payload;
  payload = payloadForAgent(payload, agent.agent);
  const binding = payload?.gateway.bindings[agent.agent as GatewayAgentId];
  const [draft, setDraft] = useState<BindingDraft>(() => draftFromBinding(binding));
  const [pickerOpen, setPickerOpen] = useState(false);
  const [disconnectTarget, setDisconnectTarget] = useState<PickerItem | "disconnect" | null>(null);
  // 后端保存后（或别处改动后）用最新绑定重置表单。
  const bindingKey = JSON.stringify(binding ?? null);
  useEffect(() => {
    setDraft(draftFromBinding(binding));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [bindingKey]);

  // 「Agent 接入」页里 Claude Desktop 的绑定 id 是 `claude-desktop`；`claude` 是 Claude Code（命令行），
  // 两行都要能展开档位，但只有前者有本地启动器。
  const isClaude = agent.agent === "claude" || agent.agent === "claude-desktop";
  /** 只有「Claude Desktop」这一行有本地启动器；`claude` 是 Claude Code（命令行），不在这里启动。 */
  const canLaunchClaudeDesktop = agent.agent === "claude-desktop";
  const isCodex = agent.agent === "codex";
  const connected = agent.enabled;
  /**
   * Claude Desktop 有本地启动器：行上给一个启动 / 停止键（Codex 的启动入口在侧栏和总览，这里不重复）。
   * 状态读一次 `claude_local_status`（要查进程和钥匙串，不轮询），动作完成后再读一次。
   */
  const [claudeRun, setClaudeRun] = useState<{ running: boolean; unavailableReason: string | null } | null>(null);
  const [claudeBusy, setClaudeBusy] = useState(false);
  const refreshClaudeRun = async () => {
    try {
      const result = await invoke<ClaudeLocalRunStatus>("claude_local_status");
      if (result.status !== "ok") return;
      // 代理活着、或 Claude 还挂在我们的代理端口上，都算「在跑」：按钮该给停止，点了就能收尾。
      const attached = Boolean(result.running || result.localProcess);
      setClaudeRun({
        running: attached,
        unavailableReason: !result.supported
          ? t("未检测到支持的 Claude Desktop")
          : result.claudeRunning && !attached
            ? t("Claude 正在运行，请先完全退出，再从 Codex++ 启动")
            : result.config?.enabled && !result.nodeAvailable
              ? t("缺少 Node.js，无法启动本地服务")
              : null,
      });
    } catch {
      // 读不到状态（比如非 macOS）：不显示启动键，比显示一个点了必失败的键好。
    }
  };
  useEffect(() => {
    if (canLaunchClaudeDesktop) void refreshClaudeRun();
    // 只在 Claude 那一行探测一次；动作后自己会刷新。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isClaude]);
  const claudeAction = async (action: "launch" | "stop") => {
    if (claudeBusy) return;
    setClaudeBusy(true);
    try {
      const result = await invoke<ClaudeLocalRunStatus>("claude_local_action", { action });
      if (result.status !== "ok") await notify(t("Claude 本地模式"), result.message ?? t("操作失败"), "failed");
    } catch (error) {
      await notify(t("Claude 本地模式"), String(error), "failed");
    } finally {
      setClaudeBusy(false);
      await refreshClaudeRun();
    }
  };
  const save = async (next: BindingDraft, updateDraft = true, item?: PickerItem) => {
    const error = validateDraft(next, payload, connected ? binding?.model : undefined, connected && !item ? binding?.defaultModelSelection : null);
    if (error) {
      void notify(t("还不能接入"), t(error), "warning");
      return false;
    }
    if (updateDraft) setDraft(next);
    const saved = await run(`save:${agent.agent}`, "save_gateway_binding", { agent: agent.agent, binding: bindingFromDraft(next, binding, item) }, t("保存本地服务绑定"), connected);
    if (!saved && updateDraft) setDraft(draft);
    return saved;
  };
  const disconnect = () => setDisconnectTarget("disconnect");
  // 在选择器里选模型：已接入时直接改默认模型，未接入时选完即接入。
  const pick = (item: PickerItem) => {
    setPickerOpen(false);
    void save({ ...draft, model: item.providerModel ?? item.model }, false, item);
  };
  // 已接入时先预览还原差异，确认后才断开并选择直连模型。
  const pickOwn = async (item: PickerItem) => {
    setPickerOpen(false);
    if (connected || agent.requiresDisconnectPreview) {
      setDisconnectTarget(item);
      return;
    }
    await run(`own:${agent.agent}`, "use_gateway_own_model", { agent: agent.agent, model: item.model }, t("切换模型"));
  };
  const toggle = () => {
    if (connected) {
      void disconnect();
      return;
    }
    const error = validateDraft(draft, payload);
    if (error) {
      setPickerOpen(true);
      void notify(t("还不能接入"), t(error), "warning");
      return;
    }
    void save(draft);
  };

  const running = Boolean(payload?.helperRunning);
  const drift = connected ? agent.drift ?? null : null;
  const diagnostic = agentDiagnosticPresentation(agent, running);
  const modelCount = agentModels(payload, draft.poolExclude).length;
  const reconnectAllowed = canReconnectAgent(agent, payload?.relayProfilesEnabled);
  const reconnect = () =>
    run(`save:${agent.agent}`, "save_gateway_binding", { agent: agent.agent, binding: bindingFromDraft(draft, binding), reconnect: true }, t("重新接入"));
  const note = diagnostic.reconnect
    ? drift?.by ? tf("配置被 {0} 改了", [drift.by]) : t("当前文件与接入配置不一致")
    : connected && isClaude
    ? "opus · sonnet · haiku"
    : "";

  return (
    <div className="gw-agent" data-agent-row={agent.agent} data-expanded={expanded} ref={sortable?.rowRef} style={sortable?.style}>
      {/* 已接入时整行点击展开详情，模型下拉和开关各管各的。 */}
      <div
        className="gw-agent-row cx-row"
        data-clickable={connected}
        data-dragging={sortable?.dragging || undefined}
        onClick={(event) => {
          if (!connected || !event.currentTarget.contains(event.target as HTMLElement) || (event.target as HTMLElement).closest("button, a, input, .cx-row-grip")) return;
          onToggleExpand();
        }}
      >
        {sortable?.handle}
        <div className="cx-row-main">
          <span className="cx-row-icon gw-agent-icon-box">
            <CxStatusIcon tone={!connected ? undefined : diagnostic.tone === "error" ? "danger" : "ok"}>
              {/* 包一层：CxStatusIcon 把直接子级的 <i> 当状态点，单色遮罩图标正是 <i>。 */}
              <span className="gw-agent-glyph">
                <AgentIcon agent={agent.agent} className="gw-agent-icon" />
              </span>
            </CxStatusIcon>
          </span>
          <span className="cx-row-copy">
            <span className="cx-row-title">
              <strong>{agent.name}</strong>
              {agent.version ? <CxBadge>{agent.version}</CxBadge> : null}
            </span>
            <span className="cx-row-detail gw-agent-meta" title={drift?.endpoint ? tf("现在连的是 {0}", [drift.endpoint]) : undefined}>
              {/* 「等待请求验证」读起来像出了问题：还没见到请求只是还没用过，写「还没收到请求」。 */}
              <span className="gw-agent-badge" data-tone={diagnostic.tone}>{agentStatusText(agent, diagnostic.badge, diagnostic.tone)}</span>
              {connected && !diagnostic.reconnect ? <span>{tf("{0} 个模型", [modelCount])}</span> : null}
              {note ? <span>{note}</span> : null}
              {diagnostic.reconnect ? (
                reconnectAllowed ? (
                  <button className="gw-link gw-drift-reconnect" disabled={busy !== null} onClick={() => void reconnect()} type="button">
                    {t("重新接入")}
                  </button>
                ) : (
                  <>
                    <span>{t("供应商配置切换已关闭，在供应商配置页打开后才能切换")}</span>
                    {onOpenCodexProviderSettings ? (
                      <button className="gw-link gw-drift-reconnect" onClick={() => onOpenCodexProviderSettings()} type="button">
                        {t("打开供应商页")}
                      </button>
                    ) : null}
                  </>
                )
              ) : null}
            </span>
          </span>
        </div>
        <div className="cx-row-controls">
          <AgentConfigButton agent={agent.agent} name={agent.name} />
          <ModelPicker
            agent={agent}
            connected={connected}
            draft={draft}
            onDisconnect={() => {
              setPickerOpen(false);
              if (connected || agent.requiresDisconnectPreview) void disconnect();
            }}
            onManageProviders={() => onManage(agent.agent)}
            onOpenChange={setPickerOpen}
            onPick={pick}
            onPickOwn={(item) => void pickOwn(item)}
            open={pickerOpen}
            payload={payload}
          />
          {isCodex && codexRun ? (
            <button
              aria-label={codexRun.running ? t("停止 Codex") : t("启动 Codex")}
              className="gw-icon-button gw-agent-run"
              data-running={codexRun.running}
              data-unavailable={!codexRun.running && Boolean(codexRun.unavailableReason)}
              disabled={codexRun.busy || (!codexRun.running && Boolean(codexRun.unavailableReason))}
              onClick={(event) => {
                event.stopPropagation();
                (codexRun.running ? codexRun.onStop : codexRun.onStart)();
              }}
              title={codexRun.busy ? t("处理中…") : codexRun.running ? t("停止 Codex") : codexRun.unavailableReason ?? t("启动 Codex")}
              type="button"
            >
              {codexRun.busy
                ? <Loader2 aria-hidden="true" className="h-4 w-4 animate-spin" />
                : codexRun.running
                  ? <Square aria-hidden="true" className="h-4 w-4" />
                  : <Play aria-hidden="true" className="h-4 w-4" />}
            </button>
          ) : null}
          {canLaunchClaudeDesktop && claudeRun ? (
            <button
              aria-label={claudeRun.running ? t("停止本地服务") : t("启动 Claude")}
              className="gw-icon-button gw-agent-run"
              data-running={claudeRun.running}
              disabled={claudeBusy || (!claudeRun.running && Boolean(claudeRun.unavailableReason))}
              onClick={(event) => {
                event.stopPropagation();
                void claudeAction(claudeRun.running ? "stop" : "launch");
              }}
              title={claudeBusy ? t("处理中…") : claudeRun.running ? t("停止本地服务") : claudeRun.unavailableReason ?? t("启动 Claude")}
              type="button"
            >
              {claudeBusy
                ? <Loader2 aria-hidden="true" className="h-4 w-4 animate-spin" />
                : claudeRun.running
                  ? <Square aria-hidden="true" className="h-4 w-4" />
                  : <Play aria-hidden="true" className="h-4 w-4" />}
            </button>
          ) : null}
          {binding ? <ResetModelSelections agent={agent} busy={busy !== null} run={run} /> : null}
          <Switch pending={busy !== null} label={tf("{0} 接入 Codex++", [agent.name])} on={connected} onToggle={toggle} />
          <button
            aria-expanded={expanded}
            aria-label={isClaude ? t("档位") : t("详情")}
            className="gw-chevron"
            data-open={expanded}
            disabled={!connected}
            onClick={onToggleExpand}
            type="button"
          >
            <ChevronRight className="h-4 w-4" />
          </button>
        </div>
      </div>
      {expanded && connected ? (
        <AgentDetail agent={agent} allAgents={allAgents} notify={notify} busy={busy} draft={draft} onDisconnect={() => void disconnect()} onManage={onManage} onSave={(next) => void save(next)} payload={payload} run={run} />
      ) : null}
      {disconnectTarget ? (
        <AgentDisconnectDialog
          onAddDirectProvider={onOpenCodexProviderSettings && (() => onOpenCodexProviderSettings(true))}
          agent={agent}
          busy={busy !== null}
          onApply={(previewToken) => disconnectTarget === "disconnect"
            ? run(`disable:${agent.agent}`, "disable_gateway_binding", { agent: agent.agent, previewToken }, t("断开并还原"))
            : run(`own:${agent.agent}`, "use_gateway_own_model", { agent: agent.agent, model: disconnectTarget.model, previewToken }, t("断开并直连"))}
          onFullSwitch={(previewToken) => run(`disable:${agent.agent}`, "disable_gateway_binding_full_switch", { agent: agent.agent, previewToken }, t("断开并还原"))}
          onClose={() => setDisconnectTarget(null)}
          ownModel={disconnectTarget === "disconnect" ? null : disconnectTarget}
        />
      ) : null}
    </div>
  );
}

function ResetModelSelections({ agent, busy, run }: { agent: GatewayAgentView; busy: boolean; run: Run }) {
  const reset = async () => {
    const accepted = await appConfirm(
      t("重置后，历史会话可能按当前路由规则选择供应商。有效的当前默认模型供应商身份会保留；失效的当前默认选择会清除。是否继续？"),
      { title: tf("重置 {0} 的历史模型选择", [agent.name]), confirmText: t("重置"), danger: true },
    );
    if (!accepted) return;
    await run(`reset-model-selections:${agent.agent}`, "reset_gateway_model_selections", { agent: agent.agent }, t("重置历史模型选择"));
  };
  return (
    <button aria-label={t("重置历史模型选择")} className="gw-icon-button" disabled={busy} onClick={() => void reset()} title={t("重置历史模型选择")} type="button">
      <RotateCcw aria-hidden="true" className="h-4 w-4" />
    </button>
  );
}

/** 内置 Claude 只用当前 VS Code 绑定。本次选择只传给新窗口，不能写回独立客户端。 */
function VsCodeClaudeLauncher({ agent, payload, busy, notify }: {
  agent: GatewayAgentView;
  payload: GatewayPayload | null;
  busy: boolean;
  notify: Notify;
}) {
  const [choice, setChoice] = useState("");
  const [pending, setPending] = useState(false);
  const models = agent.models ?? [];
  const model = models.includes(choice) ? choice : models.includes(agent.defaultModel) ? agent.defaultModel : models[0];
  // 仅替换组的展示名，点号、日期及供应商限定的模型 ID 与发现列表一致。
  const label = (value: string) => groupDisplayName(payload, value) ?? value;
  const title = t("内置 Claude 框架");
  const open = async () => {
    if (!model || busy || pending || !agent.enabled || !isVsCodeChat(agent.agent)) return;
    setPending(true);
    try {
      if (!await appConfirm(
        tf("用 {0} 打开独立的 VS Code 窗口。该窗口及其终端和扩展可使用本机网关令牌，请只打开受信任的项目。更换模型或令牌前请先完全退出此前的专用窗口。", [label(model)]),
        { title, confirmText: t("打开独立窗口") },
      )) return;
      const result = await invoke<string>("launch_vscode_claude", { agent: agent.agent, model });
      if (result === "requested") {
        await notify(title, t("已请求打开独立窗口。请在本机 Agents 窗口选择 Claude 的 Anthropic 模型。首次使用可能需要按提示下载 SDK。"), "info");
        return;
      }
      const message = result === "missingEditor" ? t("在标准安装位置找不到对应版本的 VS Code。")
        : result === "notConnected" ? t("请先接入此版本的 VS Code 并启动本地网关。")
        : result === "staleModel" ? t("模型列表已变化，请刷新后重新选择。")
        : t("无法打开 VS Code 独立窗口。请检查安装位置和目录权限。");
      await notify(title, message, "warning");
    } catch {
      await notify(title, t("无法打开 VS Code 独立窗口。请检查安装位置和目录权限。"), "failed");
    } finally {
      setPending(false);
    }
  };
  if (!agent.enabled || !isVsCodeChat(agent.agent)) return null;
  return (
    <SetLine title={title} hint={t("需要支持原生 Claude SDK 的本机 VS Code。使用当前网关，独立保存窗口、扩展和 Claude 配置。")}>
      {model ? <AppSelect
        disabled={busy || pending}
        label={title}
        menuWidth={280}
        onChange={setChoice}
        options={models.map((value) => ({ value, label: label(value) }))}
        value={model}
      /> : null}
      <button className="gw-secondary-button gw-set-line-button" disabled={!model || busy || pending} onClick={() => void open()} type="button">
        {t("打开独立窗口")}
      </button>
    </SetLine>
  );
}

/**
 * 展开的详情（行下展开，不跳页）：接入状态、用哪些供应商、Claude 档位，常用的就这几行；
 * 起名 / 审批 / 生图模型、未知模型名、默认窗口这些默认值大多数人不用改，收进「高级」。底部是改动的文件、查看差异、断开并还原。
 */
function AgentDetail({
  agent,
  allAgents,
  notify,
  payload,
  draft,
  busy,
  run,
  onSave,
  onDisconnect,
  onManage,
}: {
  agent: GatewayAgentView;
  payload: GatewayPayload | null;
  allAgents: GatewayPayload | null;
  notify: Notify;
  draft: BindingDraft;
  busy: string | null;
  run: Run;
  onSave: (next: BindingDraft) => void;
  onDisconnect: () => void;
  /** 去对应 Agent 的供应商页管理（弹窗里是关掉弹窗再去）。 */
  onManage: (agent?: string) => void;
}) {
  const { openImageSettings } = useContext(GatewayNavContext);
  // 「Agent 接入」页里 Claude Desktop 的绑定 id 是 `claude-desktop`；`claude` 是 Claude Code（命令行），
  // 两行都要能展开档位，但只有前者有本地启动器。
  const isClaude = agent.agent === "claude" || agent.agent === "claude-desktop";
  const [selecting, setSelecting] = useState(false);
  /** 「挑选」弹层打开时排好的顺序：勾选只改勾，不让这一行跳到别处。 */
  const [pickOrder, setPickOrder] = useState<string[] | null>(null);
  const [windowText, setWindowText] = useState(draft.contextWindow);
  const [windowError, setWindowError] = useState("");
  // 通用 Agent 有的只能在自己界面里填 Key（如 Zed 存在钥匙串里）：给出地址和本 Agent 的网关 token 一键复制。
  const [copied, setCopied] = useState<"url" | "token" | null>(null);
  const token = payload?.gateway.bindings[agent.agent as GatewayAgentId]?.token ?? "";
  const copy = (kind: "url" | "token", text: string) => {
    void navigator.clipboard.writeText(text).then(() => {
      setCopied(kind);
      window.setTimeout(() => setCopied((current) => (current === kind ? null : current)), 1500);
    }).catch(() => undefined);
  };
  const selectRef = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    setWindowText(draft.contextWindow);
    setWindowError("");
  }, [draft.contextWindow]);
  const sortedProviders = enabledProvidersFirst((payload?.pool ?? []).filter(providerEnabled), (entry) => poolProviderOn(entry, draft.poolExclude));
  const providers = keepListOrder(sortedProviders, (entry) => entry.id, selecting ? pickOrder : null).items;
  const used = agentPoolProviders(payload, draft.poolExclude);
  const groups = (payload?.groups ?? []).filter((group) => !group.disabled && group.members.length);
  const tiers: Array<[keyof BindingDraft, string]> = [
    ["opus", "Opus"],
    ["sonnet", "Sonnet"],
    ["haiku", t("小模型")],
    ["subagent", t("子代理")],
  ];

  const usedModels = used.reduce((sum, entry) => sum + entry.models.length, 0);
  const usedNames = used.map((entry) => maskAccountName(shortProviderName(entry.name)));
  const providerHint = used.length
    ? [
      tf("{0} 家 · {1} 个模型", [String(used.length), String(usedModels)]),
      groups.length ? tf("{0} 个模型组", [String(groups.length)]) : "",
    ].filter(Boolean).join(" · ")
    : t("没有可用的供应商");

  // 每行一样的排法（参照设置页）：左边名字 + 一行说明，右边一个控件；开关一律用开关，下拉一律同宽。
  return (
    <div className="gw-agent-detail">
      {/* 接入诊断只在出问题时出现（配置被改、读不到、网关没运行、上游报错），并自动展开详情；
          正常时 Agent 名字下面那行状态就够了，不单独占一行。 */}
      {agentDiagnosticPresentation(agent, Boolean(payload?.helperRunning)).tone === "error" ? (
        <AgentDiagnostics agent={agent} helperRunning={Boolean(payload?.helperRunning)} />
      ) : null}
      {agent.hint ? (
        <SetLine hint={t(agent.hint)} title={tf("在 {0} 里", [agent.name])}>
          {agent.enabled ? (
            <>
              <button className="gw-text-button" onClick={() => copy("url", `${agent.baseUrl}/v1`)} type="button">
                {copied === "url" ? <Check className="h-3.5 w-3.5" /> : <Copy className="h-3.5 w-3.5" />}
                {t("复制地址")}
              </button>
              {token ? (
                <button className="gw-text-button" onClick={() => copy("token", token)} type="button">
                  {copied === "token" ? <Check className="h-3.5 w-3.5" /> : <Copy className="h-3.5 w-3.5" />}
                  {t("复制 token")}
                </button>
              ) : null}
            </>
          ) : null}
        </SetLine>
      ) : null}
      {isVsCodeChat(agent.agent) ? <>
        <VsCodeClaudeLauncher key={agent.agent} agent={agent} payload={payload} busy={busy !== null} notify={notify} />
        {/* 各自以完整数据筛选路由组。VS Code 的模型、令牌和绑定都不能套给其他 Agent。 */}
        <SetLine title={t("Claude Code 扩展")} hint={t("内置 Claude 框架不读取此分组。请打开独立扩展面板，选模型会同时修改本机 Claude Code 配置。")}>
          <AgentModelPicker agentId="claude" payload={allAgents} busy={busy} run={run} notify={notify} />
        </SetLine>
        <SetLine title={t("Codex 扩展")} hint={t("选模型会同时修改本机 Codex 配置。要在 Chat 使用扩展，请先打开上方的框架设置。")}>
          <AgentModelPicker agentId="codex" payload={allAgents} busy={busy} run={run} notify={notify} />
        </SetLine>
      </> : null}
      {/* 供应商不再一家一个长标签铺三行：一排头像 + 「几家 · 几个模型」，名字在悬停提示里，点「挑选」改。 */}
      <SetLine hint={providerHint} title={t("用哪些供应商")} tooltip={usedNames.join("、")}>
        {used.length ? (
          <span className="gw-avatar-stack gw-set-line-avatars">
            {used.slice(0, 5).map((entry) => <Avatar baseUrl={entry.baseUrl} key={entry.id} name={entry.name} size="sm" />)}
            {used.length > 5 ? <span className="gw-avatar gw-avatar-more" data-size="sm">+{used.length - 5}</span> : null}
          </span>
        ) : null}
        <button className="gw-secondary-button gw-set-line-button" onClick={() => {
          if (!selecting) setPickOrder(sortedProviders.map((entry) => entry.id));
          setSelecting(!selecting);
        }} ref={selectRef} type="button">
          {t("挑选")}
          <ChevronDown className="h-3.5 w-3.5" />
        </button>
        <Floating anchorRef={selectRef} onClose={() => setSelecting(false)} open={selecting} width={440}>
          <div className="gw-select-list">
            <div className="gw-popover-heading">{t("给这个 Agent 用的供应商")}</div>
            {providers.map((entry) => {
              const on = !draft.poolExclude.includes(entry.id);
              return (
                <label className="gw-select-item" key={entry.id}>
                  <input
                    checked={on}
                    disabled={busy !== null}
                    onChange={() => onSave({ ...draft, poolExclude: on ? [...draft.poolExclude, entry.id] : draft.poolExclude.filter((id) => id !== entry.id) })}
                    type="checkbox"
                  />
                  <Avatar baseUrl={entry.baseUrl} name={entry.name} size="sm" />
                  <span className="gw-select-provider-info">
                    <strong>{maskAccountName(entry.name)}</strong>
                    <small>{providerRowSubtitle(entry, payload)}</small>
                    <ProviderRowReadings entry={entry} />
                  </span>
                </label>
              );
            })}
            {providers.length === 0 ? <div className="gw-empty">{t("还没有可用的供应商")}</div> : null}
            <button className="gw-text-button gw-select-manage" onClick={() => { setSelecting(false); onManage(agent.agent); }} type="button">
              <List className="h-3.5 w-3.5" />
              {t("管理供应商")}
            </button>
          </div>
        </Floating>
      </SetLine>
      {/* 只有 Claude Code 的档位切换需要说明，放在悬停提示里；其它 Agent 在自己的模型列表里直接选。 */}
      {isClaude ? (
        <SetLine
          className="gw-set-line-tiers"
          hint={t("在 /model 里切换的几档")}
          title={t("档位")}
          tooltip={tf("在 Claude Code 的 {0} 里切换 opus · sonnet · haiku 档，各档用的模型在下面设置。", ["/model"])}
        >
          {tiers.map(([key, label]) => (
            <TierPicker
              key={key}
              label={label}
              onManageProviders={() => onManage(agent.agent)}
              onPick={(model) => onSave({ ...draft, [key]: model })}
              payload={payload}
              exclude={draft.poolExclude}
              value={String(draft[key])}
            />
          ))}
        </SetLine>
      ) : null}
      <details className="gw-detail-advanced">
        <summary>
          <ChevronRight aria-hidden="true" className="h-3.5 w-3.5" />
          {t("高级")}
        </summary>
        {agent.ownModels ? <OwnModelsRow agent={agent} busy={busy} payload={payload} run={run} /> : null}
        {agent.agent === "codex" && openImageSettings ? (
          <SetLine title={t("生图模型")} hint={t("在工具与提示词中统一设置原生生图和 MCP 生图。")}>
            <button className="cx-secondary" disabled={busy !== null} onClick={openImageSettings} type="button">{t("打开生图设置")}</button>
          </SetLine>
        ) : null}
        {/* Codex 给会话起名时另开临时线程（首次用内置轻量模型，重新起名用会话当前模型），默认照原模型路由，可单独指定。 */}
        {agent.agent === "codex" ? (
          <SetLine hint={t("给会话起名用；不指定时跟 Codex 自己选的一样")} title={t("起名模型")} tooltip={t("Codex 给会话起名、重新起名的请求发给这个模型；不指定时照 Codex 自己选的模型路由")}>
            <TierPicker
              emptyLabel={t("不单独指定")}
              exclude={draft.poolExclude}
              inactiveBlocksRequest
              label=""
              onPick={(model) => onSave({ ...draft, titleModel: model })}
              payload={payload}
              value={draft.titleModel}
            />
          </SetLine>
        ) : null}
        {/* Codex 的上下文压缩（手动 /compact 与自动压缩）可单独用更便宜的模型（#3142）；不兼容、装不下或失败时回退原模型。 */}
        {agent.agent === "codex" ? (
          <SetLine hint={t("压缩上下文用；不指定时跟随当前模型")} title={t("压缩模型")} tooltip={t("Codex 压缩上下文（/compact 与自动压缩）的请求发给这个模型，普通对话仍用主模型。压缩模型不可用、协议不兼容、窗口装不下或上游拒绝时回退到原模型，请求日志里会标出来")}>
            <TierPicker
              emptyLabel={t("跟随当前模型")}
              exclude={draft.poolExclude}
              inactiveBlocksRequest
              label=""
              onPick={(model) => onSave({ ...draft, compactionModel: model })}
              payload={payload}
              value={draft.compactionModel}
            />
          </SetLine>
        ) : null}
        {agent.agent === "codex" && draft.compactionModel ? (
          <SetLine hint={t("改发到压缩模型时用的推理强度")} title={t("压缩推理强度")}>
            <AppSelect
              disabled={busy !== null}
              label={t("压缩推理强度")}
              menuWidth={200}
              onChange={(next) => onSave({ ...draft, compactionReasoningEffort: next })}
              options={[
                { value: "", label: t("沿用原请求") },
                { value: "minimal", label: "minimal" },
                { value: "low", label: "low" },
                { value: "medium", label: "medium" },
                { value: "high", label: "high" },
              ]}
              value={draft.compactionReasoningEffort}
            />
          </SetLine>
        ) : null}
        {/* Codex「替我审批」固定请求 codex-auto-review：默认改写成主模型，可单独指定，避免落到 ChatGPT 订阅额度上（#2703）。 */}
        {agent.agent === "codex" ? (
          <SetLine hint={t("「替我审批」的请求发给它")} title={t("审批模型")} tooltip={t("Codex「替我审批」的请求（codex-auto-review）发给这个模型；同默认模型时按「未知模型名」规则处理")}>
            <TierPicker
              exclude={draft.poolExclude}
              inactiveBlocksRequest
              label=""
              onPick={(model) => onSave({ ...draft, autoReviewModel: model })}
              payload={payload}
              value={draft.autoReviewModel}
            />
          </SetLine>
        ) : null}
        {/* Codex 记忆提取与整合（#3718）：分别托管 config.toml 的 [memories].extract_model / consolidation_model 并严格路由，不静默回退。 */}
        {agent.agent === "codex" ? (
          <SetLine
            hint={draft.memoryExtractModel?.trim() ? t("使用指定的供应商与模型，不自动换到其他供应商") : t("使用 Codex 原生设置或默认模型，不一定跟随主对话供应商")}
            title={t("记忆提取模型")}
            tooltip={t("指定后自动管理 config.toml 中 [memories] 的 extract_model，并严格路由到所选供应商与模型；不可用时直接报错，不静默回退到其他供应商")}
          >
            <TierPicker
              emptyLabel={t("不单独指定")}
              exclude={draft.poolExclude}
              inactiveBlocksRequest
              label=""
              memoryTarget={draft.memoryExtractTarget}
              onPick={(model, target) => onSave({ ...draft, memoryExtractModel: model, memoryExtractTarget: target })}
              payload={payload}
              pinProvider
              value={draft.memoryExtractModel}
            />
          </SetLine>
        ) : null}
        {agent.agent === "codex" ? (
          <SetLine
            hint={draft.memoryConsolidationModel?.trim() ? t("使用指定的供应商与模型，不自动换到其他供应商") : t("使用 Codex 原生设置或默认模型，不一定跟随主对话供应商")}
            title={t("记忆整合模型")}
            tooltip={t("指定后自动管理 config.toml 中 [memories] 的 consolidation_model，并严格路由到所选供应商与模型；不可用时直接报错，不静默回退到其他供应商")}
          >
            <TierPicker
              emptyLabel={t("不单独指定")}
              exclude={draft.poolExclude}
              inactiveBlocksRequest
              label=""
              memoryTarget={draft.memoryConsolidationTarget}
              onPick={(model, target) => onSave({ ...draft, memoryConsolidationModel: model, memoryConsolidationTarget: target })}
              payload={payload}
              pinProvider
              value={draft.memoryConsolidationModel}
            />
          </SetLine>
        ) : null}
        <SetLine hint={t("池里没有的模型名怎么处理")} title={t("未知模型名")}>
          <AppSelect
            disabled={busy !== null}
            label={t("未知模型名")}
            menuWidth={240}
            onChange={(next) => onSave({ ...draft, unknownModel: next as BindingDraft["unknownModel"] })}
            options={[
              { value: "mapToDefault", label: t("改写成默认模型"), hint: t("池里没有的模型名换成主模型") },
              { value: "passthrough", label: t("原样转发"), hint: t("按客户端给的名字发给上游") },
            ]}
            value={draft.unknownModel}
          />
        </SetLine>
        {/* 窗口按模型在共享供应商里填；这里只给池里没写窗口的模型兜底。 */}
        <SetLine
          hint={windowError
            ? <span className="gw-inline-error" role="alert">{windowError}</span>
            : t("共享供应商里没写窗口的模型用这个")}
          title={t("默认窗口")}
          tooltip={t("共享供应商里没写窗口的模型用这个；按模型的窗口在共享供应商的详情里填")}
        >
          <input
            aria-invalid={Boolean(windowError) || undefined}
            aria-label={t("默认窗口")}
            className="gw-inline-input"
            onBlur={() => {
              const trimmed = windowText.trim();
              const parsed = parseContextWindow(trimmed);
              if (trimmed && (parsed === null || !Number.isFinite(parsed) || parsed < 1000)) {
                setWindowError(t("格式不对（例如 200000、200k 或 1M，至少 1000），已恢复原值"));
                setWindowText(draft.contextWindow);
                return;
              }
              setWindowError("");
              if (trimmed !== draft.contextWindow) onSave({ ...draft, contextWindow: trimmed });
            }}
            onChange={(event) => {
              setWindowText(event.currentTarget.value);
              if (windowError) setWindowError("");
            }}
            placeholder={t("例如 200k")}
            value={windowText}
          />
        </SetLine>
        {agent.agent === "claude" ? (
          <SetLine
            title={t("自动模式判定模型")}
            hint={t("仅在 Claude Code 发起本机判定时生效。所选模型会收到待审操作和上下文，可能额外计费。")}
            tooltip={t("需要 Claude Code 2.1.302 或更新版本。配置后请新开会话。若客户端要求服务端判定，仍需人工确认或拒绝。")}
          >
            <TierPicker
              emptyLabel={t("不单独指定")}
              exclude={draft.poolExclude}
              inactiveBlocksRequest
              label=""
              memoryTarget={draft.claudeAutoModeTarget}
              onPick={(model, target) => onSave({ ...draft, claudeAutoModeModel: model, claudeAutoModeTarget: target })}
              payload={payload}
              pinProvider
              value={draft.claudeAutoModeModel}
            />
          </SetLine>
        ) : null}
        {agent.agent === "claude" ? (
          <SetLine title={t("在 /model 中显示聚合模型")} hint={t("保留内置档位，追加此 Agent 可用的模型和模型组。需要 Claude Code 2.1.242 或更新版本。")}>
            <Switch pending={busy !== null} label={t("在 /model 中显示聚合模型")} on={draft.claudeModelPicker} onToggle={() => onSave({ ...draft, claudeModelPicker: !draft.claudeModelPicker })} />
          </SetLine>
        ) : null}
        {isClaude ? (
          <SetLine hint={t("非 claude-* 模型名时也照常发送 effort")} title={t("强制启用推理强度")} tooltip={t("非 claude-* 模型名时 Claude Code 默认不发 effort，打开后照常发送。")}>
            <Switch pending={busy !== null} label={t("强制启用推理强度")} on={draft.claudeEnableEffort} onToggle={() => onSave({ ...draft, claudeEnableEffort: !draft.claudeEnableEffort })} />
          </SetLine>
        ) : null}
        <SetLine hint={t("新加的供应商默认给这个 Agent 用")} title={t("添加供应商时自动加入")} tooltip={t("关掉后，新添加的供应商默认不给这个 Agent 用；添加时仍可手动勾选。")}>
          <Switch pending={busy !== null} label={t("添加供应商时自动加入")} on={draft.autoJoinProviders} onToggle={() => onSave({ ...draft, autoJoinProviders: !draft.autoJoinProviders })} />
        </SetLine>
      </details>
      <div className="gw-detail-row gw-detail-foot">
        <span className="gw-detail-label gw-detail-file" title={agent.configPath ?? ""}>
          {t("改动了")} <code>{agent.configPath ?? ""}</code>
        </span>
        <div className="gw-detail-value">
          <button aria-label={t("在文件管理器中显示配置文件")} className="gw-icon-button" onClick={() => void run(`reveal:${agent.agent}`, "reveal_gateway_agent_config", { agent: agent.agent }, t("查看"), true)} title={t("在文件管理器中显示配置文件")} type="button">
            <FolderOpen aria-hidden="true" className="h-4 w-4" />
          </button>
          <button className="gw-danger-link" disabled={busy !== null} onClick={onDisconnect} type="button">{t("断开并还原")}</button>
        </div>
      </div>
    </div>
  );
}

/**
 * Agent 名字下面那行状态：请求到过就写「最近请求 5 分钟前」，比「请求已到达」有用；
 * 还没见到请求写「还没收到请求」（原来的「等待请求验证」读起来像出了问题）；出问题时照旧写原因。
 */
function agentStatusText(agent: GatewayAgentView, badge: string, tone: string): string {
  const lastSeen = agent.diagnostics?.lastSeenMs;
  if (tone === "on" && lastSeen) {
    const when = relativeTime(lastSeen, Date.now());
    return tf("最近请求 {0}", [when.args.length ? tf(when.text, when.args.map(String)) : t(when.text)]);
  }
  if (badge === "等待请求验证") return t("还没收到请求");
  return t(badge);
}

/** 详情里的一行：左边名字 + 一行说明，右边控件（参照设置页的行）。长说明放 tooltip。 */
function SetLine({ title, hint, tooltip, className = "", children }: { title: ReactNode; hint?: ReactNode; tooltip?: string; className?: string; children?: ReactNode }) {
  return (
    <div className={`gw-set-line ${className}`.trim()} title={tooltip}>
      <span className="gw-set-line-copy">
        <strong>{title}</strong>
        {hint ? <small>{hint}</small> : null}
      </span>
      {children ? <div className="gw-set-line-control">{children}</div> : null}
    </div>
  );
}

/** 接入状态一行：请求数、最近请求；地址、配置证据、最近错误收进「诊断详情」，有错误时默认展开。 */
function AgentDiagnostics({ agent, helperRunning }: { agent: GatewayAgentView; helperRunning: boolean }) {
  const diagnostics = agent.diagnostics;
  const presentation = agentDiagnosticPresentation(agent, helperRunning);
  const lastSeen = diagnostics?.lastSeenMs
    ? new Date(diagnostics.lastSeenMs).toLocaleString()
    : "";
  const pending = presentation.tone === "pending"
    ? diagnostics?.state === "awaitingTraffic"
      ? t("配置已指向本地服务；尚未观察到请求，请在 Agent 里发送一条消息。")
      : t("尚无足够信息确认请求路径。")
    : "";
  return (
    <div className="gw-set-line gw-set-line-diagnostics">
      <div className="gw-set-line-copy gw-agent-diagnostics">
        <strong>{t("接入诊断")}</strong>
        <div className="gw-agent-diagnostic-summary">
          {diagnostics ? <span>{tf("请求 {0} · 失败 {1} · 进行中 {2}", [diagnostics.requests, diagnostics.errors, diagnostics.inFlight])}</span> : null}
          {lastSeen ? <span>{tf("最近请求：{0}", [lastSeen])}</span> : null}
          {!diagnostics && pending ? <span>{pending}</span> : null}
        </div>
        {diagnostics ? (
          <details className="gw-agent-diagnostic-more" open={presentation.tone === "error" || undefined}>
            <summary>{t("诊断详情")}</summary>
            {pending ? <p>{pending}</p> : null}
            {diagnostics.state === "configUnreadable" ? <p>{t("未能读取配置，暂时无法判断请求会经过哪里。")}</p> : null}
            <div className="gw-agent-diagnostic-endpoints">
              <p><span>{t("当前地址")}</span><code>{diagnostics.endpoint || t("未读取到地址")}</code></p>
              <p><span>{t("预期地址")}</span><code>{diagnostics.expectedEndpoint}</code></p>
            </div>
            {diagnostics.recentError ? (
              <p className="gw-agent-diagnostic-error">
                {tf("最近一次本地服务错误：{0}", [`${t(diagnosticErrorLabel(diagnostics.recentError.kind))}${diagnostics.recentError.status ? ` · HTTP ${diagnostics.recentError.status}` : ""}`])}
              </p>
            ) : null}
            {diagnostics.configEvidence.length ? (
              <dl className="gw-agent-diagnostic-evidence">
                {diagnostics.configEvidence.map((evidence, index) => (
                  <div key={`${evidence.path}:${evidence.field}:${index}`}>
                    <dt><code>{evidence.path}</code><span>{evidence.field}</span></dt>
                    <dd>
                      <span>{t(diagnosticEvidenceLabel(evidence.code))}</span>
                      {evidence.endpoint ? <code>{evidence.endpoint}</code> : null}
                    </dd>
                  </div>
                ))}
              </dl>
            ) : null}
          </details>
        ) : null}
      </div>
    </div>
  );
}

/** 挂到 body 的浮层：跟随锚点定位，下方放不下时翻到上方；点外面或按 Esc 关闭。 */
export function Floating({
  anchorRef,
  open,
  onClose,
  width,
  minHeight = 0,
  children,
  className = "",
}: {
  anchorRef: RefObject<HTMLElement | null>;
  open: boolean;
  onClose: () => void;
  width: number;
  minHeight?: number;
  children: ReactNode;
  className?: string;
}) {
  const panelRef = useRef<HTMLDivElement>(null);
  const [position, setPosition] = useState<CSSProperties | null>(null);
  useLayoutEffect(() => {
    if (!open) return;
    const place = () => {
      const rect = anchorRef.current?.getBoundingClientRect();
      if (!rect) return;
      const panelWidth = Math.min(width, window.innerWidth - 24);
      const left = Math.max(12, Math.min(rect.right - panelWidth, window.innerWidth - panelWidth - 12));
      const below = window.innerHeight - rect.bottom - 18;
      const above = rect.top - 18;
      const upward = below < 320 && above > below;
      const maxHeight = Math.min(520, upward ? above : below);
      if (maxHeight < minHeight) {
        setPosition({ left, width: panelWidth, top: 12, maxHeight: Math.min(520, window.innerHeight - 24) });
        return;
      }
      setPosition(upward
        ? { left, width: panelWidth, bottom: window.innerHeight - rect.top + 6, maxHeight }
        : { left, width: panelWidth, top: rect.bottom + 6, maxHeight });
    };
    place();
    window.addEventListener("resize", place);
    window.addEventListener("scroll", place, true);
    return () => {
      window.removeEventListener("resize", place);
      window.removeEventListener("scroll", place, true);
    };
  }, [open, anchorRef, width, minHeight]);
  useEffect(() => {
    if (!open) return;
    const close = (event: MouseEvent) => {
      const node = event.target as Node;
      if (!anchorRef.current?.contains(node) && !panelRef.current?.contains(node)) onClose();
    };
    document.addEventListener("mousedown", close);
    return () => document.removeEventListener("mousedown", close);
  }, [open, onClose, anchorRef]);
  // Esc 只关这个浮层（它总在外面的弹窗之后打开，位于 Esc 栈顶）。
  useEscapeLayer(open, onClose);
  if (!open || !position) return null;
  return createPortal(
    // 挂在 body 上、在弹窗外：标成模态浮层，外层弹窗的焦点圈在它打开时让出焦点（不然点进搜索框会被拉回弹窗）。
    <div aria-modal="true" className={`gw-popover gw-portal ${className}`} ref={panelRef} role="dialog" style={position}>
      {children}
    </div>,
    document.body,
  );
}

/** 模型列表：左侧全部 / 收藏 / 按供应商跳转，右侧分组列出模型；顶部是「默认（不经 Codex++）」与「断开」。
 * 传了 `own` 与 `onPickOwn` 时，池里的模型后面再列一组 Agent 自带的模型（直连，不经 Codex++）。 */
export function ModelList({
  payload,
  exclude,
  selectedModel,
  selectedModelSelection,
  head,
  skipGroup,
  onPick,
  own,
  ownAgent,
  onPickOwn,
  onManageProviders,
  pinProvider = false,
}: {
  payload: GatewayPayload | null;
  exclude: string[];
  selectedModel: string;
  selectedModelSelection?: DefaultModelSelection | null;
  head?: ReactNode;
  skipGroup?: string;
  onPick: (item: PickerItem) => void;
  own?: OwnModels | null;
  /** Agent 的显示名，自带模型的说明里用。 */
  ownAgent?: string;
  onPickOwn?: (item: PickerItem) => void;
  /** 供应商为空时的快捷跳转回调。 */
  onManageProviders?: () => void;
  pinProvider?: boolean;
}) {
  const nav = useContext(GatewayNavContext);
  const [query, updateQuery] = useState("");
  // 筛选：全部 / 只看收藏 / 只看某一家（或自动组、模型组）。再点一次选中的筛选回到全部。
  const [scope, setScope] = useState<"all" | "favorites" | { section: string }>("all");
  const favoritesOnly = scope === "favorites";
  const sectionOnly = typeof scope === "object" ? scope.section : null;
  const [openSections, setOpenSections] = useState<Record<string, boolean>>({});
  const [closedSearchSections, setClosedSearchSections] = useState<string[]>([]);
  const setQuery = (value: string) => {
    updateQuery(value);
    setClosedSearchSections([]);
  };
  const searching = Boolean(query.trim());
  const providersBySection = useMemo(
    () => new Map<string, GatewayPayload["pool"][number]>((payload?.pool ?? []).map((provider) => [`provider:${provider.id}`, provider])),
    [payload?.pool],
  );
  // 收藏存在网关里（Codex 的选择器也要显示）；旧版存在本窗口的 localStorage，网关里还没有时沿用并迁过去。
  const stored = payload?.gateway.favoriteModels;
  const [favorites, setFavorites] = useState<string[]>(() => (stored && stored.length ? stored : loadFavorites()));
  useEffect(() => {
    if (stored && stored.length) {
      setFavorites(stored);
      return;
    }
    const legacy = loadFavorites();
    if (payload && legacy.length) void persistFavorites(legacy);
    // 只在网关里的收藏变化时同步。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [stored?.join("\n")]);
  const listRef = useRef<HTMLDivElement>(null);
  const ownList = onPickOwn ? own : null;
  const sections = useMemo(() => {
    const ownSection = ownPickerSection(ownList, query, avatarOf);
    const all = withOwnSection(pickerSections(payload, query, avatarOf, exclude, skipGroup, sectionOnly, Boolean(ownSection && (!sectionOnly || sectionOnly === "own"))), ownSection);
    if (sectionOnly) return all.filter((section) => section.key === sectionOnly);
    if (!favoritesOnly) return all;
    // 收藏的是池里的模型；Agent 自带的同名模型不算。
    return all
      .filter((section) => section.key !== "own")
      .map((section) => ({ ...section, items: section.items.filter((item) => isFavoriteModel(favorites, item.model, payload)) }))
      .filter((section) => section.items.length);
  }, [payload, query, exclude, favoritesOnly, sectionOnly, favorites, skipGroup, ownList]);
  const displaySections = useMemo<PickerSection[]>(() => {
    const current = selectedModel.trim();
    if (pinProvider && !favoritesOnly && !sectionOnly && !query.trim() && current && modelDisplay(payload, current, exclude).auto &&
        !sections.some((section) => section.items.some((item) => !item.direct && item.model.toLowerCase() === current.toLowerCase()))) {
      return [{
        key: "current",
        title: t("当前选择"),
        avatar: "",
        items: [{ model: current, label: modelDisplay(payload, current, exclude).title, sub: t("按共享供应商顺序尝试"), avatar: "" }],
      }, ...sections];
    }
    return sections;
  }, [sections, selectedModel, pinProvider, favoritesOnly, sectionOnly, query, payload, exclude]);
  const toggleFavorite = (model: string) => {
    const next = toggleFavoriteModel(favorites, model, payload);
    setFavorites(next);
    void persistFavorites(next);
  };
  const pickScope = (next: "all" | "favorites" | { section: string }) => {
    const same = typeof next === "object" ? sectionOnly === next.section : scope === next;
    setScope(same ? "all" : next);
    if (typeof next === "object" && !same) {
      setOpenSections((current) => ({ ...current, [next.section]: true }));
      setClosedSearchSections((current) => current.filter((key) => key !== next.section));
    }
    if (listRef.current) listRef.current.scrollTop = 0;
  };
  const isSelected = (item: PickerItem) => {
    const current = item.direct ? ownList?.current ?? "" : modelSlugFromRowName(selectedModel);
    if (!item.direct && selectedModelSelection && current.toLowerCase() ===
        `${selectedModelSelection.providerId}/${modelSlugFromRowName(selectedModelSelection.upstreamModel)}`.toLowerCase()) {
      return !selectedModelSelection.providerRemoved
        && item.defaultModelSelection?.providerId === selectedModelSelection.providerId
        && modelSlugFromRowName(item.defaultModelSelection.upstreamModel).toLowerCase() === modelSlugFromRowName(selectedModelSelection.upstreamModel).toLowerCase()
        && item.defaultModelSelection.providerSource === selectedModelSelection.providerSource;
    }
    const model = item.direct ? item.model : modelSlugFromRowName(item.model);
    const providerModel = item.direct ? item.providerModel : item.providerModel && modelSlugFromRowName(item.providerModel);
    return Boolean(current) && (model.toLowerCase() === current.toLowerCase() ||
      Boolean(providerModel && qualifiedProvider(payload, current, exclude) && providerModel.toLowerCase() === current.toLowerCase()));
  };
  const choose = (item: PickerItem) => (item.direct && onPickOwn ? onPickOwn(item) : onPick(item));
  // 当前选中的模型在哪一组：那一组默认展开；选中的在共享供应商里时，Agent 自带（直连）那组默认折叠（#3263）。
  const selectedSection = displaySections.find((section) => section.items.some(isSelected))?.key;
  const expandedByDefault = (key: string) => {
    if (selectedSection && key === selectedSection) return true;
    if (key === "own" && selectedSection) return false;
    return !key.startsWith("provider:");
  };

  const filters = useMemo(
    () => withOwnSection(pickerSections(payload, "", avatarOf, exclude, skipGroup), ownPickerSection(ownList, "", avatarOf)).filter((section) => section.key !== "custom"),
    [payload, exclude, skipGroup, ownList],
  );
  const total = displaySections.reduce((sum, section) => sum + section.items.length, 0);

  // 排版：左侧竖排图标栏（收藏 / 全部 / 各供应商，右侧蓝条标出当前项）；
  // 右侧上方搜索框（聚焦底线高亮）+ 模型列表；「用默认」这类操作仍在底部。
  return (
    <div className="gw-mp" data-scoped={sectionOnly ? "true" : undefined}>
      <nav aria-label={t("供应商")} className="gw-mp-rail">
        <button
          aria-label={t("收藏")}
          aria-pressed={favoritesOnly}
          className="gw-mp-rail-btn gw-mp-rail-star"
          data-active={favoritesOnly}
          onClick={() => pickScope("favorites")}
          title={t("收藏")}
          type="button"
        >
          <Star className="h-4 w-4" />
        </button>
        <button
          aria-label={t("全部")}
          aria-pressed={scope === "all"}
          className="gw-mp-rail-btn"
          data-active={scope === "all"}
          onClick={() => { setScope("all"); setQuery(""); if (listRef.current) listRef.current.scrollTop = 0; }}
          title={t("全部")}
          type="button"
        >
          <LayoutGrid className="h-4 w-4" />
        </button>
        {filters.length ? <span aria-hidden="true" className="gw-mp-rail-sep" /> : null}
        {filters.map((section) => {
          const label = section.key === "group" || section.key === "auto" || section.key === "native" ? t(section.title) : section.title;
          const active = sectionOnly === section.key;
          return (
            <button
              aria-label={label}
              aria-pressed={active}
              className="gw-mp-rail-btn"
              data-active={active}
              key={section.key}
              onClick={() => pickScope({ section: section.key })}
              title={label}
              type="button"
            >
              {section.key === "group"
                ? <Waypoints className="h-4 w-4" />
                : section.key === "auto"
                  ? <Shuffle className="h-4 w-4" />
                  : <Avatar baseUrl={providersBySection.get(section.key)?.baseUrl} name={providersBySection.get(section.key)?.name ?? section.title} size="sm" />}
            </button>
          );
        })}
      </nav>
      <div className="gw-mp-main">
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
              placeholder={t("搜索模型")}
              value={query}
            />
            <em>{tf("{0} 个", [total])}</em>
          </label>
        </div>
        <div className="gw-mp-list" onKeyDown={(event) => { if (moveOptionFocus(event.currentTarget, event.key)) event.preventDefault(); }} ref={listRef}>
          {displaySections.length === 0 ? (
            <div className="gw-empty">
              {favoritesOnly ? t("还没有收藏的模型，点模型右侧的星标收藏。") : payload?.pool.length ? t("未找到模型") : (
                <>
                  <span>{t("还没有可用的供应商，请先到对应 Agent 的「供应商」页添加。")}</span>
                  {onManageProviders ? (
                    <button className="cx-secondary" onClick={onManageProviders} type="button">{t("前往添加供应商")}</button>
                  ) : null}
                </>
              )}
            </div>
          ) : null}
          {displaySections.map((section) => {
            const provider = providersBySection.get(section.key);
            const singleScope = sectionOnly === section.key;
            const expanded = singleScope || (searching ? !closedSearchSections.includes(section.key) : openSections[section.key] ?? expandedByDefault(section.key));
            const titleText = section.key === "group" || section.key === "custom" || section.key === "auto" || section.key === "current" || section.key === "native" ? t(section.title) : section.title;
            return (
            <section className="gw-mp-section" data-section={section.key} key={section.key}>
              <div className="gw-mp-heading">
                {singleScope ? (
                  <div className="gw-mp-heading-static">
                    <span className="gw-mp-heading-name">{titleText}</span>
                    <em>{section.items.length}</em>
                  </div>
                ) : (
                  <button
                    aria-expanded={expanded}
                    className="gw-mp-heading-toggle"
                    onClick={() => {
                      if (searching) {
                        setClosedSearchSections((current) => expanded ? [...current, section.key] : current.filter((key) => key !== section.key));
                      } else {
                        setOpenSections((current) => ({ ...current, [section.key]: !expanded }));
                      }
                    }}
                    type="button"
                  >
                    <ChevronRight aria-hidden="true" className="gw-mp-heading-arrow h-3.5 w-3.5" data-open={expanded} />
                    {section.key === "group" ? <Waypoints className="h-3.5 w-3.5" /> : section.key === "auto" || section.key === "current" ? <Shuffle className="h-3.5 w-3.5" /> : section.key === "custom" ? null : <Avatar baseUrl={provider?.baseUrl} name={provider?.name ?? section.title} size="sm" />}
                    <span className="gw-mp-heading-name">{titleText}</span>
                    <em>{section.items.length}</em>
                  </button>
                )}
                {section.key === "group" && nav.openModelGroups ? (
                  <button className="gw-mp-manage" onClick={nav.openModelGroups} type="button">{t("管理")}</button>
                ) : null}
              </div>
              {expanded ? <div aria-label={titleText} role="listbox">{section.items.map((item) => {
                const selected = isSelected(item);
                const favorite = isFavoriteModel(favorites, item.model, payload);
                const candidate = item.providerModel ?? (item.custom ? item.model : "");
                const ambiguous = Boolean(pinProvider && candidate && (
                  candidate.toLowerCase().startsWith(GROUP_MODEL_PREFIX) ||
                  candidate.includes("*") ||
                  servingProviders(payload, candidate, exclude).length
                ));
                return (
                  <div
                    aria-selected={selected}
                    aria-disabled={ambiguous || undefined}
                    className="gw-mp-item"
                    data-direct={item.direct ? true : undefined}
                    data-selected={selected}
                    key={item.model}
                    onClick={() => { if (!ambiguous) choose(item); }}
                    onKeyDown={(event) => {
                      if ((event.key === "Enter" || event.key === " ") && event.target === event.currentTarget && !ambiguous) {
                        event.preventDefault?.();
                        choose(item);
                      }
                    }}
                    role="option"
                    tabIndex={0}
                  >
                    <span className="gw-mp-text">
                      <strong title={item.model.startsWith(GROUP_MODEL_PREFIX) ? item.sub : item.model}>{item.label}</strong>
                      {ambiguous ? <small>{t("模型 ID 与已有模型名冲突，无法固定到此供应商")}</small> : item.sub && item.sub !== section.title ? <small>{section.key === "current" ? t(item.sub) : item.sub}</small> : null}
                    </span>
                    {item.direct ? (
                      <em className="gw-mp-direct" title={tf("{0} 用自己的登录或 Key 直接向 {1} 要这个模型，不经 Codex++。选它会断开 Codex++ 并还原接入前的设置。", [ownAgent ?? "Agent", item.direct])}>
                        {t("直连，不经 Codex++")}
                      </em>
                    ) : null}
                    {item.direct ? null : <button
                      aria-label={favorite ? t("取消收藏") : t("收藏")}
                      className="gw-mp-star"
                      data-on={favorite}
                      onClick={(event) => { event.stopPropagation(); toggleFavorite(item.model); }}
                      type="button"
                    >
                      <Star className="h-3.5 w-3.5" />
                    </button>}
                    {selected ? <Check className="gw-mp-check h-4 w-4" /> : null}
                  </div>
                );
              })}</div> : null}
            </section>
            );
          })}
        </div>
        {head ? <div className="gw-mp-foot">{head}</div> : null}
      </div>
    </div>
  );
}

/** 把 Agent 自带模型那一组放在池里的模型后面、手输的模型 ID 前面。 */
function withOwnSection(sections: PickerSection[], own: PickerSection | null): PickerSection[] {
  if (!own) return sections;
  const custom = sections.findIndex((section) => section.key === "custom");
  return custom < 0 ? [...sections, own] : [...sections.slice(0, custom), own, ...sections.slice(custom)];
}

/** Agent 详情里的「自带模型」：模型下拉里列不列 Agent 自己的模型（直连，不经 Codex++）。 */
function OwnModelsRow({ agent, payload, busy, run }: { agent: GatewayAgentView; payload: GatewayPayload | null; busy: string | null; run: Run }) {
  const own = agent.ownModels;
  if (!own) return null;
  const shown = !(payload?.gateway.hideOwnModels ?? []).includes(agent.agent);
  return (
    <SetLine
      hint={tf("直连 {0} · {1} 个，不经 Codex++", [own.vendor, String(own.models.length)])}
      title={tf("显示 {0} 自带的模型", [agent.name])}
      tooltip={tf("{0} 用自己的登录或 Key 直接向 {1} 要的模型，不经 Codex++。关掉后模型下拉只列本地服务的模型；{0} 现在用着的那个照样显示。", [agent.name, own.vendor])}
    >
      <Switch
        pending={busy !== null}
        label={tf("在模型下拉里显示 {0} 自带的模型", [agent.name])}
        on={shown}
        onToggle={() => void run(`own-shown:${agent.agent}`, "save_gateway_own_models_shown", { agent: agent.agent, shown: !shown }, t("保存自带模型的显示设置"), true)}
      />
    </SetLine>
  );
}

/** 收藏写进网关（同时留一份在本窗口，后端旧版时也不丢），并把新数据推给其它页面。失败不打扰用户。 */
async function persistFavorites(models: string[]) {
  saveFavorites(models);
  try {
    publishGatewayPayload(await invoke<GatewayResult>("save_gateway_favorites", { models }));
  } catch {
    // 后端没有这个命令（旧版）或保存失败：本窗口里的收藏照样生效。
  }
}

/** Agent 行右侧的模型下拉。 */
/**
 * 只有模型选择器的一个 Agent：别的页面（Desktop 增强页）用来选这个 Agent 的默认模型，和「Agent 接入」那一行同一个下拉、同一套保存。
 * 选完即接入（与 Agent 接入页一致）；Agent 自带的模型不在这里切（那要先断开还原，去 Agent 接入页做）。
 */
export function AgentModelPicker({ agentId, payload, hiddenProviders, busy, run, notify }: {
  agentId: GatewayAgentId;
  payload: GatewayPayload | null;
  /** 页面上隐藏了的供应商：候选里不列它们的模型（仍能路由，已选的照常显示）。 */
  hiddenProviders?: string[];
  busy: string | null;
  run: Run;
  notify: Notify;
}) {
  payload = payloadForAgent(payload, agentId);
  const agent = payload?.agents.find((item) => item.agent === agentId);
  const binding = payload?.gateway.bindings[agentId];
  const [draft, setDraft] = useState<BindingDraft>(() => draftFromBinding(binding));
  const [open, setOpen] = useState(false);
  const bindingKey = JSON.stringify(binding ?? null);
  useEffect(() => {
    setDraft(draftFromBinding(binding));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [bindingKey]);
  if (!agent) return null;
  const connected = agent.enabled;
  const pick = async (item: PickerItem) => {
    setOpen(false);
    const next = { ...draft, model: item.providerModel ?? item.model };
    const error = validateDraft(next, payload, connected ? binding?.model : undefined, null);
    if (error) {
      void notify(t("还不能接入"), t(error), "warning");
      return;
    }
    setDraft(next);
    const saved = await run(`save:${agentId}`, "save_gateway_binding", { agent: agentId, binding: bindingFromDraft(next, binding, item) }, t("保存本地服务绑定"), connected);
    if (!saved) setDraft(draft);
  };
  return (
    <ModelPicker
      agent={agent}
      connected={connected}
      draft={draft}
      hiddenProviders={hiddenProviders}
      onOpenChange={(next) => { if (busy === null || !next) setOpen(next); }}
      onPick={(item) => void pick(item)}
      open={open}
      payload={payload}
    />
  );
}

function ModelPicker({
  agent,
  payload,
  draft,
  hiddenProviders,
  connected,
  open,
  onOpenChange,
  onPick,
  onPickOwn,
  onDisconnect,
  onManageProviders,
}: {
  agent: GatewayAgentView;
  payload: GatewayPayload | null;
  draft: BindingDraft;
  hiddenProviders?: string[];
  connected: boolean;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onPick: (item: PickerItem) => void;
  onPickOwn?: (item: PickerItem) => void;
  onDisconnect?: () => void;
  onManageProviders?: () => void;
}) {
  const buttonRef = useRef<HTMLButtonElement>(null);
  // 候选只列页面上看得见的供应商；判断已选模型能不能用仍按真实的排除名单。
  const listExclude = hiddenProviders?.length ? [...draft.poolExclude, ...hiddenProviders] : draft.poolExclude;
  const selection = payload?.gateway.bindings[agent.agent as GatewayAgentId]?.defaultModelSelection;
  const inactive = disabledGroup(payload, draft.model, selection);
  const original = modelDisplay(payload, draft.model, draft.poolExclude, selection);
  const selectionProvider = selection && payload?.pool.find((entry) => entry.id === selection.providerId);
  const unavailable = agent.defaultSelectionStatus
    ? agent.defaultSelectionStatus === "fallback"
    : original.issue === "unavailable"
      && (!selectionProvider || !providerEnabled(selectionProvider) || draft.poolExclude.includes(selectionProvider.id) || selection?.providerRemoved);
  const effectiveModel = connected ? agent.defaultModel : draft.model;
  const effectiveSelection = unavailable ? null : selection;
  const baseDisplay = connected && !effectiveModel
    ? { title: "", sub: "", group: false }
    : connected && agent.defaultModelDiffers && agent.defaultSelectionStatus !== "invalid" && !effectiveModel.startsWith("group/")
      ? { title: effectiveModel, sub: "", group: false }
    : modelDisplay(payload, effectiveModel, draft.poolExclude, effectiveSelection);
  const display = connected && agent.defaultSelectionStatus === "invalid"
    ? { ...baseDisplay, issue: "invalid" as const }
    : connected && agent.defaultSelectionStatus === "available"
      ? { ...baseDisplay, issue: undefined }
      : baseDisplay;
  const inactiveHint = inactive && connected
    ? tf("原模型组「{0}」已停用，本地服务默认回退为 {1}", [inactive.name, display.title || t("未设置")])
    : unavailable && connected
      ? tf("原默认模型「{0}」不可用，本地服务默认回退为 {1}", [original.title, display.title || t("未设置")])
    : undefined;
  // 没接入、Agent 用着自带的某个模型：按钮上显示它（直连）。
  const own = connected ? null : ownCurrent(agent);
  const showDefault = !connected && !draft.model && !own;
  const selectedModel = connected && agent.defaultModelDiffers && !effectiveModel.startsWith("group/")
    ? ""
    : connected || draft.model ? effectiveModel.trim() || (connected ? "" : agentModels(payload, draft.poolExclude)[0] || "") : "";
  const head = onDisconnect ? (
    <>
      {/* 用默认 = 断开网关并还原接入前的配置，只放这一个入口。 */}
      <button
        className="gw-mp-action"
        data-active={!connected && !own}
        onClick={onDisconnect}
        title={connected ? tf("断开 Codex++，还原 {0} 接入之前的设置", [agent.name]) : tf("{0} 自带的默认值", [agent.name])}
        type="button"
      >
        <AgentIcon agent={agent.agent} className="gw-popover-agent" />
        {t("用默认（不经 Codex++）")}
        {!connected && !own ? <Check className="h-3.5 w-3.5" /> : null}
      </button>
    </>
  ) : undefined;
  return (
    <div className="gw-picker">
      <button aria-expanded={open} aria-haspopup="listbox" className="gw-picker-button" onClick={() => onOpenChange(!open)} ref={buttonRef} title={inactiveHint} type="button">
        <span className="gw-picker-label">{t("默认模型")}</span>
        {showDefault || own ? <AgentIcon agent={agent.agent} className="gw-picker-agent" /> : <ModelViewGlyph view={display} />}
        <span title={own ? tf("{0} 自带的模型，直连 {1}，不经 Codex++", [agent.name, agent.ownModels?.vendor ?? ""]) : undefined}>
          {own ?? (showDefault ? t("默认") : display.title || t("选择模型"))}
        </span>
        {showDefault || own ? null : <AutoTag view={display} />}
        {inactiveHint ? <AlertTriangle aria-label={inactiveHint} className="h-3.5 w-3.5" role="img" /> : null}
        <ChevronDown className="h-3.5 w-3.5" />
      </button>
      <Floating anchorRef={buttonRef} className="gw-model-popover" minHeight={180} onClose={() => onOpenChange(false)} open={open} width={440}>
        <ModelList
          exclude={listExclude}
          head={head}
          onManageProviders={onManageProviders ? () => { onOpenChange(false); onManageProviders(); } : undefined}
          onPick={onPick}
          onPickOwn={onPickOwn}
          own={onPickOwn ? visibleOwnModels(agent, payload) : null}
          ownAgent={agent.name}
          payload={payload}
          pinProvider
          selectedModel={selectedModel}
          selectedModelSelection={effectiveSelection}
        />
      </Floating>
    </div>
  );
}

/** 没接入时 Agent 现在用的自带模型的显示名；没设时为 null。 */
export function ownCurrent(agent: GatewayAgentView): string | null {
  const own = agent.ownModels;
  const current = own?.current.trim();
  if (!own || !current) return null;
  return own.models.find((model) => model.id.toLowerCase() === current.toLowerCase())?.label ?? current;
}

/** Claude 档位的小下拉：前缀是档位名，空值表示同默认模型。 */
function TierPicker({
  label,
  value,
  payload,
  exclude,
  onPick,
  onManageProviders,
  emptyLabel,
  inactiveBlocksRequest = false,
  pinProvider = false,
  memoryTarget,
}: {
  label: string;
  value: string;
  payload: GatewayPayload | null;
  exclude: string[];
  onPick: (model: string, target?: MemoryTarget) => void;
  memoryTarget?: MemoryTarget;
  onManageProviders?: () => void;
  /** 没选时显示的文字；默认「同默认模型」。 */
  emptyLabel?: string;
  inactiveBlocksRequest?: boolean;
  /** 选供应商下的模型时始终固定为 `<供应商 id>/<模型>`，并在按钮上显示供应商名。 */
  pinProvider?: boolean;
}) {
  const empty = emptyLabel ?? t("同默认模型");
  // 记忆和本机判定模型独立保存严格目标，不使用主对话的原生 ID 绑定。
  if (pinProvider && payload?.nativeModelDefaults) payload = { ...payload, nativeModelDefaults: undefined };
  const [open, setOpen] = useState(false);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const selection = memoryTarget?.kind === "provider" ? memoryTarget : undefined;
  const display = value ? modelDisplay(payload, value, exclude, selection) : null;
  const inactive = disabledGroup(payload, value, selection);
  const unavailable = Boolean(pinProvider && value && !inactive && !strictTargetAvailable(payload, value, exclude, memoryTarget));
  const buttonText = display
    ? pinProvider && !display.group && !display.auto && display.sub
      ? `${display.title} · ${display.sub}`
      : display.title
    : empty;
  const buttonTitle = inactive
    ? tf(inactiveBlocksRequest ? "模型组「{0}」已停用，请选择其他模型" : "模型组「{0}」已停用，当前使用默认模型", [inactive.name])
    : unavailable
      ? t("所选供应商或模型当前不可用，请求将直接报错，请重新选择")
      : undefined;
  const head = (
    <button className="gw-mp-action" data-active={!value} onClick={() => { setOpen(false); onPick(""); }} title={t("跟随这一行选的模型")} type="button">
      <span className="gw-tier-default">=</span>
      {empty}
      {!value ? <Check className="h-3.5 w-3.5" /> : null}
    </button>
  );
  return (
    <>
      <button aria-expanded={open} className="gw-tier-button" onClick={() => setOpen(!open)} ref={buttonRef} title={buttonTitle} type="button">
        {label ? <em>{label}</em> : null}
        {display ? <ModelViewGlyph view={display} /> : null}
        <span>{buttonText}{inactive ? ` · ${t("已停用")}` : unavailable ? ` · ${t("已不可用")}` : ""}</span>
        {display ? <AutoTag view={display} /> : null}
        <ChevronDown className="h-3.5 w-3.5" />
      </button>
      <Floating anchorRef={buttonRef} className="gw-model-popover" minHeight={180} onClose={() => setOpen(false)} open={open} width={520}>
        <ModelList
          exclude={exclude}
          head={head}
          onManageProviders={onManageProviders ? () => { setOpen(false); onManageProviders(); } : undefined}
          onPick={(item) => {
            setOpen(false);
            if (pinProvider) onPick(item.providerModel ?? item.model, memoryTargetFromPicker(item, memoryTarget));
            else onPick(item.model);
          }}
          payload={payload}
          selectedModelSelection={selection}
          selectedModel={value}
        />
      </Floating>
    </>
  );
}
