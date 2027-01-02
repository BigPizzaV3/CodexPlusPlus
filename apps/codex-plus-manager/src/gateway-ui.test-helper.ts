import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { buildSync } from "esbuild";
import { isValidElement, type ReactElement } from "react";
import type { GatewayPayload, GatewayPoolEntry } from "./gateway-model.ts";

// 与 group-request-display.test.ts 一样在内存加载实际 TSX，保留组件之间的调用和共享 store。
const require = createRequire(import.meta.url);
const bundle = buildSync({
  stdin: { resolveDir: import.meta.dirname, contents: `
    export { ProvidersView, ProviderAdder, PasteAuthJsonDialog, useAccountLogin } from './GatewayProviders';
    export { LocalAccountProfile } from './ChatgptCompatSection';
    export { ProviderRowReadings, providerRowSubtitle } from './ProviderRowReadings';
    export { ProviderCredentialsHost } from './ProviderCredentialsHost';
    export { ProviderCredentialsDialog } from './ProviderCredentialsDialog';
    export { hasCredentialSettings } from './ProviderCredentials';
    export { ModelPicker } from './ProviderFormDialog';
    export { ProviderModelsDialog } from './ProviderModelsDialog';
    export { DynamicRoutingPanel } from './DynamicRoutingPanel';
    export { CodexModelGroupsSection, CodexProviderList } from './CodexConnectionMode';
    export { PoolProviderEditHost } from './CodexPoolEditHost';
    export { DirectProxyField, RelayProfileDetail } from './RelayEditor';
    export { useSettingsActions } from './use-settings-actions';
    export { useContextEntries } from './use-context-entries';
    export { useRelayActions } from './use-relay-actions';
    export { useSessionSync } from './use-session-sync';
    export { useSessionManagement } from './use-session-management';
    export { useMultiLaunch } from './use-multi-launch';
    export { SessionsView } from './AgentSessions';
    export { useTodayUsage } from './hub-shared';
    export { useAutoTakeover } from './use-auto-takeover';
    export { useWeixin } from './use-weixin';
    export { WeixinConnectScreen } from './WeixinPage';
    export { useUpdates } from './use-updates';
    export { ProviderGatewayProxyFields } from './ProviderExtrasDialog';
    export { onOpenRequestLog } from './UsageTabs';
    export { RequestLogScreen } from './RequestLogScreen';
    export { RequestBodyInspector } from './RequestBodyInspector';
    export { refreshGateway } from './gateway-store';
    export { RelayScreen } from './RelayScreen';
    export { ClaudeProviders } from './ClaudeProviders';
    export { ClaudePageExtensions } from './ClaudePageExtensions';
    export { EnhanceScreen } from './ExtensionsPage';
    export { HubOverview } from './HubOverview';
    export { GatewayProxyProfiles } from './network-proxy-profiles';
    export { GatewayPage } from './GatewayPage';
    export { AppDialogHost } from './app-dialog';
    export { DshPluginsPanel } from './DshPluginsPanel';
    export { healthItems, defaultSettings, normalizeSettings, SettingsAutoSave, CODEX_GATEWAY_RELAY_ID } from './app-shared';
    export { removeRelayProfile, relayProfileDeleteIssue, duplicateRelayProfile, reorderRelayProfiles, createRelayProfile } from './relay-profile-editing';
    export { SortableRows } from './SortableRows';
    export { MaintenanceScreen, GlobalSettingsScreen, AgentSettingsScreen, SharedServiceSettings } from './SettingsScreens';
    export { HomeScreen } from './HomeScreen';
    export { CodexLaunchButton } from './CodexLaunchButton';
    export { NoticeDialog } from './AppDialogs';
    export { AppSidebar, CustomizeTabs, settingsNavEntries, activeSettingsEntry } from './AppSidebar';
    export * from './routes';
    export { repoUrl, sourceLabel } from './SkillDrawers';
    export { SkillsPage } from './SkillsPage';
    export { Avatar, makeRun, moveOptionFocus } from './gateway-ui';
    export { publishGatewayPayload, takeGatewayJump, getGatewayState, subscribeGatewayState } from './gateway-store';
    export { connectedAgents, glanceAgents } from './gateway-model';
  ` },
  platform: "node", format: "cjs", bundle: true, write: false, packages: "external", jsx: "automatic",
  loader: { ".css": "empty" }, define: { "import.meta.url": JSON.stringify(import.meta.url) },
}).outputFiles[0].text;

// 同一个测试文件只编译一次；每次调用重新创建模块和 store，不共享应用状态。
const loadUI = new Function("require", "module", "exports", "document", "localStorage", "navigator", bundle);

