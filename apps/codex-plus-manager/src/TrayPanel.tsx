import { enhancementPlatformFromUserAgent } from "./enhancement-catalog";
import { flowProviderSlot } from "./flow-provider-colors";
import "./flow-provider-colors.css";
/**
 * 托盘快捷面板：四个页签——
 * 概览（Codex 状态与启动 / 重启 / 停止、今日速览、常用入口）、
 * 用量（今天 / 7 天的请求与 token、订阅额度、余额）、网关（各 Agent 换模型、最近请求）、
 * 实时（Agent → Codex++ → 供应商的实时请求流，每条真实请求一颗来回的光点）。
 * 旧版的直连供应商切换不放进面板：供应商统一在网关里管。
 *
 * 会拉起进程的操作（启动 / 重启 / 停止 Codex）不在面板里重做一遍，而是发给主窗口，
 * 走主窗口现有的流程（校验、冲突弹窗、等待启动结果），做完主窗口回一个结果。
 */
import { useEffect, useMemo, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { emit, listen } from "@tauri-apps/api/event";
import {
  Activity,
  AlertTriangle,
  AppWindow,
  ChartColumn,
  Radio,
  Check,
  ChevronDown,
  ChevronRight,
  ExternalLink,
  House,
  MessagesSquare,
  Play,
  Plug,
  Split,
  RefreshCw,
  RotateCw,
  ScrollText,
  Settings,
  Square,
  Waypoints,
  X,
  type LucideIcon,
} from "lucide-react";
import { getLanguage, setLanguage, subscribeLanguage, syncStoredLanguage, t, tf } from "./i18n";
import { useEscapeLayer } from "./use-escape-layer";
import { ModelList, Floating, ownCurrent } from "./GatewayAgents";
import { AgentDisconnectDialog } from "./AgentDisconnectDialog";
import {
  glanceAgents,
  agentName,
  bindingFromDraft,
  disabledGroup,
  costText,
  draftFromBinding,
  formatMoney,
  formatTokens,
  modelDisplay,
  providerEnabled,
  groupDisplayName,
  prettyModelName,
  quotaWindowLabel,
  relativeTime,
  type GatewayAgentView,
  type GatewayPayload,
  type GatewayResult,
  type ProviderBalance,
  type PickerItem,
  type UsageSummary,
  maskAccountName,
  visibleOwnModels,
} from "./gateway-model";
import { APP_LOGO_URL, AutoTag, Avatar, AgentIcon, ModelViewGlyph } from "./gateway-ui";
import { HubTopology } from "./HubOverview";
import type { HubLink } from "./hub-overview-model";
import { FlowRequestRow, useRequestFlow } from "./RequestFlow";
import { isWindowVisible, subscribeWindowVisibility } from "./window-visibility";
import { cachedProviderBalances, loadProviderBalances, subscribeProviderBalances, syncProviderBalancePool } from "./provider-balances";
import { busyLinks, liveFlowRoutes, flowColumns, flowStatus } from "./request-flow-model";
import {
  activeRelayItem,
  codexEnhanced,
  codexState,
  gatewayConnected,
  gatewayIntroNeeded,
  readStoredTrayTab,
  storeTrayTab,
  trayQuotaRows,
  usageGlance,
  TRAY_LANGUAGE_EVENT,
  TRAY_REQUEST_EVENT,
  TRAY_RESULT_EVENT,
  TRAY_TABS,
  type CodexState,
  type TrayOverview,
  type TrayRelayKind,
  type TrayRequest,
  type TrayResult,
  type TrayRoute,
  type TraySettings,
  type TrayTabId,
} from "./tray-panel-model";
import { applyResolvedTheme, loadThemePreference, resolveTheme, systemPrefersDark, watchSystemTheme } from "./theme-mode";
import "./GatewayPage.css";
import "./TrayPanel.css";

/** 面板与主窗口共用主题设置（主窗口写在 localStorage 里），跟随系统时按当前系统外观。 */
function applyTheme() {
  applyResolvedTheme(resolveTheme(loadThemePreference(), systemPrefersDark()));
}

type LogEntry = {
  id: string;
  timestampMs: number;
  model: string;
  upstreamModel?: string;
  relayName?: string;
  statusCode?: number;
  success?: boolean;
  state?: string | null;
  durationMs?: number;
  agent?: string | null;
  usage?: { inputTokens: number; outputTokens: number } | null;
};

type UsageRange = "today" | "7d";

/** 网关页签要看实时请求，刷得勤一些；其它页签慢一点。都只在面板可见时刷。 */
const REFRESH_MS: Record<TrayTabId, number> = { home: 5000, usage: 8000, gateway: 3000, flow: 8000 };
/** 实时页签的请求流单独每秒读一次（只读日志末尾），光点跟得上真实请求。 */
const FLOW_REFRESH_MS = 1000;
/** 实时页签列出的请求条数。 */
const FLOW_LIST_LIMIT = 20;
/** 发给主窗口的请求最多等这么久（启动 Codex 本身最多等 30 秒）。 */
const REQUEST_TIMEOUT_MS = 90_000;

const TAB_META: Record<TrayTabId, { label: string; icon: LucideIcon }> = {
  home: { label: "概览", icon: House },
  usage: { label: "用量", icon: ChartColumn },
  // 各 Agent 经本地服务用的模型（原「网关」页签）。
  gateway: { label: "模型", icon: Waypoints },
  flow: { label: "实时", icon: Radio },
};

type Pending = { id: string; kind: TrayRequest["kind"]; target?: string };
type Flash = { tone: "ok" | "error"; text: string };

export function TrayPanel() {
  useSyncExternalStore(subscribeLanguage, getLanguage, getLanguage);
  const [tab, setTabState] = useState<TrayTabId>(() => readStoredTrayTab());
  const [overview, setOverview] = useState<TrayOverview | null>(null);
  const [settings, setSettings] = useState<TraySettings | null>(null);
  const [payload, setGatewayPayload] = useState<GatewayPayload | null>(null);
  const setPayload = (next: GatewayPayload) => {
    syncProviderBalancePool(next.pool);
    setGatewayPayload(next);
  };
  const [logs, setLogs] = useState<LogEntry[]>([]);
  const [range, setRange] = useState<UsageRange>("today");
  const [usage, setUsage] = useState<Partial<Record<UsageRange, UsageSummary>>>({});
  const { balances, failed: balancesFailed, at: balancesAt } = useSyncExternalStore(subscribeProviderBalances, cachedProviderBalances, cachedProviderBalances);
  const [balancesLoading, setBalancesLoading] = useState(false);
  const [pending, setPending] = useState<Pending | null>(null);
  const [flash, setFlash] = useState<Flash | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const [confirmingQuit, setConfirmingQuit] = useState(false);
  const [checkingQuit, setCheckingQuit] = useState(false);
  const checkingQuitRef = useRef(false);
  const gatewaySequence = useRef(0);
  const logsSequence = useRef(0);
  const pendingRef = useRef<Pending | null>(null);
  const tabRef = useRef(tab);
  const rangeRef = useRef(range);
  tabRef.current = tab;
  rangeRef.current = range;

  const loadOverview = async () => {
    try {
      setOverview(await invoke<TrayOverview>("load_overview"));
    } catch {
      // 读不到时保持上一次的状态。
    }
  };
  const loadSettings = async () => {
    try {
      const result = await invoke<TraySettings>("load_tray_settings");
      if (Array.isArray(result.relayProfiles)) setSettings(result);
    } catch {
      // 同上。
    }
  };
  const loadGateway = async () => {
    const sequence = ++gatewaySequence.current;
    try {
      const result = await invoke<GatewayResult>("load_tray_gateway");
      if (sequence !== gatewaySequence.current || result.status !== "ok"
        || !result.gateway || !Array.isArray(result.pool) || typeof result.helperRunning !== "boolean") return null;
      setPayload(result as GatewayPayload);
      return result.helperRunning;
    } catch {
      return null;
    }
  };
  const loadLogs = async () => {
    const sequence = ++logsSequence.current;
    try {
      const result = await invoke<{ status: string; entries?: LogEntry[] }>("load_request_logs", { limit: 40 });
      if (sequence !== logsSequence.current || result.status !== "ok" || !Array.isArray(result.entries)) return null;
      setLogs(result.entries);
      return result.entries.some((entry) => entry.state === "running");
    } catch {
      return null;
    }
  };
  const loadUsage = async (which: UsageRange) => {
    try {
      const result = await invoke<{ status: string } & Partial<UsageSummary>>("load_gateway_usage", { range: which });
      if (result.status === "ok" && result.totals) setUsage((current) => ({ ...current, [which]: result as UsageSummary }));
    } catch {
      // 读不到就保持空。
    }
  };
  const loadBalances = async () => {
    setBalancesLoading(true);
    try {
      await loadProviderBalances(
        () => invoke<{ status: string; balances?: ProviderBalance[] }>("load_gateway_balances"),
        { force: true },
      );
    } finally {
      setBalancesLoading(false);
    }
  };

  /** 只读当前页签用得到的数据；Codex 状态在页头也要用，每次都读。 */
  const loadTab = async (which: TrayTabId) => {
    const jobs: Array<Promise<unknown>> = [loadOverview()];
    if (which === "home") jobs.push(loadSettings(), loadUsage("today"));
    if (which === "usage") jobs.push(loadUsage(rangeRef.current));
    if (which === "flow") jobs.push(loadUsage("today"));
    if (!checkingQuitRef.current) {
      jobs.push(loadGateway());
      if (which === "gateway") jobs.push(loadLogs());
    }
    await Promise.all(jobs);
  };

  const setTab = (next: TrayTabId) => {
    setTabState(next);
    storeTrayTab(next);
    void loadTab(next);
  };

  useEffect(() => {
    applyTheme();
    void syncStoredLanguage().catch(() => {});
    void loadTab(tabRef.current);
    const onStorage = (event: StorageEvent) => {
      applyTheme();
      void syncStoredLanguage(event.key).catch(() => {});
    };
    const onFocus = () => {
      applyTheme();
      void syncStoredLanguage().catch(() => {});
      void loadTab(tabRef.current);
    };
    const unlisten = listen<unknown>(TRAY_LANGUAGE_EVENT, ({ payload }) => {
      if (payload === "zh" || payload === "zh-TW" || payload === "en") {
        void setLanguage(payload, false).catch(() => {});
      }
    }).catch(() => undefined);
    window.addEventListener("storage", onStorage);
    window.addEventListener("focus", onFocus);
    const stopWatchingSystemTheme = watchSystemTheme(() => applyTheme());
    return () => {
      window.removeEventListener("storage", onStorage);
      window.removeEventListener("focus", onFocus);
      void unlisten.then((stop) => stop?.());
      stopWatchingSystemTheme();
    };
    // 只在挂载时注册。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    let timer: number | undefined;
    const clearTimer = () => {
      if (timer !== undefined) {
        window.clearInterval(timer);
        timer = undefined;
      }
    };
    const startTimer = () => {
      if (timer === undefined && isWindowVisible()) {
        timer = window.setInterval(() => {
          if (isWindowVisible()) void loadTab(tab);
        }, REFRESH_MS[tab]);
      }
    };
    const unsubscribe = subscribeWindowVisibility((visible) => {
      if (visible) {
        void syncStoredLanguage().catch(() => {});
        void loadTab(tab);
        startTimer();
      } else {
        clearTimer();
      }
    });
    startTimer();
    return () => {
      clearTimer();
      unsubscribe();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab]);

  // 主窗口做完面板发去的请求后回一个结果。
  useEffect(() => {
    let disposed = false;
    let stop: (() => void) | undefined;
    void listen<TrayResult>(TRAY_RESULT_EVENT, (event) => {
      const result = event.payload;
      const current = pendingRef.current;
      if (disposed || !current || !result || result.id !== current.id) return;
      finishPending(current, result.ok, result.message);
    }).then((unlisten) => {
      if (disposed) unlisten();
      else stop = unlisten;
    });
    return () => {
      disposed = true;
      stop?.();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (!flash) return;
    const timer = window.setTimeout(() => setFlash(null), 4000);
    return () => window.clearTimeout(timer);
  }, [flash]);

  useEffect(() => {
    if (!confirmingQuit) return;
    const timer = window.setTimeout(() => setConfirmingQuit(false), 5000);
    return () => window.clearTimeout(timer);
  }, [confirmingQuit]);

  const finishPending = (current: Pending, ok: boolean, message?: string) => {
    pendingRef.current = null;
    setPending(null);
    if (current.kind !== "navigate") {
      if (!ok) setFlash({ tone: "error", text: message || t("没有完成，详情见主窗口。") });
    }
    void loadTab(tabRef.current);
  };

  /**
   * 轻量模式下主窗口关掉后已销毁（#2677）：发请求前让后端按需在后台重建主窗口，
   * 并等它的前端注册好监听，否则请求没人接、只能等超时。失败也照常发，由超时兜底。
   */
  const prepareMainWindow = () => invoke<boolean>("main_window_prepare").catch(() => false);

  /** 把请求发给主窗口。同一时间只处理一个。 */
  const request = async (body: { kind: "launch" | "restart" | "stop" }, target?: string) => {
    if (pendingRef.current) return;
    const id = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
    const next: Pending = { id, kind: body.kind, target };
    pendingRef.current = next;
    setPending(next);
    setFlash(null);
    window.setTimeout(() => {
      if (pendingRef.current?.id === id) finishPending(next, false, t("主窗口没有回应，请打开 Codex++ 查看。"));
    }, REQUEST_TIMEOUT_MS);
    try {
      await prepareMainWindow();
      await emit(TRAY_REQUEST_EVENT, { ...body, id } satisfies TrayRequest);
    } catch (error) {
      finishPending(next, false, String(error));
    }
  };

  /** 在主窗口打开某页：先让主窗口切页，再把它叫出来（面板随之收起）。 */
  const openRoute = async (route: TrayRoute) => {
    try {
      await prepareMainWindow();
      await emit(TRAY_REQUEST_EVENT, { id: `nav-${Date.now().toString(36)}`, kind: "navigate", route } satisfies TrayRequest);
    } catch {
      // 切页失败也照样打开主窗口。
    }
    void invoke("tray_panel_action", { action: "open" });
  };

  const action = (name: "open" | "windows" | "quit" | "hide") => void invoke("tray_panel_action", { action: name });

  const requestQuit = async () => {
    if (checkingQuitRef.current) return;
    checkingQuitRef.current = true;
    setCheckingQuit(true);
    let timer: number | undefined;
    try {
      // 即使面板刚打开、旧快照显示服务已关，也必须重新核对服务和进行中的请求。
      const checks = Promise.all([loadGateway(), loadLogs()]);
      const gatewayRead = gatewaySequence.current;
      const status = await Promise.race([
        checks,
        new Promise<null>((resolve) => { timer = window.setTimeout(() => resolve(null), 10_000); }),
      ]);
      if (gatewayRead === gatewaySequence.current && status?.every((active) => active === false)) {
        action("quit");
        return;
      }
      if (!status || status.includes(null)) setFlash({ tone: "error", text: t("状态未知") });
      setConfirmingQuit(true);
    } finally {
      window.clearTimeout(timer);
      checkingQuitRef.current = false;
      setCheckingQuit(false);
    }
  };

  // 面板靠失焦收起；没拿到焦点时不会失焦，就一直置顶关不掉（#3213）。给一个收起按钮，Esc 也收起。
  // 面板里的弹层后登记、排在上面，Esc 先关它们。
  useEscapeLayer(true, () => action("hide"));

  const refreshNow = async () => {
    setRefreshing(true);
    try {
      await loadTab(tab);
    } finally {
      setRefreshing(false);
    }
  };

  const state = codexState(overview);

  return (
    <div className="gateway-page tray-panel">
      <header className="tp-head" data-tauri-drag-region>
        <img alt="" src={APP_LOGO_URL} />
        <div className="tp-head-title" data-tauri-drag-region>
          <strong>Codex++</strong>
          <span data-tauri-drag-region>
            <i className="tp-dot" data-tone={codexTone(state)} />
            {codexStateText(state)}
          </span>
        </div>
        <button aria-label={t("刷新")} className="gw-icon-button" onClick={() => void refreshNow()} title={t("刷新")} type="button">
          <RefreshCw aria-hidden="true" className={`h-4 w-4 ${refreshing ? "animate-spin" : ""}`} />
        </button>
        <button aria-label={t("打开 Codex++")} className="gw-icon-button" onClick={() => action("open")} title={t("打开 Codex++")} type="button">
          <ExternalLink aria-hidden="true" className="h-4 w-4" />
        </button>
        <button aria-label={t("收起面板")} className="gw-icon-button" onClick={() => action("hide")} title={t("收起面板")} type="button">
          <X aria-hidden="true" className="h-4 w-4" />
        </button>
      </header>

      <nav aria-label={t("快捷面板页签")} className="tp-tabs" role="tablist">
        {TRAY_TABS.map((id) => {
          const meta = TAB_META[id];
          const Icon = meta.icon;
          const badge = id === "gateway" && gatewayConnected(payload);
          return (
            <button aria-selected={tab === id} className="tp-tab" data-active={tab === id} key={id} onClick={() => setTab(id)} role="tab" type="button">
              <Icon aria-hidden="true" />
              <span>{t(meta.label)}</span>
              {badge ? <i className="tp-tab-badge" title={t("有 Agent 已接入本地服务")} /> : null}
            </button>
          );
        })}
      </nav>

      <div className="tp-body" role="tabpanel">
        {tab === "home" ? (
          <HomeTab
            onOpenRoute={openRoute}
            onRequest={request}
            onShowUsage={() => setTab("usage")}
            overview={overview}
            pending={pending}
            settings={settings}
            today={usage.today ?? null}
          />
        ) : null}
        {tab === "usage" ? (
          <UsageTab
            balances={balances}
            balancesAt={balancesAt}
            balancesFailed={Boolean(balancesFailed)}
            balancesLoading={balancesLoading}
            onLoadBalances={() => void loadBalances()}
            onOpenRoute={openRoute}
            onRange={(next) => {
              setRange(next);
              rangeRef.current = next;
              void loadUsage(next);
            }}
            payload={payload}
            range={range}
            summary={usage[range] ?? null}
          />
        ) : null}
        {tab === "gateway" ? <GatewayTab logs={logs} onOpenRoute={openRoute} onPayload={(next) => {
          gatewaySequence.current++;
          setPayload(next);
        }} payload={payload} /> : null}
        {tab === "flow" ? <FlowTab onOpenRoute={openRoute} payload={payload} today={usage.today ?? null} /> : null}
      </div>

      {flash ? (
        <div className="tp-flash" data-tone={flash.tone} role="status">
          {flash.text}
        </div>
      ) : null}

      <footer className="tp-foot">
        <button className="tp-foot-button" onClick={() => void openRoute("settings")} type="button">
          <Settings aria-hidden="true" />
          {t("设置")}
        </button>
        {!confirmingQuit && enhancementPlatformFromUserAgent(navigator.userAgent) === "windows" ? (
          <button className="tp-foot-button" onClick={() => action("windows")} type="button">
            <AppWindow aria-hidden="true" />
            {t("Codex 窗口")}
          </button>
        ) : null}
        <span />
        {confirmingQuit ? (
          <div className="tp-quit-confirm" role="group" aria-label={t("确认退出")}>
            <button className="tp-foot-button" onClick={() => setConfirmingQuit(false)} type="button">{t("取消")}</button>
            <button
              className="tp-foot-button tp-foot-danger"
              onClick={() => {
                setConfirmingQuit(false);
                action("quit");
              }}
              type="button"
            >
              {t("确认退出？")}
            </button>
          </div>
        ) : (
          <button
            className="tp-foot-button"
            disabled={checkingQuit}
            onClick={() => void requestQuit()}
            type="button"
          >
            {checkingQuit ? t("正在检查…") : t("退出")}
          </button>
        )}
      </footer>
    </div>
  );
}

function codexTone(state: CodexState): string {
  return state === "running" ? "on" : state === "missing" ? "error" : "off";
}

function codexStateText(state: CodexState): string {
  if (state === "running") return t("Codex 运行中");
  if (state === "stopped") return t("Codex 未运行");
  if (state === "missing") return t("没有找到 Codex");
  return t("正在检查 Codex…");
}

function Section({ title, aside, children }: { title: string; aside?: ReactNode; children: ReactNode }) {
  return (
    <section className="tp-section">
      <div className="tp-section-head">
        <span>{title}</span>
        {aside}
      </div>
      {children}
    </section>
  );
}

function LinkButton({ label, onClick }: { label: string; onClick: () => void }) {
  return (
    <button className="tp-link" onClick={onClick} type="button">
      {label}
      <ChevronRight aria-hidden="true" />
    </button>
  );
}

/* —————————————— 概览 —————————————— */

const QUICK_LINKS: Array<{ route: TrayRoute; label: string; icon: LucideIcon }> = [
  { route: "sessions", label: "会话", icon: MessagesSquare },
  { route: "requestLog", label: "请求日志", icon: ScrollText },
  { route: "gateway", label: "Agent 接入", icon: Waypoints },
  { route: "gatewayRouting", label: "路由", icon: Split },
  { route: "gatewayUsage", label: "用量统计", icon: Activity },
];

function HomeTab({
  overview,
  settings,
  today,
  pending,
  onRequest,
  onOpenRoute,
  onShowUsage,
}: {
  overview: TrayOverview | null;
  settings: TraySettings | null;
  today: UsageSummary | null;
  pending: Pending | null;
  onRequest: (body: { kind: "launch" | "restart" | "stop" }) => Promise<void>;
  onOpenRoute: (route: TrayRoute) => Promise<void>;
  onShowUsage: () => void;
}) {
  const state = codexState(overview);
  const enhanced = codexEnhanced(overview);
  const active = activeRelayItem(settings);
  const glance = usageGlance(today);
  const busy = pending !== null;
  const busyKind = pending && pending.kind !== "navigate" ? pending.kind : null;
  const connection = settings?.relayProfilesEnabled === false
    ? t("供应商配置已关闭")
    : !active
      ? t("还没有配置供应商")
      : active.kind === "gateway"
        ? t("经 Codex++ 本地服务")
        : tf("直连 · {0}", [active.name || t("未命名供应商")]);
  return (
    <>
      <div className="tp-card tp-codex">
        <div className="tp-codex-top">
          <AgentIcon agent="codex" className="tp-codex-icon" />
          <div className="tp-codex-name">
            <strong>Codex</strong>
            <small>{overview?.codex_version ? `v${overview.codex_version}` : state === "missing" ? t("没有找到 Codex 应用") : "—"}</small>
          </div>
          <span className="tp-state" data-tone={codexTone(state)}>
            <i className="tp-dot" data-tone={codexTone(state)} />
            {state === "running" ? t("运行中") : state === "stopped" ? t("未运行") : state === "missing" ? t("未找到") : t("检查中")}
          </span>
        </div>
        <div className="tp-codex-facts">
          <span title={active?.detail}>
            <Plug aria-hidden="true" />
            {connection}
          </span>
          {state === "running" ? (
            <span data-tone={enhanced ? "ok" : "warn"}>
              {enhanced ? <Check aria-hidden="true" /> : <AlertTriangle aria-hidden="true" />}
              {enhanced ? t("增强功能已生效") : t("增强功能未连接")}
            </span>
          ) : null}
        </div>
        <div className="tp-codex-actions">
          {state === "running" ? (
            <>
              <button className="tp-button" data-variant="primary" disabled={busy} onClick={() => void onRequest({ kind: "restart" })} type="button">
                <RotateCw aria-hidden="true" className={busyKind === "restart" ? "animate-spin" : ""} />
                {busyKind === "restart" ? t("正在重启…") : enhanced ? t("重启 Codex") : t("重启并挂载")}
              </button>
              <button className="tp-button" disabled={busy} onClick={() => void onRequest({ kind: "stop" })} type="button">
                <Square aria-hidden="true" />
                {busyKind === "stop" ? t("正在停止…") : t("停止")}
              </button>
            </>
          ) : state === "missing" ? (
            <button className="tp-button" data-variant="primary" onClick={() => void onOpenRoute("settings")} type="button">
              <Settings aria-hidden="true" />
              {t("选择 Codex 路径")}
            </button>
          ) : (
            <button className="tp-button" data-variant="primary" disabled={busy} onClick={() => void onRequest({ kind: "launch" })} type="button">
              <Play aria-hidden="true" />
              {busyKind === "launch" ? t("正在启动…") : t("启动 Codex")}
            </button>
          )}
        </div>
      </div>

      <button className="tp-card tp-today" onClick={onShowUsage} title={t("查看用量")} type="button">
        <Stat label={t("今日请求")} value={glance ? String(glance.calls) : "—"} />
        <Stat label="Token" value={glance ? formatTokens(glance.inputTokens + glance.outputTokens) : "—"} />
        <Stat label={t("成功率")} value={glance?.successRate != null ? `${Math.round(glance.successRate * 100)}%` : "—"} />
        <ChevronRight aria-hidden="true" className="tp-today-arrow" />
      </button>

      <Section title={t("快速打开")}>
        <div className="tp-quick">
          {QUICK_LINKS.map((link) => {
            const Icon = link.icon;
            return (
              <button className="tp-quick-item" key={link.route} onClick={() => void onOpenRoute(link.route)} type="button">
                <Icon aria-hidden="true" />
                <span>{t(link.label)}</span>
              </button>
            );
          })}
        </div>
      </Section>
    </>
  );
}

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <span className="tp-stat">
      <strong>{value}</strong>
      <small>{label}</small>
    </span>
  );
}

/* —————————————— 用量 —————————————— */

function UsageTab({
  range,
  summary,
  payload,
  balances,
  balancesAt,
  balancesFailed,
  balancesLoading,
  onRange,
  onLoadBalances,
  onOpenRoute,
}: {
  range: UsageRange;
  summary: UsageSummary | null;
  payload: GatewayPayload | null;
  balances: ProviderBalance[] | null;
  balancesAt: number;
  balancesFailed: boolean;
  balancesLoading: boolean;
  onRange: (range: UsageRange) => void;
  onLoadBalances: () => void;
  onOpenRoute: (route: TrayRoute) => Promise<void>;
}) {
  const glance = usageGlance(summary);
  const cost = costText(summary?.costs);
  const quotas = trayQuotaRows(payload?.pool, Date.now());
  const hasPool = Boolean(payload?.pool.length);
  return (
    <>
      <div className="tp-range">
        <div aria-label={t("统计范围")} className="tp-range-tabs" role="tablist">
          {(["today", "7d"] as const).map((id) => (
            <button aria-selected={range === id} data-active={range === id} key={id} onClick={() => onRange(id)} role="tab" type="button">
              {id === "today" ? t("今天") : t("7 天")}
            </button>
          ))}
        </div>
        <span />
        <LinkButton label={t("完整统计")} onClick={() => void onOpenRoute("gatewayUsage")} />
      </div>

      <div className="tp-card tp-stats">
        <Stat label={t("请求")} value={glance ? String(glance.calls) : "—"} />
        <Stat label={t("成功率")} value={glance?.successRate != null ? `${Math.round(glance.successRate * 100)}%` : "—"} />
        <Stat label={t("输入")} value={glance ? formatTokens(glance.inputTokens) : "—"} />
        <Stat label={t("输出")} value={glance ? formatTokens(glance.outputTokens) : "—"} />
      </div>
      {cost ? <p className="tp-cost">{tf("按填写的价格估算：{0}", [cost])}</p> : null}

      {glance && glance.topModels.length ? (
        <Section title={t("用得最多的模型")}>
          <div className="tp-card tp-bars">
            {glance.topModels.map((model) => {
              const name = groupDisplayName(payload, model.key) ?? prettyModelName(model.label);
              return (
                <div className="tp-bar-row" key={model.key}>
                  <span className="tp-bar-label" title={groupDisplayName(payload, model.key) ?? model.label}>{name}</span>
                  <span className="tp-bar-track"><i style={{ width: `${Math.max(3, Math.round(model.share * 100))}%` }} /></span>
                  <span className="tp-bar-value">{formatTokens(model.tokens)}</span>
                </div>
              );
            })}
          </div>
        </Section>
      ) : null}
      {glance && glance.calls === 0 ? <p className="tp-note">{t("只统计经过 Codex++ 的请求（本地服务或协议转换）。直连时请求不经过 Codex++，这里不会有记录。")}</p> : null}

      {quotas.length ? (
        <Section title={t("订阅额度")}>
          <div className="tp-card tp-list">
            {quotas.map((row) => (
              <div className="tp-quota" key={row.providerId}>
                <div className="tp-quota-name">
                  <Avatar name={row.name} size="sm" />
                  <strong>{maskAccountName(row.name)}</strong>
                  {row.plan && !row.name.includes(row.plan) ? <em className="tp-kind">{row.plan}</em> : null}
                </div>
                {row.windows.map(({ window, remaining }, index) => {
                  const label = quotaWindowLabel(window);
                  return (
                    <div className="tp-bar-row" key={index}>
                      <span className="tp-bar-label">{label.args.length ? tf(label.text, label.args) : t(label.text)}</span>
                      <span className="tp-bar-track" data-tone={remaining < 0.15 ? "low" : remaining < 0.4 ? "mid" : "ok"}><i style={{ width: `${Math.round(remaining * 100)}%` }} /></span>
                      <span className="tp-bar-value">{tf("剩 {0}%", [Math.round(remaining * 100)])}</span>
                    </div>
                  );
                })}
              </div>
            ))}
          </div>
        </Section>
      ) : null}

      {hasPool ? (
        <Section
          aside={(
            <button className="tp-link" disabled={balancesLoading} onClick={onLoadBalances} type="button">
              {balancesLoading ? t("查询中…") : balances ? t("重新查询") : t("查询余额")}
            </button>
          )}
          title={t("余额")}
        >
          {balancesFailed ? <p className="tp-note">
            {balances?.length ? `${t("余额刷新失败，当前显示上次读取的余额。")} ${new Date(balancesAt).toLocaleString()}` : t("余额查询失败，请稍后重试。")}
          </p> : null}
          {balancesFailed && !balances?.length ? null : balances === null ? (
            <p className="tp-note">{t("会联网查询共享供应商里中转站和 DeepSeek 等厂商的余额。")}</p>
          ) : balances.length === 0 ? (
            <p className="tp-note">{t("没有可以查询余额的供应商。")}</p>
          ) : (
            <div className="tp-card tp-list">
              {balances.map((balance) => (
                <div className="tp-balance" key={balance.providerId}>
                  <Avatar baseUrl={balance.baseUrl} name={balance.provider} size="sm" />
                  <strong>{maskAccountName(balance.provider)}</strong>
                  <span data-tone={balance.error ? "error" : undefined} title={balance.error ?? (balance.note ? t(balance.note) : undefined)}>
                    {balance.error ? t("查询失败") : balance.amount != null ? formatMoney(balance.amount, balance.currency) : "—"}
                  </span>
                </div>
              ))}
            </div>
          )}
        </Section>
      ) : null}
    </>
  );
}

/* —————————————— 网关 —————————————— */

function GatewayTab({
  payload,
  logs,
  onPayload,
  onOpenRoute,
}: {
  payload: GatewayPayload | null;
  logs: LogEntry[];
  onPayload: (payload: GatewayPayload) => void;
  onOpenRoute: (route: TrayRoute) => Promise<void>;
}) {
  const [message, setMessage] = useState("");
  const run = async (command: string, args: Record<string, unknown>) => {
    try {
      const result = await invoke<GatewayResult>(command, args);
      if (result.gateway && Array.isArray(result.pool)) onPayload(result as GatewayPayload);
      setMessage(result.status === "ok" ? "" : result.message);
      return result.status === "ok";
    } catch (error) {
      setMessage(String(error));
      return false;
    }
  };

  if (gatewayIntroNeeded(payload)) {
    return (
      <div className="tp-card tp-intro">
        <Waypoints aria-hidden="true" className="tp-intro-icon" />
        <strong>{t("还没用上本地服务")}</strong>
        <p>{t("本地服务把 Codex、Claude Code、Grok 接到同一个共享供应商：一处管理 Key 和模型，在这里就能随时给每个 Agent 换模型。")}</p>
        <div className="tp-intro-actions">
          <button className="tp-button" data-variant="primary" onClick={() => void onOpenRoute("addDirectProvider")} type="button">{t("添加供应商")}</button>
          <button className="tp-button" onClick={() => void onOpenRoute("gateway")} type="button">{t("了解本地服务")}</button>
        </div>
      </div>
    );
  }

  const now = Date.now();
  const recent = logs.slice(0, 8);
  return (
    <>
      <div className="tp-gateway-status">
        <i className="tp-dot" data-tone={payload?.helperRunning ? "on" : "off"} />
        <span>{payload?.helperRunning ? tf("本地服务运行中 · 127.0.0.1:{0}", [payload.port]) : t("本地服务没有运行")}</span>
        <LinkButton label={t("管理")} onClick={() => void onOpenRoute("gateway")} />
      </div>

      <Section title={t("各 Agent 用的模型")}>
        <div className="tp-card tp-list">
          {glanceAgents(payload?.agents).map((agent) => (
            <PanelAgentRow agent={agent} key={agent.agent} onRun={run} payload={payload} onAddDirectProvider={() => void onOpenRoute("addDirectProvider")} />
          ))}
        </div>
        {message ? <p className="tp-error">{message}</p> : null}
      </Section>

      <Section aside={<LinkButton label={t("全部")} onClick={() => void onOpenRoute("requestLog")} />} title={t("最近请求")}>
        <div className="tp-card tp-list">
          {recent.map((entry) => {
            const running = entry.state === "running";
            const ok = !running && entry.success !== false && (entry.statusCode ?? 200) < 400;
            const when = relativeTime(entry.timestampMs, now);
            const agent = entry.agent || "codex";
            const tokens = entry.usage ? `${formatTokens(entry.usage.inputTokens)} → ${formatTokens(entry.usage.outputTokens)}` : "";
            return (
              <div className="tp-log" key={entry.id}>
                <span className="tp-log-icon-wrap" title={agentName(agent)}>
                  <AgentIcon agent={agent} className="tp-log-icon" />
                </span>
                <div className="tp-log-main">
                  <strong>{groupDisplayName(payload, entry.upstreamModel || entry.model || "") ?? (entry.upstreamModel || entry.model || "—")}</strong>
                  <small>{[maskAccountName(entry.relayName ?? ""), tokens, entry.durationMs ? `${(entry.durationMs / 1000).toFixed(1)}s` : ""].filter(Boolean).join(" · ")}</small>
                </div>
                <span className="tp-log-side">
                  <i className="tp-dot" data-tone={running ? "busy" : ok ? "on" : "error"} />
                  {running ? t("进行中") : when.args.length ? tf(when.text, when.args) : t(when.text)}
                </span>
              </div>
            );
          })}
          {recent.length === 0 ? <div className="tp-empty">{t("还没有请求")}</div> : null}
        </div>
      </Section>
    </>
  );
}

/* —————————————— 实时 —————————————— */

/**
 * 实时请求流：上面三个数（进行中、今日请求、今日 token），中间是竖排的小地图——
 * 上排 Agent、中间 Codex++、下排供应商；每条真实请求一颗光点，发出时往下走到供应商，
 * 回答完再走回来（成功绿、失败红），进行中的连线一直流动。下面是最近的请求。
 */
function FlowTab({ today, payload, onOpenRoute }: { today: UsageSummary | null; payload: GatewayPayload | null; onOpenRoute: (route: TrayRoute) => Promise<void> }) {
  const { entries: visible, loaded } = useRequestFlow(FLOW_REFRESH_MS);
  const columns = flowColumns(visible);
  const runningCount = visible.filter((entry) => flowStatus(entry) === "running").length;
  const maxCount = Math.max(1, ...columns.agents.map((node) => node.count), ...columns.providers.map((node) => node.count));
  const links: HubLink[] = [
    ...columns.agents.map((node) => ({ from: `agent:${node.id}`, to: "hub", tone: "idle" as const, weight: (node.count / maxCount) * 0.4 })),
    ...columns.providers.map((node) => ({ from: "hub", to: `provider:${node.id}`, tone: "idle" as const, weight: (node.count / maxCount) * 0.4 })),
  ];
  const busyKey = visible.filter((entry) => entry.state === "running").map((entry) => `${entry.id}:${entry.relayId}:${entry.phase}:${entry.firstTokenMs}:${entry.estimatedOutputTokens}`).join("|");
  // 连线随真实请求的路由和响应阶段变化。
  // eslint-disable-next-line react-hooks/exhaustive-deps
  const flow = useMemo(() => ({ busy: busyLinks(visible), routes: liveFlowRoutes(visible) }), [busyKey]);
  const glance = usageGlance(today);
  const now = Date.now();
  return (
    <>
      <div className="tp-card tp-stats tp-flow-stats">
        <span className="tp-stat" data-live={runningCount > 0}>
          <strong>{runningCount}</strong>
          <small>{t("进行中")}</small>
        </span>
        <Stat label={t("今日请求")} value={glance ? String(glance.calls) : "—"} />
        <Stat label="Token" value={glance ? formatTokens(glance.inputTokens + glance.outputTokens) : "—"} />
      </div>

      {columns.agents.length ? (
        <div className="tp-card tp-flow-map">
          <HubTopology className="tp-flow-topology" flow={flow} links={links} ports vertical>
            <div className="tp-flow-row">
              {columns.agents.map((node) => (
                <span className="tp-flow-chip" data-live={node.live} data-node={`agent:${node.id}`} key={node.id} title={agentName(node.id)}>
                  <AgentIcon agent={node.id} className="tp-flow-icon" />
                  <span>{agentName(node.id)}</span>
                </span>
              ))}
            </div>
            <div className="tp-flow-row">
              <span className="tp-flow-hub" data-live={runningCount > 0} data-node="hub">
                <img alt="" src={APP_LOGO_URL} />
                <span>Codex++</span>
              </span>
            </div>
            <div className="tp-flow-row">
              {columns.providers.map((node) => (
                <span className="tp-flow-chip" data-live={node.live} data-node={`provider:${node.id}`} data-flow-provider={flowProviderSlot(node.id)} key={node.id} title={node.name}>
                  <i className="flow-provider-mark" aria-hidden="true" />
                  <Avatar name={node.name} size="sm" />
                  <span>{node.name}</span>
                </span>
              ))}
            </div>
          </HubTopology>
        </div>
      ) : null}

      <Section aside={<LinkButton label={t("请求日志")} onClick={() => void onOpenRoute("requestLog")} />} title={t("实时请求")}>
        <div className="tp-card tp-list tp-flow-list">
          {visible.slice(0, FLOW_LIST_LIMIT).map((entry) => <FlowRequestRow entry={entry} payload={payload} key={entry.id} now={now} />)}
          {!loaded ? <div className="tp-empty">{t("读取中…")}</div> : null}
          {loaded && visible.length === 0 ? <div className="tp-empty">{t("还没有经过 Codex++ 的请求。在接入的 Agent 里发一条消息，这里会实时显示。")}</div> : null}
        </div>
      </Section>
    </>
  );
}

/** 一个 Agent：名字 + 当前模型下拉；选模型即接入，选「默认」即断开。 */
function PanelAgentRow({
  onAddDirectProvider,
  agent,
  payload,
  onRun,
}: {
  onAddDirectProvider: () => void;
  agent: GatewayAgentView;
  payload: GatewayPayload | null;
  onRun: (command: string, args: Record<string, unknown>) => Promise<boolean>;
}) {
  const [open, setOpen] = useState(false);
  const [disconnectTarget, setDisconnectTarget] = useState<PickerItem | "disconnect" | null>(null);
  const [disconnectBusy, setDisconnectBusy] = useState(false);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const runDisconnect = async (command: string, args: Record<string, unknown>) => {
    setDisconnectBusy(true);
    try {
      return await onRun(command, args);
    } finally {
      setDisconnectBusy(false);
    }
  };
  const binding = payload?.gateway.bindings[agent.agent];
  const draft = draftFromBinding(binding);
  const inactive = disabledGroup(payload, draft.model, binding?.defaultModelSelection);
  const selection = binding?.defaultModelSelection;
  const original = modelDisplay(payload, draft.model, draft.poolExclude, selection);
  const selectionProvider = selection && payload?.pool.find((entry) => entry.id === selection.providerId);
  const unavailable = agent.defaultSelectionStatus
    ? agent.defaultSelectionStatus === "fallback"
    : original.issue === "unavailable"
      && (!selectionProvider || !providerEnabled(selectionProvider) || draft.poolExclude.includes(selectionProvider.id) || selection?.providerRemoved);
  const effectiveModel = agent.enabled ? agent.defaultModel : draft.model;
  const effectiveSelection = unavailable ? null : selection;
  const baseDisplay = agent.enabled && !effectiveModel
    ? { title: "", sub: "", group: false }
    : agent.enabled && agent.defaultModelDiffers && agent.defaultSelectionStatus !== "invalid" && !effectiveModel.startsWith("group/")
      ? { title: effectiveModel, sub: "", group: false }
    : modelDisplay(payload, effectiveModel, draft.poolExclude, effectiveSelection);
  const display = agent.enabled && agent.defaultSelectionStatus === "invalid"
    ? { ...baseDisplay, issue: "invalid" as const }
    : agent.enabled && agent.defaultSelectionStatus === "available"
      ? { ...baseDisplay, issue: undefined }
      : baseDisplay;
  const inactiveHint = inactive && agent.enabled
    ? tf("原模型组「{0}」已停用，本地服务默认回退为 {1}", [inactive.name, display.title || t("未设置")])
    : unavailable && agent.enabled
      ? tf("原默认模型「{0}」不可用，本地服务默认回退为 {1}", [original.title, display.title || t("未设置")])
    : undefined;
  // 没接入、用着自带的某个模型（直连）：按钮上显示它。
  const own = agent.enabled ? null : ownCurrent(agent);
  const head = (
    <button
      className="gw-mp-action"
      data-active={!agent.enabled && !own}
      onClick={() => {
        setOpen(false);
        if (agent.enabled || agent.requiresDisconnectPreview) setDisconnectTarget("disconnect");
      }}
      title={tf("{0} 自带的默认值", [agent.name])}
      type="button"
    >
      <AgentIcon agent={agent.agent} className="gw-popover-agent" />
      {t("用默认（不经 Codex++）")}
      {!agent.enabled && !own ? <Check className="h-3.5 w-3.5" /> : null}
    </button>
  );
  return (
    <div className="tp-agent">
      <AgentIcon agent={agent.agent} className="gw-agent-icon" />
      <strong>{agent.name}</strong>
      <button aria-expanded={open} className="gw-picker-button tp-agent-picker" onClick={() => setOpen(!open)} ref={buttonRef} title={inactiveHint} type="button">
        {!agent.enabled ? <AgentIcon agent={agent.agent} className="gw-picker-agent" /> : <ModelViewGlyph view={display} />}
        <span>{agent.enabled ? display.title || t("未设置") : own ?? t("默认")}</span>
        {agent.enabled ? <AutoTag view={display} /> : null}
        {inactiveHint ? <AlertTriangle aria-label={inactiveHint} className="h-3.5 w-3.5" role="img" /> : null}
        <ChevronDown className="h-3.5 w-3.5" />
      </button>
      <Floating anchorRef={buttonRef} className="gw-model-popover" minHeight={180} onClose={() => setOpen(false)} open={open} width={340}>
        <ModelList
          exclude={draft.poolExclude}
          head={head}
          onPick={(item) => {
            setOpen(false);
            void onRun("save_gateway_binding", { agent: agent.agent, binding: bindingFromDraft({ ...draft, model: item.providerModel ?? item.model }, binding, item) });
          }}
          onPickOwn={(item) => {
            setOpen(false);
            if (agent.enabled || agent.requiresDisconnectPreview) setDisconnectTarget(item);
            else void onRun("use_gateway_own_model", { agent: agent.agent, model: item.model });
          }}
          own={visibleOwnModels(agent, payload)}
          ownAgent={agent.name}
          payload={payload}
          pinProvider
          selectedModel={agent.enabled && (!agent.defaultModelDiffers || effectiveModel.startsWith("group/")) ? effectiveModel : ""}
          selectedModelSelection={effectiveSelection}
        />
      </Floating>
      {disconnectTarget ? (
        <AgentDisconnectDialog
          onAddDirectProvider={onAddDirectProvider}
          agent={agent}
          busy={disconnectBusy}
          onApply={(previewToken) => disconnectTarget === "disconnect"
            ? runDisconnect("disable_gateway_binding", { agent: agent.agent, previewToken })
            : runDisconnect("use_gateway_own_model", { agent: agent.agent, model: disconnectTarget.model, previewToken })}
          onFullSwitch={(previewToken) => runDisconnect("disable_gateway_binding_full_switch", { agent: agent.agent, previewToken })}
          onClose={() => setDisconnectTarget(null)}
          ownModel={disconnectTarget === "disconnect" ? null : disconnectTarget}
        />
      ) : null}
    </div>
  );
}
