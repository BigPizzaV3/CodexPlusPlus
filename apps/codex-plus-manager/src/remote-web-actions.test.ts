import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

const html = await readFile(new URL("../../../crates/codex-plus-core/assets/remote-control/index.html", import.meta.url), "utf8");
const script = html.split("<script>")[1].split("</script>")[0];
function section(start: string, end: string) {
  const from = script.indexOf(start);
  const to = script.indexOf(end, from);
  assert.ok(from >= 0 && to > from, start);
  return script.slice(from, to);
}
const noop = () => {};
const turns = (...ids: string[]) => ids.map(turnId => ({ turnId }));

test("定时任务：刷新完成后重新启用按钮；取消登记、失败和重复点击不丢草稿", async () => {
  const state = { busy: false, editing: null as object | null };
  const posts: Array<Record<string, unknown>> = [];
  let disabled = false, confirmed = false, fail = false;
  const render = () => { disabled = state.busy; };
  const api = async (method: string, path: string, body: Record<string, unknown>) => {
    assert.equal(path, "/automations");
    if (method === "GET") return { items: [] };
    posts.push(body);
    if (fail) throw Error("busy");
    return { needsProject: body.cwd && !body.createProject };
  };
  const mutate = new Function("autoState", "renderAutomations", "api", "confirm", "toast", `
    ${section("async function loadAutomations()", "function renderAutomationForm()")}
    return mutateAutomation;
  `)(state, render, api, () => confirmed, noop);
  const draft = { action: "create", cwd: "/qa" };
  state.editing = draft;
  await mutate(draft);
  assert.equal(state.editing, draft);
  assert.equal(disabled, false);
  assert.deepEqual(posts.splice(0), [draft]);
  confirmed = true;
  await Promise.all([mutate(draft), mutate(draft)]);
  assert.deepEqual(posts.splice(0), [draft, { ...draft, createProject: true }]);
  assert.equal(state.editing, null);
  assert.equal(disabled, false);
  for (const action of ["update", "toggle", "toggle"]) {
    await mutate({ action });
    assert.equal(disabled, false);
  }
  assert.equal(posts.length, 3);
  state.editing = draft;
  fail = true;
  await mutate(draft);
  assert.equal(state.editing, draft);
  assert.equal(disabled, false);
});

test("原生游标分页按 turnId 去重，实时窗口移动仍保留旧页，到 null 停止", async () => {
  const state = { current: "t", view: { threadId: "t", earlierCursor: "a+b", turns: turns("3", "4"), truncatedTurns: 0 } };
  const pages: { earlierCursor?: string | null; turns: ReturnType<typeof turns>; truncatedTurns?: number }[] = [
    { earlierCursor: "c/d", turns: turns("2", "3") },
    { earlierCursor: null, turns: turns("1", "2") },
  ];
  const paths: string[] = [];
  const history = new Function("state", "api", "applyView", "el", "toast", `
    ${section("let olderTurns =", "let desktopNodes =")}
    return {
      button: () => earlierButton(state.view, {scrollHeight: 100, scrollTop: 0})[0],
      update(view) { mergeHistory(state.view, view); state.view = view; },
      ids: () => visibleTurns(state.view).map(t => t.turnId)
    };
  `)(state, async (_: string, path: string) => { paths.push(path); return pages.shift(); }, noop, () => ({}), assert.fail);
  const pending = history.button().onclick();
  history.update({ threadId: "t", earlierCursor: "new", turns: turns("4", "5"), truncatedTurns: 100 });
  await pending;
  assert.deepEqual(history.ids(), ["2", "3", "4", "5"]);
  await history.button().onclick();
  assert.deepEqual(paths, ["/threads/t/earlier?before=3&cursor=a%2Bb", "/threads/t/earlier?before=2&cursor=c%2Fd"]);
  history.update({ threadId: "t", earlierCursor: "newer", turns: turns("3", "4", "5", "6"), truncatedTurns: 95 });
  assert.deepEqual(history.ids(), ["1", "2", "3", "4", "5", "6"]);
  assert.equal(history.button(), undefined);
  state.current = "other";
  history.update({ threadId: "other", earlierCursor: null, truncatedTurns: 99, turns: turns("8") });
  assert.equal(history.button(), undefined);
  history.update({ threadId: "other", truncatedTurns: 1, turns: turns("8") });
  pages.push({ earlierCursor: null, turns: turns("7"), truncatedTurns: 0 });
  await history.button().onclick();
  assert.equal(paths.at(-1), "/threads/other/earlier?before=8");
  assert.deepEqual(history.ids(), ["7", "8"]);

  state.current = "clipped";
  history.update({ threadId: "clipped", earlierCursor: "old", truncatedTurns: 0, turns: turns("3") });
  pages.push({ turns: turns("2"), truncatedTurns: 1 }, { turns: turns("1"), truncatedTurns: 0 });
  await history.button().onclick();
  await history.button().onclick();
  assert.deepEqual(paths.slice(-2), ["/threads/clipped/earlier?before=3&cursor=old", "/threads/clipped/earlier?before=2"]);
  assert.deepEqual(history.ids(), ["1", "2", "3"]);
  assert.equal(history.button(), undefined);
});

test("已读只发前台看到的版本，冲突不重放，也不覆盖列表更新", async () => {
  const log = { clientHeight: 200, scrollHeight: 500, scrollTop: 0, addEventListener: noop };
  const state = { current: "t", view: { threadId: "t", readState: { revision: "seen", unread: true } },
    threads: [{ id: "t", readState: { revision: "newest", unread: true } }] };
  const document = { hidden: true };
  const posts: unknown[] = [];
  const read = new Function("state", "api", "$", "document", "requestAnimationFrame", "toast", "renderThreads", `
    const can = () => true, listActive = () => !document.hidden, styleNow = () => 'chat';
    ${section("function nearBottom(", "let olderTurns =")}
    return scheduleRead;
  `)(state, async (_: string, path: string, body: unknown) => {
    posts.push([path, body]);
    if (posts.length === 1) throw Error("conflict");
    return { revision: "next", unread: false };
  }, (id: string) => id === "mSheetMask" ? null : log, document, (fn: () => void) => fn(), noop, noop);
  read();
  document.hidden = false;
  read();
  assert.equal(posts.length, 0);
  log.scrollTop = 300;
  read();
  await Promise.resolve();
  read();
  assert.deepEqual(posts, [["/threads/t/read-state", { unread: false, revision: "seen" }]]);
  state.view.readState.revision = "next";
  read();
  await Promise.resolve();
  assert.equal(state.view.readState.unread, false);
  assert.equal(state.threads[0].readState.unread, true);
});

test("全文搜索与归档条件随游标翻页，保留仅正文命中的结果并去重", async () => {
  const paths: string[] = [];
  const state = { threads: [], query: "路径 & +", archived: true };
  const load = new Function("state", "api", "renderThreads", `
    let searchTimer, changeRequest, changeTimer = 1, listRequest, nextCursor, loadedPages = 1, refreshPending;
    const listActive = () => true;
    ${section("async function loadThreads(", "const isRunning =")}
    return loadThreads;
  `)(state, async (_: string, path: string) => {
    paths.push(path);
    const one = { id: "one", snippet: "正文" };
    return paths.length === 1 ? { threads: [one], nextCursor: "x+/" } : { threads: [one, { id: "two" }] };
  }, noop);
  await load();
  await load(true);
  assert.deepEqual(state.threads, [{ id: "one", snippet: "正文" }, { id: "two" }]);
  assert.deepEqual(paths.map(path => Object.fromEntries(new URL(path, "http://localhost").searchParams)), [
    { query: state.query, archived: "true" }, { query: state.query, archived: "true", cursor: "x+/" },
  ]);
});

