import assert from "node:assert/strict";
import { test } from "node:test";
import { readFile } from "node:fs/promises";
import { readAppSource } from "./app-source.test-helper.ts";

/**
 * 「任务面板」在 Codex App 左侧图标栏里（47-task-board-page.js），不在管理器里。
 * 页面经 bridge 路由 `/task-board` 调 core `task_board::dispatch`；这里钉死状态值与后端一致、
 * 图标栏入口登记进所有写死内置 id 的地方、路由不开放给拓展，以及分组 / 搜索的纯函数。
 */
const read = (path: string) => readFile(new URL(path, import.meta.url), "utf8");
const shardPath = "../../../assets/inject/renderer-inject/47-task-board-page.js";

type Task = { id: number; title: string; status: string; project?: string | null; body: string; createdAt: number; updatedAt: number; statusAt: number };
const task = (id: number, patch: Partial<Task> = {}): Task => ({
  id, title: `任务 ${id}`, status: "backlog", project: null, body: "", createdAt: id, updatedAt: id, statusAt: id, ...patch,
});

type Run = { taskId: number; threadId: string; state: string; updatedAt: number; startedAt?: number | null; finishedAt?: number | null };

/** 分片顶层只有常量和函数声明，直接求值拿出纯函数。 */
async function loadShard() {
  const source = await read(shardPath);
  return new Function(`${source}\nreturn { codexPlusTaskStatuses, codexPlusTaskGroups, codexPlusTaskMatches, codexPlusTaskProjectName, codexPlusTaskKey, codexPlusTaskRunsFor, codexPlusTaskRunStates, codexPlusTaskExcerpt, codexPlusTaskChecklist, codexPlusTaskSections, codexPlusTaskProjectChoices };`)() as {
    codexPlusTaskProjectChoices: (task: Task | null, data: { tasks?: Task[]; projects?: string[] }) => string[];
    codexPlusTaskSections: (tasks: Task[], filter: string, query: string) => Array<{ status: string; tasks: Task[] }>;
    codexPlusTaskExcerpt: (body: string) => string;
    codexPlusTaskChecklist: (body: string) => { done: number; total: number };
    codexPlusTaskStatuses: Array<{ id: string; label: string }>;
    codexPlusTaskGroups: (tasks: Task[]) => Record<string, Task[]>;
    codexPlusTaskMatches: (task: Task, query: string) => boolean;
    codexPlusTaskProjectName: (project?: string | null) => string;
    codexPlusTaskKey: (id: number) => string;
    codexPlusTaskRunsFor: (id: number, runs: Run[]) => Run[];
    codexPlusTaskRunStates: Record<string, { label: string }>;
  };
}

test("状态值与看板列顺序和 core 的 TaskStatus 一致", async () => {
  const shard = await loadShard();
  const core = await read("../../../crates/codex-plus-core/src/task_board.rs");
  const ids = shard.codexPlusTaskStatuses.map((entry) => entry.id);
  assert.deepEqual(ids, ["backlog", "todo", "in_progress", "in_review", "blocked", "done", "cancelled"]);
  assert.deepEqual([...core.matchAll(/TaskStatus::\w+ => "(\w+)"/g)].map((match) => match[1]), ids);
});

test("按状态分列，每列最近改过状态的在前；搜索命中编号、标题、正文、项目", async () => {
  const shard = await loadShard();
  const groups = shard.codexPlusTaskGroups([task(1, { statusAt: 10 }), task(2, { statusAt: 30 }), task(3, { status: "in_review" }), task(4, { status: "nope" })]);
  // statusAt：2 → 30、1 → 10、4 → 4；不认识的状态（4）归到收集。
  assert.deepEqual(groups.backlog.map((item) => item.id), [2, 1, 4]);
  assert.deepEqual(groups.in_review.map((item) => item.id), [3]);
  assert.deepEqual(groups.cancelled, []);

  const item = task(12, { title: "修登录报错", body: "Token 过期", project: "D:\\work\\Codex++" });
  assert.ok(shard.codexPlusTaskMatches(item, ""));
  assert.ok(shard.codexPlusTaskMatches(item, "t-12"));
  assert.ok(shard.codexPlusTaskMatches(item, "登录 token"));
  assert.ok(!shard.codexPlusTaskMatches(item, "登录 支付"));
  assert.equal(shard.codexPlusTaskKey(12), "T-12");
  assert.equal(shard.codexPlusTaskProjectName("D:\\work\\Codex++\\"), "Codex++");
  assert.equal(shard.codexPlusTaskProjectName("/Users/me/repo"), "repo");
  assert.equal(shard.codexPlusTaskProjectName(null), "");
});

