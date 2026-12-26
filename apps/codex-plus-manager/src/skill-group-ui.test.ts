import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import { skillRepoKey } from "./management-model.ts";
import ts from "typescript";
import { aggregateSkillGroupItems, applySkillBundleGroups, customSkillGroupKey, groupSkills, legacySkillCustomGroupName, migrateSkillGroupAssignments, migrateSkillInstanceAssignments, moveSkillGroup, nextSkillGroupSortDirection, readSkillGroupStorage, skillBundleExportGroups, skillBundleSelections, skillGroupAssignment, skillGroupIdentityKey, skillIdentityKey, sortSkillGroupKeys, sortSkillGroupsByName } from "./skill-groups.ts";
import { mergeSkillAgentResult, skillAgentLabel, skillAgents, skillBatchHasPending, skillBatchState, skillBatchTargets, skillCodexStatusError, SkillBatchRegistry } from "./skill-agent-batch.ts";
import { orderAgentColumns, defaultColumns, type ManagementAgent } from "./agent-columns.ts";
import { drawerFixture } from "./skill-drawer-fixture.ts";
import { hasSkillUpdate, mergeScopedSkill, mergeSkillCatalog, skillAttention, skillUpdateRoute } from "./skill-catalog.ts";
import type { Skill } from "./SkillDrawers";

type Element = { type: any; props: Record<string, any>; children: any[] };
type FixtureSkill = Omit<Skill, "displayInstances"> & { agents: string[]; managed: boolean; displayInstances?: FixtureSkill[] };
type FixtureRepo = { owner: string; name: string; branch: string; subdir: string; enabled: boolean };
type FixtureBackup = { id: string; skillId: string; name: string; backedUpAt: string; backupPath?: string | null; restorePath?: string | null; purpose?: string | null; restoreBlockedReason?: string | null; deleteWarning?: string | null };
type FixtureServer = { status: string; message: string; skills: FixtureSkill[]; inventoryOk: boolean; repos: FixtureRepo[]; repositorySkills: FixtureSkill[]; repoCounts: Record<string, number>; repoErrors: string[]; skillsDir: string; codexSkillsDir: string; agentSkillsDirs?: Record<string, string>; backups: FixtureBackup[]; backupsOk: boolean };