test("会话列表根据新游标刷新已加载页，完整首页清除旧记录和分页状态", async () => {
  const state = { threads: [] as { id: string }[], recentThreads: [], query: "", archived: false };
  const responses = [
    { threads: [{ id: "a" }], nextCursor: "second" },
    { threads: [{ id: "b" }], nextCursor: "old-third" },
    { threads: [{ id: "partial" }], nextCursor: "failed-second" },
    new Error("offline"),
    { threads: [{ id: "a", title: "changed" }], nextCursor: "new-second" },
    { threads: [{ id: "c" }], nextCursor: "new-third" },
    { threads: [{ id: "a" }], nextCursor: null },
    { threads: [{ id: "d" }], nextCursor: "more" },
  ];
  const paths: string[] = [];
  const errors: string[] = [];
  const list = new Function("state", "api", "renderThreads", "toast", `
    let searchTimer, changeRequest, changeTimer = 1, listRequest, nextCursor, loadedPages = 1, refreshPending;
    const listActive = () => true;
    ${section("async function loadThreads(", "const isRunning =")}
    return { loadThreads, cursor: () => nextCursor };
  `)(state, async (_: string, path: string) => {
    paths.push(path);
    const page = responses.shift();
    if (page instanceof Error) throw page;
    return page;
  }, noop, (message: string) => errors.push(message));
  await list.loadThreads();
  await list.loadThreads(true);
  assert.deepEqual(state.threads, [{ id: "a" }, { id: "b" }]);
  await list.loadThreads();
  assert.deepEqual(errors, ["读取会话失败：offline"]);
  assert.deepEqual(state.threads, [{ id: "a" }, { id: "b" }], "刷新中断时保留完整的旧列表");
  assert.equal(list.cursor(), "old-third");
  await list.loadThreads();
  assert.deepEqual(state.threads, [{ id: "a", title: "changed" }, { id: "c" }]);
  assert.equal(list.cursor(), "new-third");
  await list.loadThreads();
  assert.deepEqual(state.threads, [{ id: "a" }]);
  assert.deepEqual(state.recentThreads, state.threads);
  assert.equal(list.cursor(), null);
  await list.loadThreads();
  assert.deepEqual(state.threads, [{ id: "d" }]);
  assert.equal(list.cursor(), "more");
  assert.deepEqual(paths, [
    "/threads", "/threads?cursor=second", "/threads", "/threads?cursor=failed-second",
    "/threads", "/threads?cursor=new-second", "/threads", "/threads",
  ]);
});

test("列表监听单飞，超时无变化不刷新，事件游标转义，失败回退慢轮询", async () => {
  const paths: string[] = [];
  let loads = 0, delay = 0;
  const watch = new Function("api", "loadThreads", "setTimeout", "clearTimeout", "toast", `
    const state = { me: {kind: "master"} };
    const listActive = () => true, changesActive = listActive, updateViewerRole = () => {};
    let changeCursor, changeRequest, changeTimer, fallback = false;
    ${section("async function watchChanges()", "function moreThreads()")}
    return watchChanges;
  `)(async (_: string, path: string) => {
    paths.push(path);
    if (paths.length === 3) throw Error("offline");
    return { cursor: "x&y", changed: paths.length === 2 };
  }, () => loads++, (_: unknown, ms: number) => { delay = ms; }, noop, noop);
  await Promise.all([watch(), watch()]);
  assert.equal(loads, 0);
  await watch();
  assert.deepEqual(paths, ["/changes", "/changes?since=x%26y"]);
  assert.equal(loads, 1);
  await watch();
  assert.ok(delay >= 15000);
});

test("在线设备按长轮询返回的最新角色同步桌面和手机，降权撤销待发并退出镜像", async () => {
  const state = { me: { kind: "device", id: "phone", name: "手机", role: "view" }, view: { threadId: "t" } };
  const document = { documentElement: { dataset: { style: "chat" } } };
  const roles: string[] = [], views: string[] = [];
  let cancelled = 0, exited = 0, removed = 0;
  const fields: Record<string, { hidden: boolean; remove?: () => void; click?: () => void }> = {
    autoMask: { hidden: true },
    mirrorBack: { hidden: false, click: () => { exited++; } },
    mSheetMask: { hidden: false, remove: () => { removed++; } },
  };
  const node = (id: string) => fields[id] ??= { hidden: false };
  const events = ["message", "message", undefined, "view"];
  let identityReads = 0;
  const watch = new Function("state", "document", "$", "m", "applyView", "cancelOfflineSend", "api", "noop", `
    const window = {}, closeMenu = noop, renderThreads = noop, loadThreads = noop;
    const listActive = () => styleNow() !== "mirror", changesActive = () => true;
    const setTimeout = noop, clearTimeout = noop, toast = error => { throw Error(error); };
    let changeCursor, changeRequest, changeTimer, fallback = false, desktopNodes, chatNodes;
    ${section("const rank =", "/** 未配对")}
    ${section("const roleText =", "function el(")}
    ${section("async function watchChanges()", "function moreThreads()")}
    applyRole();
    return watchChanges;
  `)(state, document, node, { onRole: () => roles.push(state.me.role) },
    () => views.push(state.me.role), () => { cancelled++; },
    async (_method: string, path: string) => {
      if (path === "/me") {
        identityReads++;
        return { ...state.me, role: "full" };
      }
      return { cursor: String(events.length), changed: events.length !== 4, viewerRole: events.shift() };
    }, noop);
  assert.equal(node("compose").hidden, true);
  await watch();
  assert.equal(node("compose").hidden, false);
  assert.equal(node("cxNew").hidden, false);
  assert.equal(node("mirrorOpen").hidden, true);
  await watch();
  await watch();
  assert.equal(node("mirrorOpen").hidden, false);
  assert.equal(identityReads, 1, "旧服务缺少 viewerRole 时按事件补读设备身份");
  document.documentElement.dataset.style = "mirror";
  await watch();
  assert.equal(node("compose").hidden, true);
  assert.equal(node("cxNew").hidden, true);
  assert.equal(node("mirrorOpen").hidden, true);
  assert.deepEqual(roles, ["view", "message", "full", "view"]);
  assert.deepEqual(views, ["message", "full"]);
  assert.equal(cancelled, 1);
  assert.equal(exited, 1);
  assert.equal(removed, 3);
});

test("回退必须确认，绑定选中轮与最新轮，权限不足和过期快照都不发请求", async () => {
  const state = { current: "t", view: { turns: turns("a", "b") } };
  const calls: unknown[] = [];
  let allowed = false, confirmed = false;
  const action = new Function("state", "api", "can", "confirm", "toast", "loadThreads", "selectThread", `
    ${section("const pendingActions =", "function openRevertSheet(")}
    return threadAction;
  `)(state, (...args: unknown[]) => { calls.push(args); return { ok: true }; }, () => allowed, () => confirmed, noop, noop, noop);
  const payload = { beforeTurnId: "a", expectedLastTurnId: "b" };
  await action("t", "revert", payload);
  allowed = true;
  await action("t", "revert", payload);
  confirmed = true;
  await action("t", "revert", { ...payload, expectedLastTurnId: "old" });
  assert.equal(calls.length, 0);
  await action("t", "revert", payload);
  assert.deepEqual(calls, [["POST", "/threads/t/actions", { action: "revert", ...payload }]]);
});

