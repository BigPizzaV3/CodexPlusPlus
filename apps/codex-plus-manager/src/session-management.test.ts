import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import { matchesManagementQuery, normalizeProjectPath, sameLocalSessionFilter, sessionArchiveFilter, sessionGroups, sessionSourceGroups, sessionSourceIdentity, sessionSourceSuggestions, validateSessionSourceRules, type ListSourceGroupSessionsRequest, type ManagedSession, type SessionSourceGroupSummary } from "./management-model.ts";
import { relativeTime } from "./gateway-model.ts";
import { EN_PLAIN, EN_TEMPLATE } from "./i18n-en.ts";

type Tree = { type: string; props: Record<string, any>; children: unknown[] };
const readSource = (name: string) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");
const parseTsx = (name: string) => ts.createSourceFile(name, readSource(name), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
const transpile = (source: string) => ts.transpileModule(source, {
  compilerOptions: { jsx: ts.JsxEmit.React, jsxFactory: "jsx", jsxFragmentFactory: "fragment", target: ts.ScriptTarget.ES2022 },
}).outputText;
const componentCode = (name: string) => {
  const file = parseTsx(name);
  return transpile(file.statements.filter(ts.isFunctionDeclaration).map((node) => node.getText(file).replace(/^export /, "")).join("\n"));
};
const code = componentCode("ProjectSessionPage.tsx");
const ruleDrawerCode = componentCode("SessionSourceRulesDrawer.tsx");
const isSuccessStatus = (status: string) => status === "ok" || status === "accepted";

function nodes(tree: unknown): Tree[] {
  if (Array.isArray(tree)) return tree.flatMap(nodes);
  if (!tree || typeof tree !== "object") return [];
  const node = tree as Tree;
  return [node, ...node.children.flatMap(nodes)];
}

function text(tree: unknown): string {
  if (Array.isArray(tree)) return tree.map(text).join("");
  if (!tree || typeof tree === "boolean") return "";
  if (typeof tree !== "object") return String(tree);
  return (tree as Tree).children.map(text).join("");
}

function button(tree: Tree, label: string | RegExp): Tree {
  const found = nodes(tree).find((node) => node.type === "button" && (typeof label === "string" ? text(node) === label : label.test(text(node))));
  assert.ok(found, `未找到按钮：${label}`);
  return found;
}

function fixture(overrides: Record<string, any> = {}, options: { drawer?: boolean; translate?: (text: string) => string; copy?: (text: string) => Promise<void> } = {}) {
  const slots: any[] = [];
  let cursor = 0;
  const jsx = (type: any, props: Record<string, any> | null, ...children: unknown[]): Tree => typeof type === "function"
    ? type({ ...props, children: children.length === 1 ? children[0] : children })
    : { type, props: props ?? {}, children };
  const context = vm.createContext({
    jsx, fragment: "fragment", matchesManagementQuery, sessionGroups, sessionArchiveFilter, relativeTime,
    sameLocalSessionFilter, sessionSourceGroups, sessionSourceIdentity, sessionSourceSuggestions, validateSessionSourceRules, isSuccessStatus,
    t: options.translate ?? ((value: string) => value),
    tf: (value: string, args: unknown[]) => value.replace(/\{(\d+)\}/g, (_, index: string) => String(args[Number(index)])),
    useState: (initial: any) => {
      const index = cursor++;
      if (!(index in slots)) slots[index] = typeof initial === "function" ? initial() : initial;
      return [slots[index], (value: any) => { slots[index] = typeof value === "function" ? value(slots[index]) : value; }];
    },
    useMemo: (create: () => unknown) => create(),
    useEffect: () => {},
    useRef: (current: unknown) => {
      const index = cursor++;
      if (!(index in slots)) slots[index] = { current };
      return slots[index];
    },
    useId: () => "rules-id",
    Archive: "Archive", ArrowLeft: "ArrowLeft", ArrowRight: "ArrowRight", ChevronDown: "ChevronDown", Copy: "Copy", History: "History", Info: "Info",
    RefreshCw: "RefreshCw", Search: "Search", Trash2: "Trash2", Check: "Check", ManagementDrawer: "ManagementDrawer",
    FolderInput: "FolderInput", FolderSymlink: "FolderSymlink", SessionRelocateDrawer: "SessionRelocateDrawer",
    AppSelect: "AppSelect", SlidersHorizontal: "SlidersHorizontal", Plus: "Plus", Save: "Save",
    findEnhancementDataSetting: (id: string) => {
      assert.equal(id, "sessionSourceRules");
      return { title: "会话来源分组规则", description: "catalog description" };
    },
    // 骨架组件（cx-layout）与顶栏挂载点在这里只当普通节点；搜索框是 CxToolbar 的 onQuery。
    TopbarActions: "TopbarActions", CxToolbar: "CxToolbar", CxCard: "CxCard", CxEmpty: "CxEmpty", CxLoading: "CxLoading", CxRow: "CxRow", CxBadge: "CxBadge", CxBanner: "CxBanner",
    ArchiveRestore: "ArchiveRestore", Loader2: "Loader2", SEARCH_DEBOUNCE_MS: 300,
    // 共用的 PageButton（从 ManagementPages 以 Button 导入）：渲染成普通 button。
    Button: ({ children, primary: _primary, danger: _danger, ...props }: Record<string, any>) => jsx("button", props, children),
    setTimeout, clearTimeout, navigator: { clipboard: { writeText: options.copy ?? (async () => {}) } },
  });
  context.PageButton = context.Button;
  if (!options.drawer) context.SessionSourceRulesDrawer = "SessionSourceRulesDrawer";
  vm.runInContext(options.drawer ? ruleDrawerCode : code, context);
  let props = {
    sessions: { sessions: [session("first", "/projects/alpha"), session("second", "/projects/beta")], totalCount: 4, hasMore: true, offset: 0, limit: 2 },
    onRefresh: async () => {}, onFilterChange: () => {}, onDelete: async () => true, onDeleteMany: async () => true,
    onArchiveMany: async () => true, onListProjectSessions: async () => [],
    onPickFolder: async () => null, onRelocated: async () => {},
    sourceRules: [], onListSourceGroupSessions: async () => null, onSaveSourceRules: async () => null,
    ...overrides,
  };
  return { render: (update: Record<string, any> = {}) => { props = { ...props, ...update }; cursor = 0; return (options.drawer ? context.SessionSourceRulesDrawer : context.ProjectSessionPage)(props) as Tree; } };
}

function session(id: string, cwd: string): ManagedSession {
  return { id, title: id, cwd, modelProvider: "custom", archived: false, updatedAtMs: 1, rolloutPath: "", dbPath: "" };
}

const flushActions = () => new Promise<void>((resolve) => setImmediate(resolve));
const bulkButtons = (tree: Tree) => nodes(tree).filter((node) => node.type === "button" && /全选当前列表|取消全部选择|归档已选|删除已选/.test(text(node)));

test("session management exposes bulk actions only during selection and finishing clears the selection", () => {
  const f = fixture();
  let tree = f.render();
  assert.equal(bulkButtons(tree).length, 0);
  button(tree, "选择多个…").props.onClick();
  tree = f.render();
  assert.equal(button(tree, /^删除已选/).props.disabled, true);
  button(tree, "全选当前列表").props.onClick();
  tree = f.render();
  assert.equal(button(tree, "删除已选 (2)").props.disabled, false);
  button(tree, "取消全部选择").props.onClick();
  tree = f.render();
  assert.equal(button(tree, "删除已选 (0)").props.disabled, true);
  button(tree, "全选当前列表").props.onClick();
  tree = f.render();
  button(tree, "完成").props.onClick();
  tree = f.render();
  assert.equal(bulkButtons(tree).length, 0);
  button(tree, "选择多个…").props.onClick();
  assert.equal(button(f.render(), "删除已选 (0)").props.disabled, true);
});

test("search and pagination retain selected sessions, and cancelled deletion keeps them available", async () => {
  const deleted: string[][] = []; const offsets: number[] = [];
  let allowDelete = false;
  const f = fixture({
    onRefresh: async (offset: number) => { offsets.push(offset); },
    onDeleteMany: async (rows: ManagedSession[]) => { deleted.push(Array.from(rows, (row) => row.id).sort()); return allowDelete; },
  });
  let tree = f.render(); button(tree, "选择多个…").props.onClick();
  tree = f.render(); button(tree, "全选当前列表").props.onClick();
  tree = f.render(); button(tree, "下一页").props.onClick();
  await flushActions();
  assert.deepEqual(offsets, [2]);
  tree = f.render({ sessions: { sessions: [session("third", "/projects/alpha"), session("fourth", "/projects/beta")], totalCount: 4, hasMore: false, offset: 2, limit: 2 } });
  const search = nodes(tree).find((node) => node.type === "CxToolbar" && node.props.placeholder);
  assert.ok(search);
  search.props.onQuery("third");
  tree = f.render();
  button(tree, "全选当前列表").props.onClick();
  tree = f.render(); button(tree, "删除已选 (3)").props.onClick();
  await flushActions();
  assert.deepEqual(deleted, [["first", "second", "third"]]);
  tree = f.render();
  assert.equal(button(tree, "删除已选 (3)").props.disabled, false);
  allowDelete = true;
  button(tree, "删除已选 (3)").props.onClick();
  await flushActions();
  assert.equal(button(f.render(), "删除已选 (0)").props.disabled, true);
});

test("whole-project selection includes sessions outside the page and archive receives the retained set", async () => {
  const requested: string[] = []; const archived: string[][] = [];
  const f = fixture({
    onListProjectSessions: async (cwd: string) => { requested.push(cwd); return [session("first", cwd), session("off-page", cwd)]; },
    onArchiveMany: async (rows: ManagedSession[], archive: boolean) => { assert.equal(archive, true); archived.push(Array.from(rows, (row) => row.id).sort()); return true; },
  });
  let tree = f.render(); button(tree, "选择多个…").props.onClick();
  tree = f.render();
  const group = nodes(tree).find((node) => node.props.className === "cx-session-group-head" && text(node).includes("/projects/alpha"));
  assert.ok(group);
  button(group, "全选项目").props.onClick();
  await flushActions();
  assert.deepEqual(requested, ["/projects/alpha"]);
  tree = f.render(); button(tree, "归档已选").props.onClick();
  await flushActions();
  assert.deepEqual(archived, [["first", "off-page"]]);
  assert.equal(button(f.render(), "删除已选 (0)").props.disabled, true);
});

test("moving selected sessions and relocating a project open the preview drawer only after a folder is picked (#1085)", async () => {
  let picked: string | null = null; const titles: string[] = []; const notices: Array<[string, boolean]> = [];
  const f = fixture({
    onPickFolder: async (title: string) => { titles.push(title); return picked; },
    onRelocated: async (message: string, ok: boolean) => { notices.push([message, ok]); },
  });
  const drawer = (root: Tree) => nodes(root).find((node) => node.type === "SessionRelocateDrawer");
  // 请求对象来自 vm 上下文，原型不同，按 JSON 比较内容。
  const request = (root: Tree) => JSON.parse(JSON.stringify(drawer(root)?.props.request ?? null));
  const relocate = (root: Tree) => nodes(root).find((node) => node.type === "button" && node.props.className?.includes("cx-session-relocate") && node.props["aria-label"].includes("/projects/alpha"))!;

  // 项目标题上的「重新定位目录」不需要先进入多选；取消选文件夹时什么都不发生。
  let tree = f.render();
  assert.equal(nodes(tree).filter((node) => node.props.className?.includes("cx-session-relocate")).length, 2);
  relocate(tree).props.onClick(); await flushActions();
  tree = f.render();
  assert.equal(drawer(tree), undefined);
  picked = "/moved/alpha";
  relocate(tree).props.onClick(); await flushActions();
  tree = f.render();
  assert.deepEqual(request(tree), { kind: "remap", from: "/projects/alpha", to: "/moved/alpha" });
  drawer(tree)!.props.onClose();
  assert.equal(drawer(f.render()), undefined);

  // 批量移动：选中的会话 id 连同目标目录交给预览；成功后清空选择并通知外层刷新。
  button(f.render(), "选择多个…").props.onClick();
  tree = f.render();
  assert.equal(button(tree, "移动已选…").props.disabled, true);
  button(tree, "全选当前列表").props.onClick();
  tree = f.render(); button(tree, "移动已选…").props.onClick(); await flushActions();
  tree = f.render();
  assert.deepEqual(request(tree), { kind: "move", threadIds: ["first", "second"], to: "/moved/alpha" });
  drawer(tree)!.props.onDone("没改成", false); await flushActions();
  tree = f.render();
  assert.equal(drawer(tree), undefined);
  assert.equal(button(tree, "删除已选 (2)").props.disabled, false, "失败时保留选择");
  button(tree, "移动已选…").props.onClick(); await flushActions();
  drawer(f.render())!.props.onDone("已移动", true); await flushActions();
  assert.equal(button(f.render(), "删除已选 (0)").props.disabled, true);
  assert.deepEqual(notices, [["没改成", false], ["已移动", true]]);
  assert.equal(titles.length, 4);

  // 按时间查看时没有项目目录，不显示重新定位。
  button(f.render(), "按时间").props.onClick();
  assert.equal(nodes(f.render()).filter((node) => node.props.className?.includes("cx-session-relocate")).length, 0);
});

test("project headings expose their controlled region, start expanded and can collapse and expand independently", () => {
  const f = fixture(); let tree = f.render();
  const toggle = (root: Tree) => nodes(root).find((node) => node.type === "button" && node.props.className === "cx-session-group-toggle" && text(node).includes("/projects/alpha"))!;
  const rows = (root: Tree) => nodes(root).filter((node) => node.props.className === "cx-session-row").length;
  const initial = toggle(tree); assert.ok(initial);
  // 按项目分节的列表默认展开，一眼能看到全部会话。
  assert.equal(initial.props["aria-expanded"], true);
  const regionId = initial.props["aria-controls"]; assert.ok(regionId);
  assert.equal(nodes(tree).find((node) => node.props.id === regionId)?.props.hidden, false);
  assert.equal(rows(tree), 2);
  initial.props.onClick(); tree = f.render();
  assert.equal(toggle(tree).props["aria-expanded"], false);
  assert.equal(nodes(tree).find((node) => node.props.id === regionId)?.props.hidden, true);
  assert.equal(rows(tree), 1, "只折叠这一个项目");
  toggle(tree).props.onClick(); tree = f.render();
  assert.equal(toggle(tree).props["aria-expanded"], true);
  assert.equal(rows(tree), 2);
});

test("a single project starts expanded and respects a manual collapse", () => {
  const f = fixture({ sessions: { sessions: [session("only", "/projects/alpha")], totalCount: 1, hasMore: false, offset: 0, limit: 2 } });
  let tree = f.render();
  const toggle = nodes(tree).find((node) => node.props.className === "cx-session-group-toggle");
  assert.ok(toggle); assert.equal(toggle.props["aria-expanded"], true);
  toggle.props.onClick(); tree = f.render();
  assert.equal(nodes(tree).find((node) => node.props.className === "cx-session-group-toggle")?.props["aria-expanded"], false);
  assert.equal(nodes(tree).filter((node) => node.props.className === "cx-session-row").length, 0);
});

test("Windows long-path prefixes are stripped from project headings and grouping (#2791)", () => {
  assert.equal(normalizeProjectPath("\\\\?\\C:\\Users\\me\\Documents\\ChatGPT\\my app\\"), "C:/Users/me/Documents/ChatGPT/my app");
  assert.equal(normalizeProjectPath("\\\\?\\UNC\\server\\share\\repo"), "//server/share/repo");
  assert.equal(normalizeProjectPath("\\\\server\\share\\repo"), "//server/share/repo");
  assert.equal(normalizeProjectPath("\\\\?\\E:\\"), "E:");
  assert.equal(normalizeProjectPath("/projects/alpha/"), "/projects/alpha");
  // 不是盘符或 UNC 的命名空间路径不知道如何还原，保持原样。
  assert.equal(normalizeProjectPath("\\\\?\\Volume{abc}\\repo"), "//?/Volume{abc}/repo");
  const groups = sessionGroups([session("long", "\\\\?\\E:\\Work\\new-chat"), session("plain", "E:\\Work\\new-chat\\")], "project");
  assert.equal(groups.length, 1, "带不带前缀是同一个项目");
  assert.equal(groups[0].path, "E:/Work/new-chat");
  assert.equal(groups[0].label, "new-chat");
});

test("盘符大小写统一成大写，c:\\ 与 C:\\ 归为同一个项目（#2937）", () => {
  assert.equal(normalizeProjectPath("c:\\Users\\me\\.copilot\\chats\\1"), "C:/Users/me/.copilot/chats/1");
  assert.equal(normalizeProjectPath("c:/Users/me/app/"), "C:/Users/me/app");
  assert.equal(normalizeProjectPath("\\\\?\\d:\\Work"), "D:/Work");
  assert.equal(normalizeProjectPath("e:"), "E:");
  // 只动盘符；路径其余部分以及非盘符开头的路径保持原样。
  assert.equal(normalizeProjectPath("/users/me/app"), "/users/me/app");
  assert.equal(normalizeProjectPath("ab:/x"), "ab:/x");
  const groups = sessionGroups([session("claude", "c:\\Work\\app"), session("codex", "C:\\Work\\app")], "project");
  assert.equal(groups.length, 1);
  assert.equal(groups[0].path, "C:/Work/app");
});

test("search and archive filters go to the backend: search is debounced, the archive view switches bulk actions", async () => {
  const calls: Array<[number | undefined, unknown]> = []; const archived: Array<[string[], boolean]> = [];
  const f = fixture({
    onRefresh: async (offset?: number, filter?: unknown) => { calls.push([offset, filter ? JSON.parse(JSON.stringify(filter)) : undefined]); },
    onArchiveMany: async (rows: ManagedSession[], archive: boolean) => { archived.push([Array.from(rows, (row) => row.id), archive]); return true; },
  });
  let tree = f.render();
  const toolbar = nodes(tree).find((node) => node.type === "CxToolbar")!;
  toolbar.props.onQuery("al"); toolbar.props.onQuery("alpha  ");
  assert.deepEqual(calls, [], "输入时不立即请求");
  await new Promise((resolve) => setTimeout(resolve, 350));
  assert.deepEqual(calls, [[0, { query: "alpha", archived: false }]], "停止输入后只按最后的词请求一次");

  tree = f.render();
  button(tree, "已归档").props.onClick();
  assert.deepEqual(calls.at(-1), [0, { query: "alpha", archived: true }]);
  tree = f.render({ sessions: { sessions: [{ ...session("old", "/projects/alpha"), archived: true }], totalCount: 1, hasMore: false, offset: 0, limit: 2, archived: true } });
  assert.ok(nodes(tree).some((node) => node.type === "CxRow" && text(node.props.badges) === "已归档"));
  button(tree, "选择多个…").props.onClick(); tree = f.render();
  assert.equal(nodes(tree).some((node) => node.type === "button" && text(node) === "归档已选"), false);
  button(tree, "全选当前列表").props.onClick(); tree = f.render();
  button(tree, "取消归档已选").props.onClick();
  await flushActions();
  assert.deepEqual(archived, [[["old"], false]]);
});

test("project headings show the whole project's count when the page holds only part of it", () => {
  const f = fixture({ sessions: {
    sessions: [session("first", "/projects/alpha"), session("second", "/projects/beta")], totalCount: 9, hasMore: true, offset: 0, limit: 2,
    projects: [{ path: "/projects/alpha", count: 7 }, { path: "/projects/beta", count: 1 }],
  } });
  const counts = nodes(f.render()).filter((node) => node.props.className === "cx-section-count").map(text);
  assert.deepEqual(counts, ["1 / 7", "1"]);
});

test("loading, empty and no-match states are distinct; deleting the open session closes its details", async () => {
  const emptyTitle = (tree: Tree) => nodes(tree).find((node) => node.type === "CxEmpty")?.props.title;
  const loadingLabel = (tree: Tree) => nodes(tree).find((node) => node.type === "CxLoading")?.props.label;
  assert.equal(loadingLabel(fixture({ sessions: null }).render()), "正在读取会话…");
  const empty = fixture({ sessions: { sessions: [], totalCount: 0, hasMore: false, offset: 0, limit: 2 } });
  assert.equal(emptyTitle(empty.render()), "还没有会话");
  const toolbar = nodes(empty.render()).find((node) => node.type === "CxToolbar")!;
  toolbar.props.onQuery("zzz");
  assert.equal(emptyTitle(empty.render()), "没有匹配的会话");
  button(empty.render(), "清除搜索");

  const f = fixture();
  let tree = f.render();
  nodes(tree).find((node) => node.type === "CxRow")!.props.onClick();
  tree = f.render();
  const drawer = nodes(tree).find((node) => node.type === "ManagementDrawer")!;
  assert.ok(drawer);
  const footer = nodes(drawer.props.footer);
  footer.find((node) => node.type === "button" && text(node) === "删除会话")!.props.onClick();
  await flushActions();
  assert.equal(nodes(f.render()).find((node) => node.type === "ManagementDrawer"), undefined);
});

test("time groups carry translatable labels; project names are shown as-is", () => {
  const now = new Date(2026, 10, 22, 12).getTime();
  const groups = sessionGroups([{ ...session("a", ""), updatedAtMs: now }, { ...session("b", "/x/app"), updatedAtMs: now }], "project", now);
  assert.deepEqual(groups.map((group) => [group.label, group.translatable]), [["未知目录", true], ["app", false]]);
  const byTime = sessionGroups([{ ...session("a", ""), updatedAtMs: now }], "time", now);
  assert.deepEqual(byTime.map((group) => [group.label, group.translatable]), [["今天", true]]);
});

const rawSource = JSON.stringify({ subagent: { name: "a".repeat(260), origin: "未知来源" } }, null, 2);
const sourceSummaries: SessionSourceGroupSummary[] = [
  { key: "source-rule", kind: "rule", label: "未知来源", count: 6, ruleField: "source", ruleValue: rawSource },
  { key: "originator-rule", kind: "rule", label: "未知来源", count: 1, ruleField: "originator", ruleValue: "未知来源" },
  { key: "unknown", kind: "unknown", label: "ignored backend label", count: 1 },
  { key: "later", kind: "auto", label: "Later page", count: 1, source: "later-raw", sourceDisplay: "Later display", originator: "later-originator" },
];
const firstSourceRow = { ...session("first", "/projects/alpha"), sourceGroupKey: "source-rule", source: rawSource };
const sourcePage = {
  sessions: [firstSourceRow, { ...session("second", "/projects/beta"), sourceGroupKey: "originator-rule", originator: "未知来源" }, { ...session("third", ""), sourceGroupKey: "unknown" }],
  sourceGroups: sourceSummaries, sourceGroupKey: null, sourceRulesRevision: "rules-1", query: "", archived: false,
  status: "ok", message: "", offset: 0, limit: 50, totalCount: 9, hasMore: true,
};
const sourceSelect = (tree: Tree) => nodes(tree).find((node) => node.props.className === "mg-session-source-filter")!;
const queryControl = (tree: Tree) => nodes(tree).find((node) => node.type === "CxToolbar")!;
const sourceHeaders = (tree: Tree) => nodes(tree).filter((node) => node.props.className === "cx-session-group-head" && node.props["data-mode"] === "source");
const sourceOptions = (tree: Tree) => Array.from(sourceSelect(tree).props.options as { value: string; label: unknown; hint?: unknown }[]);
const clone = (value: unknown) => JSON.parse(JSON.stringify(value));
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}

