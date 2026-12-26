import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

const inject = (name: string) => readFile(new URL(`../../../assets/inject/renderer-inject/${name}`, import.meta.url), "utf8");
// 分页读取在 91-remote-events.js，和会话视图在同一个作用域里。
const source = await inject("91-remote-events.js") + await inject("91-remote-sessions.js");

type Args = Record<string, unknown>;
function bind(client: Args, ready: boolean | Args = true) {
  const page: { __codexPlusRemoteSession?: (action: string, params: Args) => Promise<{ unavailable?: boolean; value?: any }> } = {};
  new Function("window", "codexPlusInjectionStillCurrent", "codexRspackRuntime", "codexPlusAppServerClient", source)(
    page, () => true, () => ready, (host: string) => {
      assert.equal(host, "local");
      return { getHostId: () => "local", getConversation: () => null, ...client };
    },
  );
  return page.__codexPlusRemoteSession!;
}

function automationBridge(projects: Args, existing: Args = {}) {
  const writes: Args[] = [];
  const save = (data: Args) => { writes.push(data); return data; };
  const localAutomations = { list: () => ({ items: [{ id: "job", kind: "cron", ...existing }] }), create: save, update: save };
  const call = bind({}, { c: [{ exports: { appServices: { localAutomations, projects }, setAppServices: () => {} } }] });
  return { writes, run: async (params: Args) => (await call("automations", { id: "job", name: "QA", prompt: "check", model: "m", rrule: "FREQ=DAILY", ...params })).value };
}

test("定时任务按独立项目根目录绑定原生 ID，改目录后不能仍指向旧项目", async () => {
  const projects = { getLocalProjects: () => ({ a: { rootPaths: ["/a"] }, b: { rootPaths: ["C:\\QA"] }, multi: { rootPaths: ["/a", "/b"] } }) };
  const { run, writes } = automationBridge(projects, { target: { type: "project", projectId: "a" }, cwds: ["/a"] });
  await run({ op: "create", cwd: "/a/" });
  await run({ op: "update", cwd: "c:/qa" });
  await run({ op: "toggle", status: "PAUSED" });
  await run({ op: "update", cwd: "" });
  assert.deepEqual(writes.map(w => [w.projectId, w.cwds]), [["a", ["/a"]], ["b", ["C:\\QA"]], ["a", ["/a"]], [null, []]]);
});

test("未知目录先确认；桌面拒绝、返回不同目录或项目重名时不写任务", async () => {
  let added = 0;
  const projects = { getLocalProjects: () => ({}), createLocal: (input: Args) => {
    assert.equal(input.setActive, false);
    assert.equal(input.initializeDefaultWorkspaceGitRepository, false);
    assert.deepEqual(input.sources, ["/qa"]);
    added++;
    return added === 1 ? null : { projectId: "new", rootPaths: [added === 2 ? "/elsewhere" : "/qa"] };
  } };
  const { run, writes } = automationBridge(projects);
  const create = { op: "create", cwd: "/qa" };
  assert.deepEqual(await run(create), { needsProject: true });
  assert.equal(added, 0);
  const confirmed = { ...create, createProject: true };
  await assert.rejects(run(confirmed), /未确认工作目录/);
  await assert.rejects(run(confirmed), /未确认工作目录/);
  assert.equal(writes.length, 0);
  await run(confirmed);
  assert.equal(writes[0].projectId, "new");
  projects.getLocalProjects = () => ({ a: { rootPaths: ["/qa"] }, b: { rootPaths: ["/qa"] } });
  await assert.rejects(run(confirmed), /多个 Codex 项目/);
  assert.equal(writes.length, 1);
});

const threadId = "session-1";
const input = [{ type: "text", text: "测试" }];
const running = { id: threadId, hostId: "local", threadRuntimeStatus: { type: "active" } };

test("没有新版管理器或不是本机时明确让出；操作派发后报错绝不重试", async () => {
  assert.deepEqual(await bind({}, false)("send", { threadId, input }), { unavailable: true });
  assert.deepEqual(await bind({ getHostId: () => "other" })("send", { threadId, input }), { unavailable: true });
  let writes = 0;
  const call = bind({ sendRequest: () => { writes++; throw Error("桌面已接收但回包丢失"); } });
  await assert.rejects(call("create", { cwd: "/project" }), /回包丢失/);
  assert.equal(writes, 1);
  await assert.rejects(call("thread/delete", { threadId }), /不支持/);
  assert.equal(writes, 1);
});