test("聊天和 Codex 排版都不把待回答占位项标成已回答", () => {
  const answered = new Function(`${section("function answeredQuestion(", "function pendingQuestion(")} return answeredQuestion;`)();
  assert.equal(answered({ completed: false, answers: {} }), false);
  assert.equal(answered({ completed: false, answers: { color: ["蓝色"] } }), false);
  assert.equal(answered({ answers: {} }), false);
  assert.equal(answered({ completed: true, answers: { color: ["蓝色"] } }), true);
  assert.equal(answered({ answers: { color: ["蓝色"] } }), true);
  assert.equal(answered({ type: "userInputResponse" }), true);
  assert.equal(script.match(/if \(answeredQuestion\(item\)\)/g)?.length, 2);
});

test("异步提问选项只在运行中的最新一轮且未回答时出现", () => {
  const ask = { type: "agentMessage", delivery: "async", questions: [{ options: ["苹果", "香蕉"] }] };
  const activeTurn = { turnId: "t2", items: [ask] };
  const state = { view: { runtime: "active", turns: [{ turnId: "t1", items: [ask] }, activeTurn] } };
  const check = new Function("state", `
    ${section("function pendingQuestion(", "function questionOptions(")}
    return pendingQuestion;
  `)(state);
  assert.equal(check(state.view.turns[0], ask), false);
  assert.equal(check(activeTurn, ask), true);
  activeTurn.items.push({ type: "steeringUserMessage", text: "苹果" } as never);
  assert.equal(check(activeTurn, ask), false);
  activeTurn.items.pop();
  state.view.runtime = "idle";
  assert.equal(check(activeTurn, ask), false);
});

test("电脑控制、浏览器控制与系统权限审批解析出正确按钮与载荷", () => {
  const describe = new Function(`
    ${section("function describeExtraApproval(", "function renderRequest(")}
    return describeExtraApproval;
  `)();
  const cu = describe({
    method: "mcpServer/elicitation/request",
    params: {
      serverName: "cua_repl",
      mode: "form",
      message: "Allow click",
      requestedSchema: { type: "object", properties: {} },
      _meta: {
        connector_id: "computer-use",
        tool_name: "click",
        tool_params_display: [{ name: "app", value: "Finder" }],
        persist: ["session", "always"],
      },
    },
  });
  assert.equal(cu.title, "请求使用电脑控制");
  assert.deepEqual(cu.buttons.map((b: { label: string }) => b.label), ["仅本次同意", "本会话允许", "始终允许", "拒绝"]);
  assert.deepEqual(cu.buttons[1].body, { response: { action: "accept", content: {}, _meta: { persist: "session" } } });
  assert.deepEqual(cu.buttons[3].body, { response: { action: "decline", content: null } });

  const urlForm = describe({
    method: "mcpServer/elicitation/request",
    params: { serverName: "browser_use", mode: "url", url: "https://example.com", message: "Sign in" },
  });
  assert.equal(urlForm.title, "请求使用浏览器控制");
  assert.deepEqual(urlForm.buttons.map((b: { label: string }) => b.label), ["拒绝"]);

  const perm = describe({
    method: "item/permissions/requestApproval",
    params: { reason: "需要联网", permissions: { network: { enabled: true } } },
  });
  assert.equal(perm.title, "请求额外系统权限");
  assert.deepEqual(perm.buttons[0].body, { response: { permissions: { network: { enabled: true } }, scope: "turn" } });
  assert.deepEqual(perm.buttons[2].body, { response: { permissions: {}, scope: "turn" } });
});

test("助手内联指令拆分与 Markdown 渲染正确处理粗体、斜体、代码块且不执行 HTML", () => {
  type FakeNode = { tag: string; className: string; children: (string | FakeNode)[]; href?: string; target?: string; rel?: string; append: (...items: (string | FakeNode)[]) => void };
  const el = (tag: string, className = "", text?: string): FakeNode => {
    const node: FakeNode = { tag, className, children: text ? [text] : [], append(...items) { this.children.push(...items); } };
    return node;
  };
  const fakeDoc = { createElement: (tag: string) => el(tag) };
  const helpers = new Function("el", "document", `
    ${section("function splitAgentDirectives(", "function shownCommand(")}
    return { splitAgentDirectives, markdown };
  `)(el, fakeDoc);

  assert.deepEqual(helpers.splitAgentDirectives('::browser-complete{title="发现 Mac 处于锁屏状态"}'), [
    { kind: "directive", name: "browser-complete", title: "发现 Mac 处于锁屏状态" },
  ]);
  assert.deepEqual(helpers.splitAgentDirectives('::browser-complete{title="已读取 \\"计算器\\""}\n\n结果是 **122,877**'), [
    { kind: "directive", name: "browser-complete", title: '已读取 "计算器"' },
    { kind: "text", text: "结果是 **122,877**" },
  ]);
  assert.deepEqual(helpers.splitAgentDirectives('```\n::browser-complete{title="示例"}\n```'), [
    { kind: "text", text: '```\n::browser-complete{title="示例"}\n```' },
  ]);
  assert.deepEqual(helpers.splitAgentDirectives('::internal-flag{id="1"}'), [
    { kind: "directive", name: "internal-flag", title: "" },
  ]);

  const bubble = helpers.markdown('123 * 999 = **122,877**，*注意* ~~旧值~~ `cmd` <script>x</script>');
  assert.equal(bubble.className, "cx-agent");
  assert.equal(bubble.children.length, 1);
  const p = bubble.children[0] as FakeNode;
  assert.equal(p.tag, "p");
  assert.equal(p.children[0], "123 * 999 = ");
  assert.deepEqual((p.children[1] as FakeNode).tag, "strong");
  assert.deepEqual((p.children[1] as FakeNode).children, ["122,877"]);
  assert.deepEqual((p.children[3] as FakeNode).tag, "em");
  assert.deepEqual((p.children[3] as FakeNode).children, ["注意"]);
  assert.deepEqual((p.children[5] as FakeNode).tag, "del");
  assert.deepEqual((p.children[5] as FakeNode).children, ["旧值"]);
  assert.deepEqual((p.children[7] as FakeNode).tag, "code");
  assert.deepEqual((p.children[7] as FakeNode).children, ["cmd"]);
  assert.equal(p.children[8], " <script>x</script>");
});

test("移动端助手头像 SVG 具备显式尺寸且无重复 stroke-width 属性", () => {
  assert.match(html, /\.m-msg\s+\.who\s+svg\s*\{[^}]*width:\s*\d+px[^}]*height:\s*\d+px/);
  const iconSection = section("const svg =", "// 附件：");
  const icon = new Function(`${iconSection}; return ICON;`)();
  assert.match(icon.bot, /width="24"\s+height="24"/);
  assert.equal((icon.bot.match(/stroke-width=/g) || []).length, 1);
  assert.equal((icon.send.match(/stroke-width=/g) || []).length, 1);
});