const source = readFileSync(new URL("./SkillsPage.tsx", import.meta.url), "utf8");
const file = ts.createSourceFile("SkillsPage.tsx", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
// 页面函数连同它的数据 hook、行组件一起放进沙箱执行。
const pageFunctions = ["previewTarget", "useSkillsData", "SkillRowView", "SkillsPage"].map((name) => file.statements.find((node) => ts.isFunctionDeclaration(node) && node.name?.text === name));
assert.ok(pageFunctions.every(Boolean));
const page = pageFunctions.at(-1)!;
const syncHint = file.statements.find(node => ts.isVariableStatement(node) && node.getText(file).startsWith("const SYNC_COPIES_HINT ="));
assert.ok(syncHint);
const code = ts.transpileModule([syncHint, ...pageFunctions].map((node) => node!.getText(file)).join("\n") + "\nvar SkillRow = SkillRowView;", {
  compilerOptions: { jsx: ts.JsxEmit.React, jsxFactory: "jsx", jsxFragmentFactory: "fragment", module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
}).outputText;
const cacheListener = file.statements.find((node) => ts.isExpressionStatement(node)
  && node.getText(file).startsWith("skillBatchRegistry.subscribeSettled("));
assert.ok(cacheListener);
const cacheListenerCode = ts.transpileModule(cacheListener.getText(file), {
  compilerOptions: { target: ts.ScriptTarget.ES2022 },
}).outputText;
const { sourceLabel } = drawerFixture().components;

const skill = (id: string, repoKey: string, bundled = false): FixtureSkill => ({ id, name: id, description: "", repoKey,
  installed: true, enabled: false, bundled, updateAvailable: false, agents: [], managed: true });
const tick = () => new Promise<void>((resolve) => setImmediate(resolve));
// 顶栏刷新图标按钮：已安装页签是「刷新已安装」，发现页签是「刷新目录」。
const isRefresh = (node: Element) => node.type === "button" && ["刷新目录", "刷新已安装"].includes(node.props["aria-label"]);
const isRefreshing = (node: Element) => node.type === "button" && ["刷新目录中", "刷新中…"].includes(node.props["aria-label"]);
// 「匹配仓库」在页头的 ⋯ 菜单里。
const isMatchRepo = (node: Element) => node.type === "MenuItem" && node.children.includes("匹配仓库");

test("legacy cc-switch markers do not claim a verified upstream source", () => {
  const label = sourceLabel;
  assert.equal(label(skill("legacy", "cc-switch")), "本地");
  assert.equal(label(skill("local", "")), "本地");
  assert.equal(label({ ...skill("conflict", ""), conflict: "内容不同" }), "本地");
  assert.equal(label(skill("import", "local")), "本地导入");
  assert.equal(label(skill("bundled", "", true)), "内置");
  assert.equal(label(skill("repository", "owner/repo@main")), "owner/repo");
});

test("backup list shows the backup location separately from its restore destination", () => {
  const selected: string[] = [];
  const backup = { id: "backup", skillId: "alpha", name: "alpha", backedUpAt: "today",
    backupPath: "C:/backups/alpha", restorePath: "C:/skills/alpha" };
  const nodes = drawerFixture().render("SkillBackupList", { backups: [backup], busy: false, onDelete: (item: FixtureBackup) => selected.push(item.id) });
  // 「备份位置：…」「恢复位置：…」各占一行，冒号在翻译模板里。
  assert.ok(nodes.some((node) => node.type === "small" && node.children.some((child: unknown) => String(child).includes("C:/backups/alpha"))));
  assert.ok(nodes.some((node) => node.type === "small" && node.children.some((child: unknown) => String(child).includes("C:/skills/alpha"))));
  assert.equal(nodes.find((node) => node.type === "SkillFileTimes")?.props.backupId, "backup");
  nodes.find((node) => node.type === "button" && node.props.title === "删除备份")!.props.onClick();
  assert.deepEqual(selected, ["backup"]);
});

test("an incomplete update group blocks whole-group restore but a surviving member can be recovered separately", () => {
  const nodes = drawerFixture().render("SkillBackupList", { backups: [{ id: "backup", skillId: "alpha", name: "alpha", backedUpAt: "today", purpose: "update",
    backupPath: "C:/backups/alpha", restoreBlockedReason: "更新备份组已有成员被删除，无法整体恢复" }],
    busy: false });
  assert.ok(nodes.some(node => node.children.includes("更新备份组已有成员被删除，无法整体恢复")));
  assert.equal(nodes.find(node => node.children.includes("整组恢复到原位置"))?.props.disabled, true);
  assert.equal(nodes.find(node => node.children.includes("恢复到…"))?.props.disabled, false);
  assert.equal(nodes.find((node) => node.type === "button" && node.props.title === "删除备份")?.props.disabled, false);
});

test("grouped details keep source matching and updates tied to their locations", async () => {
  const first = { ...skill("impeccable", ""), instanceKey: "first", installChannel: "local",
    locations: [{ manifestPath: "C:/shared/impeccable/SKILL.md", originalPath: "C:/shared/impeccable", selectable: true, rootKind: "shared", managed: false, enabled: true }] };
  const second = { ...skill("impeccable", "owner/repo@main"), instanceKey: "second", repoPath: "skills/impeccable",
    updateOwner: "in_place", installChannel: "github",
    locations: [{ manifestPath: "C:/claude/impeccable/SKILL.md", originalPath: "C:/claude/impeccable", selectable: true, rootKind: "claude", managed: false, enabled: true }] };
  const selected: string[] = [];
  const matchContexts: unknown[] = [];
  const updates: string[][] = [];
  const grouped = { ...first, conflict: "内容不同", locations: [...first.locations, ...second.locations], displayInstances: [first, second] };
  const local = await drawerFixture().detail({ skill: grouped });
  const elements = await drawerFixture().detail({ skill: grouped, tab: "updates",
    onMatch: (path: string, matchContext: unknown) => { selected.push(path); matchContexts.push(matchContext); },
    onUpdate: (repo: string, path: string) => updates.push([repo, path]) });
  const matchButtons = elements.filter((node) => node.type === "Button" && node.children.some((child) =>
    child === "关联 GitHub 仓库" || child === "修改 GitHub 仓库关联"));
  assert.equal(matchButtons.length, 2);
  assert.deepEqual(local.filter((node) => node.type === "SkillFileTimes").map((node) => node.props.rootKind), ["shared", "claude"]);
  matchButtons[0].props.onClick();
  matchButtons[1].props.onClick();
  assert.deepEqual(selected, ["C:/shared/impeccable", "C:/claude/impeccable"]);
  assert.deepEqual(JSON.parse(JSON.stringify(matchContexts)), [
    { agentLabel: "共享", currentRepoKey: "", currentRepoPath: "" },
    { agentLabel: "Claude Code", currentRepoKey: "owner/repo@main", currentRepoPath: "skills/impeccable" },
  ]);
  elements.find((node) => node.type === "Button" && node.children.includes("检查更新"))!.props.onClick();
  assert.deepEqual(updates, [["owner/repo@main", "C:/claude/impeccable"]]);
});

test("conflicting managed installs can associate their explicit source directory", async () => {
  const selected: string[] = [];
  const managed = { ...skill("alpha", ""), conflict: "内容不同", conflictKind: "managed-modified", managedSourceDir: "C:/managed/alpha",
    locations: [{ manifestPath: "C:/codex/alpha/SKILL.md", associationPath: "C:/managed/alpha",
      rootKind: "codex", managed: true, enabled: true }] };
  const elements = await drawerFixture().detail({ skill: managed });
  assert.deepEqual(elements.filter((node) => node.type === "SkillFileTimes").map((node) => node.props.rootKind), ["codex", "source"]);
  assert.ok(elements.some(node => node.children.includes("C:/codex/alpha/SKILL.md")));
  const updates = await drawerFixture().detail({ skill: managed, tab: "updates", onMatch: (path: string) => selected.push(path) });
  const button = updates.find(node => node.type === "Button" && node.children.includes("关联 GitHub 仓库"));
  assert.ok(button);
  button.props.onClick();
  assert.deepEqual(selected, ["C:/managed/alpha"]);
});

test("shared skills uninstall by version, never by a global id", async () => {
  const ui = createHarness();
  const shared = { manifestPath: "C:/agents/shared/SKILL.md", rootKind: "shared", managed: false, enabled: true };
  const codex = { manifestPath: "C:/codex/shared/SKILL.md", rootKind: "codex", managed: true, enabled: true };
  ui.server.skills = [
    { ...skill("shared-only", ""), managed: false, agents: ["codex"], locations: [shared] },
    { ...skill("shared-and-copy", ""), agents: ["codex"], locations: [shared, codex] },
    { ...skill("codex-only", ""), agents: ["codex"], locations: [codex] },
  ];
  ui.render(); await tick(); ui.render();
  for (const id of ["shared-only", "shared-and-copy"]) {
    await ui.rowElements("user", "", id).find((node) => node.type === "MenuItem" && node.children.includes("卸载"))!.props.onClick(); ui.render();
    const picker = ui.find((node) => node.type === "SkillVersionPicker");
    assert.equal(picker.props.task.id, id); assert.equal(picker.props.task.mode, "archive"); picker.props.onClose(); ui.render();
  }
  assert.equal(ui.rowElements("user", "", "codex-only").some((node) => node.type === "MenuItem" && node.children.includes("卸载")), true);
  ui.unmount();
});

test("working copy sync actions and enabling another Agent require a version choice before writing", async () => {
  const ui = createHarness();
  ui.server.skills = [{ ...skill("alpha", "owner/repo@main"), managedSourceStatus: "needs-sync" } as FixtureSkill];
  ui.render(); await tick(); ui.render();
  const row = ui.rowElements("repo:owner/repo", "owner/repo@main", "alpha");
  const actions = row.filter((node) => ["Button", "MenuItem"].includes(node.type) && node.children.includes("同步工作副本"));
  assert.equal(actions.length, 2);
  for (const action of actions) {
    assert.match(action.props.title, /选择保留哪一份/);
    assert.match(action.props.title, /同步前自动备份/);
    action.props.onClick(); ui.render();
    const picker = ui.find(node => node.type === "SkillVersionPicker");
    assert.deepEqual(structuredClone(picker.props.task), { id: "alpha", mode: "resolve" });
    picker.props.onClose(); ui.render();
  }
  await row.find(node => node.type === "AgentToggle" && node.props.agent === "claude")!.props.onToggle(); ui.render();
  assert.equal(ui.find(node => node.type === "SkillVersionPicker").props.task.mode, "resolve");
  assert.equal(ui.calls.some(command => !["list_installed_skills", "refresh_skill_catalog"].includes(command)), false);
  ui.unmount();
});

type FixtureCache = { value: FixtureServer | null; localStartedAt: number; catalogStartedAt: number;
  localPending: Promise<FixtureServer> | null; catalogPending: Promise<FixtureServer> | null; mounted: number };

function createHarness(saved = "{}", shared?: { server: FixtureServer; registry: SkillBatchRegistry; cache?: FixtureCache; storage?: Map<string, string> }, pageProps?: { hiddenAgents?: readonly string[]; showGrok?: boolean; connected?: readonly string[] }) {
  const slots: any[] = [];
  const effects: Array<() => void> = [];
  const cleanups = new Map<number, () => void>();
  const storage = shared?.storage ?? new Map([["codex-plus-plus.skill-groups.v1", saved]]);
  const clipboard: string[] = [];
  const prompts: Array<string | null> = [];
  const calls: string[] = [];
  const requests: Array<{ command: string; args: Record<string, unknown> }> = [];
  const notices: Array<{ title: string; message: string; status: string }> = [];
  const hooks: { mutation?: (command: string, args: Record<string, unknown>) => Promise<any>; list?: (command: string, args: Record<string, unknown>) => Promise<any>; confirm?: (message: string) => Promise<boolean>; pick?: string | null; deferTransitions?: boolean; holdFrames?: boolean } = {};
  const transitions: Array<() => void> = [];
  const frames = new Map<number, () => void>();
  let frameId = 0;
  let inTransition = false;
  let renderQueued = false;
  let autoCommit = true;
  let unmounted = false;
  const server: FixtureServer = shared?.server ?? { status: "ok", message: "ok", skills: [skill("builtin", "", true), skill("alpha", "a/repo@main"), skill("zeta", "z/repo@main")],
    agentSkillsDirs: { claude: "C:/claude/skills", grok: "C:/grok/skills" },
    inventoryOk: true, repos: [] as FixtureRepo[], repositorySkills: [], repoCounts: {} as Record<string, number>, repoErrors: [], skillsDir: "", codexSkillsDir: "C:/codex/skills", backups: [] as FixtureBackup[], backupsOk: true };
  const registry = shared?.registry ?? new SkillBatchRegistry();
  const cache: FixtureCache = shared?.cache ?? { value: null, localStartedAt: 0, catalogStartedAt: 0, localPending: null, catalogPending: null, mounted: 0 };
  let cursor = 0;
  let elements: Element[] = [];
  const context: Record<string, any> = {
    exports: {}, jsx: (type: any, props: any, ...children: any[]) => ({ type, props: props || {}, children }), fragment: "fragment",
    window: new EventTarget(), AgentColumnScroll: "AgentColumnScroll",
    navigator: { clipboard: { writeText: async (value: string) => { clipboard.push(value); } } },
    useAgentColumns: (_page: string, columns: ManagementAgent[], connected: string[] = []) => ({ columns: orderAgentColumns(columns.map(agent => agent.id), defaultColumns, connected) }),
    useState: (initial: any) => {
      const index = cursor++;
      if (!(index in slots)) slots[index] = typeof initial === "function" ? initial() : initial;
      return [slots[index], (value: any) => {
        const update = () => {
          const next = typeof value === "function" ? value(slots[index]) : value;
          if (Object.is(next, slots[index])) return;
          slots[index] = next;
          if (!renderQueued) {
            renderQueued = true;
            queueMicrotask(() => { renderQueued = false; if (autoCommit && !unmounted) render(); });
          }
        };
        if (inTransition && hooks.deferTransitions) transitions.push(update);
        else update();
      }];
    },
    useEffect: (run: () => void, deps?: any[]) => {
      const index = cursor++;
      const previous = slots[index] as any[] | undefined;
      if (!previous || !deps || deps.some((value, position) => !Object.is(value, previous[position]))) effects.push(() => {
        cleanups.get(index)?.();
        const cleanup = run();
        if (typeof cleanup === "function") cleanups.set(index, cleanup);
        else cleanups.delete(index);
      });
      slots[index] = deps;
    },
    useMemo: (run: () => any) => run(), useDeferredValue: (value: any) => value,
    startTransition: (run: () => void) => { inTransition = true; try { run(); } finally { inTransition = false; } },
    requestAnimationFrame: (run: () => void) => { const id = ++frameId; if (hooks.holdFrames) frames.set(id, run); else run(); return id; },
    cancelAnimationFrame: (id: number) => frames.delete(id),
    setTimeout: (run: () => void) => { run(); return 0; }, clearTimeout: () => {},
    useRef: (value: any) => { const index = cursor++; return slots[index] ??= { current: value }; },
    useSyncExternalStore: (_subscribe: any, snapshot: () => any) => { cursor++; return snapshot(); },
    useSensors: (...values: any[]) => values, useSensor: () => null, PointerSensor: "pointer", KeyboardSensor: "keyboard",
    sortableKeyboardCoordinates: null, closestCenter: null, verticalListSortingStrategy: null,
    localStorage: { getItem: (key: string) => storage.get(key) ?? null, setItem: (key: string, value: string) => storage.set(key, value) },
    invoke: async (command: string, args: Record<string, unknown> = {}) => {
      calls.push(command);
      requests.push({ command, args });
      if (command === "list_installed_skills") {
        const result = hooks.list ? await hooks.list(command, args) : structuredClone(server);
        return args.id ? { ...result, scopedId: args.id, skills: result.skills.filter((entry: FixtureSkill) => entry.id === args.id),
          backups: args.includeBackups ? result.backups.filter((backup: FixtureBackup) => backup.skillId === args.id) : [],
          backupsOk: !!args.includeBackups && result.backupsOk, repositorySkills: [] } : result;
      }
      if (command === "refresh_skill_catalog") {
        const result = hooks.list ? await hooks.list(command, args) : structuredClone(server);
        return { ...result, catalog: result.catalog ?? result.skills.filter((item: FixtureSkill) => !item.installed) };
      }
      if (hooks.mutation) return hooks.mutation(command, args);
      throw new Error(`Unexpected command: ${command}`);
    },
    ok: (result: { status: string }) => result.status === "ok", SKILL_GROUP_STORAGE_KEY: "codex-plus-plus.skill-groups.v1",
    SKILL_GROUP_PAGE: 50,
    t: (value: string) => value, tf: (value: string, args: any[]) => value.replace(/\{(\d+)\}/g, (_, index) => String(args[Number(index)])),
    aggregateSkillGroupItems, groupSkills, legacySkillCustomGroupName, migrateSkillGroupAssignments, migrateSkillInstanceAssignments, moveSkillGroup, nextSkillGroupSortDirection, readSkillGroupStorage, skillGroupAssignment, skillGroupIdentityKey, skillIdentityKey, sortSkillGroupKeys, sortSkillGroupsByName, customSkillGroupKey,
    applySkillBundleGroups, skillBundleExportGroups, skillBundleSelections, hasSkillUpdate, mergeSkillCatalog, skillAttention, skillUpdateRoute,
    // 系统的打开 / 保存对话框：返回 hooks.pick，没设就当用户取消。
    openDialog: async () => hooks.pick ?? null, saveDialog: async () => hooks.pick ?? null,
    skillRepoKey,
    matchesManagementQuery: (values: string[], query: string) => !query || values.some((value) => value?.toLowerCase().includes(query.toLowerCase())),
    sourceLabel,
    repoUrl: () => "", SkillVersionPicker: "SkillVersionPicker",
    mergeScopedSkill, mergeSkillAgentResult, skillAgentLabel, skillAgents, skillBatchHasPending, skillBatchTargets, skillCodexStatusError, skillBatchRegistry: registry, skillPageCache: cache,
    appPrompt: async () => prompts.shift() ?? null, appConfirm: async (message: string) => hooks.confirm ? hooks.confirm(message) : true,
  };
  for (const name of ["PageHeader", "Button", "memo", "CxToolbar", "CxFilters", "CxRow", "CxBadge", "CxBanner", "CxCard", "CxEmpty", "CxLoading", "CxStatusIcon", "AgentToggle", "Menu", "MenuItem", "SortableSkillGroup", "GroupAgentSelect", "DndContext", "SortableContext",
    "SkillDetailDrawer", "SkillRepoDrawer", "SkillSourceMatchDrawer", "SkillBackupsDrawer", "SkillInPlaceUpdateDrawer", "SkillDuplicatesDrawer", "SkillBundleExportDrawer", "BookOpen", "RefreshCw", "FolderOpen", "FolderPlus", "Link", "Search", "ArrowDownAZ", "ArrowDownZA", "GitBranch", "ArrowDownUp", "ChevronDown", "ChevronsUp", "ChevronsDown", "CloudDownload", "GripVertical", "X"]) context[name] = name;
  vm.createContext(context);
  if (!shared?.cache) vm.runInContext(cacheListenerCode, context);
  vm.runInContext(code, context);
  const collect = (node: any, result: Element[]) => {
    if (!node || typeof node !== "object") return;
    if (Array.isArray(node)) { node.forEach((item) => collect(item, result)); return; }
    result.push(node);
    // 页面里的函数组件（SkillRow）就地展开：它不用 hook，直接调用拿到渲染结果。
    if (typeof node.type === "function") { collect(node.type({ ...node.props, children: node.children }), result); return; }
    if (node.type === "SortableSkillGroup") collect(node.children[0]("handle"), result);
    else node.children?.forEach((item: any) => collect(item, result));
    // 骨架组件把一部分内容放在属性里：页面操作、筛选条的搜索框与尾部按钮、行标题旁的小标签与说明。
    for (const key of ["actions", "search", "trailing", "badges", "detail"]) if (node.props?.[key]) collect(node.props[key], result);
  };
  const flushEffects = () => { autoCommit = true; effects.splice(0).forEach((run) => run()); };
  function render(flush = true) {
    autoCommit = flush;
    cursor = 0; elements = []; effects.length = 0;
    const managementAgents = ["codex", ...Object.keys(server.agentSkillsDirs ?? { claude: "", grok: "" })]
      .map(id => ({ id, name: id, skills: `/home/${id}/skills` }));
    collect(context.exports.SkillsPage({ ...pageProps, managementAgents, notify: async (title: string, message: string, status: string) => { notices.push({ title, message, status }); } }), elements);
    if (flush) flushEffects();
  }
  const find = (predicate: (node: Element) => boolean) => {
    const result = elements.find(predicate);
    assert.ok(result);
    return result;
  };
  const group = (key: string) => find((node) => node.type === "SortableSkillGroup" && node.props.group.key === key);
  const groupHead = (key: string) => {
    const children: Element[] = [];
    collect(group(key).children[0]("handle"), children);
    const button = children.find((node) => node.type === "button" && node.props.className === "cx-skill-group-toggle");
    assert.ok(button);
    return button;
  };
  const groupButton = (key: string, text: string) => {
    const children: Element[] = [];
    collect(group(key).children[0]("handle"), children);
    const button = children.find((node) => node.type === "MenuItem" && node.children.includes(text));
    assert.ok(button);
    return button;
  };
  const groupSelect = (key: string, agent: string) => {
    const children: Element[] = [];
    collect(group(key).children[0]("handle"), children);
    const select = children.find((node) => node.type === "GroupAgentSelect" && node.props.agent === agent);
    assert.ok(select);
    return select;
  };
  const rowElements = (groupKey: string, repoKey: string, id: string, identity?: Pick<FixtureSkill, "instanceKey" | "conflict">) => {
    const head = groupHead(groupKey);
    if (!head.props["aria-expanded"]) { head.props.onClick(); render(); }
    const children: Element[] = [];
    collect(group(groupKey).children[0]("handle"), children);
    const row = children.find((node) => node.type === context.SkillRow && node.props.key === skillIdentityKey({ repoKey, id, ...identity }));
    assert.ok(row);
    const result: Element[] = [];
    collect(row, result);
    return result;
  };
  const sort = () => find((node) => node.type === "button" && String(node.props["aria-label"] || "").startsWith("按名称排序"));
  const order = () => elements.filter((node) => node.type === "SortableSkillGroup").map((node) => node.props.group.key);
  // 「已安装 / 发现」是一排筛选胶囊（CxFilters）。
  const filters = () => find((node) => node.type === "CxFilters");
  const tabId = (name: string) => filters().props.items.find((item: { id: string; label: string }) => item.label === name).id;
  const selectTab = (name: string) => { filters().props.onChange(tabId(name)); render(); };
  const activeTab = (name: string) => filters().props.value === tabId(name);
  const search = (value: string) => { find((node) => node.type === "CxToolbar").props.onQuery(value); render(); };
  const drag = (from: string, to: string) => { find((node) => node.type === "DndContext").props.onDragEnd({ active: { id: from }, over: { id: to } }); render(); };
  const savedState = () => JSON.parse(storage.get("codex-plus-plus.skill-groups.v1")!);
  const unmount = () => { unmounted = true; for (const cleanup of cleanups.values()) cleanup(); cleanups.clear(); };
  const paint = () => { const pending = [...frames.values()]; frames.clear(); pending.forEach(run => run()); };
  const flushTransitions = () => transitions.splice(0).forEach(run => run());
  const focus = () => context.window.dispatchEvent(new Event("focus"));
  return { render, flushEffects, unmount, find, group, groupHead, groupButton, groupSelect, rowElements, sort, order, selectTab, activeTab, search, drag, savedState, prompts, storage, clipboard, server, registry, cache, calls, requests, notices, hooks, paint, flushTransitions, focus };
}

test("installed inventory commits before discovery starts even when transition renders are delayed", async () => {
  const ui = createHarness();
  ui.hooks.deferTransitions = true;
  ui.hooks.holdFrames = true;
  let finishLocal!: (result: FixtureServer) => void;
  let finishCatalog!: (result: FixtureServer) => void;
  ui.hooks.list = (command) => new Promise(resolve => {
    if (command === "list_installed_skills") finishLocal = resolve;
    else finishCatalog = resolve;
  });
  ui.render();
  assert.deepEqual(ui.calls, ["list_installed_skills"]);
  assert.equal(ui.requests[0].args.initialOnly, true);
  finishLocal(structuredClone(ui.server));
  await tick(); ui.render();
  assert.ok(ui.order().includes("repo:a/repo"), "installed rows must not wait for a transition or catalog result");
  assert.deepEqual(ui.calls, ["list_installed_skills"], "discovery must wait until the local view has painted");
  ui.paint(); ui.render();
  assert.deepEqual(ui.calls, ["list_installed_skills", "refresh_skill_catalog"]);
  assert.ok(ui.order().includes("repo:a/repo"));
  assert.equal(ui.find(node => node.props.className === "cx-skill-groups").props["aria-busy"], false);
  finishCatalog(structuredClone(ui.server));
  await tick(); ui.flushTransitions(); ui.render();
  assert.ok(ui.order().includes("repo:a/repo"));
  ui.unmount();
});

test("leaving before the first local paint cancels discovery and reopening starts it once", async () => {
  const first = createHarness();
  first.hooks.holdFrames = true;
  first.render(); await tick(); first.render();
  assert.deepEqual(first.calls, ["list_installed_skills"]);
  first.unmount(); first.paint();
  assert.deepEqual(first.calls, ["list_installed_skills"]);
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  reopened.hooks.holdFrames = true;
  reopened.render(); await tick(); reopened.render();
  assert.deepEqual(reopened.calls, []);
  reopened.paint(); await tick(); reopened.render();
  assert.deepEqual(reopened.calls, ["refresh_skill_catalog"]);
  reopened.unmount();
});

test("switching to discovery during the first local scan cannot bypass installed-first loading", async () => {
  const ui = createHarness();
  ui.hooks.holdFrames = true;
  let finishLocal!: (result: FixtureServer) => void;
  ui.hooks.list = () => new Promise(resolve => { finishLocal = resolve; });
  ui.render();
  ui.selectTab("发现");
  assert.equal(ui.find(node => isRefreshing(node)).props.disabled, true);
  assert.equal(ui.find(node => node.props.className === "cx-skill-groups").props["aria-busy"], true);
  assert.deepEqual(ui.calls, ["list_installed_skills"]);
  finishLocal(structuredClone(ui.server));
  await tick(); ui.render(); ui.selectTab("已安装");
  assert.ok(ui.order().includes("repo:a/repo"));
  assert.deepEqual(ui.calls, ["list_installed_skills"]);
  ui.unmount();
});

test("reopening shows the last committed inventory until the background scan completes", async () => {
  const first = createHarness();
  let finishFirstScan!: (result: FixtureServer) => void;
  first.hooks.list = (command) => command === "list_installed_skills"
    ? new Promise((resolve) => { finishFirstScan = resolve; }) : Promise.resolve(structuredClone(first.server));
  first.render();
  assert.equal(first.order().includes("repo:a/repo"), false);
  finishFirstScan(structuredClone(first.server));
  await tick(); first.render();
  assert.ok(first.order().includes("repo:a/repo"));
  first.unmount();

  first.server.skills = [skill("new", "new/repo@main")];
  first.cache.localStartedAt = 0;
  first.cache.catalogStartedAt = 0;
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  let finishScan!: (result: FixtureServer) => void;
  reopened.hooks.list = (command) => command === "list_installed_skills"
    ? new Promise((resolve) => { finishScan = resolve; }) : Promise.resolve(structuredClone(first.server));
  reopened.render();
  assert.ok(reopened.order().includes("repo:a/repo"));
  assert.equal(reopened.order().includes("repo:new/repo"), false);
  finishScan(structuredClone(first.server));
  await tick(); reopened.render();
  assert.ok(reopened.order().includes("repo:new/repo"));
  assert.equal(reopened.order().includes("repo:a/repo"), false);
  reopened.unmount();
});

test("a partial repository response cannot clear the previous inventory or backups after a failed local read", async () => {
  const first = createHarness();
  first.server.backups = [{ id: "backup", skillId: "alpha", name: "alpha", backedUpAt: "today" }];
  first.server.repos = [{ owner: "empty", name: "repo", branch: "main", subdir: "", enabled: true }];
  first.render(); await tick(); first.render(); first.unmount();
  first.cache.localStartedAt = 0;
  first.cache.catalogStartedAt = 0;
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  let finishRefresh!: (result: FixtureServer) => void;
  reopened.hooks.list = (command) => command === "list_installed_skills"
    ? Promise.resolve({ ...structuredClone(first.server), status: "failed", message: "读取失败", skills: [], repos: [], inventoryOk: false,
      backups: [], backupsOk: false, repoErrors: ["读取失败"] })
    : new Promise((resolve) => { finishRefresh = resolve; });
  reopened.render(); await tick(); reopened.render();
  assert.ok(reopened.order().includes("repo:a/repo"));
  assert.ok(!reopened.order().includes("repo:empty/repo"));
  reopened.selectTab("发现");
  assert.ok(reopened.order().includes("repo:empty/repo"));
  assert.equal(reopened.find((node) => node.type === "CxBanner").props.title, "Skill 数据读取失败");
  reopened.find((node) => node.type === "MenuItem" && node.children.includes("查看 Skill 备份")).props.onClick();
  reopened.render();
  assert.equal(reopened.find((node) => node.type === "SkillBackupsDrawer").props.backups[0].id, "backup");
  assert.ok(reopened.notices.some((notice) => notice.message === "读取失败"));
  finishRefresh({ ...structuredClone(first.server), status: "failed", message: "仓库读取失败", skills: [],
    backups: [], repoErrors: ["仓库读取失败"] });
  await tick(); reopened.render();
  assert.equal(reopened.find((node) => node.type === "SkillBackupsDrawer").props.backups[0].id, "backup");
  assert.ok(reopened.cache.value?.repoErrors.includes("仓库读取失败"));
  reopened.selectTab("已安装");
  assert.ok(reopened.order().includes("repo:a/repo"));
  reopened.unmount();
});

test("a rejected scan retains the cached view and reports the failure", async () => {
  const first = createHarness();
  first.render(); await tick(); first.render(); first.unmount();
  first.cache.localStartedAt = 0;
  first.cache.catalogStartedAt = 0;
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  let finishRefresh!: (result: FixtureServer) => void;
  reopened.hooks.list = (command) => command === "list_installed_skills"
    ? Promise.reject(new Error("scan unavailable")) : new Promise((resolve) => { finishRefresh = resolve; });
  reopened.render(); await tick(); reopened.render();
  assert.ok(reopened.order().includes("repo:a/repo"));
  assert.ok(reopened.notices.some((notice) => notice.message.includes("scan unavailable")));
  finishRefresh(structuredClone(first.server));
  await tick(); reopened.render();
  reopened.unmount();
});

test("an old scan after a cached page mutation cannot replace the new state", async () => {
  const first = createHarness();
  first.server.skills = [skill("alpha", "a/repo@main")];
  first.render(); await tick(); first.render(); first.unmount();
  first.cache.localStartedAt = 0;
  first.cache.catalogStartedAt = 0;
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  const stale = structuredClone(first.server);
  let finishScan!: (result: FixtureServer) => void;
  let initial = true;
  reopened.hooks.list = (command) => {
    if (initial && command === "list_installed_skills") {
      initial = false;
      return new Promise((resolve) => { finishScan = resolve; });
    }
    return Promise.resolve(structuredClone(first.server));
  };
  reopened.hooks.mutation = async (_command, args) => {
    first.server.skills[0].agents = args.enabled ? ["codex"] : [];
    first.server.skills[0].enabled = Boolean(args.enabled);
    return structuredClone(first.server);
  };
  reopened.render();
  const toggle = reopened.rowElements("repo:a/repo", "a/repo@main", "alpha")
    .find((node) => node.type === "AgentToggle" && node.props.agent === "codex")!;
  await toggle.props.onToggle(); reopened.render();
  finishScan(stale);
  await tick(); reopened.render();
  const enabled = reopened.rowElements("repo:a/repo", "a/repo@main", "alpha")
    .find((node) => node.type === "AgentToggle" && node.props.agent === "codex")!;
  assert.equal(enabled.props.enabled, true);
  assert.equal(reopened.cache.value?.skills[0].enabled, true);
  reopened.unmount();
});

test("quick page switches reuse recent scans, while a manual refresh runs immediately", async () => {
  const first = createHarness();
  first.render(); await tick(); first.render(); first.unmount();
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  reopened.render(); await tick(); reopened.render();
  assert.ok(reopened.order().includes("repo:a/repo"));
  assert.deepEqual(reopened.calls, []);
  reopened.find((node) => isRefresh(node)).props.onClick();
  await tick();
  assert.deepEqual(reopened.calls, ["list_installed_skills"]);
  reopened.selectTab("发现"); reopened.find((node) => isRefresh(node)).props.onClick(); await tick();
  assert.deepEqual(reopened.calls, ["list_installed_skills", "refresh_skill_catalog"]);
  reopened.unmount();
});

test("catalog refresh shows progress without confusing a local scan, and clears it on failure", async () => {
  const ui = createHarness();
  let finishLocal!: (result: FixtureServer) => void;
  let finishCatalog!: (result: FixtureServer) => void;
  ui.hooks.list = (command) => new Promise((resolve) => {
    if (command === "list_installed_skills") finishLocal = resolve;
    else finishCatalog = resolve;
  });
  ui.render(); ui.render();
  assert.equal(ui.find((node) => isRefreshing(node)).props.disabled, true);
  finishLocal(structuredClone(ui.server));
  await tick(); ui.render();
  assert.equal(ui.find((node) => isRefresh(node)).props.disabled, false);
  assert.equal(ui.find((node) => node.props.className === "cx-skill-groups").props["aria-busy"], false);
  ui.selectTab("发现");
  assert.equal(ui.find((node) => isRefreshing(node)).props.disabled, true);
  finishCatalog(structuredClone(ui.server));
  await tick(); ui.render();
  assert.equal(ui.find((node) => isRefresh(node)).props.disabled, false);

  let failRefresh!: (error: Error) => void;
  ui.selectTab("发现");
  ui.hooks.list = () => new Promise((_resolve, reject) => { failRefresh = reject; });
  ui.find((node) => isRefresh(node)).props.onClick();
  ui.render();
  assert.equal(ui.find((node) => isRefreshing(node)).props.disabled, true);
  failRefresh(new Error("catalog unavailable"));
  await tick(); ui.render();
  assert.equal(ui.find((node) => isRefresh(node)).props.disabled, false);
  assert.ok(ui.notices.some((notice) => notice.message.includes("catalog unavailable")));
  ui.unmount();
});

test("a catalog refresh remains visible when reopening the page", async () => {
  const first = createHarness();
  first.render(); await tick(); first.render();
  let finishRefresh!: (result: FixtureServer) => void;
  first.selectTab("发现");
  first.hooks.list = () => new Promise((resolve) => { finishRefresh = resolve; });
  first.find((node) => isRefresh(node)).props.onClick();
  first.unmount();

  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  reopened.render();
  assert.equal(reopened.find((node) => isRefresh(node)).props.disabled, false);
  reopened.selectTab("发现");
  assert.equal(reopened.find((node) => isRefreshing(node)).props.disabled, true);
  assert.deepEqual(reopened.calls, []);
  finishRefresh(structuredClone(first.server));
  await tick(); reopened.render();
  assert.equal(reopened.find((node) => isRefresh(node)).props.disabled, false);
  reopened.unmount();
});

test("a refresh settling before mount effects does not leave its progress stuck", async () => {
  const first = createHarness();
  first.render(); await tick(); first.render();
  let finishRefresh!: (result: FixtureServer) => void;
  first.selectTab("发现");
  first.hooks.list = () => new Promise((resolve) => { finishRefresh = resolve; });
  first.find((node) => isRefresh(node)).props.onClick();
  first.unmount();

  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  reopened.render(false);
  assert.equal(reopened.find((node) => isRefresh(node)).props.disabled, false);
  finishRefresh(structuredClone(first.server));
  await tick();
  reopened.flushEffects();
  await tick(); reopened.render();
  reopened.selectTab("发现");
  assert.equal(reopened.find((node) => isRefresh(node)).props.disabled, false);
  reopened.unmount();
});

test("installed skills can refresh while first discovery is pending without starting another catalog request", async () => {
  const ui = createHarness();
  let finishCatalog!: (result: FixtureServer) => void;
  ui.hooks.list = command => command === "list_installed_skills"
    ? Promise.resolve(structuredClone(ui.server))
    : new Promise(resolve => { finishCatalog = resolve; });
  ui.render(); await tick(); ui.render();
  assert.deepEqual(ui.calls, ["list_installed_skills", "refresh_skill_catalog"]);
  ui.server.skills = [skill("new", "new/repo@main")];
  const refresh = ui.find(node => isRefresh(node));
  assert.equal(refresh.props.disabled, false);
  refresh.props.onClick();
  await tick(); ui.render();
  assert.ok(ui.order().includes("repo:new/repo"));
  assert.deepEqual(ui.calls, ["list_installed_skills", "refresh_skill_catalog", "list_installed_skills"]);
  ui.selectTab("发现");
  assert.equal(ui.find(node => node.props.className === "cx-skill-groups").props["aria-busy"], true);
  ui.selectTab("已安装");
  assert.equal(ui.find(node => node.props.className === "cx-skill-groups").props["aria-busy"], false);
  finishCatalog(structuredClone(ui.server));
  await tick(); ui.render();
  assert.equal(ui.calls.filter(command => command === "refresh_skill_catalog").length, 1);
  ui.unmount();
});

test("local scans and repository refreshes have independent intervals", async () => {
  const first = createHarness();
  first.render(); await tick(); first.render(); first.unmount();
  first.cache.localStartedAt = Date.now() - 31_000;
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  reopened.render(); await tick(); reopened.render();
  assert.deepEqual(reopened.calls, ["list_installed_skills"]);
  reopened.unmount();
  first.cache.catalogStartedAt = Date.now() - 301_000;
  const later = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  later.render(); await tick(); later.render();
  assert.deepEqual(later.calls, []);
  later.unmount();
});

test("a scan in progress is shared across page remounts", async () => {
  const first = createHarness();
  let finishScan!: (result: FixtureServer) => void;
  first.hooks.list = () => new Promise((resolve) => { finishScan = resolve; });
  first.render(); first.unmount();
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  reopened.render();
  assert.deepEqual(reopened.calls, []);
  finishScan(structuredClone(first.server));
  await tick(); reopened.render();
  assert.ok(reopened.order().includes("repo:a/repo"));
  assert.deepEqual(reopened.calls, ["refresh_skill_catalog"]);
  reopened.unmount();
});

test("a repository refresh finishing during a reopened page's local scan is not lost", async () => {
  const first = createHarness();
  first.server.repos = [{ owner: "new", name: "repo", branch: "main", subdir: "", enabled: true }];
  first.render(); await tick(); first.render(); first.unmount();
  first.cache.catalogStartedAt = 0;
  const oldPage = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  let finishCatalog!: (result: FixtureServer) => void;
  oldPage.hooks.list = () => new Promise((resolve) => { finishCatalog = resolve; });
  oldPage.render(); await tick(); oldPage.unmount();

  first.cache.localStartedAt = 0;
  const stale = structuredClone(first.server);
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  let finishLocal!: (result: FixtureServer) => void;
  let localScans = 0;
  reopened.hooks.list = (command) => {
    assert.equal(command, "list_installed_skills");
    localScans++;
    return localScans === 1
      ? new Promise((resolve) => { finishLocal = resolve; })
      : Promise.resolve(structuredClone(first.server));
  };
  reopened.render();
  first.server.skills = [{ ...skill("new", "new/repo@main"), installed: false }];
  finishCatalog(structuredClone(first.server));
  await tick(); reopened.render();
  assert.equal(reopened.find((node) => node.props.className === "cx-skill-groups").props["aria-busy"], true);
  finishLocal(stale);
  await tick(); await tick(); reopened.render();
  assert.ok(reopened.order().includes("repo:a/repo"));
  reopened.selectTab("发现");
  assert.ok(reopened.group("repo:new/repo").props.group.items.some((item: FixtureSkill) => item.id === "new"));
  assert.equal(localScans, 1);
  reopened.unmount();
});

test("a settled background operation waits for the initial local scan before rescanning", async () => {
  const ui = createHarness();
  let finishInitial!: (result: FixtureServer) => void;
  let finishFinal!: (result: FixtureServer) => void;
  let scans = 0;
  ui.hooks.list = (command) => {
    if (command !== "list_installed_skills") return Promise.resolve(structuredClone(ui.server));
    scans++;
    return new Promise((resolve) => { if (scans === 1) finishInitial = resolve; else finishFinal = resolve; });
  };
  ui.render();
  ui.registry.notifySettled(Symbol("other"));
  ui.registry.notifySettled(Symbol("other"));
  ui.registry.notifySettled(Symbol("other"));
  assert.equal(scans, 1);
  finishInitial(structuredClone(ui.server));
  await tick();
  assert.equal(scans, 2);
  assert.deepEqual(ui.calls, ["list_installed_skills", "list_installed_skills"]);
  finishFinal(structuredClone(ui.server));
  await tick(); ui.render();
  assert.equal(scans, 2);
  assert.equal(ui.calls.filter((command) => command === "refresh_skill_catalog").length, 1);
  ui.unmount();
});

test("an operation finishing while the page is closed invalidates the cached inventory", async () => {
  const first = createHarness();
  first.render(); await tick(); first.render(); first.unmount();
  first.server.skills = [skill("new", "new/repo@main")];
  first.registry.notifySettled(Symbol("other"));
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  reopened.render();
  assert.ok(reopened.order().includes("repo:a/repo"));
  await tick(); reopened.render();
  assert.ok(reopened.calls.includes("list_installed_skills"));
  assert.ok(reopened.order().includes("repo:new/repo"));
  reopened.unmount();
});

test("an invalidated scan reused after reopening is followed by a fresh local read", async () => {
  const first = createHarness();
  first.render(); await tick(); first.render(); first.unmount();
  first.cache.localStartedAt = 0;
  const oldPage = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  const stale = structuredClone(first.server);
  let finishOldScan!: (result: FixtureServer) => void;
  oldPage.hooks.list = () => new Promise((resolve) => { finishOldScan = resolve; });
  oldPage.render(); oldPage.unmount();

  first.server.skills = [skill("new", "new/repo@main")];
  first.registry.notifySettled(Symbol("other"));
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  reopened.render();
  assert.deepEqual(reopened.calls, []);
  finishOldScan(stale);
  await tick(); await tick(); reopened.render();
  assert.deepEqual(reopened.calls, ["list_installed_skills"]);
  assert.ok(reopened.order().includes("repo:new/repo"));
  reopened.unmount();
});

test("discovery finishing after an edit updates only the catalog without a second disk scan", async () => {
  const first = createHarness();
  first.server.skills = [skill("alpha", "a/repo@main")];
  first.server.repos = [{ owner: "new", name: "repo", branch: "main", subdir: "", enabled: true }];
  first.render(); await tick(); first.render(); first.unmount();
  first.cache.catalogStartedAt = 0;
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  let finishRefresh!: (result: FixtureServer) => void;
  reopened.hooks.list = (command) => command === "refresh_skill_catalog"
    ? new Promise((resolve) => { finishRefresh = resolve; }) : Promise.resolve(structuredClone(first.server));
  reopened.hooks.mutation = async (_command, args) => {
    first.server.skills[0].agents = args.enabled ? ["codex"] : [];
    first.server.skills[0].enabled = Boolean(args.enabled);
    return structuredClone(first.server);
  };
  reopened.render(); await tick(); reopened.render();
  const toggle = reopened.rowElements("repo:a/repo", "a/repo@main", "alpha")
    .find((node) => node.type === "AgentToggle" && node.props.agent === "codex")!;
  await toggle.props.onToggle(); reopened.render();
  finishRefresh({ ...structuredClone(first.server), skills: [skill("alpha", "a/repo@main"), { ...skill("remote", "new/repo@main"), installed: false }] });
  await tick(); await tick(); reopened.render();
  assert.equal(reopened.calls.filter((command) => command === "list_installed_skills").length, 0);
  reopened.selectTab("发现");
  assert.ok(reopened.group("repo:new/repo").props.group.items.some((item: FixtureSkill) => item.id === "remote"));
  reopened.selectTab("已安装");
  assert.equal(reopened.rowElements("repo:a/repo", "a/repo@main", "alpha")
    .find((node) => node.type === "AgentToggle" && node.props.agent === "codex")!.props.enabled, true);
  reopened.unmount();
});

test("a background repository refresh does not block actions on cached skills", async () => {
  const first = createHarness();
  first.render(); await tick(); first.render(); first.unmount();
  first.cache.catalogStartedAt = 0;
  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  let finishRefresh!: (result: FixtureServer) => void;
  reopened.hooks.list = (command) => command === "refresh_skill_catalog"
    ? new Promise((resolve) => { finishRefresh = resolve; }) : Promise.resolve(structuredClone(first.server));
  reopened.render(); await tick(); reopened.render();
  assert.equal(reopened.find(isMatchRepo).props.disabled, false);
  assert.equal(reopened.sort().props.disabled, false);
  assert.equal(reopened.group("repo:a/repo").props.disabled, false);
  reopened.drag("repo:z/repo", "repo:a/repo");
  assert.ok(reopened.order().indexOf("repo:z/repo") < reopened.order().indexOf("repo:a/repo"));
  finishRefresh(structuredClone(first.server));
  await tick(); reopened.unmount();
});

test("background operation bursts coalesce local rescans and still perform a final read", async () => {
  const ui = createHarness();
  ui.render(); await tick(); ui.render();
  let finishScan!: (result: FixtureServer) => void;
  let scans = 0;
  ui.hooks.list = (command) => {
    assert.equal(command, "list_installed_skills");
    scans++;
    return scans === 1 ? new Promise((resolve) => { finishScan = resolve; }) : Promise.resolve(structuredClone(ui.server));
  };
  ui.registry.notifySettled(Symbol("other"));
  ui.registry.notifySettled(Symbol("other"));
  ui.registry.notifySettled(Symbol("other"));
  assert.equal(scans, 1);
  ui.server.skills = [skill("new", "new/repo@main")];
  finishScan({ ...structuredClone(ui.server), skills: [skill("old", "old/repo@main")] });
  await tick(); ui.render();
  assert.equal(scans, 2);
  assert.ok(ui.order().includes("repo:new/repo"));
  ui.unmount();
});

test("installed groups default open when few and preserve interactions as new groups load", async () => {
  const ui = createHarness(JSON.stringify({ names: ["Manual"] }));
  ui.render();
  assert.equal(ui.activeTab("已安装"), true);
  // 分组数 <= 3 时默认展开，点击可收起再展开。
  assert.equal(ui.groupHead("custom:Manual").props["aria-expanded"], true);
  ui.groupHead("custom:Manual").props.onClick(); ui.render();
  assert.equal(ui.groupHead("custom:Manual").props["aria-expanded"], false);
  ui.groupHead("custom:Manual").props.onClick(); ui.render();
  await tick(); ui.render();
  assert.equal(ui.groupHead("custom:Manual").props["aria-expanded"], true);
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], false);
  ui.prompts.push("Renamed");
  await ui.groupButton("custom:Manual", "重命名").props.onClick(); ui.render();
  assert.equal(ui.groupHead("custom:Renamed").props["aria-expanded"], true);
  ui.find((node) => node.type === "button" && node.props["aria-label"] === "全部展开").props.onClick(); ui.render();
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], true);
  ui.server.skills.push(skill("later", "later/repo@main"));
  ui.find((node) => isRefresh(node)).props.onClick();
  await tick(); ui.render();
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], true);
  assert.equal(ui.groupHead("repo:later/repo").props["aria-expanded"], false);
  ui.find((node) => node.type === "button" && node.props["aria-label"] === "全部折叠").props.onClick(); ui.render();
  assert.equal(ui.groupHead("custom:Renamed").props["aria-expanded"], false);
  ui.search("alpha");
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], true);
  ui.search("");
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], false);
  ui.selectTab("发现"); ui.selectTab("已安装");
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], false);
  const reopened = createHarness(ui.storage.get("codex-plus-plus.skill-groups.v1"));
  reopened.render(); await tick(); reopened.render();
  assert.equal(reopened.activeTab("已安装"), true);
  assert.equal(reopened.groupHead("custom:Renamed").props["aria-expanded"], false);
});