type FixtureOptions = {
  // 只在显式测试异步加载时接管组件的 effect，默认仍不运行。
  useEffect?: typeof import("react").useEffect;
  userAgent?: string;
  writeClipboard?: (text: string) => Promise<void>;
  sortable?: (options: { id: string }) => unknown;
  pickDirectory?: (opts: unknown) => Promise<string | string[] | null>;
};

// 只浅渲染主动传入的组件，不运行副作用、轮询或真实桌面命令。
export function gatewayUI(
  invoke: (command: string, args?: any) => Promise<any> = async command => { throw Error(`Unexpected invoke: ${command}`); },
  options: FixtureOptions = {},
) {
  let slots: any[];
  let cursor: number;
  function useState(initial: any) {
    const state = slots, index = cursor++;
    if (!(index in state)) state[index] = typeof initial === "function" ? initial() : initial;
    return [state[index], (next: any) => { state[index] = typeof next === "function" ? next(state[index]) : next; }];
  }
  function mount(component: any, props = {}) {
    const state: any[] = [];
    return () => {
      slots = state;
      cursor = 0;
      return isValidElement(component) ? (component.type as Function)(component.props) : component(props);
    };
  }
  const mocks: Record<string, any> = {
    react: {
      ...require("react"), useState, useRef: (current: any) => useState({ current })[0],
      useDeferredValue: (value: unknown) => value, useEffect: options.useEffect ?? (() => {}), useLayoutEffect() {}, useId: () => `test-${cursor++}`,
      useMemo: (fn: Function) => fn(), useCallback: (fn: Function) => fn,
      useSyncExternalStore: (_subscribe: Function, snapshot: Function) => snapshot(),
    },
    "react-dom": { ...require("react-dom"), createPortal: (child: unknown) => child },
    "@tauri-apps/api/core": { invoke },
    "@tauri-apps/api/event": { listen: async () => () => {} },
    "@tauri-apps/plugin-dialog": { open: options.pickDirectory ?? (() => { throw Error("unexpected dialog"); }) },
    "@dnd-kit/core": { ...require("@dnd-kit/core"), useSensor: (sensor: unknown) => sensor, useSensors: (...sensors: unknown[]) => sensors },
    "@dnd-kit/sortable": { ...require("@dnd-kit/sortable"), useSortable: options.sortable ?? (() => ({})) },
  };
  const document = { body: {}, activeElement: null as unknown };
  const mod = { exports: {} as Record<string, any> };
  loadUI(
    (name: string) => mocks[name] ?? require(name), mod, mod.exports, document,
    { getItem: () => null }, { userAgent: options.userAgent ?? "node-test", clipboard: options.writeClipboard && { writeText: options.writeClipboard } },
  );
  return { ...mod.exports, mount, document } as Record<string, any> & { mount: typeof mount; document: typeof document };
}

export function nodes(tree: any): ReactElement<any>[] {
  if (Array.isArray(tree)) return tree.flatMap(nodes);
  if (!isValidElement<any>(tree)) return [];
  const { children, actions, aside, badges, viewSwitch } = tree.props;
  return [tree, ...nodes([children, actions, aside, badges, viewSwitch])];
}

export function find(tree: any, match: (props: any) => boolean) {
  const node = nodes(tree).find(({ props }) => match(props));
  assert.ok(node, `未找到组件 ${match}`);
  return node;
}

export function text(tree: any): string {
  if (Array.isArray(tree)) return tree.map(text).join("");
  if (isValidElement<any>(tree)) return text(tree.props.children);
  return typeof tree === "string" || typeof tree === "number" ? String(tree) : "";
}

export function action(tree: any, label: string) {
  return find(tree, p => p.onClick && (p.label === label || p["aria-label"] === label || text(p.children) === label)).props;
}

export function entry(id: string, patch: Partial<GatewayPoolEntry> = {}): GatewayPoolEntry {
  return { id, name: id, protocol: "responses", baseUrl: "https://example.test", models: ["m"], keyCount: 1, official: false, enabled: true, ...patch };
}

export function gatewayData(...pool: GatewayPoolEntry[]): GatewayPayload {
  return {
    gateway: { version: 1, bindings: {}, keyPolicy: { mode: "sticky" }, restoreOnExit: false },
    port: 57321, helperRunning: true, pool, groups: [], agents: [], health: { keys: [], providers: [] },
    codexProviders: [], claudeProviders: [], grokProfiles: [],
  } as GatewayPayload;
}
