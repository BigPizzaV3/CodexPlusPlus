import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const source = readFileSync(new URL("../../../assets/inject/renderer-inject/84-verified-queue.js", import.meta.url), "utf8");
function fixture() {
  let now = 100000;
  const sent: string[] = [];
  const done: number[] = [];
  const scope = { navigator: {}, classifyQuotaFailureTurn: () => "direct", quotaAutoContinueCheckQuota: () => null };
  const { step, next } = new Function("scope", `with(scope){ ${source}\nreturn {step:verifiedQueueStep,next:verifiedQueueNext} }`)(scope);
  const job: any = { id: 1, state: "ready", thread: "one", project: "repo", after: [], priority: 1, wake: 0, attempts: 0, limit: 2, handoffs: 0 };
  const jobs = [job];
  const meta: any = { local: true, exists: true, canAcceptDirectInput: true, cwd: "repo", preparedTurns: [] };
  const io: any = {
    now: () => now, token: () => "nonce", matches: () => true, notify() {}, persist() {},
    inspect: () => meta, create: () => "new", link() {}, complete: (j: any) => done.push(j.id),
    quota: () => ({ state: "available", observedAtMs: now }), classify: (t: any) => t.error === "network" ? "none" : "direct",
    send: (_j: any, _m: any, text: string) => String(sent.push(text)),
  };
  const run = (delay = 0) => { now += delay; return step(jobs, io); };
  const finish = (reply: string, status = "completed", error = "") => {
    meta.preparedTurns = [{ id: job.turn, reply, status, error }];
    return run();
  };
  return { next, step, run, finish, jobs, job, meta, sent, done, io };
}

test("独立验收轮需要本轮标记和证据，通过后才释放依赖", async () => {
  const { jobs, job, run, finish, sent, done } = fixture();
  jobs.push({ ...job, id: 2, thread: "two", after: [1], priority: 9 });
  await run();
  await finish("nonce:PASS");
  await run();
  assert.match(sent[1], /只做验收/);
  await finish("检查失败\nnonce:FAIL");
  await run(15000);
  assert.match(sent[2], /不同方法/);
  await finish("修复完成");
  await run();
  await finish("测试 12 项通过\nnonce:PASS");
  await run();
  assert.deepEqual(done, [1]);
  await run();
  assert.match(sent[4], /T-2/);
});

test("额度失败后旧读数、未知额度和周限额均不发送，恢复后只续一次", async () => {
  const { job, run, finish, sent, io, step } = fixture();
  await run();
  await finish("", "failed");
  for (const state of ["unknown", "limited", "available"]) {
    io.quota = () => ({ state, observedAtMs: 99 });
    await run(31000);
  }
  assert.equal(sent.length, 1);
  io.quota = () => ({ state: "available", observedAtMs: 300000 });
  await run(31000);
  const restored = JSON.parse(JSON.stringify([job]));
  io.inspect = () => ({ local: true, exists: true, canAcceptDirectInput: true, cwd: "repo", running: true });
  await step(restored, io);
  assert.equal(sent.length, 2);
});

test("达到上限先让独立任务执行，回访再失败转人工", async () => {
  const { job, jobs, run, finish, sent } = fixture();
  job.limit = 0;
  jobs.push({ ...job, id: 2, thread: "two" });
  await run();
  await finish("", "failed", "network");
  if (job.state === "quota") throw Error("网络错误不应识别为额度失败");
  assert.equal(job.state, "parked");
  await run(61000);
  assert.match(sent[1], /T-2/);
  jobs[1].state = "done";
  await run();
  await finish("", "failed", "network");
  assert.equal(job.state, "blocked");
});

for (const change of [{ hasPendingRequests: true }, { shared: true }, { archived: true }, { cwd: "other" }, { local: false }]) {
  test(`发送前二次检查 ${JSON.stringify(change)}`, async () => {
    const { run, job, io, meta, sent } = fixture();
    io.quota = () => { io.inspect = () => ({ ...meta, ...change }); return { state: "available" }; };
    await run();
    assert.equal(job.state, "blocked");
    assert.equal(sent.length, 0);
  });
}

test("上下文超限将进度带到同项目新会话", async () => {
  const { run, finish, job, sent } = fixture();
  await run();
  await finish("已改完模块 A", "failed", "contextWindowExceeded");
  await run();
  assert.equal(job.thread, "new");
  assert.match(sent[1], /已改完模块 A/);
});