test("collapsing search results preserves hidden groups' open and closed states", async () => {
  const ui = createHarness(JSON.stringify({ names: ["Manual"] }));
  ui.server.skills.push(skill("alpha-two", "b/repo@main"));
  ui.render(); await tick(); ui.render();
  ui.groupHead("custom:Manual").props.onClick(); ui.render();
  ui.groupHead("repo:a/repo").props.onClick(); ui.render();
  assert.equal(ui.groupHead("repo:z/repo").props["aria-expanded"], false);
  ui.search("alpha");
  assert.deepEqual(ui.order(), ["repo:a/repo", "repo:b/repo"]);
  ui.find((node) => node.type === "button" && node.props["aria-label"] === "全部折叠").props.onClick(); ui.render();
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], false);
  assert.equal(ui.groupHead("repo:b/repo").props["aria-expanded"], false);
  ui.groupHead("repo:a/repo").props.onClick(); ui.render();
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], true);
  ui.groupHead("repo:a/repo").props.onClick(); ui.render();
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], false);
  ui.search("alpha-two");
  assert.equal(ui.groupHead("repo:b/repo").props["aria-expanded"], true);
  ui.search("");
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], false);
  assert.equal(ui.groupHead("repo:b/repo").props["aria-expanded"], false);
  assert.equal(ui.groupHead("repo:z/repo").props["aria-expanded"], false);
  assert.equal(ui.groupHead("custom:Manual").props["aria-expanded"], true);
  ui.search("alpha");
  ui.find((node) => node.type === "button" && node.props["aria-label"] === "全部展开").props.onClick(); ui.render();
  ui.search("");
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], true);
  assert.equal(ui.groupHead("repo:b/repo").props["aria-expanded"], true);
  assert.equal(ui.groupHead("repo:z/repo").props["aria-expanded"], false);
});

test("collapsed installed groups support per-agent batch enable and disable", async () => {
  const ui = createHarness();
  ui.server.skills = [skill("alpha", "a/repo@main"), { ...skill("beta", "a/repo@main"), agents: ["claude"] }, skill("zeta", "z/repo@main")];
  ui.render(); await tick(); ui.render();
  assert.equal(ui.activeTab("已安装"), true);
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], false);
  ui.hooks.mutation = async (command, args) => {
    assert.equal(command, "set_skill_enabled_for");
    const item = ui.server.skills.find((entry) => entry.id === args.id)!;
    item.agents = item.agents.filter((agent) => agent !== args.agent);
    if (args.enabled) item.agents.push(String(args.agent));
    item.enabled = item.agents.includes("codex");
    return args.includeInventory === false ? { status: "ok", message: "ok" } : structuredClone(ui.server);
  };
  ui.groupSelect("repo:a/repo", "codex").props.onChange(true);
  for (let index = 0; index < 20 && ui.registry.getSnapshot().length; index++) await tick();
  await tick(); ui.render();
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], false);
  assert.deepEqual(ui.server.skills.map((item) => item.agents), [["codex"], ["claude", "codex"], []]);
  ui.groupSelect("repo:a/repo", "codex").props.onChange(false);
  for (let index = 0; index < 20 && ui.registry.getSnapshot().length; index++) await tick();
  await tick(); ui.render();
  assert.equal(ui.groupHead("repo:a/repo").props["aria-expanded"], false);
  assert.deepEqual(ui.server.skills.map((item) => item.agents), [[], ["claude"], []]);
  assert.deepEqual(ui.requests.filter((request) => request.command === "set_skill_enabled_for")
    .map(({ args }) => [args.agent, args.id, args.enabled, args.includeInventory]), [
    ["codex", "alpha", true, false], ["codex", "beta", true, undefined],
    ["codex", "alpha", false, false], ["codex", "beta", false, undefined],
  ]);
  assert.equal(ui.requests.filter((request) => request.command === "list_installed_skills").length, 1);
  ui.unmount();
});

test("a rejected final batch request refreshes once and preserves the successful changes", async () => {
  const ui = createHarness();
  ui.server.skills = [skill("alpha", "a/repo@main"), skill("beta", "a/repo@main")];
  ui.render(); await tick(); ui.render();
  ui.hooks.mutation = async (_command, args) => {
    if (args.id === "beta") throw new Error("beta failed");
    ui.server.skills[0].agents = ["codex"];
    ui.server.skills[0].enabled = true;
    return { status: "ok", message: "ok" };
  };
  ui.groupSelect("repo:a/repo", "codex").props.onChange(true);
  for (let index = 0; index < 20 && ui.registry.getSnapshot().length; index++) await tick();
  await tick(); ui.render();
  assert.equal(ui.requests.filter((request) => request.command === "list_installed_skills").length, 2);
  assert.equal(ui.rowElements("repo:a/repo", "a/repo@main", "alpha")
    .find((node) => node.type === "AgentToggle" && node.props.agent === "codex")!.props.enabled, true);
  assert.equal(ui.rowElements("repo:a/repo", "a/repo@main", "beta")
    .find((node) => node.type === "AgentToggle" && node.props.agent === "codex")!.props.enabled, false);
  assert.ok(ui.notices.some((notice) => notice.status === "failed" && notice.message.includes("beta failed")));
  ui.unmount();
});

test("a remounted page keeps batch progress until an overlapping refresh and its follow-up complete", async () => {
  const first = createHarness();
  first.server.skills = [skill("alpha", "a/repo@main"), skill("beta", "a/repo@main")];
  first.render(); await tick(); first.render();
  let finishBatch!: () => void;
  first.hooks.mutation = async (_command, args) => {
    const item = first.server.skills.find((entry) => entry.id === args.id)!;
    if (args.id === "beta") await new Promise<void>((resolve) => { finishBatch = resolve; });
    item.agents = ["codex"];
    item.enabled = true;
    return args.includeInventory === false ? { status: "ok", message: "ok" } : structuredClone(first.server);
  };
  first.groupSelect("repo:a/repo", "codex").props.onChange(true);
  await tick();
  first.unmount();

  const reopened = createHarness("{}", { server: first.server, registry: first.registry, cache: first.cache });
  let finishInitial!: (result: FixtureServer) => void;
  let finishFollowUp!: (result: FixtureServer) => void;
  let scans = 0;
  reopened.hooks.list = (command) => {
    assert.equal(command, "list_installed_skills");
    scans++;
    return new Promise((resolve) => { if (scans === 1) finishInitial = resolve; else finishFollowUp = resolve; });
  };
  reopened.render(); await tick(); reopened.render();
  assert.equal(scans, 0);
  const stale = structuredClone(first.server);
  reopened.registry.notifySettled(Symbol("other"));
  assert.equal(scans, 1);
  finishBatch();
  await tick(); await tick(); reopened.render();
  assert.equal(reopened.registry.getSnapshot().length, 1);
  assert.equal(reopened.groupSelect("repo:a/repo", "codex").props.busy, true);
  finishInitial(stale);
  await tick(); reopened.render();
  assert.equal(scans, 2);
  assert.equal(reopened.registry.getSnapshot().length, 1);
  finishFollowUp(structuredClone(first.server));
  for (let index = 0; index < 20 && reopened.registry.getSnapshot().length; index++) await tick();
  reopened.render();
  assert.equal(reopened.registry.getSnapshot().length, 0);
  assert.equal(reopened.rowElements("repo:a/repo", "a/repo@main", "beta")
    .find((node) => node.type === "AgentToggle" && node.props.agent === "codex")!.props.enabled, true);
  assert.equal(scans, 2);
  reopened.unmount();
});

test("a failed batch completion notification releases the operation and reports the error", async () => {
  const ui = createHarness();
  ui.server.skills = [skill("alpha", "a/repo@main")];
  ui.render(); await tick(); ui.render();
  const unsubscribe = ui.registry.subscribeSettled((_owner, progress) => {
    if (!progress) throw new Error("refresh notification failed");
  });
  ui.hooks.mutation = async () => structuredClone(ui.server);
  ui.groupSelect("repo:a/repo", "codex").props.onChange(true);
  for (let index = 0; index < 20 && !ui.notices.some((notice) => notice.status === "failed"); index++) await tick();
  assert.equal(ui.registry.getSnapshot().length, 0);
  assert.ok(ui.notices.some((notice) => notice.message.includes("refresh notification failed")));
  unsubscribe();
  ui.unmount();
});

test("group toolbar icons retain accessible labels and fold or expand groups", async () => {
  const ui = createHarness();
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  const control = (label: string) => ui.find((node) => node.type === "button" && node.props["aria-label"] === label);
  for (const [label, icon] of [["新建分组", "FolderPlus"], ["全部折叠", "ChevronsUp"], ["全部展开", "ChevronsDown"]]) {
    const button = control(label);
    assert.equal(button.props.title, label);
    assert.equal(button.children[0].type, icon);
  }
  control("全部折叠").props.onClick(); ui.render();
  for (const key of ui.order()) assert.equal(ui.groupHead(key).props["aria-expanded"], false);
  control("全部展开").props.onClick(); ui.render();
  for (const key of ui.order()) assert.equal(ui.groupHead(key).props["aria-expanded"], true);
});

test("repository matching lives in the page menu and migrates only successful associations", async () => {
  const original = skill("first", "local");
  const failed = skill("second", "local");
  const ui = createHarness(JSON.stringify({ names: ["Manual"], assignmentsByIdentity: {
    [skillIdentityKey(original)]: "custom:Manual", [skillIdentityKey(failed)]: "",
  } }));
  ui.server.skills = [original, failed];
  ui.render(); await tick(); ui.render();
  const trailing = ui.find((node) => node.type === "CxFilters").props.trailing;
  assert.ok(trailing.children.some((node: Element) => node?.props?.["aria-label"] === "新建分组"));
  ui.find(isMatchRepo).props.onClick(); ui.render();
  const drawer = ui.find((node) => node.type === "SkillSourceMatchDrawer");
  assert.deepEqual(Array.from(drawer.props.localSkillIds), ["first", "second"]);
  ui.hooks.mutation = async (command) => {
    assert.equal(command, "apply_skill_repository_matches");
    ui.server.skills = [{ ...original, repoKey: "owner/repo@main" }, failed];
    return { ...structuredClone(ui.server), status: "failed", message: "one failed", applied: [
      { localId: "first", fromRepoKey: "local", toRepoKey: "owner/repo@main" },
    ] };
  };
  await drawer.props.onApply([]);
  ui.render();
  assert.deepEqual(ui.savedState().assignmentsByIdentity, {
    [skillIdentityKey(skill("first", "owner/repo@main"))]: "custom:Manual",
    [skillIdentityKey(failed)]: "",
  });
  assert.equal(ui.notices.at(-1)?.status, "failed");
  ui.unmount();
});

test("a split physical installation retains the previously assigned group after source association", async () => {
  const previous: FixtureSkill = { ...skill("alpha", ""), instanceKey: "alpha:C:/agents/alpha",
    conflict: "多个独立安装", conflictKind: "equal-independent", locations: [
      { manifestPath: "C:/agents/alpha/SKILL.md", originalPath: "C:/agents/alpha", selectable: true, rootKind: "shared", managed: false, enabled: true },
      { manifestPath: "C:/claude/alpha/SKILL.md", originalPath: "C:/claude/alpha", selectable: true, rootKind: "claude", managed: false, enabled: true },
    ] };
  const selected: FixtureSkill = { ...previous, repoKey: "other/repo@main", instanceKey: "alpha:C:/claude/alpha",
    conflictKind: "independent", locations: [previous.locations![1]] };
  const retained: FixtureSkill = { ...previous, conflictKind: "independent", locations: [previous.locations![0]] };
  const ui = createHarness(JSON.stringify({ names: ["Manual"], assignmentsByIdentity: {
    [skillIdentityKey(previous)]: "custom:Manual",
  } }));
  ui.server.skills = [previous];
  ui.render(); await tick(); ui.render();
  ui.find(isMatchRepo).props.onClick(); ui.render();
  const drawer = ui.find((node) => node.type === "SkillSourceMatchDrawer");
  ui.hooks.mutation = async (command) => {
    assert.equal(command, "apply_skill_repository_matches");
    ui.server.skills = [retained, selected];
    return { ...structuredClone(ui.server), applied: [{
      localId: "alpha", fromRepoKey: "", toRepoKey: selected.repoKey, localPath: "C:/claude/alpha",
    }] };
  };
  await drawer.props.onApply([{ localId: "alpha", repoKey: selected.repoKey, repoPath: "alpha",
    previewId: "preview", localPath: "C:/claude/alpha" }]);
  ui.render();
  assert.equal(ui.savedState().assignmentsByIdentity[skillIdentityKey(retained)], "custom:Manual");
  assert.equal(ui.savedState().assignmentsByIdentity[skillIdentityKey(selected)], "custom:Manual");
  const items = ui.group("custom:Manual").props.group.items as FixtureSkill[];
  assert.equal(items.length, 1);
  assert.deepEqual(items[0].displayInstances?.map((item) => item.instanceKey), [retained.instanceKey, selected.instanceKey]);
  ui.unmount();
});