function manualDeleteFixture(result: object, confirmation: boolean | Promise<boolean> = true, refreshFails = false) {
  const app = parseTsx("App.tsx");
  const component = app.statements.find((node): node is ts.FunctionDeclaration => ts.isFunctionDeclaration(node) && node.name?.text === "App")!;
  const handlers = ["requestDeleteLocalSession", "undoDeleteLocalSessions", "undoDeleteAction", "deleteLocalSession", "deleteLocalSessions"];
  const statements = component.body!.statements.filter((node) => ts.isVariableStatement(node) && node.declarationList.declarations.some((decl) => handlers.includes(decl.name.getText(app))));
  const helpers = [app, parseTsx("AgentSessions.tsx")].flatMap((file) => file.statements.filter(
    (node): node is ts.FunctionDeclaration => ts.isFunctionDeclaration(node) && ["sessionDeleteSucceeded", "truncateSessionDeletePreview"].includes(node.name?.text ?? ""),
  ).map((node) => node.getText(file).replace(/^export /, "")));
  const calls: { command: string; args: unknown }[] = [];
  const notices: { title: string; message: string; status: string; action?: { label: string; run: () => void } }[] = [];
  const confirmations: { message: string; danger: boolean }[] = [];
  const context = vm.createContext({
    appConfirm: async (message: string, { danger }: { danger: boolean }) => {
      confirmations.push({ message, danger });
      return confirmation;
    },
    t: (value: string) => value,
    tf: (value: string, args: unknown[]) => value.replace(/\{(\d+)\}/g, (_, index: string) => String(args[Number(index)])),
    localSessions: null,
    isSuccessStatus: (status: string) => status === "ok",
    refreshLocalSessions: async () => {
      if (!refreshFails) return;
      const error = { title: "会话管理", message: "refresh failed", status: "failed" };
      notices.push(error);
      return error;
    },
    run: (work: () => unknown) => work(),
    call: async (command: string, args: unknown) => {
      calls.push({ command, args: clone(args) });
      return command === "undo_delete_local_sessions" ? { status: "undone", message: "restored" } : result;
    },
    showNotice: (title: string, message: string, status: string, action?: (typeof notices)[number]["action"]) => {
      notices.push({ title, message, status, action });
    },
  });
  const api = vm.runInContext(transpile([
    ...helpers, ...statements.map((node) => node.getText(app)), "({ deleteLocalSession, deleteLocalSessions })",
  ].join("\n")), context) as {
    deleteLocalSession: (row: ManagedSession) => Promise<boolean>;
    deleteLocalSessions: (rows: ManagedSession[]) => Promise<boolean>;
  };
  return { ...api, calls, notices, confirmations };
}