test("原生建会话保留项目和标题；只恢复未加载会话，发送和插话不会同时触发", async () => {
  const requests: [string, Args][] = [];
  let active = false;
  const call = bind({
    getThreadExecutionState: () => ({ inProgress: active, activeTurnId: active ? "turn-2" : null }),
    sendRequest: (method: string, params: Args) => {
      requests.push([method, params]);
      return { thread: { id: threadId, projectId: "p", status: { type: active ? "active" : "notLoaded" } } };
    },
  });
  assert.equal((await call("create", { cwd: "/work", name: "会话", projectId: "p", hostId: "other" })).value, threadId);
  assert.deepEqual(requests.splice(0), [["thread/start", { historyMode: "paginated", cwd: "/work", projectId: "p" }], ["thread/name/set", { threadId, name: "会话" }]]);
  assert.equal((await call("send", { threadId, input })).value.kind, "start");
  assert.deepEqual(requests.splice(0).map(r => r[0]), ["thread/read", "thread/resume", "turn/start"]);
  active = true;
  assert.equal((await call("send", { threadId, input })).value.kind, "steer");
  await call("interrupt", { threadId });
  assert.deepEqual(requests.map(r => r[0]), ["thread/read", "turn/steer", "thread/read", "turn/interrupt"]);
  assert.equal(requests[1][1].expectedTurnId, "turn-2");
  assert.equal(requests[3][1].turnId, "turn-2");
});

test("合并原生历史与进行中的流式正文，增量订阅结束时释放句柄", async () => {
  let disposed = 0, reads = 0;
  const call = bind({
    getConversation: () => running,
    subscribe: ({ listener }: { listener: (event: Args) => void }) => {
      listener({ params: { threadId } });
      return Promise.resolve({ [Symbol.dispose]() { disposed++; } });
    },
    sendRequest: () => { reads++; return { thread: { id: threadId, turns: [
      { id: "a", items: [] }, { id: "b", items: [] }, { id: "c", status: "inProgress", items: [] },
    ] } }; },
    getLoadedConversationHistory: () => ({ turns: [{ turnId: "c", status: "inProgress", items: [{ type: "agentMessage", text: "正在生成" }] }] }),
  });
  const { value } = await call("view", { threadId, limit: 2 });
  assert.equal(value.truncatedTurns, 1);
  assert.equal("earlierCursor" in JSON.parse(JSON.stringify(value)), false);
  assert.deepEqual(value.turns.map((t: Args) => t.turnId), ["b", "c"]);
  assert.equal(value.turns[1].items[0].text, "正在生成");
  const { value: tail } = await call("view", { threadId, limit: 2, active: true, wait: true });
  assert.equal(tail.tailOnly, true);
  assert.equal(reads, 1);
  assert.equal(disposed, 1);
  const { value: page } = await call("view", { threadId, limit: 2, before: "b" });
  assert.equal(page.turns[0].id, "a");
});

test("字节预算裁掉首轮时退回锚点翻页，原生明确读完时保留 null", () => {
  const clip = new Function("window", source + "\nreturn codexPlusApplyTurnsByteBudget;")({});
  const turns = [{ id: "a", items: [{ text: "x".repeat(200) }] }, { id: "b", items: [] }];
  const page = JSON.parse(JSON.stringify(clip(turns, 2, "bound-to-a", 80)));
  assert.equal("earlierCursor" in page, false);
  assert.equal(page.truncatedTurns, 3);
  assert.equal(page.turns[0].id, "b");
  assert.equal(clip(turns, 0, null, 1000).earlierCursor, null);
});