test("legacy grouping of an equal aggregate follows only the explicitly associated location after splitting", async () => {
  const previous: FixtureSkill = { ...skill("alpha", ""), instanceKey: "alpha:C:/agents/alpha",
    conflict: "多个独立安装", conflictKind: "equal-independent", locations: [
      { manifestPath: "C:/agents/alpha/SKILL.md", originalPath: "C:/agents/alpha", selectable: true, rootKind: "shared", managed: false, enabled: true },
      { manifestPath: "C:/claude/alpha/SKILL.md", originalPath: "C:/claude/alpha", selectable: true, rootKind: "claude", managed: false, enabled: true },
    ] };
  const selected: FixtureSkill = { ...previous, repoKey: "other/repo@main", instanceKey: "alpha:C:/claude/alpha",
    conflictKind: "independent", locations: [previous.locations![1]] };
  const retained: FixtureSkill = { ...previous, conflictKind: "independent", locations: [previous.locations![0]] };
  const ui = createHarness(JSON.stringify({ names: ["Manual"], assignments: { alpha: "Manual" } }));
  ui.server.skills = [previous];
  ui.render(); await tick(); ui.render(); ui.render();
  assert.equal(ui.savedState().assignmentsByIdentity[skillGroupIdentityKey(previous)], "custom:Manual");
  assert.equal(ui.group("custom:Manual").props.group.items.length, 1);
  ui.find(isMatchRepo).props.onClick(); ui.render();
  const drawer = ui.find((node) => node.type === "SkillSourceMatchDrawer");
  ui.hooks.mutation = async () => {
    ui.server.skills = [retained, selected];
    return { ...structuredClone(ui.server), applied: [{
      localId: "alpha", fromRepoKey: "", toRepoKey: selected.repoKey, localPath: "C:/claude/alpha",
    }] };
  };
  await drawer.props.onApply([{ localId: "alpha", repoKey: selected.repoKey, repoPath: "alpha",
    previewId: "preview", localPath: "C:/claude/alpha" }]);
  ui.render(); ui.render();
  assert.equal(ui.savedState().assignmentsByIdentity[skillIdentityKey(retained)], undefined);
  assert.equal(ui.savedState().assignmentsByIdentity[skillIdentityKey(selected)], "custom:Manual");
  assert.deepEqual(ui.group("user").props.group.items.map((item: FixtureSkill) => item.instanceKey), [retained.instanceKey]);
  assert.deepEqual(ui.group("custom:Manual").props.group.items.map((item: FixtureSkill) => item.instanceKey), [selected.instanceKey]);
  ui.unmount();
});

test("updates of an associated original open a preview instead of entering the old update queue", async () => {
  const ui = createHarness();
  ui.server.skills = [{ ...skill("original", "owner/repo@main"), originalDir: "C:\\skills\\original", updateOwner: "in_place", updateAvailable: true }];
  ui.render(); await tick(); ui.render();
  const update = ui.rowElements("repo:owner/repo", "owner/repo@main", "original")
    .find((node) => node.type === "Button" && node.children.includes("更新"));
  assert.ok(update);
  update.props.onClick(); ui.render();
  const preview = ui.find((node) => node.type === "SkillInPlaceUpdateDrawer");
  assert.equal(preview.props.id, "original");
  assert.equal(preview.props.localPath, "C:\\skills\\original");
  assert.equal(ui.registry.getUpdates().length, 0);
  ui.unmount();
});

test("group updates use the row's original directory, exclude filtered items and do not block other rows", async () => {
  const ui = createHarness();
  const repoKey = "owner/repo@main";
  ui.server.skills = ["original", "hidden"].map(id => ({ ...skill(id, repoKey), originalDir: `C:/skills/${id}`, updateOwner: "in_place", updateAvailable: true }));
  ui.render(); await tick(); ui.search("original");
  let finish!: () => void;
  ui.hooks.mutation = async (command, args) => {
    if (command === "preview_skill_in_place_update") {
      await new Promise<void>(resolve => { finish = resolve; });
      return { status: "ok", previewId: "approved", currentHash: "old", localChanges: false, conflicts: [] };
    }
    assert.equal(command, "execute_skill_in_place_update");
    assert.deepEqual(structuredClone(args), { previewId: "approved", allowLocalChanges: false, scoped: true });
    return structuredClone(ui.server);
  };
  const button = ui.find(node => node.props.className?.includes("cx-skill-update-group"));
  assert.match(button.props.title, /可更新 Skill（1）/);
  button.props.onClick(); await tick();
  assert.deepEqual(structuredClone(ui.requests.at(-1)?.args), { id: "original", repoKey, localPath: "C:/skills/original" });
  ui.search("");
  const other = ui.rowElements("repo:owner/repo", repoKey, "hidden");
  assert.equal(other.find(node => node.type === "AgentToggle")!.props.disabled, false);
  assert.equal(ui.registry.getUpdates().length, 1);
  finish(); await tick();
  assert.equal(ui.calls.filter(cmd => cmd === "execute_skill_in_place_update").length, 1);
  assert.equal(ui.registry.getFailures(), null);
  ui.unmount();
});

test("a queued drawer request survives navigation and never silently authorizes uncertain files", async () => {
  for (const change of [{ localChanges: true }, { currentHash: "" }, { localOnlyFiles: ["notes.md"] }, { conflicts: ["different"] }, { identical: true }, {}]) {
    const ui = createHarness();
    const repoKey = "one/repo@main";
    ui.server.skills = [{ ...skill("alpha", repoKey), originalDir: "C:/alpha", updateAvailable: true }];
    ui.render(); await tick(); ui.render();
    ui.rowElements("repo:one/repo", repoKey, "alpha").find(node => node.children.includes("更新"))!.props.onClick();
    ui.render();
    let finish!: (preview: any) => void;
    const pending = new Promise(resolve => { finish = resolve; });
    const drawer = ui.find(node => node.type === "SkillInPlaceUpdateDrawer");
    assert.equal(drawer.props.onQueue(pending, false), true);
    assert.equal(drawer.props.onQueue(pending, false), false);
    ui.unmount();
    const next = createHarness("{}", { server: ui.server, registry: ui.registry, cache: ui.cache });
    next.render();
    ui.hooks.mutation = async () => structuredClone(ui.server);
    finish({ status: "ok", previewId: "once", conflicts: [], currentHash: "known", localChanges: false, ...change });
    await tick(); next.render();
    const clean = !Object.keys(change).length;
    assert.equal(ui.calls.includes("preview_skill_in_place_update"), false);
    assert.equal(ui.calls.includes("execute_skill_in_place_update"), clean);
    assert.equal(ui.calls.includes("discard_skill_in_place_update_preview"), !clean);
    assert.equal(next.registry.getReviews().length, clean || change.identical ? 0 : 1);
    if (!clean && !change.identical) {
      next.find(node => node.children.includes("查看更新")).props.onClick(); next.render();
      const review = next.find(node => node.type === (change.conflicts ? "SkillDetailDrawer" : "SkillInPlaceUpdateDrawer"));
      if (!change.conflicts) assert.equal(review.props.localPath, "C:/alpha");
      review.props.onClose(); next.render();
      assert.equal(next.registry.getReviews().length, 1);
    }
    assert.equal(next.registry.getUpdates().length, 0);
    next.unmount();
  }
});

test("individual toggles queue independently, recheck every affected id once and revert failures", async () => {
  const ui = createHarness();
  ui.server.skills = ["first", "second"].map(id => skill(id, "a/repo@main"));
  ui.render(); await tick(); ui.render();
  const before = ui.calls.filter(cmd => cmd === "list_installed_skills").length;
  let release!: () => void;
  ui.hooks.mutation = async (_cmd, args) => {
    assert.equal(args.includeInventory, false);
    if (args.id === "first") {
      await new Promise<void>(resolve => { release = resolve; });
      return { status: "failed", message: "read only" };
    }
    ui.server.skills[1].agents.push("codex");
    return { status: "ok", message: "enabled" };
  };
  const toggle = (id: string) => ui.rowElements("repo:a/repo", "a/repo@main", id).find(node => node.type === "AgentToggle" && node.props.agent === "codex")!;
  const first = toggle("first").props.onToggle(); await tick(); ui.render();
  assert.equal(toggle("first").props.pending, true);
  assert.equal(toggle("first").props.enabled, true);
  assert.equal(toggle("second").props.disabled, false);
  const second = toggle("second").props.onToggle();
  ui.render();
  assert.equal(toggle("second").props.pending, true);
  release(); await Promise.all([first, second]); ui.render();
  assert.equal(toggle("first").props.enabled, false);
  assert.equal(toggle("second").props.enabled, true);
  assert.ok(ui.notices.some(notice => notice.status === "failed" && notice.message.includes("read only")));
  assert.deepEqual(ui.requests.filter(request => request.command === "list_installed_skills").slice(before)
    .map(request => request.args.id), ["first", "second"]);
  ui.unmount();
});

test("a burst keeps both catalogs in sync while per-id checks complete in reverse order", async () => {
  const ui = createHarness();
  const repoKey = "a/repo@main";
  ui.server.repos = [{ owner: "a", name: "repo", branch: "main", subdir: "", enabled: true }];
  ui.server.skills = ["first", "second"].map(id => ({ ...skill(id, repoKey), repoPath: `tools/${id}` }));
  const catalog = ui.server.skills.map(item => ({ ...item, name: `Published ${item.id}` }));
  const finish = new Map<string, () => void>();
  ui.hooks.list = async (command, args) => {
    if (command === "refresh_skill_catalog") return { ...ui.server, catalog };
    if (!args.id) return structuredClone(ui.server);
    return new Promise(resolve => finish.set(String(args.id), () => resolve(structuredClone(ui.server))));
  };
  ui.hooks.mutation = async (_command, args) => {
    const item = ui.server.skills.find(entry => entry.id === args.id)!;
    item.agents = ["claude"];
    item.name = `Checked ${item.id}`;
    ui.server.backups.push({ id: `${item.id}-backup`, skillId: item.id, name: item.name, backedUpAt: "now" });
    return { status: "ok", message: "ok" };
  };
  ui.render(); await tick(); ui.render();
  const toggle = (id: string) => ui.rowElements("repo:a/repo", repoKey, id).find(node => node.type === "AgentToggle" && node.props.agent === "claude")!;
  await Promise.all([toggle("first").props.onToggle(), toggle("second").props.onToggle()]);
  ui.render();
  assert.deepEqual([...finish.keys()], ["first", "second"]);
  assert.ok(ui.requests.filter(request => request.command === "list_installed_skills" && request.args.id)
    .every(request => request.args.includeBackups === true));
  for (const id of ["first", "second"]) assert.equal(toggle(id).props.enabled, true);
  ui.selectTab("发现");
  const discovery = () => ui.group("repo:a/repo").props.group.items as FixtureSkill[];
  assert.ok(discovery().every(item => item.agents.includes("claude")));
  finish.get("second")!(); await tick(); finish.get("first")!(); await tick(); ui.render();
  assert.deepEqual(discovery().map(item => item.name), ["Published first", "Published second"]);
  assert.deepEqual(ui.cache.value?.skills.map(item => item.name), ["Checked first", "Checked second"]);
  assert.deepEqual(ui.cache.value?.backups.map(backup => backup.skillId).sort(), ["first", "second"]);
  ui.unmount();
});

test("a full refresh supersedes a delayed single-id response, including its backup list", async () => {
  const ui = createHarness();
  ui.server.skills = [skill("alpha", "a/repo@main")];
  ui.render(); await tick(); ui.render();
  let finish!: () => void;
  ui.hooks.list = async (_command, args) => {
    const snapshot = structuredClone(ui.server);
    return args.id ? new Promise(resolve => { finish = () => resolve(snapshot); }) : snapshot;
  };
  ui.hooks.mutation = async () => {
    ui.server.skills[0].agents = ["claude"];
    return { status: "ok", message: "ok" };
  };
  const toggle = () => ui.rowElements("repo:a/repo", "a/repo@main", "alpha").find(node => node.type === "AgentToggle" && node.props.agent === "claude")!;
  await toggle().props.onToggle(); ui.render();
  assert.equal(toggle().props.enabled, true);
  ui.server.skills[0].agents = [];
  ui.server.backups = [{ id: "new", skillId: "alpha", name: "alpha", backedUpAt: "now" }];
  ui.find(isRefresh).props.onClick(); await tick(); ui.render();
  assert.equal(toggle().props.enabled, false);
  finish(); await tick(); ui.render();
  assert.equal(toggle().props.enabled, false);
  assert.equal(ui.cache.value?.backups[0].id, "new");
  ui.unmount();
});

test("a later Codex toggle takes over the pending backup check for another Agent of the same id", async () => {
  const ui = createHarness();
  ui.server.skills = [{ ...skill("alpha", "a/repo@main"), agents: ["claude"] }];
  ui.render(); await tick(); ui.render();
  let finish: (() => void) | undefined;
  ui.hooks.list = async () => {
    const snapshot = structuredClone(ui.server);
    return finish ? snapshot : new Promise(resolve => { finish = () => resolve(snapshot); });
  };
  ui.hooks.mutation = async (_command, args) => {
    if (args.agent === "claude") {
      ui.server.skills[0].agents = [];
      ui.server.backups = [{ id: "disabled", skillId: "alpha", name: "alpha", backedUpAt: "now" }];
    } else ui.server.skills[0].agents = ["codex"];
    return { status: "ok", message: "ok" };
  };
  const toggle = (agent: string) => ui.rowElements("repo:a/repo", "a/repo@main", "alpha")
    .find(node => node.type === "AgentToggle" && node.props.agent === agent)!;
  await toggle("claude").props.onToggle(); ui.render();
  await toggle("codex").props.onToggle(); await tick(); ui.render();
  assert.equal(ui.requests.at(-1)?.args.includeBackups, true);
  assert.equal(ui.cache.value?.backups[0].id, "disabled");
  assert.ok(finish);
  finish(); await tick(); ui.render();
  assert.equal(toggle("codex").props.enabled, true);
  assert.equal(toggle("claude").props.enabled, false);
  ui.unmount();
});

test("a single switch is reusable before the scan finishes, and a stale scan cannot undo its second click", async () => {
  const ui = createHarness();
  ui.server.skills = [skill("alpha", "a/repo@main")];
  ui.render(); await tick(); ui.render();
  const scans: Array<() => void> = [];
  ui.hooks.list = () => {
    const captured = structuredClone(ui.server);
    return new Promise(resolve => scans.push(() => resolve(captured)));
  };
  ui.hooks.mutation = async (_cmd, args) => {
    ui.server.skills[0].agents = args.enabled ? ["codex"] : [];
    return { status: "ok", message: "ok" };
  };
  const toggle = () => ui.rowElements("repo:a/repo", "a/repo@main", "alpha").find(node => node.type === "AgentToggle" && node.props.agent === "codex")!;
  await toggle().props.onToggle(); ui.render();
  assert.equal(scans.length, 1);
  assert.equal(toggle().props.disabled, false);
  assert.equal(toggle().props.enabled, true);
  await toggle().props.onToggle(); ui.render();
  assert.equal(toggle().props.enabled, false);
  scans[0](); await tick(); ui.render();
  assert.equal(scans.length, 2);
  assert.equal(toggle().props.enabled, false);
  scans[1](); await tick(); ui.render();
  assert.equal(toggle().props.enabled, false);
  ui.unmount();
});

test("managed updates with a working directory open a preview and forward the local-edit decision", async () => {
  const ui = createHarness();
  ui.server.skills = [{ ...skill("alpha", "owner/repo@main"), originalDir: "C:/other/alpha", managedSourceDir: "C:/managed/alpha", updateOwner: "manager", updateAvailable: true }];
  ui.render(); await tick(); ui.render();
  const row = ui.rowElements("repo:owner/repo", "owner/repo@main", "alpha");
  row.find(node => node.type === "Button" && node.children.includes("更新"))!.props.onClick(); ui.render();
  const preview = ui.find(node => node.type === "SkillInPlaceUpdateDrawer");
  assert.equal(preview.props.localPath, "C:/managed/alpha");
  assert.equal(ui.registry.getUpdates().length, 0);
  ui.hooks.mutation = async (command, args) => {
    assert.equal(command, "execute_skill_in_place_update");
    assert.deepEqual(structuredClone(args), { previewId: "preview", allowLocalChanges: true, scoped: true });
    return structuredClone(ui.server);
  };
  assert.equal(preview.props.onQueue(Promise.resolve({ status: "ok", previewId: "preview", conflicts: [], localChanges: true }), true), true);
  await tick();
  assert.equal(ui.calls.filter(command => command === "execute_skill_in_place_update").length, 1);
  assert.equal(ui.registry.getFailures(), null);
  ui.unmount();
});

test("different Agent installations share a group row without losing paths, status or assignments", async () => {
  const instances: FixtureSkill[] = [
    { ...skill("alpha", ""), instanceKey: "alpha:C:/agents/alpha", conflict: "内容不同", conflictKind: "independent",
      agents: ["codex"], enabled: true, description: "Codex copy",
      locations: [{ manifestPath: "C:/agents/alpha/SKILL.md", originalPath: "C:/agents/alpha", selectable: true, rootKind: "shared", managed: false, enabled: true }] },
    { ...skill("alpha", ""), instanceKey: "alpha:C:/claude/alpha", conflict: "内容不同", conflictKind: "independent",
      agents: ["claude"], description: "Claude copy",
      locations: [{ manifestPath: "C:/claude/alpha/SKILL.md", originalPath: "C:/claude/alpha", selectable: true, rootKind: "claude", managed: false, enabled: true }] },
    { ...skill("alpha", ""), instanceKey: "alpha:C:/grok/alpha", conflict: "内容不同", conflictKind: "independent",
      agents: ["grok"], description: "Grok unique",
      locations: [{ manifestPath: "C:/grok/alpha/SKILL.md", originalPath: "C:/grok/alpha", selectable: true, rootKind: "grok", managed: false, enabled: true }] },
  ];
  const ui = createHarness(JSON.stringify({ names: ["Manual"] }));
  ui.server.skills = instances;
  ui.render(); await tick(); ui.render();
  assert.equal(ui.group("user").props.group.items.length, 1);
  assert.equal(ui.find((node) => node.type === "CxFilters").props.items.find((item: { id: string }) => item.id === "installed").count, 1);
  const row = ui.rowElements("user", "", "alpha", instances[0]);
  const toggles = row.filter((node) => node.type === "AgentToggle");
  assert.ok(toggles.every((node) => node.props.enabled));
  const codex = toggles.find((node) => node.props.agent === "codex")!;
  assert.equal(codex.props.disabled, false);
  assert.ok(toggles.filter((node) => node.props.agent !== "codex").every((node) => node.props.disabled));
  ui.hooks.mutation = async (command, args) => {
    assert.equal(command, "set_skill_enabled_for");
    assert.equal(args.agent, "codex");
    assert.equal(args.id, "alpha");
    instances[0].agents = args.enabled ? ["codex"] : [];
    instances[0].enabled = Boolean(args.enabled);
    instances[0].locations![0].enabled = Boolean(args.enabled);
    return structuredClone(ui.server);
  };
  await codex.props.onToggle(); ui.render();
  assert.deepEqual(instances.slice(1).map((item) => item.agents), [["claude"], ["grok"]]);
  ui.groupSelect("user", "claude").props.onChange(false);
  await tick();
  assert.equal(ui.requests.filter((request) => request.command === "set_skill_enabled_for").length, 1);
  ui.groupSelect("user", "codex").props.onChange(true);
  for (let index = 0; index < 20 && ui.registry.getSnapshot().length; index++) await tick();
  await tick(); ui.render();
  assert.deepEqual(ui.requests.filter((request) => request.command === "set_skill_enabled_for").map((request) =>
    JSON.parse(JSON.stringify(request.args))), [
    { agent: "codex", id: "alpha", enabled: false, expectedSkillsDir: "C:/codex/skills" },
    { agent: "codex", id: "alpha", enabled: true, expectedSkillsDir: "C:/codex/skills" },
  ]);
  assert.deepEqual(instances.slice(1).map((item) => item.agents), [["claude"], ["grok"]]);
  ui.search("Grok unique");
  const found = ui.group("user").props.group.items[0] as FixtureSkill;
  assert.equal(found.displayInstances?.length, 3);
  assert.deepEqual(found.locations?.map((location) => location.manifestPath),
    instances.flatMap((item) => item.locations!.map((location) => location.manifestPath)));
  ui.search("");
  ui.rowElements("user", "", "alpha", instances[0]).find((node) => node.type === "MenuItem" && node.children.includes("Manual"))!.props.onClick();
  ui.render();
  assert.equal(ui.group("custom:Manual").props.group.items.length, 1);
  for (const item of instances) assert.equal(ui.savedState().assignmentsByIdentity[skillGroupIdentityKey(item)], "custom:Manual");
  ui.unmount();
});

test("the same repository can provide different Agent paths without a conflict warning", async () => {
  const codex = { ...skill("alpha", "owner/repo@main"), instanceKey: "alpha:C:/codex/alpha",
    repoPath: ".agents/skills/alpha", updateOwner: "manager", agents: ["codex"], enabled: true,
    safeToggleAgents: ["codex"],
    locations: [{ manifestPath: "C:/codex/alpha/SKILL.md", rootKind: "codex", managed: true, enabled: true }] };
  const claude = { ...skill("alpha", "owner/repo@main"), instanceKey: "alpha:C:/claude/alpha",
    repoPath: ".codex/skills/alpha", originalDir: "C:/claude/alpha", updateOwner: "", agents: ["claude"],
    locations: [{ manifestPath: "C:/claude/alpha/SKILL.md", originalPath: "C:/claude/alpha",
      selectable: true, rootKind: "claude", managed: false, enabled: true }] };
  const ui = createHarness();
  ui.server.skills = [codex, claude];
  ui.render(); await tick(); ui.render();

  const items = ui.group("repo:owner/repo").props.group.items as FixtureSkill[];
  assert.equal(items.length, 1);
  assert.deepEqual(items[0].displayInstances?.map((item: any) => item.repoPath),
    [".agents/skills/alpha", ".codex/skills/alpha"]);
  const row = ui.rowElements("repo:owner/repo", "", "alpha", codex);
  assert.equal(row.some((node) => node.type === "CxBadge" && node.children.includes("同名冲突")), false);
  assert.equal(row.find((node) => node.type === "AgentToggle" && node.props.agent === "codex")?.props.disabled, false);
  assert.equal(row.find((node) => node.type === "AgentToggle" && node.props.agent === "claude")?.props.hint, "请按安装位置管理");
  row.find((node) => node.type === "CxRow")!.props.onClick(); ui.render();
  const detail = ui.find((node) => node.type === "SkillDetailDrawer");
  assert.equal(detail.props.skill.conflict, undefined);
  detail.props.onUpdate(claude.repoKey, claude.originalDir); ui.render();
  const preview = ui.find((node) => node.type === "SkillInPlaceUpdateDrawer");
  assert.equal(preview.props.repoKey, claude.repoKey);
  assert.equal(preview.props.localPath, claude.originalDir);
  ui.unmount();
});