for (const mode of ["single", "batch"] as const) {
  test(`manual ${mode} keeps a working undo after refresh fails`, async () => {
    const deletion = manualDeleteFixture({ status: "failed", message: "partial", undo_token: "one", undoToken: "many" }, true, true);
    if (mode === "single") await deletion.deleteLocalSession(firstSourceRow);
    else await deletion.deleteLocalSessions([firstSourceRow]);
    const final = deletion.notices.at(-1)!;
    assert.equal(final.message, "partial\nrefresh failed");
    final.action!.run();
    await flushActions();
    assert.deepEqual(deletion.calls[1], { command: "undo_delete_local_sessions", args: { token: mode === "single" ? "one" : "many" } });
  });

  test(`manual ${mode} cancellation makes no delete call or notice`, async () => {
    const deletion = manualDeleteFixture({}, false);
    const completed = mode === "single" ? await deletion.deleteLocalSession(firstSourceRow) : await deletion.deleteLocalSessions([firstSourceRow]);
    assert.equal(completed, false);
    assert.equal(deletion.confirmations.length, 1);
    assert.equal(deletion.confirmations[0].danger, true);
    assert.deepEqual(deletion.calls, []);
    assert.deepEqual(deletion.notices, []);
  });
}

test("manual batch confirmation and request use selected source rows, not the group key", async () => {
  const confirmation = deferred<boolean>();
  const deletion = manualDeleteFixture({ status: "ok", succeeded: 2, message: "deleted" }, confirmation.promise);
  const offPage = { ...firstSourceRow, id: "off-page", title: "Off-page session", dbPath: "off-page.sqlite" };
  const page = fixture({
    sessions: sourcePage,
    onListSourceGroupSessions: async () => ({ ...sourcePage, sessions: [firstSourceRow, firstSourceRow, offPage], sourceGroupKey: "source-rule" }),
    onDeleteMany: deletion.deleteLocalSessions,
  });
  assert.match(readSource("App.tsx"), /onDeleteMany=\{actions\.deleteLocalSessions\}/);
  button(page.render(), "按来源").props.onClick();
  button(page.render(), "选择多个…").props.onClick();
  button(sourceHeaders(page.render())[0], "全选此来源组").props.onClick();
  await flushActions();
  button(page.render(), "删除已选 (2)").props.onClick();
  assert.equal(deletion.confirmations.length, 1);
  assert.match(deletion.confirmations[0].message, /删除选中的 2 个会话/);
  assert.match(deletion.confirmations[0].message, /- first\n- Off-page session/);
  assert.deepEqual(deletion.calls, []);
  assert.deepEqual(deletion.notices, []);
  confirmation.resolve(true);
  await flushActions();
  assert.deepEqual(deletion.calls, [{ command: "delete_local_sessions", args: { request: { sessions: [
    { sessionId: firstSourceRow.id, title: firstSourceRow.title, dbPath: firstSourceRow.dbPath },
    { sessionId: offPage.id, title: offPage.title, dbPath: offPage.dbPath },
  ] } } }]);
});

