import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import { matchesManagementQuery, normalizeProjectPath, sameLocalSessionFilter, sessionArchiveFilter, sessionGroups, sessionSourceGroups, sessionSourceRulePreview, sessionSourceRuleSeed, sessionSourceSuggestions, validateSessionSourceRules, type ListSourceGroupSessionsRequest, type LocalSessionFilter, type ManagedSession, type SessionSourceGroupSummary } from "./management-model.ts";
import { relativeTime } from "./gateway-model.ts";
import { sessionResumeCommand } from "./management-model.ts";
import { homePath } from "./lib/utils.ts";
import { EN_BACKEND, EN_PLAIN, EN_TEMPLATE } from "./i18n-en.ts";
import { TW_TEMPLATE } from "./i18n-zh-tw.ts";
import { readAppComponentSource } from "./app-source.test-helper.ts";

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
const retentionDrawerCode = componentCode("SessionRetentionDrawer.tsx");
const relocationDrawerCode = componentCode("SessionRelocateDrawer.tsx");
const sourceGroupsCode = componentCode("SessionSourceGroups.tsx");
const sourceManagementCode = componentCode("SessionSourceManagement.tsx");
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

function fixture(overrides: Record<string, any> = {}, options: { drawer?: "rules" | "retention" | "history" | "management" | "relocation"; pageEffects?: boolean; translate?: (text: string) => string; copy?: (text: string) => Promise<void>; invoke?: (command: string, args?: unknown) => Promise<unknown> } = {}) {
  const slots: any[] = [];
  const effects: Array<() => unknown> = [];
  let cursor = 0;
  const jsx = (type: any, props: Record<string, any> | null, ...children: unknown[]): Tree => typeof type === "function"
    ? type({ ...props, children: children.length === 1 ? children[0] : children })
    : { type, props: props ?? {}, children };
  const context = vm.createContext({
    jsx, fragment: "fragment", matchesManagementQuery, sessionGroups, sessionArchiveFilter, sessionResumeCommand, relativeTime, homePath,
    sameLocalSessionFilter, sessionSourceGroups, sessionSourceRulePreview, sessionSourceRuleSeed, sessionSourceSuggestions, validateSessionSourceRules, isSuccessStatus,
    t: options.translate ?? ((value: string) => value),
    tf: (value: string, args: unknown[]) => value.replace(/\{(\d+)\}/g, (_, index: string) => String(args[Number(index)])),
    useState: (initial: any) => {
      const index = cursor++;
      if (!(index in slots)) slots[index] = typeof initial === "function" ? initial() : initial;
      return [slots[index], (value: any) => { slots[index] = typeof value === "function" ? value(slots[index]) : value; }];
    },
    useEffect: (effect: () => unknown, deps?: unknown[]) => {
      const index = cursor++;
      if (!options.drawer && !options.pageEffects) return;
      const previous = slots[index];
      if (deps && previous?.deps && deps.length === previous.deps.length && deps.every((value, i) => Object.is(value, previous.deps[i]))) return;
      effects.push(() => {
        previous?.cleanup?.();
        slots[index] = { deps, cleanup: effect() };
      });
    },
    useCallback: (callback: unknown) => callback,
    useRef: (current: unknown) => {
      const index = cursor++;
      if (!(index in slots)) slots[index] = { current };
      return slots[index];
    },
    useId: () => "rules-id",
    Archive: "Archive", ArrowLeft: "ArrowLeft", ArrowRight: "ArrowRight", ChevronDown: "ChevronDown", Copy: "Copy", History: "History", Info: "Info",
    RefreshCw: "RefreshCw", Search: "Search", Trash2: "Trash2", Check: "Check", ManagementDrawer: "ManagementDrawer",
    FolderInput: "FolderInput", FolderSymlink: "FolderSymlink", SessionRelocateDrawer: "SessionRelocateDrawer",
    AppSelect: "AppSelect", SlidersHorizontal: "SlidersHorizontal", Plus: "Plus", Save: "Save", Undo2: "Undo2",
    ChevronsUpDown: "ChevronsUpDown", ChevronsDownUp: "ChevronsDownUp", ChevronRight: "ChevronRight", ListFilter: "ListFilter", X: "X",
    Pencil: "Pencil", Filter: "Filter", Menu: "Menu", MenuItem: "MenuItem", MenuSeparator: "MenuSeparator",
    onTabListKeyDown: () => {},
    Switch: ({ on, label, onToggle, disabled }: Record<string, any>) => jsx("button", { role: "switch", "aria-checked": on, "aria-label": label, disabled, onClick: onToggle }),
    invoke: options.invoke,
    // 骨架组件（cx-layout）与顶栏挂载点在这里只当普通节点；搜索框是 CxToolbar 的 onQuery。
    TopbarActions: "TopbarActions", CxToolbar: "CxToolbar", CxCard: "CxCard", CxEmpty: "CxEmpty", CxLoading: "CxLoading", CxRow: "CxRow", CxBadge: "CxBadge", CxBanner: "CxBanner",
    ArchiveRestore: "ArchiveRestore", Loader2: "Loader2", SEARCH_DEBOUNCE_MS: 300, SOURCE_PAGE_SIZE: 8, SOURCE_PAGE_CONCURRENCY: 4,
    // 共用的 PageButton（从 ManagementPages 以 Button 导入）：渲染成普通 button。
    Button: ({ children, primary: _primary, danger: _danger, ...props }: Record<string, any>) => jsx("button", props, children),
    setTimeout, clearTimeout, navigator: { clipboard: { writeText: options.copy ?? (async () => {}) } },
  });
  context.PageButton = context.Button;
  vm.runInContext(sourceGroupsCode, context);
  context.SessionSourceManagement = "SessionSourceManagement";
  context.SessionSourceRulesDrawer = "SessionSourceRulesDrawer";
  context.SessionRetentionDrawer = "SessionRetentionDrawer";
  context.SessionRetentionHistory = "SessionRetentionHistory";
  const component = options.drawer === "relocation" ? "SessionRelocateDrawer"
    : options.drawer === "management" ? "SessionSourceManagement" : options.drawer === "rules" ? "SessionSourceRulesDrawer"
    : options.drawer === "retention" ? "SessionRetentionDrawer" : options.drawer === "history" ? "SessionRetentionHistory" : "ProjectSessionPage";
  vm.runInContext(options.drawer === "relocation" ? relocationDrawerCode
    : options.drawer === "management" ? sourceManagementCode : options.drawer === "rules" ? ruleDrawerCode : options.drawer ? retentionDrawerCode : code, context);
  const onDraftState = () => {};
  let props = {
    sessions: { sessions: [session("first", "/projects/alpha"), session("second", "/projects/beta")], totalCount: 4, hasMore: true, offset: 0, limit: 2 },
    onRefresh: async () => {}, onFilterChange: () => {}, onDelete: async () => true, onDeleteMany: async () => true,
    onArchiveMany: async () => true, onListProjectSessions: async () => [],
    onPickFolder: async () => null, onRelocated: async () => {},
    sourceRules: [], retentionPolicies: [], onListSourceGroupSessions: async () => null, onSaveSourceRules: async () => null,
    onListSourcePage: async () => ({ status: "failed", message: "" }),
    onDraftState, onBusy: onDraftState, confirmDiscard: (action: () => void) => action(),
    rules: [], policies: [],
    ...overrides,
  };
  return { render: (update: Record<string, any> = {}) => {
    props = { ...props, ...update };
    cursor = 0;
    const tree = context[component](props) as Tree;
    effects.splice(0).forEach((effect) => effect());
    return tree;
  }, compactSessionSource: context.compactSessionSource as (value: string) => string };
}