test("三栏：「未了结」按状态分组且不含完成 / 已取消；单个状态只出一组；搜索在分类内过滤", async () => {
  const shard = await loadShard();
  const tasks = [
    task(1, { status: "todo", statusAt: 5 }),
    task(2, { status: "backlog", statusAt: 9 }),
    task(3, { status: "done" }),
    task(4, { status: "cancelled" }),
    task(5, { status: "todo", statusAt: 7, title: "修登录" }),
    task(6, { status: "blocked" }),
  ];
  const ids = (sections: Array<{ status: string; tasks: Task[] }>) => sections.map((section) => [section.status, section.tasks.map((item) => item.id)]);
  assert.deepEqual(ids(shard.codexPlusTaskSections(tasks, "open", "")), [["backlog", [2]], ["todo", [5, 1]], ["blocked", [6]]]);
  assert.deepEqual(ids(shard.codexPlusTaskSections(tasks, "done", "")), [["done", [3]]]);
  assert.deepEqual(ids(shard.codexPlusTaskSections(tasks, "in_review", "")), []);
  assert.deepEqual(ids(shard.codexPlusTaskSections(tasks, "open", "登录")), [["todo", [5]]]);
});

test("侧栏分类和拖放目标不占用 data-codex-task-status；只有状态项能接拖放", async () => {
  const page = await read(shardPath);
  assert.match(page, /data-codex-task-filter="\$\{entry\.id\}"\$\{drop \? ` data-codex-task-drop="\$\{entry\.id\}"` : ""\}/);
  assert.match(page, /item\(codexPlusTaskOpenFilter, codexPlusTaskIcons\.tray, .*, false\)/, "「未了结」不是拖放目标");
  assert.match(page, /localStorage\.setItem\("codex-plus-task-board-filter", state\.filter\)/, "记住上次选的分类");
});

test("项目从菜单里选：候选是当前项目、其它任务用过的、Codex 最近用过的，去重；不再有手填输入框", async () => {
  const shard = await loadShard();
  const page = await read(shardPath);
  const core = await read("../../../crates/codex-plus-core/src/task_board.rs");
  const current = task(1, { project: "/code/a/", updatedAt: 1 });
  const data = {
    tasks: [current, task(2, { project: "/code/b", updatedAt: 9 }), task(3, { project: null, updatedAt: 5 }), task(4, { project: "/code/c", updatedAt: 7 })],
    projects: ["/code/a", "/code/d", "/code/b"],
  };
  assert.deepEqual(shard.codexPlusTaskProjectChoices(current, data), ["/code/a/", "/code/b", "/code/c", "/code/d"], "当前的在最前；末尾斜杠不算不同");
  assert.deepEqual(shard.codexPlusTaskProjectChoices(task(5), {}), []);

  assert.doesNotMatch(page, /data-codex-task-field="project"/, "项目不再是手填输入框");
  assert.match(page, /data-codex-task-action="pickProject"/, "菜单里能用系统窗口选其他文件夹");
  assert.match(page, /codexPlusTaskRun\("pickProject", \{ id: task\.id \}\)/);
  assert.ok(core.includes(`"pickProject" =>`), "后端有 pickProject 动作");
  assert.match(core, /"projects": recent_projects\(&codex_home\(\)\)/, "面板数据带最近项目");
});

test("卡片摘要去掉 Markdown 标记；清单进度按 - [ ] / - [x] 计数", async () => {
  const shard = await loadShard();
  const body = "## 背景\n登录页 **偶发** 报错，见 [日志](https://x/y)\n\n- [x] 复现\n- [ ] 修 `token` 刷新\n  * [X] 嵌套也算\n1. 第一步\n```\ncode\n```";
  assert.equal(shard.codexPlusTaskExcerpt(body), "背景 登录页 偶发 报错，见 日志 复现 修 token 刷新 嵌套也算 第一步 code");
  assert.equal(shard.codexPlusTaskExcerpt(""), "");
  assert.deepEqual(shard.codexPlusTaskChecklist(body), { done: 2, total: 3 });
  assert.deepEqual(shard.codexPlusTaskChecklist("没有清单\n[ ] 不是列表项"), { done: 0, total: 0 });
});