for (const { scenario, status, noticeStatus, message, token, succeeded } of [
  { scenario: "single success", status: "local_deleted", noticeStatus: "ok", message: "session deleted", token: "single-token" },
  { scenario: "single partial change", status: "failed", noticeStatus: "failed", message: "row deleted but rollout removal failed", token: "partial-token" },
  { scenario: "batch success", status: "ok", noticeStatus: "ok", message: "2 deleted", token: '["first","second"]', succeeded: 2 },
  { scenario: "batch mixed results", status: "ok", noticeStatus: "ok", message: "1 deleted, 1 failed", token: "mixed-token", succeeded: 1 },
  { scenario: "batch all failed", status: "failed", noticeStatus: "failed", message: "0 succeeded, 2 partially changed", token: '["partial-first","partial-second"]', succeeded: 0 },
]) {
  test(`manual ${scenario} preserves the result and offers working undo`, async () => {
    const paddedToken = ` ${token}\t`;
    const deletion = manualDeleteFixture(succeeded === undefined
      ? { status, message, undo_token: paddedToken }
      : { status, message, succeeded, failed: 2 - succeeded, undoToken: paddedToken });
    if (succeeded === undefined) {
      assert.equal(await deletion.deleteLocalSession(firstSourceRow), noticeStatus === "ok");
      assert.deepEqual(deletion.calls, [{ command: "delete_local_session", args: { request: {
        sessionId: firstSourceRow.id, title: firstSourceRow.title, dbPath: firstSourceRow.dbPath,
      } } }]);
    } else {
      await deletion.deleteLocalSessions(sourcePage.sessions.slice(0, 2));
      assert.equal(deletion.calls[0].command, "delete_local_sessions");
    }
    assert.equal(deletion.notices.length, 1);
    const [notice] = deletion.notices;
    assert.equal(notice.status, noticeStatus);
    assert.equal(notice.message, message);
    assert.equal(notice.action?.label, "撤销");
    notice.action.run();
    await flushActions();
    assert.deepEqual(deletion.calls.slice(1), [{ command: "undo_delete_local_sessions", args: { token } }]);
    assert.equal(deletion.notices[1]?.message, "restored");
  });
}