test("Markdown 本地图片支持尖括号路径与普通路径并经会话图片接口加载，行内代码与外链不越权", () => {
  type FakeNode = {
    tag: string; className: string; children: (string | FakeNode)[];
    src?: string; alt?: string; href?: string; target?: string; rel?: string; loading?: string;
    onclick?: (event?: { stopPropagation?: () => void }) => void;
    append: (...items: (string | FakeNode)[]) => void;
  };
  const el = (tag: string, className = "", text?: string): FakeNode => {
    const node: FakeNode = { tag, className, children: text ? [text] : [], append(...items) { this.children.push(...items); } };
    return node;
  };
  const opened: string[] = [];
  const helpers = new Function("el", "document", "state", "token", "m", `
    ${section("function splitAgentDirectives(", "function shownCommand(")}
    return { markdown };
  `)(el, { createElement: (tag: string) => el(tag) }, { current: "tid-1", view: { threadId: "tid-1" } }, "tok+1", {
    openViewer: (src: string) => opened.push(src),
  });

  const md = [
    "可以了，计算结果是 **123 × 999 = 122,877**。",
    "",
    "![计算器截图](</Users/huangmo/Desktop/鹈鹕/计算器-123×999.jpg>)",
    "",
    '![桌面图](/tmp/shot.png "标题") `![代码里](/tmp/code.png)` ![外链](https://example.com/a.png)',
  ].join("\n");
  const root = helpers.markdown(md);
  assert.equal(root.children.length, 3);

  const imgP = root.children[1] as FakeNode;
  assert.equal(imgP.children.length, 1);
  const img = imgP.children[0] as FakeNode;
  assert.equal(img.tag, "img");
  assert.equal(img.className, "md-img");
  assert.equal(img.alt, "计算器截图");
  assert.equal(
    img.src,
    `/api/threads/tid-1/image?path=${encodeURIComponent("/Users/huangmo/Desktop/鹈鹕/计算器-123×999.jpg")}&token=tok%2B1`,
  );
  img.onclick?.({ stopPropagation: noop });
  assert.deepEqual(opened, [img.src]);

  const mixedP = root.children[2] as FakeNode;
  const img2 = mixedP.children[0] as FakeNode;
  assert.equal(img2.tag, "img");
  assert.equal(img2.src, `/api/threads/tid-1/image?path=${encodeURIComponent("/tmp/shot.png")}&token=tok%2B1`);
  const code = mixedP.children[2] as FakeNode;
  assert.equal(code.tag, "code");
  assert.deepEqual(code.children, ["![代码里](/tmp/code.png)"]);
  const extLink = mixedP.children[4] as FakeNode;
  assert.equal(extLink.tag, "a");
  assert.equal(extLink.href, "https://example.com/a.png");
});

test("定时会话 RRULE 格式化与表单构建往返一致", () => {
  const auto = new Function(`
    ${section("const autoDayNames =", "function formatAutoTime(")}
    return { formatRrule, parseRruleForm, buildRruleFromForm };
  `)();
  assert.equal(auto.formatRrule("FREQ=MINUTELY;INTERVAL=30"), "每 30 分钟");
  assert.equal(auto.formatRrule("FREQ=HOURLY;INTERVAL=1;BYMINUTE=0"), "每小时");
  assert.equal(auto.formatRrule("FREQ=DAILY;BYHOUR=9;BYMINUTE=5"), "每天 09:05");
  assert.equal(auto.formatRrule("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;BYHOUR=8;BYMINUTE=30"), "工作日 08:30");
  assert.equal(auto.formatRrule("FREQ=WEEKLY;BYDAY=MO,WE;BYHOUR=20;BYMINUTE=0"), "每周一、三 20:00");

  const parsed = auto.parseRruleForm("FREQ=WEEKLY;BYDAY=MO,WE;BYHOUR=20;BYMINUTE=15");
  assert.equal(parsed.preset, "weekly");
  assert.equal(parsed.time, "20:15");
  assert.deepEqual(parsed.days, ["MO", "WE"]);
  assert.equal(auto.buildRruleFromForm(parsed), "FREQ=WEEKLY;BYDAY=MO,WE;BYHOUR=20;BYMINUTE=15");
});

test("历史会话的底栏与两种选择器共享模型，目录外不借用第一项的 Fast 能力", () => {
  const first = { id: "first", label: "First", serviceTiers: [{ id: "priority", description: "2x speed, increased usage" }] };
  const options = { models: [first], current: null };
  const state = { view: { model: "private-relay", controls: { serviceTier: "fast" } } };
  const picker = new Function("state", "createModelPickerMenu", `
    ${section("function normalizeServiceTier(", "function mountMaxFillShader(")}
    ${section("function threadModelPicker(", "function modelMenu(")}
    return { threadModelPicker, threadModelState, fastUsageTip };
  `)(state, (args: unknown) => args);
  const view = picker.threadModelState(state.view, options);
  const menu = picker.threadModelPicker(options);
  assert.equal(view.id, "private-relay");
  assert.equal(menu.currentModelId, view.id);
  assert.equal(menu.models[0].id, view.id);
  assert.equal(menu.serviceTier, null);
  assert.deepEqual(options.models, [first]);
  assert.equal(picker.threadModelState({ model: "private-relay" }, options).id, "private-relay");
  assert.equal(picker.threadModelState({}, options).id, null);
  assert.equal(picker.threadModelState({ controls: { model: "first", serviceTier: "priority" } }, options).tier, "fast");
  assert.equal(picker.threadModelState({ model: "first", controls: { serviceTier: "ultrafast" } }, options).tier, null);
  assert.match(picker.fastUsageTip(first, "fast"), /2×/);
  assert.doesNotMatch(picker.fastUsageTip({ serviceTiers: ["fast"] }, "fast"), /×/);
  assert.match(section("function modelMenu(", "function hostMenu("), /threadModelPicker\(options\)/);
  assert.match(section("function openModelSheet(", "function openNewSheet("), /threadModelPicker\(options\)/);
});

test("定时任务长标题可在卡片内折行，不撑宽手机列表", () => {
  const title = /\.auto-card-top b\s*\{([^}]*)\}/.exec(html)?.[1] || "";
  assert.match(title, /overflow-wrap:\s*anywhere/);
  assert.match(title, /max-width:\s*100%/);
});

test("推理强度滑块 Max/Persistent 档位判定与 Fast 模式切换逻辑正确", () => {
  const ps = new Function(`
    ${section("const PS_INFINITY_PATH =", "function mountMaxFillShader(")}
    return { isOrbitEffortLevel, isMaxEffortLevel, psMetaballLensPath, normalizeServiceTier, isFastTier, serviceTierLabel, nextServiceTierForModel };
  `)();
  assert.equal(ps.isOrbitEffortLevel("persistent"), true);
  assert.equal(ps.isOrbitEffortLevel("xhigh"), false);
  assert.equal(ps.isMaxEffortLevel("persistent", 4, 5), false);
  assert.equal(ps.isMaxEffortLevel("xhigh", 3, 4), true);
  assert.equal(ps.isMaxEffortLevel("high", 2, 4), false);
  assert.equal(ps.isMaxEffortLevel("high", 2, 3), false);
  assert.equal(ps.isMaxEffortLevel("ultra", 1, 2), true);
  assert.match(ps.psMetaballLensPath(35, 0), /^M-35 /);
  assert.match(ps.psMetaballLensPath(18, 0), /A/);

  assert.equal(ps.normalizeServiceTier("priority"), "fast");
  assert.equal(ps.normalizeServiceTier("standard"), null);
  assert.equal(ps.isFastTier("fast"), true);
  assert.equal(ps.isFastTier("ultrafast"), true);
  assert.equal(ps.isFastTier(null), false);

  assert.equal(ps.nextServiceTierForModel({ serviceTiers: [] }, null), null);
  assert.equal(ps.nextServiceTierForModel({ serviceTiers: ["flex"] }, null), null);
  assert.equal(ps.nextServiceTierForModel({ serviceTiers: ["priority"] }, null), "fast");
  assert.equal(ps.nextServiceTierForModel({ serviceTiers: ["ultrafast"] }, null), "ultrafast");
  assert.equal(ps.nextServiceTierForModel({ serviceTiers: [] }, "fast"), null);
  assert.equal(ps.nextServiceTierForModel({ serviceTiers: [{ id: "fast" }, { id: "ultrafast" }] }, "fast"), "ultrafast");
  assert.equal(ps.nextServiceTierForModel({ serviceTiers: [{ id: "fast" }, { id: "ultrafast" }] }, "ultrafast"), null);
});