test("新一轮还没进分页历史时，窗口第一轮仍和更早历史的游标对得上，整页不超过上限", async () => {
  const saved = ["a", "b", "c", "d", "e"].map(id => ({ id, status: "completed", items: [] }));
  let state: Args = running;
  const call = bind({
    getConversation: () => state,
    getLoadedConversationHistory: () => ({ turns: [{ turnId: "f", status: "inProgress", items: [] }] }),
    sendRequest: (method: string, { cursor, limit }: { cursor?: string; limit: number }) => {
      if (method === "thread/read") return { thread: { id: threadId, historyMode: "paginated" } };
      assert.equal(method, "thread/turns/list");
      const rows = saved.slice().reverse(), start = Number(cursor ?? 0), end = start + limit;
      return { data: rows.slice(start, end), nextCursor: end < rows.length ? String(end) : null };
    },
  });
  const ids = (value: { turns: Args[] }) => value.turns.map(t => t.turnId ?? t.id);
  const { value } = await call("view", { threadId, limit: 3 });
  // Rust 端的 build_view 还会按同一上限再裁一次，多出一轮同样会丢掉游标对应的那轮。
  assert.deepEqual(ids(value), ["d", "e", "f"]);
  assert.equal(value.truncatedTurns, 3);
  const { value: older } = await call("view", { threadId, limit: 3, before: value.turns[0].turnId, cursor: value.earlierCursor });
  assert.deepEqual(ids(older), ["a", "b", "c"]);
  state = { ...running, threadRuntimeStatus: { type: "idle" } };
  assert.deepEqual(ids((await call("view", { threadId, limit: 3 })).value), ["c", "d", "e"]);
});

test("只应答当前会话待处理的请求，包括编号 0；拒绝串会话与重复审批", async () => {
  const request = { id: 0, method: "item/commandExecution/requestApproval", params: { threadId } };
  const received: unknown[][] = [];
  const call = bind({ getConversation: () => ({ ...running, requests: received.length ? [] : [request] }),
    replyWithCommandExecutionApprovalDecision: (...args: unknown[]) => { received.push(args); } });
  const params = { threadId, requestId: 0, body: { decision: "decline" } };
  await assert.rejects(call("respond", { ...params, threadId: "different" }), /不是本机/);
  await call("respond", params);
  await assert.rejects(call("respond", params), /已被处理/);
  assert.deepEqual(received, [[threadId, 0, "decline"]]);
});

// 和普通命令确认分开测。这里只用模拟的请求，不修改系统的应用授权。
function appApproval(modes = ["session", "always"]) {
  return {
    id: 0, method: "mcpServer/elicitation/request", completed: false,
    params: {
      threadId, turnId: "turn-1", serverName: "cua_repl", mode: "form",
      requestedSchema: { type: "object", properties: {} as Args },
      _meta: { connector_id: "computer-use", codex_approval_kind: "mcp_tool_call", callId: "call-1",
        tool_name: "get_app_state", tool_params: { app: "com.apple.calculator" },
        tool_params_display: [{ name: "app", value: "Calculator" }],
        riskLevel: "high", subtitle: "Check this app", persist: modes },
    },
  };
}

function approvalClient(request = appApproval()) {
  const replies: unknown[][] = [];
  const state = { ...running, title: "Test", requests: [request], turns: ["HISTORY PRIVATE"], threadAccess: "private" };
  const call = bind({
    sendRequest: (method: string, args: Args) => {
      assert.equal(method, "thread/loaded/list");
      return args.cursor ? { data: [threadId], nextCursor: null } : { data: ["other"], nextCursor: "next" };
    },
    getConversation: (id: string) => id === threadId ? state : null,
    replyWithMcpServerElicitationResponse: (...args: unknown[]) => { replies.push(args); state.requests = []; },
  });
  return { call, state, replies };
}

test("应用审批仅返回匹配的本机卡片，跨分页保留编号，不带消息正文", async () => {
  const { call, state } = approvalClient();
  const [card] = (await call("cuPending", {})).value;
  assert.deepEqual(card, { id: card.id, app: "Calculator", title: "Test", bundleId: "com.apple.calculator",
    highRisk: true, warning: "Check this app", canAlways: true, autoEligible: false });
  assert.equal((await call("cuPending", {})).value[0].id, card.id);
  state.threadAccess = "shared";
  assert.deepEqual((await call("cuPending", {})).value, []);
  state.threadAccess = "private";
  for (const update of [
    (r: ReturnType<typeof appApproval>) => { r.completed = true; },
    (r: ReturnType<typeof appApproval>) => { r.params.threadId = "elsewhere"; },
    (r: ReturnType<typeof appApproval>) => { r.params.mode = "url"; },
    (r: ReturnType<typeof appApproval>) => { r.params.serverName = "other"; },
    (r: ReturnType<typeof appApproval>) => { r.params._meta.connector_id = "browser"; },
    (r: ReturnType<typeof appApproval>) => { r.params.requestedSchema.properties = { text: { type: "string" } }; },
  ]) {
    const req = appApproval();
    update(req);
    state.requests = [req];
    assert.deepEqual((await call("cuPending", {})).value, []);
  }
});