test("发送回执丢失，重启后不重复执行", async () => {
  const { io, run, job } = fixture();
  let count = 0;
  io.send = () => { count++; throw Error("lost"); };
  await assert.rejects(run(), /lost/);
  await run();
  assert.equal(count, 1);
  assert.equal(job.state, "blocked");
});

test("面板加入项目，两窗口竞争与重载后只启动一次，并写回验收结果", async () => {
  const quota = readFileSync(new URL("../../../assets/inject/renderer-inject/83-quota-auto-continue.js", import.meta.url), "utf8");
  const task = { id: 9, project: "repo", title: "修复", body: "测试", createdAt: 1, status: "todo" };
  const thread = { id: "local-task", cwd: "repo", status: { type: "idle" }, model: "m", historyMode: "paginated", turns: [] as any[] };
  const storage = new Map<string, string>();
  let locked = false;
  const client = {
    getHostId: () => "local",
    async sendRequest(method: string, params: any) {
      if (method === "thread/start") {
        assert.equal(params.cwd, "repo");
        return { thread };
      }
      if (method === "thread/turns/list") {
        if (!thread.turns.length) throw Error("thread local-task is not materialized yet; thread/turns/list is unavailable before first user message");
        return { data: thread.turns.slice().reverse() };
      }
      assert.equal(method, "turn/start");
      assert.equal(params.threadId, thread.id);
      assert.match(params.input[0].text, /^\[T-9\]/);
      const turn = { id: String(thread.turns.length + 1), status: "completed", items: [
        { type: "agentMessage", text: thread.turns.length ? "通过检查\nnonce:PASS" : "已修复" },
      ] };
      thread.turns.push(turn);
      return { turn };
    },
  };
  const scope = {
    window: { setInterval() {} }, document: { querySelector: () => null }, crypto: { randomUUID: () => "nonce" },
    navigator: { locks: { async request(_name: string, opts: any, fn: any) {
      if (locked) return fn(null);
      locked = true;
      try { return await (fn || opts)({}); } finally { locked = false; }
    } } },
    localStorage: { getItem: (k: string) => storage.get(k), setItem: (k: string, v: string) => storage.set(k, v) },
    codexPlusTaskBoardState: {}, codexPlusTaskUnsaved: () => false, codexPlusTasks: () => [task], renderCodexPlusTaskDetail() {},
    codexPlusInjectionStillCurrent: () => true, codexPlusAppServerClient: () => client, showToast() {},
    codexPlusRemoteConversation: () => null, codexPlusRemoteReadThread: () => thread,
    postJson: () => ({ status: "ok", source: "relay", state: "available", observedAtMs: Date.now() }),
    codexPlusTaskRequest(action: string, args: any) {
      if (action === "update") task.status = args.patch.status;
      return { tasks: [task] };
    },
  };
  const load = () => new Function("scope", `with(scope){ ${quota}\n${source}\nreturn {tick:verifiedQueueTick,add:verifiedQueueAction} }`)(scope);
  const a = load();
  await a.add({ dataset: { operation: "add", targetThread: "" }, closest: () => ({
    dataset: { verifiedJob: "9" }, querySelector: () => ({ value: "" }),
  }) });
  await new Promise(resolve => setImmediate(resolve));
  const b = load();
  for (let i = 0; i < 6; i++) await Promise.all([a.tick(), b.tick()]);
  assert.equal(thread.turns.length, 2);
  assert.equal(task.status, "done");
});

test("额度未知只等待该模型，依赖保持阻塞，独立项目可以运行", async () => {
  const { jobs, job, io, run, sent, meta } = fixture();
  jobs.push({ ...job, id: 2, thread: "two", after: [1] }, { ...job, id: 3, thread: "three" });
  io.inspect = (id: string) => ({ ...meta, model: id });
  io.quota = (model: string) => ({ state: model === "one" ? "unknown" : "available" });
  await run();
  await run(5000);
  assert.equal(sent.length, 1);
  assert.match(sent[0], /T-3/);
  assert.deepEqual(jobs.map(j => j.state), ["quota", "ready", "running"]);
  meta.running = true;
  await run(31000);
  assert.equal(jobs[2].state, "running");
  assert.equal(sent.length, 1);
});

test("新项目按较近的重置时间复查，额度确认前不开会话", async () => {
  const { job, io, run, sent } = fixture();
  job.thread = "";
  io.quota = () => ({ state: "limited", resetAtMs: io.now() + 4000 });
  await run();
  assert.equal(job.thread, "");
  io.quota = () => ({ state: "available" });
  await run(3999);
  assert.equal(sent.length, 0);
  await run(1);
  assert.equal(sent.length, 1);
});