for (const mode of ["single", "batch"] as const) {
  for (const [kind, token] of [["empty", ""], ["null", null], ["whitespace", " \t\n"], ["missing", undefined]] as const) {
    test(`manual ${mode} failure with ${kind} token has no undo`, async () => {
      const message = "deletion refused";
      const deletion = manualDeleteFixture(mode === "single"
        ? { status: "failed", message, undo_token: token }
        : { status: "failed", message, succeeded: 0, failed: 1, undoToken: token });
      if (mode === "single") await deletion.deleteLocalSession(firstSourceRow);
      else await deletion.deleteLocalSessions([firstSourceRow]);
      assert.equal(deletion.calls.length, 1);
      assert.equal(deletion.notices.length, 1);
      assert.equal(deletion.notices[0].status, "failed");
      assert.equal(deletion.notices[0].message, message);
      assert.equal(deletion.notices[0].action, undefined);
    });
  }
}

test("source view and faceted options distinguish rule labels, raw identities and unknown sources", async () => {
  const copied: string[] = [];
  const f = fixture({ sessions: sourcePage }, { translate: (value) => value === "未知来源" ? "Unknown source" : value, copy: async (value) => { copied.push(value); } });
  assert.equal(button(f.render(), "按项目").props["aria-pressed"], true);
  button(f.render(), "按来源").props.onClick();
  const tree = f.render();
  const headers = sourceHeaders(tree);
  assert.deepEqual(headers.map((header) => text(nodes(header).find((node) => node.type === "strong"))), ["未知来源", "未知来源", "Unknown source"]);
  assert.ok(text(headers[0]).includes(`source = ${rawSource}`));
  assert.ok(text(headers[0]).includes("1 / 6"));
  assert.ok(text(headers[1]).includes("originator = 未知来源"));
  assert.ok(!text(headers[2]).includes(" = "));
  const options = sourceOptions(tree);
  assert.deepEqual(options.map((option) => option.value), ["", "source-rule", "originator-rule", "unknown", "later"]);
  assert.equal(options[0].label, "全部来源");
  assert.equal(text(options[3].label), "Unknown source · 1");
  assert.equal(text(options[4].hint), "source = later-raw (Later display) · originator = later-originator");
  nodes(tree).find((node) => node.type === "CxRow" && node.props.title === "first")!.props.onClick();
  const detail = nodes(f.render()).find((node) => node.type === "ManagementDrawer")!;
  const values = nodes(detail).filter((node) => node.props.className === "mg-session-source-value");
  assert.deepEqual(values.map(text), [rawSource, "—"]);
  button(detail, "复制 Source").props.onClick();
  await flushActions();
  assert.deepEqual(copied, [rawSource]);
  detail.props.onClose();
  nodes(f.render()).find((node) => node.type === "CxRow" && node.props.title === "third")!.props.onClick();
  const unknown = nodes(f.render()).find((node) => node.type === "ManagementDrawer")!;
  assert.deepEqual(nodes(unknown).filter((node) => node.type === "dd").slice(-2).map(text), ["—", "—"]);
});