test("拒绝、本次会话、始终允许按官方选项回传，双击只能派发一次", async () => {
  for (const decision of ["session", "always", "decline"]) {
    const { call, replies } = approvalClient();
    const [{ id }] = (await call("cuPending", {})).value;
    const results = await Promise.all([call("cuReply", { id, decision }), call("cuReply", { id, decision })]);
    assert.deepEqual(results.map(r => r.value), [{ ok: true }, { stale: true }]);
    assert.deepEqual(replies, [[threadId, 0, decision === "decline" ? { action: "decline", content: null }
      : { action: "accept", content: {}, _meta: { persist: decision } }]]);
    assert.deepEqual((await call("cuPending", {})).value, []);
  }
});

test("旧卡、变更后的权限、过期或复用的请求不能越权批准", async () => {
  const { call, state, replies } = approvalClient(appApproval(["session"]));
  const [{ id, canAlways }] = (await call("cuPending", {})).value;
  assert.equal(canAlways, false);
  await assert.rejects(call("cuReply", { id, decision: "always" }), /授权范围/);
  await assert.rejects(call("cuReply", { id, decision: "auto" }), /授权范围/);
  for (const change of ["handled", "call", "turn", "app", "scope", "warning"]) {
    const r = appApproval(["session"]);
    if (change === "handled") r.completed = true;
    if (change === "call") r.params._meta.callId = "new-call";
    if (change === "turn") r.params.turnId = "another-turn";
    if (change === "app") r.params._meta.tool_params.app = "other";
    if (change === "scope") r.params._meta.persist.push("always");
    if (change === "warning") r.params._meta.subtitle = "Changed";
    state.requests = [appApproval(["session"])];
    const [fresh] = (await call("cuPending", {})).value;
    state.requests = [r];
    assert.deepEqual((await call("cuReply", { id: fresh.id, decision: "session" })).value, { stale: true });
  }
  assert.equal(replies.length, 0);
});

test("没有缓存标题时只读取会话名称，不取正文，重复刷新不重读", async () => {
  let reads = 0;
  const call = bind({
    getConversation: () => ({ ...running, requests: [appApproval()] }),
    sendRequest: (method: string, params: Args) => {
      if (method === "thread/loaded/list") return { data: [threadId] };
      assert.equal(method, "thread/read");
      assert.deepEqual(params, { threadId, includeTurns: false });
      reads++;
      return { thread: { id: threadId, name: "Test chat", preview: "private" } };
    },
  });
  for (let i = 0; i < 2; i++) {
    const [card] = (await call("cuPending", {})).value;
    assert.equal(card.title, "Test chat");
    assert.ok(!JSON.stringify(card).includes("private"));
  }
  assert.equal(reads, 1);
});

function ordinaryApp() {
  const req = appApproval();
  req.params._meta.riskLevel = "low";
  req.params._meta.subtitle = "";
  return req;
}

test("自动策略只能授予当前会话，应用标识不匹配时拒绝，不能升级为始终允许", async () => {
  const { call, replies } = approvalClient(ordinaryApp());
  const [card] = (await call("cuPending", {})).value;
  assert.equal(card.autoEligible, true);
  const args = { id: card.id, bundleId: card.bundleId, decision: "always" };
  assert.deepEqual((await call("cuAutoSession", { ...args, bundleId: "another.id" })).value, { stale: true });
  assert.deepEqual((await call("cuAutoSession", args)).value, { ok: true });
  assert.deepEqual(replies, [[threadId, 0, { action: "accept", content: {}, _meta: { persist: "session" } }]]);
});

test("高风险、未知风险、带警告、额外确认和非普通应用操作不能自动审批", async () => {
  for (const patch of [{ riskLevel: "high" }, { riskLevel: "medium" }, { riskLevel: undefined },
    { subtitle: "check first" }, { tool_name: "audio_recording" }, { codex_request_type: "approval_request" },
    { tool_params: { app: "com.apple.calculator", other: true } }]) {
    const req = ordinaryApp();
    Object.assign(req.params._meta, patch);
    const { call, replies } = approvalClient(req);
    const [card] = (await call("cuPending", {})).value;
    assert.equal(card.autoEligible, false);
    assert.deepEqual((await call("cuAutoSession", card)).value, { stale: true });
    assert.equal(replies.length, 0);
  }
});

