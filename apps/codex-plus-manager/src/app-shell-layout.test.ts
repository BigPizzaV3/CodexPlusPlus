/** 外壳布局：一条侧栏（网关 / Agent / 工具），⌘K 面板，右下角提示卡。直接扫源码，防止结构被无意改回。 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";
import { appDeclarationSource, readAppSource } from "./app-source.test-helper.ts";

// 源码契约与 checkout 行尾无关，统一后仍保留全部结构与空白断言。
function readSource(path: string) {
  return readFileSync(new URL(path, import.meta.url), "utf8").replace(/\r\n/g, "\n");
}

const text = readAppSource();
const styles = readSource("./styles.css");
const app = ts.createSourceFile("App.tsx", text, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);

function functionSource(name: string) {
  const declaration = app.statements.find(
    (statement): statement is ts.FunctionDeclaration => ts.isFunctionDeclaration(statement) && statement.name?.text === name,
  );
  assert.ok(declaration, `${name} should exist`);
  return declaration.getText(app);
}

test("只保留一条侧栏，旧的图标栏和 Agent 子侧栏都已移除", () => {
  assert.doesNotMatch(text, /function ApplicationRail|function ToolSwitcher|className="sidebar"|className="app-rail"/);
  assert.match(functionSource("App"), /<AppSidebar\b/);
  assert.match(styles, /\.shell \{\n  grid-template-columns: 220px minmax\(0, 1fr\);/);
  assert.doesNotMatch(styles, /\.app-rail\b|\.tool-chip\b|\.rail-brand\b/);
});

test("本地服务在主侧栏只占一个入口，页内两个页签（服务与接入、路由）；Agent 点名字回到上次看的页面，没有就到各自的落脚页", () => {
  const sidebar = functionSource("AppSidebar");
  assert.doesNotMatch(sidebar, /className=\{`cx-side-card[^`]*`\} data-tour="hub"/);
  // 主侧栏没有本地服务（原聚合网关）一组。
  assert.doesNotMatch(sidebar, /data-group="gateway"|const gatewayEntries/);
  // 总览独立在主侧栏「首页」下面；「本地服务」保留一个入口、页内两个页签（服务与接入、路由），两者互不抢选中态。
  assert.match(sidebar, /\{ key: "hub", route: "hub", label: t\("总览"\), icon: LayoutDashboard, match: \["hub"\] \}/);
  assert.ok(sidebar.indexOf('key: "home"') < sidebar.indexOf('key: "hub"') && sidebar.indexOf('key: "hub"') < sidebar.indexOf('key: "customize"'));
  assert.match(sidebar, /\{ key: "localService", route: "gateway", label: t\("本地服务"\), icon: Waypoints, match: \["gatewaySettings", \.\.\.localServiceRoutes\] \}/);
  assert.match(text, /export const localServiceRoutes: Route\[\] = \["gateway", "gatewayRouting"\];/);
  assert.match(text, /export const isLocalServiceRoute = \(route: Route\) => route === "gatewaySettings" \|\| localServiceRoutes\.includes\(route\);/);
  assert.match(functionSource("App"), /isLocalServiceRoute\(route\) \? <LocalServiceTabs onChange=\{\(next\) => void navigate\(next\)\} value=\{route\} \/> : null/);
  // 旧深链跳到 gatewayProviders 时直接导向对应 Agent 的供应商页，不再进独立共享供应商页。
  assert.match(functionSource("App"), /if \(target === "gatewayProviders"\) \{/);
  assert.doesNotMatch(functionSource("settingsNavEntries"), /group: "service"/);
  assert.match(sidebar, /useGatewayPayload\(/);
  // 接入方式的状态点只在有 Agent 接入本地服务时画；网关数据第一次读回来之前用上次记下的结果。
  assert.match(sidebar, /const gatewayInUse = gateway \? connectedAgents\.size > 0 : loadCachedGatewayInUse\(\);/);
  assert.match(sidebar, /if \(gateway\) storeCachedGatewayInUse\(gatewayInUse\);/);
  assert.match(sidebar, /\{!gatewayInUse \? null : <i aria-hidden="true" className="side-dot" data-tone=\{access\.tone\} \/>\}/);
  assert.doesNotMatch(sidebar, /aria-label=\{t\("接入 Agent"\)\}/);
  assert.match(text, /const agentHomeRoute: Record<string, Route> = \{\s*codex: "relay",\s*claude: "claudeProviders",\s*"claude-desktop": "claudeDesktopProviders",\s*grok: "gateway",?\s*\}/);
  assert.match(text, /const agentEntryRoute = \(toolId: ToolId\) => agentTarget\(agentRoutes\(toolId\), lastAgentRoute\.get\(toolId\), agentHomeRoute\[toolId\] \?\? "relay"\)/);
  assert.match(functionSource("App"), /onOpenAgent=\{\(toolId, destination\) => void switchTool\(toolId, destination \?\? agentEntryRoute\(toolId\)\)\}/);
  assert.match(functionSource("App"), /if \(!globalNavigationRoutes\.includes\(route\)\) lastAgentRoute\.set\(activeTool, route\);/);
});

test("Agent 一行一个始终可见（与设计图一致）；点开 Agent 后它的全部页面都在内容区顶部的页签里", () => {
  const sidebar = functionSource("AppSidebar");
  // 在网关、全局管理、工具这些通用页面时 Agent 行不显示选中，侧栏同一时间只有一个选中项。
  assert.match(sidebar, /const current = tool\.id === activeTool && !onGlobalPage;/);
  assert.match(sidebar, /className=\{`cx-side-item \$\{current \? "active" : ""\} \$\{expanded && agentTabGroups/);
  // 当前 Agent 的页面缩进列在侧栏里它那一行下面，不再是内容区顶部的胶囊。
  assert.match(sidebar, /className="cx-side-subnav" role="group" aria-label=\{t\("Agent 页面"\)\}/);
  // 每个 Agent 的页面列表都挂着，收起的高度为 0（切换时才有高度过渡），不可聚焦。
  assert.match(sidebar, /\{\(\(\) => \{\n\s*const pages = agentTabGroups\(navigationSections, routeTool, tool\.id\)/);
  assert.match(sidebar, /<div className="cx-side-subnav-wrap" data-open=\{expanded\} inert=\{!expanded\}>/);
  // #2913：再点当前 Agent 收起 / 展开它的页面列表，不跳页；切到别的 Agent 时重新展开。
  assert.match(sidebar, /const expanded = current && collapsedAgent !== tool\.id;/);
  assert.match(sidebar, /if \(current\) \{\n\s*setCollapsedAgent\(\(value\) => \(value === tool\.id \? null : tool\.id\)\);\n\s*return;/);
  assert.match(sidebar, /aria-expanded=\{current \? expanded : undefined\}/);
  // 状态点表示接入方式而不是运行状态（运行状态在顶栏和 Codex 行的播放 / 停止键上）。
  assert.match(sidebar, /tone: "direct"/);
  const access = sidebar.slice(sidebar.indexOf("const access ="), sidebar.indexOf("return (", sidebar.indexOf("const access =")));
  assert.doesNotMatch(access, /running/);
  // 只有 Codex 和 Claude 行有播放 / 停止：其它命令行 Agent 没有常驻进程可启停。
  assert.match(sidebar, /\{tool\.id === "codex" && tool\.switchable \? \(\(\) => \{/);
  assert.match(sidebar, /const label = unattached \? t\("重启并挂载"\) : codexRun\.running \? t\("停止 Codex"\) : t\("启动 Codex"\);/);
  assert.match(sidebar, /aria-label=\{label\}/);
  assert.match(sidebar, /onClick=\{unattached \? codexRun\.onRestart : codexRun\.running \? codexRun\.onStop : codexRun\.onStart\}/);
  // Claude Desktop 行同样有播放 / 停止（Claude Desktop 本地模式），Claude Code 是命令行工具不放启动键。
  assert.match(sidebar, /\) : tool\.id === "claude-desktop" \? \(\(\) => \{/);
  // 启动模式是补丁副本时，播放键去 Desktop 增强页启动补丁版。
  assert.match(sidebar, /\{tool\.id === "claude-desktop" && claudeDelivery === "copy" && !claudeRun\.running \? \(/);
  assert.match(sidebar, /onClick=\{\(\) => onOpenAgent\("claude-desktop", "claude"\)\}/);
  assert.match(sidebar, /const label = claudeRun\.running \? t\("停止本地服务"\) : t\("启动 Claude Desktop"\);/);
  assert.match(sidebar, /onClick=\{claudeRun\.running \? claudeRun\.onStop : claudeRun\.onStart\}/);
  assert.match(sidebar, /title=\{claudeRun\.busy \? t\("处理中…"\) : claudeRun\.running \? t\("停止本地服务"\) : claudeRun\.unavailableReason \?\? t\("启动 Claude Desktop"\)\}/);
  assert.match(sidebar, /className="cx-side-run"\n\s*data-running=\{claudeRun\.running\}/);
  // 主动停止写 user_stopped，崩溃检测不把它当成意外停止。
  assert.match(text, /const stoppedByUser = result\.latest_launch\?\.phase === "user_stopped";/);
  const lib = readSource("../src-tauri/src/lib.rs");
  assert.match(lib, /commands::stop_codex_plus,/);
  // 侧栏里当前 Agent 下面缩进列出它的页面（连接与供应商 / 增强 / 皮肤 / 插件市场 / 微信 / 多开），按页面的 tool 归属过滤。
  assert.match(sidebar, /\.flatMap\(\(entry\) => entry\.routes\)\n[^\n]*\n\s*\.filter\(\(routeId\) => routeId !== "claudePatch" \|\| route === "claudePatch"\);\n\s*if \(pages\.length < 2\) return null;/);
  // Agent 没有概览页了；「连接与供应商」（原旧版供应商配置 + 旧版代理设置）排第一，是 Codex 自己的页面：直连用户每天在这里切供应商，
  // 不藏进设置；Codex 设置（启动参数、维护）在设置模式里。
  const sections = text.slice(text.indexOf("const navigationSections"), text.indexOf("const globalNavigationRoutes"));
  assert.match(sections, /\{ id: "providers", routes: \["relay", "claudeProviders", "claudeDesktopProviders"\] \}/);
  assert.doesNotMatch(text, /id: "overview"/);
  for (const id of ["providers", "enhance"]) assert.match(sections, new RegExp(`id: "${id}"`));
  assert.doesNotMatch(sections, /"agentSettings"|"relayEnvironment"/);
  assert.match(text, /const settingsModeRoutes = new Set<Route>\(\["settings", "agentSettings", "agentCache", "agentCollaboration"\]\);/);
  assert.doesNotMatch(text, /key: "codexConnection"|key: "legacyProxy"|key: "legacyRelay"/);
  assert.match(text, /id: "relay", get label\(\) \{ return t\("连接与供应商"\); \}/);
  // 内容区顶部不再画 Agent 页签。
  assert.doesNotMatch(functionSource("App"), /<AgentPageTabs\b/);
});

test("⌘K 打开命令面板，总览页渲染在 hub 路由", () => {
  const entry = functionSource("App");
  assert.match(entry, /event\.key\.toLowerCase\(\) === "k"/);
  assert.match(entry, /<CommandPalette commands=\{paletteCommands\}/);
  assert.match(entry, /route === "hub" \? \(\s*<HubOverview/);
});

test("启动 Codex 一眼可见：Codex 页面顶栏最右侧一个主按钮，侧栏播放键常显，都复用 launch / restart（#2744 / #2745）", () => {
  const entry = functionSource("App");
  const button = readSource("./CodexLaunchButton.tsx");
  const hub = readSource("./HubOverview.tsx");
  // 一份状态喂给顶栏、侧栏：运行中是「重启 Codex」，没找到 Codex 时置灰并说明原因。
  assert.match(entry, /const codexLaunch: CodexLaunchState = \{\n\s*running: codexAppRunning,\n\s*busy: launchPending,/);
  assert.match(entry, /overview\?\.codex_app\?\.status === "missing"\n\s*\? t\("没有找到 Codex 应用，请先安装 Codex"\)/);
  assert.match(entry, /onLaunch: \(\) => void actions\.launch\(\),\n\s*onRestart: \(\) => void actions\.restart\(\),/);
  // ⌘K 里的「启动 / 重启 Codex」保留。
  assert.match(entry, /label: codexAppRunning \? t\("重启 Codex"\) : t\("启动 Codex"\)/);
  // 按钮本身：文字随运行状态切换；置灰时提示挂在外层 span 上，悬停仍能看到原因。
  assert.match(button, /const label = state\.busy \? t\("处理中…"\) : state\.running \? t\("重启 Codex"\) : t\("启动 Codex"\);/);
  assert.match(button, /onClick=\{state\.running \? state\.onRestart : state\.onLaunch\}/);
  assert.match(button, /disabled=\{state\.busy \|\| unavailable\}/);
  assert.match(button, /<span className=\{`codex-launch \$\{className\}`\.trim\(\)\} data-running=\{state\.running\} data-unavailable=\{unavailable\} title=\{hint\}>/);
  assert.match(button, /variant="default"/);
  // 顶栏：只在 Codex 的页面里、排在页面操作挂载点之后。Codex++ 不只服务 Codex，
  // 网关、全局管理、工具类页面和 Claude Code / Grok 的页面都不放。
  // 万物皆拓展按 Agent 拆开后，Codex 的那一页本来就属于 Codex，不再要额外判断宿主。
  assert.match(entry, /const onCodexPage = routeTool\(route\) === "codex";/);
  assert.match(
    entry,
    /<div className="topbar-page-actions" data-topbar-actions \/>\n[\s\S]{0,400}\{onCodexPage \? <CodexLaunchButton className="topbar-codex-launch" size="sm" state=\{codexLaunch\} \/> : null\}/,
  );
  assert.equal(entry.match(/<CodexLaunchButton\b/g)?.length, 1, "启动按钮只在顶栏出现一次");
  const codexRoutes = text.slice(text.indexOf("const routes: Array"), text.indexOf("const navigationSections")).split("\n")
    .filter((line) => line.includes('tool: "codex"')).map((line) => /id: "(\w+)"/.exec(line)?.[1]);
  for (const id of ["relay", "multiLaunch", "enhance", "dreamSkin", "userScripts", "pluginMarket", "weixin", "agentSettings"]) {
    assert.ok(codexRoutes.includes(id), `${id} 属于 Codex，顶栏要显示启动按钮`);
  }
  for (const id of ["hub", "gatewayProviders", "gateway", "gatewayUsage", "sessions", "claude", "settings"]) {
    assert.ok(!codexRoutes.includes(id), `${id} 不属于 Codex，顶栏不放启动按钮`);
  }
  // 网关总览面向所有 Agent，不放专门的「启动 Codex」按钮。
  assert.doesNotMatch(hub, /CodexLaunchButton|codexLaunch/);
  assert.doesNotMatch(entry, /codexLaunch=\{codexLaunch\}/);
  // 侧栏播放键：常显、点击区放大、不依赖悬停；没找到 Codex 时置灰。
  const sidebar = functionSource("AppSidebar");
  assert.match(sidebar, /\(tool\.id === "codex" && tool\.switchable\) \|\| tool\.id === "claude-desktop" \? "has-run" : ""/);
  assert.match(sidebar, /disabled=\{codexRun\.busy \|\| \(!codexRun\.running && Boolean\(codexRun\.unavailableReason\)\)\}/);
  // 侧栏与「Agent 接入」里的 Codex 行共用同一份运行时对象，不再各写一份。
  assert.match(entry, /const codexRun = \{\n\s*running: codexAppRunning,\n\s*unattached: Boolean\(overview\?\.runtime_health\?\.codex_unattached\),\n\s*busy: launchPending,\n\s*unavailableReason: codexLaunch\.unavailableReason,\n\s*onStart: codexLaunch\.onLaunch,/);
  assert.match(entry, /codexRun=\{codexRun\}/);
  assert.match(entry, /<GatewayPage[\s\S]*?codexRun=\{codexRun\}/);
});

test("提示卡按语气分色、悬停暂停、不显示进度条，失败可复制详情", () => {
  const notice = functionSource("NoticeDialog");
  assert.match(notice, /noticeTone\(notice\.status\)/);
  assert.match(notice, /onMouseEnter=\{\(\) => setPaused\(true\)\}/);
  assert.match(notice, /tone === "error" && notice\.message/);
  assert.doesNotMatch(notice, /toast-progress/);
  assert.doesNotMatch(styles, /\.toast-progress\b|@keyframes toast-progress/);
});

test("Claude / Grok 的供应商配置页已去掉：要么经网关接入共享供应商，要么照 Agent 自己的配置直连", () => {
  assert.doesNotMatch(text, /id: "claudeRelay"/);
  assert.doesNotMatch(text, /id: "grok", get label/);
  assert.doesNotMatch(text, /<ClaudeProviderPage|function GrokScreen/);
  const sections = text.slice(text.indexOf("const navigationSections"), text.indexOf("const globalNavigationRoutes"));
  assert.doesNotMatch(sections, /"claudeRelay"|"grok"/);
  assert.match(sections, /"claude"/, "Claude 增强保留");
});

test("页面不再画第二条标题栏：PageHeader 和工具页的操作都送进外壳顶栏", () => {
  const management = readSource("./ManagementPages.tsx");
  const extra = readSource("./SkillsPage.tsx");
  const cache = readSource("./agent-cache.tsx");
  assert.match(management, /export function PageHeader\([^)]*\) \{\n  return <TopbarActions>\{actions\}<\/TopbarActions>;/);
  // Skills 页也用 ManagementPages 的 PageHeader，不再自己定义一份。
  assert.match(extra, /<PageHeader icon=/);
  assert.doesNotMatch(extra, /function Header\(/);
  for (const source of [management, extra]) assert.doesNotMatch(source, /className="mg-header"/);
  assert.match(cache, /<TopbarActions>/);
  assert.doesNotMatch(cache, /CardHeader|className="panel agent-cache-panel"/);
  // 顶栏里给页面操作留了单独的挂载点，排在「启动 / 重启 Codex」按钮左边。
  assert.match(text, /<div className="topbar-page-actions" data-topbar-actions \/>/);
});

test("紧凑密度层：管理页不再套外框，覆盖规则带 .shell 前缀不依赖加载顺序", () => {
  const layer = styles.slice(styles.indexOf("/* ── Graphite · 紧凑密度"));
  assert.match(layer, /\.shell \.mg-page \{\n  margin: 0 auto;\n  overflow: visible;\n  border: 0;/);
  // 层内每条规则都以 .shell 开头
  const selectors = [...layer.matchAll(/^([^\s/@}][^{]*)\{$/gm)].map((match) => match[1]);
  assert.ok(selectors.length > 20);
  for (const selector of selectors) assert.match(selector, /^\.shell /, selector);
});

test("请求日志、会话、MCP、Skills 拎成「全局管理」，管理所有 Agent，不再挂在 Codex 下面", () => {
  // 万物皆拓展按 Agent 拆开（Codex 的 userScripts、Claude Desktop 的 claudeExtensions），不在全局管理里。
  assert.match(text, /id: "userScripts", get label\(\) \{ return t\("万物皆拓展"\); \}/);
  // 「用量」入口在全局管理里：统计（gatewayUsage）与请求日志（requestLog）是同一页的两个页签。
  assert.match(text, /const managementNavigationRoutes: Route\[\] = \["gatewayUsage", "sessions", "context", "skills", "computerUse"\]/);
  assert.match(text, /const navAliasRoute: Partial<Record<Route, Route>> = \{ requestLog: "gatewayUsage" \};/);
  for (const id of ["requestLog", "sessions", "context", "skills"]) {
    const line = text.split("\n").find((row) => row.includes(`{ id: "${id}",`));
    assert.ok(line, id);
    assert.doesNotMatch(line, /tool: "codex"/, `${id} 不再只属于 Codex`);
  }
  const sections = text.slice(text.indexOf("const navigationSections"), text.indexOf("const globalNavigationRoutes"));
  assert.doesNotMatch(sections, /"requestLog"|"sessions"|"context"|"skills"/);
  // 侧栏第一组：首页、MCP 与 Skills（两个胶囊）、Computer Use（仅 macOS）、会话、用量、本地服务；万物皆拓展不在侧栏，在各 Agent 的页签里。
  const sidebar = functionSource("AppSidebar");
  assert.doesNotMatch(sidebar, /key: "extensions"|route: "userScripts"/);
  assert.match(sidebar, /\{ key: "customize", route: "context", label: t\("MCP 与 Skills"\), icon: Network, match: customizeRoutes, tour: "management" \}/, "导览的「全局管理」一步指到 MCP 与 Skills");
  assert.match(sidebar, /match: customizeRoutes/);
  assert.match(sidebar, /key: "usage"/);
  // 用量也记直连代理的请求，放在第一组。
  const general = sidebar.slice(sidebar.indexOf("const general: SideEntry[]"), sidebar.indexOf("const extensionItems"));
  assert.match(general, /\{ key: "usage", route: "gatewayUsage", label: t\("用量"\), icon: BarChart3, match: \["gatewayUsage", "requestLog"\] \}/);
  // 使用模式已经取消：第一组的入口全部显示，不再按模式过滤。
  assert.match(sidebar, /<div className="cx-side-group">\{general\.map\(renderEntry\)\}<\/div>/);
  assert.doesNotMatch(text, /routeVisible|visibleRoutes|agent-focus/);
  assert.match(text, /const customizeRoutes: Route\[\] = \["context", "skills"\];/);
  // 本地服务的几页不进设置模式。
  assert.doesNotMatch(text.slice(text.indexOf("const settingsModeRoutes"), text.indexOf("export const localServiceRoutes")), /"gateway/);
  // 网关的会话页并进「会话」：Codex 页签是完整的会话管理，其余页签是多 Agent 会话列表。
  assert.doesNotMatch(text, /"gatewaySessions"/);
  const entry = functionSource("App");
  // 默认是 Codex 页签（完整的会话管理）。
  assert.match(entry, /useState<SessionTab>\("codex"\)/);
  assert.match(entry, /route === "sessions" \? <SessionAgentTabs/);
  assert.match(entry, /route === "sessions" && sessionTab !== "codex" \? \(/);
  assert.match(entry, /<SessionsView agent=\{sessionTab\}/);
  assert.match(entry, /route === "sessions" && sessionTab === "codex" \? \(\s*<ProjectSessionPage/);
});

test("请求日志按 Agent 筛选；网关记录带 agent 字段，没有的算 Codex", () => {
  const screen = functionSource("RequestLogScreen");
  assert.match(screen, /const agentScope = agentFilter;/);
  assert.match(screen, /agentScope !== "all" && requestLogAgent\(entry\) !== agentScope/);
  assert.match(screen, /\[entries, filter, query, sessionFilter, agentScope, displayNames\]/);
  assert.match(functionSource("requestLogAgent"), /return entry\.agent \|\| "codex";/);
});

test("「Codex 连接」页顶部是连接方式（经网关 / 直连）：没接入时建议改用新版网关，接入后显示状态并能断开还原", () => {
  const app = functionSource("App");
  assert.match(app, /<LegacyRelayGatewayHint[\s\S]*onOpenGateway=\{\(\) => void navigate\("gateway"\)\}/);
  // 连接方式作为 connection 传进 RelayScreen，只在列表视图显示；旧版代理设置作为 advanced 收进同一页底部。
  assert.match(app, /\{route === "relay" \? \(\n\s*<RelayScreen/);
  assert.match(app, /connection=\{\(\n\s*<LegacyRelayGatewayHint/);
  assert.match(app, /advanced=\{\(\n\s*<ProxySettingsScreen/);
  // 旧入口 relayEnvironment 在 navigate 里换成这一页并展开「高级」。
  assert.match(app, /advancedOpen=\{relayAdvancedOpen\}/);
  assert.match(app, /setRelayAdvancedOpen\(target === "relayEnvironment"\);/);
  assert.match(app, /onDisconnect=\{\(\) => setLegacyDisconnectOpen\(true\)\}/);
  assert.match(app, /legacyDisconnectOpen \? \(\s*<AgentDisconnectDialog/);
  assert.match(app, /invoke<GatewayResult>\("disable_gateway_binding", \{ agent: "codex", previewToken \}\)/);
  assert.doesNotMatch(app, /"disable_gateway_binding", \{ agent: "codex" \}/);
  const hint = functionSource("LegacyRelayGatewayHint");
  assert.match(hint, /t\("可改用共享供应商"\)/);
  assert.match(hint, /form\.activeRelayId === CODEX_GATEWAY_RELAY_ID/);
  assert.match(hint, /t\("Codex 当前经 Codex\+\+ 本地服务"\)/);
  assert.match(hint, /t\("Codex 已从本地服务切回直连"\)/);
  // 一行：标题写现在怎么连（经 Codex++ 本地服务 / 直连 · 供应商名），右侧切换 + 三点菜单；断开并还原在菜单里。
  assert.match(hint, /\? t\("经 Codex\+\+ 本地服务"\)/);
  assert.match(hint, /tf\("直连 · \{0\}", \[direct\.name \|\| t\("未命名供应商"\)\]\)/);
  assert.match(hint, /\{viaGateway \? <MenuItem danger onClick=\{onDisconnect\}>\{t\("断开并还原"\)\}<\/MenuItem> : null\}/);
  // 列表里托管的网关供应商单独标出，只能「使用」，不能编辑、删除。
  const card = functionSource("SortableRelayProfileCard");
  assert.match(card, /const gatewayManaged = profile\.id === CODEX_GATEWAY_RELAY_ID;/);
  assert.match(card, /<CxBadge>\{t\("共享供应商"\)\}<\/CxBadge>/);
  assert.match(card, /\{gatewayManaged \? null : \(\s*<span className="cx-relay-menu" onClick=\{\(event\) => event\.stopPropagation\(\)\}>/);
  // 和「共享」分页、Claude 的供应商页同一种行：CxRow 的结构、共享头像、CxBadge 标签，右侧「使用」是 cx-secondary。
  assert.match(card, /className=\{`cx-row cx-row-clickable cx-relay-row/);
  assert.match(card, /<span className="cx-row-icon"><Avatar baseUrl=\{profile\.baseUrl\} name=\{name\} size="sm" \/><\/span>/);
  assert.match(card, /<div className="cx-row-controls">\s*\{gatewayManaged \|\| !poolLink \? null : <PoolLinkControl/);
  assert.doesNotMatch(card, /relay-tag|relay-index|relay-active-badge|relay-summary/);
  // 次要操作在三点菜单里；删除走公共确认（先查占用再二次确认）。
  assert.match(card, /<Menu label=\{t\("供应商操作"\)\}>/);
  assert.match(card, /confirmRemoveRelayProfile\(form, profile, actions, "relay"\)/);
  // 直连和共享供应商一份列表：经本地服务时列表照常显示（不再整块换成接管卡片），顶部的切换卡片只在孤立状态出现。
  assert.match(hint, /if \(!orphan\) return null;/);
  const relay = functionSource("RelayScreen");
  assert.match(relay, /const takenOverByGateway = normalized\.activeRelayId === CODEX_GATEWAY_RELAY_ID;/);
  assert.match(relay, /\{normalized\.relayProfilesEnabled \? \(\n\s*<CxSection/);
  assert.doesNotMatch(relay, /className="cx-takeover"/);
  // 两种连接方式共用同一份供应商列表（CodexProviderList）：聚合 = 多选开关，直连 = 单选「使用」，
  // 当前模式不支持的条目折叠收在列表下方一行；顶部点「直连」直接切换视图，点某家「使用」直接切过去。
  assert.match(relay, /const actualMode: CodexConnectionMode = takenOverByGateway \? "aggregate" : "direct";/);
  assert.match(relay, /const \[viewMode, setViewMode\] = useState<CodexConnectionMode>\(actualMode\);/);
  assert.match(relay, /<CodexProviderList[\s\S]*?mode=\{mode\}[\s\S]*?profiles=\{visibleProfiles\}/);
  // 供应商列表是主体、放最前面；连接方式和聚合时的默认模型在「供应商」分区标题行右侧，不再单独占一张卡。
  assert.match(relay, /<CxSection\n\s*aside=\{\(\n\s*<>[\s\S]*?<CodexModeControls[\s\S]*onAggregate=\{\(\) => \{[\s\S]*?onConnectGateway\?\.\(\);[\s\S]*?\}\}[\s\S]*onDirect=\{\(\) => setViewMode\("direct"\)\}/);
  assert.doesNotMatch(relay, /<CodexModeCard/);
  assert.match(relay, /if \(takenOverByGateway && profileId !== CODEX_GATEWAY_RELAY_ID\) \{\n\s*if \(onSwitchDirectFromGateway\) \{\n\s*onSwitchDirectFromGateway\(profileId\);/);
  assert.match(relay, /const visibleProfiles = normalized\.relayProfiles\.filter\(\(profile\) => profile\.id !== CODEX_GATEWAY_RELAY_ID\);/);
  assert.doesNotMatch(relay, /providerView|<CxFilters/);
  // 统一列表的聚合开关改的是 Codex 绑定的排除名单，且不再跳去「本地服务」管理；
  // ChatGPT 账号同时支持直连和聚合，已有 ChatGPT 账号时隐藏多余的空壳 OpenAI Official。
  const unifiedList = functionSource("CodexProviderList");
  assert.match(unifiedList, /"set_gateway_pool_member", \{ agents: \["codex"\], id: entry\.id, used: !aggOn \}/);
  assert.match(unifiedList, /\{0\} 家仅支持聚合模式/);
  assert.match(unifiedList, /isChatgptAccount && entry \? \(\s*<button[^>]*onClick=\{\(\) => openPoolDialog\(\{ kind: "edit", id: entry\.id, scope: "full" \}\)\}[^>]*>\s*\{t\("重置券"\)\}/s);
  assert.match(readSource("./CodexPoolEditHost.tsx"), /resetCredits=\{entry\.account === "chatgpt" \? <ResetCreditsRow\b/);
  assert.match(readSource("./ProviderFormDialog.tsx"), /<div className="pf-body">\s*\{subscriptionEditing \? resetCredits : null\}/);
  assert.match(unifiedList, /\{0\} 家仅支持直连模式/);
  // 合并规则在共用模块里（Codex 里的供应商页经 42 分片用同一份），管理器从那里引入。
  assert.match(readSource("./codex-unified-providers.ts"), /return item\.profile !== null \|\| item\.poolEntry\?\.account === "chatgpt";/);
  assert.match(readSource("./codex-unified-providers.ts"), /if \(isPureOfficial && hasChatgptAccount && options\?\.activeOfficialExternalId !== profile\.id\)/);
  assert.match(readSource("./CodexConnectionMode.tsx"), /from "\.\/codex-unified-providers";/);
  assert.match(app, /invoke<NativeAuthResult>\("set_codex_login_identity", \{ kind: "account", accountRef \}\)/);
  assert.doesNotMatch(unifiedList, /在「本地服务」里管理/);
  assert.match(app, /if \(result\.status === "ok"\) await switchAfterDisconnect\(\);/);
  // 直连供应商默认就在共享供应商里（引用），不再有「加入共享供应商」的提醒和「不再提示」。
  assert.doesNotMatch(relay, /nudgeDismissed|DIRECT_POOL_NUDGE_KEY/);
});

test("Skills 与 MCP 同一种行：每个 Skill 一行，右侧每个 Agent 一枚开关胶囊，不再有页面自己的配色和按钮尺寸", () => {
  const extra = readSource("./SkillsPage.tsx");
  const css = readSource("./ManagementPages.css");
  assert.match(extra, /<CxRow className="cx-skill-row"/);
  // 列数组是每一行的属性，按隐藏设置过滤并追加探测到的扩展 Agent，用 useMemo 保持引用稳定。
  assert.match(extra, /const agentColumns = useMemo<string\[\]>\(\n\s*\(\) => resolveSkillAgentColumns\(filterVisibleMcpAgents\(MCP_AGENTS, hiddenAgents, showGrok\), data\?\.agentSkillsDirs, MCP_AGENTS\)/);
  // 行里每个 Agent 一枚开关；分组标题同一列是这一组的批量开关。
  assert.match(extra, /agentColumns\.map\(\(agent\) => \{[\s\S]*?return <AgentToggle /);
  assert.match(extra, /agentColumns\.map\(\(agent\) => <GroupAgentSelect /);
  assert.doesNotMatch(extra, /mg-agent-toggle|mg-skill-group-select|cx-agent-pill/);
  assert.doesNotMatch(css, /\.dark \.mg-skills-page|\.mg-skills-page \.mg-primary|\.mg-skills-page :is\(\.mg-button/);
});

test("安装维护并进 Codex 设置：在设置模式的「Codex」分类里，设置页下方渲染维护内容，旧路由跳到设置", () => {
  const app = functionSource("App");
  // 旧路由在入口处经 route-aliases 换成现在的页面，渲染分支里不再出现旧 id。
  assert.match(app, /const next = target === "overview" \? agentEntryRoute\(activeTool\) : resolveRouteAlias<Route>\(target\);/);
  assert.match(app, /\{route === "agentSettings" \? \(/);
  assert.doesNotMatch(app, /route === "maintenance"|route === "about"|route === "relayEnvironment"|route === "recommendations"/);
  assert.match(text, /\{ key: "codex", label: "Codex", icon: AppWindow, route: "agentSettings", group: "agent"/);
  // 分类目录交给侧栏，页内不再有左侧目录；分组卡片 id 仍然保留，深链照常。
  assert.doesNotMatch(text, /codexSettingsSections/);
  const ids = ["codex-settings-check", "codex-settings-startup", "codex-settings-takeover", "codex-settings-manual-launch"];
  // 每个分组是一节（CxSection），id 挂在节的最外层。
  for (const id of ids) assert.match(text, new RegExp(`<CxSection(?:(?!<CxSection)[\\s\\S])*?\\bid="${id}"`));
  // 常用的在上，不常用的额外启动参数放进维护页最后的「高级」卡片，和手动启动在一起。
  assert.match(app, /<MaintenanceScreen[\s\S]*?advanced=\{\(\n\s*<AgentSettingsScreen/);
  const maintenance = functionSource("MaintenanceScreen");
  assert.match(maintenance, /<CxSection id="codex-settings-manual-launch" title=\{t\("高级"\)\}>\n\s*<CxCard>\n\s*\{advanced\}/);
  // 同一个 Codex 路径只显示一次：换路径、清除保存的路径在「Codex 应用」那一行的菜单里。
  assert.doesNotMatch(maintenance, /t\("当前识别"\)|t\("保存的应用路径"\)/);
  assert.match(maintenance, /actions\.chooseCodexAppPath\("folder"\)/);
  assert.match(maintenance, /actions\.clearCodexAppPath\(\)/);
  // Linux 下允许选择无扩展名的可执行文件，文案与选择器不硬编码 .exe/.app 过滤（#3557）。
  assert.match(maintenance, /t\("选择可执行文件"\)/);
  assert.match(app, /title: t\("选择可执行文件"\)/);
});

test("页内目录收成单列：分组锚点不再显示；增强页不再分页签；设置模式内容限宽", () => {
  for (const page of ["settings-page enhance-page sectioned-page cx-enhance-page", "settings-page codex-settings-page", "weixin-connect-page sectioned-page cx-page"]) {
    assert.ok(text.includes(`className="${page}"`), page);
  }
  const layer = readSource("./cursor-ui.css");
  assert.match(layer, /:root \.shell \.sectioned-page \{\n  display: flex;\n  flex-direction: column;/);
  assert.match(layer, /:root \.shell \.screen\[data-settings-mode="true"\] > \* \{\n  width: min\(100%, var\(--cx-content-narrow\)\);/);
  // 增强页只剩总开关和独立模式，内置拓展的页签随设置一起搬进 Codex。
  assert.doesNotMatch(text, /className="enhance-tabs/);
  // 「（实验）」和「需重启」从文字里拿出来做成标题旁的小标签。
  const toggle = functionSource("FeatureToggle");
  assert.match(toggle, /EXPERIMENTAL_TITLE\.test\(title\)/);
  assert.match(toggle, /RESTART_HINT\.test\(detail\)/);
});

test("开关行只有开关本身可点：全局一条规则拦掉 label 的整行切换，整行没有手型和悬停底色", () => {
  // 所有窗口启动时装一次，在捕获阶段拦；各页面的开关行不用各自处理。
  const main = readSource("./main.tsx");
  assert.match(main, /import \{ installSwitchOnlyClicks \} from "\.\/switch-only";/);
  assert.match(main, /const hash = window\.location\.hash;\n[^\n]*\n  installSwitchOnlyClicks\(\);/);
  assert.match(readSource("./switch-only.ts"), /doc\.addEventListener\("click", \(event\) => \{\n    if \(blocksSwitchRowClick\(event\.target\)\) event\.preventDefault\(\);\n  \}, true\);/);
  // 手型只在开关图形上；禁用时是禁止光标。
  assert.match(styles, /\.toggle-switch-visual \{\n  cursor: pointer;/);
  assert.match(styles, /input:disabled ~ \.toggle-switch-visual,\n\.switch-row\.is-disabled \.toggle-switch-visual,\n\.feature-toggle\.disabled \.toggle-switch-visual \{\n  cursor: not-allowed;\n\}/);
  // 整行不再有悬停底色，行本身也不设手型。
  const allCss = ["./styles.css", "./cursor-ui.css", "./cx-pages-agents.css", "./cx-pages-settings.css", "./cx-pages-gateway.css", "./cx-pages-resources.css"].map(readSource).join("\n");
  assert.doesNotMatch(allCss, /\.(?:switch-row|feature-toggle)(?:\.[\w-]+)*:hover/);
  for (const row of ["switch-row", "feature-toggle"]) {
    const base = styles.match(new RegExp(`\\n\\.${row} \\{\\n([^}]*)\\}`));
    assert.ok(base, `${row} base rule should exist`);
    assert.doesNotMatch(base[1], /cursor:/);
  }
});

test("插件市场的规则都带 .shell 前缀：正式版 styles.css 后加载，同权重的 .panel { padding: 0 } 会盖掉它们", () => {
  const css = readSource("./PluginMarketScreen.css").replace(/\/\*[\s\S]*?\*\//g, "").replace(/@keyframes[^{]*\{[^{}]*\{[^}]*\}\s*\}/g, "");
  const selectors = [...css.matchAll(/(?:^|[{}])\s*([^{}@]+?)\s*\{/g)].map((match) => match[1].trim()).filter(Boolean);
  assert.ok(selectors.length > 20);
  for (const group of selectors) for (const selector of group.split(",")) assert.match(selector.trim(), /^\.shell[ .:]/, selector);
  // 有深色版图标的只显示和外壳主题对应的那张。
  assert.match(css, /\.shell\.dark \.plugin-market-icon img\[data-variant="light"\],\s*\.shell:not\(\.dark\) \.plugin-market-icon img\[data-variant="dark"\] \{\s*display: none;/);
});

test("导入供应商弹窗：只有文字那块占满宽度，头像（也是 span）保持固定尺寸", () => {
  const css = readSource("./GatewayPage.css");
  assert.doesNotMatch(css, /\.gw-import-item > span \{/);
  assert.match(css, /\.gw-import-item > span:not\(\.gw-avatar\) \{[^}]*flex: 1/);
  assert.match(css, /\.gw-import-item > \.gw-avatar \{[^}]*flex: none/);
});

test("代理设置按归属拆开：本地服务与请求避震移到网关设置（新旧共用），旧版页只留旧版专用的两项", () => {
  // 旧版代理设置不再是单独的路由，旧 id 打开「连接与供应商」并展开「高级」。
  assert.doesNotMatch(text, /id: "relayEnvironment", get label/);
  const shared = functionSource("SharedServiceSettings");
  // 本地服务一节；标题悬停说明新旧共用。
  assert.match(shared, /t\("本地服务"\)/);
  assert.match(shared, /t\("本地服务和旧版本地协议代理共用这些设置"\)/);
  assert.match(shared, /<CxSection /);
  assert.match(shared, /helperMaxRequestBodyMib/);
  // 「请求避震」（#3336 恢复，默认关闭）单独一节，放在本地服务选项下面；说明里写清与 Codex 原生重试的分工。
  const retry = functionSource("RequestRetrySettings");
  assert.match(retry, /<CxSection title=\{<span title=\{t\("本地服务和旧版本地协议代理共用这些设置"\)\}>\{t\("请求避震"\)\}<\/span>\}>/);
  assert.match(retry, /protocolProxyAutoRetry: !retry/);
  assert.match(retry, /request_max_retries \/ stream_max_retries/);
  assert.match(retry, /protocolProxyAutoRetryStatusCodes/);
  assert.match(functionSource("App"), /extraSections=\{\s*<Suspense fallback=\{null\}>\s*<RequestRetrySettings form=\{settingsForm\} onFormChange=\{setSettingsForm\} \/>/);
  const legacy = functionSource("ProxySettingsScreen");
  assert.doesNotMatch(legacy, /helperMaxRequestBodyMib|protocolProxyAutoRetryMaxAttempts/);
  assert.match(legacy, /const takenOverByGateway = form\.activeRelayId === CODEX_GATEWAY_RELAY_ID;/);
  assert.match(legacy, /t\("目录外模型映射（旧版）"\)/);
  // 跳去网关设置的那一行没用，删掉；环境检测全部正常时只占一行。
  assert.doesNotMatch(legacy, /本地服务与请求避震|onOpenGatewaySettings/);
  const env = functionSource("RelayEnvironmentScreen");
  assert.match(env, /const failed = result \? checks\.filter\(\(check\) => !check\.passed\) : \[\];/);
  assert.match(env, /\{failed\.map\(\(check\) => \(/);
  // 「高级」全是直连专用：被网关接管时整块不显示（配置切换被关掉时仍显示，好重新打开）。
  // 现在和「切换时保留」「ChatGPT 入口解锁」一起折在列表下面的「更多设置」里。
  assert.match(functionSource("RelayScreen"), /<details className="cx-set-disclosure cx-set-disclosure-first cx-codex-advanced"[\s\S]*?\{takenOverByGateway && normalized\.relayProfilesEnabled \? null : \(\n\s*<>\n\s*<CxRow/);
  assert.match(functionSource("App"), /<SharedServiceSettings[\s\S]*?form=\{settingsForm\}/);
});

test("首页：状态、精选推荐、其他赞助商、常用入口；广告只在首页，首页是侧栏第一项和启动落脚页", () => {
  const app = functionSource("App");
  assert.match(app, /\{route === "home" \? \(\n\s*<HomeScreen\n\s*ads=\{ads\}/);
  assert.equal((text.match(/<HomeScreen\b/g) ?? []).length, 1);
  assert.doesNotMatch(text, /SponsorBoard|FloatingSponsor/);
  // 侧栏主模式第一项；旧「推荐内容」路由跳到首页，设置模式里不再有这一项。
  assert.match(functionSource("AppSidebar"), /const general: SideEntry\[\] = \[\n\s*\{ key: "home", route: "home", label: t\("首页"\), icon: House, match: \["home"\] \},/);
  assert.match(app, /case "home":\n\s*loads\.push\(refreshAds\(true\)\);/);
  assert.doesNotMatch(text.slice(text.indexOf("const settingsModeRoutes"), text.indexOf("const customizeRoutes")), /"recommendations"/);
  const home = functionSource("HomeScreen");
  // 首页不能全是广告：先是 Agent 双卡状态与薄型概览条，再是精选推荐和更多赞助商。
  const order = ['title={t("状态")}', 'className="home-metrics"', 'title={t("精选推荐")}', 'title={t("更多赞助商")}'].map((needle) => home.indexOf(needle));
  assert.ok(order.every((index, position) => index > 0 && (position === 0 || index > order[position - 1])), String(order));
  assert.match(home, /className="home-agent-grid"/);
  assert.match(home, /const gatewayInUse = connected\.size > 0;/);
  // Codex 卡直达 Codex 自己的供应商页，不是网关的共享供应商；Codex 的页面先切到 Codex 再打开。
  assert.match(home, /onClick=\{\(\) => onOpenAgent\("codex", "relay"\)\}/);
  assert.doesNotMatch(home, /route: "gatewayProviders"/);
  assert.match(app, /onOpenAgent=\{\(agent, destination\) => void switchTool\(agent, destination \?\? agentEntryRoute\(agent\)\)\}/);
  // 推荐：置顶位不管几个都上横幅（单条左图右文、多条均分列排）；推荐池的赞助商不能上横幅；其他赞助商全部列出不折叠；同一家去重。卡片上不再单独标「推广」，赞助性质由这一节标题旁的说明交代。
  assert.match(home, /const heroes = topAds;/);
  assert.match(home, /const rest = adPool\.filter\(\(ad\) => ad\.type === "sponsor"\);/);
  assert.match(home, /data-single=\{heroes\.length === 1 \|\| undefined\}/);
  assert.match(home, /"--hero-cols": heroes\.length/);
  assert.match(home, /\{rest\.map\(\(ad\) => \(/);
  assert.doesNotMatch(home, /showAllAds|rest\.slice\(0, 3\)/);
  assert.match(home, /!topIdentities\.has\(adIdentity\(ad\)\)/);
  assert.match(home, /\.filter\(\(ad\) => ad\.type === "sponsor"\)/);
  assert.doesNotMatch(home, /t\("推广"\)/);
  assert.match(home, /<span>\{t\("赞助商推荐：支持 Codex\+\+ 的服务"\)\}<\/span>/);
  // 精选卡片不用 button：旧版 WebKit 里 button 做网格项会被大图撑宽、整页错位。
  assert.match(home, /<div\n\s*className="home-hero"/);
  assert.doesNotMatch(home, /<button[^>]*className="home-hero"/);
  assert.match(functionSource("featuredAds"), /filter\(\(ad\) => !isExpiredAd\(ad\)\)/);
});

test("Codex 经本地服务：沿用上次接入设置（「共享」分页里选的那家换成默认模型），切回直连先预览还原", () => {
  const app = functionSource("App");
  // 切到本地服务：和「Agent 接入」开关同一条命令，沿用上次的绑定；池空或模型不在池里时说明原因并带去对应页面。
  assert.match(app, /const draft = \{ \.\.\.draftFromBinding\(previous\), \.\.\.\(model \? \{ model \} : \{\}\) \};\n\s*const issue = validateDraft\(draft, payload\);/);
  assert.match(app, /onConnectGateway=\{\(\) => void connectCodexGateway\(\)\}/);
  assert.match(app, /invoke<GatewayResult>\("save_gateway_binding", \{ agent: "codex", binding: \{ \.\.\.bindingFromDraft\(draft, previous\), enabled: true \}, reconnect: true \}\)/);
  assert.match(app, /onConnect=\{\(\) => void connectCodexGateway\(\)\}/);
  const hint = functionSource("LegacyRelayGatewayHint");
  // 两段式切换在「连接方式」标题右侧；切回直连走 onDisconnect（断开并还原的预览对话框）。
  assert.match(hint, /className="mg-segmented cx-connection-switch" role="radiogroup"/);
  assert.match(hint, /onClick=\{connect\}\n\s*role="radio"/);
  assert.match(hint, /onClick=\{onDisconnect\}\n\s*role="radio"/);
  // 网关里没有接入记录（孤立状态）时切换按钮换成「切回直连」。
  assert.match(hint, /\{orphan \? <button className="cx-primary" onClick=\{onDisconnect\} type="button">\{t\("切回直连"\)\}<\/button> : modeSwitch\}/);
});

test("「连接与供应商」页编辑弹窗不提前返回，所有 hook 都在返回 JSX 之前", () => {
  const screen = functionSource("RelayScreen");
  assert.doesNotMatch(screen, /if \(detailProfile\) \{/);
  const bodyReturn = screen.indexOf("return (\n    <div className=\"mg-page");
  assert.ok(bodyReturn > 0);
  const after = screen.slice(bodyReturn);
  assert.doesNotMatch(after, /\n  (?:const|let) [^\n]*\buse[A-Z]\w*\(/, "return 之后不能再调用 hook");
  assert.ok(screen.indexOf("const [showOtherAgents") < bodyReturn);
});

test("直连供应商默认以引用的方式在共享供应商里：不再挂「已在共享供应商」标签，也不再有逐个 / 全部加入", () => {
  const link = functionSource("useCodexPoolLink");
  // 按池里的引用（linkedCodexRelay，旧版复制品看来源）认，不再列「还能加入」的直连供应商。
  assert.match(link, /entry\.linkedCodexRelay === profileId \|\| entry\.source === `codex:\$\{profileId\}`/);
  // 只剩故障转移（聚合）还能按一下搬成模型组，走网关「导入供应商」同一条命令。
  assert.match(link, /item\.source === "aggregate" && profileIds\.includes\(item\.id\)/);
  assert.match(link, /invoke<GatewayResult>\("import_gateway_providers", \{ items: \[\{ source: "aggregate", id: profileId \}\]/);
  assert.doesNotMatch(link, /item\.source === "codex"/);
  const control = functionSource("PoolLinkControl");
  assert.doesNotMatch(control, /t\("已在共享供应商"\)/);
  assert.doesNotMatch(control, /t\("加入共享供应商"\)/);
  const screen = functionSource("RelayScreen");
  assert.match(screen, /const poolLink = useCodexPoolLink\(actions, normalized\.relayProfiles\.map\(\(profile\) => profile\.id\)\);/);
  // 「N 个还没加入共享供应商 · 全部加入」的提示去掉了。
  assert.doesNotMatch(screen, /cx-pool-hint|addAll|nudgeDismissed/);
  assert.match(functionSource("SortableRelayProfileCard"), /\{gatewayManaged \|\| !poolLink \? null : <PoolLinkControl link=\{poolLink\} profileId=\{profile\.id\} \/>\}/);
});

test("「显示其他 Agent 的供应商」：Codex 页统一列表按归属筛，数目跟着变，来源标记统一", () => {
  const screen = functionSource("RelayScreen");
  assert.match(screen, /const \[showOtherAgents, setShowOtherAgents\] = useShowOtherAgents\("codex"\);/);
  assert.match(screen, /const sharedEntries = entriesForPage\(gatewayPayload\?\.pool \?\? \[\], "codex", showOtherAgents\);/);
  // 「供应商 N」：聚合与直连共用同一份列表，计数稳定不变。
  assert.match(screen, /count=\{unifiedProviderCount \|\| undefined\}/);
  // 勾选收进「供应商」标题行的三点菜单（列表才是主体）。
  assert.match(screen, /<MenuItem\n\s*checked=\{showOtherAgents\}\n\s*onClick=\{\(\) => setShowOtherAgents\(!showOtherAgents\)\}/);
  assert.match(screen, /entries=\{sharedEntries\}/);
  const list = functionSource("CodexProviderList");
  assert.match(list, /<OwnerBadge entry=\{entry\} page="codex" \/>/);
});

test("Codex 被网关接管时隐藏旧版供应商功能；总开关关闭时保留恢复入口（#2801）", () => {
  const screen = functionSource("RelayScreen");
  assert.doesNotMatch(screen, /actions=\{takenOverByGateway \? null : \(/);
  // 总开关收进页面底部「高级」；关闭时页面顶部一条提示带「打开配置切换」。
  // 被网关接管时整个「高级」不显示；只有总开关被关掉时才显示，好把它重新打开。
  assert.match(screen, /\{takenOverByGateway && normalized\.relayProfilesEnabled \? null : \(\r?\n\s*<>[\s\S]*?<Switch[\s\S]*?label=\{t\("启用供应商配置切换"\)\}/);
  assert.match(screen, /onClick=\{\(\) => void saveRelaySettings\(\{ \.\.\.normalized, relayProfilesEnabled: true \}\)\}/);
  // 加进来的供应商两种方式都能用（直连供应商以引用的方式就在共享供应商里），按钮不再分「添加直连供应商」。
  assert.match(screen, /onClick=\{openCatalog\}[^>]*>\s*<Plus \/>\s*\{t\("添加供应商"\)\}/);
  assert.match(screen, /重新开启只恢复配置写入能力，不会切换直连供应商或断开当前本地服务/);
  // 导入只写旧版供应商列表、不动 Codex 配置，接管期间也要能从 cc-switch 导入。
  const header = screen.slice(screen.indexOf("<PageHeader"), screen.indexOf("{connection}"));
  assert.doesNotMatch(header, /takenOverByGateway \? null : \(?\s*<button className="cx-secondary" onClick=\{\(\) => setThirdPartyImportOpen\(true\)\}/);
  assert.match(header, /<button className="cx-secondary" onClick=\{\(\) => setThirdPartyImportOpen\(true\)\} type="button">\s*<Download \/>\s*\{t\("从第三方导入"\)\}/);
  assert.doesNotMatch(screen, /disabled=\{takenOverByGateway\}/);
});

test("多开页可以直接编辑、删除供应商：删除先查占用再二次确认，网关托管项不给入口（#2801）", () => {
  const screen = functionSource("CodexMultiLaunchScreen");
  // 编辑就地打开同一个供应商详情页，返回 / 保存后回到多开列表。
  assert.match(screen, /<RelayProfileDetail\r?\n\s+profile=\{detailProfile\}/);
  assert.match(screen, /onBack=\{\(\) => setDetailProfileId\(null\)\}/);
  assert.match(screen, /onClick=\{\(\) => setDetailProfileId\(profile\.id\)\}/);
  // 删除：先用旧版列表同一套占用检查，再提醒运行中的多开实例，最后危险确认。
  // 删除和旧版列表共用同一个确认：先查占用，再提醒运行中的多开实例，最后危险确认、返回删掉后的设置。
  assert.match(screen, /confirmRemoveRelayProfile\(normalized, profile, actions, "multiLaunch"\)/);
  const remove = functionSource("confirmRemoveRelayProfile");
  const issue = remove.indexOf("relayProfileDeleteIssue(settings, profile.id)");
  const confirm = remove.indexOf("appConfirm(message");
  const save = remove.indexOf("removeRelayProfile(settings, profile.id)");
  assert.ok(issue > 0 && confirm > issue && save > confirm, "删除必须先查占用、再确认、最后保存");
  assert.match(remove, /runningInstancesForProfile\(actions\.multiLaunchInstances, profile\.id\)/);
  assert.match(remove, /danger: true/);
  // 旧版供应商列表的「删除供应商」也走这个确认，不再点了就直接写盘。
  assert.match(functionSource("SortableRelayProfileCard"), /confirmRemoveRelayProfile\(form, profile, actions, "relay"\)/);
  assert.match(screen, /const gatewayManaged = profile\.id === CODEX_GATEWAY_RELAY_ID;/);
  // 编辑 / 删除收进行尾三点菜单；网关托管项没有菜单，整行也不可点。
  assert.match(screen, /\{gatewayManaged \? null : \(\r?\n\s+<Menu label=/);
  assert.match(screen, /onClick=\{gatewayManaged \? undefined : \(\) => setDetailProfileId\(profile\.id\)\}/);
  assert.match(screen, /disabled=\{normalized\.relayProfiles\.length <= 1\}/);
  // 使用中的供应商给出标记；导入入口指到旧版供应商页。
  assert.match(screen, /\{active \? <CxBadge>\{t\("使用中"\)\}<\/CxBadge> : null\}/);
  assert.match(screen, /onClick=\{onOpenRelay\}/);
  assert.match(functionSource("App"), /<CodexMultiLaunchScreen\r?\n\s+form=\{settingsForm\}\r?\n\s+relayFiles=\{relayFiles\}\r?\n\s+onOpenRelay=\{\(\) => void navigate\("relay"\)\}/);
  // 网关接管期间从多开进详情页，不能「设为当前」绕过断开并还原。
  assert.match(functionSource("RelayProfileDetail"), /isNew \|\| form\.activeRelayId === CODEX_GATEWAY_RELAY_ID \? null : \(/);
});

test("直连供应商编辑页统一为居中标签弹窗，且不再在供应商内选接入方式", () => {
  const detail = functionSource("RelayProfileDetail");
  const editor = functionSource("RelayProfileEditor");
  assert.match(detail, /createPortal\(/);
  assert.match(detail, /className="gw-modal-backdrop gw-portal"/);
  assert.match(detail, /className="pf-modal relay-edit-modal"/);
  assert.match(detail, /className="pf-tabs"/);
  assert.match(detail, /className="pf-foot relay-edit-modal-foot"/);
  assert.doesNotMatch(editor, /relay-mode-options/);
  assert.doesNotMatch(editor, /SavedAuthAccountField/);
  // 打开编辑弹窗时列表留在背景里，不再整页替换。
  assert.doesNotMatch(functionSource("RelayScreen"), /if \(detailProfile\) \{\s*return \(\s*<RelayProfileDetail/);
  assert.doesNotMatch(functionSource("CodexMultiLaunchScreen"), /if \(detailProfile\) \{\s*return \(\s*<RelayProfileDetail/);
  // 网关层的价格、限速、本地服务代理合并进同一个弹窗，Codex 列表三点菜单不再单列「网关设置」。
  assert.match(detail, /<ProviderPriceFields/);
  assert.match(detail, /<ProviderLimitsFields/);
  assert.match(editor, /<ProviderGatewayProxyFields/);
  assert.match(detail, /"save_gateway_provider_extras"/);
  assert.match(detail, /"save_gateway_provider_limits"/);
  assert.match(detail, /<ProviderTestDialog/);
  assert.doesNotMatch(readSource("./CodexConnectionMode.tsx"), /t\("网关设置"\)/);
  assert.match(readSource("./CodexConnectionMode.tsx"), /openPoolDialog\(\{ kind: "test", id: entry\.id \}\)/);
});

test("用量图表有鼠标交互：整列感应、高亮当天、浮出明细卡", () => {
  const usage = readSource("./GatewayUsage.tsx");
  assert.match(usage, /className="gw-bar-hit"/);
  assert.match(usage, /className="gw-chart-tip"/);
  const css = readSource("./GatewayPage.css");
  assert.match(css, /\.gw-chart\[data-hovering="true"\] \.gw-bar:not\(\[data-active="true"\]\)/);
  assert.match(css, /\.gw-usage-row:hover/);
});

test("Agent 没有概览页：页签里没有、内容区不再渲染，旧的 overview 跳到当前 Agent 的落脚页", () => {
  const app = functionSource("App");
  assert.doesNotMatch(app, /<OverviewScreen|route === "overview"/);
  assert.doesNotMatch(readSource("./routes.ts"), /id: "overview"/);
  assert.match(app, /const next = target === "overview" \? agentEntryRoute\(activeTool\) : resolveRouteAlias<Route>\(target\);/);
  // 从侧栏点当前 Agent 回到它上次停的页面，不再去概览。
  assert.match(app, /else if \(globalNavigationRoutes\.includes\(route\)\) await navigate\(agentEntryRoute\(toolId\), \{ fromSwitch: true \}\);/);
  assert.match(readSource("./route-aliases.ts"), /overview: "relay",/);
  // 请求日志仍可按 Agent 预选过滤（从「用量」跳过去时）。
  assert.match(app, /<RequestLogScreen\s+initialAgent=\{requestLogAgentFilter\}/);
});

test("「关于」并进「设置」：侧栏底部只留齿轮，设置模式一个分类一页，旧的关于入口换到版本与更新", () => {
  const sidebar = functionSource("AppSidebar");
  assert.match(sidebar, /onClick=\{\(\) => openSettings\("settings", \["app-settings-general"\]\)\}/);
  const app = functionSource("App");
  // 只渲染侧栏选中分类的卡片（不再注入隐藏样式）；深链到某张卡片时换到它所在的分类。
  assert.doesNotMatch(app, /settingsSections\.map\(\(id\) => `:not\(#\$\{id\}\)`\)/);
  assert.match(app, /<GlobalSettingsScreen\n\s*sections=\{settingsSections\}/);
  assert.match(app, /<AboutScreen\n\s*sections=\{settingsSections\}/);
  assert.match(functionSource("GlobalSettingsScreen"), /\{shown\("app-settings-doctor"\) \? <ConfigDoctorPanel \/> : null\}/);
  assert.match(functionSource("AboutScreen"), /\{shown\("app-settings-logs"\) \? <div className="cx-set-group" id="app-settings-logs">/);
  // 日志与诊断在分类显示时才读；切分类不再整页重读。
  assert.match(app, /const settingsLogsShown = route === "settings" && settingsSections\.includes\("app-settings-logs"\);/);
  assert.match(app, /if \(next !== route\) void navigate\(next\);/);
  assert.match(app, /if \(settingsFocus\) setSettingsSections\(settingsSectionsFor\(settingsFocus\)\);/);
  const entries = appDeclarationSource("settingsNavEntries");
  for (const id of ["app-settings-general", "app-settings-config", "app-settings-doctor", "app-settings-update", "app-settings-logs", "app-settings-diagnostics", "app-settings-about"]) {
    assert.ok(entries.includes(`"${id}"`), `${id} 要归到某个设置分类`);
  }
  assert.match(app, /if \(target === "about"\) setSettingsFocus\("app-settings-update"\);/);
  assert.ok(app.indexOf("<GlobalSettingsScreen") < app.indexOf("<AboutScreen"));
  const ids = [...new Set([...entries.matchAll(/"(app-settings-[a-z]+)"/g)].map((match) => match[1]))];
  assert.equal(ids.length, 7);
  // 「配置体检」的分组卡片由 ConfigDoctorPanel 自带，其余都在 App.tsx 里。
  const sections = `${text}\n${readSource("./ConfigDoctorPanel.tsx")}`;
  for (const id of ids) assert.match(sections, new RegExp(`id="${id}"`));
});

test("Computer Use 的客户端列表同「本地服务」的 Agent 列表：已接入 / 未接入两节，每行图标 + 开关，不再画三列拓扑", () => {
  const page = readSource("./ComputerUsePage.tsx");
  assert.doesNotMatch(page, /HubTopology|data-node="cu-core"/);
  assert.match(page, /count=\{connectedClients\.length\} title=\{t\("已接入"\)\}/);
  assert.match(page, /className="cx-section-toggle" onClick=\{\(\) => setOthersOpen\(!othersShown\)\}/);
  // 一个都没接入时「未接入」直接展开。
  assert.match(page, /const othersShown = othersOpen \?\? connectedClients\.length === 0;/);
  // 每行：客户端图标、配置路径，右侧开关接入 / 移除；自定义目录的添加行在「未接入」末尾。
  assert.match(page, /icon=\{<AgentGlyph agent=\{cuAgentIcon\[kind\]\} \/>\}/);
  assert.match(page, /onToggle=\{\(\) => void mutateTarget\(id, registered \? "uninstall" : "install"\)\}/);
  assert.match(page, /\{othersShown \? <CxCard>\{otherClients\.map\(renderClient\)\}\{renderCustomAdd\(\)\}<\/CxCard> : null\}/);
  // 配置路径不再在「高级」里把客户端再列一遍。
  assert.doesNotMatch(page, /配置路径与自定义目录/);
});

test("启动引导是挂在应用顶层的两步向导，进度卡投到侧栏；导览单独打开，旧用户可从设置重开", () => {
  const app = functionSource("App");
  // 向导挂在应用顶层（设置模式的侧栏没有卡位，挂在侧栏里会被卸载）；进度卡的位置由侧栏交出来。
  assert.match(app, /const onboardingSetup = setupOpen && !setupChecking \? \(\s*<OnboardingSetup\n\s*key=\{setupRun\}\n\s*open=\{wizardOpen\}\n\s*onOpenChange=\{setWizardOpen\}\n\s*cardSlot=\{setupSlot\}/);
  assert.match(app, /<AppSidebar\n\s*setupSlotRef=\{setSetupSlot\}/);
  assert.match(app, /<CommandPalette[^\n]*\n\s*\{onboardingSetup\}/);
  assert.match(functionSource("AppSidebar"), /\{setupSlotRef \? <div className="cx-side-setup" ref=\{setupSlotRef\} \/> : null\}/);
  // 使用模式问卷已经取消，不再有它的弹窗。
  assert.doesNotMatch(app, /AgentFocusDialog|useAgentFocus|agentFocusOpen/);
  assert.match(app, /\{tourOpen && !wizardOpen \? <Suspense fallback=\{null\}><OnboardingTour onClose=\{closeTour\} \/><\/Suspense> : null\}/);
  assert.match(app, /window\.localStorage\.setItem\(TOUR_STORAGE_KEY, String\(TOUR_VERSION\)\)/);
  // 进度卡和自动打开都由记录决定（预览模式不显示），判定见 onboarding-setup-store。
  assert.match(app, /const \[setupOpen, setSetupOpen\] = useState\(setupCardNeeded\);/);
  assert.match(app, /const \[setupChecking, setSetupChecking\] = useState\(setupAutoOpenPossible\);/);
  // 自动打开等启动流程最先发出的那次设置读取（#2936），打开的同时记下出现过。
  assert.match(app, /void resolveSetupAutoOpen\(async \(\) => \(await settingsLoad\)\?\.managerAgentFocus\)\.then\(\(autoOpen\) => \{\n\s*if \(autoOpen\) \{\n(?:\s*\/\/[^\n]*\n)*\s*markSetupSeen\(\);\n\s*setSetupOpen\(true\);\n\s*setWizardOpen\(true\);\n\s*\}\n\s*setSetupChecking\(false\);/);
  // 向导、导览开着时不弹命令面板和更新提示。
  assert.match(app, /if \(wizardOpen \|\| tourOpen\) return;\s*setPaletteOpen/);
  assert.match(app, /updatePrompt && !wizardOpen && !tourOpen/);
  const settingsScreen = functionSource("GlobalSettingsScreen");
  assert.match(settingsScreen, /onClick=\{onOpenSetup\}/);
  assert.match(settingsScreen, /onClick=\{onOpenTour\}/);
  // 设置页里点「重新打开引导」：换 key 让向导从第一步开始，并退出设置模式（进度卡在主侧栏里）。
  assert.match(app, /onOpenSetup=\{\(\) => \{\n(?:\s*\/\/[^\n]*\n)*\s*setSetupRun\(\(run\) => run \+ 1\);\n\s*setSetupOpen\(true\);\n\s*setWizardOpen\(true\);\n\s*void navigate\(safeReturnRoute\(lastMainRoute\.current, hiddenSidebarAgents\)\);/);
  // 点「开始导览」：先回到进设置前的页面（导览高亮的入口在主侧栏里）。
  assert.match(app, /onOpenTour=\{\(\) => \{\n(?:\s*\/\/[^\n]*\n)*\s*void navigate\(safeReturnRoute\(lastMainRoute\.current, hiddenSidebarAgents\)\);\n\s*setTourOpen\(true\);/);
  const model = readSource("./onboarding-model.ts");
  const sidebar = functionSource("AppSidebar");
  for (const match of model.matchAll(/target: "([^"]+)"/g)) {
    const target = match[1];
    const anchored = target.startsWith("nav-") ? sidebar.includes(`tour: "${target}"`) : sidebar.includes(`data-tour="${target}"`) || sidebar.includes(`tour: "${target}"`);
    assert.ok(anchored, `引导目标 ${target} 在侧栏里没有锚点`);
  }
});

test("设置页「版本与更新」：已是最新时不显示旧版本的安装包和说明；有新版本时说明收进可展开区", () => {
  const about = functionSource("AboutScreen");
  // 只有有新版本时才显示安装包名；已在后台下好时主按钮是「安装」。
  assert.match(about, /latest && update\?\.assetName \?/);
  assert.match(about, /ready \? t\("安装"\) : t\("下载并安装"\)/);
  assert.match(about, /title=\{t\("有可用更新时自动下载"\)\}/);
  assert.match(about, /\{update\?\.updateAvailable && update\.releaseSummary \? \(\n\s*<details className="app-update-notes[^"]*">/);
  assert.doesNotMatch(about, /<Metric label=\{t\("状态"\)\}/);
});

test("Computer Use 的页签与会话页等同一种下划线页签（tp-tabs），不再改写 mg-tabs", () => {
  const page = readSource("./ComputerUsePage.tsx");
  assert.match(page, /<div className="tp-tabs cu-tabs" role="tablist"/);
  const css = readSource("./ComputerUsePage.css");
  assert.doesNotMatch(css, /\.mg-tabs\.cu-tabs/);
});

test("供应商头像在任何列表里都不参与伸缩：挑选弹层、导入弹窗都出过被拉成横条的问题", () => {
  const css = readSource("./GatewayPage.css");
  assert.match(css, /span\.gw-avatar\[data-size\] \{\s*flex: none;/);
  assert.doesNotMatch(css, /\.gw-select-item span \{/);
});

test("网关页的 Agent 图标：Claude Code / Grok 用遮罩按文字颜色绘制，不再把黑色单色图当 <img>", () => {
  for (const name of ["GatewayAgents.tsx", "TrayPanel.tsx", "GatewayPage.tsx"]) {
    const source = readSource(`./${name}`);
    assert.doesNotMatch(source, /src=\{agentIcon\(/, name);
  }
  const css = readSource("./GatewayPage.css");
  assert.match(css, /\.gw-agent-mono \{[^}]*mask: var\(--gw-agent-icon\)/);
});

test("内层滚动的页面（网关各页、Computer Use）滚动区延伸到窗口边，滚动条不压内容", () => {
  const css = readSource("./styles.css");
  assert.match(css, /\.shell :is\(\.gw-content, \.cu-content\) \{[^}]*width: calc\(100% \+ 20px\);[^}]*margin-right: -20px;[^}]*padding-right: 20px;/);
});

test("会话页可以删除会话，不再有「在终端继续」；Claude Code / Grok 走 delete_agent_session，Codex 走 delete_local_session", () => {
  const sessions = readSource("./AgentSessions.tsx");
  assert.doesNotMatch(sessions, /在终端继续|resume_agent_session/);
  assert.match(sessions, /"delete_agent_session"/);
  assert.match(sessions, /"delete_local_session"/);
  assert.match(sessions, /appConfirm\(/);
  const lib = readSource("../src-tauri/src/lib.rs");
  assert.match(lib, /gateway_commands::delete_agent_session,/);
});

test("会话页列出 Claude Desktop 的会话：标出 Desktop / 已归档，恢复命令用 cliSessionId，删除前提示先退出 Desktop", () => {
  const sessions = readSource("./AgentSessions.tsx");
  // Desktop / 已归档是行标题旁的小标签（CxRow 的 badges）。
  assert.match(sessions, /session\.surface === "desktop" \? <CxBadge title=\{t\("Claude Desktop 里的会话"\)\}>Desktop<\/CxBadge>/);
  assert.match(sessions, /session\.archived \? <CxBadge>\{t\("已归档"\)\}<\/CxBadge>/);
  assert.match(sessions, /const id = session\.resumeId \?\? session\.id;/);
  assert.match(sessions, /需要先退出 Claude Desktop/);
  const commands = readSource("../src-tauri/src/gateway_commands.rs");
  assert.match(commands, /sessions::list_claude_sessions_with_desktop\(/);
  assert.match(commands, /"claude" if desktop => \{\n\s*if codex_plus_core::computer_use::claude_desktop_running\(\)/);
});

test("添加供应商是弹出框，不再铺在共享供应商页面里；池为空时显示引导", () => {
  const providers = readSource("./GatewayProviders.tsx");
  assert.match(providers, /className="gw-modal gw-catalog-modal"/);
  assert.match(providers, /\{catalogOpen \? \(\n\s*<ProviderCatalog/);
  assert.doesNotMatch(providers, /showCatalog/);
  assert.match(providers, /className="gw-card gw-pool-empty"/);
});

test("侧栏一级分组标题比子项醒目，快速跳转的快捷键按平台显示且弱化（#2778）", () => {
  assert.match(functionSource("AppSidebar"), /<kbd>\{paletteShortcut\}<\/kbd>/);
  assert.doesNotMatch(functionSource("AppSidebar"), /<kbd>⌘K<\/kbd>/);
  // 快捷键弱化成次要文字色（现行侧栏是 cursor-ui.css 的 cx-side-*，旧 .side-* 样式已删）。
  assert.match(readSource("./cursor-ui.css"), /:root \.shell \.cx-side-search kbd \{[^}]*color: hsl\(var\(--muted-foreground\)\);/);
});

test("Codex 在它自己的窗口里退出后，侧栏 / 顶栏的运行状态能跟上（#2778）", () => {
  const entry = functionSource("App");
  assert.match(entry, /invoke<boolean \| null>\("codex_app_running"\)/);
  assert.match(entry, /!isWindowVisible\(\)/);
  assert.match(entry, /running !== codexAppRunning\) void refreshOverview\(true\)/);
  assert.match(text, /const codexRunningPollMs = 5_000;/);
});

test("外部启动、没挂载增强脚本的 Codex：健康检查提示并给「重启并挂载」，侧栏停止按钮染色", () => {
  const health = functionSource("healthItems");
  assert.match(health, /overview\?\.runtime_health\?\.codex_unattached\n    \? \{/);
  assert.match(health, /status: "unattached",\n      ok: false,/);
  assert.match(health, /action: "restart" as const,/);
  assert.match(functionSource("statusLabel"), /unattached: t\("未挂载"\)/);
  assert.match(functionSource("App"), /unattached: Boolean\(overview\?\.runtime_health\?\.codex_unattached\)/);
  assert.match(text, /const unattached = codexRun\.running && codexRun\.unattached;/);
  assert.match(text, /onClick=\{unattached \? codexRun\.onRestart : codexRun\.running \? codexRun\.onStop : codexRun\.onStart\}/);
  assert.match(text, /unattached \? <RotateCcw aria-hidden="true" \/>/);
  assert.match(readSource("./cursor-ui.css"), /\.cx-side-run\[data-unattached="true"\]:not\(:disabled\) \{\n  color: hsl\(var\(--status-warning\)\);/);
});

test("万物皆拓展按 Agent 拆开：Codex、Claude Desktop 各在自己的页签里，不是侧栏一级入口；Grok 不在侧栏 Agent 列表", () => {
  const sections = text.slice(text.indexOf("const navigationSections"), text.indexOf("const routeTool"));
  assert.match(sections, /"claudePatch", "claudeExtensions", "enhance", "pluginMarket", "userScripts"/, "两个 Agent 的增强页签里各一页");
  assert.doesNotMatch(text.match(/const globalNavigationRoutes: Route\[\] = \[[^\]]*\]/)![0], /"userScripts"|"claudeExtensions"/);
  assert.match(text, /\{ id: "claudeExtensions", get label\(\) \{ return t\("万物皆拓展"\); \}, icon: FileCode2, tool: "claude-desktop" \}/);
  assert.match(text, /\{ id: "userScripts", get label\(\) \{ return t\("万物皆拓展"\); \}, icon: FileCode2, tool: "codex" \}/);
  assert.match(text, /const hiddenSidebarTools = new Set<string>\(\["grok"\]\);/);
  assert.match(text, /setToolEntries\(expandSidebarTools\(\(result\.tools \?\? \[\]\)\.filter\(\(tool\) => !hiddenSidebarTools\.has\(tool\.id\)\)\)\);/);
  // 上次停在被隐藏的工具上时回到 Codex。
  assert.match(text, /setActiveTool\(visibleActiveTool\(result\.activeTool\)\);/);
  assert.match(text, /setActiveTool\(visibleActiveTool\(normalized\.activeTool\)\);/);
});

test("供应商详情页不再 absolute 盖住吸顶标题：打开时 .screen 改纵向 flex 不滚动（#2888）", () => {
  const css = readSource("./styles.css");
  // .screen 让出滚动：详情页在文档流里占满剩余高度，内部由 .relay-detail-body 滚。
  assert.match(css, /\.screen:has\(\.relay-detail-page\) \{\n  display: flex;\n  flex-direction: column;\n  overflow: hidden;/);
  // 详情页本身不再是覆盖 .screen 的 absolute 层。
  const rule = css.match(/\.screen \.relay-detail-page \{[^}]*\}/)?.[0] ?? "";
  assert.match(rule, /position: relative;/);
  assert.match(rule, /inset: auto;/);
  assert.match(rule, /flex: 1 1 auto;/);
});

test("侧栏 Claude 播放键读 claude_local_status / claude_local_action，不做轮询", () => {
  const entry = functionSource("App");
  // App 传进侧栏的是一份轻量状态：running / busy / unavailableReason + 启停回调。
  assert.match(entry, /claudeRun=\{claudeRun\}/);
  // 代理活着、或 Claude 还挂在我们的代理端口上（代理已退）都算在跑，按钮才会给「停止」。
  assert.match(entry, /const claudeAttached = Boolean\(claudeRunStatus\?\.running \|\| claudeRunStatus\?\.localProcess\);/);
  assert.match(entry, /const claudeRun = \{\n\s*running: claudeAttached,/);
  assert.match(entry, /unavailableReason: !claudeRunStatus\n\s*\? null/);
  assert.match(entry, /onStart: \(\) => void claudeLocalRunAction\("launch"\),\n\s*onStop: \(\) => void claudeLocalRunAction\("stop"\),/);
  // 探测一次就够：读状态要查进程和钥匙串，App 层不轮询。
  assert.match(entry, /invoke<CommandResult<ClaudeLocalStatus>>\("claude_local_status"\)/);
  assert.match(entry, /invoke<CommandResult<ClaudeLocalStatus>>\("claude_local_action", \{ action \}\)/);
  assert.doesNotMatch(
    entry.slice(entry.indexOf("const refreshClaudeLocalRun"), entry.indexOf("const claudeRunStatus")),
    /setTimeout|setInterval/,
  );
  // Claude 正开着时 launch 会被后端拒绝，前端直接置灰并给原因。
  assert.match(entry, /Claude 正在运行，请先完全退出，再从 Codex\+\+ 启动/);
});

test("「Agent 接入」的 Codex 行复用同一份启动状态；Claude 页把新状态回传给 App 的侧栏键", () => {
  const entry = functionSource("App");
  // 只穿一层：App → GatewayPage → AgentsView，总览的接入弹窗不传就不显示按钮。
  assert.match(entry, /<GatewayPage[\s\S]*?codexRun=\{codexRun\}/);
  const gatewayPage = readSource("./GatewayPage.tsx");
  assert.match(gatewayPage, /codexRun\?: CodexRunControls/);
  assert.match(gatewayPage, /<AgentsView busy=\{busy\} codexRun=\{codexRun\}/);
  // 页面里启动 / 停止后回调把状态交给 App，侧栏按键不用轮询。
  assert.match(entry, /onLocalStatus=\{\(status\) => \{/);
  assert.match(entry, /claudeLocalMemo\.status = status;/);
  assert.match(entry, /setClaudeLocalRun\(\(current\) => \(sameClaudeRunState\(current, status\) \? current : status\)\)/);
  assert.match(text, /function sameClaudeRunState\(/);
});

test("切换页面时正文在原地淡入、不位移，标题行和页签不动", () => {
  const cursorUi = readSource("./cursor-ui.css");
  // .screen 按 route 重建，入场动画才会在每次切换时重放。
  assert.match(functionSource("App"), /<section\s+className=\{`screen [\s\S]*?key=\{route\}/);
  // 标题行、页签（「统计 / 请求」这类页签也换 route）和右下角悬浮提示不参与。
  const rule = cursorUi.match(/:root \.shell \.screen > :not\(\.cx-page-head, \.tp-tabs, \.cx-float-hint\) \{\n([^}]*)\}/);
  assert.ok(rule, "page enter rule should exist");
  assert.match(rule[1], /animation: cx-page-enter 320ms ease-out;/);
  // 不带 fill-mode / will-change；只动透明度、不位移：一挪一现显得生硬，
  // 而且没有 transform 正文就不会成为 position: fixed 弹层的包含块。
  assert.doesNotMatch(rule[1], /\b(both|forwards)\b|will-change/);
  const keyframes = cursorUi.match(/@keyframes cx-page-enter \{\n([\s\S]*?)\n\}\n/);
  assert.ok(keyframes, "cx-page-enter keyframes should exist");
  assert.match(keyframes[1], /from \{\n    opacity: 0;\n  \}/);
  assert.doesNotMatch(keyframes[1], /transform|translate|scale|\bto \{|100%/);
  // .screen 容器自身仍不做动画（整页位移会带着吸顶标题一起动）。
  assert.match(styles, /\.shell :is\(\.topbar, \.screen\) \{\n  animation: none;\n  transition: none;\n\}/);
});

test("侧栏切换不生硬：子页面列表展开 / 收起有高度过渡，选中底色是一块滑动的色块", () => {
  const sidebar = functionSource("AppSidebar");
  const cursorUi = readSource("./cursor-ui.css");
  // 高度过渡：外层 grid 行高 0fr ↔ 1fr，内层裁切；收起后才隐藏（visibility 延后到过渡结束）。
  assert.match(cursorUi, /:root \.shell \.cx-side-subnav-wrap \{\n  display: grid;\n  grid-template-rows: 0fr;[\s\S]*?visibility: hidden;\n  transition:\n    grid-template-rows 220ms var\(--motion-ease\),\n    visibility 0s linear 220ms;\n\}/);
  assert.match(cursorUi, /:root \.shell \.cx-side-subnav-wrap\[data-open="true"\] \{\n  grid-template-rows: 1fr;\n  visibility: visible;/);
  assert.match(cursorUi, /:root \.shell \.cx-side-subnav-clip \{\n  min-height: 0;\n  overflow: hidden;\n\}/);
  // 色块：主导航和设置目录各一个，跟着选中项、Agent 和展开状态走。
  assert.equal(sidebar.match(/<i aria-hidden="true" className="cx-side-indicator" \/>/g)?.length, 2);
  assert.equal(sidebar.match(/className="cx-side-nav"[^>]*ref=\{navRef\}/g)?.length, 2);
  assert.match(sidebar, /useSideIndicator\(navRef, \[settingsMode, route, settingsSections\.join\(","\), activeTool, collapsedAgent \?\? "", activeExtensionKey \?\? ""\]\.join\("\|"\)\);/);
  // 色块垫在条目下面；接管后条目自己不铺选中底色（没接管时照旧自己铺，所以原规则保留）。
  assert.match(cursorUi, /:root \.shell \.cx-side-indicator \{\n  position: absolute;[\s\S]*?z-index: -1;[\s\S]*?background: hsl\(var\(--accent\)\);[\s\S]*?pointer-events: none;/);
  assert.match(cursorUi, /:root \.shell \.cx-side-nav\[data-indicator\] :is\(\.cx-side-item\.active:not\(\.has-subnav\), \.cx-side-subitem\.active\):hover \{\n  background: transparent;\n\}/);
  assert.match(cursorUi, /:root \.shell \.cx-side-item\.active \{\n  background: hsl\(var\(--accent\)\);/);
  // 收起的列表里的选中项不算目标；系统「减弱动态效果」时直接对齐。
  const indicator = readSource("./side-indicator.ts");
  assert.match(indicator, /element\.closest\('\.cx-side-subnav-wrap\[data-open="false"\]'\)/);
  assert.match(indicator, /prefers-reduced-motion: reduce/);
});

test("标题行右侧的按钮同一种外形：30px 高、8px 圆角、12.5px 字，主按钮实底、次按钮描边", () => {
  const cursorUi = readSource("./cursor-ui.css");
  // 主按钮、次按钮、通用 Button（启动 Codex / 启动 Claude）一起收到同一个外形。
  const shape = cursorUi.match(/:root \.shell \.cx-page-head \.topbar-actions :is\(\.cx-primary, \.cx-secondary, button\.bg-primary\) \{\n([^}]*)\}/);
  assert.ok(shape, "page head button shape rule should exist");
  for (const declaration of ["height: 30px;", "padding: 0 12px;", "border-radius: 8px;", "box-shadow: none;", "font-size: 12.5px;"]) {
    assert.ok(shape[1].includes(declaration), declaration);
  }
  // 只统一外形，不动底色和描边：主次之分保留。
  assert.doesNotMatch(shape[1], /background|border:|border-color|color:/);
  assert.match(cursorUi, /:root \.shell \.cx-page-head \.topbar-actions :is\(\.mg-icon-button, \.gw-icon-button\) \{\n  width: 30px;\n  height: 30px;\n  border-radius: 8px;\n\}/);
  // 启动 Codex 是通用 Button 的实底样式，靠 bg-primary 这个类被上面的规则选中。
  assert.match(readSource("./CodexLaunchButton.tsx"), /className="codex-launch-button"[\s\S]*?variant="default"/);
});

test("Claude 的「供应商」页和 Codex 的「连接与供应商」同一副骨架：标题行右侧导入 / 添加，默认模型跟在「聚合 / 直连」后面", () => {
  const claude = readSource("./ClaudeProviders.tsx");
  // 导入、添加在标题行右侧，添加是主按钮（Codex 页也是 cx-secondary 导入 + cx-primary 添加）。
  assert.match(claude, /<TopbarActions>\s*<button className="cx-secondary"[^>]*onClick=\{\(\) => setAdding\("import"\)\}[\s\S]*?<button className="cx-primary"[^>]*onClick=\{\(\) => setAdding\("catalog"\)\}[\s\S]*?<\/TopbarActions>/);
  assert.match(readSource("./RelayScreen.tsx"), /<button className="cx-secondary" onClick=\{\(\) => setThirdPartyImportOpen\(true\)\}[\s\S]*?<button className="cx-primary" onClick=\{openCatalog\}/);
  // 默认模型和 Codex 页一样放在「供应商」标题行右侧（aside），跟在「聚合 / 直连」后面；底部不再单独一张「默认模型」卡。
  assert.doesNotMatch(claude, /claude-providers-agents/);
  const aside = claude.slice(claude.indexOf("<CxSection\n        aside={("), claude.indexOf('className="claude-providers"'));
  assert.ok(aside.indexOf("<ConnectionModeSwitch") < aside.indexOf("<AgentModelPicker"), "默认模型跟在连接方式后面");
  assert.match(aside, /\{showModelPicker \? \(\s*<AgentModelPicker agentId=\{agentId\}[^>]*hiddenProviders=\{hiddenProviders\}/);
  // 直连视图不显示（和 Codex 一样）；Claude Desktop 始终显示。
  assert.match(claude, /const showModelPicker = isCode \? Boolean\(claudeCode\) && mode === "aggregate" : true;/);
  assert.match(readSource("./CodexConnectionMode.tsx"), /\{mode === "aggregate" \? \(\s*<Suspense fallback=\{null\}>\s*<AgentModelPicker agentId="codex"/);
  // 没装 Claude Code、配置被别的工具改掉时，列表上方给一条提示。
  assert.match(claude, /\{claudeCodeNotice \? <CxBanner/);
  // 「供应商 N」是总数（和 Codex 页一样），分区里只有供应商行；不再跳去单独的「共享供应商」页，全部就地编辑管理。
  const list = claude.slice(claude.indexOf('className="claude-providers"'), claude.indexOf("{credentialsUsed ?"));
  assert.match(list, /count=\{pool\.length \|\| undefined\}/);
  assert.doesNotMatch(claude, /管理共享供应商/);
  assert.match(claude, /<PoolProviderEditHost/);
  assert.doesNotMatch(list, /AgentModelPicker|t\("默认模型"\)/);
  // Claude Code 那一行并进了顶部的卡，App 里不再单独挂一块。
  assert.doesNotMatch(text, /ClaudeCodeConnection/);
  // 统一供应商列表（和 Codex 页一致）：去掉旧协议分页，Claude Code 有「聚合 / 直连」模式切换 + 底部折叠仅支持聚合的条目。
  assert.doesNotMatch(list, /<CxFilters/);
  assert.match(claude, /<ConnectionModeSwitch[\s\S]*?label=\{t\("Claude Code 的连接方式"\)\}/);
  assert.match(claude, /const primaryPool = mode === "direct"\s*\? enabledProvidersFirst\(pool\.filter\(directCapable\),[\s\S]*?\n\s*: pool;/);
  assert.match(claude, /const foldedPool = mode === "direct" \? pool\.filter\(\(entry\) => !directCapable\(entry\)\) : \[\];/);
  assert.match(list, /\{0\} 家仅支持聚合模式/);
  // 「模型组」独立分组（对应 Codex 的模型组）：三点菜单设为当前 Agent 的默认模型。
  assert.match(claude, /onClick=\{\(\) => void useGroup\(group\.id\)\}>\s*\{tf\("设为 \{0\} 的默认模型", \[agentDisplayName\]\)\}/);
  assert.match(readSource("./RelayScreen.tsx"), /<CodexModelGroupsSection/);
  assert.match(claude, /const next = \{ \.\.\.draftFromBinding\(previous\), model: groupModelId\(groupId\) \};/);
  // 开关只改当前 Agent 自己的排除名单（Claude Code 和 Claude Desktop 互不影响），不再走 save_gateway_binding。
  assert.match(claude, /run\(`exclude:\$\{providerId\}`, "set_gateway_pool_member", \{ agents: \[agentId\], id: providerId, used \}/);
  assert.doesNotMatch(claude, /poolExcludeToggle/);
  assert.match(claude, /const on = poolProviderOn\(entry, exclude\);/);
  assert.match(readSource("../src-tauri/src/lib.rs"), /gateway_commands::set_gateway_pool_member,/);
});

test("Codex 页的登录卡叫「Codex 登录身份」：和各供应商绑定的「供应商登录账号」区分开", () => {
  const auth = readSource("./NativeAuthControls.tsx");
  assert.match(auth, /title=\{t\("Codex 登录身份"\)\}/);
  // 本地账号（API Key 解锁 ChatGPT 入口）是同一个下拉的一项，走统一的后端命令，不再是「更多设置」里的开关。
  assert.match(auth, /value: "local",/);
  assert.match(auth, /disabled: Boolean\(state\?\.localLoginBlockedReason\)/);
  assert.match(auth, /invoke<NativeAuthResult>\("set_codex_login_identity", loginIdentityArgs\(value\)\)/);
  assert.match(auth, /value === "local" && form && onSave \? <LocalAccountProfile/);
  assert.doesNotMatch(readSource("./RelayScreen.tsx"), /ChatgptCompatRows/);
  assert.match(readSource("../src-tauri/src/lib.rs"), /gateway_commands::set_codex_login_identity,/);
  assert.doesNotMatch(auth, /t\("Codex 登录"\)/);
  assert.match(auth, /<span>\{t\("供应商登录账号"\)\}<\/span>/);
});

test("程序内全部弹框统一到管理页居中弹窗风格：毛玻璃遮罩、四周留白、14px 圆角、统一标题栏 / 输入框 / 底栏按钮", () => {
  const cursorUi = readSource("./cursor-ui.css");
  const gatewayCss = readSource("./GatewayPage.css");
  const formCss = readSource("./ProviderFormDialog.css");
  const marketCss = readSource("./PluginMarketScreen.css");
  const stylesCss = readSource("./styles.css");

  // 遮罩统一：半透明底 + 毛玻璃虚化 + 避开红绿灯留白。
  assert.match(cursorUi, /:root \.gw-modal-backdrop,\n:root \.modal-backdrop \{[^}]*padding: 40px 32px 32px;[^}]*background: hsl\(var\(--shadow-color\) \/ 0\.55\);[^}]*backdrop-filter: blur\(4px\) saturate\(130%\);/);
  assert.match(cursorUi, /:root \.update-dialog::backdrop,\n:root \.shell \.plugin-market-detail-dialog::backdrop \{[^}]*backdrop-filter: blur\(4px\) saturate\(130%\);/);
  assert.match(cursorUi, /:root \.palette-backdrop \{[^}]*backdrop-filter: blur\(4px\) saturate\(130%\);/);

  // 弹框外壳统一：14px 圆角、input 描边、surface-raised 底、入场动画，不再出现旧的 8px/12px/16px 混用。
  assert.match(cursorUi, /:root \.pf-modal,\n:root \.gw-modal \{[^}]*border: 1px solid hsl\(var\(--input\)\);[^}]*border-radius: 14px;[^}]*background: hsl\(var\(--surface-raised\)\);[^}]*animation: modal-rise 180ms var\(--motion-ease\);/);
  assert.match(gatewayCss, /\.gw-modal-backdrop \{[^}]*backdrop-filter: blur\(4px\) saturate\(130%\);/);
  assert.match(gatewayCss, /\.gw-portal \.gw-disconnect-modal \{[^}]*border-radius: 14px;/);
  assert.match(formCss, /\.pf-modal \{[^}]*border-radius: 14px;[^}]*background: hsl\(var\(--surface-raised\)\);/);
  assert.match(marketCss, /\.shell \.plugin-market-detail-dialog::backdrop \{[^}]*backdrop-filter: blur\(4px\) saturate\(130%\);/);
  assert.match(stylesCss, /\.palette \{[^}]*border-radius: 14px;/);

  // 标题栏、输入控件、底栏按钮统一到管理页弹窗（.mg-modal）规范。
  assert.match(cursorUi, /:root \.pf-modal > \.pf-head strong,\n:root \.gw-modal > header strong,\n:root \.gw-modal > header h2 \{[^}]*font-size: 16px;/);
  assert.match(cursorUi, /:root \.pf-modal > \.pf-head > \.pf-icon svg,\n:root \.gw-modal > header > \.gw-icon-button svg \{[^}]*width: 18px;\n  height: 18px;/);
  assert.match(cursorUi, /:root :is\(\.pf-modal, \.gw-modal, \.modal-card\) :is\([\s\S]*?border-radius: 6px;[\s\S]*?background-color: hsl\(var\(--background\) \/ 0\.6\);/);
  assert.match(cursorUi, /:root \.pf-modal > \.pf-foot,\n:root \.gw-modal > footer \{[^}]*justify-content: flex-end;[^}]*padding: 12px 18px;/);

  // AgentConfigEditor 补齐右上角关闭按钮。
  assert.match(readSource("./AgentConfigEditor.tsx"), /<button aria-label=\{t\("关闭"\)\} className="gw-icon-button"/);
});

test("⌘K 的「全局管理」连成一组：首页、管理页、请求日志在「本地服务」之前，标题不会出现两次", () => {
  const order = ["routeCommand(\"home\", t(\"全局管理\")", "managementNavigationRoutes.forEach", "routeCommand(\"requestLog\", t(\"全局管理\")", "gatewayNavigationRoutes.forEach"]
    .map((needle) => text.indexOf(needle));
  assert.ok(order.every((index) => index > 0), "四段命令登记都要在");
  assert.deepEqual([...order].sort((a, b) => a - b), order);
});

test("首页卡片的文字和落点一致：Codex 的 enhance 页叫「启动急救」，Claude Desktop 没接入时写「未接入」", () => {
  const home = readSource("./HomeScreen.tsx");
  assert.match(home, /onOpenAgent\("codex", "enhance"\)[\s\S]{0,400}?t\("启动急救"\)/);
  assert.doesNotMatch(home, /拓展与增强|桌面增强/);
  assert.match(home, /const desktopStatus = claudeDesktopConnected \? t\("经本地服务"\) : t\("未接入"\);/);
});

test("首页自动接管问号图标悬停不带 help 问号光标，诊断日志文件入口归位到「日志与诊断」（#3693）", () => {
  const settingsCss = readSource("./cx-pages-settings.css");
  const helpTipRule = settingsCss.match(/:root \.shell \.home-help-tip \{[^}]*\}/)?.[0] ?? "";
  assert.ok(helpTipRule, ".home-help-tip rule should exist");
  assert.match(helpTipRule, /cursor: default;/);
  assert.doesNotMatch(helpTipRule, /cursor: help;/);

  const requestLog = readSource("./RequestLogScreen.tsx");
  assert.match(requestLog, /revealLog\("request"\)\}>\{t\("显示请求日志文件"\)\}/);
  assert.doesNotMatch(requestLog, /显示诊断日志文件|revealLog\("diagnostic"\)/);

  const logsPanel = functionSource("LogsPanel");
  assert.match(logsPanel, /actions\.revealDiagnosticLog\(\)\}>\{t\("显示诊断日志文件"\)\}/);
  assert.match(functionSource("App"), /const revealDiagnosticLog = async \(\) => \{[\s\S]{0,200}call<CommandResult<unknown>>\("reveal_log_file", \{ kind: "diagnostic" \}\)/);
});