function session(id: string, cwd: string): ManagedSession {
  return { id, title: id, cwd, modelProvider: "custom", archived: false, updatedAtMs: 1, rolloutPath: "", dbPath: "" };
}

test("恢复命令按字面量进入含变量和单引号的目录，失败时不执行 Agent", { skip: process.platform === "win32" }, () => {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "session-resume-")));
  const project = join(root, "plan$Q1 a'b `pwd`");
  mkdirSync(project);
  try {
    for (const agent of ["codex", "claude", "grok"] as const) {
      const script = `${agent}() { pwd; }\n${sessionResumeCommand(agent, "test-id", project, false)}`;
      assert.equal(execFileSync("/bin/sh", ["-c", script], { cwd: root, env: {}, encoding: "utf8" }).trim(), project);
      const missing = sessionResumeCommand(agent, "test-id", join(root, "absent"), false);
      assert.throws(() => execFileSync("/bin/sh", ["-c", `${agent}() { pwd; }\n${missing}`], { cwd: root, env: {}, stdio: "pipe" }));
    }
  } finally {
    rmdirSync(project);
    rmdirSync(root);
  }
});

test("PowerShell 恢复命令保留通配符、变量和目录中的单引号", () => {
  assert.equal(sessionResumeCommand("codex", "test-id", "D:\\[a]'$Q1", true),
    "if (Set-Location -LiteralPath 'D:\\[a]''$Q1' -PassThru) { codex resume test-id }");
});

const flushActions = () => new Promise<void>((resolve) => setImmediate(resolve));

test("重新定位已完成会话移动后，保留原映射重新检查并只补写项目目录", async () => {
  const request = { kind: "remap", from: "/old/project", to: "/new/project" };
  const notices: unknown[] = [];
  let moved = false;
  const f = fixture({ request, onDone: (message: string, ok: boolean) => notices.push([message, ok]) }, {
    drawer: "relocation",
    invoke: async (command, args) => {
      const snapshotSha256 = moved ? "roots-only" : "with-session";
      if (command === "preview_session_relocation") {
        assert.deepEqual(structuredClone(args), { request });
        return {
          status: "ok", targetExists: true, codexRunning: false, skipped: [], snapshotSha256,
          projectRoots: [{ oldPath: request.from, newPath: request.to }],
          items: moved ? [] : [{ threadId: "one", oldCwd: request.from, newCwd: request.to }],
        };
      }
      assert.equal(command, "apply_session_relocation");
      assert.deepEqual(structuredClone(args), { request, snapshotSha256 });
      if (moved) return { status: "ok", message: "目录已更新" };
      moved = true;
      return { status: "failed", message: "项目根更新失败" };
    },
  });
  f.render();
  await flushActions();
  button(f.render().props.footer, "确认移动 1 个会话").props.onClick();
  await flushActions();
  const partial = f.render();
  assert.match(text(partial), /项目根更新失败/);
  assert.equal(button(partial.props.footer, "确认移动 0 个会话").props.disabled, true);
  button(partial.props.footer, "重新检查").props.onClick();
  f.render();
  await flushActions();
  const retry = button(f.render().props.footer, "仅更新项目目录");
  assert.equal(retry.props.disabled, false);
  retry.props.onClick();
  await flushActions();
  assert.deepEqual(notices, [["项目根更新失败", false], ["目录已更新", true]]);
});

test("relocation confirms only the displayed snapshot and can retry hints or the backup alone", async () => {
  const request = { kind: "remap", from: "/old", to: "/new" };
  const applied: unknown[] = [];
  let checks = 0;
  const f = fixture({ request, onDone: () => {} }, {
    drawer: "relocation",
    invoke: async (command, args) => {
      if (command === "preview_session_relocation") {
        checks += 1;
        return {
          status: "ok", items: [], projectRoots: [], skipped: [], targetExists: true, codexRunning: false,
          globalHints: checks === 1 ? 2 : 0, backupPending: checks === 2, snapshotSha256: `plan-${checks}`,
        };
      }
      assert.equal(command, "apply_session_relocation");
      applied.push(JSON.parse(JSON.stringify(args)));
      return { status: "failed", message: "请重新检查" };
    },
  });
  f.render();
  for (const message of ["将更新 2 处项目路径提示。", "将补写 Codex 全局状态备份。"]) {
    await flushActions();
    let tree = f.render();
    assert.ok(text(tree).includes(message));
    const repair = button(tree.props.footer, "修复项目记录");
    assert.equal(repair.props.disabled, false);
    repair.props.onClick();
    await flushActions();
    tree = f.render();
    assert.ok(text(tree).includes("请重新检查"));
    assert.equal(button(tree.props.footer, "确认移动 0 个会话").props.disabled, true);
    button(tree.props.footer, "重新检查").props.onClick();
    f.render();
  }
  await flushActions();
  assert.equal(button(f.render().props.footer, "确认移动 0 个会话").props.disabled, true);
  assert.deepEqual(applied, [{ request, snapshotSha256: "plan-1" }, { request, snapshotSha256: "plan-2" }]);
});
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

test("独立库会话可查看，单删、当前列表和整项目选择只操作受管会话", async () => {
  const independent = { ...session("copy", "/project"), dbPath: "/fixture/extra.db", readOnly: true };
  const sessions = [independent, session("owned", "/project")];
  const deleted: string[] = [];
  const f = fixture({
    sessions: { sessions, totalCount: 2, hasMore: false, offset: 0, limit: 50 },
    onListProjectSessions: async () => sessions,
    onDelete: async (row: ManagedSession) => { deleted.push(row.id); return true; },
    onDeleteMany: async (rows: ManagedSession[]) => { deleted.push(...rows.map((row) => row.id)); return true; },
  });
  const tree = f.render();
  const remove = nodes(tree).find((node) => node.props["aria-label"] === "删除会话：copy");
  assert.equal(remove?.props.disabled, true);
  remove!.props.onClick();
  button(tree, "选择多个…").props.onClick();
  for (const action of ["全选当前列表", "全选项目"]) {
    button(f.render(), action).props.onClick();
    await flushActions();
    button(f.render(), "删除已选 (1)").props.onClick();
    await flushActions();
  }
  assert.deepEqual(deleted, ["owned", "owned"]);
});

test("只有一页时保留会话总数，隐藏无法使用的翻页按钮", () => {
  const tree = fixture({ sessions: { sessions: [session("only", "/projects")], totalCount: 1, hasMore: false, offset: 0, limit: 50 } }).render();
  const footer = nodes(tree).find((node) => node.props.className === "cx-session-pagination");
  assert.equal(text(footer), "共 1 个会话");
  assert.ok(!nodes(footer).some((node) => node.type === "button"));
});

