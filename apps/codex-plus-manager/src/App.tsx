import { invoke } from "@tauri-apps/api/core";
import { emit, listen } from "@tauri-apps/api/event";
import { open, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { Languages, Moon, Rocket, Sun, AppWindow } from "lucide-react";
import { loadCachedAds, saveCachedAds } from "./ads-cache";
import { setSponsorAds } from "./sponsor-store";
import { keepUserScriptRuntime, managerExtensionPages, managerPageOverrideConflicts, managerPageOverrides, type ManagerExtensionPage } from "./extension-manager-pages";
import { Suspense, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore, type SetStateAction } from "react";
import { Badge as UiBadge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { mergeRotatedAuthContents, rebaseSettingsEdits } from "./settings-rebase";
import { contextEntriesByKind, dedupeContextEntryList, type CodexContextEntries, type CodexContextEntry, type ContextKind } from "./context-config-text";
import { MAIN_WINDOW_READY_EVENT, parseTrayRequest, TRAY_REQUEST_EVENT, TRAY_RESULT_EVENT, type TrayRequest, type TrayResult } from "./tray-panel-model";
import { AppDialogHost, appConfirm } from "./app-dialog";
import type { Prepared as PreparedCommunityExtension } from "./CommunityExtensionsPanel";
import { GatewayNavContext, getGatewayState, publishGatewayPayload, subscribeGatewayState } from "./gateway-store";
import { CommandPalette, type PaletteCommand } from "./CommandPalette";
import { SessionsView, sessionDeleteSucceeded } from "./AgentSessions";
import { agentModels, bindingFromDraft, connectedAgents, draftFromBinding, maskAccountName, payloadForAgent, validateDraft, type GatewayPayload, type GatewayResult } from "./gateway-model";
import type { NativeAuthResult } from "./native-auth-model";
import { ChatGptHistory } from "./ChatGptHistory";
import { chatHistoryScope, switchChatHistoryScope } from "./chatgpt-history";
import { SessionAgentTabs, type SessionTab } from "./SessionAgentTabs";
import { UsageTabs, onOpenRequestLog, type RequestLogFocus } from "./UsageTabs";
import { LocalServiceTabs } from "./LocalServiceTabs";
import { agentTabGroups, pageVisibleForTool } from "./page-groups";
import { keepIfSame, usePolling } from "./use-polling";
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
import type { ExtensionHost } from "./extension-host-model";
import { UPDATE_CHECK_INTERVAL_MS, UpdateNotifications, updatePreferencesFrom } from "./update-notification";
import { McpPage } from "./ManagementPages";
import { useSkillInstallers } from "./SkillInstaller";
import { ProjectSessionPage } from "./ProjectSessionPage";
import { sameLocalSessionFilter, type ListSourceGroupSessionsRequest, type LocalSessionFilter, type SessionSourceRule } from "./management-model";
import { managerNavigationDestination, type ManagerNavigationIntent } from "./enhancement-navigation";
import { shouldBackfillRelayProfileBeforeSwitch } from "./relay-live-files";
import {
  providerSyncStreamPercent,
  resolveProviderSyncCompletion,
  type ProviderSyncStreamProgress,
} from "./provider-sync-flow";
import { preferredProviderSyncTarget } from "./provider-sync-target";
import { resolveLaunchStatus, launchCompletionNotice, classifyCodexExitNotice } from "./launch-status";
import type { DreamSkinCommunityResult, DreamSkinRuntimeResult } from "./dream-skin";
import { subscribeLanguage, getLanguage, t, tf, setLanguage } from "@/i18n";
import { relayProfileSwitchValidation, isAggregateRelayProfile, activeRelayProfile, configureRelayProfileEditing, createRelayProfile, syncLegacyRelayFields } from "./relay-profile-editing";
import { webSearchSettingsIssue } from "./web-search-settings";
import {
  applyResolvedTheme,
  loadThemePreference,
  resolveTheme,
  storeThemePreference,
  syncMainWindowTheme,
  systemPrefersDark,
  toggledThemePreference,
  watchSystemTheme,
  type ThemePreference,
} from "./theme-mode";
import { coordinateMainWindowReady } from "./main-window-ready";
import { waitInitialDisplayReady } from "./DisplaySettings";
import {
  multiLaunchInstanceFailure,
  multiLaunchInstanceIsMain,
  multiLaunchInstanceLabel as formatMultiLaunchInstanceLabel,
  multiLaunchInstanceRunning,
  multiLaunchInstanceVisible,
  restoreWindowRequest,
  type MultiLaunchInstance,
} from "./multi-launch-model";
import type {
  Actions,
  AdsResult,
  AutoSaveOutcome,
  AutoTakeoverResult,
  BackendSettings,
  CcsProvidersResult,
  ClaudeLocalStatus,
  CommandResult,
  DiagnosticsResult,
  EnvConflict,
  EnvConflictsResult,
  ExtractRelayCommonConfigResult,
  LiveConflictResolution,
  LiveContextEntriesResult,
  LocalSession,
  LocalSessionsResult,
  LogsResult,
  McpImportPreviewResult,
  MultiLaunchInstancesResult,
  NoticeAction,
  NoticeState,
  OverviewResult,
  ProviderDoctorResult,
  ProviderImportRequest,
  ProviderSyncPayload,
  ProviderSyncProgress,
  ProviderSyncTargetsResult,
  RelayEnvironmentResult,
  RelayFilesResult,
  RelayProfile,
  ScriptMarketResult,
  SessionIndexCleanupCandidate,
  SessionIndexRepairReport,
  SettingsPayload,
  SettingsResult,
  SaveSessionSourceRulesResult,
  SaveSessionRetentionPolicyResult,
  SessionRetentionPolicyInput,
  Status,
  TaskProgress,
  Theme,
  ToolEntry,
  UpdateDownloadState,
  UpdateResult,
  UserScriptInventory,
  WatcherResult,
  WeixinConnectStatusResult,
  WeixinQrResult,
} from "./app-types";
import {
  CODEX_GATEWAY_RELAY_ID,
  claudeLocalizationMemo,
  claudeLocalMemo,
  contextEntriesFromSettings,
  contextSelectionForAllEntries,
  defaultSettings,
  enhancementPlatform,
  isSuccessStatus,
  normalizeSettings,
  SettingsAutoSave,
  statusClass,
  statusLabel,
  stringifyError,
  webSearchSettingsValidationMessage,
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
import {
  ResourceImportDialog,
  type PendingResourceImportPayload,
  type ResourceImportConfirmOptions,
} from "./ResourceImportDialog";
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

// 不常用的页面按需加载（首页、侧栏、Codex 连接 / 多开 / 会话 / MCP 等常用页仍随主界面一起加载）。
const GatewayPage = lazyNamed(() => import("./GatewayPage"), "GatewayPage");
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

async function extensionCommunityRequest<T = Record<string, unknown>>(action: string, params?: Record<string, unknown>): Promise<T> {
  const mod = await import("./CommunityExtensionsPanel");
  return mod.request<T>(action, params);
}

/// 多开启动后轮询「就绪/失败」结论的节奏：worker 最长等 90 秒就绪，这里给到 2 分钟。
const MULTI_LAUNCH_POLL_INTERVAL_MS = 3000;
const MULTI_LAUNCH_POLL_TIMEOUT_MS = 120_000;

type PendingDreamSkinCommunityResult = CommandResult<{ versionId: string }>;

/// activate_installed_dream_skin_theme（dream_skin_bridge.rs）的结果：需要重启 Codex 才完整切换时 savedForNextLaunch 为 true。
type DreamSkinInstalledThemeActivationResult = CommandResult<{ savedForNextLaunch?: boolean }>;

type LaunchCommandResult = CommandResult<{
  launchStartedAtMs?: number;
  nativeBrowserRestoreFailed?: boolean;
}>;

type MultiLaunchResult = CommandResult<{
  /** 实例已在运行、本次没有重新写入供应商配置（需要「重启」才生效）。 */
  alreadyRunning?: boolean;
  instanceId?: string;
  profileId?: string;
  pid?: number;
  debugPort?: number;
  helperPort?: number;
  codexHome?: string;
  sqliteHome?: string;
  userDataDir?: string;
  appPath?: string;
}>;

type ToolsResult = {
  status: string;
  message: string;
  tools: ToolEntry[];
  activeTool: string;
};

/** apply_context_entry：saved 是保存后的设置，liveEntries 是同步后 live config.toml 里的条目（失败的那一步之后为 null）。 */
type AppliedContextEntryResult = CommandResult<{
  saved: SettingsPayload | null;
  liveEntries: CodexContextEntries | null;
}>;

type DesktopCodexCliResult = CommandResult<{
  path: string | null;
}>;

type RelayResult = CommandResult<{
  authenticated: boolean;
  authSource: string;
  accountLabel: string | null;
  configPath: string;
  configured: boolean;
  requiresOpenaiAuth: boolean;
  hasBearerToken: boolean;
  backupPath: string | null;
}>;

type RelayPayload = Omit<RelayResult, "status" | "message">;

type DeleteLocalSessionsResult = CommandResult<{
  results: Array<{ sessionId: string; title: string; deleted: boolean; message: string }>;
  succeeded: number;
  failed: number;
  undoToken: string | null;
}>;

type DeleteLocalSessionResult = CommandResult<{
  status: string;
  session_id: string;
  message: string;
  undo_token: string | null;
  backup_path: string | null;
}>;

type ContextEntriesResult = CommandResult<{
  settings: BackendSettings;
  entries: CodexContextEntries;
}>;

type RelaySwitchResult = CommandResult<{
  settings: BackendSettings;
  settingsPath: string;
  user_scripts: unknown;
  relay: RelayPayload;
  /** 实时配置 endpoint 被外部改过而停下时才有（#2666）。 */
  liveConflict?: { profileId: string; profileName: string };
}>;

type SettingsBackfillResult = CommandResult<{
  settings: BackendSettings;
  liveConflict?: boolean;
}>;

type RelayProfileTestResult = CommandResult<{
  httpStatus: number;
  endpoint: string;
  responsePreview: string;
  protocolValid: boolean;
  completionStatus: "completed" | "incomplete" | "failed";
}>;

type RelayProfileModelsResult = CommandResult<{
  models: string[];
  endpoint: string;
}>;

type PendingProviderImportResult = CommandResult<{
  pending: ProviderImportRequest | null;
  /** pending 文件内容的指纹，确认 / 取消时带回。 */
  fingerprint?: string | null;
}>;

type PendingProviderImport = { request: ProviderImportRequest; fingerprint: string };

function pendingProviderImportFromResult(result: { pending: ProviderImportRequest | null; fingerprint?: string | null }): PendingProviderImport | null {
  return result.pending ? { request: result.pending, fingerprint: result.fingerprint ?? "" } : null;
}

type RemoveEnvConflictsResult = CommandResult<{
  removed: Array<{
    name: string;
    removedProcess: boolean;
    removedUser: boolean;
  }>;
  backupPath: string | null;
  remaining: EnvConflict[];
}>;

type SessionIndexCleanupPreviewPayload = {
  snapshotSha256: string;
  candidates: SessionIndexCleanupCandidate[];
};

type SessionIndexCleanupApplyPayload = {
  prunedEntries?: number;
  backupDir?: string | null;
};

type UpdateStage = "downloading" | "writing" | "launching";

type UpdateProgressEvent = {
  stage: UpdateStage;
  downloadedBytes: number;
  totalBytes: number | null;
  percent: number | null;
  elapsedMs: number;
};

type InstallResult = CommandResult<{
  silent_shortcut: { installed: boolean; path: string | null };
  management_shortcut: { installed: boolean; path: string | null };
}>;

function providerSyncProgressMessage(result: CommandResult<ProviderSyncPayload>): string {
  const changed = result.changedSessionFiles ?? 0;
  const rows = result.sqliteRowsUpdated ?? 0;
  const insertedCatalogRows = result.sqliteCatalogRowsInserted ?? 0;
  const removedCatalogRows = result.sqliteCatalogRowsRemoved ?? 0;
  const pruned = result.prunedSessionIndexEntries ?? 0;
  const target = result.targetProvider || t("当前 provider");
  const skipped = result.skippedLockedRolloutFiles?.length ?? 0;
  const prunedText = pruned ? tf("，清理 {0} 条失效任务索引", [pruned]) : "";
  const skippedText = skipped ? tf("，跳过 {0} 个占用文件", [skipped]) : "";
  const catalogText = insertedCatalogRows ? tf("，补齐 {0} 条侧边栏索引", [insertedCatalogRows]) : "";
  const catalogCleanupText = removedCatalogRows
    ? tf("，清理 {0} 条误列的子任务侧边栏索引", [removedCatalogRows])
    : "";
  return tf("已同步到 {0}：修复 {1} 个会话文件，更新 {2} 行数据库索引{3}{4}{5}{6}。", [
    target,
    changed,
    rows,
    catalogText,
    catalogCleanupText,
    prunedText,
    skippedText,
  ]);
}

function syncMarketInstalledState(current: ScriptMarketResult | null, userScripts: UserScriptInventory): ScriptMarketResult | null {
  if (!current) return current;
  const installed = new Map(
    (userScripts.scripts ?? [])
      .filter((script) => script.market_id)
      .map((script) => [script.market_id || "", script.version || ""]),
  );
  return {
    ...current,
    user_scripts: userScripts,
    market: {
      ...current.market,
      scripts: current.market.scripts.map((script) => {
        const installedVersion = installed.get(script.id) || "";
        return {
          ...script,
          installed: Boolean(installedVersion),
          installedVersion,
          updateAvailable: Boolean(installedVersion) && installedVersion !== script.version,
        };
      }),
    },
  };
}

type StartupResult = CommandResult<{
  showUpdate: boolean;
}>;

const MANAGER_NAVIGATION_EVENT = "manager-navigation-requested";
/** 后端存下网页导入 / 一键换肤待确认项后发出（`src-tauri/src/lib.rs`）。 */
const PENDING_IMPORT_CHANGED_EVENT = "manager-pending-import-changed";
/** 窗口聚焦触发的概览刷新最短间隔。 */
const FOCUS_REFRESH_MIN_INTERVAL_MS = 5_000;
/** 轻量检查 Codex 进程是否还在的间隔（只在管理器窗口可见时查）。 */
const codexRunningPollMs = 5_000;

export function App() {
  const [configTarget, setConfigTarget] = useState<ConfigTarget | null>(null);
  const language = useSyncExternalStore(subscribeLanguage, getLanguage, getLanguage);
  const [themePreference, setThemePreference] = useState<ThemePreference>(() => loadThemePreference());
  const [systemDark, setSystemDark] = useState(() => systemPrefersDark());
  const theme: Theme = resolveTheme(themePreference, systemDark);
  const [route, setRouteState] = useState<Route>(() => loadInitialRoute());
  // 启动后空闲时把按需加载的页面代码预先读进来：第一次切到这些页面也不用等（见 lazy-page.tsx）。
  useEffect(() => preloadLazyPages(), []);
  // 轮询、事件回调里读当前页用（闭包里的 route 可能是旧的）。
  const routeRef = useRef(route);
  routeRef.current = route;
  /** 合并后的「设置」页里要滚到的分组（原来跳「关于」的地方滚到版本与更新、日志）。 */
  const [settingsFocus, setSettingsFocus] = useState<string | null>(() => initialSettingsFocus());
  /** 设置模式里整体设置页当前显示的卡片（一个分类一页）；深链到某张卡片时换到它所在的分类。 */
  const [settingsSections, setSettingsSections] = useState<string[]>(() => settingsSectionsFor(initialSettingsFocus() ?? "app-settings-general"));
  /** 从旧的「旧版代理设置」入口进来：「连接与供应商」页直接展开「高级」。 */
  const [relayAdvancedOpen, setRelayAdvancedOpen] = useState(() => initialPreviewRoute() === "relayEnvironment");
  const [relayCommonOpen, setRelayCommonOpen] = useState(false);
  /** 通用配置页有没保存的修改：侧栏切页离开前先确认，不悄悄丢掉草稿。 */
  const relayCommonDirty = useRef(false);
  const setRoute = useCallback((next: Route) => {
    const leave = () => {
      relayCommonDirty.current = false;
      setRelayCommonOpen(false);
      setRouteState(next);
    };
    if (!relayCommonDirty.current) {
      leave();
      return;
    }
    void appConfirm(t("有未保存的修改，确定放弃吗？"), { title: t("放弃修改"), confirmText: t("放弃"), danger: true })
      .then(discard => { if (discard) leave(); });
  }, []);
  /** 进设置模式前停的页面：侧栏「返回」回到这里。 */
  const lastMainRoute = useRef<Route>("home");
  const [notice, setNotice] = useState<NoticeState | null>(null);
  const [liveConflictDialog, setLiveConflictDialog] = useState<{
    profileName: string;
    resolve: (choice: LiveConflictResolution | null) => void;
  } | null>(null);
  const [sessionIndexCleanupDialog, setSessionIndexCleanupDialog] = useState<{
    candidates: SessionIndexCleanupCandidate[];
    resolve: (selectedIds: string[] | null) => void;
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
  const [weixinStatus, setWeixinStatus] = useState<WeixinConnectStatusResult | null>(null);
  const [weixinQr, setWeixinQr] = useState<WeixinQrResult | null>(null);
  const [relayFiles, setRelayFiles] = useState<RelayFilesResult | null>(null);
  const [envConflicts, setEnvConflicts] = useState<EnvConflictsResult | null>(null);
  const [relayEnvironment, setRelayEnvironment] = useState<RelayEnvironmentResult | null>(null);
  const [ccsProviders, setCcsProviders] = useState<CcsProvidersResult | null>(null);
  const [pendingProviderImport, setPendingProviderImport] = useState<PendingProviderImport | null>(null);
  const [pendingResourceImport, setPendingResourceImport] = useState<PendingResourceImportPayload | null>(null);
  const [resourceImportBusy, setResourceImportBusy] = useState(false);
  const [localSessions, setLocalSessions] = useState<LocalSessionsResult | null>(null);
  const localSessionsRef = useRef(localSessions);
  localSessionsRef.current = localSessions;
  const [liveContextEntries, setLiveContextEntries] = useState<CodexContextEntries | null>(null);
  const [logs, setLogs] = useState<LogsResult | null>(null);
  const [diagnostics, setDiagnostics] = useState<DiagnosticsResult | null>(null);
  const [watcher, setWatcher] = useState<WatcherResult | null>(null);
  // 皮肤界面已移到 Codex 里；管理器只留网页一键换肤确认和「恢复默认皮肤」急救入口。
  const [pendingDreamSkinCommunity, setPendingDreamSkinCommunity] = useState("");
  const [dreamSkinCommunityInstalling, setDreamSkinCommunityInstalling] = useState(false);
  const dreamSkinCommunityInstallingRef = useRef(false);
  const [dreamSkinRestartPending, setDreamSkinRestartPending] = useState(false);
  const [pendingExtensionPrepared, setPendingExtensionPrepared] = useState<PreparedCommunityExtension | null>(null);
  const pendingExtensionBusyRef = useRef(false);
  const [update, setUpdate] = useState<UpdateResult | null>(null);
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
  // 「会话」页默认看所有 Agent；切到 Codex 页签才是带删除 / 归档 / 修复的完整会话管理。
  // 会话页默认看 Codex 的完整会话管理（删除、归档、移动、撤销都在这里）。
  const [sessionTab, setSessionTab] = useState<SessionTab>("codex");
  const [recoveryRefreshRequest, setRecoveryRefreshRequest] = useState(0);
  /** 请求日志打开时的 Agent 过滤（从别的页面带着 Agent 跳过去时设置，用一次就清掉）。 */
  const [requestLogAgentFilter, setRequestLogAgentFilter] = useState<"all" | "codex" | "claude" | "grok">("all");
  const [requestLogFocus, setRequestLogFocus] = useState<RequestLogFocus>({});
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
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
  const [updatePrompt, setUpdatePrompt] = useState<UpdateResult | null>(null);
  const updateNotifications = useRef(new UpdateNotifications());
  const updateCheckPending = useRef<{ manual: boolean } | null>(null);
  const updateInstallPending = useRef(false);
  // 更新提醒偏好以已保存的设置为准；草稿里的开关等自动保存落盘后才生效。
  const savedUpdateChannel = useRef<string | null>(null);
  useEffect(() => {
    if (!settings) return;
    updateNotifications.current.setPreferences(updatePreferencesFrom(settings.settings));
    const channel = settings.settings.updateChannel || "stable";
    // 切换通道后，不再展示、复用或自动下载旧通道的检查结果。
    if (savedUpdateChannel.current !== null && savedUpdateChannel.current !== channel) {
      updateCheckPending.current = null;
      setUpdate(null);
      setUpdatePrompt(null);
    }
    savedUpdateChannel.current = channel;
  }, [settings]);
  const [updateDownload, setUpdateDownload] = useState<UpdateDownloadState | null>(null);
  const updateDownloadPending = useRef<string | null>(null);
  /** 正在进行的后台下载：点「安装」时先等它下完，不再并行下第二份（两份同时写同一个文件会坏）。 */
  const updateDownloadPromise = useRef<Promise<void> | null>(null);
  const [updateInstallProgress, setUpdateInstallProgress] = useState<TaskProgress>({
    active: false,
    percent: 0,
    message: t("尚未运行安装包更新。"),
  });
  const [ads, setAds] = useState<AdsResult | null>(() => loadCachedAds());
  const [scriptMarket, setScriptMarket] = useState<ScriptMarketResult | null>(null);
  const marketRequest = useRef<Promise<ScriptMarketResult | null> | null>(null);
  const inventorySequence = useRef(0);
  const [publishExtensionId, setPublishExtensionId] = useState("");
  const [launchForm, setLaunchForm] = useState({
    appPath: "",
    debugPort: "9229",
    helperPort: "57321",
  });
  const prevLaunchStatusRef = useRef<string | null>(null);
  const handledTerminalLaunchRef = useRef<string | null>(null);
  const overviewRequestSequence = useRef(0);
  const settingsRequestSeqRef = useRef(0);
  const launchPendingRef = useRef(false);
  const [launchPending, setLaunchPending] = useState(false);
  /** 侧栏 Claude 行的启动键：本地模式状态读一次、动作完成后再读一次（读状态要查进程和钥匙串，不轮询）。 */
  const [claudeLocalRun, setClaudeLocalRun] = useState<CommandResult<ClaudeLocalStatus> | null>(claudeLocalMemo.status);
  const [claudeLocalRunBusy, setClaudeLocalRunBusy] = useState(false);
  const [multiLaunchPending, setMultiLaunchPending] = useState<string | null>(null);
  const [multiLaunchInstances, setMultiLaunchInstances] = useState<MultiLaunchInstance[]>([]);
  const [multiLaunchInstancesLoading, setMultiLaunchInstancesLoading] = useState(false);
  const [multiLaunchActionPending, setMultiLaunchActionPending] = useState<string | null>(null);
  const multiLaunchInstancesRequestRef = useRef(false);
  const [settingsForm, setSettingsForm] = useState<BackendSettings>({ ...defaultSettings });
  // 左侧 Agent 切换栏的数据源。后端是唯一事实来源，不落 localStorage —— 多窗口
  // 同时开着时才不会各说各话。
  const [toolEntries, setToolEntries] = useState<ToolEntry[]>([]);
  const [activeTool, setActiveTool] = useState<ToolId>("codex");
  useEffect(() => {
    if (!globalNavigationRoutes.includes(route)) lastAgentRoute.set(activeTool, route);
  }, [route, activeTool]);
  const [providerSyncProgress, setProviderSyncProgress] = useState<ProviderSyncProgress>({
    active: false,
    percent: 0,
    message: t("尚未运行历史会话修复。"),
    result: null,
  });
  const [providerSyncTargets, setProviderSyncTargets] = useState<ProviderSyncTargetsResult | null>(null);
  const [sessionIndexRepairActive, setSessionIndexRepairActive] = useState(false);
  const sessionIndexRepairRunning = useRef(false);
  const sessionIndexReportLoading = useRef(false);
  const [sessionIndexRepairReport, setSessionIndexRepairReport] = useState<SessionIndexRepairReport | null>(null);
  const [sessionIndexRepairReportError, setSessionIndexRepairReportError] = useState<string | null>(null);
  const [selectedProviderSyncTarget, setSelectedProviderSyncTarget] = useState("");
  const [autoTakeover, setAutoTakeoverState] = useState<AutoTakeoverResult | null>(null);
  const [relaySwitching, setRelaySwitching] = useState(false);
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
    const previous = settingsRef.current?.settings;
    if (!snapshot || !previous) return null;
    let latest: SettingsResult;
    try {
      latest = await invoke<SettingsResult>("load_settings");
    } catch {
      return null;
    }
    if (!latest || !isSuccessStatus(latest.status)) return null;
    const base = normalizeSettings(previous);
    const fresh = normalizeSettings(latest.settings);
    const merged = mergeRotatedAuthContents(
      rebaseSettingsEdits(normalizeSettings(snapshot), base, fresh),
      base,
      fresh,
    );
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

  const call = <T,>(command: string, args?: Record<string, unknown>) => {
    const snapshot = args?.settings as BackendSettings | undefined;
    if (command === "save_settings" && typeof settingsRequestSeqRef !== "undefined") {
      // 新一次保存发起后递增序号，避免先发出的旧 load_settings 响应回来把新保存的状态覆盖掉。
      settingsRequestSeqRef.current += 1;
    }
    // 导入时保留预览版本，禁止冲突后用最新版本自动重试旧规则。
    if (command === "save_settings" && snapshot?.importPreviewRevision) {
      return invoke<T>("save_imported_settings", { settings: snapshot, expectedRevision: snapshot.importPreviewRevision });
    }
    return invoke<T>(command, command === "save_settings"
      ? { ...args, expectedRevision: snapshot?.revision || "" }
      : args).then(async (result) => {
        const response = result as { message?: string };
        if (command === "save_settings" && response?.message?.includes("settings_revision_conflict")) {
          const recovered = await retrySaveSettingsAfterConflict<T>(args, snapshot);
          if (recovered !== null) return recovered;
          // 所有保存调用都保留当前草稿，不能把失败响应当成新表单回填。
          throw new Error(response.message);
        }
        return result;
      });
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
      if (!result?.settings) return;
      setSettings(result);
      setSettingsForm((prev) => ({
        ...prev,
        uiLanguage: result.settings.uiLanguage,
        revision: result.settings.revision,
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
    setActiveTool(toolId);
    const next = { ...settingsForm, activeTool: toolId };
    setSettingsForm(next);
    // 供应商页是跟着工具走的，切工具后如果当前页不属于新工具就跳到它自己的页。
    // 设置页也只属于 Codex，同样按这条规则跳走。
    const currentRoute = routes.find((candidate) => candidate.id === route);
    if (!pageVisibleForTool(currentRoute, toolId)) {
      setRoute(agentHomeRoute[toolId] ?? "relay");
    }
    const result = await run(() => call<SettingsResult>("save_settings", { settings: next }));
    if (result) {
      setSettings(result);
      setSettingsForm(normalizeSettings(result.settings));
      // 先保存 Agent 选择，再离开通用页；失败时保留原页面与布局。
      if (destination) await navigate(destination, { fromSwitch: true });
      else if (globalNavigationRoutes.includes(route)) await navigate(agentEntryRoute(toolId), { fromSwitch: true });
    } else {
      // 写盘失败就回滚 UI，别让侧栏显示一个没保存的状态。
      setActiveTool(activeTool);
      void refreshSettings(true);
    }
  };

  const refreshOverview = async (silent = false) => {
    const requestSequence = ++overviewRequestSequence.current;
    const result = await run(() => call<OverviewResult>("load_overview"));
    if (result && requestSequence === overviewRequestSequence.current) {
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
      if (!silent) showResultNotice(t("概览已检查"), result, { silentSuccess: true });
    }
  };

  // Computer Use 和 Claude 增强页的开关、「启动引导出现过」的记号由后端单独写进 settings.json：只合并这些键和版本号，
  // 别处没保存的草稿保持不动；否则表单里的旧版本号会让之后的保存全部报冲突（#2937）。
  // 云同步拉取等全量覆盖场景通过 detail.replace = true 通知主界面整份重置表单，避免 500ms 后自动保存把云端配置回滚。
  useEffect(() => {
    const sync = async (replace = false) => {
      const seqRef = typeof settingsRequestSeqRef !== "undefined" ? settingsRequestSeqRef : null;
      const requestSeq = seqRef ? ++seqRef.current : 0;
      const result = await run(() => call<SettingsResult>("load_settings"));
      if (!result || (seqRef && requestSeq !== seqRef.current)) return;
      const fresh = normalizeSettings(result.settings) as BackendSettings & Record<string, unknown>;
      setSettings(result);
      if (replace) {
        setSettingsForm(fresh);
        setActiveTool(visibleActiveTool(fresh.activeTool));
        return;
      }
      setSettingsForm((current) => {
        const merged: Record<string, unknown> = { ...current, revision: fresh.revision };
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
    const result = await run(() => call<SettingsResult>("load_settings"));
    if (result && requestSeq === settingsRequestSeqRef.current) {
      setSettings(result);
      const normalized = normalizeSettings(result.settings);
      setSettingsForm(normalized);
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

  const refreshWeixinStatus = async (silent = false) => {
    const result = await run(() => call<WeixinConnectStatusResult>("weixin_connect_status"));
    if (result) {
      setWeixinStatus(result);
      if (!silent) showResultNotice(t("微信连接"), result, { silentSuccess: true });
    }
    return result;
  };

  const dreamSkinRequest = () => ({
    request: {
      debugPort: overview?.latest_launch?.debug_port ?? parsePort(launchForm.debugPort, 9229),
      helperPort: overview?.latest_launch?.helper_port ?? parsePort(launchForm.helperPort, 57321),
    },
  });

  /// force 只在「刷新列表」时为 true：后端跳过清单缓存重新下载；其余时候用缓存。
  const refreshScriptMarket = async (silent = false, force = false) => {
    if (!force && marketRequest.current) {
      await marketRequest.current;
      return;
    }
    const request = run(() => call<ScriptMarketResult>("refresh_script_market", { force }));
    marketRequest.current = request;
    const result = await request;
    if (marketRequest.current !== request) return;
    marketRequest.current = null;
    if (!result) return;
    const success = isSuccessStatus(result.status);
    // 后台刷新只更新市场，不用网络请求开始时的清单覆盖刚切换的开关或设置。
    setScriptMarket((current) => {
      if (current && (!success || JSON.stringify(current.market) === JSON.stringify(result.market))) return current;
      return result;
    });
    if (!silent || !success) showResultNotice(t("拓展"), result, { silentSuccess: true });
  };

  const refreshUserScriptInventory = async (external = false) => {
    const sequence = ++inventorySequence.current;
    const result = await run(() => call<SettingsResult>("refresh_user_script_inventory"));
    if (result && sequence === inventorySequence.current) {
      // 这份清单带页面运行状态（Codex 没开时就是实打实的「未加载」）：整份替换，不沿用旧状态。
      if (external) {
        setSettingsWithRuntime((current) => current ? { ...current, user_scripts: result.user_scripts } : result);
      } else {
        setSettingsWithRuntime(result);
      }
      setScriptMarket((current) => syncMarketInstalledState(current, result.user_scripts));
    }
    return result;
  };

  const reloadUserScripts = async (silent = false) => {
    const sequence = ++inventorySequence.current;
    const result = await run(() => call<SettingsResult>("reload_user_scripts"));
    if (result) {
      // 热重载的结果就是最新的运行状态（失败时是「未加载」/「状态待确认」）：整份替换。
      if (sequence === inventorySequence.current) {
        setSettingsWithRuntime(result);
        setScriptMarket((current) => syncMarketInstalledState(current, result.user_scripts));
      }
      showResultNotice(t("本地拓展"), result, { silentSuccess: silent });
    }
    return result?.status;
  };

  const installMarketScript = async (id: string) => {
    const result = await run(() => call<ScriptMarketResult>("install_market_script", { id }));
    if (result) {
      if (isSuccessStatus(result.status)) {
        marketRequest.current = null;
        setScriptMarket(result);
        setSettings((current) => (current ? { ...current, user_scripts: result.user_scripts } : current));
        await reloadUserScripts(true);
      }
      showResultNotice(t("拓展"), result);
    }
  };

  const setUserScriptsEnabled = async (enabled: boolean, host: ExtensionHost = "codex") => {
    const result = await run(() => call<SettingsResult>("set_user_scripts_enabled", { enabled, ...(host === "claude" ? { host } : {}) }));
    if (!result) return;
    setSettings(result);
    setScriptMarket((current) => syncMarketInstalledState(current, result.user_scripts));
    if (host === "claude" && isSuccessStatus(result.status)) {
      setSettingsForm((current) => ({
        ...current,
        revision: result.settings.revision,
        claudeAppExtensions: result.settings.claudeAppExtensions,
      }));
      if (claudeLocalizationMemo.status) {
        claudeLocalizationMemo.status = { ...claudeLocalizationMemo.status, extensions: result.user_scripts?.claude_enabled === true };
      }
    }
    showResultNotice(t("本地拓展"), result);
    if (isSuccessStatus(result.status) && host === "codex") await reloadUserScripts();
  };

  const setUserScriptsSkipNextStart = async (skip: boolean) => {
    const result = await run(() => call<SettingsResult>("set_user_scripts_skip_next_start", { skip }));
    if (!result) return;
    setSettings(result);
    setScriptMarket((current) => syncMarketInstalledState(current, result.user_scripts));
    showResultNotice(t("本地拓展"), result);
  };

  /// 保存拓展配置后热重载，页面侧的 ctx.config 才会读到新值。
  /// merge：通用表单与拓展自己的面板都只覆盖实际改动项。
  const setExtensionConfig = async (key: string, values: Record<string, unknown>, options: { silent?: boolean; merge?: boolean } = {}) => {
    const result = await run(() => call<SettingsResult>("set_extension_config", { key, values, merge: options.merge === true }));
    if (!result) return false;
    ++inventorySequence.current;
    setSettings(result);
    // 自动保存（Agent 桌宠页）成功时不弹提示，失败照常提示。
    showResultNotice(t("本地拓展"), result, { silentSuccess: options.silent === true });
    if (!isSuccessStatus(result.status)) return false;
    // 拓展用 ctx.onConfigUpdate 接住新配置时原地生效，不必整体热重载。
    const live = await call<string>("update_extension_config_live", { key }).catch(() => "reload");
    if (live !== "applied") await reloadUserScripts(options.silent === true);
    return true;
  };

  /// 拓展管理器面板里的 codexPlusManager.toast()：用拓展名作标题的普通提示。
  const showExtensionNotice = (title: string, message: string) => showNotice(title, message, "ok");

  /// 启停单个拓展后热重载，Codex 页面才会真的装上 / 卸下它（与整体开关、保存配置一致）。
  const setUserScriptEnabled = async (key: string, enabled: boolean, host: ExtensionHost = "codex") => {
    const result = await run(() => call<SettingsResult>("set_user_script_enabled", { key, enabled, ...(host === "claude" ? { host } : {}) }));
    if (result) {
      setSettings(result);
      setScriptMarket((current) => syncMarketInstalledState(current, result.user_scripts));
      if (isSuccessStatus(result.status) && host === "codex") {
        await reloadUserScripts();
      } else {
        showResultNotice(t("本地拓展"), result);
        await refreshUserScriptInventory();
      }
    }
  };

  const deleteUserScript = async (key: string) => {
    const script = settings?.user_scripts?.scripts?.find((item) => item.key === key);
    const name = script?.name || key;
    const isPackage = script?.kind === "package";
    const question = isPackage
      ? tf("卸载拓展“{0}”？整个拓展文件夹会移进废纸篓，需要时可以从废纸篓找回。", [name])
      : tf("删除脚本“{0}”？此操作会移除本地脚本文件。", [name]);
    if (!(await appConfirm(question, { title: isPackage ? t("卸载拓展") : t("删除脚本"), confirmText: isPackage ? t("卸载") : t("删除"), danger: true }))) return;
    const result = await run(() => call<SettingsResult>("delete_user_script", { key }));
    if (result) {
      setSettings(result);
      setScriptMarket((current) => syncMarketInstalledState(current, result.user_scripts));
      showResultNotice(t("本地拓展"), result);
      if (isSuccessStatus(result.status)) await reloadUserScripts(true);
    }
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

  const refreshCcsProviders = async (silent = false) => {
    const result = await run(() => call<CcsProvidersResult>("load_ccs_providers"));
    if (result) {
      setCcsProviders(result);
      if (!silent || !isSuccessStatus(result.status)) showResultNotice(t("cc-switch 导入"), result, { silentSuccess: true });
    }
    return result;
  };

  const importCcsProviders = async (bindings: Record<string, string> = {}, only?: string[]) => {
    const result = await run(() => call<SettingsResult>("import_ccs_providers", { bindings, only }));
    if (result) {
      setSettings(result);
      setSettingsForm(normalizeSettings(result.settings));
      showResultNotice(t("cc-switch 导入"), result);
      await refreshCcsProviders(true);
    }
  };

  /** 把 Magpie 里勾选的供应商导入成直连供应商（「从第三方导入」对话框）。 */
  const importMagpieProviders = async (ids: string[]) => {
    const result = await run(() => call<SettingsResult>("import_magpie_providers", { ids }));
    if (result) {
      setSettings(result);
      setSettingsForm(normalizeSettings(result.settings));
      showResultNotice(t("Magpie 导入"), result);
    }
  };

  const refreshPendingProviderImport = async (silent = true) => {
    const result = await run(() => call<PendingProviderImportResult>("load_pending_provider_import"));
    if (result) {
      setPendingProviderImport(pendingProviderImportFromResult(result));
      if (!silent && !isSuccessStatus(result.status)) showResultNotice(t("Codex++ 导入"), result, { silentSuccess: true });
    }
    return result;
  };

  // 确认 / 取消都带上弹窗展示时的指纹：期间被新链接覆盖时后端拒绝写入，弹窗换成新的那条重新确认。
  const confirmPendingProviderImport = async () => {
    const fingerprint = pendingProviderImport?.fingerprint ?? "";
    const result = await run(() => call<SettingsResult>("confirm_pending_provider_import", { fingerprint }));
    if (result) {
      setSettings(result);
      setSettingsForm(normalizeSettings(result.settings));
      showResultNotice(t("Codex++ 导入"), result);
      if (isSuccessStatus(result.status)) setPendingProviderImport(null);
      else await refreshPendingProviderImport(true);
      await refreshCcsProviders(true);
    }
  };

  const dismissPendingProviderImport = async () => {
    const fingerprint = pendingProviderImport?.fingerprint ?? null;
    const result = await run(() => call<PendingProviderImportResult>("dismiss_pending_provider_import", { fingerprint }));
    if (result) {
      setPendingProviderImport(isSuccessStatus(result.status) ? pendingProviderImportFromResult(result) : null);
      showResultNotice(t("Codex++ 导入"), result, { silentSuccess: true });
    }
  };

  const refreshPendingResourceImport = async () => {
    try {
      const result = await invoke<{ status?: string; pending?: PendingResourceImportPayload["request"] | null; fingerprint?: string }>(
        "resource_import_request",
        { action: "loadPending" },
      );
      if (result?.status === "ok" && result.pending && result.fingerprint) {
        setPendingResourceImport({ request: result.pending, fingerprint: result.fingerprint });
      } else {
        setPendingResourceImport(null);
      }
    } catch {
      // 忽略后台启动读取失败
    }
  };

  const confirmPendingResourceImport = async (options: ResourceImportConfirmOptions) => {
    if (!pendingResourceImport || resourceImportBusy) return;
    setResourceImportBusy(true);
    try {
      const result = await invoke<{ status?: string; message?: string; changed?: boolean; kind?: string }>(
        "resource_import_request",
        {
          action: "confirmPending",
          payload: {
            fingerprint: pendingResourceImport.fingerprint,
            agents: options.agents,
            applyPrompt: options.applyPrompt,
          },
        },
      );
      if (result?.status === "ok") {
        setPendingResourceImport(null);
        showNotice(t("一键导入"), result.message || t("导入成功。"), "ok");
        if (result.kind === "mcp") {
          void refreshSettings(true);
        }
      } else {
        showNotice(t("一键导入"), result?.message || t("导入失败。"), "failed");
        if (result?.changed) {
          await refreshPendingResourceImport();
        }
      }
    } catch (error) {
      showNotice(t("一键导入"), stringifyError(error), "failed");
    } finally {
      setResourceImportBusy(false);
    }
  };

  const dismissPendingResourceImport = async () => {
    const fingerprint = pendingResourceImport?.fingerprint ?? null;
    try {
      const result = await invoke<{ status?: string; pending?: PendingResourceImportPayload["request"] | null; fingerprint?: string }>(
        "resource_import_request",
        { action: "dismissPending", payload: { fingerprint } },
      );
      if (result?.status === "ok" && result.pending && result.fingerprint) {
        setPendingResourceImport({ request: result.pending, fingerprint: result.fingerprint });
      } else {
        setPendingResourceImport(null);
      }
    } catch {
      setPendingResourceImport(null);
    }
  };

  /** 会话页的搜索词和归档筛选；导航、删除后的刷新沿用最近一次的条件。 */
  const localSessionFilter = useRef<LocalSessionFilter>({ query: "", archived: false });
  const localSessionRequest = useRef(0);
  const updateLocalSessionFilter = (filter: LocalSessionFilter) => {
    if (!sameLocalSessionFilter(localSessionFilter.current, filter)) localSessionRequest.current += 1;
    localSessionFilter.current = filter;
  };
  const refreshLocalSessions = async (silent = false, offset = 0, filter?: LocalSessionFilter): Promise<LocalSessionsResult | null> => {
    if (filter) updateLocalSessionFilter(filter);
    const requestedFilter = localSessionFilter.current;
    const { query, archived, sourceGroupKey = null } = requestedFilter;
    const sequence = ++localSessionRequest.current;
    const result = await run(() =>
      call<LocalSessionsResult>("list_local_sessions", {
        request: { offset, limit: 50, query, archived, sourceGroupKey },
      }),
    );
    if (result) {
      if (sequence !== localSessionRequest.current || !sameLocalSessionFilter(requestedFilter, localSessionFilter.current)) return null;
      if (isSuccessStatus(result.status) && !result.sessions.length && result.offset > 0) {
        return refreshLocalSessions(silent, Math.max(0, result.offset - result.limit));
      }
      setLocalSessions(result);
      if (!silent || !isSuccessStatus(result.status)) showResultNotice(t("会话管理"), result, { silentSuccess: true });
    }
    return result;
  };

  const listSourceGroupSessions = (request: ListSourceGroupSessionsRequest) =>
    run(() => call<LocalSessionsResult>("list_source_group_sessions", { request }));
  // 组内与管理抽屉的读取不会更新主列表或记住的筛选。
  const listSessionSourcePage = (offset: number, limit: number, filter: LocalSessionFilter) =>
    call<LocalSessionsResult>("list_local_sessions", { request: { offset, limit, ...filter } });

  const saveSessionSourceRules = async (rules: SessionSourceRule[], expectedRevision: string) => {
    const result = await run(() => call<SaveSessionSourceRulesResult>("save_session_source_rules", { request: { rules, expectedRevision } }));
    if (result && isSuccessStatus(result.status)) {
      localSessionRequest.current += 1;
      setLocalSessions(null);
      const disabled = new Set(result.disabledPolicyGroupKeys ?? []);
      const applySavedRules = (current: BackendSettings): BackendSettings => {
        const saved = { ...current, sessionSourceRules: result.rules, revision: result.settingsRevision };
        if (disabled.size) {
          saved.sessionRetentionPolicies = (current.sessionRetentionPolicies ?? []).flatMap((policy) => {
            if (!disabled.has(policy.groupKey)) return [policy];
            // 后端会移除不再有匹配规则的策略，而不只是关闭它。
            const [kind, field, value] = JSON.parse(policy.groupKey);
            if (kind === "rule" && !result.rules.some((rule) => rule.field === field && rule.value === value)) return [];
            const { approvedRulesDigest: _approval, ...retained } = policy;
            return [{ ...retained, enabled: false }];
          });
        }
        return saved;
      };
      setSettings((current) => current && { ...current, settings: applySavedRules(current.settings) });
      setSettingsForm(applySavedRules);
      showResultNotice(t("会话来源分组规则"), disabled.size ? {
        ...result,
        message: t("规则匹配条件已更改，受影响的自动清理策略已自动停用。请确认新的匹配范围后再手动启用。"),
      } : result);
    }
    return result;
  };

  const saveSessionRetentionPolicy = async (policy: SessionRetentionPolicyInput, expectedRevision: string) => {
    const result = await call<SaveSessionRetentionPolicyResult>("save_session_retention_policy", { request: { policy, expectedRevision } });
    if (result.status === "ok" && result.settingsRevision && result.policies?.some((saved) => saved.groupKey === policy.groupKey)) {
      const savedFields = { sessionRetentionPolicies: result.policies, revision: result.settingsRevision };
      setSettings((current) => current && { ...current, settings: { ...current.settings, ...savedFields } });
      setSettingsForm((current) => ({ ...current, ...savedFields }));
    }
    return result;
  };

  const listProjectSessions = async (cwd: string): Promise<LocalSession[]> => {
    const result = await run(() => call<LocalSessionsResult>("list_project_sessions", { request: { cwd } }));
    if (!result || !isSuccessStatus(result.status)) {
      if (result) showResultNotice(t("会话管理"), result);
      return [];
    }
    showNotice(t("会话管理"), result.message, "ok");
    return result.sessions;
  };


  const requestDeleteLocalSession = (session: LocalSession) =>
    call<DeleteLocalSessionResult>("delete_local_session", {
      request: { sessionId: session.id, title: session.title, dbPath: session.dbPath },
    });

  /** 删除后提示里的「撤销」：按删除结果里的 token 从备份恢复。 */
  const undoDeleteLocalSessions = async (token: string) => {
    const result = await run(() => call<DeleteLocalSessionResult>("undo_delete_local_sessions", { token }));
    if (!result) return;
    showNotice(t("撤销删除"), result.message, result.status === "undone" ? "ok" : "failed");
    await refreshLocalSessions(true, localSessions?.offset ?? 0);
  };
  const undoDeleteAction = (token: string | null | undefined): NoticeAction | undefined => {
    const normalized = token?.trim();
    return normalized ? { label: t("撤销"), run: () => void undoDeleteLocalSessions(normalized) } : undefined;
  };

  const refreshPendingDreamSkinCommunity = async () => {
    const result = await run(() => call<PendingDreamSkinCommunityResult>("load_pending_dream_skin_community"));
    if (result) setPendingDreamSkinCommunity(result.versionId);
    return result;
  };

  /// 网页拓展一键安装链接（codexplusplus://v1/extension/install?repo=...）：
  /// 消费待确认链接后切到拓展页、执行 prepare 校验并弹出权限确认框，绝不静默安装。
  const refreshPendingExtensionInstall = async () => {
    if (pendingExtensionBusyRef.current) return;
    pendingExtensionBusyRef.current = true;
    try {
      const response = await extensionCommunityRequest<{
        pending?: { repo?: string; id?: string; channel?: string; source?: string } | null;
      }>("takePendingLink");
      const link = response?.pending;
      if (!link || (!link.repo && !link.id)) return;
      void navigateRef.current("userScripts");
      showNotice(t("拓展安装"), tf("正在准备安装 {0}，请稍候…", [link.repo || link.id || ""]), "ok");
      const prepared = (link.channel === "curated" || link.channel === "official") && link.id
        ? await extensionCommunityRequest<PreparedCommunityExtension>("preparePackage", { id: link.id })
        : await extensionCommunityRequest<PreparedCommunityExtension>("prepare", { repo: link.repo });
      setPendingExtensionPrepared(prepared);
    } catch (error) {
      showNotice(t("拓展安装失败"), stringifyError(error), "failed");
    } finally {
      pendingExtensionBusyRef.current = false;
    }
  };

  const cancelPendingExtensionInstall = () => {
    if (pendingExtensionPrepared) {
      void extensionCommunityRequest("discard", { token: pendingExtensionPrepared.token }).catch(() => undefined);
    }
    setPendingExtensionPrepared(null);
  };

  const confirmPendingExtensionInstall = async (enable: boolean) => {
    const target = pendingExtensionPrepared;
    if (!target) return;
    setPendingExtensionPrepared(null);
    try {
      const result = await extensionCommunityRequest<{ hooksAdded?: boolean; hooksError?: string | null }>("install", {
        token: target.token,
        enable,
        replace: target.conflict !== null,
      });
      const parts = [enable ? t("拓展已安装并启用。") : t("拓展已安装，尚未启用，可在「本地拓展」里启用。")];
      if (result.hooksError) parts.push(tf("Codex 钩子配置未能同步：{0}", [result.hooksError]));
      else if (result.hooksAdded) parts.push(t("Codex 配置里新增了「Codex++ 拓展钩子」，请在 Codex 的 Hooks 设置里信任一次，新开对话生效。"));
      showNotice(tf("已安装 {0}", [target.name]), parts.join(""), "ok");
      await refreshSettings(true);
    } catch (error) {
      showNotice(t("拓展安装失败"), stringifyError(error), "failed");
    }
  };

  /// 网页一键换肤（dreamskin:// 链接由系统交给管理器）：确认后下载安装，再按安装出的主题 id 应用。
  /// 主题库和编辑界面已移到 Codex 里，这里只走安装 + 应用两条命令。
  const confirmPendingDreamSkinCommunity = async () => {
    if (dreamSkinCommunityInstallingRef.current) return;
    dreamSkinCommunityInstallingRef.current = true;
    setDreamSkinCommunityInstalling(true);
    try {
      const result = await run(() => call<DreamSkinCommunityResult>("confirm_pending_dream_skin_community"));
      if (!result) return;
      showResultNotice(t("DreamSkin 社区"), result);
      if (!isSuccessStatus(result.status)) return;
      setPendingDreamSkinCommunity("");
      setRoute("enhance");
      const themeId = result.installedThemeId?.trim();
      if (themeId) {
        const activation = await run(() => call<DreamSkinInstalledThemeActivationResult>(
          "activate_installed_dream_skin_theme",
          { id: themeId },
        ));
        if (activation) {
          showResultNotice(t("主题库"), activation);
          if (isSuccessStatus(activation.status) && activation.savedForNextLaunch) setDreamSkinRestartPending(true);
        }
      }
      await refreshSettings(true);
    } finally {
      dreamSkinCommunityInstallingRef.current = false;
      setDreamSkinCommunityInstalling(false);
    }
  };

  const dismissPendingDreamSkinCommunity = async () => {
    if (dreamSkinCommunityInstallingRef.current) return;
    const result = await run(() => call<PendingDreamSkinCommunityResult>("dismiss_pending_dream_skin_community"));
    if (!result) return;
    if (isSuccessStatus(result.status)) setPendingDreamSkinCommunity("");
    else showResultNotice(t("DreamSkin 社区"), result);
  };

  const selectSessionIndexCleanupCandidates = (candidates: SessionIndexCleanupCandidate[]) =>
    new Promise<string[] | null>((resolve) => {
      setSessionIndexCleanupDialog({
        candidates,
        resolve,
      });
    });

  const deleteLocalSession = async (session: LocalSession) => {
    const title = session.title || session.id;
    const confirmed = await appConfirm(tf("删除会话“{0}”？此操作会删除本地数据库记录和 rollout 文件，并创建备份。", [title]), {
      title: t("删除会话"),
      confirmText: t("删除"),
      danger: true,
    });
    if (!confirmed) return false;
    const result = await run(() => requestDeleteLocalSession(session));
    const deleted = !!result && sessionDeleteSucceeded(result.status);
    if (result) {
      const refreshed = await refreshLocalSessions(true, localSessions?.offset ?? 0);
      const error = refreshed && !isSuccessStatus(refreshed.status) ? refreshed.message : "";
      showNotice(t("会话删除"), error ? `${result.message}\n${error}` : result.message, deleted && !error ? "ok" : "failed", undoDeleteAction(result.undo_token));
    }
    return deleted;
  };

  const deleteLocalSessions = async (sessions: LocalSession[]) => {
    const uniqueSessions = Array.from(new Map(sessions.map((session) => [session.id, session])).values());
    if (!uniqueSessions.length) {
      showNotice(t("批量删除会话"), t("请先选择要删除的会话。"), "failed");
      return false;
    }
    const preview = uniqueSessions
      .slice(0, 6)
      .map((session) => `- ${truncateSessionDeletePreview(session.title || session.id)}`)
      .join("\n");
    const extraCount = uniqueSessions.length > 6 ? tf("\n...以及另外 {0} 个会话", [uniqueSessions.length - 6]) : "";
    const confirmed = await appConfirm(
      tf("删除选中的 {0} 个会话？此操作会删除本地数据库记录和 rollout 文件，并为每个会话创建备份。\n\n{1}{2}", [uniqueSessions.length, preview, extraCount]),
      { title: t("批量删除会话"), confirmText: t("删除"), danger: true },
    );
    if (!confirmed) return false;
    // 一次调用在后台逐个删除，不会每删一个就往返一次、卡住窗口；所有备份合成一个撤销 token。
    const result = await run(() => call<DeleteLocalSessionsResult>("delete_local_sessions", {
      request: { sessions: uniqueSessions.map((session) => ({ sessionId: session.id, title: session.title, dbPath: session.dbPath })) },
    }));
    const refreshed = await refreshLocalSessions(true, localSessions?.offset ?? 0);
    if (result) {
      const error = refreshed && !isSuccessStatus(refreshed.status) ? refreshed.message : "";
      showNotice(t("批量删除会话"), error ? `${result.message}\n${error}` : result.message, error ? "failed" : result.status, undoDeleteAction(result.undoToken));
    }
    return true;
  };

  const archiveLocalSessions = async (sessions: LocalSession[], archived = true) => {
    const uniqueSessions = Array.from(new Map(sessions.map((session) => [session.id, session])).values());
    if (!uniqueSessions.length) return false;
    const confirmed = await appConfirm(
      archived
        ? tf("归档选中的 {0} 个会话？只改本地归档状态，不删除对话文件，之后可以取消归档。", [uniqueSessions.length])
        : tf("取消归档选中的 {0} 个会话？它们会回到未归档列表。", [uniqueSessions.length]),
      { title: archived ? t("归档会话") : t("取消归档会话"), confirmText: archived ? t("归档") : t("取消归档") },
    );
    if (!confirmed) return false;
    const result = await run(() => call<CommandResult<{ succeeded: number; failed: number }>>("archive_local_sessions", {
      request: { sessions: uniqueSessions, archived },
    }));
    if (result) showNotice(archived ? t("归档会话") : t("取消归档会话"), result.message, result.status);
    await refreshLocalSessions(true, localSessions?.offset ?? 0);
    return true;
  };

  const refreshLiveContextEntries = async (silent = false) => {
    const result = await run(() => call<LiveContextEntriesResult>("read_live_context_entries"));
    if (result) {
      setLiveContextEntries(result.entries);
      if (!silent || !isSuccessStatus(result.status)) showResultNotice(t("MCP&插件"), result, { silentSuccess: true });
    }
    return result;
  };

  const syncLiveContextEntries = async (next: BackendSettings, silent = false) => {
    const result = await run(() => call<LiveContextEntriesResult>("sync_live_context_entries", { request: { settings: next } }));
    if (result) {
      setLiveContextEntries(result.entries);
      if (!silent || !isSuccessStatus(result.status)) showResultNotice(t("MCP&插件"), result, { silentSuccess: true });
    }
    return result;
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

  /**
   * 读取自动接管状态。总开关关闭时不探测：守护线程本来就不工作，
   * 读到的只会是「未运行」，徒增一次 IPC。
   * `enabled` 由刚保存开关的调用方传入：那时闭包里的 settings 还是旧值（关），
   * 照旧值判断会把刚打开的状态清空，状态行一直显示「未运行」。
   */
  const refreshAutoTakeover = async (silent = false, enabled = settings?.settings.codexAppAutoTakeover) => {
    if (enabled === false) {
      setAutoTakeoverState(null);
      return;
    }
    const result = await run(() => call<AutoTakeoverResult>("load_auto_takeover_state"));
    if (result) {
      setAutoTakeoverState(result);
      if (!silent) showResultNotice(t("自动接管状态"), result, { silentSuccess: true });
    }
  };

  /** 开关必须走既有设置保存链路，才能在设置文件里持久化并被守护线程读到。 */
  const setAutoTakeover = async (enabled: boolean) => {
    if (!settings) return;
    const saved = await saveSettingsValue({ ...settings.settings, codexAppAutoTakeover: enabled }, false);
    if (!saved) return;
    setSettings((current) => (current ? { ...current, settings: saved } : current));
    if (enabled) {
      await refreshAutoTakeover(true, true);
    } else {
      setAutoTakeoverState(null);
    }
  };

  const runAutoTakeoverCommand = async (command: string) => {
    const result = await run(() => call<AutoTakeoverResult>(command));
    if (result) {
      setAutoTakeoverState(result);
      showResultNotice(t("自动接管"), result, { silentSuccess: false });
    }
  };

  // 首页和设置页都显示接管状态：开着时轮询，接管、跳过、出错都能马上看到（原先只在进页面时读一次）。
  // 首页的「Codex++ 没开机自启」提示要用到 watcher，进首页时顺带读一次。
  const autoTakeoverOn = Boolean(settings?.settings.codexAppAutoTakeover);
  const autoTakeoverVisible = route === "home" || route === "agentSettings";
  const autoTakeoverPolling = autoTakeoverVisible && autoTakeoverOn;
  // 关掉开关或离开页面后，还在路上的那一轮结果不再写回（关开关时状态已清空）。
  const autoTakeoverPollingRef = useRef(autoTakeoverPolling);
  autoTakeoverPollingRef.current = autoTakeoverPolling;
  // 状态没变时沿用旧对象，免得每 3 秒整个 App 重渲染；窗口不可见时暂停。
  usePolling(async () => {
    const result = await invoke<AutoTakeoverResult>("load_auto_takeover_state");
    if (autoTakeoverPollingRef.current) setAutoTakeoverState((previous) => keepIfSame(previous, result));
  }, 3000, { enabled: autoTakeoverPolling });
  useEffect(() => {
    if (route !== "home" || !autoTakeoverOn) return;
    let cancelled = false;
    void invoke<WatcherResult>("load_watcher_state").then((result) => { if (!cancelled) setWatcher(result); }).catch(() => {});
    return () => { cancelled = true; };
  }, [autoTakeoverOn, route]);

  /** `fromSwitch`：switchTool 切完 Agent 后落页时传；那时闭包里的 activeTool 还是旧的，不能再按它判断归属。 */
  const navigate = async (target: RouteTarget, { fromSwitch = false }: { fromSwitch?: boolean } = {}) => {
    // 旧 id 在这里换成现在的页面：关于 → 设置并滚到版本与更新；旧版代理设置 → 「连接与供应商」并展开「高级」。
    if (target === "about") setSettingsFocus("app-settings-update");
    setRelayAdvancedOpen(target === "relayEnvironment");
    // 旧的「概览」（托盘、拓展深链还可能传进来）去掉了：回到当前 Agent 上次停的页面或落脚页。
    // 旧的「共享供应商」页也去掉了：供应商统一在各 Agent 自己的供应商页管理，旧深链按当前 Agent 导向对应页。
    if (target === "gatewayProviders") {
      if (activeTool === "claude-desktop") {
        setRoute("claudeDesktopProviders");
        await loadRouteData("claudeDesktopProviders");
      } else if (activeTool === "claude") {
        setRoute("claudeProviders");
        await loadRouteData("claudeProviders");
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
    setRoute(next);
    await loadRouteData(next);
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
        // 微信页从最近的会话里挑，读第一页。
        loads.push(refreshWeixinStatus(true), refreshLocalSessions(true));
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

  const launchMultiInstance = async (profile: RelayProfile) => {
    if (multiLaunchPending) return;
    setMultiLaunchPending(profile.id);
    try {
      const result = await run(() => call<MultiLaunchResult>("launch_codex_multi_instance", {
        request: { profileId: profile.id },
      }));
      if (!result) return;
      if (result.alreadyRunning) {
        showNotice(t("Codex多开"), result.message, result.status);
        await refreshMultiLaunchInstances(true);
        return;
      }
      // 父进程只知道「worker 已拉起」，真正起来没有要等它就绪（最长 90 秒），
      // 所以这里不直接报成功，改为轮询到有结论再给提示。
      await refreshMultiLaunchInstances(true);
      const outcome = await pollMultiLaunchOutcome(profile.id);
      if (outcome === "ready") {
        showNotice(t("Codex多开"), t("Codex 多开实例已就绪。"), "ok");
      } else if (outcome === "failed") {
        showNotice(t("Codex多开"), t("Codex 实例启动失败，请查看实例列表中的原因。"), "failed");
      } else {
        showNotice(t("Codex多开"), result.message, result.status);
      }
      await refreshMultiLaunchInstances(true);
    } finally {
      setMultiLaunchPending(null);
    }
  };

  /**
   * 等待某个多开实例给出结论（就绪 / 失败），最长约 2 分钟。
   *
   * worker 是独立进程且 stdout 被丢弃，父进程只能靠 `launch-result.json` 判断成败；
   * 没有这个轮询的话，Windows 上「点了没窗口」会一直没有任何反馈。
   */
  const pollMultiLaunchOutcome = async (instanceId: string): Promise<"ready" | "failed" | "pending"> => {
    const deadline = Date.now() + MULTI_LAUNCH_POLL_TIMEOUT_MS;
    while (Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, MULTI_LAUNCH_POLL_INTERVAL_MS));
      const result = await refreshMultiLaunchInstances(true);
      const instance = result?.instances?.find((item) => item.instanceId === instanceId);
      if (!instance) continue;
      if (multiLaunchInstanceRunning(instance)) return "ready";
      if (multiLaunchInstanceFailure(instance)) return "failed";
    }
    return "pending";
  };

  const refreshMultiLaunchInstances = async (silent = true) => {
    if (multiLaunchInstancesRequestRef.current) return null;
    multiLaunchInstancesRequestRef.current = true;
    if (!silent) setMultiLaunchInstancesLoading(true);
    try {
      const result = await run(() => call<MultiLaunchInstancesResult>("list_codex_multi_instances"));
      if (result) {
        // 失败实例必须留在列表里：多开在 Windows 上起不来时，
        // 界面要给出「启动失败 + 原因」，只留运行中的会让它彻底消失。
        const instances = Array.isArray(result.instances)
          ? result.instances.filter(multiLaunchInstanceVisible)
          : [];
        // 每 3 秒轮询一次：列表没变时沿用旧数组，免得整个 App 重渲染。
        setMultiLaunchInstances((previous) => keepIfSame(previous, instances));
        if (!silent && !isSuccessStatus(result.status)) showNotice(t("当前运行实例"), result.message, result.status);
      }
      return result;
    } finally {
      multiLaunchInstancesRequestRef.current = false;
      if (!silent) setMultiLaunchInstancesLoading(false);
    }
  };

  const restoreMultiLaunchInstance = async (instance: MultiLaunchInstance) => {
    const request = restoreWindowRequest(instance);
    if (!request || multiLaunchActionPending) return;
    setMultiLaunchActionPending(instance.instanceId);
    try {
      const result = await run(() => call<MultiLaunchResult>("restore_codex_multi_instance", { request }));
      if (result && !isSuccessStatus(result.status)) {
        showNotice(t("恢复窗口"), t(result.message), result.status);
        await refreshMultiLaunchInstances(true);
      }
    } finally {
      setMultiLaunchActionPending(null);
    }
  };

  const restartMultiLaunchInstance = async (instance: MultiLaunchInstance) => {
    // #3025: the main process is not a multi-instance. The backend rejects instanceId "main".
    if (multiLaunchInstanceIsMain(instance)) {
      showNotice(t("重启 Codex 实例"), t("主 Codex 请使用顶部的「重启 Codex」。"), "failed");
      return;
    }
    if (multiLaunchActionPending) return;
    setMultiLaunchActionPending(instance.instanceId);
    try {
      const result = await run(() => call<MultiLaunchResult>("restart_codex_multi_instance", {
        request: { instanceId: instance.instanceId },
      }));
      if (result) showNotice(t("重启 Codex 实例"), result.message, result.status);
      await refreshMultiLaunchInstances(true);
    } finally {
      setMultiLaunchActionPending(null);
    }
  };

  const stopMultiLaunchInstance = async (instance: MultiLaunchInstance) => {
    if (multiLaunchInstanceIsMain(instance)) {
      showNotice(t("结束 Codex 实例"), t("主 Codex 请使用侧栏的「停止 Codex」。"), "failed");
      return;
    }
    if (multiLaunchActionPending) return;
    const name = formatMultiLaunchInstanceLabel(instance, { main: t("主 Codex"), fallback: t("Codex 实例") });
    if (!(await appConfirm(tf("确定结束“{0}”吗？", [name]), { title: t("结束实例"), confirmText: t("结束"), danger: true }))) return;
    setMultiLaunchActionPending(instance.instanceId);
    try {
      const result = await run(() => call<CommandResult<{ instanceId?: string }>>("stop_codex_multi_instance", {
        request: { instanceId: instance.instanceId },
      }));
      if (result) showNotice(t("结束 Codex 实例"), result.message, result.status);
      await refreshMultiLaunchInstances(true);
    } finally {
      setMultiLaunchActionPending(null);
    }
  };

  /** 启动 Codex；返回是否确认启动成功（托盘面板据此决定要不要把主窗口叫出来看提示）。 */
  const launch = async (): Promise<boolean> => {
    if (launchPendingRef.current) return false;
    launchPendingRef.current = true;
    setLaunchPending(true);
    try {
      const result = await launchCommand("launch_codex_plus");
      if (!result) return false;
      if (!isSuccessStatus(result.status)) {
        showNotice(t("启动任务"), result.message, result.status);
        return false;
      }
      showNotice(t("启动任务"), t("正在等待 Codex 启动结果…"), "accepted");
      const completion = await waitForLaunchCompletion(result.launchStartedAtMs);
      showLaunchCompletionNotice(t("启动任务"), completion, result.launchStartedAtMs);
      return Boolean(
        completion
        && resolveLaunchStatus(completion.latest_launch, result.launchStartedAtMs ?? 0) === "success",
      );
    } finally {
      launchPendingRef.current = false;
      setLaunchPending(false);
    }
  };

  const restart = async (syncActiveRelay = false) => {
    if (launchPendingRef.current) return false;
    launchPendingRef.current = true;
    setLaunchPending(true);
    try {
      const result = await launchCommand("restart_codex_plus", syncActiveRelay);
      if (!result) return false;
      if (!isSuccessStatus(result.status)) {
        showNotice(t("重启 Codex"), result.message, result.status);
        return false;
      }
      showNotice(
        t("重启 Codex"),
        result.nativeBrowserRestoreFailed
          ? t("原生浏览器文件恢复失败，仍会继续启动。")
          : t("正在等待 Codex 重新启动…"),
        result.nativeBrowserRestoreFailed ? "failed" : "accepted",
      );
      const completion = await waitForLaunchCompletion(result.launchStartedAtMs);
      showLaunchCompletionNotice(t("重启 Codex"), completion, result.launchStartedAtMs);
      const succeeded = Boolean(
        completion
        && resolveLaunchStatus(completion.latest_launch, result.launchStartedAtMs ?? 0) === "success",
      );
      if (succeeded) setDreamSkinRestartPending(false);
      return succeeded;
    } finally {
      launchPendingRef.current = false;
      setLaunchPending(false);
    }
  };

  /** 侧栏 Codex 行的「停止」：结束主 Codex，和重启共用停止流程。 */
  const stopCodex = async (): Promise<boolean> => {
    if (launchPendingRef.current) return false;
    launchPendingRef.current = true;
    setLaunchPending(true);
    try {
      const result = await launchCommand("stop_codex_plus");
      if (result) showNotice(t("停止 Codex"), result.message, result.status);
      await refreshOverview(true);
      return Boolean(result && isSuccessStatus(result.status));
    } finally {
      launchPendingRef.current = false;
      setLaunchPending(false);
    }
  };

  const launchCommand = async (command: "launch_codex_plus" | "restart_codex_plus" | "stop_codex_plus", syncActiveRelay = false) => {
    const result = await run(() =>
      call<LaunchCommandResult>(command, {
        request: {
          appPath: launchForm.appPath,
          debugPort: numberOrDefault(launchForm.debugPort, 9229),
          helperPort: numberOrDefault(launchForm.helperPort, 57321),
          syncActiveRelay,
        },
      }),
    );
    return result;
  };

  const waitForLaunchCompletion = async (requestStartedAtMs?: number) => {
    if (!requestStartedAtMs) {
      await refreshOverview(true);
      return null;
    }
    const deadline = Date.now() + 30_000;
    while (Date.now() < deadline) {
      const result = await run(() => call<OverviewResult>("load_overview"));
      if (result) {
        setOverview(result);
        const resolution = resolveLaunchStatus(result.latest_launch, requestStartedAtMs);
        if (resolution === "success" || resolution === "failed") return result;
      }
      await new Promise((resolve) => window.setTimeout(resolve, 400));
    }
    await refreshOverview(true);
    return null;
  };

  const showLaunchCompletionNotice = (title: string, result: OverviewResult | null, requestedAt?: number) => {
    const notice = launchCompletionNotice(result?.latest_launch ?? null, requestedAt ?? 0);
    showNotice(title, t(notice.message), notice.status);
  };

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

  // 启动时的后台检查早于设置加载：先单独读一次更新偏好，避免漏掉「跳过此版本」和「关闭自动检查」。
  const ensureUpdatePreferences = async () => {
    try {
      const result = await call<SettingsResult>("load_settings");
      if (!updateNotifications.current.preferencesLoaded) updateNotifications.current.setPreferences(updatePreferencesFrom(result.settings));
    } catch {
      // 读不到设置时按默认（自动检查、不跳过）继续，不打扰用户。
    }
  };

  const checkUpdate = async (silent = false) => {
    if (silent) {
      if (!updateNotifications.current.preferencesLoaded) await ensureUpdatePreferences();
      // 关闭「启动时自动检查更新」后，启动与定时的后台检查都不再联网；手动检查不受影响。
      if (!updateNotifications.current.autoCheckEnabled()) return;
    }
    if (updateInstallPending.current) return;
    if (updateCheckPending.current) {
      // 手动检查复用正在进行的后台请求，但仍按用户主动检查显示结果。
      if (!silent) updateCheckPending.current.manual = true;
      return;
    }
    const request = { manual: !silent };
    updateCheckPending.current = request;
    try {
      const result = await call<UpdateResult>("check_update");
      if (updateCheckPending.current !== request) return;
      // 后台检查失败时保留上次可用的安装包，手动检查仍显示错误。
      if (request.manual || result.status !== "failed") setUpdate(result);
      if (result.status !== "failed") void downloadUpdateInBackground(result);
      // 后台检查到新版本不弹窗：安装包在后台下载，侧栏底部卡片提示「已下载 · 点击安装」，点了再弹窗。
      // 只有用户主动点「检查更新」才直接弹窗。
      if (!request.manual) return;
      if (updateNotifications.current.shouldPrompt(result, true)) {
        setUpdatePrompt(result);
      } else {
        showNotice(t("GitHub Release 检查"), result.message, result.status);
      }
    } catch (error) {
      if (updateCheckPending.current === request && request.manual) showNotice(t("GitHub Release 检查"), stringifyError(error), "failed");
    } finally {
      if (updateCheckPending.current === request) updateCheckPending.current = null;
    }
  };

  const closeUpdatePrompt = () => {
    if (updatePrompt?.latestVersion) updateNotifications.current.dismiss(updatePrompt.latestVersion);
    setUpdatePrompt(null);
  };

  // 「跳过此版本」：本次会话立即生效，并只把这一个键写进 settings.json；
  // 写完只合并该键和版本号，别处没保存的草稿保持不动。
  const skipUpdateVersion = async (version: string) => {
    updateNotifications.current.skipVersion(version);
    setUpdatePrompt(null);
    try {
      const result = await call<SettingsResult>("skip_update_version", { version });
      if (!isSuccessStatus(result.status)) {
        showNotice(t("跳过此版本"), result.message, "failed");
        return;
      }
      const fresh = normalizeSettings(result.settings);
      setSettings(result);
      setSettingsForm((current) => ({ ...current, updateSkippedVersion: fresh.updateSkippedVersion, revision: fresh.revision }));
    } catch (error) {
      showNotice(t("跳过此版本"), stringifyError(error), "failed");
    }
  };

  const releaseOf = (selected: UpdateResult | null | undefined) =>
    selected?.latestVersion && selected.assetName && selected.assetUrl
      ? {
          version: selected.latestVersion,
          url: "",
          body: selected.releaseSummary ?? "",
          asset_name: selected.assetName,
          asset_url: selected.assetUrl,
          asset_sha256: selected.assetSha256 ?? null,
          checksums_url: selected.checksumsUrl ?? null,
          prerelease: selected.prerelease === true,
        }
      : null;

  /**
   * 「有可用更新时自动下载」：检查到新版本就在后台把安装包下好，只下载、不安装；
   * 用户点「安装」时 perform_update 直接用下好的安装包。失败不打扰用户，点「安装」时会重新下载。
   */
  const downloadUpdateInBackground = async (result: UpdateResult) => {
    const release = releaseOf(result);
    if (!result.updateAvailable || !release) return;
    if (result.downloaded) {
      setUpdateDownload({ version: release.version, state: "ready", percent: 100 });
      return;
    }
    if (!updateNotifications.current.preferencesLoaded) await ensureUpdatePreferences();
    if (!updateNotifications.current.autoDownloadEnabled()) return;
    if (updateDownloadPending.current === release.version || updateInstallPending.current) return;
    updateDownloadPending.current = release.version;
    setUpdateDownload({ version: release.version, state: "downloading", percent: null });
    let finish = () => {};
    updateDownloadPromise.current = new Promise<void>((resolve) => { finish = resolve; });
    let unlisten: (() => void) | null = null;
    try {
      unlisten = await listen<UpdateProgressEvent>("update-download-progress", (event) => {
        const progress = event.payload;
        setUpdateDownload({ version: release.version, state: "downloading", percent: progress.stage === "downloading" ? progress.percent ?? null : 100 });
      });
      const downloaded = await call<UpdateResult>("download_update", { release });
      if (isSuccessStatus(downloaded.status)) {
        setUpdateDownload({ version: release.version, state: "ready", percent: 100 });
        setUpdate((current) => (current?.latestVersion === release.version ? { ...current, downloaded: true } : current));
      } else {
        setUpdateDownload({ version: release.version, state: "failed", percent: null, message: downloaded.message });
      }
    } catch (error) {
      setUpdateDownload({ version: release.version, state: "failed", percent: null, message: stringifyError(error) });
    } finally {
      updateDownloadPending.current = null;
      updateDownloadPromise.current = null;
      finish();
      unlisten?.();
    }
  };

  const performUpdate = async (selectedUpdate = update) => {
    if (updateInstallPending.current) return;
    const release = releaseOf(selectedUpdate);
    if (!release) {
      showNotice(t("更新安装"), t("请先检查更新并选择可下载的 Release asset。"), "failed");
      return;
    }
    updateInstallPending.current = true;
    setUpdateInstallProgress({
      active: true,
      percent: 0,
      indeterminate: true,
      message: updateDownloadPromise.current ? t("正在等后台下载完成…") : t("正在准备下载安装包…"),
    });
    // 后台还在下这个版本：等它下完，perform_update 会直接用下好的安装包。
    if (updateDownloadPromise.current) await updateDownloadPromise.current;
    const fallbackTimer = window.setTimeout(() => {
      setUpdateInstallProgress((current) =>
        current.active && current.indeterminate
          ? { ...current, message: t("更新包仍在处理中，请保持窗口打开；完成后会自动更新状态。") }
          : current,
      );
    }, 15_000);
    let unlisten: (() => void) | null = null;
    try {
      unlisten = await listen<UpdateProgressEvent>("update-progress", (event) => {
        const progress = event.payload;
        const message =
          progress.stage === "downloading"
            ? t("正在下载安装包…")
            : progress.stage === "writing"
              ? t("正在写入安装包并准备安装…")
              : t("正在启动安装器…");
        setUpdateInstallProgress({
          active: true,
          percent: progress.stage === "downloading" ? (progress.percent ?? 0) : 0,
          indeterminate: progress.stage !== "downloading" || progress.percent == null,
          message,
        });
      });
      const result = await run(() => call<UpdateResult>("perform_update", { release }));
      if (result) {
        setUpdate({ ...selectedUpdate!, ...result });
        setUpdateInstallProgress({
          active: false,
          percent: result.progress ?? 100,
          indeterminate: false,
          message: result.message,
          failed: result.status === "failed",
        });
        showNotice(t("更新安装"), result.message, result.status);
      } else {
        setUpdateInstallProgress({
          active: false,
          percent: 100,
          indeterminate: false,
          message: t("安装包更新失败，请查看错误提示后重试。"),
          failed: true,
        });
      }
    } catch (error) {
      const message = stringifyError(error);
      setUpdateInstallProgress({ active: false, percent: 0, indeterminate: false, message, failed: true });
      showNotice(t("更新安装"), message, "failed");
    } finally {
      updateInstallPending.current = false;
      window.clearTimeout(fallbackTimer);
      unlisten?.();
    }
  };

  const saveSettings = async () => {
    const next = normalizeSettings(settingsForm);
    const webSearchIssue = webSearchSettingsValidationMessage(webSearchSettingsIssue(next.webSearch));
    if (webSearchIssue) {
      showNotice(t("Web 搜索"), webSearchIssue, "failed");
      return;
    }
    const result = await run(() => call<SettingsResult>("save_settings", { settings: next }));
    if (result) {
      if (isSuccessStatus(result.status)) {
        setSettings(result);
        setSettingsForm(normalizeSettings(result.settings));
      }
      showNotice(t("设置保存"), route === "weixin" && result.status === "ok"
        ? t("已保存，下一条微信消息生效。")
        : result.message, result.status);
    }
  };

  const saveSettingsValue = async (next: BackendSettings, silent = true) => {
    const normalized = normalizeSettings(next);
    const webSearchIssue = webSearchSettingsValidationMessage(webSearchSettingsIssue(normalized.webSearch));
    if (webSearchIssue) {
      showNotice(t("Web 搜索"), webSearchIssue, "failed");
      return null;
    }
    const result = await run(() => call<SettingsResult>("save_settings", { settings: normalized }));
    if (result && isSuccessStatus(result.status)) {
      const saved = normalizeSettings(result.settings);
      setSettings(result);
      setSettingsForm(saved);
      if (!silent) showNotice(t("设置保存"), result.message, result.status);
      return saved;
    }
    if (result) showNotice(t("设置保存"), result.message, result.status);
    // 保留草稿供用户重载后合并，不能拿最新版本号自动重试旧快照。
    return null;
  };

  const saveCommonTemplate = async (original: string, contents: string) => {
    const current = await run(() => invoke<BackendSettings>("read_relay_common_config", { draft: contents }));
    if (!current) return null;
    if ((current.relayCommonConfigContents ?? "") !== original) {
      showNotice(t("通用配置文件"), t("供应商配置已变更。请保留需要的草稿，再返回列表重新打开。"), "failed");
      return null;
    }
    // 模板草稿不能用全局保存的自动重试覆盖刚被外部修改的模板。
    const result = await run(() => invoke<SettingsResult>("save_settings", {
      settings: { ...current, relayCommonConfigContents: contents },
      expectedRevision: current.revision,
    }));
    if (!result || !isSuccessStatus(result.status)) {
      if (result) showNotice(t("设置保存"), result.message, result.status);
      return null;
    }
    const saved = normalizeSettings(result.settings);
    const previous = normalizeSettings(settingsRef.current?.settings ?? current);
    setSettings(result);
    setSettingsForm(form => {
      if (form.revision !== previous.revision) return form;
      const merged = mergeRotatedAuthContents(rebaseSettingsEdits(form, previous, saved), previous, saved);
      return { ...merged, relayCommonConfigContents: saved.relayCommonConfigContents };
    });
    showNotice(t("通用配置文件"), t("已保存。请重新应用使用通用配置的供应商。"), "ok");
    return result;
  };

  /// 自动保存：不弹成功提示；校验不过就不保存，把原因交给页面显示，避免输入到一半就弹窗。
  ///
  /// 保存期间用户又改了表单时，保留新草稿、只同步版本号（否则下一次保存会撞版本冲突），
  /// 草稿仍是「有修改」，由页面下一轮再存。
  const autoSaveSettings = async (snapshot: BackendSettings): Promise<AutoSaveOutcome> => {
    const normalized = normalizeSettings(snapshot);
    const webSearchIssue = webSearchSettingsValidationMessage(webSearchSettingsIssue(normalized.webSearch));
    if (webSearchIssue) return { status: "invalid", message: webSearchIssue };
    try {
      const result = await call<SettingsResult>("save_settings", { settings: normalized });
      if (!isSuccessStatus(result.status)) return { status: "failed", message: result.message };
      const saved = normalizeSettings(result.settings);
      setSettings(result);
      setSettingsForm((current) => (backendSettingsEqual(current, snapshot) ? saved : { ...current, revision: saved.revision }));
      return { status: "saved" };
    } catch (error) {
      return { status: "failed", message: stringifyError(error) };
    }
  };

  const beginWeixinQrLogin = async () => {
    const result = await run(() => call<WeixinQrResult>("weixin_connect_qr_start", {
      baseUrl: settingsForm.weixinConnectBaseUrl,
      routeTag: settingsForm.weixinConnectRouteTag,
    }));
    if (!result) return;
    setWeixinQr(result);
    showResultNotice(t("微信扫码登录"), result, { silentSuccess: true });
  };

  const startWeixinConnect = async () => {
    const saved = await saveSettingsValue(settingsForm, true);
    if (!saved) return;
    const result = await run(() => call<WeixinConnectStatusResult>("weixin_connect_start"));
    if (!result) return;
    setWeixinStatus(result);
    showResultNotice(t("微信连接"), result);
    await refreshSettings(true);
  };

  const stopWeixinConnect = async () => {
    const result = await run(() => call<WeixinConnectStatusResult>("weixin_connect_stop"));
    if (!result) return;
    setWeixinStatus(result);
    showResultNotice(t("微信连接"), result);
    await refreshSettings(true);
  };

  const chooseWeixinPath = async (kind: "workDir" | "codexPath") => {
    try {
      const selected = await open({
        directory: kind === "workDir",
        multiple: false,
        title: kind === "workDir" ? t("选择微信连接工作目录") : t("选择 Codex CLI"),
      });
      if (typeof selected !== "string" || !selected.trim()) return;
      if (kind === "codexPath") {
        await saveSettingsValue({ ...settingsForm, weixinConnectCodexPath: selected.trim() }, false);
      } else {
        setSettingsForm((current) => ({ ...current, weixinConnectWorkDir: selected.trim() }));
      }
    } catch (error) {
      showNotice(t("微信连接"), stringifyError(error), "failed");
    }
  };

  const useDesktopCodexCli = async () => {
    const result = await run(() => call<DesktopCodexCliResult>("find_desktop_codex_cli"));
    if (!result) return;
    const path = result.path?.trim();
    if (isSuccessStatus(result.status) && path) {
      const saved = await saveSettingsValue({ ...settingsForm, weixinConnectCodexPath: path }, false);
      if (!saved) return;
    }
    showResultNotice(t("Codex CLI 路径"), result);
  };

  const resetSettings = async () => {
    const result = await run(() => call<SettingsResult>("reset_settings"));
    if (result) {
      setSettings(result);
      setSettingsForm(normalizeSettings(result.settings));
      showNotice(t("设置重置"), result.message, result.status);
    }
  };

  const exportSettings = async () => {
    try {
      const selected = await saveDialog({
        title: t("导出 Codex++ 配置"),
        defaultPath: "codex-plus-plus-settings.json",
        filters: [{ name: "JSON", extensions: ["json"] }],
      });
      if (!selected) return;
      const result = await run(() => call<CommandResult<{ path: string }>>("export_settings", {
        path: selected,
        settings: normalizeSettings(settingsForm),
      }));
      if (result) showNotice(t("导出 Codex++ 配置"), result.message, result.status);
    } catch (error) {
      showNotice(t("导出 Codex++ 配置"), stringifyError(error), "failed");
    }
  };

  const importSettings = async () => {
    try {
      const selected = await open({
        title: t("导入 Codex++ 配置"),
        multiple: false,
        directory: false,
        filters: [{ name: "JSON", extensions: ["json"] }],
      });
      if (typeof selected !== "string" || !selected.trim()) return;
      const result = await run(() => call<SettingsResult>("preview_import_settings", { path: selected }));
      if (!result || !isSuccessStatus(result.status)) {
        if (result) showNotice(t("导入 Codex++ 配置"), result.message, result.status);
        return;
      }
      setSettings(settings ?? result);
      setSettingsForm({ ...normalizeSettings(result.settings), importPreviewRevision: result.settings.revision });
      showNotice(t("导入 Codex++ 配置"), result.message, "ok");
    } catch (error) {
      showNotice(t("导入 Codex++ 配置"), stringifyError(error), "failed");
    }
  };

  const chooseSettingsPath = async () => {
    try {
      const selected = await saveDialog({
        title: t("选择配置文件路径"),
        defaultPath: "settings.json",
        filters: [{ name: "JSON", extensions: ["json"] }],
      });
      if (!selected) return;
      const result = await run(() => call<SettingsResult>("set_settings_path", { path: selected }));
      if (result) {
        if (isSuccessStatus(result.status)) {
          setSettings(result);
          setSettingsForm(normalizeSettings(result.settings));
        }
        showNotice(t("配置文件路径"), result.message, result.status);
      }
    } catch (error) {
      showNotice(t("配置文件路径"), stringifyError(error), "failed");
    }
  };

  const resetSettingsPath = async () => {
    const result = await run(() => call<SettingsResult>("reset_settings_path"));
    if (result) {
      if (isSuccessStatus(result.status)) {
        setSettings(result);
        setSettingsForm(normalizeSettings(result.settings));
      }
      showNotice(t("配置文件路径"), result.message, result.status);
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

  const refreshProviderSyncTargets = async (silent = false) => {
    const result = await run(() => call<ProviderSyncTargetsResult>("load_provider_sync_targets"));
    if (result) {
      setProviderSyncTargets(result);
      const targets = result.targets ?? [];
      const saved = settingsForm.providerSyncLastSelectedProvider;
      const preferred = preferredProviderSyncTarget(targets, result.currentProvider, saved);
      setSelectedProviderSyncTarget(preferred);
      if (!silent && !isSuccessStatus(result.status)) showNotice(t("Provider 同步目标"), result.message, result.status);
    }
    return result;
  };

  const refreshSessionIndexRepairReport = async (isCurrent = () => true) => {
    if (sessionIndexReportLoading.current || sessionIndexRepairRunning.current) return;
    sessionIndexReportLoading.current = true;
    try {
      // 持久报告读取失败时保留现有结果，后台刷新不触发全局通知或忙碌状态。
      const result = await call<CommandResult<{ report: SessionIndexRepairReport | null }>>(
        "load_session_index_repair_report",
      );
      if (isCurrent() && !sessionIndexRepairRunning.current && isSuccessStatus(result.status)) {
        setSessionIndexRepairReportError(null);
        setSessionIndexRepairReport((previous) => {
          if ((previous?.checkedAtMs ?? 0) > (result.report?.checkedAtMs ?? 0)) return previous;
          return keepIfSame(previous, result.report);
        });
      } else if (isCurrent() && !isSuccessStatus(result.status)) {
        setSessionIndexRepairReportError(result.message || t("读取会话索引修复报告失败"));
      }
    } catch (error) {
      if (isCurrent()) {
        setSessionIndexRepairReportError(
          tf("读取会话索引修复报告失败：{0}", [stringifyError(error)]),
        );
      }
    } finally {
      sessionIndexReportLoading.current = false;
    }
  };

  const repairSessionIndex = async () => {
    if (sessionIndexRepairRunning.current || providerSyncProgress.active) return;
    sessionIndexRepairRunning.current = true;
    setSessionIndexRepairActive(true);
    try {
      const result = await run(() => call<CommandResult<SessionIndexRepairReport>>("repair_session_index"));
      if (result) {
        if (isSuccessStatus(result.status)) {
          setSessionIndexRepairReport(result);
          await refreshLocalSessions(true);
        }
        showNotice(t("修复会话索引"), result.message, result.status);
      }
    } finally {
      sessionIndexRepairRunning.current = false;
      setSessionIndexRepairActive(false);
    }
  };

  const recoverProviderSync = async () => {
    const backupDir = providerSyncProgress.result?.backupDir;
    if (providerSyncProgress.active || !backupDir) return;
    if (!(await appConfirm(t("恢复这次未完成的修复？期间被其他操作修改的数据会保留，并报告冲突。"), { title: t("恢复修复"), confirmText: t("恢复") }))) return;
    setProviderSyncProgress((current) => ({ ...current, active: true, message: t("正在恢复…") }));
    try {
      const result = await run(() => call<CommandResult<ProviderSyncPayload>>("recover_provider_sync", { backupDir }));
      if (result) {
        setProviderSyncProgress({ active: false, percent: 100, message: result.message, result });
        showNotice(t("恢复历史会话修复"), result.message, result.status);
        await refreshLocalSessions(true);
      }
    } finally {
      setProviderSyncProgress((current) => ({ ...current, active: false }));
    }
  };

  const syncProvidersNow = async () => {
    if (sessionIndexRepairRunning.current) return;
    if (providerSyncProgress.active) return;
    setProviderSyncProgress({
      active: true,
      percent: 0,
      message: t("正在扫描历史会话与索引…"),
      result: null,
    });
    let unlisten: (() => void) | undefined;
    try {
      unlisten = await listen<ProviderSyncStreamProgress>("provider-sync-progress", (event) => {
        const progress = event.payload;
        const message = (() => {
          switch (progress.phase) {
            case "scanning":
              return t("正在扫描历史会话与索引…");
            case "planning":
              return t("正在检查会话 provider 标记…");
            case "backing_up":
              return t("正在创建修复备份…");
            case "rewriting":
              return t("正在写入会话修复…");
            case "updating_indexes":
              return t("正在更新会话索引…");
            case "rolling_back":
              return t("正在回滚已写入的会话…");
            case "complete":
              return t("正在完成历史会话修复…");
          }
        })();
        setProviderSyncProgress((current) => {
          if (!current.active) return current;
          return {
            ...current,
            percent: Math.max(current.percent, providerSyncStreamPercent(progress)),
            message,
          };
        });
      });
      const targetProvider = selectedProviderSyncTarget || undefined;
      const result = await run(() =>
        call<CommandResult<ProviderSyncPayload>>("sync_providers_now", { targetProvider }),
      );
      if (result) {
        const syncSucceeded = isSuccessStatus(result.status) && result.syncStatus === "synced";
        let finalResult =
          isSuccessStatus(result.status) && !syncSucceeded
            ? {
                ...result,
                status: "failed",
                message: result.syncMessage || t("历史会话修复失败，请查看错误提示后重试。"),
              }
            : result;
        let cleanupFailure: { status: Status; message: string } | null = null;
        if (syncSucceeded) {
          const preview = await run(() =>
            call<CommandResult<SessionIndexCleanupPreviewPayload>>("preview_session_index_cleanup"),
          );
          if (!preview) {
            cleanupFailure = {
              status: "failed",
              message: t("幽灵任务索引处理失败，请查看错误提示后重试。"),
            };
          } else if (isSuccessStatus(preview.status) && preview.candidates.length > 0) {
            const selectedIds = await selectSessionIndexCleanupCandidates(preview.candidates);
            if (selectedIds?.length) {
              const cleanup = await run(() =>
                call<CommandResult<SessionIndexCleanupApplyPayload>>("apply_session_index_cleanup", {
                  snapshotSha256: preview.snapshotSha256,
                  threadIds: selectedIds,
                }),
              );
              if (cleanup && isSuccessStatus(cleanup.status)) {
                finalResult = {
                  ...result,
                  prunedSessionIndexEntries: cleanup.prunedEntries ?? 0,
                };
              } else {
                cleanupFailure = cleanup ?? {
                  status: "failed",
                  message: t("幽灵任务索引处理失败，请查看错误提示后重试。"),
                };
              }
            }
          } else if (!isSuccessStatus(preview.status)) {
            cleanupFailure = preview;
          }
        }
        const completion = resolveProviderSyncCompletion(finalResult, cleanupFailure);
        setProviderSyncProgress({
          active: false,
          percent: 100,
          message:
            completion.progressMessage ??
            (isSuccessStatus(completion.result.status)
              ? providerSyncProgressMessage(completion.result)
              : completion.result.message),
          result: completion.result,
        });
        if (targetProvider && syncSucceeded) {
          const next = {
            ...settingsForm,
            providerSyncLastSelectedProvider: targetProvider,
            providerSyncSavedProviders: Array.from(
              new Set([...(settingsForm.providerSyncSavedProviders ?? []), targetProvider]),
            ).sort(),
          };
          setSettingsForm(next);
        }
        await refreshProviderSyncTargets(true);
        const noticeTitle =
          completion.noticeKind === "cleanup" ? t("清理幽灵任务索引") : t("历史会话修复");
        showNotice(
          noticeTitle,
          completion.result.message,
          completion.result.status,
        );
      } else {
        setProviderSyncProgress({
          active: false,
          percent: 100,
          message: t("历史会话修复失败，请查看错误提示后重试。"),
          result: null,
        });
      }
    } catch (error) {
      const message = stringifyError(error);
      setProviderSyncProgress({
        active: false,
        percent: 100,
        message,
        result: null,
      });
      showNotice(t("历史会话修复"), message, "failed");
    } finally {
      unlisten?.();
    }
  };

  const applyRelayInjection = async (silent = false) => {
    const settingsResult = await run(() => call<SettingsResult>("save_settings", { settings: settingsForm }));
    if (!settingsResult) return false;
    if (!isSuccessStatus(settingsResult.status)) {
      showNotice(t("设置保存"), settingsResult.message, settingsResult.status);
      return false;
    }
    setSettings(settingsResult);
    setSettingsForm(normalizeSettings(settingsResult.settings));
    const result = await run(() => call<RelayResult>("apply_relay_injection"));
    if (result) {
      await refreshRelayFiles(true);
      if (!silent || !isSuccessStatus(result.status)) showNotice(t("官方混入 API Key"), result.message, result.status);
    }
    return !!result && isSuccessStatus(result.status) && result.configured;
  };

  const applyPureApiInjection = async (silent = false) => {
    const settingsResult = await run(() => call<SettingsResult>("save_settings", { settings: settingsForm }));
    if (!settingsResult) return false;
    if (!isSuccessStatus(settingsResult.status)) {
      showNotice(t("设置保存"), settingsResult.message, settingsResult.status);
      return false;
    }
    setSettings(settingsResult);
    setSettingsForm(normalizeSettings(settingsResult.settings));
    const result = await run(() => call<RelayResult>("apply_pure_api_injection"));
    if (result) {
      await refreshRelayFiles(true);
      if (!silent || !isSuccessStatus(result.status)) showNotice(t("纯 API 模式"), result.message, result.status);
    }
    return !!result && isSuccessStatus(result.status) && result.configured;
  };

  const clearRelayInjection = async (silent = false) => {
    const result = await run(() => call<RelayResult>("clear_relay_injection"));
    if (result) {
      await refreshRelayFiles(true);
      if (!silent || !isSuccessStatus(result.status)) showNotice(t("官方登录模式"), result.message, result.status);
    }
    return !!result && isSuccessStatus(result.status) && !result.configured;
  };

  const saveRelayFile = async (kind: "config" | "auth", contents: string, silent = false) => {
    const result = await run(() => call<RelayFilesResult>("save_relay_file", { request: { kind, contents } }));
    if (result) {
      setRelayFiles(result);
      if (!silent || !isSuccessStatus(result.status)) {
        showNotice(kind === "config" ? "config.toml" : "auth.json", result.message, result.status);
      }
    }
  };

  /**
   * MCP 页的开关 / 编辑 / 删除：一次后端调用完成改公共配置、保存设置、同步 live config.toml
   * （原来是三次串行往返）。tomlBody 为 null 表示删除。返回是否全部成功。
   */
  const applyContextEntry = async (next: BackendSettings, kind: ContextKind, id: string, tomlBody: string | null) => {
    const result = await run(() => call<AppliedContextEntryResult>("apply_context_entry", { request: { settings: next, kind, id, tomlBody } }));
    if (!result) return false;
    if (result.saved) {
      setSettings({ status: "ok", message: result.message, ...result.saved });
      setSettingsForm(normalizeSettings(result.saved.settings));
    }
    if (result.liveEntries) setLiveContextEntries(result.liveEntries);
    if (!isSuccessStatus(result.status)) showResultNotice(t("MCP&插件"), result);
    return isSuccessStatus(result.status);
  };

  const previewMcpServersJson = async (json: string) => {
    const result = await run(() => call<McpImportPreviewResult>("preview_mcp_servers_json", { json }));
    if (result && !isSuccessStatus(result.status)) showResultNotice(t("MCP 导入"), result);
    return result;
  };

  const importMcpServersJson = async (next: BackendSettings, json: string) => {
    const result = await run(() =>
      call<ContextEntriesResult>("import_mcp_servers_json", { request: { settings: next, json } }),
    );
    if (!result) return null;
    let normalized = normalizeSettings(result.settings);
    const saveResult = await run(() => call<SettingsResult>("save_settings", { settings: normalized }));
    if (saveResult) {
      setSettings(saveResult);
      normalized = normalizeSettings(saveResult.settings);
    }
    setSettingsForm(normalized);
    showResultNotice(t("MCP 导入"), result);
    return isSuccessStatus(result.status) ? normalized : null;
  };

  const extractRelayCommonConfig = async (configContents: string) => {
    const result = await run(() =>
      call<ExtractRelayCommonConfigResult>("extract_relay_common_config", {
        request: { configContents },
      }),
    );
    if (result) showResultNotice(t("通用配置文件"), result);
    return result && isSuccessStatus(result.status) ? result : null;
  };

  const testRelayProfile = async (profile: RelayProfile) => {
    const result = await run(() => call<RelayProfileTestResult>("test_relay_profile", { profile }));
    if (result) showNotice(t("供应商测试"), result.message, result.status);
  };

  const diagnoseRelayProfile = async (profile: RelayProfile) => {
    const result = await run(() => call<ProviderDoctorResult>("diagnose_relay_profile", { profile }));
    // 结果在诊断弹窗里逐项展示，不再另弹一条提示。
    return result ?? null;
  };

  const fetchRelayProfileModels = async (profile: RelayProfile) => {
    const result = await run(() => call<RelayProfileModelsResult>("fetch_relay_profile_models", { profile }));
    if (result) showNotice(t("模型列表"), result.message, result.status);
    return result && isSuccessStatus(result.status) ? result.models : null;
  };

  const switchOfficialMode = async () => {
    const switched = await clearRelayInjection(true);
    if (!switched) return;
    showNotice(t("官方登录模式"), t("已切回官方登录。"), "ok");
  };

  const switchPureApiMode = async () => {
    const switched = await applyPureApiInjection(true);
    if (!switched) return;
    showNotice(t("纯 API 模式"), t("已切换到纯 API。"), "ok");
  };

  // 同步占住切换：切换前的校验和快照回填是异步的，state 要到下一次渲染才更新，连点两下会发起两次切换。
  const relaySwitchingRef = useRef(false);
  const switchRelayProfile = async (
    next: BackendSettings,
    previousActiveRelayId = settingsForm.activeRelayId,
    liveConflictResolution?: LiveConflictResolution,
  ): Promise<boolean> => {
    if (relaySwitchingRef.current) {
      showNotice(t("供应商切换中"), t("上一次切换还没有完成，请稍后再试。"), "failed");
      return false;
    }
    relaySwitchingRef.current = true;
    try {
      return await performRelaySwitch(next, previousActiveRelayId, liveConflictResolution);
    } finally {
      relaySwitchingRef.current = false;
    }
  };

  const performRelaySwitch = async (
    next: BackendSettings,
    previousActiveRelayId: string,
    liveConflictResolution?: LiveConflictResolution,
  ): Promise<boolean> => {
    let switchSettings = normalizeSettings(next);
    if (!switchSettings.relayProfilesEnabled) {
      showNotice(t("供应商配置已关闭"), t("当前不会写入 Codex config.toml / auth.json。打开供应商配置总开关后再切换。"), "failed");
      return false;
    }
    const targetBeforeSnapshot = activeRelayProfile(switchSettings);
    logDiagnostic("switchRelayProfile.start", {
      currentRelayId: settingsForm.activeRelayId,
      targetRelayId: switchSettings.activeRelayId,
      targetRelayName: targetBeforeSnapshot.name,
      targetRelayMode: targetBeforeSnapshot.relayMode,
    });
    const selectedBeforeSave = activeRelayProfile(switchSettings);
    const validationError = relayProfileSwitchValidation(selectedBeforeSave, switchSettings);
    if (validationError) {
      logDiagnostic("switchRelayProfile.validation_failed", {
        targetRelayId: selectedBeforeSave.id,
        targetRelayName: selectedBeforeSave.name,
        error: validationError,
      });
      showNotice(t("供应商配置可能不正确"), validationError, "failed");
      return false;
    }
    // 用户已在冲突弹窗里做了选择时，回填交给后端按选择处理，不再先跑一遍注定失败的回填。
    if (!liveConflictResolution) {
      switchSettings = await snapshotActiveRelayFilesBeforeSwitch(switchSettings, previousActiveRelayId);
    }
    const selectedAfterSave = activeRelayProfile(switchSettings);
    const command = relayProfileSwitchCommand(selectedAfterSave);

    logDiagnostic("switchRelayProfile.apply_start", {
      targetRelayId: selectedAfterSave.id,
      targetRelayName: selectedAfterSave.name,
      previousActiveRelayId,
      command,
      liveConflictResolution: liveConflictResolution ?? null,
    });
    let liveConflict: { profileId: string; profileName: string } | null = null;
    let switched = false;
    setRelaySwitching(true);
    try {
      const result = await run(() =>
        call<RelaySwitchResult>("switch_relay_profile", {
          request: { settings: switchSettings, previousActiveRelayId, liveConflictResolution },
        }),
      );
      if (!result) {
        logDiagnostic("switchRelayProfile.apply_no_result", {
          targetRelayId: selectedAfterSave.id,
        });
        return false;
      }
      const selectedSettings = normalizeSettings(result.settings);
      setSettings({
        revision: selectedSettings.revision || "",
        status: result.status,
        message: result.message,
        settings: selectedSettings,
        settings_path: result.settingsPath,
        user_scripts: result.user_scripts as UserScriptInventory,
      });
      setSettingsForm(selectedSettings);
      await refreshRelayFiles(true);
      if (!isSuccessStatus(result.status)) {
        logDiagnostic("switchRelayProfile.apply_failed", {
          targetRelayId: selectedAfterSave.id,
          status: result.status,
          message: result.message,
          activeRelayId: selectedSettings.activeRelayId,
          liveConflict: !!result.liveConflict,
        });
        // 实时 endpoint 被外部改过（#2666）：不只报错，弹窗让用户选怎么继续。
        // 这里不能 return：弹窗在 finally 之后，return 会让它永远走不到。
        if (result.liveConflict && !liveConflictResolution) {
          liveConflict = result.liveConflict;
        } else {
          showNotice(t("供应商切换"), result.message, result.status);
        }
      } else {
        const currentSelected = activeRelayProfile(selectedSettings);
        logDiagnostic("switchRelayProfile.ok", {
          targetRelayId: currentSelected.id,
          status: result.status,
        });
        if (liveConflictResolution) showNotice(t("供应商切换"), result.message, result.status);
        switched = true;
      }
    } finally {
      setRelaySwitching(false);
    }
    const conflict = liveConflict;
    if (!conflict) return switched;
    // 从托盘面板发起时主窗口可能是隐藏的：弹窗前先把主窗口叫出来，否则弹窗没人看得见。
    void invoke("tray_panel_action", { action: "open" }).catch(() => {});
    const choice = await new Promise<LiveConflictResolution | null>((resolve) => {
      setLiveConflictDialog({ profileName: conflict.profileName, resolve });
    });
    logDiagnostic("switchRelayProfile.live_conflict_choice", {
      profileId: conflict.profileId,
      choice: choice ?? "cancel",
    });
    if (!choice) return false;
    return performRelaySwitch(next, previousActiveRelayId, choice);
  };

  const snapshotActiveRelayFilesBeforeSwitch = async (
    next: BackendSettings,
    previousActiveRelayId: string,
  ): Promise<BackendSettings> => {
    if (!shouldBackfillRelayProfileBeforeSwitch(previousActiveRelayId, next.activeRelayId)) return next;
    const profileId = previousActiveRelayId.trim();
    const result = await run(() =>
      call<SettingsBackfillResult>("backfill_relay_profile_from_live", {
        request: { settings: next, profileId },
      }),
    );
    if (!result) return next;
    // endpoint 被外部改过（#2666）：紧接着的切换会弹窗让用户选择，这里不重复提示。
    if (result.liveConflict) return next;
    const normalized = normalizeSettings(result.settings);
    // degraded = 后端跳过了回填（例如 live config.toml 有语法错误，issue #618）。
    // 切换本身照常继续，只是用原配置走；提示一下原因即可，不能按 failed 处理，
    // 否则会把用户卡在中转态回不去。
    if (isDegradedStatus(result.status)) {
      showNotice(t("供应商切换"), result.message, result.status);
      return normalized;
    }
    if (!isSuccessStatus(result.status)) {
      showNotice(t("供应商切换"), result.message, result.status);
      return next;
    }
    return normalized;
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

  useEffect(() => {
    // 长期开着管理器也能发现更新；后台检查失败不打扰当前操作。
    const timer = window.setInterval(() => void checkUpdate(true), UPDATE_CHECK_INTERVAL_MS);
    return () => window.clearInterval(timer);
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

  const themeSyncStateRef = useRef<{ key: string; promise: Promise<Theme> } | null>(null);
  const syncWindowTheme = useCallback((preference: ThemePreference, resolved: Theme): Promise<Theme> => {
    const key = `${preference}:${resolved}`;
    if (themeSyncStateRef.current?.key === key) {
      return themeSyncStateRef.current.promise;
    }
    const promise = syncMainWindowTheme(preference, resolved).then((effective) => {
      if (preference === "system") {
        setSystemDark(effective === "dark");
      }
      return effective;
    });
    themeSyncStateRef.current = { key, promise };
    return promise;
  }, []);

  useEffect(() => {
    let disposed = false;
    let stopListening: (() => void) | undefined;
    const listenReady = listen<unknown>(TRAY_REQUEST_EVENT, (event) => {
      const request = parseTrayRequest(event.payload);
      if (disposed || !request) return;
      trayRequestsInFlight.current += 1;
      void trayRequestHandlerRef.current(request)
        .catch((error): TrayResult => ({ id: request.id, ok: false, message: stringifyError(error) }))
        .then((result) => emit(TRAY_RESULT_EVENT, result))
        .catch(() => {})
        .finally(() => {
          trayRequestsInFlight.current -= 1;
          // 做完仍隐藏就再释放；要显示主窗口的情况（失败、打开某页）后端会取消这次释放。
          releaseMainWindowWhenHidden();
        });
    }).then((unlisten) => {
      if (disposed) {
        unlisten();
      } else {
        stopListening = unlisten;
      }
    });

    // 等托盘监听注册、原生窗口底色同步、初始缩放与双 rAF 首帧绘制提交后再发出就绪信号（#2677、#3909）。
    // 隐藏窗口若 rAF 被系统节流，coordinateMainWindowReady 的短超时兜底会按时放行，不会卡死显示。
    const cancelReady = coordinateMainWindowReady({
      waitForPrerequisites: () =>
        Promise.allSettled([
          listenReady,
          syncWindowTheme(themePreference, theme),
          waitInitialDisplayReady(),
        ]),
      onReady: () => emit(MAIN_WINDOW_READY_EVENT).catch(() => {}),
    });

    return () => {
      disposed = true;
      cancelReady();
      stopListening?.();
    };
    // 仅在主窗口首次挂载时注册监听并协调首帧就绪；运行期主题切换由下方 effect 同步。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (route !== "sessions") return;
    let disposed = false;
    void call<CommandResult<ProviderSyncPayload>>("load_provider_sync_recovery").then((result) => {
      if (disposed || !result.recoveryJournalPath) return;
      setProviderSyncProgress((current) => current.active ? current : ({ active: false, percent: 0, message: result.message, result }));
    }).catch(() => {});
    return () => { disposed = true; };
  }, [route, recoveryRefreshRequest]);

  // 会话页的索引修复报告、多开页的实例列表：只在对应页面、窗口可见时轮询，数据没变不重渲染。
  usePolling(() => refreshSessionIndexRepairReport(() => routeRef.current === "sessions"), 15_000, { enabled: route === "sessions" });
  usePolling(() => refreshMultiLaunchInstances(true), 3_000, { enabled: route === "multiLaunch" });

  useEffect(() => {
    if (getLanguage() !== "zh") {
      void invoke("update_tray_labels", {
        showLabel: t("显示主窗口"),
        windowsLabel: t("Codex 窗口"),
        quitLabel: t("退出程序"),
        windowTitle: "Codex++",
      });
    }
  }, []);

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
    if (route !== "weixin" || !weixinQr || !["", "wait", "scaned"].includes(weixinQr.qrStatus)) return;
    let cancelled = false;
    let running = false;
    let timer: number | undefined;
    const clearTimer = () => {
      if (timer !== undefined) {
        window.clearTimeout(timer);
        timer = undefined;
      }
    };
    const poll = async () => {
      if (cancelled || running || !isWindowVisible()) return;
      running = true;
      try {
        const result = await call<WeixinQrResult>("weixin_connect_qr_status");
        if (cancelled) return;
        setWeixinQr(result);
        if (result.qrStatus === "confirmed") {
          await refreshSettings(true);
          await refreshWeixinStatus(true);
          showNotice(t("微信扫码登录"), result.message, result.status);
          return;
        }
        if (!isSuccessStatus(result.status) || result.qrStatus === "expired") {
          showResultNotice(t("微信扫码登录"), result);
          return;
        }
        if (isWindowVisible()) {
          clearTimer();
          timer = window.setTimeout(() => {
            timer = undefined;
            void poll();
          }, 1_000);
        }
      } catch (error) {
        if (!cancelled) showNotice(t("微信扫码登录"), stringifyError(error), "failed");
      } finally {
        running = false;
      }
    };
    const unsubscribe = subscribeWindowVisibility((visible) => {
      if (visible) {
        clearTimer();
        void poll();
      } else {
        clearTimer();
      }
    });
    if (isWindowVisible()) void poll();
    return () => {
      cancelled = true;
      clearTimer();
      unsubscribe();
    };
  }, [route, weixinQr?.qrStatus, weixinQr?.qrContent]);

  // 微信页轮询连接状态：静默读，失败不弹提示（等下一轮），状态没变不重渲染。
  usePolling(async () => {
    const result = await invoke<WeixinConnectStatusResult>("weixin_connect_status");
    setWeixinStatus((previous) => keepIfSame(previous, result));
  }, 2_000, { enabled: route === "weixin", immediate: false });

  useEffect(() => watchSystemTheme(setSystemDark), []);

  useLayoutEffect(() => {
    applyResolvedTheme(theme);
  }, [theme]);

  useEffect(() => {
    void syncWindowTheme(themePreference, theme);
  }, [themePreference, theme, syncWindowTheme]);

  useEffect(() => {
    storeThemePreference(themePreference);
  }, [themePreference]);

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

  // 网关改了 Codex 的直连设置（接入 / 断开网关），或在 Codex 设置页改了开关：
  // 重新读取并把尚未保存的编辑叠上去，免得用旧设置整份写回或撞上 revision 冲突。
  useEffect(() => {
    let disposed = false;
    let stopListening: (() => void) | undefined;
    const syncExternalSettings = async () => {
      let result: SettingsResult;
      try {
        result = await call<SettingsResult>("load_settings");
      } catch {
        return;
      }
      if (disposed || !isSuccessStatus(result.status)) return;
      const previous = settingsRef.current?.settings;
      const latest = normalizeSettings(result.settings);
      setSettings(result);
      setSettingsForm((current) => (previous
        ? rebaseSettingsEdits(normalizeSettings(current), normalizeSettings(previous), latest)
        : latest));
    };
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

  const saveCodexAppPath = async (appPath: string) => {
    const next = { ...settingsForm, codexAppPath: appPath };
    const result = await run(() => call<SettingsResult>("save_settings", { settings: next }));
    if (result) {
      setSettings(result);
      const normalized = normalizeSettings(result.settings);
      setSettingsForm(normalized);
      setLaunchForm((current) => ({ ...current, appPath: normalized.codexAppPath }));
      await refreshOverview(true);
    }
    return result;
  };

  /// 皮肤急救入口：关掉皮肤并恢复 Codex 原始外观；仅在基础主题文件变动或无法实时清理时标记需重启。
  const restoreDreamSkin = async () => {
    const result = await run(() => call<DreamSkinRuntimeResult>("restore_dream_skin", dreamSkinRequest()));
    if (!result) return;
    await refreshSettings(true);
    showResultNotice(t("皮肤管理"), result);
    if (isSuccessStatus(result.status)) setDreamSkinRestartPending(result.restartRequired === true);
  };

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
        const next = { ...settingsForm, codexAppPath: "" };
        const result = await run(() => call<SettingsResult>("save_settings", { settings: next }));
        if (result) {
          setSettings(result);
          setSettingsForm(normalizeSettings(result.settings));
          setLaunchForm((current) => ({ ...current, appPath: "" }));
          showNotice(t("Codex 应用路径"), t("已清除保存路径，后续启动会回到自动探测。"), result.status);
          await refreshOverview(true);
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
    if (settingsFocus) setSettingsSections(settingsSectionsFor(settingsFocus));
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
  const switchChatgptDirect = async (accountRef: string, accountName: string) => {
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
      const identityRes = await invoke<NativeAuthResult>("set_codex_login_identity", { kind: "account", accountRef });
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
    const entries = contextEntriesWithLiveEntries(settingsForm, liveContextEntries);
    return contextEntriesByKind(entries, "mcp");
  }, [settingsForm, liveContextEntries]);
  // 「Codex 插件」页「本机配置」：config.toml 里的 [plugins.*] 条目（原来在 MCP 页的「管理插件配置」里）。
  const pluginConfigEntries = useMemo(
    () => contextEntriesByKind(contextEntriesWithLiveEntries(settingsForm, liveContextEntries), "plugin"),
    [settingsForm, liveContextEntries],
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
  // 分组按顺序出标题：「全局管理」几项连在一起（首页、总览打头），「本地服务」排在它后面，和侧栏顺序一致。
  pushCommand(routeCommand("home", t("全局管理"), () => void navigate("home"), "home ads 推荐 赞助"));
  pushCommand(routeCommand("hub", t("全局管理"), () => void navigate("hub"), "hub overview topology 总览 拓扑 网关 本地服务"));
  managementNavigationRoutes.forEach((routeId) => pushCommand(routeCommand(routeId, t("全局管理"), () => void navigate(routeId))));
  pushCommand(routeCommand("requestLog", t("全局管理"), () => void navigate("requestLog"), "usage requests"));
  gatewayNavigationRoutes.forEach((routeId) => pushCommand(routeCommand(routeId, t("本地服务"), () => void navigate(routeId), "gateway 网关 本地服务")));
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
      icon: <Icon className="h-4 w-4" />,
      run: () => {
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
        onOpenSettings={(next, sections) => {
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
            onDirtyChange={dirty => { relayCommonDirty.current = dirty; }}
            onBack={() => { relayCommonDirty.current = false; setRelayCommonOpen(false); }}
          />
        ) : null}
        {/* 「请求」页的铺满布局（页签下面的日志卡占满剩余高度、整页不滚动）只给内置页面：拓展页面照普通页面排。
            切回内置页面时页签下面多一条「使用拓展页面」横幅，has-override-banner 给它单独留一行。 */}
        <section
          className={`screen ${isManagementScreen ? "management-screen" : ""} ${route === "requestLog" && !shownExtensionPage ? "request-log-screen" : ""} ${restorableOverride ? "has-override-banner" : ""}`.trim()}
          style={relayCommonOpen ? { display: "none" } : undefined}
          data-settings-mode={settingsModeRoutes.has(route) ? "true" : undefined}
          key={route}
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
          <CustomizeTabs activeTool={activeTool} onNavigate={(next) => void navigate(next)} route={route} />
          {/* 「用量」「本地服务」的页签条和上面的胶囊一样放在页面内容之外：其中一页被拓展顶替时页签条照常显示，
              同组的其它页还能直接切过去；「此页由拓展提供 / 查看内置页面」的横幅跟着页面，在页签条下面。 */}
          {route === "gatewayUsage" || route === "requestLog" ? <UsageTabs onChange={(next) => void navigate(next)} value={route} /> : null}
          {isLocalServiceRoute(route) ? <LocalServiceTabs onChange={(next) => void navigate(next)} value={route} /> : null}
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
              onSwitchChatgptDirect={(accountRef, accountName) => void switchChatgptDirect(accountRef, accountName)}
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
                  <SessionsView agent={sessionTab} hiddenAgents={hiddenSidebarAgents} notify={actions.showMessage} showGrok={grokVisible} />
                )}
              </div>
            </div>
          ) : null}
          {route === "sessions" && sessionTab === "codex" ? (
            <ProjectSessionPage
              sessions={localSessions}
              initialFilter={localSessionFilter.current}
              onRefresh={(offset, filter) => actions.refreshLocalSessions(false, offset ?? 0, filter)}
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
                await actions.refreshLocalSessions(true, localSessions?.offset ?? 0);
              }}
              repairPanel={<SessionRepairPanel dirty={settingsDirty} form={settingsForm} providerSyncProgress={providerSyncProgress}
                sessionIndexRepairActive={sessionIndexRepairActive} sessionIndexRepairReport={sessionIndexRepairReport}
                sessionIndexRepairReportError={sessionIndexRepairReportError} providerSyncTargets={providerSyncTargets}
                selectedProviderSyncTarget={selectedProviderSyncTarget} onFormChange={setSettingsForm} actions={actions} />}
            />
          ) : null}
          {route === "context" ? (
            <McpPage
              imageSettingsRequested={imageSettingsRequested}
              onImageRequestHandled={() => setImageSettingsRequested(false)}
              entries={mcpPageEntries}
              installers={installers}
              managementAgents={managementAgents}
              onManagementAgentsChange={bindingsChanged}
              connected={connectedSkillAgents}
              onSave={(kind, id, body) => actions.applyContextEntry(settingsForm, kind, id, body)}
              onDelete={(entry) => actions.applyContextEntry(settingsForm, entry.kind, entry.id, null)}
              onRefresh={async () => { await Promise.all([actions.refreshLiveContextEntries(), actions.refreshRelayFiles()]); }}
              onImport={async (json) => {
                const next = await actions.importMcpServersJson(settingsForm, json);
                if (!next) return false;
                const synced = await actions.syncLiveContextEntries(next, true);
                return Boolean(synced && isSuccessStatus(synced.status));
              }}
              notify={actions.showMessage}
            />
          ) : null}
          {route === "skills" ? <SkillsPage key={bindingsRevision} managementAgents={managementAgents} onManagementAgentsChange={bindingsChanged} notify={actions.showMessage} connected={connectedSkillAgents} installers={installers} /> : null}
          {route === "prompts" ? <PromptsPage notify={(message) => void actions.showMessage(t("提示词"), message, "ok")} /> : null}
          {route === "weixin" ? (
            <WeixinConnectScreen
              form={settingsForm}
              status={weixinStatus}
              qr={weixinQr}
              sessions={localSessions?.sessions ?? []}
              onFormChange={setSettingsForm}
              autoSave={<SettingsAutoSave dirty={settingsDirty} form={settingsForm} actions={actions} />}
              onQrLogin={() => void beginWeixinQrLogin()}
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
              onInstalledChanged={() => void actions.refreshLiveContextEntries()}
              onOpenExtensions={() => void navigate("userScripts")}
              onSaveConfig={(id, body) => actions.applyContextEntry(settingsForm, "plugin", id, body)}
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
              onNavigate={(next) => void navigate(next)}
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
                <AppSettingsFocus focus={settingsFocus} onDone={() => setSettingsFocus(null)} />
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

/// 清单时间是 ISO 字符串（UTC），按本地时区显示成「2026-10-17 17:46」；解析失败原样返回。
function formatMarketUpdatedAt(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return value;
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

/**
 * 侧栏 Claude 行的播放键只看这几位；页面每 3 秒会刷新一次状态，其余字段变了不必让整个 App 重渲染。
 */
function sameClaudeRunState(
  current: CommandResult<ClaudeLocalStatus> | null,
  next: CommandResult<ClaudeLocalStatus>,
): boolean {
  if (!current || current.status !== next.status) return false;
  return current.running === next.running
    && current.claudeRunning === next.claudeRunning
    && current.supported === next.supported
    && current.nodeAvailable === next.nodeAvailable
    && current.config?.enabled === next.config?.enabled;
}
/** 某张设置卡片所在的分类（深链「滚到版本与更新」之类）。 */
function settingsSectionsFor(sectionId: string): string[] {
  const entry = settingsNavEntries(true).find((candidate) => candidate.sections?.includes(sectionId));
  return entry?.sections ?? ["app-settings-general"];
}

function Badge({ status }: { status: string }) {
  return <UiBadge className={statusClass(status)} variant="secondary">{statusLabel(status)}</UiBadge>;
}

function contextEntriesWithLiveEntries(settings: BackendSettings, liveEntries: CodexContextEntries | null): CodexContextEntries {
  const commonEntries = contextEntriesFromSettings(settings);
  if (!liveEntries) return commonEntries;
  const liveByKind: Record<ContextKind, Map<string, CodexContextEntry>> = {
    mcp: new Map(liveEntries.mcpServers.map((entry) => [entry.id, entry])),
    skill: new Map(liveEntries.skills.map((entry) => [entry.id, entry])),
    plugin: new Map(liveEntries.plugins.map((entry) => [entry.id, entry])),
  };
  return {
    mcpServers: mergeLiveContextEntries(commonEntries.mcpServers, liveByKind.mcp),
    skills: mergeLiveContextEntries(commonEntries.skills, liveByKind.skill),
    plugins: mergeLiveContextEntries(commonEntries.plugins, liveByKind.plugin),
  };
}

function mergeLiveContextEntries(entries: CodexContextEntry[], liveEntries: Map<string, CodexContextEntry>): CodexContextEntry[] {
  const uniqueEntries = dedupeContextEntryList(entries);
  const merged = uniqueEntries.map((entry) => {
    const live = liveEntries.get(entry.id);
    return withLiveEntryState(entry, live);
  });
  const knownIds = new Set(uniqueEntries.map((entry) => entry.id));
  for (const liveEntry of liveEntries.values()) {
    if (!knownIds.has(liveEntry.id)) merged.push(liveEntry);
  }
  return merged;
}

function withLiveEntryState(entry: CodexContextEntry, live?: CodexContextEntry): CodexContextEntry {
  return live ? { ...entry, enabled: live.enabled } : entry;
}

/// 后端「降级但流程可继续」的状态。目前用于回填跳过（live config.toml 语法
/// 错误，issue #618）：要在提示用户的同时继续执行，不能当成失败中断。
function isDegradedStatus(status?: Status) {
  return status === "degraded";
}

function truncateSessionDeletePreview(value: string) {
  const normalized = value.trim();
  return normalized.length > 20 ? `${normalized.slice(0, 20)}...` : normalized;
}

function serializedBackendSettings(value: BackendSettings): string {
  const { revision: _revision, ...values } = normalizeSettings(value);
  return JSON.stringify(values);
}

function backendSettingsEqual(left: BackendSettings, right: BackendSettings): boolean {
  return serializedBackendSettings(left) === serializedBackendSettings(right);
}

function parsePort(value: string, fallback: number): number {
  const parsed = Number.parseInt(value, 10);
  return Number.isInteger(parsed) && parsed >= 1 && parsed <= 65535 ? parsed : fallback;
}

function relayProfileSwitchCommand(profile: RelayProfile): "clear_relay_injection" | "apply_relay_injection" | "apply_pure_api_injection" {
  if (isAggregateRelayProfile(profile)) return "apply_relay_injection";
  if (profile.relayMode === "pureApi") return "apply_pure_api_injection";
  if (profile.relayMode === "official" && !profile.officialMixApiKey) return "clear_relay_injection";
  if (profile.configContents.trim()) return "apply_relay_injection";
  return profile.officialMixApiKey ? "apply_relay_injection" : "clear_relay_injection";
}

function numberOrDefault(value: string, fallback: number) {
  const parsed = Number.parseInt(value, 10);
  return Number.isFinite(parsed) ? parsed : fallback;
}

/** 截图 / 预览用的 `?previewRoute=`（可以是旧 id）。 */
function initialPreviewRoute(): string | null {
  if (typeof window === "undefined") return null;
  return new URLSearchParams(window.location.search).get("previewRoute");
}

/** 启动落在首页；`?previewRoute=` 指定页面（旧 id 换成现在的页面），要看更新时落在设置页。 */
function loadInitialRoute(): Route {
  if (typeof window === "undefined") return "home";
  const params = new URLSearchParams(window.location.search);
  const previewRoute = initialPreviewRoute();
  const previewTarget = previewRoute ? resolveRouteAlias<string>(previewRoute) : null;
  if (previewTarget && isKnownRoute(previewTarget)) {
    return previewTarget;
  }
  if (params.get("showUpdate") === "1" || window.location.hash === "#about") {
    return "settings";
  }
  return "home";
}

/** 「关于」已经并进「设置」：启动时要看更新，就滚到版本与更新。 */
function initialSettingsFocus(): string | null {
  if (typeof window === "undefined") return null;
  const params = new URLSearchParams(window.location.search);
  return params.get("showUpdate") === "1" || window.location.hash === "#about" || initialPreviewRoute() === "about" ? "app-settings-update" : null;
}

// 供应商编辑纯函数依赖的默认设置与上下文全选（见 relay-profile-editing.ts）。
configureRelayProfileEditing({
  defaultRelayBaseUrl: () => defaultSettings.relayBaseUrl,
  defaultRelayProfiles: () => defaultSettings.relayProfiles,
  contextSelectionForAllEntries,
});