test("风险在派发前变化即失效，回包丢失不再自动派发", async () => {
  const { call, replies, state } = approvalClient(ordinaryApp());
  const [card] = (await call("cuPending", {})).value;
  state.requests[0].params._meta.riskLevel = "medium";
  assert.deepEqual((await call("cuAutoSession", card)).value, { stale: true });
  assert.equal(replies.length, 0);
  let count = 0;
  const lost = bind({
    sendRequest: () => ({ data: [threadId] }),
    getConversation: () => ({ ...running, title: "A", requests: [ordinaryApp()] }),
    replyWithMcpServerElicitationResponse: () => { count++; throw Error("lost"); },
  });
  const [first] = (await lost("cuPending", {})).value;
  await assert.rejects(lost("cuAutoSession", first), /lost/);
  const [again] = (await lost("cuPending", {})).value;
  assert.equal(again.autoEligible, false);
  assert.deepEqual((await lost("cuAutoSession", again)).value, { stale: true });
  assert.equal(count, 1);
});

test("列表查询区分全文搜索与标题搜索", async () => {
  const calls: [string, Args][] = [];
  const call = bind({
    sendRequest: (method: string, params: Args) => {
      calls.push([method, params]);
      return { data: [] };
    },
  });
  await call("list", { searchTerm: "远控", archived: false });
  await call("list", { searchTerm: "远控", titleSearch: true, archived: false });
  await call("list", { archived: true });
  assert.deepEqual(calls.map(c => c[0]), ["thread/search", "thread/list", "thread/list"]);
  assert.equal(calls[0][1].searchTerm, "远控");
  assert.equal(calls[1][1].searchTerm, "远控");
  assert.equal(calls[2][1].archived, true);
});

test("三条 view 路径统一裁剪大 diff、大工具输出与内联 base64 图片（#3898）", async () => {
  const hugeDiff = "d".repeat(90_000);
  const hugeResult = "r".repeat(90_000);
  const hugeImg = `data:image/png;base64,${"A".repeat(25_000)}`;
  const mkTurn = (id: string) => ({
    id,
    status: "completed",
    items: [
      { type: "fileChange", changes: [{ path: "a.ts", diff: hugeDiff }] },
      { type: "mcpToolCall", arguments: hugeResult, result: hugeResult },
      { type: "userMessage", content: [{ type: "image", url: hugeImg }] },
    ],
  });
  const call = bind({
    getConversation: () => ({ id: threadId, hostId: "local", threadRuntimeStatus: { type: "idle" } }),
    sendRequest: (method: string, params: Args) => {
      if (method === "thread/read") return { thread: { id: threadId, turns: [mkTurn("t1"), mkTurn("t2")] } };
      if (method === "thread/turns/list") return { data: [mkTurn("t0")], nextCursor: null };
      throw Error(`unexpected ${method} ${JSON.stringify(params)}`);
    },
  });
  // 1. 初始 view 路径
  const { value: initial } = await call("view", { threadId, limit: 5 });
  assert.ok(initial.turns[0].items[0].changes[0].diff.length < 70_000);
  assert.ok(initial.turns[0].items[1].result.length < 70_000);
  assert.equal(initial.turns[0].items[2].content[0].url, "[inline image omitted]");

  // 2. before 无 cursor 路径
  const { value: beforeOnly } = await call("view", { threadId, limit: 5, before: "t2" });
  assert.ok(beforeOnly.turns[0].items[0].changes[0].diff.length < 70_000);
  assert.equal(beforeOnly.turns[0].items[2].content[0].url, "[inline image omitted]");

  // 3. before && cursor 路径
  const cursor = JSON.stringify({ threadId, before: "t1", token: "tok" });
  const { value: paged } = await call("view", { threadId, limit: 5, before: "t1", cursor });
  assert.ok(paged.turns[0].items[0].changes[0].diff.length < 70_000);
  assert.ok(paged.turns[0].items[1].arguments.length < 70_000);
  assert.equal(paged.turns[0].items[2].content[0].url, "[inline image omitted]");
});