test("source filtering combines search and archive; empty group offers both ways to clear", async () => {
  const requests: unknown[] = [];
  const f = fixture({ sessions: sourcePage, onRefresh: async (...args: unknown[]) => { requests.push(clone(args)); } });
  button(f.render(), "选择多个…").props.onClick();
  button(f.render(), "全选当前列表").props.onClick();
  queryControl(f.render()).props.onQuery("  wanted  ");
  button(f.render(), "已归档").props.onClick();
  sourceSelect(f.render()).props.onChange("later");
  await flushActions();
  assert.deepEqual(requests, [[0, { query: "wanted", archived: true }], [0, { query: "wanted", archived: true, sourceGroupKey: "later" }]]);
  const empty = f.render({ sessions: { ...sourcePage, sessions: [], query: "wanted", archived: true, sourceGroupKey: "later" } });
  assert.equal(nodes(empty).find((node) => node.type === "CxEmpty")?.props.title, "此来源组没有匹配的会话");
  assert.equal(button(empty, "删除已选 (0)").props.disabled, true);
  button(empty, "清除搜索").props.onClick();
  const clearedSearch = f.render({ sessions: { ...sourcePage, sessions: [], archived: true, sourceGroupKey: "later" } });
  button(clearedSearch, "清除来源筛选").props.onClick();
  await flushActions();
  assert.deepEqual(requests.slice(-2), [[0, { query: "", archived: true, sourceGroupKey: "later" }], [0, { query: "", archived: true }]]);
});

test("source view and rules drawer resolve English labels and interpolated strings", () => {
  for (const key of ["按来源", "未知来源", "会话来源分组规则", "全部来源", "此来源组没有匹配的会话", "未能完整读取来源组，保留原有选择", "全选此来源组", "未能保存规则，草稿仍保留。", "匹配原值不能为空。", "不能重复匹配同一字段的同一原值。"]) {
    assert.ok(EN_PLAIN[key], key);
  }
  for (const key of ["本页 {0} 个，此来源组共 {1} 个", "复制 {0}", "规则 {0}", "移除规则 {0}"]) {
    assert.ok(EN_TEMPLATE[key], key);
  }
});

test("a missing list response after rules save offers retry rather than spinning indefinitely", async () => {
  const f = fixture({ sessions: sourcePage, settingsRevision: "settings-1", onRefresh: async () => null });
  button(f.render(), "会话来源分组规则").props.onClick();
  nodes(f.render()).find((node) => node.type === "SessionSourceRulesDrawer")!.props.onSaved();
  await flushActions();
  const empty = nodes(f.render({ sessions: null })).find((node) => node.type === "CxEmpty");
  assert.equal(empty?.props.title, "读取会话失败");
  assert.ok(button(empty, "刷新"));
});