test("详情里的状态改成下拉菜单：触发按钮不占用 data-codex-task-status，Esc 先收菜单", async () => {
  const page = await read(shardPath);
  assert.match(page, /data-codex-task-action="statusMenu" aria-haspopup="menu"/);
  assert.match(page, /role="menuitemradio" aria-checked="\$\{String\(entry\.id === task\.status\)\}" data-codex-task-status=/);
  assert.match(page, /if \(codexPlusTaskBoardState\.statusMenu \|\| codexPlusTaskBoardState\.projectMenu\) \{\n[^\n]*\n\s*codexPlusTaskCloseMenu\(\);/, "Esc 先收起菜单，不直接关详情");
});

test("Codex 左侧图标栏的「任务面板」入口：登记进所有写死内置 id 的地方", async () => {
  const renderer = await read("../../../assets/inject/renderer-inject.js");
  const manifest = JSON.parse(await read("../../../assets/inject/renderer-inject/manifest.json"));
  assert.ok(manifest.fragments.some((fragment: { name: string }) => fragment.name === "47-task-board-page.js"), "分片登记进清单");
  assert.match(renderer, /codexPlusRailTasksId = "codex-plus-rail-tasks"/);
  assert.match(renderer, /codexPlusTaskBoardTab = "task-board"/);
  assert.match(renderer, /\{ id: codexPlusRailTasksId, label: "任务面板", iconMarkup: icons\.tasks, withStatus: false, onActivate: openCodexPlusTaskBoardPage \}/);
  assert.match(renderer, /\[codexPlusRailTasksId, \["tasks"\]\],/, "选中态");
  assert.match(renderer, /if \(tab === codexPlusTaskBoardTab\) return "tasks";/);
  // 旧外壳的一处共享图标栏监听排除内置入口。
  assert.equal(renderer.split("#${codexPlusRailRemoteId}, #${codexPlusRailWeixinId}, #${codexPlusRailTasksId}`)) return;").length - 1, 1);
  assert.match(renderer, /#\$\{codexPlusRailTasksId\} > button/, "扫描调度排除自己的节点");
  assert.match(renderer, /data-codex-plus-active-tab="\$\{codexPlusTaskBoardTab\}"/);
  assert.match(renderer, /markCodexPlusExtensionNode\(overlay, "builtin-task-board"\)/);
});

test("页面经 /task-board 调 core 的同一份分发；路由不开放给拓展；删除前确认；关页时停掉轮询", async () => {
  const page = await read(shardPath);
  const routes = await read("../../../crates/codex-plus-core/src/routes.rs");
  const core = await read("../../../crates/codex-plus-core/src/task_board.rs");
  const extensionApi = await read("../../../assets/inject/renderer-inject/91-extension-api.js");
  assert.match(page, /postJson\("\/task-board", \{ action, \.\.\.args \}\)/);
  assert.match(routes, /"\/task-board" => \{\n[^}]*crate::task_board::bridge_route\(&payload\)/);
  assert.ok(!extensionApi.includes(`"/task-board"`), "不开放给拓展");
  for (const action of ["list", "create", "update", "delete"]) {
    assert.ok(page.includes(`codexPlusTaskRun("${action}"`) || page.includes(`codexPlusTaskRequest("${action}"`), `Codex 页面缺少动作 ${action}`);
    assert.ok(core.includes(`"${action}" =>`), `后端缺少动作 ${action}`);
  }
  assert.match(page, /codexPlusTaskRun\("create", \{ task: \{ title, status \} \}\)/);
  assert.match(page, /codexPlusTaskRun\("update", \{ id, patch \}\)/);
  assert.match(page, /await codexPlusAsk\(\{\n\s*title: `删除 /, "删除前确认");
  assert.match(page, /window\.__codexPlusExtensionPageCleanup = \(\) => \{\n\s*clearInterval\(state\.pollTimer\);/);
  assert.match(page, /window\.addEventListener\("keydown", codexPlusTaskCaptureKeydown, true\);/, "在 window 捕获阶段接管按键，排在 Codex 的 document 捕获监听之前");
  assert.match(page, /window\.removeEventListener\("keydown", codexPlusTaskCaptureKeydown, true\);\n\s*window\.addEventListener/, "重复打开不叠加监听");
  assert.match(page, /if \(typing \|\| !\(event\.metaKey \|\| event\.ctrlKey \|\| event\.altKey\)\) event\.stopPropagation\(\);/, "打字不落进 Codex 的输入框，组合键照常交给 Codex");
  assert.match(page, /function codexPlusTaskParkFocus\(selector\)/, "Esc 之后把焦点留在本页");
  // 状态栏和详情里的状态按钮不能共用 data-codex-task-status：querySelector 会先命中按钮，把计数写进按钮里。
  assert.equal(page.split('data-codex-task-status="').length - 1, 1, "data-codex-task-status 只给状态按钮用");
  assert.match(page, /data-codex-task-summary="true"/);
});

test("管理器里不再有任务面板页面", async () => {
  const app = readAppSource();
  assert.doesNotMatch(app, /taskBoard|TaskBoardPage/);
  const lib = await read("../src-tauri/src/lib.rs");
  assert.doesNotMatch(lib, /task_board/);
});

test("交给 Codex：当前窗口准备并确认草稿，对话行跳到那条对话，状态值与 core 的 RunState 一致", async () => {
  const shard = await loadShard();
  const page = await read(shardPath);
  const core = await read("../../../crates/codex-plus-core/src/task_board.rs");
  assert.ok(core.includes(`"start" =>`), "后端有 start 动作");
  assert.match(page, /codexPlusTaskRequest\("prepareDraft"/);
  assert.match(page, /codexPlusTaskRequest\("draftReady"/);
  assert.doesNotMatch(page, /__reactFiber|__codexPlusPageLayoutTargets|codexPlusTaskRun\("start"/);
  assert.match(page, /await state\.lastWrite;/, "等失焦保存写完，新对话里是最新的标题和正文");
  assert.match(page, /type: "navigate-to-route", path: `\/local\/\$\{threadId\}`/);
  assert.match(page, /JSON\.stringify\(\[data\.tasks, data\.runs\]\)/, "定时重读也比对对话进展");
  assert.match(core, /format!\("\[T-\{\}\] \{\}", task\.id, task\.title\)/, "提示词以 [T-N] 开头，core 才认得回来");

  const runState = core.match(/pub enum RunState \{([^}]+)\}/)?.[1] || "";
  const variants = [...runState.matchAll(/^    (\w+),$/gm)].map(match => match[1].toLowerCase());
  assert.deepEqual(Object.keys(shard.codexPlusTaskRunStates).sort(), variants.sort());

  const runs: Run[] = [
    { taskId: 1, threadId: "old", state: "finished", updatedAt: 10, finishedAt: 20 },
    { taskId: 2, threadId: "other", state: "running", updatedAt: 99, startedAt: 99 },
    { taskId: 1, threadId: "new", state: "running", updatedAt: 5, startedAt: 30 },
  ];
  assert.deepEqual(shard.codexPlusTaskRunsFor(1, runs).map((run) => run.threadId), ["new", "old"], "只取这个任务的，最近有动静的在前");
  assert.deepEqual(shard.codexPlusTaskRunsFor(3, runs), []);
});

test("关联入口和等待提示只在对应任务显示；自动关联不能手动解除，特殊字符按文本显示", async () => {
  const source = await read(shardPath);
  const api = new Function("escapeHtml", source + "\nreturn { codexPlusTaskRunList, codexPlusTaskStartSection };")(
    (value: string) => value.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll('"', "&quot;"),
  );
  const taskA = { ...task(1), linkedThreads: { manual: 123 }, pendingDraft: { from: "in_review" } };
  const runs = ["manual", "automatic"].map(threadId => ({ threadId, title: '<demo>"', state: "running" }));
  const rows = api.codexPlusTaskRunList(runs, taskA);
  assert.equal(rows.match(/data-codex-task-action="unlink"/g)?.length, 1);
  assert.match(rows, /data-thread="manual"/);
  assert.doesNotMatch(rows, /<demo>/);
  assert.doesNotMatch(api.codexPlusTaskRunList(runs, task(2)), /data-codex-task-action="unlink"/);
  assert.match(api.codexPlusTaskStartSection(taskA, runs), /data-codex-task-action="cancelDraft"/);
  assert.doesNotMatch(api.codexPlusTaskStartSection(task(2), []), /cancelDraft/);
  assert.match(api.codexPlusTaskStartSection(task(2), []), /data-codex-task-action="link"/);
});

test("同名会话只点击当前主机中 ID 一致的行；侧栏外的会话走本窗口路由", async () => {
  const source = await read(shardPath);
  const page = { isConnected: true };
  const clicks: string[] = [];
  let active = "previous";
  const button = {
    getClientRects: () => [1], closest: () => null, matches: () => false,
    click() { active = "demo-2"; clicks.push(active); },
  };
  const doc = {
    querySelectorAll(selector: string) {
      if (!selector.includes('="local:demo-2"')) return [];
      return ["remote", "local"].map(host => ({
        dataset: { appActionSidebarThreadHostId: host },
        matches: () => false,
        querySelector() { assert.equal(host, "local"); return button; },
      }));
    },
  };
  const win = {
    location: { origin: "app://local" },
    dispatchEvent(event: { data: { path: string }; source: unknown; origin: string }) {
      assert.equal(event.source, win);
      assert.equal(event.origin, win.location.origin);
      clicks.push(event.data.path);
      active = event.data.path.slice(7);
    },
  };
  const open = new Function("document", "window", "MessageEvent", "codexPlusCurrentSessionId", "closeCodexPlusPage",
    source + "\nreturn codexPlusTaskOpenThread;")(
    doc, win, class { constructor(_name: string, values: object) { Object.assign(this, values); } },
    () => active, () => { page.isConnected = false; },
  );
  await open("demo-2", page);
  assert.equal(page.isConnected, false);
  page.isConnected = true;
  await open("demo-2", page);
  page.isConnected = true;
  await open("demo-20", page);
  assert.equal(active, "demo-20");
  assert.deepEqual(clicks, ["demo-2", "/local/demo-20"]);
});

test("关页、窗口隐藏或仅剩终态时，不定时扫描会话库", async () => {
  const source = await read(shardPath);
  const actions: string[] = [];
  const tasks = [task(1, { status: "done" }), task(2, { status: "cancelled" })];
  let open = true;
  const doc = { hidden: true, querySelector: () => open };
  const { state, poll } = new Function("document", "postJson",
    source + "\nreturn {state: codexPlusTaskBoardState, poll: codexPlusTaskPoll};")(
    doc, async (_: string, { action }: { action: string }) => {
      actions.push(action);
      return { status: "ok", tasks, runs: [] };
    },
  );
  state.data = { tasks, runs: [] };
  await poll();
  open = false;
  doc.hidden = false;
  await poll();
  assert.deepEqual(actions, []);
  open = true;
  await poll();
  assert.deepEqual(actions, ["taskFiles"]);
  tasks[0].status = "in_progress";
  await Promise.all([poll(), poll()]);
  assert.deepEqual(actions, ["taskFiles", "list"]);
});

test("较早的开页读取、旧挂载和乱序列表都不能回滚已经确认的状态", async () => {
  const replies: Array<(value: object) => void> = [];
  const board = (status: string) => ({ status: "ok", tasks: [task(1, { status })] });
  const api = new Function("document", "postJson", await read(shardPath) + `
    return { state: codexPlusTaskBoardState, run: codexPlusTaskRun, update: codexPlusTaskUpdate };
  `)({ querySelector: () => null }, (_: string, { action }: { action: string }) =>
    action === "list" ? new Promise(resolve => replies.push(resolve)) : board("blocked"));
  api.state.data = board("todo");
  const opening = api.run("list");
  api.update(1, { status: "blocked" });
  assert.equal(await api.state.lastWrite, true);
  replies.shift()!(board("todo"));
  await opening;
  assert.equal(api.state.data.tasks[0].status, "blocked");
  const first = api.run("list");
  const second = api.run("list");
  replies.pop()!(board("done"));
  await second;
  replies.pop()!(board("todo"));
  await first;
  assert.equal(api.state.data.tasks[0].status, "done");
  const oldMount = api.run("list");
  api.state.mount++;
  replies.pop()!(board("in_progress"));
  await oldMount;
  assert.equal(api.state.data.tasks[0].status, "done");
});

test("快速新建回执只清理提交的分类并保留其他分类的草稿和选区", async () => {
  const source = await read(shardPath);
  for (const ok of [true, false]) {
    let finish!: (data: object) => void;
    let active: QuickInput | null = null;
    class QuickInput {
      dataset: Record<string, string> = {};
      value = "";
      disabled = false;
      selectionStart = 0;
      selectionEnd = 0;
      focus() { active = this; }
      getAttribute() { return this.dataset.codexTaskQuickFilter; }
      setSelectionRange(start: number, end: number) { this.selectionStart = start; this.selectionEnd = end; }
    }
    let input!: QuickInput;
    const main = {
      scrollTo() {},
      querySelector() { return input; },
      set innerHTML(_html: string) { input = new QuickInput(); active = null; },
    };
    const doc = {
      get activeElement() { return active; },
      querySelector: (selector: string) => selector === "[data-codex-task-main]" ? main : null,
    };
    const api = new Function("document", "postJson", "escapeHtml", source + `
      return { state: codexPlusTaskBoardState, filter: codexPlusTaskSetFilter, create: codexPlusTaskCreate };
    `)(doc, (_: string, { action }: { action: string }) =>
      action === "create" ? new Promise(resolve => { finish = resolve; }) : { status: "ok", tasks: [] }, String);
    api.state.data = { tasks: [] };
    api.filter("todo");
    input.focus();
    input.value = "第一条";
    const pending = api.create(input, false);
    assert.equal(input.disabled, true);
    api.filter("in_progress");
    input.value = "第二条";
    input.focus();
    input.setSelectionRange(1, 2);
    finish(ok ? { status: "ok", tasks: [], created: 2 } : { status: "failed", message: "写入失败" });
    await pending;
    assert.equal(input.value, "第二条");
    assert.equal(active, input);
    assert.deepEqual([input.selectionStart, input.selectionEnd], [1, 2]);
    api.filter("todo");
    assert.equal(input.value, ok ? "" : "第一条");
    assert.equal(input.disabled, false);
    api.filter("in_progress");
    assert.equal(input.value, "第二条");
  }
});

test("新聊天的项目和实际目录都匹配才写入并确认任务草稿", async () => {
  const source = await read(shardPath);
  for (const mode of ["delayed", "other-project", "other-dir", "remote", "unavailable", "other-root", "changed-after-insert", "changed-on-focus"]) {
    let tick = 0;
    let inserted = 0;
    let focused = false;
    const actions: string[] = [];
    const warnings: string[] = [];
    const page = { isConnected: true };
    const root = { dataset: {} };
    class Editor {
      value = "";
      getClientRects() { return [{}]; }
      closest(selector: string) { return selector.includes("data-composer-placement") ? root : null; }
      focus() { focused = true; }
    }
    const editor = new Editor();
    const doc = {
      querySelector: () => page.isConnected ? page : null,
      querySelectorAll: (s: string) => s.includes("data-composer-placement") ? [editor] : [],
    };
    const draft = { status: "ok", statusFrom: "in_review", statusAt: 3, updatedAt: 5, project: "/work/A", projectId: "A", prompt: "[T-1] demo" };
    const api = new Function("document", "postJson", "codexPlusInsertComposerText", "codexPlusReactOwnerProps",
      "sameWorkspacePath", "closeCodexPlusPage", "showToast", "setTimeout", "getComputedStyle", "window", "MessageEvent",
      "HTMLTextAreaElement", source + "\nreturn {state:codexPlusTaskBoardState, start:codexPlusTaskStartHere};")(
      doc, (_: string, request: { action: string; project?: string; updatedAt?: number }) => {
        actions.push(request.action);
        if (request.action === "prepareDraft") return draft;
        assert.equal(request.project, draft.project);
        assert.equal(request.updatedAt, draft.updatedAt);
        return { status: "ok", tasks: [] };
      },
      (_: Editor, text: string) => { inserted = tick; editor.value = text; },
      (_node: any, _depth: number, matches: (props: any) => boolean) => mode === "unavailable" ? null : [
        { executionHostId: mode === "remote" ? "ssh" : "local",
          workspaceRoots: mode === "other-root" ? ["/work/B"] : undefined,
          cwd: mode === "other-dir" || tick < 12 || (mode === "changed-after-insert" && inserted) ? "/work/B" : "/work/A" },
        { projectAssignment: { projectId: mode === "other-project" || (mode === "changed-on-focus" && focused) ? "B" : "A", projectKind: "local" } },
      ].find(matches),
      (a: string, b: string) => a === b, () => { page.isConnected = false; }, (s: string) => warnings.push(s),
      (callback: () => void) => { tick++; callback(); }, () => ({ visibility: "visible" }),
      { location: { origin: "app://fixture" }, dispatchEvent() {} }, class {}, Editor);
    api.state.selectedId = 1;
    await api.start(task(1), page);
    if (mode === "delayed") {
      assert.ok(inserted >= 12);
      assert.deepEqual(actions, ["prepareDraft", "draftReady"]);
    } else {
      if (mode !== "changed-after-insert") assert.equal(editor.value, "");
      assert.deepEqual(actions, ["prepareDraft"]);
      assert.match(warnings[0], /工作目录/);
    }
  }
});

async function taskEditor(post: (request: { action: string; patch?: Record<string, string> }) => Promise<object>) {
  class Control {
    dataset: Record<string, string> = { codexTaskField: "body" };
    value = "";
    title = "";
    matches() { return true; }
    closest(selector: string) { return selector === "[data-codex-task-action]" ? this : null; }
    getAttribute() { return this.dataset.codexTaskAction || "start"; }
  }
  const input = new Control();
  const aside = { dataset: { taskId: "1" }, contains: (el: unknown) => el === input, querySelectorAll: () => [input] };
  const buttons: Control[] = [];
  const copied: string[] = [];
  const banner = {
    hidden: true,
    set textContent(_text: string) { buttons.length = 0; },
    append(_text: string, button: Control) { buttons.push(button); },
  };
  let answer: { value: string; text: string } | null = null;
  const prompts: string[] = [];
  let navigations = 0;
  const doc = {
    activeElement: null as Control | null,
    createElement: () => new Control(),
    querySelector(selector: string) {
      if (selector === "[data-codex-task-banner]") return banner;
      if (selector === "[data-codex-task-detail]") return aside;
      return selector === "[data-codex-task-main]" ? {} : null;
    },
    querySelectorAll() { navigations++; return []; },
  };
  const source = await read(shardPath);
  const editor = new Function("document", "Element", "postJson", "showToast", "escapeHtml", "codexPlusAsk", "navigator", "markCodexPlusExtensionNode", source + `
    renderCodexPlusTaskMain = () => {};
    return {
      state: codexPlusTaskBoardState, render: renderCodexPlusTaskDetail, poll: codexPlusTaskPoll,
      input: codexPlusTaskEditField, blur: codexPlusTaskCommitField, click: codexPlusTaskHandleClick,
      retry: codexPlusTaskRetryEdit
    };`)(
    doc, Control, (_url: string, request: Parameters<typeof post>[0]) => post(request), () => {}, String,
    async (question: { input: { default: string } }) => { prompts.push(question.input.default); return answer; },
    { clipboard: { writeText: async (text: string) => { copied.push(text); } } },
    (button: Control) => button,
  );
  editor.state.selectedId = 1;
  editor.state.data = { tasks: [task(1, { body: "原文" })], runs: [] };
  editor.render();
  doc.activeElement = input;
  return {
    editor, input, buttons, copied, banner, prompts, navigations: () => navigations,
    type(value: string) { input.value = value; editor.input(input); },
    blur() { doc.activeElement = null; editor.blur(input); },
    resolve(value: typeof answer) { answer = value; return editor.retry("1:body"); },
    start: () => editor.click({ target: new Control(), currentTarget: { isConnected: true } }),
  };
}

test("正文聚焦时轮询到外部修改，未输入就失焦只刷新输入框", async () => {
  const requests: string[] = [];
  const { editor, blur, input } = await taskEditor(async ({ action }) => {
    requests.push(action);
    return { status: "ok", tasks: [task(1, { body: "外部修改" })], runs: [] };
  });
  await editor.poll();
  assert.equal(input.value, "原文");
  blur();
  await editor.state.lastWrite;
  assert.equal(input.value, "外部修改");
  assert.deepEqual(requests, ["list"]);
});

test("保存失败后保留正文和编辑基线，开始按钮不会拿旧文件创建草稿", async () => {
  const requests: string[] = [];
  const patches: unknown[] = [];
  const { editor, input, type, blur, start } = await taskEditor(async ({ action, patch }) => {
    requests.push(action);
    if (action === "update") {
      patches.push(patch);
      return { status: "failed", message: "冲突" };
    }
    return { status: "ok", tasks: [task(1, { body: "别人已保存" })], runs: [] };
  });
  await editor.poll();
  type("我的草稿");
  blur();
  await start();
  assert.deepEqual(requests, ["list", "update", "list"]);
  assert.deepEqual(patches, [{ expectedBody: "原文", body: "我的草稿" }]);
  assert.equal(input.value, "我的草稿");
  assert.equal(editor.state.data.tasks[0].body, "别人已保存");
  assert.equal(editor.state.drafts.size, 1);
});

test("正文写入期间继续编辑再改回原值，后一笔使用前一笔保存的基线", async () => {
  const patches: unknown[] = [];
  const { editor, input, type, blur } = await taskEditor(async ({ patch }) => {
    patches.push(patch);
    return { status: "ok", tasks: [task(1, { body: patch?.body })], runs: [] };
  });
  type("第一笔");
  blur();
  type("原文");
  blur();
  await editor.state.lastWrite;
  assert.deepEqual(patches, [
    { expectedBody: "原文", body: "第一笔" },
    { expectedBody: "第一笔", body: "原文" },
  ]);
  assert.equal(input.value, "原文");
  assert.equal(editor.state.drafts.size, 0);
});

test("第一笔写入到列表重读之间出现外部修改，后一笔只使用自己的写入回执", async () => {
  const patches: unknown[] = [];
  const { editor, type, blur, input } = await taskEditor(async ({ action, patch }) => {
    if (action === "update") {
      patches.push(patch);
      if (patches.length === 2) return { status: "failed", message: "冲突" };
    }
    return { status: "ok", savedFields: { body: "我的第一笔" }, tasks: [task(1, { body: "外部修改" })], runs: [] };
  });
  type("\n我的第一笔");
  blur();
  type("我的第二笔");
  blur();
  await editor.state.lastWrite;
  assert.deepEqual(patches[1], { expectedBody: "我的第一笔", body: "我的第二笔" });
  assert.equal(input.value, "我的第二笔");
  assert.equal(editor.state.data.tasks[0].body, "外部修改");
});

test("任务冲突可取消、使用磁盘版本或在最新基线上保存修改", async () => {
  for (const choice of ["file", "save"]) {
    const patches: unknown[] = [];
    const f = await taskEditor(async ({ action, patch }) => {
      if (action === "update") {
        patches.push(patch);
        if (patches.length === 1) return { status: "failed", message: "冲突" };
      }
      return { status: "ok", tasks: [task(1, { body: patch?.body || "外部修改" })], runs: [] };
    });
    f.type("草稿");
    f.blur();
    await f.editor.state.lastWrite;
    assert.equal(f.buttons[0].dataset.codexTaskAction, "retryEdit");
    await f.resolve(null);
    assert.equal(f.input.value, "草稿");
    assert.equal(f.editor.state.drafts.size, 1);
    await f.resolve({ value: choice, text: "合并编辑" });
    await f.editor.state.lastWrite;
    assert.deepEqual(f.prompts, ["草稿", "草稿"]);
    assert.equal(f.editor.state.drafts.size, 0);
    assert.equal(f.input.value, choice === "save" ? "合并编辑" : "外部修改");
    if (choice === "save") assert.deepEqual(patches[1], { expectedBody: "外部修改", body: "合并编辑" });
    else assert.equal(patches.length, 1);
  }
});

test("准备草稿期间正文再次保存成功时，旧的准备结果不会触发导航", async () => {
  let finishDraft!: (response: object) => void;
  const f = await taskEditor(async ({ action, patch }) => {
    if (action === "prepareDraft") return new Promise<object>(resolve => { finishDraft = resolve; });
    return { status: "ok", tasks: [task(1, { body: patch?.body })], runs: [] };
  });
  const starting = f.start();
  await new Promise<void>(resolve => setImmediate(resolve));
  f.type("准备期间的新正文");
  f.blur();
  await f.editor.state.lastWrite;
  finishDraft({ status: "ok", prompt: "旧正文" });
  await starting;
  assert.equal(f.navigations(), 0);
});

test("已超限的文件在警告条提供可复制的原始路径", async () => {
  const paths = ["/tasks/1.md", "/tasks/2.md"];
  const f = await taskEditor(async () => ({ status: "ok", tasks: [], runs: [], oversizedFiles: paths }));
  await f.editor.poll();
  assert.equal(f.banner.hidden, false);
  assert.equal(f.buttons[0].dataset.codexTaskAction, "copyOversizedPaths");
  await f.editor.click({ target: f.buttons[0] });
  assert.deepEqual(f.copied, [paths.join("\n")]);
});