test("conflicting same-name locations remain separate and cannot perform id-based writes", async () => {
  const ui = createHarness(JSON.stringify({ names: ["Manual"] }));
  const first: FixtureSkill = { ...skill("same", ""), instanceKey: "shared:C:/agents/same", conflict: "内容不同",
    locations: [{ manifestPath: "C:/agents/same/SKILL.md", rootKind: "shared", managed: false, enabled: true }],
    agents: ["codex"], updateAvailable: true };
  const second: FixtureSkill = { ...skill("same", ""), instanceKey: "same:C:/codex/same", conflict: "内容不同",
    locations: [{ manifestPath: "C:/codex/same/SKILL.md", rootKind: "codex", managed: true, enabled: true }],
    agents: ["codex"], updateAvailable: true };
  ui.server.skills = [first, second];
  ui.render(); await tick(); ui.render();
  const firstRow = ui.rowElements("user", "", "same", first);
  const secondRow = ui.rowElements("user", "", "same", second);
  assert.ok(firstRow.some((node) => node.props.title === "C:/agents/same/SKILL.md"));
  assert.ok(secondRow.some((node) => node.props.title === "C:/codex/same/SKILL.md"));
  for (const row of [firstRow, secondRow]) {
    assert.ok(row.find((node) => node.type === "AgentToggle" && node.props.agent === "codex")?.props.disabled);
    assert.equal(row.find((node) => node.type === "MenuItem" && node.children.includes("安装位置与来源"))?.props.disabled, false);
    assert.ok(row.some((node) => node.type === "MenuItem" && node.children.includes("卸载")));
    assert.equal(row.some((node) => node.type === "Button" && node.children.includes("更新")), false);
  }
  firstRow.find((node) => node.type === "MenuItem" && node.children.includes("Manual"))!.props.onClick();
  ui.render();
  assert.deepEqual(ui.group("custom:Manual").props.group.items.map((item: FixtureSkill) => item.instanceKey), [first.instanceKey]);
  assert.deepEqual(ui.group("user").props.group.items.map((item: FixtureSkill) => item.instanceKey), [second.instanceKey]);
  ui.groupSelect("user", "codex").props.onChange(false);
  await tick();
  assert.equal(ui.calls.includes("set_skill_enabled_for"), false);
  ui.unmount();
});

test("equal independent installs allow only the Codex path switch", async () => {
  const ui = createHarness();
  ui.server.skills = [{ ...skill("reverse-engineer-anything", ""), agents: ["codex", "claude"],
    conflict: "多个独立安装，当前内容一致", conflictKind: "equal-independent",
    locations: [
      { manifestPath: "C:/agents/rea/SKILL.md", rootKind: "shared", managed: false, enabled: true },
      { manifestPath: "C:/claude/rea/SKILL.md", rootKind: "claude", managed: false, enabled: true },
    ],
  }];
  ui.render(); await tick(); ui.render();
  const row = ui.rowElements("user", "", "reverse-engineer-anything");
  assert.ok(row.some((node) => node.type === "CxBadge" && node.children.includes("多个独立安装")));
  const toggles = row.filter((node) => node.type === "AgentToggle");
  const codex = toggles.find((node) => node.props.agent === "codex");
  assert.ok(codex);
  assert.equal(codex.props.disabled, false);
  assert.ok(toggles.find((node) => node.props.agent === "claude")?.props.disabled);
  await toggles.find((node) => node.props.agent === "grok")!.props.onToggle(); ui.render();
  assert.equal(ui.find((node) => node.type === "SkillVersionPicker").props.task.mode, "enable");
  ui.hooks.mutation = async (command, args) => {
    assert.equal(command, "set_skill_enabled_for");
    assert.deepEqual(JSON.parse(JSON.stringify(args)), { agent: "codex", id: "reverse-engineer-anything", enabled: false });
    return structuredClone(ui.server);
  };
  await codex.props.onToggle();
  assert.equal(ui.requests.filter((request) => request.command === "set_skill_enabled_for").length, 1);
  ui.unmount();
});

test("unknown native status disables only the Codex control and batch", async () => {
  const ui = createHarness();
  ui.server.skills = [{ ...skill("alpha", ""), agents: ["claude"],
    locations: [{ manifestPath: "C:/agents/alpha/SKILL.md", rootKind: "shared", managed: false,
      enabled: false, statusError: "无法确定名称规则的启用状态" }] }];
  ui.render(); await tick(); ui.render();
  const row = ui.rowElements("user", "", "alpha");
  assert.ok(row.some((node) => node.type === "CxBadge" && node.children.includes("Codex 状态未知")));
  const toggles = row.filter((node) => node.type === "AgentToggle");
  const codex = toggles.find((node) => node.props.agent === "codex")!;
  const claude = toggles.find((node) => node.props.agent === "claude")!;
  assert.equal(codex.props.disabled, true);
  assert.equal(codex.props.statusUnknown, true);
  assert.match(codex.props.hint, /无法确定名称规则的启用状态/);
  assert.equal(claude.props.disabled, false);
  ui.groupSelect("user", "codex").props.onChange(true);
  await tick();
  assert.equal(ui.requests.some((request) => request.command === "set_skill_enabled_for"), false);
  ui.unmount();
});

test("a grouped independent instance opens source matching for its exact path", async () => {
  const ui = createHarness();
  const original: FixtureSkill = { ...skill("impeccable", ""), instanceKey: "impeccable:C:/agents/impeccable",
    conflict: "内容不同", conflictKind: "independent", originalDir: "C:/agents/impeccable",
    locations: [{ manifestPath: "C:/agents/impeccable/SKILL.md", originalPath: "C:/agents/impeccable", selectable: true, rootKind: "shared", managed: false, enabled: true }],
    agents: ["codex"] };
  const other: FixtureSkill = { ...original, instanceKey: "impeccable:C:/claude/impeccable",
    originalDir: "C:/claude/impeccable", agents: ["claude"],
    locations: [{ manifestPath: "C:/claude/impeccable/SKILL.md", originalPath: "C:/claude/impeccable", selectable: true, rootKind: "claude", managed: false, enabled: true }] };
  ui.server.skills = [original, other];
  ui.render(); await tick(); ui.render();
  const menu = ui.rowElements("user", "", "impeccable", original)
    .find((node) => node.type === "MenuItem" && node.children.includes("安装位置与来源"));
  assert.ok(menu);
  assert.equal(menu.props.disabled, false);
  menu.props.onClick(); ui.render();
  const detail = ui.find((node) => node.type === "SkillDetailDrawer");
  assert.equal(detail.props.tab, "updates");
  assert.deepEqual(Array.from(detail.props.skill.locations, (location: { manifestPath: string }) => location.manifestPath),
    original.locations!.concat(other.locations!).map((location) => location.manifestPath));
  detail.props.onMatch(original.originalDir); ui.render();
  const drawer = ui.find((node) => node.type === "SkillSourceMatchDrawer");
  assert.equal(drawer.props.id, "impeccable");
  assert.equal(drawer.props.localPath, original.originalDir);
  ui.unmount();
});

test("the detail repository link opens matching for the physical location or managed skill", async () => {
  const cases = [
    { item: { ...skill("local-alpha", ""), managed: false, originalDir: "C:/agents/local-alpha",
      locations: [{ manifestPath: "C:/agents/local-alpha/SKILL.md", originalPath: "C:/agents/local-alpha",
        selectable: true, rootKind: "shared", managed: false, enabled: true }] },
    group: "user", label: "关联 GitHub 仓库", expectedPath: "C:/agents/local-alpha" },
    { item: { ...skill("managed-alpha", "owner/repo@main"), managedSourceDir: "C:/managed/managed-alpha", updateOwner: "manager",
      locations: [{ manifestPath: "C:/codex/managed-alpha/SKILL.md", rootKind: "codex", managed: true, enabled: true }] },
    group: "repo:owner/repo", label: "修改 GitHub 仓库关联", expectedPath: "C:/managed/managed-alpha" },
  ];
  for (const { item, group, label, expectedPath } of cases) {
    const ui = createHarness();
    ui.server.skills = [item];
    ui.render(); await tick(); ui.render();
    ui.rowElements(group, item.repoKey, item.id).find((node) => node.type === "CxRow")!.props.onClick(); ui.render();
    const detail = ui.find((node) => node.type === "SkillDetailDrawer");
    assert.equal(detail.props.tab, "versions");
    const versions = await drawerFixture().detail(detail.props);
    versions.find(node => node.type === "button" && node.children.includes("来源与更新"))!.props.onClick(); ui.render();
    const nodes = await drawerFixture().detail(ui.find(node => node.type === "SkillDetailDrawer").props);
    const link = nodes.find(node => node.props["aria-label"] === label);
    assert.ok(link);
    assert.equal(link.props.disabled, false);
    link.props.onClick(); ui.render();
    const drawer = ui.find((node) => node.type === "SkillSourceMatchDrawer");
    assert.equal(drawer.props.id, item.id);
    assert.equal(drawer.props.localPath, expectedPath);
    drawer.props.onClose(); ui.render();
    assert.equal(ui.find(node => node.type === "SkillDetailDrawer").props.tab, "updates");
    ui.unmount();
  }
});

test("an equal independent install can select a physical location for matching", async () => {
  const ui = createHarness();
  ui.server.skills = [{ ...skill("alpha", ""), conflict: "多个独立安装", conflictKind: "equal-independent",
    locations: [
      { manifestPath: "C:/agents/alpha/SKILL.md", originalPath: "C:/agents/alpha", selectable: true, rootKind: "shared", managed: false, enabled: true },
      { manifestPath: "C:/claude/alpha/SKILL.md", originalPath: "C:/claude/alpha", selectable: true, rootKind: "claude", managed: false, enabled: true },
    ],
    agents: ["codex", "claude"] }];
  ui.render(); await tick(); ui.render();
  ui.rowElements("user", "", "alpha").find((node) => node.type === "CxRow")!.props.onClick();
  ui.render();
  ui.find((node) => node.type === "SkillDetailDrawer").props.onMatch("C:/claude/alpha");
  ui.render();
  const drawer = ui.find((node) => node.type === "SkillSourceMatchDrawer");
  assert.equal(drawer.props.id, "alpha");
  assert.equal(drawer.props.localPath, "C:/claude/alpha");
  ui.unmount();
});

test("a location-specific update opens the preview for that location and repository", async () => {
  const ui = createHarness();
  ui.server.skills = [{ ...skill("alpha", ""), conflict: "多个独立安装", conflictKind: "equal-independent",
    locations: [
      { manifestPath: "C:/agents/alpha/SKILL.md", originalPath: "C:/agents/alpha", selectable: true, rootKind: "shared", managed: false, enabled: true },
      { manifestPath: "C:/claude/alpha/SKILL.md", originalPath: "C:/claude/alpha", selectable: true, rootKind: "claude", managed: false, enabled: true },
    ],
    agents: ["codex", "claude"] }];
  ui.render(); await tick(); ui.render();
  ui.rowElements("user", "", "alpha").find((node) => node.type === "CxRow")!.props.onClick();
  ui.render();
  ui.find((node) => node.type === "SkillDetailDrawer").props.onUpdate("other/repo@main", "C:/claude/alpha");
  ui.render();
  const drawer = ui.find((node) => node.type === "SkillInPlaceUpdateDrawer");
  assert.equal(drawer.props.id, "alpha");
  assert.equal(drawer.props.repoKey, "other/repo@main");
  assert.equal(drawer.props.localPath, "C:/claude/alpha");
  ui.unmount();
});

test("different confirmed repositories keep split rows, groups and update targets independent", async () => {
  const first: FixtureSkill = { ...skill("alpha", "one/repo@main"), instanceKey: "alpha:C:/agents/alpha",
    originalDir: "C:/agents/alpha", conflict: "不同来源", conflictKind: "independent",
    locations: [{ manifestPath: "C:/agents/alpha/SKILL.md", originalPath: "C:/agents/alpha", selectable: true, rootKind: "shared", managed: false, enabled: true }] };
  const second: FixtureSkill = { ...first, repoKey: "two/repo@main", instanceKey: "alpha:C:/claude/alpha",
    originalDir: "C:/claude/alpha",
    locations: [{ manifestPath: "C:/claude/alpha/SKILL.md", originalPath: "C:/claude/alpha", selectable: true, rootKind: "claude", managed: false, enabled: true }] };
  const ui = createHarness(JSON.stringify({ names: ["Manual"], assignmentsByIdentity: {
    [skillIdentityKey(first)]: "custom:Manual",
  } }));
  ui.server.skills = [first, second];
  ui.render(); await tick(); ui.render();
  for (const [item, group] of [[first, "custom:Manual"], [second, "repo:two/repo"]] as const) {
    const row = ui.rowElements(group, item.repoKey, item.id, item);
    assert.ok(row.some((node) => node.type === "small" && node.children.includes(item.repoKey.split("@")[0])));
    row.find((node) => node.type === "CxRow")!.props.onClick(); ui.render();
    const detail = ui.find((node) => node.type === "SkillDetailDrawer");
    assert.equal(detail.props.skill.repoKey, item.repoKey);
    assert.equal(detail.props.skill.originalDir, item.originalDir);
    assert.deepEqual(Array.from(detail.props.skill.locations, (location: any) => location.manifestPath),
      [first.locations![0].manifestPath, second.locations![0].manifestPath]);
    detail.props.onUpdate(item.repoKey, item.originalDir); ui.render();
    const preview = ui.find((node) => node.type === "SkillInPlaceUpdateDrawer");
    assert.equal(preview.props.repoKey, item.repoKey);
    assert.equal(preview.props.localPath, item.originalDir);
    preview.props.onClose(); ui.render();
  }
  assert.deepEqual(ui.group("custom:Manual").props.group.items.map((item: FixtureSkill) => item.instanceKey), [first.instanceKey]);
  assert.deepEqual(ui.group("repo:two/repo").props.group.items.map((item: FixtureSkill) => item.instanceKey), [second.instanceKey]);
  ui.unmount();
});

test("different confirmed repositories stay separate even in the same custom group", async () => {
  const first: FixtureSkill = { ...skill("alpha", "one/repo@main"), instanceKey: "alpha:C:/agents/alpha",
    conflict: "不同来源", conflictKind: "independent", agents: ["codex"],
    locations: [{ manifestPath: "C:/agents/alpha/SKILL.md", rootKind: "shared", managed: false, enabled: true }] };
  const second: FixtureSkill = { ...first, repoKey: "two/repo@main", instanceKey: "alpha:C:/claude/alpha", agents: ["claude"],
    locations: [{ manifestPath: "C:/claude/alpha/SKILL.md", rootKind: "claude", managed: false, enabled: true }] };
  const ui = createHarness(JSON.stringify({ names: ["Manual"], assignmentsByIdentity: {
    [skillIdentityKey(first)]: "custom:Manual", [skillIdentityKey(second)]: "custom:Manual",
  } }));
  ui.server.skills = [first, second];
  ui.render(); await tick(); ui.render();
  assert.deepEqual(ui.group("custom:Manual").props.group.items.map((item: FixtureSkill) => item.repoKey),
    ["one/repo@main", "two/repo@main"]);
  ui.unmount();
});

test("a modified managed copy allows only its listed agent to be disabled and backed up", async () => {
  const ui = createHarness();
  const original: FixtureSkill = { ...skill("same", ""), instanceKey: "same:C:/shared/same",
    conflict: "内容不同", conflictKind: "managed-modified", safeDisableAgents: [],
    locations: [{ manifestPath: "C:/shared/same/SKILL.md", rootKind: "shared", managed: false, enabled: true }],
    agents: ["codex"] };
  const copy: FixtureSkill = { ...skill("same", ""), instanceKey: "same:C:/claude/same",
    conflict: "内容不同", conflictKind: "managed-modified", safeDisableAgents: ["claude"],
    locations: [{ manifestPath: "C:/claude/same/SKILL.md", rootKind: "claude", managed: true, enabled: true }],
    agents: ["claude"] };
  ui.server.skills = [original, copy];
  ui.render(); await tick(); ui.render();
  const row = ui.rowElements("user", "", "same", original);
  assert.equal(ui.group("user").props.group.items.length, 1);
  const toggles = row.filter((node) => node.type === "AgentToggle");
  const claude = toggles.find((node) => node.props.agent === "claude");
  assert.ok(claude);
  assert.equal(claude.props.disabled, false);
  assert.equal(claude.props.hint, "停用并备份已修改的受控副本");
  assert.equal(toggles.find((node) => node.props.agent === "codex")?.props.disabled, false);
  assert.equal(toggles.find((node) => node.props.agent === "grok")?.props.disabled, false);

  ui.hooks.confirm = async () => false;
  await claude.props.onToggle();
  assert.equal(ui.requests.some((request) => request.command === "set_skill_enabled_for"), false);
  ui.hooks.confirm = async () => true;
  ui.hooks.mutation = async (command, args) => {
    assert.equal(command, "set_skill_enabled_for");
    assert.deepEqual(JSON.parse(JSON.stringify(args)), { agent: "claude", id: "same", enabled: false, expectedSkillsDir: "C:/claude/skills" });
    return { ...structuredClone(ui.server), skills: [original], message: "已停用并备份" };
  };
  await claude.props.onToggle();
  assert.equal(ui.requests.filter((request) => request.command === "set_skill_enabled_for").length, 1);
  assert.equal(ui.notices.at(-1)?.message, "已停用并备份");
  ui.unmount();
});

test("a modified Codex managed copy can be disabled and re-enabled without a backup prompt", async () => {
  const ui = createHarness();
  const original: FixtureSkill = { ...skill("same", ""), instanceKey: "same:C:/claude/same",
    conflict: "内容不同", conflictKind: "managed-modified", agents: ["claude"],
    locations: [{ manifestPath: "C:/claude/same/SKILL.md", rootKind: "claude", managed: false, enabled: true }] };
  const copy: FixtureSkill = { ...skill("same", ""), instanceKey: "same:C:/codex/same",
    conflict: "内容不同", conflictKind: "managed-modified", agents: ["codex"], enabled: true,
    safeDisableAgents: ["codex"], safeToggleAgents: ["codex"],
    locations: [{ manifestPath: "C:/codex/same/SKILL.md", rootKind: "codex", managed: true, enabled: true }] };
  ui.server.skills = [original, copy];
  ui.render(); await tick(); ui.render();
  let confirmations = 0;
  ui.hooks.confirm = async () => { confirmations++; return true; };
  ui.hooks.mutation = async (command, args) => {
    assert.equal(command, "set_skill_enabled_for");
    copy.agents = args.enabled ? ["codex"] : [];
    copy.enabled = Boolean(args.enabled);
    copy.safeDisableAgents = args.enabled ? ["codex"] : [];
    copy.locations![0].enabled = Boolean(args.enabled);
    return structuredClone(ui.server);
  };
  for (const enabled of [true, false]) {
    const toggle = ui.rowElements("user", "", "same", original)
      .find((node) => node.type === "AgentToggle" && node.props.agent === "codex")!;
    assert.equal(toggle.props.enabled, enabled);
    assert.equal(toggle.props.disabled, false);
    assert.equal(toggle.props.hint, "只修改 Codex 的技能启用状态");
    await toggle.props.onToggle(); ui.render();
  }
  assert.deepEqual(ui.requests.filter((request) => request.command === "set_skill_enabled_for").map((request) =>
    JSON.parse(JSON.stringify(request.args))), [
    { agent: "codex", id: "same", enabled: false, expectedSkillsDir: "C:/codex/skills" },
    { agent: "codex", id: "same", enabled: true, expectedSkillsDir: "C:/codex/skills" },
  ]);
  assert.equal(confirmations, 0);
  assert.deepEqual(original.agents, ["claude"]);
  ui.unmount();
});

test("a saved assignment follows its physical skill through conflict and resolution", async () => {
  const original = { ...skill("same", "owner/repo@main"), instanceKey: "same:C:/agents/same" };
  const ui = createHarness(JSON.stringify({ names: ["Manual"], assignmentsByIdentity: {
    [skillIdentityKey(skill("same", "owner/repo@main"))]: "custom:Manual",
  } }));
  ui.server.skills = [original];
  ui.render(); await tick(); ui.render(); ui.render();
  assert.equal(ui.savedState().assignmentsByIdentity[skillIdentityKey(original)], "custom:Manual");
  assert.deepEqual(ui.group("custom:Manual").props.group.items.map((item: FixtureSkill) => item.instanceKey), [original.instanceKey]);

  const conflicted = { ...original, repoKey: "", conflict: "内容不同" };
  const other = { ...conflicted, instanceKey: "same:C:/codex/same" };
  ui.server.skills = [conflicted, other];
  ui.find((node) => isRefresh(node)).props.onClick();
  await tick(); ui.render(); ui.render();
  assert.deepEqual(ui.group("custom:Manual").props.group.items.map((item: FixtureSkill) => item.instanceKey), [original.instanceKey]);
  assert.deepEqual(ui.group("user").props.group.items.map((item: FixtureSkill) => item.instanceKey), [other.instanceKey]);
  ui.rowElements("user", "", "same", other).find((node) => node.type === "MenuItem" && node.children.includes("Manual"))!.props.onClick();
  ui.render();

  ui.server.skills = [{ ...skill("same", "owner/repo@main"), instanceKey: other.instanceKey }];
  ui.find((node) => isRefresh(node)).props.onClick();
  await tick(); ui.render(); ui.render();
  assert.deepEqual(ui.group("custom:Manual").props.group.items.map((item: FixtureSkill) => item.instanceKey), [other.instanceKey]);
  ui.unmount();
});

