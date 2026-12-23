const test = require("node:test");
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const vm = require("node:vm");

const eventsSource = readFileSync(`${__dirname}/renderer-inject/91-remote-events.js`, "utf8");
const sessionsSource = readFileSync(`${__dirname}/renderer-inject/91-remote-sessions.js`, "utf8");

function createHarness({ client, appServices = null } = {}) {
  const windowObj = {};
  const context = vm.createContext({
    window: windowObj,
    globalThis: {},
    setTimeout,
    clearTimeout,
    Promise,
    Map,
    Set,
    Array,
    Object,
    String,
    Number,
    Boolean,
    JSON,
    Math,
    Date,
    Error,
    RegExp,
    Symbol,
    codexPlusInjectionStillCurrent: () => true,
    codexRspackRuntime: async () => ({
      c: appServices ? { mod1: { exports: { appServices, setAppServices: () => {} } } } : {},
    }),
    codexPlusAppServerClient: async () => client,
  });
  // 模拟没有 crypto 全局对象的 node:vm 环境，验证兜底逻辑。
  context.globalThis = context;
  vm.runInContext(`(function() {\n${eventsSource}\n${sessionsSource}\n})();`, context, {
    filename: "91-remote-sessions-test.js",
  });
  return {
    call: (action, params) => windowObj.__codexPlusRemoteSession(action, params),
    windowObj,
  };
}

function createMockClient({ initialThreads = {}, initialConversations = {}, manualTitles = new Set() } = {}) {
  const threads = new Map(Object.entries(initialThreads).map(([id, t]) => [id, structuredClone(t)]));
  const conversations = new Map(Object.entries(initialConversations).map(([id, c]) => [id, structuredClone(c)]));
  const listeners = new Set();
  const requests = [];
  let seq = 0;

  function emit(method, params) {
    for (const sub of listeners) {
      if (!sub.methods || sub.methods.includes(method)) {
        sub.listener({ method, params });
      }
    }
  }

  const client = {
    requests,
    threads,
    conversations,
    emit,
    async getHostId() { return "local"; },
    async getConversation(id) { return conversations.get(id) ?? null; },
    async getLoadedConversationHistory() { return null; },
    async getThreadExecutionState() { return { activeTurnId: null, inProgress: false }; },
    async subscribe(opts) {
      const entry = { methods: opts.methods, listener: opts.listener };
      listeners.add(entry);
      return {
        [Symbol.dispose]() { listeners.delete(entry); },
        onRpcBroken() {},
      };
    },
    async setThreadTitle(threadId, title, options = {}) {
      requests.push({ method: "setThreadTitle", threadId, title, options });
      if (options.source !== "manual" && manualTitles.has(threadId)) return false;
      const conv = conversations.get(threadId);
      if (Object.hasOwn(options, "expectedTitle") && conv?.title !== options.expectedTitle) return false;
      const t = threads.get(threadId);
      if (options.expectedServerTitles && (!t?.name || !options.expectedServerTitles.includes(t.name))) return false;
      if (t) t.name = title;
      if (conv) conv.title = title;
      emit("thread/name/updated", { threadId, threadName: title });
      return true;
    },
    async sendRequest(method, params) {
      requests.push({ method, params });
      if (method === "thread/start") {
        const id = `00000000-0000-4000-8000-${String(++seq).padStart(12, "0")}`;
        const thread = { id, cwd: params.cwd, name: null, preview: "", status: { type: "idle" }, turns: [] };
        threads.set(id, thread);
        return { thread: structuredClone(thread) };
      }
      if (method === "thread/name/set") {
        const t = threads.get(params.threadId);
        if (!params.name || !params.name.trim()) throw Error("thread name must not be empty");
        if (t) t.name = params.name;
        const conv = conversations.get(params.threadId);
        if (conv) conv.title = params.name;
        emit("thread/name/updated", { threadId: params.threadId, threadName: params.name });
        return {};
      }
      if (method === "thread/read") {
        const t = threads.get(params.threadId);
        if (!t) throw Error("not found");
        return { thread: structuredClone(t), readState: null };
      }
      throw Error(`unexpected RPC: ${method}`);
    },
  };
  return client;
}

test("autoTitle 先落首条消息摘要再异步升级为 Codex 生成标题，并遵守 CAS 保护", async () => {
  let resolveGenerate;
  const generatePromise = new Promise(resolve => { resolveGenerate = resolve; });
  let generateInput = null;
  const threadId = "11111111-1111-4111-8111-111111111111";
  const client = createMockClient({
    initialThreads: {
      [threadId]: { id: threadId, cwd: "/repo", name: "远程会话", preview: "帮我修登录接口 500 错误", modelProvider: "openai", turns: [] },
    },
    initialConversations: {
      [threadId]: { id: threadId, hostId: "local", cwd: "/repo", title: "远程会话", modelProvider: "openai" },
    },
  });
  const harness = createHarness({
    client,
    appServices: {
      threadMetadataGeneration: {
        generateTitle: async input => {
          generateInput = input;
          return await generatePromise;
        },
      },
    },
  });

  const res = await harness.call("autoTitle", {
    threadId,
    expectedTitle: "远程会话",
    fallbackTitle: "帮我修登录接口 500 错误",
    prompt: "帮我修登录接口 500 错误",
    hasSummary: false,
  });
  assert.equal(res.value.applied, true);
  assert.equal(client.threads.get(threadId).name, "帮我修登录接口 500 错误");
  // 不能把用户原话直接当提示词：开头要与 gateway/route.rs 识别的起名提示词一致，并注明不要执行。
  assert.ok(generateInput.prompt.startsWith("You are a helpful assistant. You will be presented with a user prompt, and your job is to provide a short title for a task"));
  assert.match(generateInput.prompt, /Do not answer it, act on it/);
  assert.ok(generateInput.prompt.endsWith("\n帮我修登录接口 500 错误"));

  resolveGenerate({ title: "修复登录接口 500 错误" });
  await new Promise(r => setTimeout(r, 20));
  assert.equal(client.threads.get(threadId).name, "修复登录接口 500 错误");
  assert.equal(client.conversations.get(threadId).title, "修复登录接口 500 错误");
});