test("手机模型入口只能在有列表时展开，推理强度档位可直接触控且有选中态", () => {
  const slider = section("function createPowerSlider(", "const syncMeta =");
  assert.match(slider, /if \(onOpenModelList\)[\s\S]+aria-haspopup[\s\S]+viewToggle\.disabled = true/);
  assert.match(slider, /btn\.onclick = \(\) => commitIndex\(idx\)/);
  assert.match(html, /\.ps-legend button \{[^}]*min-height: 38px/);
  assert.match(script, /btn\.setAttribute\("aria-pressed", String\(i === previewIdx\)\)/);
});

test("移动端按当前会话的游标续传，兼容旧服务和轮询快照", () => {
  const { resumeQuery, decodeStreamFrame } = new Function(
    section("function mergeFrame(", "let socketFailures") + "\nreturn { resumeQuery, decodeStreamFrame };",
  )();
  const cursor = "3." + "a".repeat(64);
  const view = { threadId: "a", turns: [{ items: [{ text: "一" }] }] };
  const first = decodeStreamFrame(null, 0, { type: "view", view, cursor, seq: 7 }, "a");
  assert.equal(resumeQuery(first, "a"), "&resume=" + cursor + "&lastSeq=7");
  assert.equal(resumeQuery(first, "b"), "&resume=1");
  assert.equal(resumeQuery({ ...view, turns: [...view.turns] }, "a"), "&resume=1");
  const delta = { type: "delta", meta: { threadId: "a" }, base: 7, seq: 8, keep: 0, turns: [], append: { index: 0, text: "二" } };
  const next = decodeStreamFrame(first, 0, delta, "a");
  assert.equal(next.turns[0].items[0].text, "一二");
  assert.equal(first.turns[0].items[0].text, "一");
  assert.throws(() => decodeStreamFrame(first, 0, { ...delta, base: 8, seq: 9 }, "a"));
  assert.throws(() => decodeStreamFrame(first, 0, delta, "b"));
  const legacy = decodeStreamFrame(first, 0, { type: "view", view: { ...view, turns: [...view.turns] }, seq: 1 }, "a");
  assert.equal(resumeQuery(legacy, "a"), "&resume=1");
  const malformed = decodeStreamFrame(null, 0, { type: "view", view: legacy, seq: 1, cursor: "x&token=untrusted" }, "a");
  assert.equal(resumeQuery(malformed, "a"), "&resume=1");
});

test("移动端换源后重新订阅当前会话，关闭的连接不能再触发重连", async () => {
  let pending: (() => Promise<void>) | undefined;
  let created = 0;
  class Socket {
    closed = false;
    constructor(publicUrl: string) {
      assert.match(publicUrl, /^wss:\/\/relay\.test\/api\/threads\/a\/stream\?/);
      created++;
    }
    close() { this.closed = true; }
    onmessage?: (event: { data: string }) => void;
    onclose?: () => void;
  }
  const state = { current: "a", view: { live: true }, socket: null as Socket | null };
  const { connectSocket, syncStatus } = new Function(
    "state", "$", "WebSocket", "setTimeout", "clearTimeout", "setInterval", "clearInterval",
    "location", "navigator", "document", "styleNow", "token", "resumeQuery", "applyView",
    section("let socketFailures", '  $("syncNote").onclick = resumeThread;') + "\nreturn { connectSocket, syncStatus };",
  )(state, () => ({ hidden: true }), Socket, (fn: typeof pending) => { pending = fn; }, () => { pending = undefined; },
    noop, noop, { protocol: "https:", host: "relay.test" }, { onLine: true }, { hidden: false }, () => "structured", "demo", () => "", (view: typeof state.view) => { state.view = view; });
  connectSocket("a");
  const first = state.socket!;
  const stale = first.onclose!;
  first.onmessage!({ data: JSON.stringify({ type: "closed", reconnect: true }) });
  assert.ok(first.closed);
  assert.equal(syncStatus.reason, "会话已转移");
  assert.ok(pending);
  await pending();
  assert.notEqual(first, state.socket);
  assert.equal(created, 2);
  stale();
  assert.equal(pending, undefined);
  assert.equal(state.socket!.closed, false);
  state.socket!.onmessage!({ data: JSON.stringify({ type: "closed", reconnect: false }) });
  assert.equal(state.view.live, false);
  assert.equal(pending, undefined);
  assert.equal(state.socket, null);
});

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>(done => { resolve = done; });
  return { promise, resolve };
}

function draftFixture(inputId: "input" | "mInput") {
  const state = { current: null as string | null, draftCwd: "/project" };
  const inputs = { input: { value: "" }, mInput: { value: "" } };
  const posts: { path: string; body: unknown }[] = [];
  const revoked: string[] = [], errors: string[] = [];
  const hooks = { upload: async () => {}, post: async () => {}, refresh: async () => {} };
  const api = async (_method: string, path: string, body: unknown) => {
    posts.push({ path, body });
    await hooks.post();
    return { threadId: "created" };
  };
  const upload = async (file: { name: string }) => {
    await hooks.upload();
    return { name: file.name, path: "/files/" + file.name, kind: "image" };
  };
  const urls = {
    createObjectURL: (file: { name: string }) => "preview:" + file.name,
    revokeObjectURL: (url: string) => revoked.push(url),
  };
  const actions = new Function("state", "$", "api", "upload", "loadThreads", "toast", "URL", "noop", `
    const can = () => true;
    const m = { onDraft: noop }, autosize = noop, renderAttach = noop, connectSocket = noop;
    const holdOfflineSend = noop, cancelOfflineSend = noop, shrinkImage = async file => file;
    ${section("const savedDrafts =", "/** 新聊天：和 Codex 桌面")}
    ${section("async function addPending(", "function renderAttach()")}
    ${section("async function sendMessage(", "async function interrupt()")}
    function selectThread(id) { switchConversation(id); }
    return { switchConversation, editDraft, addPending, sendMessage, files: () => activeDraft.pending.map(file => file.name) };
  `)(state, (id: keyof typeof inputs) => inputs[id], api, upload, () => hooks.refresh(),
    (text: string) => errors.push(text), urls, noop);
  const input = inputs[inputId];
  return {
    state, posts, input, revoked, errors, hooks,
    select: actions.switchConversation, files: actions.files,
    edit(text: string) { input.value = text; actions.editDraft(input); },
    add: (name: string) => actions.addPending({ name, type: "image/png" }),
    send: () => actions.sendMessage(inputId),
  };
}

test("桌面与聊天样式按会话隔离草稿、上传任务和迟到的发送回执", async () => {
  for (const inputId of ["input", "mInput"] as const) {
    const f = draftFixture(inputId);
    f.select("a");
    f.edit("草稿 A");
    await f.add("a.png");
    const upload = deferred();
    f.hooks.upload = () => upload.promise;
    const slow = f.add("slow.png");
    f.select("b");
    assert.equal(f.input.value, "");
    assert.deepEqual(f.files(), []);
    f.edit("发送 B");
    await f.send();
    assert.deepEqual(f.posts, [{ path: "/threads/b/messages", body: { text: "发送 B", attachments: [] } }]);
    upload.resolve();
    await slow;
    assert.deepEqual(f.files(), []);
    f.select("a");
    assert.equal(f.input.value, "草稿 A");
    assert.deepEqual(f.files(), ["a.png", "slow.png"]);
    const response = deferred();
    f.hooks.post = () => response.promise;
    const sending = f.send();
    f.edit("修改后再改回");
    f.edit("草稿 A");
    await f.add("next.png");
    f.select("b");
    f.edit("草稿 B");
    response.resolve();
    await sending;
    assert.equal(f.input.value, "草稿 B");
    assert.deepEqual(f.revoked, ["preview:a.png", "preview:slow.png"]);
    f.select("a");
    assert.equal(f.input.value, "草稿 A", "同文重写也是新版本");
    assert.deepEqual(f.files(), ["next.png"]);
    assert.deepEqual(f.errors, []);
  }
});

