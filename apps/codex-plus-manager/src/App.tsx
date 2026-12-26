import { invoke } from "@tauri-apps/api/core";
import { emit, listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { Languages, Moon, Rocket, Sun, AppWindow } from "lucide-react";
import { loadCachedAds, saveCachedAds } from "./ads-cache";
import { setSponsorAds } from "./sponsor-store";
import { keepUserScriptRuntime, managerExtensionPages, managerPageOverrideConflicts, managerPageOverrides, type ManagerExtensionPage } from "./extension-manager-pages";
import { Suspense, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore, type SetStateAction } from "react";
import { Button } from "@/components/ui/button";
import { rebaseSettingsEdits, rebaseSettingsReceipt } from "./settings-rebase";
import { contextEntriesByKind } from "./context-config-text";
import { TRAY_LANGUAGE_EVENT, type TrayRequest, type TrayResult } from "./tray-panel-model";
import { AppDialogHost, appConfirm } from "./app-dialog";
import { GatewayNavContext, getGatewayState, publishGatewayPayload, subscribeGatewayState } from "./gateway-store";
import { CommandPalette, type PaletteCommand } from "./CommandPalette";
import { agentModels, bindingFromDraft, connectedAgents, draftFromBinding, maskAccountName, payloadForAgent, validateDraft, type GatewayPayload, type GatewayResult, type UsageRange } from "./gateway-model";
import type { NativeAuthResult } from "./native-auth-model";
import { ChatGptHistory } from "./ChatGptHistory";
import { chatHistoryScope, switchChatHistoryScope } from "./chatgpt-history";
import { SessionAgentTabs, type SessionTab } from "./SessionAgentTabs";
import { UsageTabs, onOpenRequestLog, type RequestLogFocus } from "./UsageTabs";
import { LocalServiceTabs } from "./LocalServiceTabs";
import { agentTabGroups, pageVisibleForTool } from "./page-groups";
import { isWindowVisible, subscribeWindowVisibility } from "./window-visibility";
import { useStableCallbacks } from "./use-stable-callbacks";
import { isRouteAlias, resolveRouteAlias } from "./route-aliases";
import { CodexLaunchButton, type CodexLaunchState } from "./CodexLaunchButton";
import { OnboardingSetup } from "./OnboardingSetup";
import { hasCodexEnhancements } from "./onboarding-setup-model";
import { markSetupSeen, resolveSetupAutoOpen, saveSetupState, setupAutoOpenPossible, setupCardNeeded } from "./onboarding-setup-store";
import { AgentConfigDialog, OpenAgentConfig, type ConfigTarget } from "./AgentConfigEditor";
import { AgentDisconnectDialog } from "./AgentDisconnectDialog";
import { TOUR_STORAGE_KEY, TOUR_VERSION } from "./onboarding-model";
import "./ToolPages.css";
import { BACKEND_SETTINGS_CHANGED_EVENT } from "./settings-events";
import { McpPage } from "./ManagementPages";
import { useSkillInstallers } from "./SkillInstaller";
import { managerNavigationDestination, type ManagerNavigationIntent } from "./enhancement-navigation";
import { classifyCodexExitNotice } from "./launch-status";
import { subscribeLanguage, getLanguage, t, tf, setLanguage } from "@/i18n";
import { configureRelayProfileEditing, createRelayProfile, syncLegacyRelayFields } from "./relay-profile-editing";
import { toggledThemePreference } from "./theme-mode";
import type {
  Actions,
  AdsResult,
  BackendSettings,
  ClaudeLocalStatus,
  CommandResult,
  DiagnosticsResult,
  EnvConflictsResult,
  LiveConflictResolution,
  LogsResult,
  NoticeAction,
  NoticeState,
  OverviewResult,
  ProviderSyncPayload,
  RelayEnvironmentResult,
  RelayFilesResult,
  SettingsResult,
  Status,
  ToolEntry,
  WatcherResult,
} from "./app-types";
import {
  CODEX_GATEWAY_RELAY_ID,
  claudeLocalMemo,
  contextSelectionForAllEntries,
  defaultSettings,
  enhancementPlatform,
  isSuccessStatus,
  normalizeSettings,
  SettingsAutoSave,
  stringifyError,
} from "./app-shared";
import {
  agentEntryRoute,
  agentHomeRoute,
  agentRoutes,
  customizeRoutes,
  expandSidebarTools,
  gatewayNavigationRoutes,
  gatewayRouteByTab,
  gatewayTabByRoute,
  globalNavigationRoutes,
  hiddenSidebarTools,
  isKnownRoute,
  lastAgentRoute,
  managementNavigationRoutes,
  navAliasRoute,
  navigationSections,
  type Route,
  routes,
  routeSubtitle,
  type RouteTarget,
  routeTitle,
  routeTool,
  safeReturnRoute,
  settingsModeRoutes,
  isLocalServiceRoute,
  type ToolId,
  visibleActiveTool,
} from "./routes";
import { filterVisibleSessionAgents, filterVisibleSidebarTools, normalizeHiddenSidebarAgents, resolveVisibleSessionTab } from "./sidebar-agents";
import { registerManagementAgents, type ManagementAgent } from "./agent-columns";
import { HomeScreen } from "./HomeScreen";
import { ResourceImportDialog } from "./ResourceImportDialog";
import {
  DreamSkinCommunityLinkDialog,
  LiveConflictDialog,
  NoticeDialog,
  PendingProviderImportDialog,
  SessionIndexCleanupDialog,
  UpdateDialog,
} from "./AppDialogs";
import { LegacyRelayGatewayHint, ProxySettingsScreen, RelayScreen } from "./RelayScreen";
import { activeSettingsEntry, AppSidebar, CustomizeTabs, settingsNavEntries } from "./AppSidebar";
import { lazyNamed, PageFallback, preloadLazyPages } from "./lazy-page";
import { PageErrorBoundary } from "./page-error-boundary";
import { useLaunch } from "./use-launch";
import { useMultiLaunch } from "./use-multi-launch";
import { useSessionManagement } from "./use-session-management";
import { useSessionSync } from "./use-session-sync";
import { useExtensionActions } from "./use-extension-actions";
import { useProviderImports } from "./use-provider-imports";
import { useUpdates } from "./use-updates";
import { useSettingsActions } from "./use-settings-actions";
import { useAutoTakeover } from "./use-auto-takeover";
import { useWeixin } from "./use-weixin";
import { useRelayActions } from "./use-relay-actions";
import { useContextEntries } from "./use-context-entries";
import { useWindowTheme } from "./use-window-theme";
import { type ToolsResult, type RemoveEnvConflictsResult, type InstallResult, type StartupResult, MANAGER_NAVIGATION_EVENT, PENDING_IMPORT_CHANGED_EVENT, FOCUS_REFRESH_MIN_INTERVAL_MS, codexRunningPollMs, sameClaudeRunState, settingsSectionsFor, contextEntriesWithLiveEntries, serializedBackendSettings, initialPreviewRoute, loadInitialRoute, initialSettingsFocus } from "./app-support";

// 首页和侧栏随主界面加载，会话、网关等页面按需加载。
const GatewayPage = lazyNamed(() => import("./GatewayPage"), "GatewayPage");
const ProjectSessionPage = lazyNamed(() => import("./ProjectSessionPage"), "ProjectSessionPage");
const SessionsView = lazyNamed(() => import("./AgentSessions"), "SessionsView");
const ClaudeProviders = lazyNamed(() => import("./ClaudeProviders"), "ClaudeProviders");
const HubOverview = lazyNamed(() => import("./HubOverview"), "HubOverview");
const SkillsPage = lazyNamed(() => import("./SkillsPage"), "SkillsPage");
const PromptsPage = lazyNamed(() => import("./PromptsPage"), "PromptsPage");
const ComputerUsePage = lazyNamed(() => import("./ComputerUsePage"), "ComputerUsePage");
const AgentCollaborationPage = lazyNamed(() => import("./AgentCollaborationPage"), "AgentCollaborationPage");
const PluginMarketScreen = lazyNamed(() => import("./PluginMarketScreen"), "PluginMarketScreen");
const RemoteControlPage = lazyNamed(() => import("./RemoteControlPage"), "RemoteControlPage");
const ClaudeLocalizationScreen = lazyNamed(() => import("./ClaudeDesktopPage"), "ClaudeLocalizationScreen");
const WeixinConnectScreen = lazyNamed(() => import("./WeixinPage"), "WeixinConnectScreen");
const UserScriptsScreen = lazyNamed(() => import("./ExtensionsPage"), "UserScriptsScreen");
const ExtensionPublishDialog = lazyNamed(() => import("./ExtensionPublishDialog"), "ExtensionPublishDialog");
const EnhanceScreen = lazyNamed(() => import("./ExtensionsPage"), "EnhanceScreen");
const ExtensionManagerPanel = lazyNamed(() => import("./ExtensionManagerPanel"), "ExtensionManagerPanel");
const GlobalSettingsScreen = lazyNamed(() => import("./SettingsScreens"), "GlobalSettingsScreen");
const AboutScreen = lazyNamed(() => import("./SettingsScreens"), "AboutScreen");
const AppSettingsFocus = lazyNamed(() => import("./SettingsScreens"), "AppSettingsFocus");
const MaintenanceScreen = lazyNamed(() => import("./SettingsScreens"), "MaintenanceScreen");
const AgentSettingsScreen = lazyNamed(() => import("./SettingsScreens"), "AgentSettingsScreen");
const SharedServiceSettings = lazyNamed(() => import("./SettingsScreens"), "SharedServiceSettings");
const WebSearchSettingsPanel = lazyNamed(() => import("./SettingsScreens"), "WebSearchSettingsPanel");
const RequestRetrySettings = lazyNamed(() => import("./SettingsScreens"), "RequestRetrySettings");
const AgentCachePanel = lazyNamed(() => import("./agent-cache"), "AgentCachePanel");
const OnboardingTour = lazyNamed(() => import("./OnboardingTour"), "OnboardingTour");
const RequestLogScreen = lazyNamed(() => import("./RequestLogScreen"), "RequestLogScreen");
const CodexMultiLaunchScreen = lazyNamed(() => import("./MultiLaunchScreen"), "CodexMultiLaunchScreen");
const RelayCommonConfigScreen = lazyNamed(() => import("./RelayEditor"), "RelayCommonConfigScreen");
const SessionRepairPanel = lazyNamed(() => import("./SessionRepairPanel"), "SessionRepairPanel");
const CommunityInstallDialog = lazyNamed(() => import("./CommunityExtensionsPanel"), "InstallDialog");

export function App() {
  const [configTarget, setConfigTarget] = useState<ConfigTarget | null>(null);
  const language = useSyncExternalStore(subscribeLanguage, getLanguage, getLanguage);
  const [route, setRouteState] = useState<Route>(() => loadInitialRoute());
  // 首页「今日」带来的时间段只对这次打开有效，侧栏仍使用上次手选的时间段。
  const [initialUsageRange, setInitialUsageRange] = useState<UsageRange>();
  // 启动后空闲时把按需加载的页面代码预先读进来：第一次切到这些页面也不用等（见 lazy-page.tsx）。
  useEffect(() => preloadLazyPages(), []);
  // 轮询、事件回调里读当前页用（闭包里的 route 可能是旧的）。
  const routeRef = useRef(route);
  routeRef.current = route;
  /** 合并后的「设置」页里要滚到的分组（原来跳「关于」的地方滚到版本与更新、日志）。 */
  const [settingsFocus, setSettingsFocus] = useState<string | { label: string } | null>(() => initialSettingsFocus());
  /** 设置模式里整体设置页当前显示的卡片（一个分类一页）；深链到某张卡片时换到它所在的分类。 */
  const [settingsSections, setSettingsSections] = useState<string[]>(() => settingsSectionsFor(initialSettingsFocus() ?? "app-settings-general"));
  /** 从旧的「旧版代理设置」入口进来：「连接与供应商」页直接展开「高级」。 */
  const [relayAdvancedOpen, setRelayAdvancedOpen] = useState(() => initialPreviewRoute() === "relayEnvironment");
  const [relayCommonOpen, setRelayCommonOpen] = useState(false);
  /** 侧栏、命令面板或深链切页前，先确认是否丢弃当前页的草稿。 */
  const dirtyPage = useRef<"relayCommon" | "prompts" | "savingPrompt" | null>(null);
  const onPromptDirtyChange = useCallback((dirty: boolean, saving: boolean) => {
    dirtyPage.current = saving ? "savingPrompt" : dirty ? "prompts" : null;
  }, []);
  const confirmDiscard = useCallback(() => {
    if (dirtyPage.current === "savingPrompt") return false;
    return appConfirm(t("有未保存的修改，确定放弃吗？"), { title: t("放弃修改"), confirmText: t("放弃"), danger: true });
  }, []);
  const navigationSequence = useRef(0);
  const latestToolSwitch = useRef(0);
  const setRoute = useCallback(async (next: Route, navigation = ++navigationSequence.current) => {
    if (next === dirtyPage.current) return false;
    if (dirtyPage.current && !(await confirmDiscard())) return false;
    if (navigation !== navigationSequence.current) return false;
    dirtyPage.current = null;
    setRelayCommonOpen(false);
    if (next !== "gatewayUsage") setInitialUsageRange(undefined);
    setRouteState(next);
    return true;
  }, [confirmDiscard]);
  /** 进设置模式前停的页面：侧栏「返回」回到这里。 */
  const lastMainRoute = useRef<Route>("home");
  const [notice, setNotice] = useState<NoticeState | null>(null);
  const [liveConflictDialog, setLiveConflictDialog] = useState<{
    profileName: string;
    resolve: (choice: LiveConflictResolution | null) => void;
  } | null>(null);
  const [overview, setOverview] = useState<OverviewResult | null>(null);
  const [settings, setSettingsWithRuntime] = useState<SettingsResult | null>(null);
  const historyScope = chatHistoryScope(settings?.settings);
  useLayoutEffect(() => switchChatHistoryScope(historyScope), [historyScope]);
  // 只有 refresh_user_script_inventory / reload_user_scripts 的返回值问过 Codex 页面、带各拓展的运行状态，
  // 它们用 setSettingsWithRuntime 整份替换。其余命令（保存设置、切「下次启动跳过拓展」、保存拓展配置、
  // 外部改设置后重新读取……）返回的 user_scripts 只扫了磁盘，启用的拓展一律是兜底的 not_loaded：
  // 直接替换会把本地列表里的「已加载」全冲成「未加载」，所以默认的 setSettings 沿用上一份清单的运行状态。
  const setSettings = useCallback((next: SetStateAction<SettingsResult | null>) => {
    setSettingsWithRuntime((current) => {
      const value = typeof next === "function" ? next(current) : next;
      if (!value || !current || value.user_scripts === current.user_scripts) return value;
      const userScripts = keepUserScriptRuntime(current.user_scripts, value.user_scripts);
      return userScripts === value.user_scripts ? value : { ...value, user_scripts: userScripts };
    });
  }, []);
  const [legacyDisconnectOpen, setLegacyDisconnectOpen] = useState(false);
  const [disconnectBusy, setDisconnectBusy] = useState(false);
  /** 断开本地服务成功后要切到的直连供应商：经本地服务时在列表里点了某个直连供应商的「使用」。 */
  const legacyDisconnectThen = useRef<string | null>(null);
  const [imageSettingsRequested, setImageSettingsRequested] = useState(false);
  const [addDirectProviderRequested, setAddDirectProviderRequested] = useState(false);
  /** 从 Claude「供应商」点「在 Codex 里编辑」跳过来时，打开对应的直连供应商编辑页。 */
  const [editCodexRelayId, setEditCodexRelayId] = useState<string | null>(null);
  // 外部改设置时要拿「上次读到的设置」与当前编辑比对，监听回调里读这个 ref 拿最新值。
  const settingsRef = useRef<SettingsResult | null>(null);
  settingsRef.current = settings;
  const [relayFiles, setRelayFiles] = useState<RelayFilesResult | null>(null);
  const [envConflicts, setEnvConflicts] = useState<EnvConflictsResult | null>(null);
  const [relayEnvironment, setRelayEnvironment] = useState<RelayEnvironmentResult | null>(null);
  const [logs, setLogs] = useState<LogsResult | null>(null);
  const [diagnostics, setDiagnostics] = useState<DiagnosticsResult | null>(null);
  const [watcher, setWatcher] = useState<WatcherResult | null>(null);
  const [paletteOpen, setPaletteOpen] = useState(false);
  /** 正在看的拓展页面（route === "extension" 时）。 */
  const [extensionPageKey, setExtensionPageKey] = useState<string | null>(null);
  /** 被拓展顶替、但用户点了「查看内置页面」的路由。 */
  const [builtinPagesShown, setBuiltinPagesShown] = useState<Set<string>>(() => new Set());
  const [tourOpen, setTourOpen] = useState(false);
  // 启动引导：setupOpen 表示还没做完也没关掉（侧栏有进度卡），wizardOpen 表示两步向导正开着。
  const [setupOpen, setSetupOpen] = useState(setupCardNeeded);
  const [wizardOpen, setWizardOpen] = useState(false);
  // 从设置里「重新打开引导」时换一个 key，让向导从第一步重新开始。
  const [setupRun, setSetupRun] = useState(0);
  // 侧栏底部给进度卡留的位置（设置模式的侧栏没有）。
  const [setupSlot, setSetupSlot] = useState<HTMLDivElement | null>(null);
  // 向导只在它从没出现过时自动打开，而且等设置文件读回来再决定（#2902 / #2936）：页面本地存储会丢，
  // 设置文件里可能记着它出现过。判定期间进度卡也先不出，免得它先闪一下再被向导盖住。
  // 由启动流程在设置读回来后判定一次（见下方启动 effect）。
  const [setupChecking, setSetupChecking] = useState(setupAutoOpenPossible);
  const closeSetup = (completed: boolean) => {
    saveSetupState(completed ? "completed" : "dismissed");
    setSetupOpen(false);
    setWizardOpen(false);
  };
  const closeTour = useCallback(() => {
    // 看完或跳过都记下来，下次不再自动弹出；设置页里可以重新打开。
    try { window.localStorage.setItem(TOUR_STORAGE_KEY, String(TOUR_VERSION)); } catch { /* 存不了就只影响本次 */ }
    setTourOpen(false);
  }, []);
  // 会话页默认看 Codex 的完整会话管理（删除、归档、移动、撤销都在这里）。
  const [sessionTab, setSessionTab] = useState<SessionTab>("codex");
  const [recoveryRefreshRequest, setRecoveryRefreshRequest] = useState(0);
  /** 请求日志打开时的 Agent 过滤（从别的页面带着 Agent 跳过去时设置，用一次就清掉）。 */
  const [requestLogAgentFilter, setRequestLogAgentFilter] = useState<"all" | "codex" | "claude" | "grok">("all");
  const [requestLogFocus, setRequestLogFocus] = useState<RequestLogFocus>({});
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.isComposing || event.keyCode === 229) return;
      if ((event.metaKey || event.ctrlKey) && !event.shiftKey && !event.altKey && event.key.toLowerCase() === "k") {
        event.preventDefault();
        if (wizardOpen || tourOpen) return;
        setPaletteOpen((open) => !open);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [wizardOpen, tourOpen]);
  useEffect(() => {
    if (wizardOpen || tourOpen) setPaletteOpen(false);
  }, [wizardOpen, tourOpen]);
  const [ads, setAds] = useState<AdsResult | null>(() => loadCachedAds());
  const [publishExtensionId, setPublishExtensionId] = useState("");
  const overviewRequestSequence = useRef(0);
  const settingsRequestSeqRef = useRef(0);
  /** 侧栏 Claude 行的启动键：本地模式状态读一次、动作完成后再读一次（读状态要查进程和钥匙串，不轮询）。 */
  const [claudeLocalRun, setClaudeLocalRun] = useState<CommandResult<ClaudeLocalStatus> | null>(claudeLocalMemo.status);
  const [claudeLocalRunBusy, setClaudeLocalRunBusy] = useState(false);
  const [settingsForm, setSettingsForm] = useState<BackendSettings>({ ...defaultSettings });
  // 左侧 Agent 切换栏的数据源。后端是唯一事实来源，不落 localStorage —— 多窗口
  // 同时开着时才不会各说各话。
  const [toolEntries, setToolEntries] = useState<ToolEntry[]>([]);
  const [activeTool, setActiveTool] = useState<ToolId>("codex");
  useEffect(() => {
    if (!globalNavigationRoutes.includes(route)) lastAgentRoute.set(activeTool, route);
  }, [route, activeTool]);
  const savedSettingsSerialized = useMemo(
    () => (settings ? serializedBackendSettings(settings.settings) : null),
    [settings],
  );
  const settingsDirty = useMemo(
    () => savedSettingsSerialized !== null && serializedBackendSettings(settingsForm) !== savedSettingsSerialized,
    [savedSettingsSerialized, settingsForm],
  );

  /// 保存撞上 settings_revision_conflict（后台 token 刷新等抢先写盘）时自动恢复：
  /// 拉最新设置，把本次提交的编辑 rebase 上去、合并外部轮换的登录 token 后重试一次；
  /// 再次冲突或读取失败返回 null，由调用方按原逻辑抛错、保留草稿。
  const retrySaveSettingsAfterConflict = async <T,>(
    args: Record<string, unknown> | undefined,
    snapshot: BackendSettings | undefined,
  ): Promise<T | null> => {
    // 使用发起请求的那次渲染对应的基线。等待期间更新的 ref 不能拿来判定旧快照改过哪些字段。
    const previous = settings?.settings;
    if (!snapshot || !previous || previous.revision !== snapshot.revision) return null;
    let latest: SettingsResult;
    try {
      latest = await invoke<SettingsResult>("load_settings");
    } catch {
      return null;
    }
    if (!latest || !isSuccessStatus(latest.status)) return null;
    const base = normalizeSettings(previous);
    const fresh = normalizeSettings(latest.settings);
    let profileConflict = false;
    const merged = rebaseSettingsEdits(normalizeSettings(snapshot), base, fresh, () => { profileConflict = true; });
    if (profileConflict) return null;
    try {
      const retried = await invoke<T>("save_settings", {
        ...args,
        settings: merged,
        expectedRevision: merged.revision || "",
      });
      const response = retried as { message?: string };
      if (response?.message?.includes("settings_revision_conflict")) return null;
      return retried;
    } catch {
      return null;
    }
  };

  const call = async <T,>(command: string, args?: Record<string, unknown>): Promise<T> => {
    const snapshot = args?.settings as BackendSettings | undefined;
    const writesSettings = [
      "save_settings", "save_imported_settings", "set_active_tool", "skip_update_version", "set_user_scripts_enabled",
    ].includes(command);
    const writeSeq = writesSettings ? ++settingsRequestSeqRef.current : null;
    let result: T = await invoke<T>(command, command === "save_settings"
      ? { ...args, expectedRevision: args?.expectedRevision ?? snapshot?.revision ?? "" }
      : args);
    const response = result as { message?: string };
    if (command === "save_settings" && response?.message?.includes("settings_revision_conflict")) {
      // 显式指定版本的模板保存需要调用方重新核对原文。
      if (args?.expectedRevision !== undefined) return result;
      const recovered = await retrySaveSettingsAfterConflict<T>(args, snapshot);
      if (recovered === null) throw new Error(response.message);
      result = recovered;
    }
    if (writeSeq === null || writeSeq === settingsRequestSeqRef.current) return result;
    const written = result as SettingsResult;
    if (!written?.settings || !isSuccessStatus(written.status)) return result;
    // 保存期间另有读写，IPC 回执先后不代表落盘先后。让重叠的旧读取失效，
    // 重新取完整快照，防止迟到的回执把已轮换的登录和版本回退。
    settingsRequestSeqRef.current += 1;
    let observed: number;
    let latest: SettingsResult;
    do {
      observed = settingsRequestSeqRef.current;
      latest = await invoke<SettingsResult>("load_settings");
      if (!isSuccessStatus(latest.status)) throw new Error(latest.message);
    } while (observed !== settingsRequestSeqRef.current);
    return { ...latest, message: written.message, status: written.status } as T;
  };

  const logDiagnostic = (event: string, detail: Record<string, unknown> = {}) => {
    void invoke("write_diagnostic_event", { event, detail }).catch(() => {});
  };

  // 把管理器的语言选择（zh / zh-TW / en）静默同步进 settings.json，供 Codex 注入页实时跟随。
  const syncedUiLanguageRef = useRef<string | null>(null);
  useEffect(() => {
    if (!settings?.settings) return;
    const saved = settings.settings.uiLanguage || "";
    if (saved === language || syncedUiLanguageRef.current === `${settings.settings.revision || ""}:${language}`) return;
    syncedUiLanguageRef.current = `${settings.settings.revision || ""}:${language}`;
    void call<SettingsResult>("save_settings", {
      settings: { ...settings.settings, uiLanguage: language },
    }).then((result) => {
      if (!result?.settings || !isSuccessStatus(result.status)) return;
      const fresh = normalizeSettings(result.settings);
      const previous = normalizeSettings(settings.settings);
      const observed = settingsRef.current?.settings;
      setSettings(result);
      setSettingsForm((prev) => ({
        ...rebaseSettingsReceipt(normalizeSettings(prev), previous, fresh, observed && normalizeSettings(observed)),
        uiLanguage: fresh.uiLanguage,
      }));
    }).catch(() => {});
  }, [language, settings?.settings?.uiLanguage, settings?.settings?.revision]);

  const run = async <T,>(task: () => Promise<T>): Promise<T | null> => {
    try {
      return await task();
    } catch (error) {
      showNotice(t("调用失败"), stringifyError(error), "failed");
      return null;
    }
  };

  const refreshTools = async (silent = true) => {
    const result = await run(() => call<ToolsResult>("list_tools"));
    if (result) {
      setToolEntries(expandSidebarTools((result.tools ?? []).filter((tool) => !hiddenSidebarTools.has(tool.id))));
      setActiveTool(visibleActiveTool(result.activeTool));
      if (!silent) showResultNotice(t("工具列表"), result, { silentSuccess: true });
    }
    return result;
  };

  /// 切换侧栏聚焦的工具。纯 UI 状态：写回 settings.json 的 `activeTool`，
  /// 不触发任何供应商配置写入 —— 切工具 ≠ 切供应商。
  /// 传了 `destination` 就在切换成功后直接落到那一页（侧栏点 Agent 或它的子页面时用）。
  const switchTool = async (toolId: ToolId, destination?: Route) => {
    const navigation = ++navigationSequence.current;
    if (toolId === activeTool) {
      if (destination) await navigate(destination, { fromSwitch: true });
      // 通用页面占据整个右侧，点击当前 Agent 也要能回到它的工作区。
      else if (globalNavigationRoutes.includes(route)) await navigate(agentEntryRoute(toolId), { fromSwitch: true });
      return;
    }
    const target = toolEntries.find((tool) => tool.id === toolId);
    if (target && !target.switchable) {
      showNotice(t("该工具暂不可切换"), tf("{0} 的供应商配置还没接入，切过去只会显示空列表。", [target.name]), "failed");
      return;
    }
    // ⌘K 可从编辑器跨 Agent 跳转。在写入 activeTool 前确认，写入失败仍保留原页草稿。
    const draft = dirtyPage.current;
    if (draft && !(await confirmDiscard())) return;
    if (navigation !== navigationSequence.current) return;
    latestToolSwitch.current = navigation;
    const previousTool = activeTool;
    const previousRoute = route;
    setActiveTool(toolId);
    const next = { ...settingsForm, activeTool: toolId };
    setSettingsForm(next);
    // 供应商页是跟着工具走的，切工具后如果当前页不属于新工具就跳到它自己的页。
    // 设置页也只属于 Codex，同样按这条规则跳走。
    const currentRoute = routes.find((candidate) => candidate.id === route);
    if (!pageVisibleForTool(currentRoute, toolId)) {
      dirtyPage.current = null;
      void setRoute(agentHomeRoute[toolId] ?? "relay", navigation);
    }
    const result = await run(() => call<SettingsResult>("set_active_tool", { toolId }));
    if (latestToolSwitch.current !== navigation) return;
    if (result && isSuccessStatus(result.status)) {
      // 后端只写 activeTool。已确认放弃的页面草稿丢弃，其余等待自动保存的偏好要保留。
      const before = draft || !settings ? next : { ...settings.settings, activeTool: toolId };
      acceptSavedSettings(result, before);
      setActiveTool(toolId);
      // 等待写入时可能已进入别的页面。保留工具选择，但不能再跳走或丢弃新页草稿。
      if (navigation !== navigationSequence.current) return;
      // 先保存 Agent 选择，再离开通用页；失败时保留原页面与布局。
      if (draft && draft === dirtyPage.current) dirtyPage.current = null;
      if (destination) await navigate(destination, { fromSwitch: true });
      else if (globalNavigationRoutes.includes(route)) await navigate(agentEntryRoute(toolId), { fromSwitch: true });
    } else {
      // 写盘失败就同时回滚侧栏与右侧路由，并提示失败原因，避免左右状态不一致（#3930）。
      setActiveTool(previousTool);
      if (navigation === navigationSequence.current) void setRoute(previousRoute, navigation);
      setSettingsForm((current) => current.activeTool === toolId ? { ...current, activeTool: previousTool } : current);
      if (result) showResultNotice(t("工具列表"), result, { silentSuccess: true });
      void refreshSettings(true);
    }
  };

  const refreshOverview = async (silent = false) => {
    const requestSequence = ++overviewRequestSequence.current;
    const result = await run(() => call<OverviewResult>("load_overview"));
    if (result && requestSequence === overviewRequestSequence.current) {
      if (!silent) showResultNotice(t("概览已检查"), result, { silentSuccess: true });
      // 后台读取失败也会带一份空概览，不能让它清掉上次已确认的运行状态。
      if (result.status !== "ok") return null;
      // 崩溃检测：进程从运行状态变为停止/失败时区分自动更新交接、用户停止与真正崩溃（#3823）。
      const prev = prevLaunchStatusRef.current;
      const current = result.latest_launch?.status;
      // 用户在侧栏点了「停止」不算意外停止。
      const stoppedByUser = result.latest_launch?.phase === "user_stopped";
      const exitNotice = classifyCodexExitNotice(
        prev,
        result.latest_launch,
        result.runtime_health,
        handledTerminalLaunchRef.current,
      );
      handledTerminalLaunchRef.current = exitNotice.nextHandledTerminalKey;
      if (!stoppedByUser && exitNotice.kind === "unexpected_stop" && current) {
        showNotice(t("Codex 意外停止"), tf("进程状态：{0}。是否要重新启动？", [current]), "failed");
      } else if (!stoppedByUser && exitNotice.kind === "updated_handover") {
        showNotice(
          t("Codex 已更新"),
          t("检测到 Codex 已更新并切换到新进程，请重启 Codex 以恢复 Codex++ 增强接入。"),
          "accepted",
        );
      }
      prevLaunchStatusRef.current = current ?? null;
      setOverview(result);
      return result;
    }
    return null;
  };

  // 后端独立写入的开关以新值为准；其他字段按上次加载的完整基线保留本地改动。
  // 云同步拉取等全量覆盖场景通过 detail.replace = true 通知主界面整份重置表单，避免 500ms 后自动保存把云端配置回滚。
  useEffect(() => {
    const sync = async (replace = false) => {
      const requestSeq = ++settingsRequestSeqRef.current;
      const result = await run(() => call<SettingsResult>("load_settings"));
      if (!result || !isSuccessStatus(result.status) || requestSeq !== settingsRequestSeqRef.current) return;
      const previous = settingsRef.current?.settings;
      const fresh = normalizeSettings(result.settings) as BackendSettings & Record<string, unknown>;
      setSettings(result);
      if (replace) {
        setSettingsForm(fresh);
        setActiveTool(visibleActiveTool(fresh.activeTool));
        return;
      }
      setSettingsForm((current) => {
        const merged: Record<string, unknown> = previous
          ? { ...rebaseSettingsEdits(normalizeSettings(current), normalizeSettings(previous), fresh) }
          : { ...fresh };
        for (const key of [
          "computerUseMode", "computerUseApproval", "computerUsePip",
          "claudeAppVoiceInput", "claudeAppLocalization", "claudeAppExtensions", "claudeAppComputerUse", "claudeAppBashTimeout", "claudeDesktopLocal",
          // Claude 自动接管的开关也是后端单独写的（set_claude_auto_takeover）。
          "claudeAppAutoTakeover",
          // 「启动引导出现过」的记号也要带上：表单留着旧值，下一次整份保存会把刚记下的写回去。
          "managerAgentFocus",
          "nativeAuthSelection",
        ]) merged[key] = fresh[key];
        return merged as BackendSettings;
      });
    };
    const handler = (event?: Event) => {
      const detail = (event as CustomEvent<{ replace?: boolean }> | undefined)?.detail;
      void sync(detail?.replace === true);
    };
    window.addEventListener(BACKEND_SETTINGS_CHANGED_EVENT, handler);
    return () => window.removeEventListener(BACKEND_SETTINGS_CHANGED_EVENT, handler);
    // 只在挂载时注册；run / call 只依赖稳定的 setter。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const refreshSettings = async (silent = false) => {
    const requestSeq = ++settingsRequestSeqRef.current;
    const previous = normalizeSettings(settingsRef.current?.settings ?? settingsForm);
    const result = await run(() => call<SettingsResult>("load_settings"));
    if (result && requestSeq === settingsRequestSeqRef.current) {
      if (!isSuccessStatus(result.status) && settingsRef.current) {
        showResultNotice(t("设置读取失败"), result);
        return null;
      }
      setSettings(result);
      const normalized = normalizeSettings(result.settings);
      // 切页后输入框已经可以编辑，读取期间的本地改动还没到防抖保存时间。
      setSettingsForm(current => rebaseSettingsEdits(normalizeSettings(current), previous, normalized));
      // 侧栏聚焦的工具以后端存的为准，避免刷新后跳回 codex。
      setActiveTool(visibleActiveTool(normalized.activeTool));
      setLaunchForm((current) => ({
        ...current,
        appPath: current.appPath || result.settings.codexAppPath || "",
      }));
      if (!silent) showResultNotice(t("设置已加载"), result, { silentSuccess: true });
      return normalized;
    }
    return null;
  };

  const refreshRelayFiles = async (silent = false) => {
    const result = await run(() => call<RelayFilesResult>("read_relay_files"));
    if (result) {
      setRelayFiles(result);
      if (!silent) showResultNotice(t("配置文件"), result, { silentSuccess: true });
    }
    return result;
  };

  const refreshEnvConflicts = async (silent = false) => {
    const result = await run(() => call<EnvConflictsResult>("check_env_conflicts"));
    if (result) {
      setEnvConflicts(result);
      if (!silent || !isSuccessStatus(result.status)) showResultNotice(t("环境变量检测"), result, { silentSuccess: true });
    }
    return result;
  };

  const refreshRelayEnvironment = async (silent = false) => {
    const result = await run(() => call<RelayEnvironmentResult>("check_relay_environment"));
    if (result) {
      setRelayEnvironment(result);
      if (!silent) showResultNotice(t("中转站环境配置检测"), result, { silentSuccess: true });
    }
    return result;
  };

  const removeEnvConflicts = async (names: string[]) => {
    const uniqueNames = Array.from(new Set(names.map((name) => name.trim()).filter(Boolean)));
    if (!uniqueNames.length) return;
    if (!(await appConfirm(tf("删除这些环境变量？\n\n{0}\n\n删除前会写入备份。", [uniqueNames.join("\n")]), { title: t("删除环境变量"), confirmText: t("删除"), danger: true }))) return;
    const result = await run(() => call<RemoveEnvConflictsResult>("remove_env_conflicts", { request: { names: uniqueNames } }));
    if (result) {
      setEnvConflicts((current) => ({
        status: result.status,
        message: result.message,
        conflicts: result.remaining,
        sshRemoteLoopback: current?.sshRemoteLoopback ?? null,
      }));
      showNotice(t("环境变量清理"), result.message, result.status);
    }
  };

  const refreshLogs = async (silent = false) => {
    const result = await run(() => call<LogsResult>("read_latest_logs", { request: { lines: 240 } }));
    if (result) {
      setLogs(result);
      if (!silent) showResultNotice(t("日志已刷新"), result, { silentSuccess: true });
    }
  };

  const clearLogs = async () => {
    const result = await run(() => call<LogsResult>("clear_logs"));
    if (result) {
      setLogs(result);
      showResultNotice(t("日志清理"), result, { silentSuccess: false });
    }
  };

  const revealDiagnosticLog = async () => {
    const result = await run(() => call<CommandResult<unknown>>("reveal_log_file", { kind: "diagnostic" }));
    if (result) {
      showResultNotice(t("显示诊断日志文件"), result, { silentSuccess: true });
    }
  };

  const diagnosticsRequest = useRef(0);
  const refreshDiagnostics = async (mode: "silent" | "normal" | "windowsCrashes" | "layout" = "normal") => {
    const request = ++diagnosticsRequest.current;
    const result = await run(() => call<DiagnosticsResult>("copy_diagnostics", {
      includeWindowsCrashes: mode === "windowsCrashes",
      includeLayout: mode === "layout",
    }));
    if (result && request === diagnosticsRequest.current) {
      setDiagnostics(result);
      if (mode !== "silent") showResultNotice(t("诊断已生成"), result, { silentSuccess: true });
    }
  };

  const refreshWatcher = async (silent = false) => {
    const result = await run(() => call<WatcherResult>("load_watcher_state"));
    if (result) {
      setWatcher(result);
      if (!silent) showResultNotice(t("Watcher 状态"), result, { silentSuccess: true });
    }
  };

  /** `fromSwitch`：switchTool 切完 Agent 后落页时传；那时闭包里的 activeTool 还是旧的，不能再按它判断归属。 */
  const navigate = async (target: RouteTarget, { fromSwitch = false }: { fromSwitch?: boolean } = {}) => {
    // 旧 id 在这里换成现在的页面：关于 → 设置并滚到版本与更新；旧版代理设置 → 「连接与供应商」并展开「高级」。
    if (target === "about") setSettingsFocus("app-settings-update");
    setRelayAdvancedOpen(target === "relayEnvironment");
    // 旧的「概览」（托盘、拓展深链还可能传进来）去掉了：回到当前 Agent 上次停的页面或落脚页。
    // 旧的「共享供应商」页也去掉了：供应商统一在各 Agent 自己的供应商页管理，旧深链按当前 Agent 导向对应页。
    if (target === "gatewayProviders") {
      if (activeTool === "claude-desktop") {
        if (await setRoute("claudeDesktopProviders")) await loadRouteData("claudeDesktopProviders");
      } else if (activeTool === "claude") {
        if (await setRoute("claudeProviders")) await loadRouteData("claudeProviders");
      } else {
        await switchTool("codex", "relay");
      }
      return;
    }
    const next = target === "overview" ? agentEntryRoute(activeTool) : resolveRouteAlias<Route>(target);
    // 万物皆拓展按 Agent 拆开了：从首页、引导、Codex 插件页跳过去时切到它所属的 Agent，侧栏和页签才对得上。
    const extensionsOwner = next === "userScripts" ? "codex" : next === "claudeExtensions" ? "claude-desktop" : null;
    if (extensionsOwner && !fromSwitch && activeTool !== extensionsOwner) {
      await switchTool(extensionsOwner, next);
      return;
    }
    if (await setRoute(next)) await loadRouteData(next);
  };

  /** 进页面时读它要的数据：互不依赖的一起发出，页面用不到的不读。 */
  const loadRouteData = async (next: Route) => {
    const loads: Promise<unknown>[] = [];
    const needsSettings: Route[] = ["relay", "multiLaunch", "sessions", "context", "weixin", "settings", "agentSettings", "enhance", "userScripts", "claudeExtensions", "pluginMarket", "gateway", "gatewaySettings"];
    if (needsSettings.includes(next)) loads.push(refreshSettings(true));
    // 回到会话页时停在原来那一页。
    const sessionsOffset = localSessionsRef.current?.offset ?? 0;
    switch (next) {
      case "gateway":
      case "gatewaySettings":
      case "settings":
        loads.push(refreshOverview(true));
        break;
      case "relay":
        // 「连接与供应商」页底部的「高级」里有环境检测。
        loads.push(refreshRelayFiles(true), refreshEnvConflicts(true), refreshCcsProviders(true), refreshRelayEnvironment(true));
        break;
      case "multiLaunch":
        loads.push(refreshRelayFiles(true), refreshMultiLaunchInstances(true));
        break;
      case "sessions":
        loads.push(refreshLocalSessions(true, sessionsOffset), refreshProviderSyncTargets(true), refreshSessionIndexRepairReport());
        break;
      case "context":
        loads.push(refreshRelayFiles(true), refreshLiveContextEntries(true));
        break;
      case "pluginMarket":
        // 「本机配置」页签列 config.toml 里的插件条目。
        loads.push(refreshLiveContextEntries(true));
        break;
      case "weixin":
        loads.push(refreshWeixinStatus(true), refreshRecentWeixinSessions());
        break;
      case "userScripts":
      case "claudeExtensions":
        loads.push(refreshScriptMarket(true), refreshUserScriptInventory());
        break;
      case "home":
        loads.push(refreshAds(true));
        break;
      case "agentSettings":
        loads.push(refreshOverview(true), refreshWatcher(true), refreshAutoTakeover(true));
        break;
      default:
        break;
    }
    await Promise.all(loads);
  };
  // 用量统计里点一行：切到「请求」页签并按它（Agent / 供应商 / 模型）筛选。
  const navigateRef = useRef(navigate);
  navigateRef.current = navigate;
  // 切页签会重建整个 screen。键盘切页时把焦点交给新页签，下一次方向键才会继续生效。
  const screenRef = useRef<HTMLElement>(null);
  const focusTab = useRef<Route | null>(null);
  const navigateFromTab = (next: Route) => {
    focusTab.current = next !== route && document.activeElement?.matches('[role="tab"]') ? next : null;
    void navigate(next);
  };
  useLayoutEffect(() => {
    if (focusTab.current === route) {
      screenRef.current?.querySelector<HTMLElement>(':scope > [role="tablist"] [aria-selected="true"]')?.focus({ preventScroll: true });
    }
    focusTab.current = null;
  }, [route]);
  useEffect(() => onOpenRequestLog((focus) => {
    setRequestLogAgentFilter(focus.agent ?? "all");
    setRequestLogFocus(focus);
    void navigateRef.current("requestLog");
  }), []);

  const [focusSearch, setFocusSearch] = useState(false);
  const consumePendingManagerNavigation = async (): Promise<boolean> => {
    try {
      const navigation = await invoke<ManagerNavigationIntent | null>("consume_pending_manager_navigation");
      if (!navigation) return false;
      const destination = managerNavigationDestination(navigation);
      if (destination.publishId) setPublishExtensionId(destination.publishId);
      if (destination.route === "gateway") setFocusSearch(true);
      if (destination.route === "enhance" || destination.route === "pluginMarket" || destination.route === "weixin" || destination.route === "sessions" || destination.route === "multiLaunch") {
        setActiveTool("codex");
      }
      if (destination.route === "sessions") {
        setSessionTab("codex");
        setRecoveryRefreshRequest(current => current + 1);
      }
      // 和侧栏点进去走同一条路：会话页的列表等数据也会读。
      await navigate(destination.route);
      return true;
    } catch (error) {
      logDiagnostic("manager.navigation_failed", { error: stringifyError(error) });
    }
    return false;
  };

  const consumeNavigationRef = useRef(consumePendingManagerNavigation);
  consumeNavigationRef.current = consumePendingManagerNavigation;

  const repairShortcuts = async () => {
    const result = await run(() => call<InstallResult>("repair_shortcuts"));
    if (result) {
      showNotice(t("快捷方式修复"), result.message, result.status);
      await refreshOverview(true);
    }
  };

  const setWatcherEnabled = async (enabled: boolean) => {
    const result = await run(() => call<WatcherResult>("set_watcher_enabled", { enabled }));
    if (result) {
      setWatcher(result);
      showNotice(t("开机打开 Codex++"), result.message, result.status);
    }
  };

  const setWatcherStartMinimized = async (minimized: boolean) => {
    const result = await run(() => call<WatcherResult>("set_watcher_start_minimized", { minimized }));
    if (result) {
      setWatcher(result);
      showNotice(t("开机启动自动最小化"), result.message, result.status);
    }
  };

  const setWatcherStartCodex = async (startCodex: boolean) => {
    const result = await run(() => call<WatcherResult>("set_watcher_start_codex", { startCodex }));
    if (result) {
      setWatcher(result);
      showNotice(t("登录时自动启动 Codex"), result.message, result.status);
    }
  };

  const setWatcherStartCodexOnOpen = async (enabled: boolean) => {
    const result = await run(() => call<WatcherResult>("set_watcher_start_codex_on_open", { enabled }));
    if (result) {
      setWatcher(result);
      showNotice(t("打开 Codex++ 时自动启动 Codex"), result.message, result.status);
    }
  };

  const refreshAds = async (silent = false) => {
    const result = await run(() => call<AdsResult>("load_ads"));
    if (result) {
      if (isSuccessStatus(result.status)) {
        setAds(result);
        setSponsorAds(result);
        saveCachedAds(result);
      }
      if (!silent) showResultNotice(t("推荐内容"), result, { silentSuccess: true });
    }
  };

  const copyText = async (text: string, message: string) => {
    try {
      await navigator.clipboard.writeText(text);
    } catch (error) {
      showNotice(t("复制失败"), stringifyError(error), "failed");
    }
  };

  const openExternalUrl = async (url: string) => {
    const result = await run(() => call<CommandResult<Record<string, unknown>>>("open_external_url", { url }));
    if (result) {
      showResultNotice(t("打开链接"), result, { silentSuccess: true });
    }
  };

  const showNotice = (title: string, message: string, status?: Status, action?: NoticeAction) => {
    setNotice({ title, message: t(message), status, action });
  };

  const exitManagerApp = async () => {
    await call<void>("manager_exit_app");
  };

  const hideManagerToTray = async () => {
    await call<void>("manager_hide_to_tray");
  };

  const showResultNotice = (
    title: string,
    result: Pick<CommandResult<unknown>, "message" | "status">,
    options: { silentSuccess?: boolean } = {},
  ) => {
    if (options.silentSuccess && isSuccessStatus(result.status)) return;
    showNotice(title, result.message, result.status);
  };

  // 正在处理的快捷面板请求数。轻量模式下主窗口可能是为请求在后台重建的，
  // 请求没做完时不能释放窗口，否则结果回不去（#2677）。
  const trayRequestsInFlight = useRef(0);
  // 主窗口仍隐藏时按轻量模式释放（窗口可见、开关关掉时后端不做任何事）。
  const releaseMainWindowWhenHidden = () => {
    if (trayRequestsInFlight.current === 0) void invoke("main_window_release_when_hidden").catch(() => {});
  };

  useEffect(() => {
    // 工具栏只依赖本地配置，不能排在广告等网络请求之后。
    // 切换语言会重载窗口，串行等待会让三个 Agent 图标长时间消失。
    void refreshTools(true);
    // 本地加载互不依赖，一起发出；设置最先发，要不要自动打开启动引导等它读回来再决定。
    const settingsLoad = refreshSettings(true);
    if (setupChecking) {
      // 本地存储说向导没出现过，不等于真没出现过：设置文件里可能留着记号（#2936）。
      void resolveSetupAutoOpen(async () => (await settingsLoad)?.managerAgentFocus).then((autoOpen) => {
        if (autoOpen) {
          // 第一次启动：打开向导，同时记下它出现过，之后只留侧栏的进度卡。
          markSetupSeen();
          setSetupOpen(true);
          setWizardOpen(true);
        }
        setSetupChecking(false);
      });
    }
    // 启动落在首页，首页就是赞助商推荐，所以启动就拉一次；它是网络请求，不挡后面的本地加载。
    void refreshAds(true);
    const localLoads = Promise.all([
      settingsLoad,
      refreshOverview(true),
      refreshEnvConflicts(true),
      refreshProviderSyncTargets(true),
      refreshPendingProviderImport(true),
      refreshPendingDreamSkinCommunity(),
      refreshPendingExtensionInstall(),
      refreshPendingResourceImport(),
    ]);
    void (async () => {
      const startup = await run(() => call<StartupResult>("startup_options"));
      const handledNavigation = await consumePendingManagerNavigation();
      if (!handledNavigation && startup?.showUpdate) {
        setSettingsFocus("app-settings-update");
        setRoute("settings");
        void checkUpdate(false);
      } else {
        void checkUpdate(true);
      }
      await localLoads;
      // 登录启动或为快捷面板请求在后台重建时窗口是隐藏的：启动流程走完后按轻量模式释放（#2677）。
      releaseMainWindowWhenHidden();
    })();
    // 只在挂载时跑一次。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // 主题卡片的「更多操作」是原生 details 弹层：原生不会因为点了别处就收起，
  // 会出现多个菜单同时展开。这里统一做外点收起（details 的开关是 DOM 瞬态，不经 React 状态）。
  useEffect(() => {
    const handlePointerDown = (event: PointerEvent) => {
      const target = event.target;
      if (!(target instanceof Element) || target.closest("[data-popover-menu]")) return;
      document.querySelectorAll<HTMLDetailsElement>("details[data-popover-menu][open]").forEach((node) => {
        node.open = false;
      });
    };
    document.addEventListener("pointerdown", handlePointerDown);
    return () => document.removeEventListener("pointerdown", handlePointerDown);
  }, []);

  useEffect(() => {
    let disposed = false;
    let stopListening: (() => void) | undefined;
    void listen(MANAGER_NAVIGATION_EVENT, () => {
      if (disposed) return;
      void consumeNavigationRef.current();
      // 窗口被唤起或获得焦点：顺带读一次待确认的网页导入 / 一键换肤。
      void refreshPendingProviderImport(true);
      void refreshPendingDreamSkinCommunity();
      void refreshPendingExtensionInstall();
      void refreshPendingResourceImport();
    }).then((unlisten) => {
      if (disposed) {
        unlisten();
      } else {
        stopListening = unlisten;
      }
    });
    return () => {
      disposed = true;
      stopListening?.();
    };
  }, []);

  // 托盘快捷面板发来的请求：打开某页、启动 / 重启 / 停止 Codex。
  // 复用主窗口现有流程（校验、冲突弹窗、等待启动结果），做完给面板回一个结果；
  // 没成功时把主窗口叫出来，失败提示是在主窗口里弹的。
  // 监听只注册一次，处理函数每次渲染更新到 ref 里，读到的总是最新状态。
  const trayRequestHandlerRef = useRef<(request: TrayRequest) => Promise<TrayResult>>(async (request) => ({ id: request.id, ok: false }));
  trayRequestHandlerRef.current = async (request: TrayRequest): Promise<TrayResult> => {
    const revealMainWindow = () => void invoke("tray_panel_action", { action: "open" }).catch(() => {});
    if (request.kind === "navigate") {
      if (request.route === "addDirectProvider") {
        setAddDirectProviderRequested(true);
        await switchTool("codex", "relay");
        return { id: request.id, ok: true };
      }
      if (request.route === "sessions" || request.route === "requestLog") setActiveTool("codex");
      await navigate(request.route);
      return { id: request.id, ok: true };
    }
    const done = request.kind === "launch" ? await launch() : request.kind === "restart" ? await restart() : await stopCodex();
    if (!done) revealMainWindow();
    return { id: request.id, ok: done };
  };

  useEffect(() => {
    if (route !== "sessions") return;
    let disposed = false;
    void call<CommandResult<ProviderSyncPayload>>("load_provider_sync_recovery").then((result) => {
      if (disposed || !result.recoveryJournalPath) return;
      setProviderSyncProgress((current) => current.active ? current : ({ active: false, percent: 0, message: result.message, result }));
    }).catch(() => {});
    return () => { disposed = true; };
  }, [route, recoveryRefreshRequest]);

  useEffect(() => {
    void emit(TRAY_LANGUAGE_EVENT, language).catch(() => {});
    void invoke("update_tray_labels", {
      showLabel: t("显示主窗口"),
      windowsLabel: t("Codex 窗口"),
      quitLabel: t("退出程序"),
      windowTitle: "Codex++",
    }).catch(() => {});
  }, [language]);

  // 网页导入 / 一键换肤链接存下后后端发事件（macOS「打开 URL」）；Windows 由新进程存好后唤起本窗口，
  // 窗口获得焦点时后端发导航事件（见上面的监听），两种情况都在这里读一次，不再定时轮询磁盘。
  useEffect(() => {
    let disposed = false;
    let stopListening: (() => void) | undefined;
    void listen(PENDING_IMPORT_CHANGED_EVENT, () => {
      if (disposed) return;
      void refreshPendingProviderImport(true);
      void refreshPendingDreamSkinCommunity();
      void refreshPendingExtensionInstall();
      void refreshPendingResourceImport();
    }).then((unlisten) => {
      if (disposed) unlisten();
      else stopListening = unlisten;
    });
    return () => {
      disposed = true;
      stopListening?.();
    };
  }, []);

  useEffect(() => {
    // 来回切窗口时每次聚焦都会触发：5 秒内只刷新一次概览。
    let lastRefreshAt = 0;
    const refresh = () => {
      const now = Date.now();
      if (now - lastRefreshAt < FOCUS_REFRESH_MIN_INTERVAL_MS) return;
      lastRefreshAt = now;
      void refreshOverview(true);
    };
    window.addEventListener("focus", refresh);
    return () => window.removeEventListener("focus", refresh);
  }, []);

  // 侧栏保存与热重载可能紧接着完成；只读最后一次，不覆盖管理器里的其它编辑。
  useEffect(() => {
    let timer: number | undefined;
    const listener = listen("codex-plus-user-scripts-changed", () => {
      window.clearTimeout(timer);
      timer = window.setTimeout(() => void refreshUserScriptInventory(true), 80);
    });
    return () => {
      window.clearTimeout(timer);
      void listener.then((unlisten) => unlisten());
    };
  }, []);

  // 网关、注入页和历史会话修复都可能在后台更新设置。按最新版本合并当前草稿。
  const syncExternalSettings = async (reportFailure = false) => {
    const requestSeq = ++settingsRequestSeqRef.current;
    let result: SettingsResult;
    try {
      result = await call<SettingsResult>("load_settings");
    } catch (error) {
      if (reportFailure) throw error;
      return;
    }
    if (requestSeq !== settingsRequestSeqRef.current) return;
    if (!isSuccessStatus(result.status)) {
      if (reportFailure) throw new Error(result.message);
      return;
    }
    const previous = settingsRef.current?.settings;
    const latest = normalizeSettings(result.settings);
    setSettings(result);
    setSettingsForm((current) => (previous
      ? rebaseSettingsEdits(normalizeSettings(current), normalizeSettings(previous), latest)
      : latest));
  };
  useEffect(() => {
    let disposed = false;
    let stopListening: (() => void) | undefined;
    void listen("codex-plus-settings-changed", () => {
      if (!disposed) void syncExternalSettings();
    }).then((unlisten) => {
      if (disposed) unlisten();
      else stopListening = unlisten;
    });
    return () => {
      disposed = true;
      stopListening?.();
    };
  }, []);

  useEffect(() => {
    let disposed = false;
    let stopListening: (() => void) | undefined;
    void listen("runtime-health-changed", () => {
      if (!disposed) void refreshOverview(true);
    }).then((unlisten) => {
      if (disposed) unlisten();
      else {
        stopListening = unlisten;
        // 先订阅再读取，覆盖后台恢复早于监听安装完成的情况。
        void refreshOverview(true);
      }
    });
    return () => {
      disposed = true;
      stopListening?.();
    };
  }, []);

  // 各功能的状态与操作在各自的 use-*.ts 里，这里只负责接起来。
  const {
    prevLaunchStatusRef,
    handledTerminalLaunchRef,
    setLaunchForm,
    launchForm,
    setDreamSkinRestartPending,
    launch,
    restart,
    stopCodex,
    launchPending,
    dreamSkinRestartPending,
  } = useLaunch({ showNotice, refreshOverview, run, call });
  const {
    refreshMultiLaunchInstances,
    launchMultiInstance,
    restoreMultiLaunchInstance,
    restartMultiLaunchInstance,
    stopMultiLaunchInstance,
    multiLaunchPending,
    multiLaunchInstances,
    multiLaunchInstancesLoading,
    multiLaunchInstancesError,
    multiLaunchActionPending,
  } = useMultiLaunch({ run, call, showNotice, route });
  const {
    localSessionsRef,
    refreshLocalSessions,
    refreshChangedSessions,
    recentWeixinSessions,
    refreshRecentWeixinSessions,
    selectSessionIndexCleanupCandidates,
    listProjectSessions,
    deleteLocalSession,
    deleteLocalSessions,
    archiveLocalSessions,
    localSessions,
    sessionReadError,
    localSessionFilter,
    updateLocalSessionFilter,
    listSourceGroupSessions,
    listSessionSourcePage,
    saveSessionSourceRules,
    saveSessionRetentionPolicy,
    sessionIndexCleanupDialog,
    setSessionIndexCleanupDialog,
  } = useSessionManagement({ run, call, showResultNotice, setSettings, setSettingsForm, showNotice, sessionsVisible: route === "sessions" && sessionTab === "codex" });
  const {
    refreshProviderSyncTargets,
    refreshSessionIndexRepairReport,
    setProviderSyncProgress,
    syncProvidersNow,
    recoverProviderSync,
    repairSessionIndex,
    setSelectedProviderSyncTarget,
    providerSyncProgress,
    sessionIndexRepairActive,
    sessionIndexRepairReport,
    sessionIndexRepairReportError,
    providerSyncTargets,
    selectedProviderSyncTarget,
  } = useSessionSync({
    run,
    call,
    settingsForm,
    showNotice,
    refreshLocalSessions: refreshChangedSessions,
    selectSessionIndexCleanupCandidates,
    syncExternalSettings,
    routeRef,
    route,
  });
  const {
    refreshScriptMarket,
    refreshUserScriptInventory,
    refreshPendingDreamSkinCommunity,
    refreshPendingExtensionInstall,
    restoreDreamSkin,
    reloadUserScripts,
    installMarketScript,
    setUserScriptsEnabled,
    setUserScriptsSkipNextStart,
    setUserScriptEnabled,
    setExtensionConfig,
    showExtensionNotice,
    deleteUserScript,
    scriptMarket,
    pendingDreamSkinCommunity,
    dreamSkinCommunityInstalling,
    confirmPendingDreamSkinCommunity,
    dismissPendingDreamSkinCommunity,
    pendingExtensionPrepared,
    cancelPendingExtensionInstall,
    confirmPendingExtensionInstall,
  } = useExtensionActions({
    overview,
    launchForm,
    run,
    call,
    showResultNotice,
    setSettingsWithRuntime,
    settingsRef,
    setSettings,
    setSettingsForm,
    showNotice,
    settings,
    navigateRef,
    refreshSettings,
    setRoute,
    setDreamSkinRestartPending,
  });
  const {
    refreshCcsProviders,
    refreshPendingProviderImport,
    refreshPendingResourceImport,
    importCcsProviders,
    importMagpieProviders,
    ccsProviders,
    pendingProviderImport,
    confirmPendingProviderImport,
    dismissPendingProviderImport,
    pendingResourceImport,
    resourceImportBusy,
    mcpImportRevision,
    confirmPendingResourceImport,
    dismissPendingResourceImport,
  } = useProviderImports({
    run,
    call,
    showResultNotice,
    setSettings,
    setSettingsForm,
    showNotice,
    refreshSettings,
  });
  const {
    checkUpdate,
    performUpdate,
    update,
    updateNotifications,
    updateDownload,
    setUpdatePrompt,
    updateInstallProgress,
    updatePrompt,
    closeUpdatePrompt,
    skipUpdateVersion,
  } = useUpdates({ settings, settingsRef, call, showNotice, setSettings, setSettingsForm, run });
  const {
    acceptSavedSettings,
    saveSettingsValue,
    saveSettings,
    autoSaveSettings,
    resetSettings,
    exportSettings,
    importSettings,
    chooseSettingsPath,
    resetSettingsPath,
    saveCodexAppPath,
    saveCommonTemplate,
    useDesktopCodexCli,
  } = useSettingsActions({
    run,
    call,
    setSettings,
    setSettingsForm,
    showNotice,
    settingsForm,
    settings,
    showResultNotice,
    setLaunchForm,
    refreshOverview,
    settingsRef,
    route,
  });
  const {
    refreshAutoTakeover,
    setAutoTakeover,
    runAutoTakeoverCommand,
    autoTakeover,
    autoTakeoverOn,
  } = useAutoTakeover({
    settings,
    settingsForm,
    run,
    call,
    showResultNotice,
    saveSettingsValue,
    route,
    setWatcher,
  });
  const {
    refreshWeixinStatus,
    weixinStatus,
    weixinQr,
    weixinQrLoading,
    beginWeixinQrLogin,
    startWeixinConnect,
    stopWeixinConnect,
    chooseWeixinPath,
  } = useWeixin({
    run,
    call,
    showResultNotice,
    settingsForm,
    saveSettingsValue,
    refreshSettings,
    setSettingsForm,
    showNotice,
    route,
  });
  const {
    applyRelayInjection,
    applyPureApiInjection,
    clearRelayInjection,
    saveRelayFile,
    extractRelayCommonConfig,
    testRelayProfile,
    diagnoseRelayProfile,
    fetchRelayProfileModels,
    switchRelayProfile,
    switchOfficialMode,
    switchPureApiMode,
    relaySwitching,
  } = useRelayActions({
    run,
    call,
    acceptSavedSettings,
    settingsForm,
    showNotice,
    setSettings,
    setSettingsForm,
    refreshRelayFiles,
    setRelayFiles,
    showResultNotice,
    logDiagnostic,
    setLiveConflictDialog,
  });
  const {
    refreshLiveContextEntries,
    syncLiveContextEntries,
    applyContextEntry,
    previewMcpServersJson,
    importMcpServersJson,
    liveContextEntries,
    commonContextEntries,
  } = useContextEntries({
    run, call, showResultNotice, acceptSavedSettings, settingsRequestSeqRef, syncExternalSettings,
    commonConfig: route === "context" || route === "pluginMarket" ? settingsForm.relayContextConfigContents : undefined,
  });
  useEffect(() => {
    if (mcpImportRevision) void refreshLiveContextEntries(true);
  }, [mcpImportRevision]);
  const { setThemePreference, theme, themePreference } = useWindowTheme({ trayRequestsInFlight, trayRequestHandlerRef, releaseMainWindowWhenHidden });

  // 页面拿到的操作：方法引用整个生命周期不变、调用时总读最新 state（以前是依赖列表很长的 useMemo，
  // 漏了 relaySwitching 等值，切换供应商期间按钮仍可点）；会变的数据单独列出，变了才换新对象。
  const actionCallbacks = useStableCallbacks({
      refreshCurrent: () => navigate(route),
      launch,
      launchMultiInstance,
      refreshMultiLaunchInstances,
      restoreMultiLaunchInstance,
      restartMultiLaunchInstance,
      stopMultiLaunchInstance,
      restart,
      stopCodex,
      repairShortcuts,
      checkUpdate,
      performUpdate,
      saveSettings,
      saveSettingsValue,
      autoSaveSettings,
      previewSettingsForm: (next: BackendSettings) => setSettingsForm(normalizeSettings(next)),
      refreshSettings,
      resetSettings,
      exportSettings,
      importSettings,
      chooseSettingsPath,
      resetSettingsPath,
      chooseCodexAppPath: async (mode: "folder" | "file") => {
        let selected: unknown;
        try {
          const fileDialogOptions = enhancementPlatform === "windows"
            ? {
                directory: false,
                multiple: false,
                title: t("选择 Codex.exe"),
                filters: [{ name: t("Codex 应用"), extensions: ["exe"] }],
              }
            : enhancementPlatform === "macos"
              ? {
                  directory: false,
                  multiple: false,
                  title: t("选择 Codex.app"),
                  filters: [{ name: t("Codex 应用"), extensions: ["app"] }],
                }
              : {
                  // Linux 下可执行文件通常无后缀（如 /usr/lib/chatgpt/ChatGPT、~/.nix-profile/bin/chatgpt），不设扩展名过滤（#3557）。
                  directory: false,
                  multiple: false,
                  title: t("选择可执行文件"),
                };
          selected = await open(
            mode === "folder"
              ? { directory: true, multiple: false, title: t("选择 Codex 应用目录") }
              : fileDialogOptions,
          );
        } catch (error) {
          // Surface plugin failures (e.g. missing capability permission) so the
          // buttons no longer appear unresponsive — see #345.
          const message = error instanceof Error ? error.message : String(error);
          showNotice(t("Codex 应用路径"), tf("打开选择器失败：{0}", [message]), "failed");
          return;
        }
        if (typeof selected === "string" && selected.trim()) {
          const result = await saveCodexAppPath(selected.trim());
          if (result) {
            showNotice(t("Codex 应用路径"), t("应用路径已保存，之后启动会自动复用。"), result.status);
          }
        }
      },
      clearCodexAppPath: async () => {
        const result = await saveCodexAppPath("");
        if (result) {
          showNotice(t("Codex 应用路径"), t("已清除保存路径，后续启动会回到自动探测。"), result.status);
        }
      },
      restoreDreamSkin,
      saveManualCodexAppPath: async () => {
        const appPath = launchForm.appPath.trim();
        if (!appPath) {
          showNotice(t("Codex 应用路径"), t("请先填写或选择应用路径。"), "failed");
          return;
        }
        const result = await saveCodexAppPath(appPath);
        if (result) {
          showNotice(t("Codex 应用路径"), t("应用路径已保存，之后启动会自动复用。"), result.status);
        }
      },
      syncProvidersNow,
      recoverProviderSync,
      repairSessionIndex,
      refreshProviderSyncTargets,
      setProviderSyncTarget: (provider: string) => {
        setSelectedProviderSyncTarget(provider);
      },
      refreshRelayFiles,
      refreshEnvConflicts,
      refreshRelayEnvironment,
      removeEnvConflicts,
      refreshCcsProviders,
      importCcsProviders,
      importMagpieProviders,
      refreshLiveContextEntries,
      syncLiveContextEntries,
      refreshAds,
      refreshScriptMarket,
      refreshUserScriptInventory,
      reloadUserScripts: async () => { await reloadUserScripts(); },
      installMarketScript,
      prepareExtensionInstall: refreshPendingExtensionInstall,
      setUserScriptsEnabled,
      setUserScriptsSkipNextStart,
      setUserScriptEnabled,
      setExtensionConfig,
      // 定义在下面（依赖拓展页面列表）：包一层，调用时才取。
      navigateFromExtension: (target: string) => navigateFromExtension(target),
      showExtensionNotice,
      deleteUserScript,
      refreshLocalSessions,
      listProjectSessions,
      deleteLocalSession,
      deleteLocalSessions,
      archiveLocalSessions,
      openExternalUrl,
      applyRelayInjection,
      applyPureApiInjection,
      clearRelayInjection,
      saveRelayFile,
      applyContextEntry,
      previewMcpServersJson,
      importMcpServersJson,
      extractRelayCommonConfig,
      testRelayProfile,
      diagnoseRelayProfile,
      fetchRelayProfileModels,
      switchRelayProfile,
      switchOfficialMode,
      switchPureApiMode,
      refreshLogs,
      clearLogs,
      revealDiagnosticLog,
      refreshDiagnostics,
      showMessage: async (title: string, message: string, status?: Status) => showNotice(title, message, status),
      copyLogs: () => copyText(logs?.text ?? "", t("日志已复制。")),
      copyDiagnostics: () => copyText(diagnostics?.report ?? "", t("诊断报告已复制。")),
      goLogs: () => { setSettingsFocus("app-settings-logs"); return navigate("settings"); },
      checkHealth: async () => {
        await Promise.all([refreshOverview(true), refreshWatcher(true)]);
        showNotice(t("检查完成"), t("已刷新 Codex 应用、入口和 Watcher 状态。"), "ok");
      },
      setWatcherEnabled,
      setWatcherStartMinimized,
      setWatcherStartCodex,
      setWatcherStartCodexOnOpen,
      setAutoTakeover,
      refreshAutoTakeover: () => refreshAutoTakeover(false),
      takeOverNow: () => runAutoTakeoverCommand("take_over_codex_now"),
      pauseAutoTakeover: () => runAutoTakeoverCommand("pause_auto_takeover_for_instance"),
      toggleTheme: () => setThemePreference(toggledThemePreference(theme)),
      setThemePreference,
  });
  const actions: Actions = useMemo(
    () => ({
      ...actionCallbacks,
      multiLaunchPending,
      multiLaunchInstances,
      multiLaunchInstancesLoading,
      multiLaunchActionPending,
      relaySwitching,
    }),
    [actionCallbacks, multiLaunchPending, multiLaunchInstances, multiLaunchInstancesLoading, multiLaunchActionPending, relaySwitching],
  );
  // 拓展贡献的管理器页面：侧栏入口与对内置页面的顶替（见 extension-manager-pages.ts）。
  const extensionPages = useMemo(() => managerExtensionPages(settings?.user_scripts), [settings?.user_scripts]);
  const pageOverrides = useMemo(() => managerPageOverrides(extensionPages), [extensionPages]);
  // 两个拓展顶替同一页时先声明的生效：后者在本地拓展行上提示「顶替未生效」。
  const pageOverrideConflicts = useMemo(() => managerPageOverrideConflicts(extensionPages), [extensionPages]);
  const openExtensionPage = (key: string) => {
    setExtensionPageKey(key);
    void navigate("extension");
  };
  /** 拓展页面里 codexPlusManager.navigate(target)：内置页面的路由 id，或 ext:<拓展 key>。 */
  const navigateFromExtension = (target: string): boolean => {
    if (target.startsWith("ext:")) {
      const key = target.slice(4);
      if (!extensionPages.some((page) => page.key === key)) return false;
      openExtensionPage(key);
      return true;
    }
    // 旧 id（about、maintenance…）照样接受，由 navigate 换成现在的页面。
    const next = isRouteAlias(target) ? target : isKnownRoute(target) ? target : null;
    if (!next || next === "extension") return false;
    void navigate(next);
    return true;
  };
  useEffect(() => {
    if (typeof settingsFocus === "string") setSettingsSections(settingsSectionsFor(settingsFocus));
  }, [settingsFocus]);
  // 「日志与诊断」分类显示时才读日志和诊断报告（诊断在后端还要再读一遍概览）。
  const settingsLogsShown = route === "settings" && settingsSections.includes("app-settings-logs");
  useEffect(() => {
    if (!settingsLogsShown) return;
    void refreshLogs(true);
    void refreshDiagnostics("silent");
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [settingsLogsShown]);
  useEffect(() => {
    if (!settingsModeRoutes.has(route)) lastMainRoute.current = route;
  }, [route]);
  const activeExtensionPage = route === "extension" ? extensionPages.find((page) => page.key === extensionPageKey) ?? null : null;
  const overridingPage = route !== "extension" && !builtinPagesShown.has(route) ? pageOverrides[route] ?? null : null;
  const shownExtensionPage = activeExtensionPage ?? overridingPage;
  const renderExtensionPage = (page: ManagerExtensionPage) => {
    const script = settings?.user_scripts?.scripts?.find((item) => item.key === page.key);
    return (
      <ExtensionManagerPanel
        key={page.key}
        scriptKey={page.key}
        config={script?.package?.config ?? {}}
        onSaveConfig={(values) => actions.setExtensionConfig(page.key, values, { merge: true })}
        onToast={(message) => actions.showExtensionNotice(page.title, message)}
        dataSources={page.data}
        onNavigate={navigateFromExtension}
        fullPage
      />
    );
  };
  // 被顶替的页面：上方说明由哪个拓展提供，可以切回内置页面；切回后也能再换回拓展页面。
  const extensionPageView = shownExtensionPage ? (
    <div className="extension-page-host">
      {overridingPage ? (
        <div className="extension-page-banner">
          <span>{tf("此页由拓展「{0}」提供", [overridingPage.title])}</span>
          <Button size="sm" variant="ghost" onClick={() => setBuiltinPagesShown((current) => new Set(current).add(route))}>{t("查看内置页面")}</Button>
        </div>
      ) : null}
      {renderExtensionPage(shownExtensionPage)}
    </div>
  ) : route === "extension" ? (
    <div className="empty">{t("这个拓展页面已经停用或不存在。")}</div>
  ) : null;
  const restorableOverride = route !== "extension" && builtinPagesShown.has(route) ? pageOverrides[route] ?? null : null;
  const isGlobalPage = globalNavigationRoutes.includes(route);
  const isManagementScreen = route === "relay" || route === "multiLaunch" || route === "sessions" || route === "context" || route === "skills" || route === "prompts";
  const codexAppRunning = overview?.runtime_health?.codex_app?.status === "running";
  // Codex 可能在它自己的窗口里被退出，既不经过 Codex++ 也不触发窗口聚焦（#2778）。
  // 窗口可见时每 5 秒只查一次进程是否还在，和当前显示不一致再完整刷新概览；隐藏到托盘时彻底停掉定时器（#3623）。
  useEffect(() => {
    let disposed = false;
    let timer: number | undefined;
    const clearTimer = () => {
      if (timer !== undefined) {
        window.clearTimeout(timer);
        timer = undefined;
      }
    };
    const probe = () => {
      if (disposed || !isWindowVisible()) return;
      void invoke<boolean | null>("codex_app_running")
        .then((running) => {
          if (!disposed && typeof running === "boolean" && running !== codexAppRunning) void refreshOverview(true);
        })
        .catch(() => undefined)
        .finally(() => {
          if (!disposed) schedule();
        });
    };
    const schedule = () => {
      clearTimer();
      if (disposed || !isWindowVisible()) return;
      timer = window.setTimeout(() => {
        timer = undefined;
        probe();
      }, codexRunningPollMs);
    };
    const unsubscribe = subscribeWindowVisibility((visible) => {
      if (visible) {
        clearTimer();
        probe();
      } else {
        clearTimer();
      }
    });
    schedule();
    return () => {
      disposed = true;
      clearTimer();
      unsubscribe();
    };
  }, [codexAppRunning]);
  /**
   * 「连接与供应商」页的「经网关」：和「Agent 接入」页打开 Codex 开关同一条命令（save_gateway_binding），
   * 沿用上次的接入设置（默认模型等）；共享供应商是空的或模型不在池里时说明原因并带去对应页面。
   * 切回直连走「断开并还原」（先预览再确认），见 legacyDisconnectOpen。
   */
  const [codexConnecting, setCodexConnecting] = useState(false);
  const connectCodexGateway = async (model?: string) => {
    if (codexConnecting) return;
    setCodexConnecting(true);
    try {
      const loaded = await invoke<GatewayResult>("load_gateway");
      const rawPayload = loaded.gateway && Array.isArray(loaded.pool) ? (loaded as GatewayPayload) : null;
      const payload = payloadForAgent(rawPayload, "codex");
      const previous = payload?.gateway.bindings?.codex;
      // 在列表里点了某个共享供应商的「使用」：默认模型换成它的；其余接入设置沿用上次的。
      let draft = { ...draftFromBinding(previous), ...(model ? { model } : {}) };
      let issue = validateDraft(draft, payload);
      // 未显式指定模型（点「聚合」切回本地服务）且上次默认模型已不在当前共享供应商里时，
      // 自动改用共享池第一个可用模型，避免切直连后因旧默认模型失效被卡住（#3884）。
      if (!model && issue === "共享供应商里没有这个模型") {
        const fallback = agentModels(payload, draft.poolExclude)[0] ?? "";
        if (fallback) {
          draft = { ...draft, model: fallback };
          issue = validateDraft(draft, payload);
        }
      }
      if (issue) {
        const emptyPool = issue.includes("共享供应商是空的");
        await showNotice(
          t("切换到本地服务"),
          emptyPool ? t("还没有可用于聚合的供应商，先在这里点「添加供应商」添加一家。") : t(issue),
          emptyPool ? "warning" : "failed",
        );
        void navigate(emptyPool ? "relay" : "gateway");
        return;
      }
      const result = await invoke<GatewayResult>("save_gateway_binding", { agent: "codex", binding: { ...bindingFromDraft(draft, previous), enabled: true }, reconnect: true });
      publishGatewayPayload(result);
      await refreshSettings(true);
      await showNotice(t("切换到本地服务"), result.message, isSuccessStatus(result.status as Status) ? "ok" : "failed");
    } catch (error) {
      await showNotice(t("切换到本地服务"), stringifyError(error), "failed");
    } finally {
      setCodexConnecting(false);
    }
  };
  /** 断开本地服务后切到列表里点的那个直连供应商（断开时已切回接入前的那个，是它就不再切）。 */
  const switchAfterDisconnect = async () => {
    const target = legacyDisconnectThen.current;
    legacyDisconnectThen.current = null;
    if (!target) return;
    try {
      const fresh = await invoke<SettingsResult>("load_settings");
      if (!isSuccessStatus(fresh.status)) return;
      const current = normalizeSettings(fresh.settings);
      if (current.activeRelayId === target || !current.relayProfiles.some((profile) => profile.id === target)) return;
      await switchRelayProfile(syncLegacyRelayFields({ ...current, activeRelayId: target }), current.activeRelayId);
    } catch (error) {
      await showNotice(t("切换供应商"), stringifyError(error), "failed");
    }
  };
  /** 聚合模式下点了直连列表里某家的「使用」：自动完成安全断开并切换到所选直连供应商，不弹断开确认框。 */
  const switchDirectFromGateway = async (target: string) => {
    if (codexConnecting || relaySwitching) return;
    setCodexConnecting(true);
    try {
      const previewRes = await invoke<{ status: string; message: string; preview?: { previewToken?: string; canDisconnect?: boolean; fullSwitch?: { relayId: string } | null } }>(
        "preview_gateway_disconnect",
        { agent: "codex" },
      );
      const preview = previewRes.preview;
      const token = preview?.previewToken?.trim() ?? "";
      if (!isSuccessStatus(previewRes.status as Status) || !preview || !token || (!preview.canDisconnect && !preview.fullSwitch)) {
        // 极端情况无法自动断开时，退回预览对话框展示原因。
        legacyDisconnectThen.current = target;
        setLegacyDisconnectOpen(true);
        return;
      }
      const command = preview.canDisconnect ? "disable_gateway_binding" : "disable_gateway_binding_full_switch";
      const disconnectRes = await invoke<GatewayResult>(command, { agent: "codex", previewToken: token });
      publishGatewayPayload(disconnectRes);
      if (!isSuccessStatus(disconnectRes.status as Status)) {
        await showNotice(t("切换供应商"), disconnectRes.message, "failed");
        return;
      }
      await refreshSettings(true);
      const fresh = await invoke<SettingsResult>("load_settings");
      if (!isSuccessStatus(fresh.status)) {
        await showNotice(t("切换供应商"), disconnectRes.message, "ok");
        return;
      }
      const current = normalizeSettings(fresh.settings);
      if (current.activeRelayId === target) {
        const chosen = current.relayProfiles.find((profile) => profile.id === target);
        await showNotice(t("切换供应商"), chosen?.name ? tf("已切换到「{0}」", [chosen.name]) : disconnectRes.message, "ok");
        return;
      }
      if (current.relayProfiles.some((profile) => profile.id === target)) {
        await switchRelayProfile(syncLegacyRelayFields({ ...current, activeRelayId: target }), current.activeRelayId);
      }
    } catch (error) {
      await showNotice(t("切换供应商"), stringifyError(error), "failed");
    } finally {
      setCodexConnecting(false);
    }
  };
  /** 直连模式下点击某个 ChatGPT 账号的「使用」：必要时先自动断开本地服务，再切到官方直连并写入该账号登录态。 */
  const switchChatgptDirect = async (accountRef: string, accountName: string, accountRevision?: string) => {
    if (codexConnecting || relaySwitching) return;
    setCodexConnecting(true);
    try {
      const normalizedBefore = normalizeSettings(settingsForm);
      if (normalizedBefore.activeRelayId === CODEX_GATEWAY_RELAY_ID) {
        type DisconnectPreviewResponse = {
          status: string;
          message: string;
          preview?: {
            previewToken?: string;
            canDisconnect?: boolean;
            needsDirectProvider?: boolean;
            fullSwitch?: { relayId: string } | null;
          };
        };
        let previewRes = await invoke<DisconnectPreviewResponse>(
          "preview_gateway_disconnect",
          { agent: "codex" },
        );
        // 聚合模式下如果没有别的直连供应商，先补建一个 OpenAI Official 直连配置，再重新预演断开（#3475）。
        if (
          isSuccessStatus(previewRes.status as Status)
          && previewRes.preview
          && !previewRes.preview.canDisconnect
          && !previewRes.preview.fullSwitch
          && previewRes.preview.needsDirectProvider
        ) {
          const freshBefore = await invoke<SettingsResult>("load_settings");
          if (isSuccessStatus(freshBefore.status)) {
            const currentBefore = normalizeSettings(freshBefore.settings);
            const hasOfficial = currentBefore.relayProfiles.some(
              (profile) => profile.relayMode === "official" && !profile.officialMixApiKey,
            );
            if (!hasOfficial) {
              const officialDraft = {
                ...createRelayProfile(currentBefore),
                name: "OpenAI Official",
                relayMode: "official" as const,
                officialMixApiKey: false,
                protocol: "responses" as const,
                baseUrl: "",
                upstreamBaseUrl: "",
                apiKey: "",
                configContents: "",
                authContents: "",
              };
              const savedOfficial = await invoke<SettingsResult>("save_settings", {
                settings: syncLegacyRelayFields({
                  ...currentBefore,
                  relayProfiles: [...currentBefore.relayProfiles, officialDraft],
                }),
                expectedRevision: currentBefore.revision,
              });
              if (isSuccessStatus(savedOfficial.status)) {
                previewRes = await invoke<DisconnectPreviewResponse>(
                  "preview_gateway_disconnect",
                  { agent: "codex" },
                );
              }
            }
          }
        }
        const preview = previewRes.preview;
        const token = preview?.previewToken?.trim() ?? "";
        if (!isSuccessStatus(previewRes.status as Status) || !preview || !token || (!preview.canDisconnect && !preview.fullSwitch)) {
          setLegacyDisconnectOpen(true);
          return;
        }
        const command = preview.canDisconnect ? "disable_gateway_binding" : "disable_gateway_binding_full_switch";
        const disconnectRes = await invoke<GatewayResult>(command, { agent: "codex", previewToken: token });
        publishGatewayPayload(disconnectRes);
        if (!isSuccessStatus(disconnectRes.status as Status)) {
          await showNotice(t("切换供应商"), disconnectRes.message, "failed");
          return;
        }
      }
      const fresh = await invoke<SettingsResult>("load_settings");
      if (!isSuccessStatus(fresh.status)) {
        await showNotice(t("切换供应商"), fresh.message, "failed");
        return;
      }
      const current = normalizeSettings(fresh.settings);
      let official = current.relayProfiles.find((profile) => profile.relayMode === "official" && !profile.officialMixApiKey) ?? null;
      let nextProfiles = current.relayProfiles;
      let createdOfficial = false;
      if (!official) {
        official = {
          ...createRelayProfile(current),
          name: "OpenAI Official",
          relayMode: "official",
          officialMixApiKey: false,
          protocol: "responses",
          baseUrl: "",
          upstreamBaseUrl: "",
          apiKey: "",
          configContents: "",
          authContents: "",
        };
        nextProfiles = [...current.relayProfiles, official];
        createdOfficial = true;
      }
      if (createdOfficial || current.activeRelayId !== official.id) {
        const switched = await switchRelayProfile(
          syncLegacyRelayFields({ ...current, relayProfiles: nextProfiles, activeRelayId: official.id }),
          current.activeRelayId,
        );
        if (!switched) return;
      }
      const identityRes = await invoke<NativeAuthResult>("set_codex_login_identity", { kind: "account", accountRef, accountRevision });
      if (identityRes.status !== "ok") {
        await showNotice(t("切换供应商"), identityRes.message, "failed");
        return;
      }
      await refreshSettings(true);
      await showNotice(t("切换供应商"), tf("已切换到「{0}」（官方直连），重启 Codex 后生效。", [maskAccountName(accountName)]), "ok");
    } catch (error) {
      await showNotice(t("切换供应商"), stringifyError(error), "failed");
    } finally {
      setCodexConnecting(false);
    }
  };
  // 「启动 / 重启 Codex」：Codex 页面的顶栏按钮和侧栏播放键共用一份状态，都走 actions.launch / actions.restart。
  const codexToolEntry = toolEntries.find((entry) => entry.id === "codex");
  const codexLaunch: CodexLaunchState = {
    running: codexAppRunning,
    busy: launchPending,
    unavailableReason: overview?.codex_app?.status === "missing"
      ? t("没有找到 Codex 应用，请先安装 Codex")
      : codexToolEntry && !codexToolEntry.switchable
        ? t("Codex 暂未接入，无法从这里启动")
        : null,
    onLaunch: () => void actions.launch(),
    onRestart: () => void actions.restart(),
  };
  // 侧栏 Codex 行和「Agent 接入」里的 Codex 行共用这一份运行时对象：两边都是启动 / 停止同一个进程。
  const codexRun = {
    running: codexAppRunning,
    unattached: Boolean(overview?.runtime_health?.codex_unattached),
    busy: launchPending,
    unavailableReason: codexLaunch.unavailableReason,
    onStart: codexLaunch.onLaunch,
    onStop: () => void actions.stopCodex(),
    onRestart: () => void actions.restart(),
  };
  /**
   * 侧栏 Claude 行的播放键。读一次 claude_local_status（进程 + 证书探测，比较重，不做轮询），
   * 动作成功后再读一次；失败交给现有的 notice 机制提示。
   */
  const refreshClaudeLocalRun = async () => {
    try {
      const result = await invoke<CommandResult<ClaudeLocalStatus>>("claude_local_status");
      if (result.status !== "ok") return;
      claudeLocalMemo.status = result;
      setClaudeLocalRun(result);
    } catch {
      // 读不到就保持上次状态：按钮照常可点，真正的失败由动作本身报出来。
    }
  };
  const claudeLocalRunAction = async (action: "launch" | "stop") => {
    if (claudeLocalRunBusy) return;
    setClaudeLocalRunBusy(true);
    try {
      const result = await invoke<CommandResult<ClaudeLocalStatus>>("claude_local_action", { action });
      if (result.status === "ok") {
        claudeLocalMemo.status = result;
        setClaudeLocalRun(result);
      } else {
        await actions.showMessage(t("Claude 本地模式"), result.message, "failed");
        await refreshClaudeLocalRun();
      }
    } catch (error) {
      await actions.showMessage(t("Claude 本地模式"), stringifyError(error), "failed");
    } finally {
      setClaudeLocalRunBusy(false);
    }
  };
  useEffect(() => {
    void refreshClaudeLocalRun();
    // 只在 App 挂载时探测一次；Claude 本地模式的状态变化由动作和页面自己维护。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  const claudeRunStatus = claudeLocalRun?.status === "ok" ? claudeLocalRun : null;
  /** 代理活着，或者 Claude 还挂在我们的代理端口上：两种情况都算「在跑」，按钮该是停止。 */
  const claudeAttached = Boolean(claudeRunStatus?.running || claudeRunStatus?.localProcess);
  const claudeRun = {
    running: claudeAttached,
    busy: claudeLocalRunBusy,
    unavailableReason: !claudeRunStatus
      ? null
      : !claudeRunStatus.supported
        ? t("未检测到支持的 Claude Desktop")
        : claudeRunStatus.claudeRunning && !claudeAttached
          ? t("Claude 正在运行，请先完全退出，再从 Codex++ 启动")
          : claudeRunStatus.config?.enabled && !claudeRunStatus.nodeAvailable
            ? t("缺少 Node.js，无法启动本地服务")
            : null,
    onStart: () => void claudeLocalRunAction("launch"),
    onStop: () => void claudeLocalRunAction("stop"),
  };
  // Codex 专属页面提供启动入口。
  const onCodexPage = routeTool(route) === "codex";
  const activeToolName = toolEntries.find((entry) => entry.id === activeTool)?.name ?? t("当前 Agent");
  // MCP 页的条目：设置里的条目叠上 live config.toml 的启停状态。只在两者变化时重算，免得每次渲染都给 McpPage 一个新数组。
  const mcpPageEntries = useMemo(() => {
    const entries = contextEntriesWithLiveEntries(settingsForm, liveContextEntries, commonContextEntries);
    return contextEntriesByKind(entries, "mcp");
  }, [settingsForm, liveContextEntries, commonContextEntries]);
  // 「Codex 插件」页「本机配置」：config.toml 里的 [plugins.*] 条目（原来在 MCP 页的「管理插件配置」里）。
  const pluginConfigEntries = useMemo(
    () => contextEntriesByKind(contextEntriesWithLiveEntries(settingsForm, liveContextEntries, commonContextEntries), "plugin"),
    [settingsForm, liveContextEntries, commonContextEntries],
  );
  const hiddenSidebarAgents = useMemo(
    () => normalizeHiddenSidebarAgents(settingsForm.hiddenSidebarAgents),
    [settingsForm.hiddenSidebarAgents],
  );
  const visibleToolEntries = useMemo(
    () => filterVisibleSidebarTools(toolEntries, hiddenSidebarAgents),
    [toolEntries, hiddenSidebarAgents],
  );
  // 当前选中的 Agent 被用户隐藏时，自动切回第一个可见 Agent；若停在它的专属页且不在设置模式下，回到首页。
  useEffect(() => {
    if (!hiddenSidebarAgents.includes(activeTool as never)) return;
    setActiveTool(visibleActiveTool(activeTool, hiddenSidebarAgents));
    if (!settingsModeRoutes.has(route) && routeTool(route) === activeTool) {
      void navigate("home");
    }
    // navigate 每次渲染都是新函数，只在隐藏集合或当前工具变化时纠偏。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeTool, hiddenSidebarAgents, route]);

  const gatewaySnapshot = useSyncExternalStore(subscribeGatewayState, getGatewayState, getGatewayState);
  const connectedSkillAgents = useMemo(() => connectedAgents(gatewaySnapshot.payload), [gatewaySnapshot.payload]);
  const [managementAgents, setManagementAgents] = useState<ManagementAgent[]>([]);
  const [bindingsRevision, setBindingsRevision] = useState(0);
  const bindingsChanged = async (agents: ManagementAgent[]) => {
    const page = await import("./SkillsPage");
    page.invalidateSkillBindings();
    setBindingsRevision(current => current + 1);
    updateManagementAgents(agents);
  };
  const updateManagementAgents = (agents: ManagementAgent[]) => {
    registerManagementAgents(agents);
    setManagementAgents(agents);
  };
  const managingAgents = route === "context" || route === "skills";
  const { installers, drawer: installerDrawer } = useSkillInstallers(actions.showMessage, () => {
    void actions.refreshLiveContextEntries();
    void actions.refreshRelayFiles();
  });
  useEffect(() => {
    if (managingAgents) installers.discover();
    else installers.close();
  }, [managingAgents, mcpPageEntries]);
  useEffect(() => {
    if (!managingAgents) return;
    let active = true;
    void invoke<ManagementAgent[]>("list_management_agents").then(agents => {
      if (active) updateManagementAgents(agents);
    }, error => {
      if (active) {
        updateManagementAgents([]);
        void actions.showMessage(t("读取 Agent 列表失败"), stringifyError(error), "failed");
      }
    });
    return () => { active = false; };
  }, [managingAgents]);
  useEffect(() => {
    if (route !== "context") return;
    void import("./SkillsPage").then(page => page.preloadSkillOverview())
      .catch(error => console.warn("预读本地 Skills 失败", error));
  }, [route]);
  // Grok 的会话页签仍跟随本地服务；MCP 和 Skills 使用各自的列设置。
  const grokVisible = Boolean(gatewaySnapshot.payload?.agents?.some((item) => item.agent === "grok" && item.enabled));

  // 会话页当前选中的 Agent 页签被用户隐藏时，回退到第一个可见的 Agent 页签。
  useEffect(() => {
    const visibleTabs = filterVisibleSessionAgents(["codex", "claude", "grok"] as const, hiddenSidebarAgents, grokVisible);
    if (sessionTab === "chatgpt" && visibleTabs.includes("codex")) return;
    const nextTab = resolveVisibleSessionTab<SessionTab>(sessionTab, visibleTabs);
    if (nextTab !== sessionTab) setSessionTab(nextTab);
  }, [hiddenSidebarAgents, grokVisible, sessionTab]);

  // 停在不属于当前 Agent 的页面上：回到当前 Agent 的落脚页。
  useEffect(() => {
    const currentRoute = routes.find((candidate) => candidate.id === route);
    if (currentRoute?.tools && !pageVisibleForTool(currentRoute, activeTool)) void navigate(agentHomeRoute[activeTool] ?? "relay");
    // navigate 每次渲染都是新函数，只在页面或 Agent 变化时检查。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [route, activeTool]);

  // ⌘K：页面、各 Agent 的页面和常用操作。非当前 Agent 的页面会先切到那个 Agent。
  const paletteCommands: PaletteCommand[] = [];
  const routeCommand = (routeId: Route, group: string, run: () => void, keywords = ""): PaletteCommand | null => {
    const item = routes.find((candidate) => candidate.id === routeId);
    if (!item) return null;
    if (item.tools && !pageVisibleForTool(item, activeTool)) return null;
    const Icon = item.icon;
    return { id: `${group}:${routeId}`, group, label: item.label, keywords: `${routeId} ${keywords}`, icon: <Icon className="h-4 w-4" />, run };
  };
  const pushCommand = (command: PaletteCommand | null) => { if (command) paletteCommands.push(command); };
  // 分组按顺序出标题：「全局管理」几项连在一起（首页打头），「本地服务」的三页排在它后面。
  pushCommand(routeCommand("home", t("全局管理"), () => void navigate("home"), "home ads 推荐 赞助"));
  managementNavigationRoutes.forEach((routeId) => pushCommand(routeCommand(routeId, t("全局管理"), () => void navigate(routeId))));
  pushCommand(routeCommand("requestLog", t("全局管理"), () => void navigate("requestLog"), "usage requests"));
  const serviceKeywords: Partial<Record<Route, string>> = {
    hub: "overview topology 总览 拓扑",
    gateway: "service agents 服务 接入",
    gatewayRouting: "routing groups 路由 模型组 自动组",
  };
  gatewayNavigationRoutes.forEach((routeId) => pushCommand(routeCommand(routeId, t("本地服务"), () => void navigate(routeId), `gateway 网关 本地服务 ${serviceKeywords[routeId] ?? ""}`)));
  for (const tool of visibleToolEntries.filter((entry) => entry.switchable)) {
    agentRoutes(tool.id).forEach((routeId) => pushCommand(routeCommand(routeId, tool.name, () => void switchTool(tool.id, routeId), tool.id)));
  }
  // 设置的各个分类（含缓存清理、Computer Use 等设置模式里的页面）都能搜到：「更新」「日志」「配置体检」……
  // 网关设置已在「网关」一组里，不重复列。
  const paletteRoutes = new Set(paletteCommands.map((command) => command.id.slice(command.id.indexOf(":") + 1)));
  for (const entry of settingsNavEntries(toolEntries.some((tool) => tool.id === "codex" && tool.switchable))) {
    if (entry.route !== "settings" && paletteRoutes.has(entry.route)) continue;
    const Icon = entry.icon;
    paletteCommands.push({
      id: `settings:${entry.key}`,
      group: t("设置"),
      label: entry.label,
      keywords: `settings ${entry.route} ${entry.key} ${entry.keywords ?? ""}`,
      searchLabels: entry.searchLabels,
      icon: <Icon className="h-4 w-4" />,
      run: (matchedLabel) => {
        setSettingsFocus(matchedLabel ? { label: matchedLabel } : null);
        if (entry.sections) setSettingsSections(entry.sections);
        void navigate(entry.route);
      },
    });
  }
  extensionPages.filter((page) => page.nav).forEach((page) => paletteCommands.push({
    id: `extension:${page.key}`,
    group: t("拓展"),
    label: page.title,
    keywords: `extension ${page.key}`,
    icon: <AppWindow className="h-4 w-4" />,
    run: () => openExtensionPage(page.key),
  }));
  paletteCommands.push(
    {
      id: "action:codex",
      group: t("操作"),
      label: codexAppRunning ? t("重启 Codex") : t("启动 Codex"),
      keywords: "codex restart launch",
      icon: <Rocket className="h-4 w-4" />,
      run: () => void (codexAppRunning ? actions.restart() : actions.launch()),
    },
    { id: "action:theme", group: t("操作"), label: theme === "dark" ? t("切换到浅色") : t("切换到深色"), keywords: "theme", icon: theme === "dark" ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />, run: actions.toggleTheme },
    // 界面语言切到明确目标，不再二元互切：三个语言各一条动作。
    { id: "action:language:zh", group: t("操作"), label: t("切换到简体中文"), keywords: "language 中文 chinese", icon: <Languages className="h-4 w-4" />, run: () => void setLanguage("zh") },
    { id: "action:language:zh-tw", group: t("操作"), label: t("切换到繁体中文"), keywords: "language 中文 chinese traditional", icon: <Languages className="h-4 w-4" />, run: () => void setLanguage("zh-TW") },
    { id: "action:language:en", group: t("操作"), label: t("切换到英文"), keywords: "language english", icon: <Languages className="h-4 w-4" />, run: () => void setLanguage("en") },
  );

  // 标题：Agent 自己的页面用 Agent 名字（页面在下面的胶囊里），设置模式用分类名，其余用页面名。
  const settingsEntries = settingsNavEntries(true);
  const settingsEntryKey = settingsModeRoutes.has(route) ? activeSettingsEntry(settingsEntries, route, settingsSections) : null;
  const agentPageGroups = agentTabGroups(navigationSections, routeTool, activeTool).flatMap((entry) => entry.routes);
  const onAgentPage = !isGlobalPage && !settingsModeRoutes.has(route) && agentPageGroups.length > 1;
  const pageTitle = route === "extension"
    ? activeExtensionPage?.title ?? t("拓展页面")
    : settingsEntryKey
      ? settingsEntries.find((entry) => entry.key === settingsEntryKey)?.label ?? routeTitle(route)
      : customizeRoutes.includes(route)
        ? t("工具与提示词")
        : onAgentPage
          ? routeTitle(route)
          : isLocalServiceRoute(route)
            ? t("本地服务")
            : routeTitle(navAliasRoute[route] ?? route);

  // 启动引导：两步向导挂在这里（切到设置模式也不卸载），进度卡投到侧栏底部（参照 Cursor 的 Getting Started 卡片）。
  const onboardingSetup = setupOpen && !setupChecking ? (
          <OnboardingSetup
            key={setupRun}
            open={wizardOpen}
            onOpenChange={setWizardOpen}
            cardSlot={setupSlot}
            relaySettings={settings ? normalizeSettings(settings.settings) : null}
            codexInstalled={overview ? overview.codex_app.status === "found" : null}
            codexRunning={codexAppRunning}
            launchPending={launchPending}
            codexEnhancementsEnabled={hasCodexEnhancements(settings)}
            onDismiss={closeSetup}
            onTour={() => { setWizardOpen(false); setTourOpen(true); }}
            onNavigate={(target, agent) => { if (agent) void switchTool(agent, target); else void navigate(target); }}
            onAddProvider={() => { setAddDirectProviderRequested(true); void switchTool("codex", "relay"); }}
            onLaunch={() => codexAppRunning ? restart() : launch()}
          />
        ) : null;

  const gatewayNavValue = useMemo(
    () => ({ openModelGroups: () => void navigateRef.current("gatewayRouting") }),
    [],
  );

  return (
    <GatewayNavContext.Provider value={gatewayNavValue}>
    <OpenAgentConfig.Provider value={(target) => { if (target.agent === "codex") setRelayCommonOpen(true); else setConfigTarget(target); }}>
    <div className={`shell ${theme}`}>
      <AppSidebar
        setupSlotRef={setSetupSlot}
        tools={visibleToolEntries}
        activeTool={activeTool}
        route={route}
        theme={theme}
        version={overview?.current_version ?? update?.currentVersion ?? ""}
        onOpenAgent={(toolId, destination) => void switchTool(toolId, destination ?? agentEntryRoute(toolId))}
        onNavigate={(next) => void navigate(next)}
        extensionPages={extensionPages}
        activeExtensionKey={route === "extension" ? extensionPageKey : null}
        onOpenExtensionPage={openExtensionPage}
        onToggleTheme={actions.toggleTheme}
        onOpenPalette={() => setPaletteOpen(true)}
        pendingUpdateVersion={update?.latestVersion && updateNotifications.current.shouldRemind(update) ? update.latestVersion : null}
        pendingUpdateReady={Boolean(update?.updateAvailable && update.latestVersion && (update.downloaded || (updateDownload?.version === update.latestVersion && updateDownload.state === "ready")))}
        pendingUpdateProgress={update?.latestVersion && updateDownload?.version === update.latestVersion && updateDownload.state === "downloading" ? (updateDownload.percent ?? -1) : null}
        onOpenUpdate={() => { if (update) setUpdatePrompt(update); }}
        settingsSections={settingsSections}
        onOpenSettings={(next, sections, matchedLabel) => {
          setSettingsFocus(matchedLabel ? { label: matchedLabel } : null);
          if (sections) setSettingsSections(sections);
          // 设置页里切分类只换显示的卡片，不再整页重读；各分类的数据在显示时读（见下方 effect）。
          if (next !== route) void navigate(next);
        }}
        onExitSettings={() => void navigate(safeReturnRoute(lastMainRoute.current, hiddenSidebarAgents))}
        codexRun={codexRun}
        claudeRun={claudeRun}
      />
      <CommandPalette commands={paletteCommands} onClose={() => setPaletteOpen(false)} open={paletteOpen} />
      {onboardingSetup}
      {legacyDisconnectOpen ? (
        <AgentDisconnectDialog
          agent={{ agent: "codex", name: "Codex" }}
          busy={disconnectBusy}
          onApply={async (previewToken) => {
            setDisconnectBusy(true);
            try {
              const result = await invoke<GatewayResult>("disable_gateway_binding", { agent: "codex", previewToken });
              await showNotice(result.status === "ok" ? t("已断开本地服务") : t("断开失败"), result.message, result.status === "ok" ? "ok" : "failed");
              await refreshSettings(true);
              if (result.status === "ok") await switchAfterDisconnect();
              return result.status === "ok";
            } catch (error) {
              await showNotice(t("断开失败"), String(error), "failed");
              return false;
            } finally {
              setDisconnectBusy(false);
            }
          }}
          // 没法逐项预览时（接入前没留下实时存档）：确认后完整切换到预览里写明的直连供应商。
          onFullSwitch={async (previewToken) => {
            setDisconnectBusy(true);
            try {
              const result = await invoke<GatewayResult>("disable_gateway_binding_full_switch", { agent: "codex", previewToken });
              publishGatewayPayload(result);
              await showNotice(result.status === "ok" ? t("已断开本地服务") : t("断开失败"), result.message, result.status === "ok" ? "ok" : "failed");
              await refreshSettings(true);
              if (result.status === "ok") await switchAfterDisconnect();
              return result.status === "ok";
            } catch (error) {
              await showNotice(t("断开失败"), String(error), "failed");
              return false;
            } finally {
              setDisconnectBusy(false);
            }
          }}
          onClose={() => {
            legacyDisconnectThen.current = null;
            setLegacyDisconnectOpen(false);
          }}
          onAddDirectProvider={() => setAddDirectProviderRequested(true)}
        />
      ) : null}
      {tourOpen && !wizardOpen ? <Suspense fallback={null}><OnboardingTour onClose={closeTour} /></Suspense> : null}
      <main className="workspace">
        {relayCommonOpen ? (
          <RelayCommonConfigScreen
            onSave={saveCommonTemplate}
            onDirtyChange={dirty => { dirtyPage.current = dirty ? "relayCommon" : null; }}
            onBack={() => { dirtyPage.current = null; setRelayCommonOpen(false); }}
          />
        ) : null}
        {/* 「请求」页的铺满布局（页签下面的日志卡占满剩余高度、整页不滚动）只给内置页面：拓展页面照普通页面排。
            切回内置页面时页签下面多一条「使用拓展页面」横幅，has-override-banner 给它单独留一行。 */}
        <section
          className={`screen ${isManagementScreen ? "management-screen" : ""} ${route === "requestLog" && !shownExtensionPage ? "request-log-screen" : ""} ${restorableOverride ? "has-override-banner" : ""}`.trim()}
          style={relayCommonOpen ? { display: "none" } : undefined}
          data-settings-mode={settingsModeRoutes.has(route) ? "true" : undefined}
          key={route}
          ref={screenRef}
          // 滚动后给吸顶的标题行加一条分隔线（macOS 无标题栏时标题行吸顶）；直接改 DOM 属性，不触发重渲染。
          onScroll={(event) => event.currentTarget.toggleAttribute("data-scrolled", event.currentTarget.scrollTop > 4)}
        >
          {/* macOS 没有系统标题栏时，这一行就是标题栏：空白处可拖动窗口、双击缩放（按钮不受影响）。 */}
          <header className="cx-page-head" data-tauri-drag-region="deep">
            <div className="cx-page-title">
              <h1 title={route === "extension" ? undefined : routeSubtitle(navAliasRoute[route] ?? route)}>{pageTitle}</h1>
            </div>
            <div className="topbar-actions">
              {/* data-topbar-actions：页面级操作的挂载点（TopbarActions / PageHeader），Claude 页把原版启动按钮 portal 进来。 */}
              <div className="topbar-page-actions" data-topbar-actions />
              {/* 「启动 / 重启 Codex」：只在 Codex 的页面里放在标题右侧（#2744 / #2745）；
                  其它页面靠侧栏 Codex 行常驻的播放键启动，停止也在那里。 */}
              {onCodexPage ? <CodexLaunchButton className="topbar-codex-launch" size="sm" state={codexLaunch} /> : null}
            </div>
          </header>
          {/* Agent 的页面在侧栏里它那一行下面。 */}
          <CustomizeTabs activeTool={activeTool} onNavigate={navigateFromTab} route={route} />
          {/* 「用量」「本地服务」的页签条和上面的胶囊一样放在页面内容之外：其中一页被拓展顶替时页签条照常显示，
              同组的其它页还能直接切过去；「此页由拓展提供 / 查看内置页面」的横幅跟着页面，在页签条下面。 */}
          {route === "gatewayUsage" || route === "requestLog" ? <UsageTabs onChange={navigateFromTab} value={route} /> : null}
          {isLocalServiceRoute(route) ? <LocalServiceTabs onChange={navigateFromTab} value={route} /> : null}
          {restorableOverride ? (
            <div className="extension-page-banner">
              <span>{tf("拓展「{0}」提供了这一页的替代页面", [restorableOverride.title])}</span>
              <Button size="sm" variant="ghost" onClick={() => setBuiltinPagesShown((current) => { const next = new Set(current); next.delete(route); return next; })}>{t("使用拓展页面")}</Button>
            </div>
          ) : null}
          {/* 按需加载的页面在这里等代码到位；不常用的页面才走这里，常用页不受影响。 */}
          {/* 某一页渲染出错时只兜住这一页：侧栏和其它页照常能用，换页自动恢复。 */}
          <PageErrorBoundary resetKey={route}>
          <Suspense fallback={<PageFallback />}>
          {extensionPageView ?? (<>
          {/* 「Codex 连接」一页：连接方式（经网关 / 直连）+ 直连供应商（可加入共享供应商）+ 高级（原「旧版代理设置」）。
              旧入口 relayEnvironment 在 navigate 里换成这一页并展开「高级」。 */}
          {route === "relay" ? (
            <RelayScreen
              addDirectProviderRequested={addDirectProviderRequested}
              onRequestedProviderOpened={() => setAddDirectProviderRequested(false)}
              initialEditRelayId={editCodexRelayId}
              onConsumedEditRelay={() => setEditCodexRelayId(null)}
              settings={settings}
              relayFiles={relayFiles}
              envConflicts={envConflicts}
              ccsProviders={ccsProviders}
              form={settingsForm}
              actions={actions}
              onComputerUse={() => void navigate("computerUse")}
              onOpenGateway={() => void navigate("gateway")}
              onManageGroups={() => void navigate("gatewayRouting")}
              onConnectGateway={() => void connectCodexGateway()}
              sharedConnecting={codexConnecting}
              onDisconnectGateway={(then) => {
                legacyDisconnectThen.current = then ?? null;
                setLegacyDisconnectOpen(true);
              }}
              onSwitchDirectFromGateway={(profileId) => void switchDirectFromGateway(profileId)}
              onSwitchChatgptDirect={switchChatgptDirect}
              advancedOpen={relayAdvancedOpen}
              connection={(
                <LegacyRelayGatewayHint
                  form={settingsForm}
                  connecting={codexConnecting}
                  onConnect={() => void connectCodexGateway()}
                  onDisconnect={() => setLegacyDisconnectOpen(true)}
                  onManageAgents={() => void navigate("gateway")}
                  onOpenGateway={() => void navigate("gateway")}
                />
              )}
              advanced={(
                <ProxySettingsScreen
                  dirty={settingsDirty}
                  form={settingsForm}
                  relayEnvironment={relayEnvironment}
                  onFormChange={setSettingsForm}
                  actions={actions}
                />
              )}
            />
          ) : null}
          {route === "multiLaunch" ? (
            <CodexMultiLaunchScreen
              form={settingsForm}
              instancesError={multiLaunchInstancesError}
              relayFiles={relayFiles}
              onOpenRelay={() => void navigate("relay")}
              actions={actions}
            />
          ) : null}
          {route === "requestLog" ? (
            <RequestLogScreen
              initialAgent={requestLogAgentFilter}
              initialFocus={requestLogFocus}
              onConsumeInitialAgent={() => { setRequestLogAgentFilter("all"); setRequestLogFocus({}); }}
            />
          ) : null}
          {route === "claude" ? (
            <ClaudeLocalizationScreen
              notify={actions.showMessage}
              onNavigate={(next) => void navigate(next)}
              onLocalStatus={(status) => {
                // 页面里启动 / 停止后，侧栏 Claude 行的播放键立刻跟着变，不用轮询。
                claudeLocalMemo.status = status;
                setClaudeLocalRun((current) => (sameClaudeRunState(current, status) ? current : status));
              }}
            />
          ) : null}
          {route === "claudePatch" ? <ClaudeLocalizationScreen mode="patch" onNavigate={(next) => void navigate(next)} /> : null}
          {/* Claude Code 与 Claude Desktop 的独立供应商页：各自管自己的开关、模型组与默认模型。 */}
          {route === "claudeProviders" || route === "claudeDesktopProviders" ? (
            <div className="claude-localization-page cx-page">
              <ClaudeProviders
                agent={route === "claudeDesktopProviders" ? "claude-desktop" : "claude"}
                notify={actions.showMessage}
                onEditCodexProvider={(relayId) => {
                  setEditCodexRelayId(relayId);
                  void switchTool("codex", "relay");
                }}
                onManageGroups={() => void navigate("gatewayRouting")}
              />
            </div>
          ) : null}
          {/* Codex 页签是完整的会话管理，其余页签是各 Agent 的会话列表。 */}
          {route === "sessions" ? <SessionAgentTabs hiddenAgents={hiddenSidebarAgents} onChange={setSessionTab} showGrok={grokVisible} value={sessionTab} /> : null}
          {route === "sessions" && sessionTab !== "codex" ? (
            <div className="mg-page gateway-page">
              <div className="mg-content gw-content">
                {sessionTab === "chatgpt" ? <ChatGptHistory key={historyScope} openUrl={openExternalUrl} /> : (
                  <SessionsView agent={sessionTab} hiddenAgents={hiddenSidebarAgents} notify={actions.showMessage} showGrok={grokVisible} reloadCodex={refreshChangedSessions} />
                )}
              </div>
            </div>
          ) : null}
          {route === "sessions" && sessionTab === "codex" ? (
            <ProjectSessionPage
              sessions={localSessions}
              readError={sessionReadError}
              initialFilter={localSessionFilter.current}
              onRefresh={(offset, filter) => {
                // 手动刷新和撤销自动清理也会改变「全部」里的数据。翻页和筛选则只读本页。
                if (offset === undefined && !filter) return refreshChangedSessions();
                return actions.refreshLocalSessions(false, offset ?? 0, filter);
              }}
              onFilterChange={updateLocalSessionFilter}
              onDelete={actions.deleteLocalSession}
              onDeleteMany={actions.deleteLocalSessions}
              onArchiveMany={actions.archiveLocalSessions}
              onListProjectSessions={actions.listProjectSessions}
              onListSourceGroupSessions={listSourceGroupSessions}
              onListSourcePage={listSessionSourcePage}
              sourceRules={settingsForm.sessionSourceRules ?? []}
              retentionPolicies={settingsForm.sessionRetentionPolicies ?? []}
              settingsRevision={settingsForm.revision}
              onSaveSourceRules={saveSessionSourceRules}
              onSaveRetentionPolicy={saveSessionRetentionPolicy}
              onPickFolder={async (title) => {
                try {
                  const selected = await open({ directory: true, multiple: false, title });
                  return typeof selected === "string" && selected.trim() ? selected : null;
                } catch (error) {
                  showNotice(t("移动会话"), stringifyError(error), "failed");
                  return null;
                }
              }}
              onRelocated={async (message, ok) => {
                showNotice(t("移动会话"), message, ok ? "ok" : "failed");
                await refreshChangedSessions();
              }}
              repairPanel={<SessionRepairPanel dirty={settingsDirty} form={settingsForm} providerSyncProgress={providerSyncProgress}
                sessionIndexRepairActive={sessionIndexRepairActive} sessionIndexRepairReport={sessionIndexRepairReport}
                sessionIndexRepairReportError={sessionIndexRepairReportError} providerSyncTargets={providerSyncTargets}
                selectedProviderSyncTarget={selectedProviderSyncTarget} onFormChange={setSettingsForm} actions={actions} />}
            />
          ) : null}
          {route === "context" ? (
            <McpPage
              mcpImportRevision={mcpImportRevision}
              imageSettingsRequested={imageSettingsRequested}
              onImageRequestHandled={() => setImageSettingsRequested(false)}
              entries={mcpPageEntries}
              installers={installers}
              managementAgents={managementAgents}
              onManagementAgentsChange={bindingsChanged}
              connected={connectedSkillAgents}
              onSave={(kind, id, body, options) => actions.applyContextEntry(settingsForm, kind, id, body, options)}
              onDelete={(entry) => actions.applyContextEntry(settingsForm, entry.kind, entry.id, null)}
              onRefresh={async () => { await Promise.all([actions.refreshLiveContextEntries(), actions.refreshRelayFiles()]); }}
              onImport={async (json) => Boolean(await actions.importMcpServersJson(settingsForm, json))}
              notify={actions.showMessage}
            />
          ) : null}
          {route === "skills" ? <SkillsPage key={bindingsRevision} managementAgents={managementAgents} onManagementAgentsChange={bindingsChanged} notify={actions.showMessage} connected={connectedSkillAgents} installers={installers} /> : null}
          {route === "prompts" ? <PromptsPage notify={(message, status) => void actions.showMessage(t("提示词"), message, status)} onDirtyChange={onPromptDirtyChange} /> : null}
          {route === "weixin" ? (
            <WeixinConnectScreen
              form={settingsForm}
              status={weixinStatus}
              qr={weixinQr}
              qrLoading={weixinQrLoading}
              sessions={recentWeixinSessions}
              onFormChange={setSettingsForm}
              autoSave={<SettingsAutoSave dirty={settingsDirty} form={settingsForm} actions={actions} />}
              onQrLogin={beginWeixinQrLogin}
              onStart={() => void startWeixinConnect()}
              onStop={() => void stopWeixinConnect()}
              onChooseWorkDir={() => void chooseWeixinPath("workDir")}
              onChooseCodexPath={() => void chooseWeixinPath("codexPath")}
              onUseDesktopCodexCli={() => void useDesktopCodexCli()}
              onOpenQr={(url) => void openExternalUrl(url)}
              onCopyQr={(url) => void copyText(url, t("微信登录链接已复制。"))}
            />
          ) : null}
          {/* 旧的 dreamSkin 路由（皮肤急救）并进了「启动急救」页；navigate 会把它改写成 enhance，这里兜底。 */}
          {route === "enhance" || route === "dreamSkin" ? (
            <EnhanceScreen
              dirty={settingsDirty}
              form={settingsForm}
              onFormChange={setSettingsForm}
              settings={settings}
              launchPending={launchPending}
              skinRestartPending={dreamSkinRestartPending}
              actions={actions}
            />
          ) : null}
          {route === "userScripts" ? <UserScriptsScreen host="codex" settings={settings} market={scriptMarket} onOpenRescue={() => void navigate("enhance")} onOpenPluginMarket={() => void switchTool("codex", "pluginMarket")} onOpenClaude={() => void switchTool("claude-desktop", "claude")} actions={actions} managerPages={extensionPages} managerPageConflicts={pageOverrideConflicts} /> : null}
          {route === "claudeExtensions" ? <UserScriptsScreen host="claude" settings={settings} market={scriptMarket} onOpenRescue={() => void navigate("enhance")} onOpenPluginMarket={() => void switchTool("codex", "pluginMarket")} onOpenClaude={() => void switchTool("claude-desktop", "claude")} actions={actions} managerPages={extensionPages} managerPageConflicts={pageOverrideConflicts} /> : null}
          {route === "pluginMarket" ? (
            <PluginMarketScreen
              configEntries={pluginConfigEntries}
              onInstalledChanged={async () => {
                const [common, live] = await Promise.allSettled([
                  syncExternalSettings(true), actions.refreshLiveContextEntries(),
                ]);
                if (common.status === "rejected" || live.status === "rejected" || !isSuccessStatus(live.value?.status)) {
                  throw new Error(t("插件配置刷新失败，请重试。"));
                }
              }}
              onOpenExtensions={() => void navigate("userScripts")}
              onSaveConfig={(id, body, options) => actions.applyContextEntry(settingsForm, "plugin", id, body, options)}
            />
          ) : null}
          {route === "home" ? (
            <HomeScreen
              ads={ads}
              actions={actions}
              tools={visibleToolEntries}
              codexRunning={codexAppRunning}
              launchPending={launchPending}
              onLaunchCodex={() => void (codexAppRunning ? restart() : launch())}
              onNavigate={(next, range) => {
                setInitialUsageRange(range);
                void navigate(next);
              }}
              onOpenAgent={(agent, destination) => void switchTool(agent, destination ?? agentEntryRoute(agent))}
              autoTakeover={autoTakeover}
              autoTakeoverOn={settings ? autoTakeoverOn : null}
              watcherEnabled={watcher ? Boolean(watcher.enabled) : null}
            />
          ) : null}
          {route === "agentCache" ? <AgentCachePanel /> : null}
          {route === "agentCollaboration" ? <AgentCollaborationPage /> : null}
          {route === "computerUse" ? <ComputerUsePage /> : null}
          {route === "remoteControl" ? <RemoteControlPage running={codexAppRunning} pending={launchPending} onConnect={() => codexAppRunning ? restart() : launch()} /> : null}
          {route === "hub" ? (
            <HubOverview
              codex={{ running: codexAppRunning, providerName: toolEntries.find((entry) => entry.id === "codex")?.activeRelayName ?? null }}
              notify={actions.showMessage}
              onNavigate={(next) => void navigate(next)}
              onOpenAgent={(agent) => void switchTool(agent, agentHomeRoute[agent] ?? "relay")}
            />
          ) : null}
          {gatewayTabByRoute[route] ? (
            <GatewayPage
              initialUsageRange={initialUsageRange}
              onOpenImageSettings={() => { setImageSettingsRequested(true); void navigate("context"); }}
              extraSettings={
                // 这块和设置页同一个按需加载的模块：网关页已经显示出来了，等它时不再把整页换成占位。
                <Suspense fallback={null}>
                  <SharedServiceSettings
                    autoSave={<SettingsAutoSave dirty={settingsDirty} form={settingsForm} actions={actions} />}
                    embedded
                    form={settingsForm}
                    onFormChange={setSettingsForm}
                    overview={overview}
                  />
                </Suspense>
              }
              extraSections={
                <Suspense fallback={null}>
                  <WebSearchSettingsPanel form={settingsForm} onFormChange={setSettingsForm} focusRequested={focusSearch} onFocused={() => setFocusSearch(false)} />
                  <RequestRetrySettings form={settingsForm} onFormChange={setSettingsForm} />
                </Suspense>
              }
              codexRun={codexRun}
              notify={actions.showMessage}
              onOpenCodexProviderSettings={(addDirectProvider) => {
                if (addDirectProvider) setAddDirectProviderRequested(true);
                void switchTool("codex", "relay");
              }}
              onManageProviders={(agent) => {
                if (agent === "claude-desktop") void switchTool("claude-desktop", "claudeDesktopProviders");
                else if (agent === "claude") void switchTool("claude", "claudeProviders");
                else void switchTool("codex", "relay");
              }}
              onTabChange={(tab) => void navigate(gatewayRouteByTab[tab])}
              tab={gatewayTabByRoute[route]}
            />
          ) : null}
          {route === "settings" || route === "agentSettings" ? (
            <AppSettingsFocus focus={settingsFocus} onDone={() => setSettingsFocus(null)} watcherReady={watcher !== null} />
          ) : null}
          {route === "agentSettings" ? (
            // 设置与安装维护合在一页：左侧分类目录，右侧限宽列表。
            <div className="settings-page codex-settings-page">
              <div className="sectioned-body">
                {/* 常用的在上：应用与入口、开机启动、自动接管；额外启动参数和手动启动收进最后的「高级」。 */}
                <MaintenanceScreen
                  overview={overview}
                  launchPending={launchPending}
                  watcher={watcher}
                  autoTakeover={autoTakeover}
                  settings={settings}
                  launchForm={launchForm}
                  onLaunchFormChange={setLaunchForm}
                  actions={actions}
                  advanced={(
                    <AgentSettingsScreen
                      dirty={settingsDirty}
                      form={settingsForm}
                      onFormChange={setSettingsForm}
                      actions={actions}
                    />
                  )}
                />
              </div>
            </div>
          ) : null}
          {route === "settings" ? (
            // 设置与关于合在一页：左侧分类目录，右侧限宽。
            <div className="settings-page app-settings-page">
              {/* 一个分类一页：只渲染侧栏选中分类的卡片，日志、诊断、配置体检也只在显示时才读。 */}
              <div className="sectioned-body">
                <GlobalSettingsScreen
                  sections={settingsSections}
                  onOpenSetup={() => {
                    // 重新走一遍启动引导：换 key 让向导从第一步开始；进度卡在主侧栏里，先回到进设置前的页面。
                    setSetupRun((run) => run + 1);
                    setSetupOpen(true);
                    setWizardOpen(true);
                    void navigate(safeReturnRoute(lastMainRoute.current, hiddenSidebarAgents));
                  }}
                  onOpenTour={() => {
                    // 导览高亮的是主侧栏里的入口，设置模式的侧栏里没有：先回到进设置前的页面再开始，点了马上能看到。
                    void navigate(safeReturnRoute(lastMainRoute.current, hiddenSidebarAgents));
                    setTourOpen(true);
                  }}
                  dirty={settingsDirty}
                  form={settingsForm}
                  onFormChange={setSettingsForm}
                  settings={settings}
                  theme={theme}
                  themePreference={themePreference}
                  actions={actions}
                  onOpenAgentSettings={() => void (async () => {
                    if (activeTool !== "codex") await switchTool("codex");
                    await navigate("agentSettings");
                  })()}
                />
                <AboutScreen
                  sections={settingsSections}
                  form={settingsForm}
                  onFormChange={setSettingsForm}
                  overview={overview}
                  update={update}
                  updateSettingsPending={
                    (settingsForm.updateChannel || "stable") !== (settings?.settings.updateChannel || "stable") ||
                    (settingsForm.updateDownloadMirror ?? "") !== (settings?.settings.updateDownloadMirror ?? "")
                  }
                  updateDownload={updateDownload}
                  updateInstallProgress={updateInstallProgress}
                  logs={logs}
                  diagnostics={diagnostics}
                  actions={actions}
                />
              </div>
            </div>
          ) : null}
          </>)}
          </Suspense>
          </PageErrorBoundary>
        </section>
      </main>
      {managingAgents && installerDrawer}
      {updatePrompt && !wizardOpen && !tourOpen ? (
        <UpdateDialog
          update={updatePrompt}
          downloaded={Boolean(updatePrompt.downloaded || (updateDownload?.version === updatePrompt.latestVersion && updateDownload?.state === "ready"))}
          progress={updateInstallProgress}
          onClose={closeUpdatePrompt}
          onSkipVersion={() => {
            if (updatePrompt.latestVersion) void skipUpdateVersion(updatePrompt.latestVersion);
          }}
          onMuteToday={() => {
            updateNotifications.current.muteToday();
            setUpdatePrompt(null);
          }}
          onUpdate={() => void performUpdate(updatePrompt)}
          onOpenUrl={(url) => void openExternalUrl(url)}
        />
      ) : null}
      {publishExtensionId ? (
        <Suspense fallback={null}>
          <ExtensionPublishDialog key={publishExtensionId} id={publishExtensionId} onClose={() => {
            setPublishExtensionId("");
            void refreshUserScriptInventory();
          }} onOpenUrl={(url) => void openExternalUrl(url)} />
        </Suspense>
      ) : null}
      {notice ? (
        <NoticeDialog
          key={`${notice.title}-${notice.message}-${notice.status ?? ""}`}
          notice={notice}
          onClose={() => setNotice(null)}
        />
      ) : null}
      <AppDialogHost />
      {configTarget ? <AgentConfigDialog key={configTarget.agent} {...configTarget} onClose={() => setConfigTarget(null)} /> : null}
      {liveConflictDialog ? (
        <LiveConflictDialog
          profileName={liveConflictDialog.profileName}
          onChoose={(choice) => {
            liveConflictDialog.resolve(choice);
            setLiveConflictDialog(null);
          }}
        />
      ) : null}
      {sessionIndexCleanupDialog ? (
        <SessionIndexCleanupDialog
          request={sessionIndexCleanupDialog}
          onCancel={() => {
            sessionIndexCleanupDialog.resolve(null);
            setSessionIndexCleanupDialog(null);
          }}
          onConfirm={(selectedIds) => {
            sessionIndexCleanupDialog.resolve(selectedIds);
            setSessionIndexCleanupDialog(null);
          }}
        />
      ) : null}
      {pendingProviderImport ? (
        <PendingProviderImportDialog
          request={pendingProviderImport.request}
          onConfirm={() => void confirmPendingProviderImport()}
          onDismiss={() => void dismissPendingProviderImport()}
        />
      ) : null}
      {pendingResourceImport ? (
        <ResourceImportDialog
          key={pendingResourceImport.fingerprint}
          busy={resourceImportBusy}
          pending={pendingResourceImport}
          onConfirm={(options) => void confirmPendingResourceImport(options)}
          onDismiss={() => void dismissPendingResourceImport()}
        />
      ) : null}
      {pendingDreamSkinCommunity ? (
        <DreamSkinCommunityLinkDialog
          installPending={dreamSkinCommunityInstalling}
          versionId={pendingDreamSkinCommunity}
          onConfirm={() => void confirmPendingDreamSkinCommunity()}
          onDismiss={() => void dismissPendingDreamSkinCommunity()}
        />
      ) : null}
      {pendingExtensionPrepared ? (
        <Suspense fallback={null}>
          <CommunityInstallDialog
            key={pendingExtensionPrepared.token}
            initialEnabled={settings?.user_scripts?.scripts?.find((script) =>
              script.key === `user:${pendingExtensionPrepared.id}` &&
              script.package?.repo?.toLowerCase() === pendingExtensionPrepared.repo.toLowerCase()
            )?.enabled}
            onCancel={cancelPendingExtensionInstall}
            onInstall={(enable) => void confirmPendingExtensionInstall(enable)}
            prepared={pendingExtensionPrepared}
          />
        </Suspense>
      ) : null}
    </div>
    </OpenAgentConfig.Provider>
    </GatewayNavContext.Provider>
  );
}

// 供应商编辑纯函数依赖的默认设置与上下文全选（见 relay-profile-editing.ts）。
configureRelayProfileEditing({
  defaultRelayBaseUrl: () => defaultSettings.relayBaseUrl,
  defaultRelayProfiles: () => defaultSettings.relayProfiles,
  contextSelectionForAllEntries,
});