test("backups remain accessible without a skill and while its instances conflict", async () => {
  const ui = createHarness();
  const backup: FixtureBackup = { id: "backup", skillId: "same", name: "same", backedUpAt: "1",
    purpose: "duplicate", backupPath: "C:/backups/same", restorePath: "C:/codex/same" };
  ui.server.skills = [];
  ui.server.codexSkillsDir = "C:/codex";
  ui.server.agentSkillsDirs = { claude: "C:/claude" };
  ui.server.backups = [backup];
  ui.render(); await tick(); ui.render();
  ui.find((node) => node.type === "MenuItem" && node.children.includes("查看 Skill 备份")).props.onClick();
  ui.render();
  const drawer = ui.find((node) => node.type === "SkillBackupsDrawer");
  assert.equal(drawer.props.backups[0].restorePath, backup.restorePath);
  assert.equal(drawer.props.backups[0].backupPath, backup.backupPath);
  drawer.props.onRestoreTo({ ...backup, version: "1.0" }); ui.render();
  const picker = ui.find(node => node.type === "SkillVersionPicker");
  assert.deepEqual(structuredClone(picker.props.task), { mode: "restore", id: "same", backup: "backup", version: "1.0", date: "1" });
  assert.deepEqual(structuredClone(picker.props.roots), { codex: "C:/codex", claude: "C:/claude" });
  picker.props.onClose(); ui.render();
  ui.hooks.mutation = async (command, args) => {
    assert.equal(command, "restore_skill_backup");
    assert.equal(args.backupId, backup.id);
    return { ...structuredClone(ui.server), status: "failed", message: "原位置已有内容，未覆盖" };
  };
  drawer.props.onRestore(backup);
  await tick(); await tick(); ui.render();
  assert.equal(ui.notices.at(-1)?.status, "failed");
  assert.equal(ui.notices.at(-1)?.message, "原位置已有内容，未覆盖");
  ui.hooks.confirm = async () => false;
  drawer.props.onDelete(backup);
  await tick();
  assert.equal(ui.calls.includes("delete_skill_backup"), false);
  let confirmation = "";
  ui.hooks.confirm = async (message) => { confirmation = message; return true; };
  backup.deleteWarning = "删除后，此更新备份组将无法整体恢复；其他备份文件会保留";
  ui.hooks.mutation = async (command, args) => {
    assert.equal(command, "delete_skill_backup");
    assert.equal(args.backupId, backup.id);
    return { ...structuredClone(ui.server), message: "备份已删除" };
  };
  drawer.props.onDelete(backup);
  await tick(); await tick(); ui.render();
  assert.ok(confirmation.includes(backup.backupPath!));
  assert.ok(confirmation.includes(backup.deleteWarning));
  assert.ok(ui.calls.includes("delete_skill_backup"));
  drawer.props.onClose(); ui.render();

  const conflict = { ...skill("same", ""), instanceKey: "same:C:/agents/same", conflict: "内容不同" };
  ui.server.skills = [conflict, { ...conflict, instanceKey: "same:C:/codex/same" }];
  ui.find((node) => isRefresh(node)).props.onClick();
  await tick(); ui.render();
  ui.rowElements("user", "", "same", conflict).find((node) => node.type === "CxRow")!.props.onClick();
  ui.render();
  assert.equal(ui.find((node) => node.type === "SkillDetailDrawer").props.backups[0].id, backup.id);
  ui.unmount();
});

test("queued updates survive remount and invalidate an older list response", async () => {
  const ui = createHarness();
  ui.server.skills = ["alpha", "beta", "gamma"].map((id) => skill(id, "a/repo@main"));
  ui.server.skills.forEach((item) => { item.updateAvailable = true; });
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  let finishAlpha!: () => void;
  let finishBeta!: () => void;
  ui.hooks.mutation = async (_command, args) => {
    if (args.id === "alpha") await new Promise<void>((resolve) => { finishAlpha = resolve; });
    if (args.id === "beta") await new Promise<void>((resolve) => { finishBeta = resolve; });
    const item = ui.server.skills.find((entry) => entry.id === args.id)!;
    item.updateAvailable = false;
    return structuredClone(ui.server);
  };
  const button = (page: typeof ui, id: string, label: string) => {
    const found = page.rowElements("repo:a/repo", "a/repo@main", id).find((node) => node.type === "Button" && node.children.includes(label));
    assert.ok(found, `${id} should display ${label}`);
    return found;
  };
  button(ui, "alpha", "更新").props.onClick();
  button(ui, "beta", "更新").props.onClick();
  button(ui, "gamma", "更新").props.onClick();
  await tick(); ui.render();
  assert.deepEqual(ui.registry.getUpdates().map(({ id, state }) => [id, state]), [
    ["alpha", "running"], ["beta", "running"], ["gamma", "queued"],
  ]);
  assert.equal(button(ui, "alpha", "更新中").props.disabled, true);
  assert.equal(button(ui, "beta", "更新中").props.disabled, true);
  assert.equal(button(ui, "gamma", "排队中").props.disabled, true);
  ui.unmount();

  const reopened = createHarness("{}", { server: ui.server, registry: ui.registry, cache: ui.cache });
  reopened.render(); await tick(); reopened.render(); reopened.selectTab("已安装");
  assert.equal(button(reopened, "alpha", "更新中").props.disabled, true);
  assert.equal(button(reopened, "beta", "更新中").props.disabled, true);
  assert.equal(button(reopened, "gamma", "排队中").props.disabled, true);

  const stale = structuredClone(ui.server);
  let oldList!: (value: FixtureServer) => void;
  reopened.selectTab("发现");
  reopened.hooks.list = (command) => command === "refresh_skill_catalog" ? new Promise((resolve) => { oldList = resolve; }) : Promise.resolve(structuredClone(ui.server));
  reopened.find((node) => isRefresh(node)).props.onClick();
  await tick();
  assert.equal(typeof oldList, "function");
  reopened.selectTab("已安装");
  reopened.hooks.list = undefined;

  finishBeta();
  for (let i = 0; i < 20 && ui.registry.getUpdates().length !== 1; i++) await tick();
  assert.deepEqual(ui.registry.getUpdates().map(({ id, state }) => [id, state]), [["alpha", "running"]]);
  assert.deepEqual(ui.requests.filter((entry) => entry.command === "update_skill").map((entry) => entry.args.id), ["alpha", "beta", "gamma"]);
  reopened.render();
  assert.equal(button(reopened, "alpha", "更新中").props.disabled, true);
  assert.deepEqual(reopened.group("repo:a/repo").props.group.items.map((item: FixtureSkill) => [item.id, item.updateAvailable]),
    [["alpha", true], ["beta", false], ["gamma", false]]);

  finishAlpha();
  for (let i = 0; i < 20 && ui.registry.getUpdates().length; i++) await tick();
  assert.equal(ui.registry.getUpdates().length, 0);
  oldList(stale);
  await tick(); await tick(); reopened.render(); reopened.selectTab("已安装");
  assert.deepEqual(reopened.group("repo:a/repo").props.group.items.map((item: FixtureSkill) => [item.id, item.updateAvailable]),
    [["alpha", false], ["beta", false], ["gamma", false]]);
  for (const id of ["alpha", "beta", "gamma"]) {
    assert.equal(reopened.rowElements("repo:a/repo", "a/repo@main", id).some((node) => node.type === "Button" && node.children.includes("更新")), false);
  }
  reopened.unmount();
});

test("an Agent batch can finish while another Skill update is downloading", async () => {
  const ui = createHarness();
  ui.server.skills = [skill("alpha", "a/repo@main"), skill("beta", "b/repo@main")];
  ui.server.skills[0].updateAvailable = true;
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  let finish!: () => void;
  ui.hooks.mutation = async (command, args) => {
    const item = ui.server.skills.find((entry) => entry.id === args.id)!;
    if (command === "update_skill") {
      await new Promise<void>((resolve) => { finish = resolve; });
      item.updateAvailable = false;
    } else {
      assert.equal(command, "set_skill_enabled_for");
      item.agents = ["codex"];
      item.enabled = true;
    }
    return structuredClone(ui.server);
  };
  const update = ui.rowElements("repo:a/repo", "a/repo@main", "alpha")
    .find((node) => node.type === "Button" && node.children.includes("更新"));
  assert.ok(update);
  update.props.onClick();
  await tick(); ui.render();
  try {
    ui.groupSelect("repo:b/repo", "codex").props.onChange(true);
    for (let i = 0; i < 20 && ui.registry.getSnapshot().length; i++) await tick();
    assert.equal(ui.registry.getSnapshot().length, 0);
    assert.equal(ui.server.skills[1].enabled, true);
    assert.deepEqual(ui.requests.filter((entry) => entry.command === "set_skill_enabled_for").map((entry) => entry.args.id), ["beta"]);
    assert.deepEqual(ui.registry.getUpdates().map(({ id, state }) => [id, state]), [["alpha", "running"]]);
  } finally {
    finish();
    for (let i = 0; i < 20 && (ui.registry.getUpdates().length || ui.registry.getSnapshot().length); i++) await tick();
    ui.unmount();
  }
});

test("batch selection queues other writes and summarizes a large set of failures", async () => {
  const ui = createHarness();
  ui.server.skills = ["alpha", "beta", "gamma", "delta", "epsilon"].map((id) => skill(id, "a/repo@main"));
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  let release!: () => void;
  ui.hooks.mutation = async (command, args) => {
    if (command === "import_ccs_skills") return structuredClone(ui.server);
    assert.equal(command, "set_skill_enabled_for");
    if (args.id === "alpha") {
      await new Promise<void>((resolve) => { release = resolve; });
      const item = ui.server.skills.find((entry) => entry.id === "alpha")!;
      item.enabled = true;
      item.agents = ["codex"];
      return structuredClone(ui.server);
    }
    if (args.id === "gamma") throw new Error("gamma failed");
    return { ...structuredClone(ui.server), status: "error", message: `${args.id} failed ${"x".repeat(300)}` };
  };
  ui.groupSelect("repo:a/repo", "codex").props.onChange(true);
  await tick(); ui.render();
  assert.equal(ui.groupSelect("repo:a/repo", "codex").props.busy, true);
  assert.equal(ui.groupSelect("repo:a/repo", "claude").props.busy, false);
  const importButton = ui.find((node) => node.type === "MenuItem" && node.children.includes("从 cc-switch 导入"));
  assert.notEqual(importButton.props.disabled, true);
  importButton.props.onClick();
  await tick();
  assert.equal(ui.requests.some((request) => request.command === "import_ccs_skills"), false);
  release();
  for (let i = 0; i < 20 && !ui.notices.some((notice) => notice.status === "failed"); i++) await tick();
  const mutations = ui.requests.filter((request) => request.command === "set_skill_enabled_for" || request.command === "import_ccs_skills");
  assert.equal(mutations[0].args.id, "alpha");
  assert.equal(mutations[1].command, "import_ccs_skills");
  assert.deepEqual(mutations.filter((request) => request.command === "set_skill_enabled_for").map((request) => request.args.id),
    ["alpha", "beta", "gamma", "delta", "epsilon"]);
  const failure = ui.notices.find((notice) => notice.status === "failed");
  assert.ok(failure);
  assert.match(failure.message, /已批量启用 1 个 Skill；4 个 Skill 失败/);
  assert.match(failure.message, /beta.*gamma.*delta/);
  assert.doesNotMatch(failure.message, /epsilon/);
  assert.ok(failure.message.length < 800);
});

test("filtered batch survives page remount and changes only visible Skills", async () => {
  const ui = createHarness();
  ui.server.skills = [skill("alpha", "a/repo@main"), skill("beta", "a/repo@main")];
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  ui.search("alpha");
  let release!: () => void;
  ui.hooks.mutation = async (command, args) => {
    assert.equal(command, "set_skill_enabled_for");
    assert.equal(args.id, "alpha");
    await new Promise<void>((resolve) => { release = resolve; });
    ui.server.skills[0].enabled = true;
    ui.server.skills[0].agents = ["codex"];
    return structuredClone(ui.server);
  };
  ui.groupSelect("repo:a/repo", "codex").props.onChange(true);
  await tick();
  ui.unmount();
  const reopened = createHarness(ui.storage.get("codex-plus-plus.skill-groups.v1"), { server: ui.server, registry: ui.registry, cache: ui.cache });
  reopened.render(); await tick(); reopened.render(); reopened.selectTab("已安装");
  assert.equal(reopened.groupSelect("repo:a/repo", "codex").props.busy, true);
  assert.equal(reopened.groupSelect("repo:a/repo", "claude").props.busy, false);
  release();
  for (let i = 0; i < 20 && ui.registry.getSnapshot().length; i++) await tick();
  await tick(); reopened.render();
  assert.equal(reopened.groupSelect("repo:a/repo", "codex").props.busy, false);
  const alpha = reopened.rowElements("repo:a/repo", "a/repo@main", "alpha").find((node) => node.type === "AgentToggle" && node.props.agent === "codex");
  const beta = reopened.rowElements("repo:a/repo", "a/repo@main", "beta").find((node) => node.type === "AgentToggle" && node.props.agent === "codex");
  assert.equal(alpha?.props.enabled, true);
  assert.equal(beta?.props.enabled, false);
  assert.deepEqual(ui.requests.filter((request) => request.command === "set_skill_enabled_for").map((request) => request.args.id), ["alpha"]);
  reopened.unmount();
});

test("shared IDs support independent choices while retaining legacy assignments and bundled protection", async () => {
  const ui = createHarness(JSON.stringify({ names: ["Manual", "Other"], assignments: { shared: "Manual" }, future: "keep" }));
  ui.server.skills = [skill("shared", "", true), skill("shared", "a/repo@main"), skill("shared", "z/repo@main"),
    skill("local-import", "local"), skill("cc-import", "cc-switch")];
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  assert.deepEqual(ui.group("builtin").props.group.items.map((item: FixtureSkill) => item.repoKey), [""]);
  assert.deepEqual(ui.group("custom:Manual").props.group.items.map((item: FixtureSkill) => item.repoKey).sort(), ["a/repo@main", "z/repo@main"]);
  assert.deepEqual(ui.group("user").props.group.items.map((item: FixtureSkill) => item.repoKey), ["local", "cc-switch"]);
  assert.ok(ui.rowElements("user", "local", "local-import").some((node) => node.type === "small" && node.children.includes("本地导入")));
  assert.ok(ui.rowElements("user", "cc-switch", "cc-import").some((node) => node.type === "small" && node.children.includes("本地")));
  assert.equal(ui.rowElements("builtin", "", "shared").some((node) => node.props.className === "mg-menu-label"), false);
  assert.ok(ui.rowElements("custom:Manual", "a/repo@main", "shared").some((node) => node.props.className === "mg-menu-label"));
  assert.deepEqual(ui.savedState().assignments, { shared: "Manual" });
  assert.equal(ui.savedState().future, "keep");

  const reset = ui.rowElements("custom:Manual", "a/repo@main", "shared").find((node) => node.type === "MenuItem" && node.children.includes("按来源"));
  assert.ok(reset); reset.props.onClick(); ui.render();
  assert.deepEqual(ui.savedState().assignments, { shared: "Manual" });
  assert.deepEqual(ui.savedState().assignmentsByIdentity, { [skillIdentityKey(skill("shared", "a/repo@main"))]: "" });
  assert.equal(ui.group("repo:a/repo").props.group.items.length, 1);
  assert.ok(!ui.order().includes("repo:z/repo"));
  assert.equal(ui.group("custom:Manual").props.group.items.length, 1);
  assert.equal(ui.group("builtin").props.group.items.length, 1);
  assert.equal(ui.rowElements("repo:a/repo", "a/repo@main", "shared").find((node) => node.type === "MenuItem" && node.children.includes("按来源"))?.props.checked, true);

  const assign = ui.rowElements("repo:a/repo", "a/repo@main", "shared").find((node) => node.type === "MenuItem" && node.children.includes("Other"));
  assert.ok(assign); assign.props.onClick(); ui.render();
  assert.deepEqual(ui.savedState().assignments, { shared: "Manual" });
  assert.deepEqual(ui.savedState().assignmentsByIdentity, { [skillIdentityKey(skill("shared", "a/repo@main"))]: "custom:Other" });
  assert.equal(ui.group("custom:Manual").props.group.items.length, 1);
  assert.equal(ui.group("custom:Other").props.group.items.length, 1);
  assert.equal(ui.group("builtin").props.group.items.length, 1);
  assert.ok(!ui.order().includes("repo:a/repo"));

  const restored = createHarness(ui.storage.get("codex-plus-plus.skill-groups.v1"));
  restored.server.skills = [...ui.server.skills].reverse();
  restored.render(); await tick(); restored.render(); restored.selectTab("已安装");
  assert.equal(restored.group("builtin").props.group.items.length, 1);
  assert.equal(restored.group("custom:Manual").props.group.items.length, 1);
  assert.equal(restored.group("custom:Other").props.group.items.length, 1);
  assert.deepEqual(restored.savedState().assignments, { shared: "Manual" });

  restored.prompts.push("Renamed");
  await restored.groupButton("custom:Other", "重命名").props.onClick(); restored.render();
  assert.equal(restored.savedState().assignmentsByIdentity[skillIdentityKey(skill("shared", "a/repo@main"))], "custom:Renamed");
  assert.equal(restored.group("custom:Renamed").props.group.items.length, 1);
  assert.equal(restored.group("custom:Manual").props.group.items.length, 1);
  await restored.groupButton("custom:Renamed", "删除分组").props.onClick(); restored.render();
  assert.equal(restored.savedState().assignmentsByIdentity[skillIdentityKey(skill("shared", "a/repo@main"))], "");
  assert.equal(restored.group("repo:a/repo").props.group.items.length, 1);
  assert.equal(restored.group("custom:Manual").props.group.items.length, 1);
  assert.deepEqual(restored.savedState().assignments, { shared: "Manual" });

  const afterDelete = createHarness(restored.storage.get("codex-plus-plus.skill-groups.v1"));
  afterDelete.server.skills = [...restored.server.skills];
  afterDelete.render(); await tick(); afterDelete.render(); afterDelete.selectTab("已安装");
  assert.equal(afterDelete.group("repo:a/repo").props.group.items.length, 1);
  assert.equal(afterDelete.group("custom:Manual").props.group.items.length, 1);
  afterDelete.prompts.push("Legacy renamed");
  await afterDelete.groupButton("custom:Manual", "重命名").props.onClick(); afterDelete.render();
  assert.deepEqual(afterDelete.savedState().assignments, { shared: "Legacy renamed" });
  assert.equal(afterDelete.group("repo:a/repo").props.group.items.length, 1);
  assert.equal(afterDelete.group("custom:Legacy renamed").props.group.items.length, 1);
  await afterDelete.groupButton("custom:Legacy renamed", "删除分组").props.onClick(); afterDelete.render();
  assert.deepEqual(afterDelete.savedState().assignments, {});
  assert.equal(afterDelete.group("repo:a/repo").props.group.items.length, 1);
  assert.equal(afterDelete.group("repo:z/repo").props.group.items.length, 1);
});

test("repository groups hide after their items move, while their sort order is retained", async () => {
  const ui = createHarness(JSON.stringify({ names: ["Manual"], assignments: {} }));
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  const move = ui.rowElements("repo:a/repo", "a/repo@main", "alpha").find((node) => node.type === "MenuItem" && node.children.includes("Manual"));
  assert.ok(move); move.props.onClick(); ui.render();
  assert.ok(!ui.order().includes("repo:a/repo"));
  assert.equal(ui.group("custom:Manual").props.group.items.length, 1);
  ui.sort().props.onClick(); ui.render();
  assert.ok(ui.savedState().order.includes("repo:a/repo"));
  ui.search("alpha");
  assert.deepEqual(ui.order(), ["custom:Manual"]);
  ui.search("");
  const restored = createHarness(ui.storage.get("codex-plus-plus.skill-groups.v1"));
  restored.render(); await tick(); restored.render(); restored.selectTab("已安装");
  assert.ok(!restored.order().includes("repo:a/repo"));
  assert.equal(restored.group("custom:Manual").props.group.items.length, 1);
  assert.ok(restored.savedState().order.includes("repo:a/repo"));
  restored.selectTab("发现");
  assert.deepEqual(restored.order(), []);
});

test("discovery lists the saved enabled catalog independently of local installs and their assigned groups", async () => {
  const ui = createHarness(JSON.stringify({ names: ["Manual"], assignments: { shared: "Manual" } }));
  const repo = { owner: "owner", name: "tools", branch: "main", subdir: "tools", enabled: true };
  ui.server.repos = [repo, { ...repo, branch: "dev", enabled: false }, { ...repo, name: "disabled", enabled: false }];
  const key = skillRepoKey(repo);
  const shared = { ...skill("shared", key), repoPath: "tools/first", name: "Local edits" };
  ui.server.skills = [shared, skill("builtin", "", true), skill("local", "local"), skill("removed", key), skill("other", "unsaved/repo@main")];
  const catalog = [
    { ...shared, name: "Upstream title", description: "Upstream description" },
    { ...skill("new", key), repoPath: "tools/second" },
    { ...skill("disabled", "owner/tools@dev:tools"), repoPath: "tools/third" },
    { ...skill("ignored", "owner/disabled@main:tools"), repoPath: "tools/fourth" },
    { ...skill("unsaved", "owner/tools@main:other"), repoPath: "other/fifth" },
  ];
  ui.hooks.list = async command => command === "refresh_skill_catalog" ? { ...ui.server, catalog } : ui.server;
  ui.render(); await tick(); ui.render();
  assert.equal(ui.group("custom:Manual").props.group.items[0].name, "Local edits");
  ui.selectTab("发现");
  assert.deepEqual(ui.order(), ["repo:owner/tools"]);
  const items = ui.group("repo:owner/tools").props.group.items;
  assert.deepEqual(items.map((item: FixtureSkill) => [item.name, item.installed]), [["Upstream title", true], ["new", false]]);
  const filters = ui.find(node => node.type === "CxFilters");
  assert.equal(filters.props.items.find((tab: { id: string }) => tab.id === "discover").count, 2);
  assert.equal(filters.props.trailing.children.some((node: Element) => node?.props?.["aria-label"] === "新建分组"), false);
  ui.search("Local edits"); assert.deepEqual(ui.order(), []);
  ui.search("tools/second"); assert.equal(ui.group("repo:owner/tools").props.group.items[0].id, "new");
  ui.search(""); ui.selectTab("已安装");
  assert.equal(ui.group("custom:Manual").props.group.items[0].name, "Local edits");
  assert.equal(ui.group("repo:owner/tools").props.group.items[0].id, "removed");
  ui.unmount();
});