test("同一会话发送成功只移除提交时的附件，失败保留待重试草稿", async () => {
  const f = draftFixture("mInput");
  f.select("a");
  f.edit("发送");
  await f.add("first.png");
  const response = deferred();
  f.hooks.post = () => response.promise;
  const sending = f.send();
  await f.add("next.png");
  response.resolve();
  await sending;
  assert.equal(f.input.value, "");
  assert.deepEqual(f.files(), ["next.png"]);
  assert.deepEqual(f.revoked, ["preview:first.png"]);
  f.hooks.post = async () => { throw Error("失败"); };
  f.edit("重试");
  await f.send();
  assert.equal(f.input.value, "重试");
  assert.deepEqual(f.files(), ["next.png"]);
  assert.deepEqual(f.errors, ["失败"]);
});

test("新聊天的两步发送绑定原项目，创建和列表刷新中的导航、编辑优先", async () => {
  const f = draftFixture("input");
  f.edit("第一句");
  await f.add("start.png");
  f.select(null, "/other");
  assert.deepEqual(f.files(), []);
  f.select(null, "/project");
  const response = deferred();
  f.hooks.post = () => response.promise;
  const creating = f.send();
  f.select("a");
  f.edit("下一段");
  await f.add("a.png");
  response.resolve();
  await creating;
  assert.deepEqual(f.posts, [
    { path: "/threads", body: { cwd: "/project", text: undefined } },
    { path: "/threads/created/messages", body: { text: "第一句", attachments: [
      { path: "/files/start.png", name: "start.png", kind: "image" },
    ] } },
  ]);
  assert.equal(f.state.current, "a");
  assert.equal(f.input.value, "下一段");
  assert.deepEqual(f.files(), ["a.png"]);
  f.select(null);
  assert.equal(f.input.value, "");
  assert.deepEqual(f.files(), []);
  f.edit("再建会话");
  f.hooks.refresh = async () => { f.edit("刷新时在写"); };
  await f.send();
  assert.equal(f.state.current, null);
  assert.equal(f.input.value, "刷新时在写");
  f.hooks.refresh = async () => {};
  await f.send();
  assert.equal(f.state.current, "created");
  assert.equal(f.input.value, "");
  assert.deepEqual(f.errors, []);
});

test("首发失败后原文和附件随已创建的会话保留，手动重试只补发一条", async () => {
  for (const withFile of [true, false]) {
    const f = draftFixture("input");
    f.edit("第一句");
    if (withFile) await f.add("a.png");
    f.hooks.post = async () => {
      if (withFile && f.posts.length === 1) return;
      throw Object.assign(Error("未确认"), withFile ? {} : { threadId: "created", firstMessage: "unknown" });
    };
    await f.send();
    assert.equal(f.state.current, "created");
    assert.equal(f.input.value, "第一句");
    assert.deepEqual(f.files(), withFile ? ["a.png"] : []);
    assert.equal(f.posts.length, withFile ? 2 : 1);
    assert.match(f.errors[0], /先核对会话/);
    f.hooks.post = async () => {};
    await f.send();
    assert.equal(f.posts.filter(p => p.path === "/threads").length, 1);
    assert.deepEqual(f.posts.at(-1), {
      path: "/threads/created/messages",
      body: { text: "第一句", attachments: withFile ? [{ path: "/files/a.png", name: "a.png", kind: "image" }] : [] },
    });
    assert.equal(f.input.value, "");
    assert.deepEqual(f.files(), []);
  }
});

test("首发回执迟到时保留原项目的重试目标，不抢走其他项目正在编辑的草稿", async () => {
  const f = draftFixture("input");
  f.edit("项目 A");
  const response = deferred();
  f.hooks.post = async () => {
    await response.promise;
    throw Object.assign(Error("被拒绝"), { threadId: "created", firstMessage: "rejected" });
  };
  const sending = f.send();
  f.select(null, "/other");
  f.edit("项目 B");
  response.resolve();
  await sending;
  assert.equal(f.state.current, null);
  assert.equal(f.input.value, "项目 B");
  f.select(null, "/project");
  assert.equal(f.input.value, "项目 A");
  f.hooks.post = async () => {};
  await f.send();
  assert.deepEqual(f.posts.map(p => p.path), ["/threads", "/threads/created/messages"]);
});

test("跨项目从列表打开首发失败的会话时只迁移一次待发草稿", async () => {
  const f = draftFixture("input");
  f.edit("项目 A");
  await f.add("a.png");
  const response = deferred();
  f.hooks.post = async () => {
    if (f.posts.length === 1) return;
    await response.promise;
    throw Error("首发未确认");
  };
  const sending = f.send();
  f.select(null, "/other");
  f.edit("项目 B");
  response.resolve();
  await sending;
  f.select("created");
  assert.equal(f.input.value, "项目 A");
  assert.deepEqual(f.files(), ["a.png"]);
  f.select(null, "/project");
  assert.equal(f.input.value, "");
  assert.deepEqual(f.files(), []);
  f.select(null, "/other");
  assert.equal(f.input.value, "项目 B");
});

test("手机新建解析首发失败的 HTTP 响应，在原会话中保留可重试的文字", async () => {
  const posts: string[] = [], errors: string[] = [];
  const inputs = { input: { value: "" }, mInput: { value: "" } };
  const state = { current: null, threads: [] };
  const fetch = async (path: string) => {
    posts.push(path);
    return path === "/api/threads"
      ? { status: 400, json: async () => ({ ok: false, error: "被拒绝", data: { threadId: "mobile", firstMessage: "rejected" } }) }
      : { status: 200, json: async () => ({ ok: true, data: {} }) };
  };
  const actions = new Function("state", "$", "fetch", "toast", "noop", `
    const token = "fake", can = () => true, ui = { screen: "project" }, m = { onDraft: noop };
    const autosize = noop, connectSocket = noop, loadThreads = noop, holdOfflineSend = noop, closeSheet = noop;
    const projectsOf = () => [], baseName = path => path;
    let create;
    const openSheet = (_, build) => build({ isConnected: true, append: noop, addEventListener: noop });
    const el = tag => tag === "button" ? (create = {}) : { append: noop };
    ${section("async function api(", "// 一次只暂存")}
    ${section("const savedDrafts =", "/** 新聊天：和 Codex 桌面")}
    ${section("async function sendMessage(", "async function interrupt()")}
    ${section("function openNewSheet(", "function openFolderSheet(")}
    function openChat(id) { switchConversation(id); }
    openNewSheet("/project", null, { name: "", text: "首条文字" });
    return { create, sendMessage };
  `)(state, (id: keyof typeof inputs) => inputs[id], fetch, (message: string) => errors.push(message), noop);
  await actions.create.onclick();
  assert.equal(state.current, "mobile");
  assert.equal(inputs.mInput.value, "首条文字");
  assert.deepEqual(errors, ["被拒绝"]);
  await actions.sendMessage("mInput");
  assert.deepEqual(posts, ["/api/threads", "/api/threads/mobile/messages"]);
  assert.equal(inputs.mInput.value, "");
});