test("会话翻页只在新页加载成功后回到首组，普通刷新保留位置", async () => {
  const screen = { scrollTop: 980 };
  let focused = 0;
  const f = fixture({}, { pageEffects: true });
  const first = f.render();
  first.props.ref.current = {
    closest: () => screen,
    querySelector: () => ({ focus: () => focused++ }),
  };
  button(first, "下一页").props.onClick();
  assert.equal(button(f.render(), "下一页").props.disabled, true);
  assert.equal(screen.scrollTop, 980);
  await flushActions();
  const next = f.render({ sessions: { sessions: [session("third", "/projects/beta")], totalCount: 3, hasMore: false, offset: 2, limit: 2 } });
  assert.equal(screen.scrollTop, 0);
  assert.equal(focused, 1);
  screen.scrollTop = 340;
  button(next, "刷新").props.onClick();
  await flushActions();
  f.render();
  assert.equal(screen.scrollTop, 340);
  assert.equal(focused, 1);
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
  drawer(tree)!.props.onDone("项目根更新失败", false); await flushActions();
  tree = f.render({ sessions: { sessions: [session("first", "/moved/alpha")], totalCount: 1, hasMore: false, offset: 0, limit: 2 } });
  assert.deepEqual(request(tree), { kind: "remap", from: "/projects/alpha", to: "/moved/alpha" });
  drawer(tree)!.props.onClose();
  assert.equal(drawer(f.render({ sessions: { sessions: [session("first", "/projects/alpha"), session("second", "/projects/beta")], totalCount: 2, hasMore: false, offset: 0, limit: 2 } })), undefined);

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
  assert.deepEqual(request(tree), { kind: "move", threadIds: ["first", "second"], to: "/moved/alpha" });
  assert.equal(button(tree, "删除已选 (2)").props.disabled, false, "失败时保留选择");
  drawer(f.render())!.props.onDone("已移动", true); await flushActions();
  assert.equal(drawer(f.render()), undefined);
  assert.equal(button(f.render(), "删除已选 (0)").props.disabled, true);
  assert.deepEqual(notices, [["项目根更新失败", false], ["没改成", false], ["已移动", true]]);
  assert.equal(titles.length, 3);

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
  const pending = fixture({ sessions: { sessions: [session("first", "/a")], query: "", archived: false, totalCount: 1, hasMore: false, offset: 0, limit: 2 } });
  nodes(pending.render()).find((node) => node.type === "CxToolbar")!.props.onQuery("second");
  assert.equal(loadingLabel(pending.render()), "正在读取会话…");
  button(pending.render(), "已归档").props.onClick();
  assert.equal(loadingLabel(pending.render()), "正在读取会话…");
  assert.equal(nodes(pending.render()).some((node) => node.type === "CxRow"), false);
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
const sourceSelect = (tree: Tree) => queryControl(tree).props.searchActions as Tree;
const queryControl = (tree: Tree) => nodes(tree).find((node) => node.type === "CxToolbar")!;
const sourceHeaders = (tree: Tree) => nodes(tree).filter((node) => node.props.className === "cx-session-group-head" && node.props["data-mode"] === "source");
const sourceOptions = (tree: Tree) => Array.from(sourceSelect(tree).props.options as { value: string; label: unknown; hint?: unknown }[]);
const clone = (value: unknown) => JSON.parse(JSON.stringify(value));
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}

function manualDeleteFixture(result: object | null, confirmation: boolean | Promise<boolean> = true, refreshFails = false, undoResults: object[] = []) {
  const app = ts.createSourceFile("App.tsx", readAppComponentSource(), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  const component = app.statements.find((node): node is ts.FunctionDeclaration => ts.isFunctionDeclaration(node) && node.name?.text === "App")!;
  const handlers = ["requestDeleteLocalSession", "undoDeleteLocalSessions", "undoDeleteAction", "deleteLocalSession", "deleteLocalSessions", "archiveLocalSessions"];
  const statements = component.body!.statements.filter((node) => ts.isVariableStatement(node) && node.declarationList.declarations.some((decl) => handlers.includes(decl.name.getText(app))));
  const helpers = [parseTsx("app-support.ts"), parseTsx("session-list-cache.ts")].flatMap((file) => file.statements.filter(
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
    refreshChangedSessions: async () => {
      if (!refreshFails) return;
      const error = { title: "会话管理", message: "refresh failed", status: "failed" };
      notices.push(error);
      return error;
    },
    run: async (work: () => Promise<unknown>) => work().catch(() => null),
    stringifyError: String,
    call: async (command: string, args: unknown) => {
      calls.push({ command, args: clone(args) });
      const response = command === "undo_delete_local_sessions"
        ? undoResults.shift() ?? { status: "undone", message: "restored" }
        : result;
      if (response instanceof Error) throw response;
      return response;
    },
    showNotice: (title: string, message: string, status: string, action?: (typeof notices)[number]["action"]) => {
      notices.push({ title, message, status, action });
    },
  });
  const api = vm.runInContext(transpile([
    ...helpers, ...statements.map((node) => node.getText(app)), "({ deleteLocalSession, deleteLocalSessions, archiveLocalSessions })",
  ].join("\n")), context) as {
    deleteLocalSession: (row: ManagedSession) => Promise<boolean>;
    deleteLocalSessions: (rows: ManagedSession[]) => Promise<boolean | string[]>;
    archiveLocalSessions: (rows: ManagedSession[], archived: boolean) => Promise<boolean | string[]>;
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

for (const operation of ["delete", "archive"] as const) {
  for (const [outcome, result, retained] of [
    ["rejected", new Error("ipc"), 2],
    ["no response", null, 2],
    ["all failed", { status: "failed", succeeded: 0, failed: 2 }, 2],
    ["partial", { status: "ok", succeeded: 1, failed: 1, succeededIds: ["first"],
      results: [{ sessionId: "first", deleted: true }, { sessionId: "off-page", deleted: false }] }, 1],
    ["success", { status: "ok", succeeded: 2, failed: 0 }, 0],
  ] as const) {
    test("batch " + operation + " preserves cross-page failures on " + outcome, async () => {
      const api = manualDeleteFixture(result);
      const page = fixture({
        onListProjectSessions: async (cwd: string) => [session("first", cwd), session("off-page", cwd)],
        onDeleteMany: api.deleteLocalSessions,
        onArchiveMany: api.archiveLocalSessions,
      });
      button(page.render(), "选择多个…").props.onClick();
      const group = nodes(page.render()).find((node) => node.props.className === "cx-session-group-head" && text(node).includes("/projects/alpha"))!;
      button(group, "全选项目").props.onClick();
      await flushActions();
      button(page.render(), operation === "delete" ? "删除已选 (2)" : "归档已选").props.onClick();
      await flushActions();
      const buttonAfter = button(page.render(), "删除已选 (" + retained + ")");
      assert.equal(buttonAfter.props.disabled, retained === 0);
      if (retained === 1) {
        buttonAfter.props.onClick();
        await flushActions();
        const args = api.calls.at(-1)?.args as { request: { sessions: { sessionId: string }[] } };
        assert.deepEqual(args.request.sessions.map((row) => row.sessionId), ["off-page"]);
      }
    });
  }
}

for (const refreshFails of [false, true]) {
  test(`manual undo offers the same token after a business error and rejected IPC (refreshFails=${refreshFails})`, async () => {
    const api = manualDeleteFixture({ status: "partial", undo_token: "retry", message: "partial" },
      true, refreshFails, [{ status: "failed", message: "busy" }, new Error("ipc")]);
    await api.deleteLocalSession(firstSourceRow);
    for (let attempt = 0; attempt < 3; attempt++) {
      api.notices.at(-1)!.action!.run();
      await flushActions();
      assert.deepEqual(api.calls.at(-1)?.args, { token: "retry" });
    }
    assert.equal(api.notices.at(-1)?.action, undefined);
    assert.equal(api.notices.at(-1)?.status, refreshFails ? "failed" : "ok");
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
  const f = fixture({ sessions: sourcePage, settingsRevision: "settings-1" }, { translate: (value) => value === "未知来源" ? "Unknown source" : value, copy: async (value) => { copied.push(value); } });
  assert.equal(button(f.render(), "按项目").props["aria-pressed"], true);
  button(f.render(), "按来源").props.onClick();
  const tree = f.render();
  const headers = sourceHeaders(tree);
  assert.deepEqual(headers.map((header) => text(nodes(header).find((node) => node.type === "strong"))), ["未知来源", "未知来源", "Unknown source", "later-originator"]);
  assert.ok(text(headers[0]).includes("来源类型规则6"));
  assert.ok(text(headers[1]).includes("发起方规则1"));
  assert.ok(!text(headers[2]).includes(" = "));
  assert.ok(!text(tree).includes(rawSource));
  assert.ok(headers.every((header) => nodes(header).find((node) => node.props.className === "cx-session-group-toggle")?.props["aria-expanded"] === false));
  const options = sourceOptions(tree);
  assert.deepEqual(options.map((option) => option.value), ["", "source-rule", "originator-rule", "unknown", "later"]);
  assert.equal(options[0].label, "全部来源");
  assert.equal(text(options[3].label), "Unknown source · 1");
  assert.equal(text(options[4].hint), "Later display");
  const firstMenu = nodes(headers[0]).find((node) => node.type === "Menu")!;
  nodes(firstMenu).find((node) => node.type === "MenuItem" && text(node) === "复制原始标识")!.props.onClick();
  await flushActions();
  assert.deepEqual(copied, [`Source = ${rawSource}`]);
  nodes(firstMenu).find((node) => node.type === "MenuItem" && text(node) === "查看来源详情")!.props.onClick();
  const manager = nodes(f.render()).find((node) => node.type === "SessionSourceManagement")!;
  assert.equal(manager.props.initialTarget.detail, true);
  assert.equal(manager.props.initialTarget.group.ruleValue, rawSource);
  manager.props.onClose();
  button(f.render(), "按项目").props.onClick();
  const project = f.render();
  nodes(project).find((node) => node.type === "CxRow" && node.props.title === "first")!.props.onClick();
  const detail = nodes(f.render()).find((node) => node.type === "ManagementDrawer")!;
  const values = nodes(detail).filter((node) => node.props.className === "mg-session-source-value");
  assert.deepEqual(values.map(text), [rawSource, "—"]);
  button(detail, "复制 Source").props.onClick();
  await flushActions();
  assert.deepEqual(copied, [`Source = ${rawSource}`, rawSource]);
  detail.props.onClose();
  nodes(f.render()).find((node) => node.type === "CxRow" && node.props.title === "third")!.props.onClick();
  const unknown = nodes(f.render()).find((node) => node.type === "ManagementDrawer")!;
  assert.deepEqual(nodes(unknown).filter((node) => node.type === "dd").slice(-2).map(text), ["—", "—"]);
});

test("source display shortens known structured values and rejects arbitrary JSON property names", () => {
  const short = fixture().compactSessionSource;
  assert.equal(short('{"subagent":{"other":"guardian"}}'), "Guardian");
  assert.equal(short('subagent: {"other":"guardian"}'), "Guardian");
  assert.equal(short("subagent: guardian"), "Guardian");
  assert.equal(short('{"constructor":"not a source label"}'), "结构化来源");
  assert.equal(short('{"__proto__":{"other":"not a source label"}}'), "结构化来源");
  assert.equal(Array.from(short(JSON.stringify({ custom: "𠮷".repeat(100) }))).length, 48);
});

test("source pages load on expansion, keep local fold state, and ignore an obsolete group response", async () => {
  const obsolete = deferred<Omit<typeof sourcePage, "sessions" | "sourceGroupKey"> & { sessions: ManagedSession[]; sourceGroupKey: string }>();
  const requests: unknown[] = [];
  const f = fixture({
    sessions: sourcePage, onListSourcePage: async (offset: number, limit: number, filter: LocalSessionFilter) => {
      requests.push(clone({ offset, limit, filter }));
      if (filter.sourceGroupKey === "later" && !filter.query) return obsolete.promise;
      const rows = filter.query ? [session("new match", "")] : offset ? [session("next row", "")] : [firstSourceRow];
      return { ...sourcePage, ...filter, offset, limit, sessions: rows, hasMore: !filter.query && offset === 0 };
    },
  }, { pageEffects: true });
  const toggle = (index: number) => nodes(sourceHeaders(f.render())[index]).find((node) => node.props.className === "cx-session-group-toggle")!;
  const rows = () => nodes(f.render()).filter((node) => node.type === "CxRow").map((node) => node.props.title);
  button(f.render(), "按来源").props.onClick();
  f.render();
  assert.equal(requests.length, 0);
  toggle(0).props.onClick();
  f.render(); await flushActions();
  assert.deepEqual(rows(), ["first"]);
  button(f.render(), "加载更多 · 已显示 1 / 6").props.onClick();
  await flushActions();
  assert.deepEqual(rows(), ["first", "next row"]);
  assert.deepEqual(requests.slice(0, 2), [0, 8].map((offset) => ({ offset, limit: 8, filter: { query: "", archived: false, sourceGroupKey: "source-rule" } })));
  toggle(3).props.onClick();
  f.render();
  queryControl(f.render()).props.onQuery("new");
  f.render({ sessions: { ...sourcePage, query: "new", sourceGroups: [sourceSummaries[3]] } });
  await flushActions();
  assert.deepEqual(rows(), ["new match"]);
  obsolete.resolve({ ...sourcePage, sourceGroupKey: "later", sessions: [session("obsolete result", "")] });
  await flushActions();
  assert.deepEqual(rows(), ["new match"]);
  queryControl(f.render()).props.onQuery("");
  f.render({ sessions: sourcePage });
  assert.equal(toggle(0).props["aria-expanded"], true);
  assert.equal(toggle(3).props["aria-expanded"], true);
  assert.equal(toggle(2).props["aria-expanded"], false);
  button(f.render(), "全部折叠").props.onClick();
  assert.ok(sourceHeaders(f.render()).every((header) => nodes(header).find((node) => node.props.className === "cx-session-group-toggle")?.props["aria-expanded"] === false));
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

test("会话总数和清空索引确认在英文和繁中模板中保留条数", () => {
  for (const key of ["共 {0} 个会话", "将从临时索引移除全部 {0} 条会话，云端对话会保留。"]) {
    assert.match(EN_TEMPLATE[key], /\{0\}/);
    assert.match(TW_TEMPLATE[key], /\{0\}/);
  }
});

test("source view and rules drawer resolve English labels and interpolated strings", () => {
  for (const key of ["按来源", "未知来源", "会话来源分组规则", "全部来源", "此来源组没有匹配的会话", "未能完整读取来源组，保留原有选择", "全选此来源组", "未能保存规则，草稿仍保留。", "匹配原值不能为空。", "不能重复匹配同一字段的同一原值。"]) {
    assert.ok(EN_PLAIN[key], key);
  }
  for (const key of ["{0} 个来源组 · {1} 个会话", "复制 {0}", "编辑规则 {0}", "移除规则 {0}"]) {
    assert.ok(EN_TEMPLATE[key], key);
  }
});

test("a missing list response after rules save offers retry rather than spinning indefinitely", async () => {
  const f = fixture({ sessions: sourcePage, settingsRevision: "settings-1", onRefresh: async () => null });
  button(f.render(), "来源管理").props.onClick();
  nodes(f.render()).find((node) => node.type === "SessionSourceManagement")!.props.onRulesSaved({ rules: [] });
  await flushActions();
  const empty = nodes(f.render({ sessions: null })).find((node) => node.type === "CxEmpty");
  assert.equal(empty?.props.title, "读取会话失败");
  assert.ok(button(empty, "刷新"));
});

test("服务端失败返回空筛选时结束加载，显示一次错误并允许刷新", () => {
  const f = fixture({
    initialFilter: { query: "project", archived: false },
    sessions: { ...sourcePage, status: "failed", message: "会话数据库暂不可用", sessions: [], query: "", archived: null, sourceGroups: [] },
  });
  const tree = f.render();
  const rows = nodes(tree);
  assert.equal(rows.find((node) => node.type === "CxEmpty")?.props.detail, "会话数据库暂不可用");
  assert.ok(!rows.some((node) => node.type === "CxLoading" || node.props.title === "部分会话读取失败"));
  assert.ok(button(tree, "刷新"));
});

test("会话首次读取中断时展示具体原因，重试时恢复加载状态", () => {
  const f = fixture({ sessions: null, readError: "服务暂时不可用" });
  const tree = f.render();
  const empty = nodes(tree).find((node) => node.type === "CxEmpty");
  assert.equal(empty?.props.title, "读取会话失败");
  assert.equal(empty?.props.detail, "服务暂时不可用");
  assert.ok(button(empty, "刷新"));
  assert.ok(nodes(f.render({ readError: "" })).some((node) => node.type === "CxLoading"));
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
  assert.equal(button(f.render(), "全选已加载会话").props.disabled, true);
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
  const retained = { field: "source", value: rawSource, label: "same label" };
  const f = fixture({ rules: [retained], expectedRevision: "settings-1", sourceGroups: sourceSummaries, sessions: [{ ...firstSourceRow, originator: "page-only-raw" }],
    onSaved: () => { saved++; }, onSave: async (...args: unknown[]) => {
      calls.push(clone(args));
      return calls.length === 1 ? pending.promise : { status: "ok", settingsRevision: "settings-3", sourceRulesRevision: "rules-2" };
    },
  }, { drawer: "rules" });
  const edit = (tree: Tree, tag: string, value: string) => nodes(tree).find((node) => node.type === tag)!.props.onChange({ currentTarget: { value } });
  const select = (tree: Tree, name: string) => nodes(tree).find((node) => node.props.ariaLabel === name)!;
  const value = (tree: Tree) => nodes(tree).find((node) => node.type === "textarea")?.props.value;
  assert.ok(text(f.render()).includes("自定义规则"));
  button(f.render(), "添加规则").props.onClick();
  edit(f.render(), "textarea", " \n ");
  button(f.render(), "保存规则").props.onClick();
  assert.ok(text(f.render()).includes("匹配原值不能为空。"));
  const originators = select(f.render(), "选择已见原值…");
  assert.deepEqual(new Set(Array.from(originators.props.options, (option: any) => option.value)), new Set(["later-originator", "未知来源", "page-only-raw"]));
  originators.props.onChange("page-only-raw");
  assert.equal(value(f.render()), "page-only-raw");
  select(f.render(), "匹配字段").props.onChange("source");
  select(f.render(), "选择已见原值…").props.onChange(rawSource);
  button(f.render(), "保存规则").props.onClick();
  assert.ok(text(f.render()).includes("不能重复匹配同一字段的同一原值。"));
  assert.equal(calls.length, 0);
  edit(f.render(), "textarea", ` ${rawSource}`);
  edit(f.render(), "input", retained.label);
  button(f.render(), "保存规则").props.onClick();
  assert.equal(f.render().props["aria-busy"], true);
  assert.equal(button(f.render(), "取消").props.disabled, true);
  assert.equal(button(f.render(), "保存规则中…").props.disabled, true);
  const edited = { ...retained, value: ` ${rawSource}` };
  assert.deepEqual(calls, [[[retained, edited], "settings-1"]]);
  pending.resolve({ status: "source_rules_revision_conflict", message: "revision conflict" });
  await flushActions();
  const failed = f.render({ expectedRevision: "settings-2" });
  assert.equal(nodes(failed).find((node) => node.type === "CxBanner")?.props.detail, "revision conflict");
  assert.equal(value(failed), edited.value);
  assert.equal(saved, 0);
  assert.equal(button(failed, "保存规则").props.disabled, true);
  button(failed, "保存规则").props.onClick();
  assert.equal(calls.length, 1);
  button(failed, "取消").props.onClick();
  const firstRemove = nodes(f.render()).find((node) => node.props["aria-label"] === "移除规则 1")!;
  firstRemove.props.onClick();
  const confirm = nodes(f.render()).find((node) => node.props.modal === "confirm")!;
  assert.match(text(confirm), /Source = /);
  assert.ok(text(confirm).includes(rawSource));
  button(confirm.props.footer, "取消").props.onClick();
  assert.equal(calls.length, 1);
  firstRemove.props.onClick();
  button(nodes(f.render()).find((node) => node.props.modal === "confirm")!.props.footer, "移除规则").props.onClick();
  await flushActions();
  assert.deepEqual(calls[1], [[], "settings-2"]);
  assert.equal(saved, 1);
});

test("after rules are saved, the page keeps source management open, clears selection, and requests page zero without deleting", async () => {
  const offsets: number[] = [];
  const noDeletes = () => assert.fail("unexpected delete");
  const f = fixture({ sessions: { ...sourcePage, offset: 50 }, settingsRevision: "settings-1", onRefresh: async (offset: number) => { offsets.push(offset); }, onDelete: noDeletes, onDeleteMany: noDeletes });
  button(f.render(), "选择多个…").props.onClick();
  button(f.render(), "全选当前列表").props.onClick();
  button(f.render(), "来源管理").props.onClick();
  const drawer = nodes(f.render()).find((node) => node.type === "SessionSourceManagement")!;
  assert.equal(drawer.props.settingsRevision, "settings-1");
  drawer.props.onRulesSaved({ rules: [] });
  await flushActions();
  assert.equal(nodes(f.render()).some((node) => node.type === "SessionSourceManagement"), true);
  assert.equal(button(f.render(), "删除已选 (0)").props.disabled, true);
  assert.deepEqual(offsets, [0]);
});

test("source management tabs preserve drafts on cancel and open the chosen cleanup group", async () => {
  const f = fixture({
    initialTarget: { tab: "rules" }, sourceGroups: sourceSummaries, sessions: sourcePage.sessions, settingsRevision: "s1", sourceRulesRevision: "rules-1",
    onListSourcePage: async () => ({ ...sourcePage, archived: null }),
  }, { drawer: "management" });
  const pane = (name: string) => nodes(f.render()).find((node) => node.type === name)!;
  const checkTab = (label: string) => {
    const tab = button(f.render(), label);
    assert.equal(tab.props["aria-selected"], true);
    assert.equal(tab.props["data-active"], true);
    assert.equal(tab.props.tabIndex, 0);
  };
  await flushActions();
  checkTab("来源分组");
  pane("SessionSourceRulesDrawer").props.onDraftState(true, false);
  button(f.render(), "清理记录").props.onClick();
  const confirm = () => nodes(f.render()).find((node) => node.props.modal === "confirm")!;
  assert.equal(confirm().props.title, "放弃未保存的更改？");
  button(confirm().props.footer, "取消").props.onClick();
  checkTab("来源分组");
  pane("SessionSourceRulesDrawer").props.onRetention(sourceSummaries[3]);
  button(confirm().props.footer, "放弃更改").props.onClick();
  checkTab("自动清理");
  assert.equal(pane("SessionRetentionDrawer").props.initialGroup.key, "later");
  pane("SessionRetentionDrawer").props.onDraftState(false, true);
  assert.equal(button(f.render(), "清理记录").props.disabled, true);
});

test("starting a rule from a recognized source prefills its untouched values and estimates matches", () => {
  const group = sourceSummaries[3];
  const f = fixture({ expectedRevision: "s1", policies: [], sessions: [], sourceGroups: [group], catalogAvailable: true, initialGroup: group }, { drawer: "rules" });
  const value = () => nodes(f.render()).find((node) => node.type === "textarea")!.props.value;
  assert.equal(value(), group.originator);
  assert.match(text(f.render()), /已知至少匹配 1 个会话/);
  nodes(f.render()).find((node) => node.props.ariaLabel === "匹配字段")!.props.onChange("source");
  assert.equal(value(), group.source);
});

test("App drops stale list results and syncs narrow rule and retention saves into both settings states", async () => {
  const app = ts.createSourceFile("App.tsx", readAppComponentSource(), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  const component = app.statements.find((node): node is ts.FunctionDeclaration => ts.isFunctionDeclaration(node) && node.name?.text === "App")!;
  const exposure = ["localSessionFilter", "localSessionRequest", "pendingSessionSearch", "updateLocalSessionFilter", "refreshLocalSessions", "listSourceGroupSessions", "saveSessionSourceRules", "saveSessionRetentionPolicy", "listSessionSourcePage", "weixinSessionRequest", "refreshRecentWeixinSessions"];
  const statements = component.body!.statements.filter((node) => ts.isVariableStatement(node) && node.declarationList.declarations.some((decl) => exposure.includes(decl.name.getText(app))));
  const calls: { command: string; args: any; result: ReturnType<typeof deferred<any>> }[] = [];
  const lists: unknown[] = [];
  let recent: unknown;
  const notices: unknown[] = [];
  const readErrors: string[] = [];
  const policy = { groupKey: '["auto","cli",null]', enabled: true, olderThanDays: 30, keepLatestCount: null, includeArchived: false };
  const enabledPolicy = { ...policy, approvedRulesDigest: "rules-before" };
  const orphan = { ...enabledPolicy, groupKey: '["rule","originator","removed-originator"]' };
  const unaffected = { ...policy, enabled: false, groupKey: '["auto","app",null]' };
  const before = [enabledPolicy, orphan, unaffected];
  let loaded = { settings: { revision: "settings-1", unchanged: true, sessionRetentionPolicies: before } };
  let form = { revision: "settings-1", unsaved: true, sessionRetentionPolicies: before };
  const context = vm.createContext({
    useRef: (current: unknown) => ({ current }), sameLocalSessionFilter, isSuccessStatus,
    sessionsVisibleRef: { current: true }, stringifyError: String,
    setSessionReadError: (message: string) => readErrors.push(message),
    run: (work: () => unknown) => work(), showResultNotice: (_title: string, result: { message: string }) => notices.push(result.message), t: (value: string) => value,
    call: (command: string, args: unknown) => {
      assert.match(command, /^(list_local_sessions|list_source_group_sessions|save_session_source_rules|save_session_retention_policy)$/);
      const result = deferred<any>();
      calls.push({ command, args: clone(args), result });
      return result.promise;
    },
    setLocalSessions: (value: unknown) => lists.push(value),
    setRecentWeixinSessions: (value: unknown) => { recent = value; },
    setSettings: (update: (previous: typeof loaded) => typeof loaded) => { loaded = update(loaded); },
    setSettingsForm: (update: (previous: typeof form) => typeof form) => { form = update(form); },
  });
  const api = vm.runInContext(transpile(`${statements.map((node) => node.getText(app)).join("\n")}\n({ ${exposure.join(",")} })`), context);
  const base = { query: "", archived: false };
  for (const filter of [{ ...base, query: "different" }, { ...base, archived: true }, { ...base, sourceGroupKey: "later" }]) {
    const stale = api.refreshLocalSessions(true, 0, base);
    assert.deepEqual(calls.at(-1)!.args.request, { offset: 0, limit: 50, query: "", archived: false, sourceGroupKey: null });
    api.updateLocalSessionFilter(filter);
    assert.equal(api.pendingSessionSearch.current, true);
    calls.at(-1)!.result.resolve(sourcePage);
    assert.equal(await stale, null);
  }
  assert.deepEqual(lists, []);
  const older = api.refreshLocalSessions(true, 50);
  assert.equal(api.pendingSessionSearch.current, false);
  const olderCall = calls.at(-1)!;
  const newer = api.refreshLocalSessions(true, 0);
  const newerCall = calls.at(-1)!;
  assert.equal(newerCall.args.request.sourceGroupKey, "later");
  newerCall.result.resolve(sourcePage);
  await newer;
  olderCall.result.resolve({ ...sourcePage, offset: 50 });
  assert.equal(await older, null);
  assert.deepEqual(lists, [sourcePage]);
  const savedFilter = api.localSessionFilter.current;
  const weixinFirst = api.refreshRecentWeixinSessions();
  const firstCall = calls.at(-1)!;
  const weixinSecond = api.refreshRecentWeixinSessions();
  assert.deepEqual(calls.at(-1)!.args.request, { offset: 0, limit: 50, query: "", archived: false, sourceGroupKey: null });
  calls.at(-1)!.result.resolve(sourcePage);
  await weixinSecond;
  firstCall.result.resolve({ status: "ok", sessions: [] });
  await weixinFirst;
  assert.equal(recent, sourcePage.sessions);
  assert.equal(api.localSessionFilter.current, savedFilter);
  assert.deepEqual(lists, [sourcePage]);
  const obsoleteFailure = api.refreshLocalSessions(false);
  const obsoleteCall = calls.at(-1)!;
  const failedRead = api.refreshLocalSessions(false);
  calls.at(-1)!.result.resolve(Promise.reject("服务暂时不可用"));
  assert.equal(await failedRead, null);
  obsoleteCall.result.resolve(Promise.reject("更早的错误"));
  assert.equal(await obsoleteFailure, null);
  assert.equal(readErrors.at(-1), "服务暂时不可用");
  assert.deepEqual(notices, []);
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
  calls.at(-1)!.result.resolve({ status: "ok", rules, sourceRulesRevision: "rules-2", settingsRevision: "settings-2", disabledPolicyGroupKeys: [policy.groupKey, orphan.groupKey] });
  await saved;
  preSaveCall.result.resolve(sourcePage);
  assert.equal(await preSave, null);
  const sessionRetentionPolicies = [{ ...policy, enabled: false }, unaffected];
  assert.deepEqual(clone(loaded.settings), { revision: "settings-2", unchanged: true, sessionSourceRules: rules, sessionRetentionPolicies });
  assert.deepEqual(clone(form), { revision: "settings-2", unsaved: true, sessionSourceRules: rules, sessionRetentionPolicies });
  assert.deepEqual(lists, [sourcePage, null]);
  assert.match(String(notices.at(-1)), /匹配条件已更改.*自动停用.*再手动启用/);

  const failedPolicy = api.saveSessionRetentionPolicy(policy, "settings-2");
  assert.equal(calls.at(-1)!.command, "save_session_retention_policy");
  assert.deepEqual(calls.at(-1)!.args, { request: { policy, expectedRevision: "settings-2" } });
  calls.at(-1)!.result.resolve({ status: "failed", policies: [], settingsRevision: "" });
  await failedPolicy;
  assert.deepEqual(clone(form.sessionRetentionPolicies), sessionRetentionPolicies);
  assert.equal(loaded.settings.revision, "settings-2");
  const savedPolicy = api.saveSessionRetentionPolicy(policy, "settings-2");
  const policies = [{ ...policy, approvedRulesDigest: "backend-stamped" }, unaffected];
  calls.at(-1)!.result.resolve({ status: "ok", policies, settingsRevision: "settings-3" });
  await savedPolicy;
  assert.deepEqual(clone(loaded.settings), { revision: "settings-3", unchanged: true, sessionSourceRules: rules, sessionRetentionPolicies: policies });
  assert.deepEqual(clone(form), { revision: "settings-3", unsaved: true, sessionSourceRules: rules, sessionRetentionPolicies: policies });
});

const retentionCli = { key: '["auto","cli",null]', kind: "auto", label: "Codex CLI", source: "cli", count: 15 };
const retentionApp = { key: '["auto","app",null]', kind: "auto", label: "Desktop", source: "app", count: 20 };
const retentionUnknown = { key: '["unknown"]', kind: "unknown", label: "未知来源", count: 8 };
const healthyRetention = { status: "ok", message: "", running: false, records: [], protectedCount: 0 };

test("source management has one toolbar entry and refreshes the filtered list after undo", async () => {
  const offsets: unknown[] = [];
  const f = fixture({ sessions: sourcePage, settingsRevision: "settings-1", onRefresh: async (...args: unknown[]) => { offsets.push(args); } });
  const tree = f.render();
  const toolbar = nodes(tree).find((node) => node.type === "CxToolbar")!;
  assert.ok(!text(toolbar).includes("会话自动清理"));
  const top = nodes(tree).find((node) => node.type === "TopbarActions")!;
  assert.deepEqual(nodes(top).filter((node) => node.type === "button").map(text), ["来源管理", "刷新"]);
  button(top, "来源管理").props.onClick();
  const drawer = nodes(f.render()).find((node) => node.type === "SessionSourceManagement")!;
  assert.equal(drawer.props.settingsRevision, "settings-1");
  assert.deepEqual(drawer.props.sourceGroups, sourcePage.sourceGroups);
  await drawer.props.onRestored();
  assert.deepEqual(offsets, [[undefined, undefined]]);
  drawer.props.onClose();
  assert.ok(!nodes(f.render()).some((node) => node.type === "SessionSourceManagement"));
});

test("retention edits one group at a time, rejects invalid conditions and preserves failed edits", async () => {
  const calls: any[] = [];
  let discard: (() => void) | undefined;
  const savedOnly = { groupKey: '["auto","other",null]', enabled: true, olderThanDays: null, keepLatestCount: 3, includeArchived: true, approvedRulesDigest: "backend" };
  const bogusUnknown = { ...savedOnly, groupKey: retentionUnknown.key };
  const f = fixture({
    policies: [savedOnly, bogusUnknown], sourceGroups: [retentionCli, retentionApp, retentionUnknown], expectedRevision: "settings-1",
    initialGroup: retentionCli, confirmDiscard: (action: () => void) => { discard = action; },
    onSave: async (policy: object, expectedRevision: string) => {
      calls.push(clone({ policy, expectedRevision }));
      return calls.length === 1 ? { status: "failed", message: "revision conflict" }
        : { status: "ok", policies: [{ ...policy, approvedRulesDigest: "backend" }], settingsRevision: `saved-${calls.length}` };
    },
  }, { drawer: "retention", invoke: async () => healthyRetention });
  const card = () => nodes(f.render()).find((node) => node.type === "fieldset")!;
  const rows = () => nodes(f.render()).filter((node) => node.props.className === "mg-session-retention-row");
  const input = (field: number) => nodes(card()).filter((node) => node.type === "input")[field];
  const switches = (row: Tree) => nodes(row).find((node) => node.props.role === "switch")!;
  const edit = (field: number, value: string) => input(field).props.onChange({ currentTarget: { value } });
  const save = (label = "保存并启用") => button(card(), label);

  assert.equal(nodes(f.render()).filter((node) => node.type === "fieldset").length, 1);
  assert.match(text(f.render()), /未知来源受保护.*早于指定天数、且不在最近 N 个之内.*不会立即等量释放/);
  assert.match(text(rows()[0]), /Codex CLI.*cli/);
  assert.match(text(rows()[3]), /other.*保留最近 3 个.*当前列表未显示/);
  assert.equal(switches(rows()[2]).props.disabled, true);
  assert.equal(switches(rows()[2]).props["aria-checked"], false);
  assert.equal(switches(rows()[0]).props["aria-checked"], false);
  assert.equal(switches(card()).props["aria-checked"], false);
  switches(rows()[0]).props.onClick();
  assert.equal(switches(rows()[1]).props["aria-checked"], false);
  assert.equal(save().props.disabled, true);
  assert.match(text(card()), /至少设置一个保留条件/);
  for (const value of ["0", "-1", "1.5", "36501", "1e2"]) {
    edit(0, value);
    assert.equal(save().props.disabled, true);
    save().props.onClick();
    assert.match(text(card()), /天数须为/);
  }
  edit(0, "36500");
  for (const value of ["0", "-3", "3.2", "1000001"]) {
    edit(1, value);
    assert.equal(save().props.disabled, true);
    save().props.onClick();
    assert.match(text(card()), /保留数量须为/);
  }
  assert.deepEqual(calls, []);
  edit(1, "1000000");
  switches(card()).props.onClick();
  save().props.onClick();
  await flushActions();
  assert.match(text(f.render()), /revision conflict/);
  assert.equal(switches(rows()[0]).props["aria-checked"], true);
  assert.equal(input(0).props.value, "36500");
  assert.equal(input(1).props.value, "1000000");
  assert.equal(switches(card()).props["aria-checked"], true);
  f.render({ expectedRevision: "external-revision" });
  assert.equal(save().props.disabled, true);
  save().props.onClick();
  const both = { groupKey: retentionCli.key, enabled: true, olderThanDays: 36500, keepLatestCount: 1000000, includeArchived: true };
  assert.deepEqual(calls, [{ policy: both, expectedRevision: "settings-1" }]);
  switches(rows()[1]).props.onClick();
  assert.ok(discard);
  assert.equal(input(0).props.value, "36500", "switching groups does not discard before confirmation");
  discard();
  assert.equal(input(0).props.value, "");
  edit(0, "1");
  save().props.onClick();
  await flushActions();
  assert.deepEqual(calls[1], {
    policy: { groupKey: retentionApp.key, enabled: true, olderThanDays: 1, keepLatestCount: null, includeArchived: false },
    expectedRevision: "external-revision",
  });
  assert.match(text(f.render()), /已保存/);
  switches(rows()[3]).props.onClick();
  assert.equal(input(1).props.value, "3");
  save("确认停用").props.onClick();
  await flushActions();
  assert.deepEqual(calls[2], {
    policy: { groupKey: savedOnly.groupKey, enabled: false, olderThanDays: null, keepLatestCount: 3, includeArchived: true },
    expectedRevision: "external-revision",
  });
});

test("retention status distinguishes read errors, deferred sweeps, counts, and partial deletion", async () => {
  const replies = [
    { ...healthyRetention, status: "failed", stateError: "invalid retention state" },
    { ...healthyRetention, protectedCount: 4, deferredReason: "codex_not_idle", lastSweep: { status: "deferred", finishedAtMs: 1, deleted: 2, skipped: { first: 3, second: 5 }, failed: 1 } },
    { ...healthyRetention, lastSweep: { status: "partial", finishedAtMs: 2, deleted: 1, skipped: {}, failed: 1 }, records: [{ operationId: "op-partial", threadId: "partial-thread", status: "partial" }] },
    { ...healthyRetention, lastSweep: { status: "disabled", finishedAtMs: 3, deleted: 0, skipped: {}, failed: 0 } },
  ];
  const f = fixture({}, { drawer: "history", invoke: async (command, args) => {
    assert.equal(command, "get_session_retention_status");
    assert.equal(args, undefined);
    return replies.shift();
  } });
  assert.match(text(f.render()), /正在读取清理状态/);
  await flushActions();
  let tree = f.render();
  assert.equal(nodes(tree).find((node) => node.type === "CxBanner")?.props.detail, "invalid retention state");
  assert.doesNotMatch(text(tree), /暂无清理记录|尚无清理结果|受撤销保护的会话：0/);
  button(tree, "刷新状态").props.onClick(); await flushActions();
  tree = f.render();
  assert.match(text(tree), /上次清理：已延期.*删除 2 · 跳过 8 · 失败 1.*Codex 正在使用会话.*受撤销保护的会话：4/);
  button(tree, "刷新状态").props.onClick(); await flushActions();
  tree = f.render();
  assert.match(text(tree), /上次清理：部分完成.*部分完成.*partial-thread.*op-partial/);
  button(tree, "刷新状态").props.onClick(); await flushActions();
  assert.match(text(f.render()), /上次清理：未启用/);
  assert.equal(replies.length, 0);
});

test("undo requires a matching live inspection, reports each part, and refreshes after partial and complete restoration", async () => {
  const records = [
    { operationId: "op-old", threadId: "old-thread", status: "deleted", createdAtMs: 0 },
    { operationId: "op-new", threadId: "new-thread", status: "deleted", createdAtMs: Date.now() },
  ];
  let reads = 0; let refreshes = 0; let undoCalls = 0;
  let inspectionStatus = "missing";
  const f = fixture({ policies: [], sourceGroups: [], expectedRevision: "v1", onRestored: async () => { refreshes++; } }, {
    drawer: "history", invoke: async (command, args) => {
      if (command === "get_session_retention_status") {
        reads++;
        if (reads === 2) throw new Error("offline after undo");
        return { ...healthyRetention, records: records.map((record) => record.operationId === "op-old" && undoCalls
          ? { ...record, status: undoCalls === 1 ? "partial" : "restored" } : record) };
      }
      assert.deepEqual(clone(args), { request: { operationId: "op-old" } });
      if (command === "inspect_session_retention_undo") {
        return {
          status: "ok", message: "", operationId: "op-old", threadId: "old-thread", undoStatus: inspectionStatus,
          parts: [{ token: "part-1", dbPath: "state_5.sqlite", status: inspectionStatus, reason: `reason-${inspectionStatus}` }],
          canUndo: inspectionStatus === "available",
        };
      }
      assert.equal(command, "undo_session_retention");
      undoCalls++;
      return {
        status: undoCalls === 1 ? "failed" : "ok", message: undoCalls === 1 ? "restore not verified" : "会话已恢复。",
        operationId: "op-old", threadId: "old-thread", undoStatus: undoCalls === 1 ? "partial" : "alreadyRestored",
        parts: [{ token: "part-1", status: undoCalls === 1 ? "conflict" : "alreadyRestored", reason: undoCalls === 1 ? "unrestored rows" : undefined }],
        canUndo: undoCalls === 1,
      };
    },
  });
  const row = (id: string) => nodes(f.render()).find((node) => node.type === "li" && text(node).includes(`操作 ID：${id}`))!;
  const restoreButton = (id: string) => nodes(row(id)).find((node) => node.type === "button" && text(node) === "恢复会话");
  const confirmation = () => nodes(f.render()).find((node) => node.props.modal === "confirm")!;
  const inspect = () => button(row("op-old"), "检查备份").props.onClick();
  const restore = (confirm: boolean) => {
    button(row("op-old"), "恢复会话").props.onClick();
    assert.equal(confirmation().props.title, "恢复会话？");
    button(confirmation().props.footer, confirm ? "恢复会话" : "取消").props.onClick();
  };
  f.render(); await flushActions();
  assert.equal(restoreButton("op-new"), undefined);
  for (const [status, label] of [["missing", "备份缺失"], ["corrupt", "备份损坏"], ["conflict", "恢复冲突"]]) {
    inspectionStatus = status;
    inspect(); await flushActions();
    assert.ok(text(row("op-old")).includes(label));
    assert.ok(text(row("op-old")).includes(`reason-${status}`));
    assert.equal(restoreButton("op-old"), undefined);
  }
  assert.equal(undoCalls, 0);
  inspectionStatus = "available";
  inspect(); await flushActions();
  assert.equal(restoreButton("op-old")?.props.disabled, false, "old age does not veto verified backups");
  assert.equal(restoreButton("op-new"), undefined, "inspection does not authorize another record");
  restore(false);
  assert.equal(undoCalls, 0, "cancelling the confirmation does not restore");
  restore(true); await flushActions();
  assert.equal(refreshes, 1);
  assert.equal(reads, 2);
  assert.match(text(f.render()), /部分恢复.*恢复冲突.*unrestored rows/, "refresh failure does not erase recovery details");
  assert.deepEqual(nodes(f.render()).filter((node) => node.type === "CxBanner").map((node) => node.props.title), ["清理状态不可用", "未确认完整恢复"]);
  button(f.render(), "刷新状态").props.onClick(); await flushActions();
  assert.match(text(row("op-old")), /部分完成/);
  assert.equal(restoreButton("op-old"), undefined, "undo response is not a new inspection");
  inspect(); await flushActions();
  restore(true); await flushActions();
  assert.equal(refreshes, 2);
  assert.equal(reads, 4);
  assert.match(text(row("op-old")), /已恢复/);
  assert.equal(nodes(f.render()).find((node) => node.type === "CxBanner")?.props.title, "已确认恢复");
  assert.equal(undoCalls, 2);
});

test("session source management's Chinese copy has English translations", () => {
  const untranslated: string[] = [];
  const visit = (node: ts.Node) => {
    if (ts.isStringLiteral(node) && /\p{Script=Han}/u.test(node.text) && ![EN_PLAIN, EN_TEMPLATE, EN_BACKEND].some((dict) => Object.hasOwn(dict, node.text))) {
      untranslated.push(node.text);
    }
    ts.forEachChild(node, visit);
  };
  for (const component of ["ProjectSessionPage", "SessionSourceGroups", "SessionSourceManagement", "SessionSourceRulesDrawer", "SessionRetentionDrawer"]) {
    visit(parseTsx(`${component}.tsx`));
  }
  assert.deepEqual(untranslated, []);
});