test("configured empty repositories hide in installed view but remain sortable in discovery", async () => {
  const ui = createHarness(JSON.stringify({ names: ["Manual"], aliases: { "repo:a/empty": "First" } }));
  ui.server.skills = [skill("local-import", "local"), skill("cc-import", "cc-switch")];
  ui.server.repos = [
    { owner: "a", name: "empty", branch: "main", subdir: "", enabled: true },
    { owner: "a", name: "empty", branch: "dev", subdir: "skills", enabled: true },
    { owner: "z", name: "empty", branch: "main", subdir: "", enabled: true },
    { owner: "", name: "local", branch: "", subdir: "", enabled: true },
  ];
  // a/empty has no cache entry; z/empty has a cached empty scan.
  ui.server.repoCounts = { "z/empty@main": 0 };
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  assert.ok(!ui.order().includes("repo:a/empty"));
  assert.ok(!ui.order().includes("repo:z/empty"));
  assert.equal(ui.group("custom:Manual").props.group.items.length, 0);
  assert.deepEqual(ui.group("user").props.group.items.map((item: FixtureSkill) => item.repoKey), ["local", "cc-switch"]);
  assert.ok(!ui.order().includes("repo:local") && !ui.order().includes("repo:cc-switch"));

  ui.search("local-import");
  assert.deepEqual(ui.order(), ["user"]);
  ui.sort().props.onClick(); ui.render();
  assert.deepEqual(ui.savedState().order, ["repo:a/empty", "custom:Manual", "repo:z/empty"]);
  ui.search("");
  ui.selectTab("发现");
  assert.equal(ui.order().filter((key: string) => key === "repo:a/empty").length, 1);
  assert.equal(ui.group("repo:a/empty").props.group.label, "First");
  assert.equal(ui.group("repo:a/empty").props.group.items.length, 0);
  assert.equal(ui.group("repo:z/empty").props.group.items.length, 0);
  ui.drag("repo:z/empty", "repo:a/empty");
  assert.deepEqual(ui.order(), ["repo:z/empty", "repo:a/empty"]);
  assert.equal(ui.savedState().sortDirection, null);

  const restored = createHarness(ui.storage.get("codex-plus-plus.skill-groups.v1"));
  restored.server.skills = ui.server.skills;
  restored.server.repos = ui.server.repos;
  restored.server.repoCounts = ui.server.repoCounts;
  restored.render(); await tick(); restored.render(); restored.selectTab("已安装");
  assert.deepEqual(restored.order(), ["builtin", "user", "custom:Manual"]);
  restored.selectTab("发现");
  assert.deepEqual(restored.order(), ui.order());
  assert.equal(restored.group("repo:a/empty").props.group.items.length, 0);
  assert.equal(restored.group("repo:z/empty").props.group.items.length, 0);
  restored.server.repos = restored.server.repos.filter((repo) => repo.owner !== "z");
  restored.find((node) => isRefresh(node)).props.onClick();
  await tick(); restored.render();
  assert.ok(!restored.order().includes("repo:z/empty"));
  assert.ok(restored.order().includes("repo:a/empty"));
});

test("an empty inventory hides configured repositories only in installed view", async () => {
  const ui = createHarness();
  ui.server.skills = [];
  ui.server.repos = [{ owner: "empty", name: "repo", branch: "main", subdir: "", enabled: true }];
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  assert.deepEqual(ui.order(), ["builtin", "user"]);
  ui.selectTab("发现");
  assert.equal(ui.group("repo:empty/repo").props.group.items.length, 0);
  ui.search("empty");
  assert.deepEqual(ui.order(), []);
});

test("repository matching in the page menu preserves successful custom assignments", async () => {
  const original = skill("first", "local");
  const failed = skill("second", "local");
  const ui = createHarness(JSON.stringify({ names: ["Manual"], assignmentsByIdentity: {
    [skillIdentityKey(original)]: "custom:Manual", [skillIdentityKey(failed)]: "",
  } }));
  ui.server.skills = [original, failed];
  ui.render(); await tick(); ui.render();
  const trailing = ui.find((node) => node.type === "CxFilters").props.trailing;
  assert.ok(trailing.children.some((node: Element) => node?.props?.["aria-label"] === "新建分组"));
  ui.find(isMatchRepo).props.onClick(); ui.render();
  const drawer = ui.find((node) => node.type === "SkillSourceMatchDrawer");
  assert.deepEqual(Array.from(drawer.props.localSkillIds), ["first", "second"]);
  ui.hooks.mutation = async (command) => {
    assert.equal(command, "apply_skill_repository_matches");
    ui.server.skills = [{ ...original, repoKey: "owner/repo@main" }, failed];
    return { ...structuredClone(ui.server), status: "failed", message: "one failed", applied: [
      { localId: "first", fromRepoKey: "local", toRepoKey: "owner/repo@main" },
    ] };
  };
  await drawer.props.onApply([]);
  ui.render();
  assert.deepEqual(ui.savedState().assignmentsByIdentity, {
    [skillIdentityKey(skill("first", "owner/repo@main"))]: "custom:Manual",
    [skillIdentityKey(failed)]: "",
  });
  assert.equal(ui.notices.at(-1)?.status, "failed");
  ui.unmount();
});

test("different Agent instances in one repository display as one row", async () => {
  const ui = createHarness();
  ui.server.skills = [
    { ...skill("alpha", "owner/repo@main"), agents: ["codex"],
      locations: [{ manifestPath: "C:/agents/alpha/SKILL.md", rootKind: "shared", managed: false, enabled: true }] },
    { ...skill("alpha", "owner/repo@main"), agents: ["claude"],
      locations: [{ manifestPath: "C:/claude/alpha/SKILL.md", rootKind: "claude", managed: false, enabled: true }] },
  ];
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  const items = ui.group("repo:owner/repo").props.group.items;
  assert.equal(items.length, 1);
  assert.equal(items[0].locations.length, 2);
  assert.equal(items[0].displayInstances.length, 2);
  ui.unmount();
});

test("new assignments for duplicate IDs without legacy settings affect only one repository", async () => {
  const ui = createHarness(JSON.stringify({ names: ["Manual"], assignments: {} }));
  ui.server.skills = [skill("same", "a/repo@main"), skill("same", "z/repo@main")];
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  const move = ui.rowElements("repo:a/repo", "a/repo@main", "same").find((node) => node.type === "MenuItem" && node.children.includes("Manual"));
  assert.ok(move); move.props.onClick(); ui.render();
  assert.equal(ui.group("repo:z/repo").props.group.items.length, 1);
  assert.equal(ui.group("custom:Manual").props.group.items.length, 1);
  assert.deepEqual(ui.savedState().assignments, {});
  const restored = createHarness(ui.storage.get("codex-plus-plus.skill-groups.v1"));
  restored.server.skills = [...ui.server.skills].reverse();
  restored.render(); await tick(); restored.render(); restored.selectTab("已安装");
  assert.equal(restored.group("repo:z/repo").props.group.items.length, 1);
  assert.equal(restored.group("custom:Manual").props.group.items.length, 1);
});

test("rows with ambiguous colon-joined identities remain distinct", async () => {
  const first = skill("x", "owner/repo@main:sub");
  const second = skill("sub:x", "owner/repo@main");
  assert.equal(`${first.repoKey}:${first.id}`, `${second.repoKey}:${second.id}`);
  assert.notEqual(skillIdentityKey(first), skillIdentityKey(second));
  const ui = createHarness(JSON.stringify({ names: ["Manual"], assignments: {} }));
  ui.server.skills = [first, second];
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  const move = ui.rowElements("repo:owner/repo", first.repoKey, first.id).find((node) => node.type === "MenuItem" && node.children.includes("Manual"));
  assert.ok(move); move.props.onClick(); ui.render();
  assert.deepEqual(ui.group("custom:Manual").props.group.items.map((item: FixtureSkill) => item.id), ["x"]);
  assert.deepEqual(ui.group("repo:owner/repo").props.group.items.map((item: FixtureSkill) => item.id), ["sub:x"]);
  assert.ok(ui.rowElements("repo:owner/repo", second.repoKey, second.id).length);
});

test("empty custom groups stay on the installed tab and survive reload", async () => {
  const ui = createHarness(JSON.stringify({ names: ["Empty"], assignments: {}, future: { keep: true } }));
  ui.render(); await tick(); ui.render();
  assert.ok(ui.order().includes("custom:Empty"));
  ui.prompts.push("New");
  await ui.find((node) => node.type === "button" && node.props["aria-label"] === "新建分组").props.onClick();
  ui.render();
  assert.ok(ui.order().includes("custom:New"));
  assert.deepEqual(ui.savedState().future, { keep: true });
  ui.selectTab("发现");
  assert.deepEqual(ui.order(), []);
  ui.selectTab("已安装");
  assert.ok(ui.order().includes("custom:Empty"));
  assert.equal(ui.group("builtin").props.disabled, true);
  assert.equal(ui.group("user").props.disabled, true);
  const restored = createHarness(ui.storage.get("codex-plus-plus.skill-groups.v1"));
  restored.render(); await tick(); restored.render();
  assert.ok(restored.order().includes("custom:New"));
  assert.deepEqual(ui.calls, ["list_installed_skills", "refresh_skill_catalog"]);
});

test("sort, reload and manual drag preserve the full order and pinned groups", async () => {
  const ui = createHarness(JSON.stringify({ names: ["middle"], assignments: {} }));
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  assert.equal(ui.sort().children[0].type, "ArrowDownUp");
  ui.sort().props.onClick(); ui.render();
  assert.deepEqual(ui.order(), ["builtin", "user", "repo:a/repo", "custom:middle", "repo:z/repo"]);
  assert.equal(ui.sort().children[0].type, "ArrowDownAZ");
  ui.sort().props.onClick(); ui.render();
  assert.deepEqual(ui.order(), ["builtin", "user", "repo:z/repo", "custom:middle", "repo:a/repo"]);
  assert.equal(ui.savedState().sortDirection, "desc");
  const restored = createHarness(ui.storage.get("codex-plus-plus.skill-groups.v1"));
  restored.render(); await tick(); restored.render(); restored.selectTab("已安装");
  assert.deepEqual(restored.order(), ui.order());
  assert.equal(restored.sort().children[0].type, "ArrowDownZA");
  restored.drag("repo:z/repo", "user");
  assert.equal(restored.savedState().sortDirection, "desc");
  restored.drag("repo:a/repo", "repo:z/repo");
  assert.deepEqual(restored.order(), ["builtin", "user", "repo:a/repo", "repo:z/repo", "custom:middle"]);
  assert.equal(restored.savedState().sortDirection, null);
  const dragged = createHarness(restored.storage.get("codex-plus-plus.skill-groups.v1"));
  dragged.render(); await tick(); dragged.render(); dragged.selectTab("已安装");
  assert.deepEqual(dragged.order(), restored.order());
  assert.equal(dragged.sort().children[0].type, "ArrowDownUp");
});

test("sorting a filtered list keeps hidden groups and filtered drag is disabled", async () => {
  const ui = createHarness(JSON.stringify({ names: ["middle"], assignments: {} }));
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  ui.search("alpha");
  assert.deepEqual(ui.order(), ["repo:a/repo"]);
  assert.equal(ui.group("repo:a/repo").props.disabled, true);
  ui.sort().props.onClick(); ui.render();
  assert.deepEqual(ui.savedState().order, ["repo:a/repo", "custom:middle", "repo:z/repo"]);
  ui.search("");
  assert.deepEqual(ui.order(), ["builtin", "user", "repo:a/repo", "custom:middle", "repo:z/repo"]);
});

test("an active name direction also sorts groups created after restoring it", async () => {
  const ui = createHarness(JSON.stringify({ names: ["middle"], assignments: {}, sortDirection: "desc" }));
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  ui.prompts.push("zzzz");
  await ui.find((node) => node.type === "button" && node.props["aria-label"] === "新建分组").props.onClick();
  ui.render();
  assert.deepEqual(ui.order().slice(0, 3), ["builtin", "user", "custom:zzzz"]);
  assert.equal(ui.savedState().sortDirection, "desc");
  const restored = createHarness(ui.storage.get("codex-plus-plus.skill-groups.v1"));
  restored.render(); await tick(); restored.render(); restored.selectTab("已安装");
  assert.deepEqual(restored.order(), ui.order());
});

test("renaming and deleting a custom group preserve or clear both assignment formats", async () => {
  const ui = createHarness(JSON.stringify({ names: ["Old"], assignments: { alpha: "Old", zeta: "custom:Old" }, order: ["custom:Old"] }));
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  ui.prompts.push("New");
  await ui.groupButton("custom:Old", "重命名").props.onClick(); ui.render();
  assert.deepEqual(ui.savedState().assignments, { alpha: "New", zeta: "New" });
  assert.deepEqual(ui.savedState().order, ["custom:New"]);
  await ui.groupButton("custom:New", "删除分组").props.onClick(); ui.render();
  assert.deepEqual(ui.savedState().assignments, {});
  assert.ok(ui.order().includes("repo:a/repo"));
  assert.ok(ui.order().includes("repo:z/repo"));
  assert.ok(!ui.order().includes("custom:New"));
});

test("renaming a group to a legacy prefix-like name preserves other legacy assignments", async () => {
  const ui = createHarness(JSON.stringify({ names: ["Old", "Foo"], assignments: { alpha: "Old", zeta: "custom:Foo" } }));
  ui.render(); await tick(); ui.render(); ui.selectTab("已安装");
  ui.prompts.push("custom:Foo");
  await ui.groupButton("custom:Old", "重命名").props.onClick(); ui.render();
  assert.deepEqual(ui.savedState().assignments, { alpha: "custom:Foo", zeta: "Foo" });
  assert.deepEqual(ui.group("custom:custom:Foo").props.group.items.map((item: FixtureSkill) => item.id), ["alpha"]);
  assert.deepEqual(ui.group("custom:Foo").props.group.items.map((item: FixtureSkill) => item.id), ["zeta"]);
  await ui.groupButton("custom:custom:Foo", "删除分组").props.onClick(); ui.render();
  assert.deepEqual(ui.savedState().assignments, { zeta: "Foo" });
  assert.deepEqual(ui.group("custom:Foo").props.group.items.map((item: FixtureSkill) => item.id), ["zeta"]);
});

test("a legacy skill shares its current repository and source path instead of its installation id", async () => {
  const ui = createHarness();
  const repo = { owner: "owner", name: "repo", branch: "next", subdir: "skills", enabled: true };
  const key = skillRepoKey(repo);
  const installed = { ...skill("old-short-id", key), repoPath: "skills/current" };
  ui.server.repos = [repo];
  ui.server.skills = [installed];
  ui.hooks.mutation = async () => ({ url: "codex-plus-plus://sample" });
  ui.render(); await tick(); ui.render();
  ui.rowElements("repo:owner/repo", key, installed.id).find((node) => node.children.includes("复制一键导入链接"))!.props.onClick();
  await tick();
  const request = ui.requests.find((item) => item.command === "resource_import_request");
  assert.deepEqual(structuredClone(request?.args), {
    action: "buildSkillLink", payload: { owner: "owner", name: "repo", branch: "next", subdir: "skills", repoPath: "skills/current" },
  });
  assert.deepEqual(ui.clipboard, ["codex-plus-plus://sample"]);
  ui.unmount();
});

test("migration export asks which files to share between agents and skips unknown states with a reload action", async () => {
  const ui = createHarness();
  const alpha = { ...skill("alpha", ""), agents: ["codex"], conflictKind: "different-copies" as const };
  const beta: FixtureSkill = { ...skill("beta", ""), managedSourceStatus: "different", agents: ["claude"] };
  const unknown = { ...skill("unknown", ""), locations: [{ rootKind: "codex", manifestPath: "unknown/SKILL.md",
    enabled: false, managed: false, statusError: "bad rule" }] };
  ui.server.skills = [alpha, { ...alpha, agents: ["claude"] }, beta, unknown];
  ui.render(); await tick(); ui.render();
  ui.find((node) => node.type === "MenuItem" && node.children.includes("导出迁移包")).props.onClick(); ui.render();
  const props = ui.find((node) => node.type === "SkillBundleExportDrawer").props;
  const drawer = drawerFixture();
  const render = () => drawer.render("SkillBundleExportDrawer", props);
  const submit = () => render().find((node) => node.props.className === "cx-primary")!;
  assert.equal(submit().props.disabled, true);
  const pickers = render().filter((node) => node.type === drawer.components.BundleVersionPicker);
  assert.deepEqual(pickers.map((node) => node.props.id), ["alpha", "beta"]);
  assert.ok(render().some(node => node.props.role === "alert" && node.children.length));
  assert.ok(render().some(node => node.children.includes("bad rule")));
  const choices = await drawerFixture({ versions: [
    { root: "codex", revision: "old", path: "codex/alpha" },
    { root: "claude", revision: "current", path: "claude/alpha" },
  ] }).mount("BundleVersionPicker", pickers[0].props);
  assert.ok(choices.some((node) => node.children.includes("导入后，Codex, Claude Code 将使用所选版本。")));
  choices.filter((node) => node.props.type === "radio")[1].props.onChange();
  assert.equal(submit().props.disabled, true);
  const unavailable = await drawerFixture({ versions: [
    { root: "source", revision: null, path: "source/beta", comparisonError: "包含符号链接" },
  ] }).mount("BundleVersionPicker", pickers[1].props);
  assert.ok(unavailable.some(node => node.children.includes("包含符号链接")));
  assert.equal(render().find(node => node.props.id === "beta")!.props.choice, null);
  assert.equal(submit().props.disabled, false);
  ui.hooks.pick = "/tmp/export.zip";
  ui.hooks.mutation = async () => ({ status: "failed", message: "changed" });
  submit().props.onClick(); await tick();
  const request = ui.requests.find((item) => item.command === "export_skill_bundle");
  assert.deepEqual(structuredClone(request?.args), { path: "/tmp/export.zip", skills: [{ id: "alpha", group: "" }], groups: [],
    versions: { alpha: { root: "claude", revision: "current", agents: ["codex", "claude"] } } });
  render().find(node => node.children.includes("全不选"))!.props.onClick();
  render().find(node => node.children.includes("全选"))!.props.onClick();
  assert.equal(submit().props.disabled, true, "重新勾选分组时不能提交之前的版本选择");
  pickers[0].props.onSelect({ root: "claude", revision: "current", agents: ["codex", "claude"] });
  pickers[1].props.onSelect(null);
  assert.equal(submit().props.disabled, false);
  const reads = ui.calls.length;
  render().find(node => node.children.includes("重新读取"))!.props.onClick();
  await tick();
  assert.ok(ui.calls.slice(reads).includes("list_installed_skills"));
  assert.equal(submit().props.disabled, true);
  ui.unmount();
});

test("migration package (#2852): export sends the selected groups, import restores groups from the returned manifest", async () => {
  const ui = createHarness(JSON.stringify({ names: ["Work"], assignmentsByIdentity: { [skillIdentityKey({ repoKey: "z/repo@main", id: "zeta" })]: "custom:Work" } }));
  ui.render(); await tick(); ui.render();
  const menuItem = (label: string) => ui.find((node) => node.type === "MenuItem" && node.children.includes(label));

  // 导出：抽屉里列出能导出的分组；取消保存对话框时不调用后端。
  menuItem("导出迁移包").props.onClick(); ui.render();
  const drawer = ui.find((node) => node.type === "SkillBundleExportDrawer");
  assert.deepEqual(drawer.props.groups.map((group: { key: string; ids: string[] }) => [group.key, group.ids]),
    [["repo:a/repo", ["alpha"]], ["custom:Work", ["zeta"]]], "内置 Skill 不导出");
  await drawer.props.onExport(new Set(["custom:Work"])); await tick();
  assert.equal(ui.calls.includes("export_skill_bundle"), false);
  ui.hooks.pick = "/tmp/skills.zip";
  ui.hooks.mutation = async () => ({ status: "ok", message: "已导出 1 个 Skill：/tmp/skills.zip" });
  drawer.props.onExport(new Set(["custom:Work"])); await tick(); ui.render();
  const exported = ui.requests.find((request) => request.command === "export_skill_bundle");
  assert.deepEqual(JSON.parse(JSON.stringify(exported?.args)), { path: "/tmp/skills.zip", skills: [{ id: "zeta", group: "custom:Work" }], groups: ["custom:Work"] });
  assert.throws(() => ui.find((node) => node.type === "SkillBundleExportDrawer"), "导出成功后关闭抽屉");
  assert.equal(ui.notices.at(-1)?.status, "ok");

  // 导入：后端装好文件并返回清单，界面补上分组名、把 Skill 指回分组并保存。
  ui.hooks.pick = "/tmp/incoming.zip";
  ui.hooks.mutation = async (command) => {
    assert.equal(command, "import_skill_bundle");
    ui.server.skills.push(skill("beta", "local"));
    return { ...structuredClone(ui.server), message: "已导入 1 个 Skill，0 个本机已有（未覆盖文件）。",
      bundle: { groups: ["custom:Moved"], skills: [{ id: "beta", group: "custom:Moved" }], imported: ["beta"], existing: [], errors: [] } };
  };
  menuItem("导入迁移包").props.onClick(); await tick(); await tick(); ui.render();
  assert.equal(ui.requests.at(-1)?.args.path, "/tmp/incoming.zip");
  assert.deepEqual(ui.savedState().names, ["Work", "Moved"]);
  assert.equal(ui.savedState().assignmentsByIdentity[skillIdentityKey({ repoKey: "local", id: "beta" })], "custom:Moved");
  assert.equal(ui.savedState().order.includes("custom:Moved"), true);
  assert.deepEqual(ui.group("custom:Moved").props.group.items.map((item: FixtureSkill) => item.id), ["beta"]);
  assert.deepEqual(ui.group("custom:Work").props.group.items.map((item: FixtureSkill) => item.id), ["zeta"]);
  assert.equal(ui.notices.at(-1)?.status, "ok");
  ui.unmount();
});