function offlineFixture() {
  const me = { kind: "device", id: "paired-device", role: "message" };
  const state = { current: "original", me, busy: false, currentArchived: false };
  const navigator = { onLine: false };
  const document = { hidden: false };
  const pending: unknown[] = [];
  const calls: string[] = [];
  let timer: (() => void) | undefined;
  let inputListener: (() => void) | undefined;
  const button = { hidden: true, onclick: null as (() => void) | null };
  const input = {
    value: "draft",
    addEventListener(type: string, handler: () => void) { assert.equal(type, "input"); inputListener = handler; },
    removeEventListener() { inputListener = undefined; },
  };
  const controls = new Map<string, unknown>([
    ["input", input], ["mInput", input], ["cxOfflineSend", button], ["mOfflineSend", button], ["gate", { hidden: true }],
  ]);
  const options = { confirm: true, api: async () => me, style: "chat", sendFails: false };
  const { holdOfflineSend, flushOfflineSend } = new Function(
    "state", "$", "navigator", "document", "api", "toast", "can", "styleNow", "m", "confirm", "setTimeout", "clearTimeout",
    section("let offlineSend = null;", "/** 页面不在前台时提醒") + "\nreturn { holdOfflineSend, flushOfflineSend };",
  )(state, (id: string) => controls.get(id), navigator, document,
    async (method: string, path: string) => { calls.push(method + " " + path); return options.api(); },
    noop, () => me.role !== "view", () => options.style, { pending: () => pending }, () => options.confirm,
    (fn: () => void, delay: number) => { assert.equal(delay, 300000); timer = fn; }, () => { timer = undefined; });
  const hold = () => holdOfflineSend(options.style === "chat" ? "mInput" : "input", input.value, pending, async () => {
    calls.push("POST " + state.current);
    if (options.sendFails) throw new Error("unknown delivery");
  });
  return { state, navigator, document, pending, calls, options, input, hold, button, flush: flushOfflineSend,
    edit: () => inputListener?.(), expire: () => timer?.() };
}