test("whole-source selection merges off-page rows but keeps existing selection on partial, conflict, empty and transport results", async () => {
  const requests: ListSourceGroupSessionsRequest[] = [];
  const offPage = { ...firstSourceRow, id: "off-page" };
  const groupRows: ManagedSession[] = [firstSourceRow, offPage];
  const groupResult = { ...sourcePage, sessions: groupRows, sourceGroupKey: "source-rule" };
  let response: typeof groupResult | null = groupResult;
  let reject = false;
  const f = fixture({ sessions: { ...sourcePage, query: "first", archived: null }, onListSourceGroupSessions: async (request: ListSourceGroupSessionsRequest) => {
    requests.push(clone(request));
    if (reject) throw new Error("transport");
    return response;
  } });
  button(f.render(), "按来源").props.onClick();
  button(f.render(), "选择多个…").props.onClick();
  button(f.render(), "全选当前列表").props.onClick();
  const select = async () => {
    button(sourceHeaders(f.render())[0], "全选此来源组").props.onClick();
    await flushActions();
    return f.render();
  };
  button(await select(), "删除已选 (2)");
  assert.deepEqual(requests[0], { sourceGroupKey: "source-rule", query: "first", cwd: null, archived: null, expectedSourceRulesRevision: "rules-1" });
  for (response of [
    { ...groupResult, status: "partial", sessions: [session("must-not-select", "")], message: "incomplete" },
    { ...groupResult, status: "source_rules_revision_conflict", sessions: [], message: "conflict" },
    null,
    { ...groupResult, status: "ok", sessions: [] },
  ]) {
    const tree = await select();
    button(tree, "删除已选 (2)");
    const banner = nodes(tree).find((node) => node.type === "CxBanner")!;
    assert.equal(banner.props.tone, response?.status === "ok" ? "info" : "warn");
    if (response?.message) assert.equal(banner.props.detail, response.message);
  }
  reject = true;
  const failure = await select();
  button(failure, "删除已选 (2)");
  assert.equal(nodes(failure).find((node) => node.type === "CxBanner")?.props.tone, "warn");
});

for (const changed of ["query", "archive", "source", "revision", "clear"] as const) {
  test(`whole-source selection discards a response after ${changed} changes`, async () => {
    const pending = deferred<typeof sourcePage>();
    const f = fixture({ sessions: sourcePage, onListSourceGroupSessions: () => pending.promise });
    button(f.render(), "按来源").props.onClick();
    button(f.render(), "选择多个…").props.onClick();
    button(sourceHeaders(f.render())[0], "全选此来源组").props.onClick();
    if (changed === "query") queryControl(f.render()).props.onQuery("different");
    if (changed === "archive") button(f.render(), "已归档").props.onClick();
    if (changed === "source") sourceSelect(f.render()).props.onChange("later");
    if (changed === "revision") {
      f.render({ sessions: { ...sourcePage, sourceRulesRevision: "rules-2" } });
      f.render({ sessions: sourcePage });
    }
    if (changed === "clear") button(f.render(), "取消全部选择").props.onClick();
    pending.resolve({ ...sourcePage, sessions: [firstSourceRow] });
    await flushActions();
    assert.equal(button(f.render(), "删除已选 (0)").props.disabled, true);
  });
}

test("rules drawer validates exact matches, suggests seen raw values, and keeps the draft on failed save", async () => {
  const pending = deferred<object>();
  const calls: unknown[] = [];
  let saved = 0;
  let closed = 0;
  const retained = { field: "source", value: rawSource, label: "same label" };
  const f = fixture({ rules: [retained], expectedRevision: "settings-1", sourceGroups: sourceSummaries, sessions: [{ ...firstSourceRow, originator: "page-only-raw" }],
    onClose: () => { closed++; }, onSaved: () => { saved++; }, onSave: async (...args: unknown[]) => { calls.push(clone(args)); return calls.length === 1 ? pending.promise : { status: "ok" }; },
  }, { drawer: true });
  const footerButton = (tree: Tree, label: string) => button(tree.props.footer, label);
  const edit = (tree: Tree, tag: string, index: number, value: string) => nodes(tree).filter((node) => node.type === tag)[index].props.onChange({ currentTarget: { value } });
  const select = (tree: Tree, name: string, index: number) => nodes(tree).filter((node) => node.props.ariaLabel === name)[index];
  assert.equal(f.render().props.title, "会话来源分组规则");
  assert.ok(text(f.render()).includes("catalog description"));
  button(f.render(), "添加规则").props.onClick();
  edit(f.render(), "textarea", 1, " \n ");
  footerButton(f.render(), "保存规则").props.onClick();
  assert.ok(text(f.render()).includes("匹配原值不能为空。"));
  const originators = select(f.render(), "选择已见原值…", 1);
  assert.deepEqual(Array.from(originators.props.options, (option: any) => option.value), ["later-originator", "未知来源", "page-only-raw"]);
  originators.props.onChange("page-only-raw");
  assert.equal(nodes(f.render()).filter((node) => node.type === "textarea")[1].props.value, "page-only-raw");
  select(f.render(), "匹配字段", 1).props.onChange("source");
  select(f.render(), "选择已见原值…", 1).props.onChange(rawSource);
  footerButton(f.render(), "保存规则").props.onClick();
  assert.ok(text(f.render()).includes("不能重复匹配同一字段的同一原值。"));
  assert.equal(calls.length, 0);
  edit(f.render(), "textarea", 1, ` ${rawSource}`);
  edit(f.render(), "input", 1, retained.label);
  footerButton(f.render(), "保存规则").props.onClick();
  assert.equal(f.render().props.closeDisabled, true);
  assert.equal(footerButton(f.render(), "取消").props.disabled, true);
  assert.equal(footerButton(f.render(), "保存规则中…").props.disabled, true);
  const edited = { ...retained, value: ` ${rawSource}` };
  assert.deepEqual(calls, [[[retained, edited], "settings-1"]]);
  pending.resolve({ status: "source_rules_revision_conflict", message: "revision conflict" });
  await flushActions();
  const failed = f.render({ expectedRevision: "settings-2" });
  assert.equal(nodes(failed).find((node) => node.type === "CxBanner")?.props.detail, "revision conflict");
  assert.equal(nodes(failed).filter((node) => node.type === "textarea")[1].props.value, edited.value);
  assert.equal(saved, 0);
  const firstRemove = nodes(failed).find((node) => node.props["aria-label"] === "移除规则 1")!;
  firstRemove.props.onClick();
  footerButton(f.render(), "保存规则").props.onClick();
  await flushActions();
  assert.deepEqual(calls[1], [[edited], "settings-1"]);
  assert.equal(saved, 1);
  footerButton(f.render(), "取消").props.onClick();
  assert.equal(closed, 1);
});