test("the import task persists the latest layout when the skills page closes or reopens before completion", async () => {
  for (const timing of ["after", "before", "during first render"]) {
    const first = createHarness();
    first.render(); await tick(); first.render();
    let finish!: (value: unknown) => void;
    first.hooks.pick = "/tmp/incoming.zip";
    first.hooks.mutation = () => new Promise(resolve => { finish = resolve; });
    first.find(node => node.type === "MenuItem" && node.children.includes("导入迁移包")).props.onClick();
    await tick(); first.unmount();
    const key = "codex-plus-plus.skill-groups.v1";
    first.storage.set(key, JSON.stringify({ names: ["Existing"], order: ["custom:Existing"], assignments: { zeta: "Existing" },
      aliases: { "repo:a/repo": "Repo" }, future: "keep" }));
    const reopen = () => createHarness("{}", first);
    const reopened = timing === "after" ? null : reopen();
    if (reopened && timing === "before") { reopened.render(); await tick(); reopened.render(); }
    if (timing === "during first render") reopened!.render(false);
    first.server.skills.push(skill("beta", "local"));
    finish({ ...structuredClone(first.server), status: "failed", message: "已导入 1 个 Skill，另有 1 项失败。",
      bundle: { groups: ["custom:Moved"], skills: [{ id: "beta", group: "custom:Moved" }] } });
    await tick(); await tick();
    const saved = first.savedState();
    assert.deepEqual(saved.names, ["Existing", "Moved"]);
    assert.deepEqual(saved.order, ["custom:Existing", "custom:Moved"]);
    assert.equal(saved.assignmentsByIdentity[skillIdentityKey(skill("beta", "local"))], "custom:Moved");
    assert.deepEqual(saved.assignments, { zeta: "Existing" });
    assert.deepEqual(saved.aliases, { "repo:a/repo": "Repo" });
    assert.equal(saved.future, "keep");
    assert.equal(first.notices.at(-1)?.status, "failed");
    assert.match(first.notices.at(-1)!.message, /已导入 1 个 Skill.*\n已恢复分组和排序/);
    const current = reopened ?? reopen();
    if (timing === "during first render") { current.flushEffects(); await tick(); }
    current.render(); await tick(); current.render();
    assert.deepEqual(current.group("custom:Moved").props.group.items.map((item: FixtureSkill) => item.id), ["beta"]);
    assert.deepEqual(current.savedState().order, saved.order);
    current.unmount();
  }
});

test("migration import reports layout persistence failure alongside an otherwise successful installation", async () => {
  const ui = createHarness();
  ui.render(); await tick(); ui.render();
  ui.hooks.pick = "/tmp/incoming.zip";
  ui.hooks.mutation = async () => {
    ui.server.skills.push(skill("beta", "local"));
    return { ...structuredClone(ui.server), message: "已导入 1 个 Skill。",
      bundle: { groups: ["custom:Moved"], skills: [{ id: "beta", group: "custom:Moved" }] } };
  };
  ui.storage.set = () => { throw new Error("quota"); };
  ui.find(node => node.type === "MenuItem" && node.children.includes("导入迁移包")).props.onClick();
  await tick(); await tick(); ui.render();
  assert.equal(ui.notices.at(-1)?.status, "failed");
  assert.match(ui.notices.at(-1)!.message, /已导入 1 个 Skill。\n分组和排序保存失败/);
  assert.ok(ui.group("user").props.group.items.some((item: FixtureSkill) => item.id === "beta"));
  ui.unmount();
});

test("sub-drawers opened from a skill's details return to those details when closed", async () => {
  const ui = createHarness();
  ui.server.skills = [{ ...skill("alpha", ""), managed: false, originalDir: "C:/agents/alpha",
    locations: [{ manifestPath: "C:/agents/alpha/SKILL.md", originalPath: "C:/agents/alpha", selectable: true, rootKind: "shared", managed: false, enabled: true }] }];
  ui.render(); await tick(); ui.render();
  ui.rowElements("user", "", "alpha").find((node) => node.type === "CxRow")!.props.onClick(); ui.render();
  ui.find((node) => node.type === "SkillDetailDrawer").props.onMatch("C:/agents/alpha"); ui.render();
  const drawer = ui.find((node) => node.type === "SkillSourceMatchDrawer");
  assert.throws(() => ui.find((node) => node.type === "SkillDetailDrawer"), "子抽屉打开时详情先收起");
  drawer.props.onClose(); ui.render();
  assert.equal(ui.find((node) => node.type === "SkillDetailDrawer").props.skill.id, "alpha", "关上后回到同一个 Skill 的详情");
  // 直接关掉详情后，不会再被「回到详情」带回来。
  ui.find((node) => node.type === "SkillDetailDrawer").props.onClose(); ui.render();
  assert.throws(() => ui.find((node) => node.type === "SkillDetailDrawer"));
  ui.unmount();
});

test("a lightweight overview is verified locally without waiting for discovery, even with the drawer open", async () => {
  const ui = createHarness();
  ui.hooks.holdFrames = true;
  let verified!: (result: FixtureServer) => void;
  let discovery!: (result: FixtureServer) => void;
  ui.hooks.list = command => {
    if (command === "refresh_skill_catalog") return new Promise(resolve => { discovery = resolve; });
    if (ui.calls.length === 1) return Promise.resolve({ ...structuredClone(ui.server), overviewOnly: true, backupsOk: false });
    return new Promise(resolve => { verified = resolve; });
  };
  ui.render(); await tick(); ui.render();
  const row = () => ui.rowElements("repo:a/repo", "a/repo@main", "alpha");
  assert.equal(row().find(node => node.type === "AgentToggle")!.props.disabled, false);
  assert.equal(row().find(node => node.type === "MenuItem" && node.children.includes("卸载"))!.props.disabled, true);
  row().find(node => node.type === "CxRow")!.props.onClick(); ui.render();
  assert.ok(ui.find(node => node.type === "SkillDetailDrawer").props.verifying);
  assert.equal(ui.calls.length, 1);
  ui.paint(); await tick(); ui.render();
  assert.deepEqual(ui.calls, ["list_installed_skills", "list_installed_skills", "refresh_skill_catalog"]);
  assert.equal(ui.requests[1].args.initialOnly, undefined);
  verified(structuredClone(ui.server)); await tick(); ui.render();
  assert.ok(!ui.find(node => node.type === "SkillDetailDrawer").props.verifying);
  assert.equal(row().find(node => node.type === "AgentToggle")!.props.disabled, false);
  const revision = ui.find(node => node.type === "SkillDetailDrawer").props.localRevision;
  discovery(structuredClone(ui.server)); await tick(); ui.render();
  assert.equal(ui.find(node => node.type === "SkillDetailDrawer").props.localRevision, revision);
  ui.unmount();
});

test("an overview toggle stays live during verification and the old full scan cannot roll it back", async () => {
  const ui = createHarness();
  ui.server.skills = [{ ...skill("alpha", "a/repo@main"), locations: [
    { rootKind: "codex", enabled: false, managed: false, manifestPath: "C:/codex/alpha/SKILL.md" },
  ] }];
  const scans: Array<() => void> = [];
  ui.hooks.list = async (command, args) => {
    const snapshot = structuredClone(ui.server);
    if (command === "refresh_skill_catalog") return snapshot;
    if (args.initialOnly) return { ...snapshot, overviewOnly: true, backupsOk: false };
    return new Promise(resolve => scans.push(() => resolve(snapshot)));
  };
  ui.hooks.mutation = async (_command, args) => {
    assert.equal(args.includeInventory, false);
    ui.server.skills[0].agents = ["codex"];
    ui.server.skills[0].enabled = true;
    return { status: "ok", message: "ok" };
  };
  ui.render(); await tick(); ui.render();
  const row = () => ui.rowElements("repo:a/repo", "a/repo@main", "alpha");
  const toggle = () => row().find(node => node.type === "AgentToggle" && node.props.agent === "codex")!;
  assert.equal(scans.length, 1);
  assert.equal(toggle().props.disabled, false);
  await toggle().props.onToggle(); ui.render();
  assert.equal(toggle().props.enabled, true);
  assert.equal(toggle().props.disabled, false);
  scans[0](); await tick(); ui.render();
  assert.equal(scans.length, 2);
  assert.equal(toggle().props.enabled, true);
  assert.equal(row().find(node => node.type === "MenuItem" && node.children.includes("卸载"))!.props.disabled, true);
  scans[1](); await tick(); ui.render();
  assert.equal(toggle().props.enabled, true);
  assert.equal(row().find(node => node.type === "MenuItem" && node.children.includes("卸载"))!.props.disabled, false);
  ui.unmount();
});

test("overview actions recheck other Agent copies before moving a modified installation", async () => {
  const ui = createHarness();
  ui.hooks.holdFrames = true;
  ui.server.skills = [{ ...skill("alpha", "a/repo@main"), agents: ["claude"] }];
  ui.hooks.list = async (_command, args) => args.initialOnly
    ? { ...structuredClone(ui.server), overviewOnly: true, backupsOk: false }
    : { ...structuredClone(ui.server), skills: [{ ...ui.server.skills[0], conflict: "modified", conflictKind: "managed-modified" }] };
  ui.render(); await tick(); ui.render();
  const toggle = ui.rowElements("repo:a/repo", "a/repo@main", "alpha").find(node => node.type === "AgentToggle" && node.props.agent === "claude")!;
  assert.equal(toggle.props.disabled, false);
  await toggle.props.onToggle(); await tick(); ui.render();
  assert.equal(ui.requests[1].args.id, "alpha");
  assert.equal(ui.calls.includes("set_skill_enabled_for"), false);
  assert.ok(ui.notices.some(notice => notice.status === "failed" && notice.message.includes("请按安装位置管理")));
  ui.unmount();
});

test("an Agent without a bound directory has no row or group toggle", async () => {
  const ui = createHarness();
  ui.server.agentSkillsDirs = { claude: "" };
  ui.render(); await tick(); ui.render();
  const toggle = ui.rowElements("repo:a/repo", "a/repo@main", "alpha").find(node => node.type === "AgentToggle" && node.props.agent === "claude")!;
  assert.equal(toggle.props.disabled, true);
  assert.equal(toggle.props.hint, "未适配此 Agent 的 Skills 目录");
  assert.equal(ui.groupSelect("repo:a/repo", "claude").props.busy, true);
  ui.unmount();
});

test("a grouped Skill and its closed section show both copy divergence and a location update", async () => {
  const ui = createHarness(JSON.stringify({ names: ["one", "two", "three"] }));
  const repoKey = "owner/repo@main";
  const id = "deep-research";
  const copies = ["claude", "codex"].map(rootKind => ({
    ...skill(id, repoKey), instanceKey: `${id}:${rootKind}`, agents: [rootKind],
    conflict: "统一管理的版本已改变", conflictKind: "managed-modified" as const,
    locations: [{ rootKind, manifestPath: `${rootKind}/${id}/SKILL.md`, enabled: true, managed: true,
      updateAvailable: rootKind === "codex" }],
  }));
  ui.server.skills = copies;
  ui.render(); await tick(); ui.render();
  const head = ui.groupHead("repo:owner/repo");
  assert.equal(head.props["aria-expanded"], false);
  const labels = head.children.filter(node => node?.type === "CxBadge").map(node => node.children[0]);
  assert.deepEqual(labels, ["1 项需留意", "1 项可更新"]);
  const row = ui.rowElements("repo:owner/repo", "", id, copies[0]);
  assert.ok(row.some(node => node.type === "CxBadge" && node.children.includes("待同步")));
  assert.ok(row.some(node => node.type === "CxBadge" && node.children.includes("可更新")));
  assert.equal(row.some(node => node.type === "Button" && node.children.includes("更新")), false);
  ui.unmount();
});

test("focus refreshes a skill's full local inventory except during version selection or after close", async () => {
  const ui = createHarness();
  ui.render(); await tick(); ui.render();
  ui.rowElements("repo:a/repo", "a/repo@main", "alpha").find(node => node.type === "CxRow")!.props.onClick();
  ui.render(); await tick(); ui.render();
  const detail = () => ui.find(node => node.type === "SkillDetailDrawer");
  const before = ui.requests.length;
  ui.server.skills.find(item => item.id === "alpha")!.description = "changed on disk";
  ui.focus(); await tick(); ui.render();
  assert.equal(ui.requests.length, before + 1);
  assert.equal(ui.requests.at(-1)?.command, "list_installed_skills");
  assert.equal(ui.requests.at(-1)?.args.initialOnly, undefined);
  assert.equal(detail().props.skill.description, "changed on disk");
  detail().props.onResolve(); ui.render();
  ui.focus(); await tick();
  assert.equal(ui.requests.length, before + 1);
  ui.find(node => node.type === "SkillVersionPicker").props.onClose(); ui.render();
  detail().props.onClose(); ui.render();
  ui.focus(); await tick();
  assert.equal(ui.requests.length, before + 1);
  ui.unmount();
});

test("empty inventory, no-match search and long groups each get their own state", async () => {
  const empty = createHarness();
  empty.server.skills = [];
  empty.render(); await tick(); empty.render();
  const emptyCard = empty.find((node) => node.type === "CxEmpty");
  assert.equal(emptyCard.props.title, "还没有安装 Skill");
  const emptyActions: Element[] = [];
  for (const child of emptyCard.children.flat()) if (child && typeof child === "object") emptyActions.push(child);
  assert.deepEqual(emptyActions.map((node) => node.children.at(-1)), ["管理仓库", "从本地目录导入"]);
  empty.unmount();

  const ui = createHarness();
  ui.server.skills = Array.from({ length: 60 }, (_, index) => skill(`s${String(index).padStart(2, "0")}`, "big/repo@main"));
  ui.render(); await tick(); ui.render();
  // 只有 1 个分组（<= 3），默认已展开；若未展开则点击展开。
  if (ui.groupHead("repo:big/repo").props["aria-expanded"] !== true) {
    ui.groupHead("repo:big/repo").props.onClick(); ui.render();
  }
  const rows = () => { const children: Element[] = []; const collect = (node: any) => {
    if (!node || typeof node !== "object") return; if (Array.isArray(node)) { node.forEach(collect); return; }
    children.push(node); node.children?.forEach(collect);
  }; collect(ui.group("repo:big/repo").children[0]("handle")); return children; };
  // 一组先画 50 行，其余点「再显示」。
  assert.equal(rows().filter((node) => typeof node.type === "function").length, 50);
  rows().find((node) => node.type === "button" && node.children.includes("再显示 10 个"))!.props.onClick(); ui.render();
  assert.equal(rows().filter((node) => typeof node.type === "function").length, 60);
  ui.search("no-such-skill");
  assert.equal(ui.find((node) => node.type === "CxEmpty").props.title, "没有匹配的 Skill");
  ui.unmount();
});

test("agent management is independent of sidebar visibility and uses the same columns for group actions", async () => {
  const ui = createHarness("{}", undefined, { showGrok: false });
  ui.server.agentSkillsDirs = {
    claude: "~/.claude/skills",
    grok: "~/.grok/skills",
    dsh: "~/.dsh/skills",
    opencode: "~/.config/opencode/skills",
  };
  ui.hooks.mutation = async (command, args) => {
    if (command === "set_skill_enabled_for") {
      const target = ui.server.skills.find((item) => item.id === args.id);
      if (target) {
        const next = target.agents.filter((agent) => agent !== args.agent);
        if (args.enabled) next.push(String(args.agent));
        target.agents = next;
      }
      return { status: "ok", message: "ok", data: null };
    }
    throw new Error(`Unexpected command: ${command}`);
  };
  ui.render(); await tick(); ui.render();

  const row = ui.rowElements("repo:a/repo", "a/repo@main", "alpha");
  assert.equal(
    row.some((node) => node.type === "button" && String(node.props.className || "").includes("cx-agent-pill")),
    false,
    "扩展 Agent 不应渲染成无样式的 cx-agent-pill 裸按钮",
  );
  assert.deepEqual(
    row.filter((node) => node.type === "AgentToggle").map((node) => node.props.agent),
    ["codex", "claude", "grok", "dsh", "opencode"],
    "侧栏未显示的 Grok 和扩展 Agent 都可以独立管理",
  );

  const groupNodes: Element[] = [];
  const collectGroup = (node: any) => {
    if (!node || typeof node !== "object") return;
    if (Array.isArray(node)) { node.forEach(collectGroup); return; }
    groupNodes.push(node);
    node.children?.forEach(collectGroup);
  };
  collectGroup(ui.group("repo:a/repo").children[0]("handle"));
  assert.deepEqual(
    groupNodes.filter((node) => node.type === "GroupAgentSelect").map((node) => node.props.agent),
    ["codex", "claude", "grok", "dsh", "opencode"],
    "分组标题全选栏应与行内 Agent 列一致，包含 dsh 和 opencode",
  );

  // 通过分组标题的 DeepSeek Harness 全选按钮一键启用组内 Skill。
  ui.groupSelect("repo:a/repo", "dsh").props.onChange(true);
  await tick(); await tick(); ui.render();
  assert.ok(
    ui.requests.some((req) => req.command === "set_skill_enabled_for" && req.args.agent === "dsh" && req.args.id === "alpha" && req.args.enabled === true),
    "点击 DeepSeek Harness 分组全选应调用 set_skill_enabled_for 批量启用",
  );
  ui.unmount();

  // 当 Grok 已接入本地服务（showGrok=true）时，Grok 也应同时出现在行内 AgentToggle 与分组全选栏。
  const withGrok = createHarness("{}", undefined, { showGrok: true, connected: ["grok", "dsh"] });
  withGrok.server.agentSkillsDirs = {
    claude: "~/.claude/skills",
    grok: "~/.grok/skills",
    dsh: "~/.dsh/skills",
  };
  withGrok.render(); await tick(); withGrok.render();
  const columns = ["grok", "dsh", "codex", "claude"];
  assert.ok(withGrok.find(node => node.type === "AgentColumnScroll"));
  assert.deepEqual(
    withGrok.rowElements("repo:a/repo", "a/repo@main", "alpha").filter((node) => node.type === "AgentToggle").map((node) => node.props.agent),
    columns,
  );
  const withGrokGroupNodes: Element[] = [];
  const collectWithGrok = (node: any) => {
    if (!node || typeof node !== "object") return;
    if (Array.isArray(node)) { node.forEach(collectWithGrok); return; }
    withGrokGroupNodes.push(node);
    node.children?.forEach(collectWithGrok);
  };
  collectWithGrok(withGrok.group("repo:a/repo").children[0]("handle"));
  assert.deepEqual(
    withGrokGroupNodes.filter((node) => node.type === "GroupAgentSelect").map((node) => node.props.agent),
    columns,
  );
  withGrok.unmount();
});

test("GroupAgentSelect renders human-readable labels for extended skill agents", () => {
  const selectNode = file.statements.find((node) => ts.isFunctionDeclaration(node) && node.name?.text === "GroupAgentSelect");
  assert.ok(selectNode);
  const selectCode = ts.transpileModule(selectNode.getText(file), {
    compilerOptions: { jsx: ts.JsxEmit.React, jsxFactory: "jsx", jsxFragmentFactory: "fragment", target: ts.ScriptTarget.ES2022 },
  }).outputText;
  const context: Record<string, any> = {
    jsx: (type: any, props: any, ...children: any[]) => ({ type, props: props || {}, children }),
    fragment: "fragment",
    t: (value: string) => value,
    tf: (value: string, args: any[]) => value.replace(/\{(\d+)\}/g, (_: string, index: string) => String(args[Number(index)])),
    AgentGlyph: "AgentGlyph",
    skillAgentLabel,
    skillAgents,
    skillBatchState,
    skillCodexStatusError,
  };
  vm.createContext(context);
  const GroupAgentSelect = vm.runInContext(`${selectCode}\nGroupAgentSelect`, context);
  const node = GroupAgentSelect({
    group: { key: "repo:a/repo", kind: "repo", label: "a/repo", items: [skill("alpha", "a/repo@main")] },
    agent: "dsh",
    busy: false,
    operations: [],
    prepareSkill: (item: FixtureSkill) => item,
    onChange: () => {},
  });
  const span = node.children.find((child: any) => child?.type === "span");
  assert.equal(span?.children?.[0], "DeepSeek Harness");
  assert.match(node.props["aria-label"], /DeepSeek Harness · 全选/);
});