test("两种会话视图仅在确认后暂存一条纯文字，前台联网并复核设备后只发送一次", async () => {
  for (const style of ["chat", "codex"]) {
    const f = offlineFixture();
    f.options.style = style;
    assert.equal(f.hold(), true);
    assert.equal(f.button.hidden, false);
    await f.flush();
    f.navigator.onLine = true;
    f.document.hidden = true;
    await f.flush();
    assert.deepEqual(f.calls, []);
    f.document.hidden = false;
    await Promise.all([f.flush(), f.flush()]);
    assert.equal(f.button.hidden, true);
    f.expire();
    await f.flush();
    assert.deepEqual(f.calls, ["GET /me", "POST original"]);
  }
  assert.match(script, /return sendMessage\("input"\)/);
  assert.match(script, /return sendMessage\("mInput"\)/);
  assert.match(script, /holdOfflineSend\(inputId, text, draft.pending, \(\) => sendMessage\(inputId\)\)/);
  assert.match(script, /function onWake\(\) \{[\s\S]*?void flushOfflineSend\(\)/);
});

test("离线待发在编辑、取消、过期、切换会话或权限变化时撤销，不能借机发送附件", async () => {
  type Fixture = ReturnType<typeof offlineFixture>;
  const cases: ((f: Fixture) => void)[] = [
    f => f.edit(), f => f.expire(), f => f.button.onclick!(), f => { f.state.current = "other"; },
    f => { f.state.currentArchived = true; }, f => { f.input.value = "changed"; }, f => { f.options.style = "mirror"; },
    f => { f.pending.push({ path: "file" }); }, f => { f.state.busy = true; },
    f => { f.options.api = async () => ({ ...f.state.me, role: "view" }); },
    f => { f.options.api = async () => ({ ...f.state.me, id: "another" }); },
    f => { f.options.api = async () => { f.edit(); return f.state.me; }; },
    f => { f.options.api = async () => { throw new Error("offline"); }; },
  ];
  for (const change of cases) {
    const f = offlineFixture();
    f.hold();
    change(f);
    f.navigator.onLine = true;
    await f.flush();
    assert.equal(f.button.hidden, true);
    assert.ok(f.calls.every(call => call === "GET /me"));
  }
  for (const condition of ["cancel", "file", "new", "readonly"]) {
    const f = offlineFixture();
    if (condition === "cancel") f.options.confirm = false;
    if (condition === "file") f.pending.push({});
    if (condition === "new") f.state.current = "";
    if (condition === "readonly") f.state.me.role = "view";
    assert.ok(f.hold());
    assert.equal(f.button.hidden, true);
  }
});

test("已发出但结果未知的文字不因再次联网而重试，保留原输入框", async () => {
  const f = offlineFixture();
  f.options.sendFails = true;
  f.hold();
  f.navigator.onLine = true;
  await f.flush();
  await f.flush();
  assert.deepEqual(f.calls, ["GET /me", "POST original"]);
  assert.equal(f.input.value, "draft");
  assert.equal(f.button.hidden, true);
  assert.equal(f.hold(), false, "正常联网时由原发送逻辑处理");
});

type ProjectThread = { id: string; title: string; cwd: string; updatedAt: number; status?: string; project?: { id: string; name: string; cwd: string } };
type ProjectGroup = { key: string; name: string; cwd: string; threads: ProjectThread[]; updatedAt: number; running: number };
type SideNode = {
  tag: string; className: string; text?: string; title?: string; children: SideNode[]; textContent?: string; hidden?: boolean;
  innerHTML?: string; onclick?: (event?: { stopPropagation(): void }) => void;
  setAttribute(): void; querySelector(): SideNode; replaceChildren(...items: SideNode[]): void; append(...items: SideNode[]): void;
};

/** 侧栏和项目页用的最小 DOM：只记下给了什么文字、点了谁。 */
function sideNode(tag: string, className = "", text?: string): SideNode {
  const node: SideNode = { tag, className, text, children: [], setAttribute: noop, querySelector: () => sideNode("span"), replaceChildren: noop, append: noop };
  node.replaceChildren = (...items) => { node.children = items; };
  node.append = (...items) => { node.children.push(...items); };
  return node;
}

function projectHelpers() {
  return new Function("state", `
    ${section("const isRunning =", "function renderThreads(")}
    return { projectsOf, baseName, cwdName };
  `)({ threads: [], recentThreads: [] }) as {
    projectsOf(threads: ProjectThread[]): ProjectGroup[];
    baseName(path: string): string;
    cwdName(cwd: string): string;
  };
}

const byRecent = (a: ProjectThread, b: ProjectThread) => b.updatedAt - a.updatedAt;

/** 一个 Codex 项目（工作目录在项目目录下，另有一个被挪进来的无项目会话）和一个不在任何项目里的目录。 */
function projectThreads(): { ielts: { id: string; name: string; cwd: string }; rows: ProjectThread[] } {
  const ielts = { id: "p1", name: "雅思学习项目文档", cwd: "E:\\data\\文档\\项目\\雅思" };
  const row = (id: string, cwd: string, updatedAt: number, project?: { id: string; name: string; cwd: string }): ProjectThread =>
    ({ id, title: `会话 ${id}`, cwd, updatedAt, project });
  return { ielts, rows: [
    row("in-root", ielts.cwd, 30, ielts),
    row("moved", "E:\\data\\ai\\codex\\2026-12-25\\new-chat", 40, ielts),
    { ...row("ding", "E:\\data\\ai\\codex\\2026-12-25\\new-chat-3", 50), status: "active" },
    row("dog", "E:\\data\\ai\\codex\\2026-12-25\\new-chat-3", 20),
  ] };
}

test("会话按 Codex 项目分组并显示项目名：归属优先于工作目录，其余按目录；Windows 目录不再显示整条路径", () => {
  const { ielts, rows } = projectThreads();
  const state = { threads: [], recentThreads: null as ProjectThread[] | null };
  const { projectsOf, baseName, cwdName } = new Function("state", `
    ${section("const isRunning =", "function renderThreads(")}
    return { projectsOf, baseName, cwdName };
  `)(state) as ReturnType<typeof projectHelpers>;
  assert.equal(baseName("E:\\data\\ai\\codex\\2026-12-25\\1"), "1");
  assert.equal(baseName("/home/me/demo/"), "demo");
  assert.equal(baseName(""), "未记录项目");

  const [folder, project] = projectsOf(rows);
  assert.equal(project.key, "project:p1");
  assert.equal(project.name, "雅思学习项目文档");
  assert.equal(project.cwd, ielts.cwd, "在这个项目新建会话用项目目录");
  assert.deepEqual(project.threads.map(thread => thread.id), ["in-root", "moved"], "被挪进项目的无项目会话按归属归进来");
  assert.equal(project.updatedAt, 40);
  assert.equal(folder.key, "cwd:E:\\data\\ai\\codex\\2026-12-25\\new-chat-3");
  assert.equal(folder.name, "new-chat-3", "不在任何项目里的会话仍按目录分组、显示目录名");
  assert.deepEqual(folder.threads.map(thread => thread.id), ["ding", "dog"]);
  assert.equal(folder.running, 1);
  assert.equal(folder.updatedAt, 50);

  // 旧服务不带归属：全部按目录分组。
  assert.deepEqual(projectsOf(rows.map(({ project: assigned, ...rest }) => rest)).map(group => group.name), ["new-chat-3", "new-chat", "雅思"]);

  state.recentThreads = rows;
  assert.equal(cwdName(ielts.cwd), "雅思学习项目文档", "新建会话时选了项目目录，显示项目名");
  assert.equal(cwdName("E:\\data\\ai\\codex\\2026-12-25\\new-chat-3"), "new-chat-3");

  // 不同日期下的同名目录带上上一级目录区分，不重复的目录名保持简短。
  const twins: ProjectThread[] = [
    { id: "a", title: "a", cwd: "E:\\data\\ai\\codex\\2026-12-24\\new-chat-7", updatedAt: 3 },
    { id: "b", title: "b", cwd: "E:\\data\\ai\\codex\\2026-12-25\\new-chat-7", updatedAt: 2 },
    { id: "c", title: "c", cwd: "E:\\data\\ai\\codex\\2026-12-25\\new-chat-3", updatedAt: 1 },
  ];
  assert.deepEqual(projectsOf(twins).map(group => group.name), ["2026-12-24/new-chat-7", "2026-12-25/new-chat-7", "new-chat-3"]);
  state.recentThreads = twins;
  assert.equal(cwdName("E:\\data\\ai\\codex\\2026-12-24\\new-chat-7"), "2026-12-24/new-chat-7");
});

test("Codex 样式侧栏显示项目名，展开状态跟着分组走，在项目里新建会话落在项目目录", () => {
  const { ielts, rows } = projectThreads();
  const { projectsOf } = projectHelpers();
  const nodes: Record<string, SideNode> = { cxArchived: sideNode("button"), cxResults: sideNode("span"), cxProjects: sideNode("div"), threads: sideNode("div") };
  const state = { query: "", archived: false, current: null as string | null, draftCwd: ielts.cwd, expanded: new Set<string>(), threads: rows };
  const listed: string[] = [];
  const started: string[] = [];
  // 只记项目下面展开出来的会话；「最近」那一栏本来就平铺列出全部会话。
  const renderSide = new Function("state", "$", "el", "CX", "can", "projectsOf", "byRecent", "threadRow", "newChat", "moreThreads", `
    ${section("function renderSide()", "function threadRow(")}
    return renderSide;
  `)(state, (id: string) => nodes[id], sideNode, { folder: "folder", folderOpen: "open", compose: "compose" }, () => true, projectsOf, byRecent,
     (thread: ProjectThread, child: boolean) => {
       if (child) listed.push(thread.id);
       return sideNode("div", "child", thread.id);
     }, (cwd: string) => started.push(cwd), () => []);

  renderSide();
  const [folder, project] = nodes.cxProjects.children;
  assert.equal(project.className, "cx-row active", "新聊天选中的项目高亮");
  assert.equal(project.children[0].text, "雅思学习项目文档");
  assert.equal(project.children[1].text, "2");
  assert.equal(project.title, ielts.cwd, "悬停仍能看到项目目录");
  assert.equal(folder.children[0].text, "new-chat-3");
  assert.deepEqual(listed, []);

  project.onclick?.();
  assert.deepEqual(state.expanded, new Set(["project:p1"]));
  assert.deepEqual(listed, ["moved", "in-root"], "项目里的会话按最近活动排在项目下面");
  project.children[2].onclick?.({ stopPropagation: noop });
  assert.deepEqual(started, [ielts.cwd], "在这个项目新建会话：用项目目录");
  folder.onclick?.();
  assert.deepEqual(state.expanded, new Set(["project:p1", "cwd:E:\\data\\ai\\codex\\2026-12-25\\new-chat-3"]));
  // 分组行的名字在它的 span 里，会话行的文字在行上。
  assert.deepEqual(
    nodes.cxProjects.children.map(node => node.children[0]?.text ?? node.text),
    ["new-chat-3", "ding", "dog", "雅思学习项目文档", "moved", "in-root"],
    "两个分组都展开：分组按最近活动排，组内会话也是",
  );
});

test("聊天样式的项目页按分组列出会话，被挪进项目的会话也在其中", () => {
  const { rows } = projectThreads();
  const { projectsOf } = projectHelpers();
  const ui = { project: null as Pick<ProjectGroup, "key" | "name"> | null };
  const state = { threads: rows, current: null as string | null };
  const nodes: Record<string, SideNode> = { mProjectTitle: sideNode("h2"), mProjectNew: sideNode("button"), mProjectRows: sideNode("div") };
  const counts: Record<string, number> = {};
  const opened: string[] = [];
  const renderProject = new Function(
    "ui", "state", "$", "setBackCount", "can", "projectsOf", "byRecent", "el", "unread", "isRunning", "document", "relative", "threadTitle",
    "firstChar", "chatTime", "openChat", "rowNode", "avatarNode", "moreThreads",
    `
    ${section("function renderProject()", "// ---------- 对话 ----------")}
    return renderProject;
  `)(ui, state, (id: string) => nodes[id], (id: string, count: number) => { counts[id] = count; }, () => true, projectsOf, byRecent, sideNode,
     (thread: ProjectThread) => thread.id === "dog", (thread: ProjectThread) => thread.status === "active",
     { createTextNode: (text: string) => ({ text }) }, () => "", (thread: ProjectThread) => thread.title, () => "会", () => "",
     (id: string) => opened.push(id),
     (props: { title: string; onClick: () => void }) => {
       const node = sideNode("div", "row", props.title);
       node.onclick = props.onClick;
       return node;
     }, () => sideNode("div", "avatar"), () => []);

  ui.project = projectsOf(rows).find(group => group.key === "project:p1")!;
  renderProject();
  assert.equal(nodes.mProjectTitle.textContent, "雅思学习项目文档（2）");
  assert.deepEqual(nodes.mProjectRows.children.map(node => node.text), ["会话 moved", "会话 in-root"]);
  assert.deepEqual([counts.mProjectBackCount, nodes.mProjectNew.hidden], [1, false], "其他分组里未读的会话数；能发消息就能新建");
  nodes.mProjectRows.children[0].onclick?.();
  assert.deepEqual(opened, ["moved"]);

  assert.match(section("function renderList()", "// ---------- 项目（会话）----------"), /openProject\(project\)/);
  assert.match(section("function openProject(", "function openChat("), /ui\.project = project/);
  assert.match(script, /\$\("mProjectNew"\)\.onclick = \(\) => openNewSheet\(ui\.project\?\.cwd\)/);
});