test("after rules are saved, the page closes the drawer, clears selection, and requests page zero without deleting", async () => {
  const offsets: number[] = [];
  const noDeletes = () => assert.fail("unexpected delete");
  const f = fixture({ sessions: { ...sourcePage, offset: 50 }, settingsRevision: "settings-1", onRefresh: async (offset: number) => { offsets.push(offset); }, onDelete: noDeletes, onDeleteMany: noDeletes });
  button(f.render(), "选择多个…").props.onClick();
  button(f.render(), "全选当前列表").props.onClick();
  button(f.render(), "会话来源分组规则").props.onClick();
  const drawer = nodes(f.render()).find((node) => node.type === "SessionSourceRulesDrawer")!;
  assert.equal(drawer.props.expectedRevision, "settings-1");
  drawer.props.onSaved();
  await flushActions();
  assert.equal(nodes(f.render()).some((node) => node.type === "SessionSourceRulesDrawer"), false);
  assert.equal(button(f.render(), "删除已选 (0)").props.disabled, true);
  assert.deepEqual(offsets, [0]);
  assert.doesNotMatch(readSource("ProjectSessionPage.tsx") + readSource("SessionSourceRulesDrawer.tsx"), /自动清理|保留天数|保留数量|导入规则|导出规则|即将推出/);
});

test("App drops stale list results and syncs narrow rule saves into both settings states", async () => {
  const app = parseTsx("App.tsx");
  const component = app.statements.find((node): node is ts.FunctionDeclaration => ts.isFunctionDeclaration(node) && node.name?.text === "App")!;
  const exposure = ["localSessionFilter", "localSessionRequest", "updateLocalSessionFilter", "refreshLocalSessions", "listSourceGroupSessions", "saveSessionSourceRules"];
  const statements = component.body!.statements.filter((node) => ts.isVariableStatement(node) && node.declarationList.declarations.some((decl) => exposure.includes(decl.name.getText(app))));
  const calls: { command: string; args: any; result: ReturnType<typeof deferred<any>> }[] = [];
  const lists: unknown[] = [];
  let loaded = { settings: { revision: "settings-1", unchanged: true } };
  let form = { revision: "settings-1", unsaved: true };
  const context = vm.createContext({
    useRef: (current: unknown) => ({ current }), sameLocalSessionFilter, isSuccessStatus,
    run: (work: () => unknown) => work(), showResultNotice: () => {}, t: (value: string) => value,
    call: (command: string, args: unknown) => {
      assert.match(command, /^(list_local_sessions|list_source_group_sessions|save_session_source_rules)$/);
      const result = deferred<any>();
      calls.push({ command, args: clone(args), result });
      return result.promise;
    },
    setLocalSessions: (value: unknown) => lists.push(value),
    setSettings: (update: (previous: typeof loaded) => typeof loaded) => { loaded = update(loaded); },
    setSettingsForm: (update: (previous: typeof form) => typeof form) => { form = update(form); },
  });
  const api = vm.runInContext(transpile(`${statements.map((node) => node.getText(app)).join("\n")}\n({ ${exposure.join(",")} })`), context);
  const base = { query: "", archived: false };
  for (const filter of [{ ...base, query: "different" }, { ...base, archived: true }, { ...base, sourceGroupKey: "later" }]) {
    const stale = api.refreshLocalSessions(true, 0, base);
    assert.deepEqual(calls.at(-1)!.args.request, { offset: 0, limit: 50, query: "", archived: false, sourceGroupKey: null });
    api.updateLocalSessionFilter(filter);
    calls.at(-1)!.result.resolve(sourcePage);
    assert.equal(await stale, null);
  }
  assert.deepEqual(lists, []);
  const older = api.refreshLocalSessions(true, 50);
  const olderCall = calls.at(-1)!;
  const newer = api.refreshLocalSessions(true, 0);
  const newerCall = calls.at(-1)!;
  assert.equal(newerCall.args.request.sourceGroupKey, "later");
  newerCall.result.resolve(sourcePage);
  await newer;
  olderCall.result.resolve({ ...sourcePage, offset: 50 });
  assert.equal(await older, null);
  assert.deepEqual(lists, [sourcePage]);
  const groupRequest = { sourceGroupKey: "later", expectedSourceRulesRevision: "rules-1", query: "", archived: false, cwd: null };
  const group = api.listSourceGroupSessions(groupRequest);
  assert.deepEqual(calls.at(-1)!.args, { request: groupRequest });
  calls.at(-1)!.result.resolve(null);
  await group;
  const rules = [{ field: "originator", value: "later-originator", label: "Later" }];
  const failed = api.saveSessionSourceRules(rules, "settings-1");
  assert.deepEqual(calls.at(-1)!.args, { request: { rules, expectedRevision: "settings-1" } });
  calls.at(-1)!.result.resolve({ status: "source_rules_revision_conflict" });
  await failed;
  assert.equal(form.revision, "settings-1");
  assert.deepEqual(lists, [sourcePage]);
  const preSave = api.refreshLocalSessions(true, 50);
  const preSaveCall = calls.at(-1)!;
  const saved = api.saveSessionSourceRules(rules, "settings-1");
  calls.at(-1)!.result.resolve({ status: "ok", rules, sourceRulesRevision: "rules-2", settingsRevision: "settings-2" });
  await saved;
  preSaveCall.result.resolve(sourcePage);
  assert.equal(await preSave, null);
  assert.deepEqual(clone(loaded.settings), { revision: "settings-2", unchanged: true, sessionSourceRules: rules });
  assert.deepEqual(clone(form), { revision: "settings-2", unsaved: true, sessionSourceRules: rules });
  assert.deepEqual(lists, [sourcePage, null]);
});