test("autoTitle 绝不覆盖用户在发送前或生成期间手动修改过的标题", async () => {
  // 场景 A：发送前已在桌面改为自定义标题
  const idA = "22222222-2222-4222-8222-222222222222";
  const clientA = createMockClient({
    initialThreads: { [idA]: { id: idA, cwd: "/repo", name: "用户手动标题", preview: "", turns: [] } },
    initialConversations: { [idA]: { id: idA, hostId: "local", cwd: "/repo", title: "用户手动标题" } },
  });
  let calledA = false;
  const harnessA = createHarness({
    client: clientA,
    appServices: {
      threadMetadataGeneration: { generateTitle: async () => { calledA = true; return { title: "AI 标题" }; } },
    },
  });
  const resA = await harnessA.call("autoTitle", {
    threadId: idA,
    expectedTitle: "远程会话",
    fallbackTitle: "第一条消息",
    prompt: "第一条消息",
    hasSummary: false,
  });
  assert.equal(resA.value.applied, false);
  assert.equal(clientA.threads.get(idA).name, "用户手动标题");
  assert.equal(calledA, false);

  // 场景 B：异步生成期间用户手动改了标题
  let resolveGen;
  const genPromise = new Promise(resolve => { resolveGen = resolve; });
  const idB = "33333333-3333-4333-8333-333333333333";
  const clientB = createMockClient({
    initialThreads: { [idB]: { id: idB, cwd: "/repo", name: "远程会话", preview: "", turns: [] } },
    initialConversations: { [idB]: { id: idB, hostId: "local", cwd: "/repo", title: "远程会话" } },
  });
  const harnessB = createHarness({
    client: clientB,
    appServices: {
      threadMetadataGeneration: { generateTitle: async () => await genPromise },
    },
  });
  await harnessB.call("autoTitle", {
    threadId: idB,
    expectedTitle: "远程会话",
    fallbackTitle: "初始摘要",
    prompt: "初始摘要",
    hasSummary: false,
  });
  assert.equal(clientB.threads.get(idB).name, "初始摘要");
  // 用户手动改名
  await clientB.sendRequest("thread/name/set", { threadId: idB, name: "我的正式标题" });
  resolveGen({ title: "晚到的 AI 标题" });
  await new Promise(r => setTimeout(r, 20));
  assert.equal(clientB.threads.get(idB).name, "我的正式标题");
});

test("view 优先采用 thread/read 的权威标题并预截断超大 commandExecution 输出", async () => {
  const threadId = "44444444-4444-4444-8444-444444444444";
  const hugeOutput = "A".repeat(200_000) + "TAIL_END_MARKER";
  const client = createMockClient({
    initialThreads: {
      [threadId]: {
        id: threadId,
        cwd: "/repo",
        name: "刚改好的权威标题",
        preview: "旧预览",
        status: { type: "idle" },
        turns: [{
          id: "turn-1",
          status: "completed",
          items: [{ type: "commandExecution", id: "cmd-1", status: "completed", command: "cat big.log", aggregatedOutput: hugeOutput }],
        }],
      },
    },
    initialConversations: {
      // 模拟桌面内存缓存尚未处理完异步通知时的旧标题
      [threadId]: { id: threadId, hostId: "local", cwd: "/repo", title: "远程会话", threadRuntimeStatus: { type: "idle" }, requests: [] },
    },
  });
  const harness = createHarness({ client });
  const res = await harness.call("view", { threadId, limit: 40 });
  assert.equal(res.value.title, "刚改好的权威标题");
  const out = res.value.turns[0].items[0].aggregatedOutput;
  assert.ok(out.length < 70_000, `超大命令输出应在 CDP 返回前预截断，实际长度=${out.length}`);
  assert.ok(out.endsWith("TAIL_END_MARKER"), "预截断必须保留尾部内容");
});

test("changes 订阅在重命名、归档、取消归档通知时立即唤醒且不依赖 globalThis.crypto", async () => {
  const threadId = "55555555-5555-4555-8555-555555555555";
  const client = createMockClient();
  const harness = createHarness({ client });
  const first = await harness.call("changes", { since: null });
  let cursor = first.value.cursor;
  assert.ok(typeof cursor === "string" && cursor.includes(":"));

  for (const [method, params] of [
    ["thread/name/updated", { threadId, threadName: "改名后" }],
    ["thread/archived", { threadId }],
    ["thread/unarchived", { threadId }],
  ]) {
    const waiting = harness.call("changes", { since: cursor });
    await new Promise(r => setTimeout(r, 15));
    client.emit(method, params);
    const next = await waiting;
    assert.notEqual(next.value.cursor, cursor, `${method} 应推进游标`);
    assert.ok(next.value.ids.includes(threadId), `${method} 应记录变更的 threadId`);
    cursor = next.value.cursor;
  }
});
