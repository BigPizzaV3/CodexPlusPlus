import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import { matchesManagementQuery, normalizeProjectPath, sessionArchiveFilter, sessionGroups, type ManagedSession } from "./management-model.ts";
import { relativeTime } from "./gateway-model.ts";

type Tree = { type: string; props: Record<string, any>; children: unknown[] };
const source = readFileSync(new URL("./ProjectSessionPage.tsx", import.meta.url), "utf8");
const file = ts.createSourceFile("ProjectSessionPage.tsx", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
const functions = file.statements.filter((node) => ts.isFunctionDeclaration(node));
const code = ts.transpileModule(functions.map((node) => node.getText(file).replace(/^export /, "")).join("\n"), {
  compilerOptions: { jsx: ts.JsxEmit.React, jsxFactory: "jsx", jsxFragmentFactory: "fragment", target: ts.ScriptTarget.ES2022 },
}).outputText;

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

function fixture(overrides: Record<string, any> = {}) {
  const slots: any[] = [];
  let cursor = 0;
  const jsx = (type: any, props: Record<string, any> | null, ...children: unknown[]): Tree => typeof type === "function"
    ? type({ ...props, children: children.length === 1 ? children[0] : children })
    : { type, props: props ?? {}, children };
  const context = vm.createContext({
    jsx, fragment: "fragment", matchesManagementQuery, sessionGroups, sessionArchiveFilter, relativeTime,
    t: (value: string) => value,
    tf: (value: string, args: unknown[]) => value.replace(/\{(\d+)\}/g, (_, index: string) => String(args[Number(index)])),
    useState: (initial: any) => {
      const index = cursor++;
      if (!(index in slots)) slots[index] = typeof initial === "function" ? initial() : initial;
      return [slots[index], (value: any) => { slots[index] = typeof value === "function" ? value(slots[index]) : value; }];
    },
    useMemo: (create: () => unknown) => create(),
    useEffect: () => {},
    useRef: (current: unknown) => ({ current }),
    Archive: "Archive", ArrowLeft: "ArrowLeft", ArrowRight: "ArrowRight", ChevronDown: "ChevronDown", Copy: "Copy", History: "History", Info: "Info",
    RefreshCw: "RefreshCw", Search: "Search", Trash2: "Trash2", Check: "Check", ManagementDrawer: "ManagementDrawer",
    FolderInput: "FolderInput", FolderSymlink: "FolderSymlink", SessionRelocateDrawer: "SessionRelocateDrawer",
    // 骨架组件（cx-layout）与顶栏挂载点在这里只当普通节点；搜索框是 CxToolbar 的 onQuery。
    TopbarActions: "TopbarActions", CxToolbar: "CxToolbar", CxCard: "CxCard", CxEmpty: "CxEmpty", CxLoading: "CxLoading", CxRow: "CxRow", CxBadge: "CxBadge", CxBanner: "CxBanner",
    ArchiveRestore: "ArchiveRestore", Loader2: "Loader2", SEARCH_DEBOUNCE_MS: 300,
    // 共用的 PageButton（从 ManagementPages 以 Button 导入）：渲染成普通 button。
    Button: ({ children, primary: _primary, danger: _danger, ...props }: Record<string, any>) => jsx("button", props, children),
    setTimeout, clearTimeout, navigator: { clipboard: { writeText: async () => {} } },
  });
  vm.runInContext(code, context);
  let props = {
    sessions: { sessions: [session("first", "/projects/alpha"), session("second", "/projects/beta")], totalCount: 4, hasMore: true, offset: 0, limit: 2 },
    onRefresh: async () => {}, onDelete: async () => true, onDeleteMany: async () => true,
    onArchiveMany: async () => true, onListProjectSessions: async () => [],
    onPickFolder: async () => null, onRelocated: async () => {}, ...overrides,
  };
  return { render: (update: Record<string, any> = {}) => { props = { ...props, ...update }; cursor = 0; return context.ProjectSessionPage(props) as Tree; } };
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
