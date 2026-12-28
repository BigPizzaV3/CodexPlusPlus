import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { getEventListeners } from "node:events";
import { mkdirSync } from "node:fs";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, it, type TestContext } from "node:test";
import { pathToFileURL } from "node:url";
import { promisify } from "node:util";

const hostModule = (file: string) => new URL(`../../../assets/dsh-host/${file}`, import.meta.url).href;
const { createSettings, retryBusy } = await import(hostModule("settings-services.mjs"));
const { createJobs, createSchedule, createStorageDomain } = await import(hostModule("services.mjs"));
const runNode = promisify(execFile);

// Host 建共享服务时会预取工作区。即使从 Codex++ 中运行测试，也只使用临时目录和内存替身。
const hostExe = process.env.CODEX_PLUS_HOST_EXE;
before(() => { delete process.env.CODEX_PLUS_HOST_EXE; });
after(() => { if (hostExe !== undefined) process.env.CODEX_PLUS_HOST_EXE = hostExe; });

async function fixture(t: TestContext) {
  const root = await mkdtemp(join(tmpdir(), "codexpp-dsh-test-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  return root;
}

async function writePlugin(root: string, name: string, source: string) {
  const dir = join(root, name);
  await mkdir(dir);
  await writeFile(join(dir, "package.json"), JSON.stringify({ name, type: "module", main: "index.js" }));
  await writeFile(join(dir, "index.js"), source);
  return dir;
}

async function loadPlugin(host: any, root: string, name: string, source: string) {
  const dir = await writePlugin(root, name, source);
  return host.loadPackage(dir, name, { dataDir: join(root, "data", name), skipSkills: true });
}

it("DSH 设置跨实例校验版本，失败写入不污染快照或发出变更", async (t) => {
  const dataDir = await fixture(t);
  const events: unknown[] = [];
  const options = { dataDir, rowId: "demo", config: {}, emit: (...args: unknown[]) => events.push(args) };
  const a = createSettings(options);
  const b = createSettings(options);
  assert.equal(a.describe()[0].revision, 1);
  assert.equal(b.describe()[0].revision, 1);
  await a.update("demo", { a: 1 }, 1);
  await assert.rejects(b.update("demo", { b: 2 }, 1), { code: "SETTINGS_CONFLICT", revision: 2 });
  assert.deepEqual(b.get("demo"), { a: 1 });
  await b.update("demo", { b: 2 });
  assert.equal(a.describe()[0].revision, 3);
  const file = join(dataDir, "settings", "demo.json");
  assert.deepEqual(JSON.parse(await readFile(file, "utf8")), { value: { a: 1, b: 2 }, revision: 3 });

  await writeFile(file, "{");
  await assert.rejects(a.update("demo", { a: 3 }), SyntaxError);
  assert.equal(await readFile(file, "utf8"), "{");
  assert.deepEqual(a.get("demo"), { a: 1, b: 2 });
  const blocked = createSettings({ ...options, dataDir: file });
  await assert.rejects(blocked.update("demo", { saved: true }));
  assert.equal(blocked.describe()[0].revision, 1);
  assert.deepEqual(blocked.get("demo"), {});
  assert.equal(events.length, 2);
});

it("DSH 设置在最终替换失败时保留原版本、清理临时文件和锁", async (t) => {
  const dataDir = await fixture(t);
  const events: unknown[] = [];
  const settings = createSettings({ dataDir, rowId: "demo", config: { a: 1 }, emit: (event: unknown) => events.push(event) });
  const dir = join(dataDir, "settings");
  // 在锁内读到初值之后才占住目标路径，确保错误发生在临时文件改名时。
  const value = { toJSON() { mkdirSync(join(dir, "demo.json")); return 2; } };
  await assert.rejects(settings.update("demo", { a: value }, 1));
  assert.deepEqual(await readdir(dir), ["demo.json"]);
  assert.deepEqual(settings.get("demo"), { a: 1 });
  assert.equal(settings.describe()[0].revision, 1);
  assert.deepEqual(events, []);
});

it("DSH 持锁进程意外退出后，下个进程可以回收遗留锁", async (t) => {
  const root = await fixture(t);
  await runNode(process.execPath, ["--input-type=module", "-e", `
    const { withStateLock } = await import(process.argv[1]);
    await withStateLock("schedules.json", () => process.exit(0));
  `, hostModule("settings-services.mjs")], { cwd: root, timeout: 15000 });
  assert.deepEqual(await readdir(root), ["schedules.json.lock"]);
  const schedule = createSchedule(root);
  await schedule.create("s", { prompt: "recovered", every_seconds: 60 });
  assert.deepEqual(await readdir(root), ["schedules.json"]);
  assert.equal((await schedule.catalog())[0].prompt, "recovered");
});

it("DSH 领域在锁内合并全局值和各表，失败的替换不污染缓存或发送事件", async (t) => {
  const dir = await fixture(t);
  const events: unknown[] = [];
  const spec = { name: "notes", tables: { items: {} }, global: { initial: 0 } };
  const a = await createStorageDomain(dir, (event: unknown) => events.push(event)).open(spec);
  const b = await createStorageDomain(dir).open({ ...spec, tables: { items: {}, other: {} } });
  const items = a.table("items");
  const table = b.table("items");
  const blocked = { toJSON() { mkdirSync(join(dir, "storage", "notes.json")); return 1; } };
  await assert.rejects(items.put("bad", blocked));
  await assert.rejects(a.global.set(4));
  assert.deepEqual(items.keys(), []);
  assert.equal(a.global.get(), 0);
  assert.deepEqual(events, []);
  await rm(join(dir, "storage", "notes.json"), { recursive: true });
  await items.put("one", 1);
  await b.table("other").put("keep", 4);
  await table.put("two", 2);
  await a.global.set(7);
  assert.equal(await table.update("one", (v: number) => v + 2), 3);
  assert.deepEqual(items.entries(), [["one", 3], ["two", 2]]);
  assert.equal(await items.delete("two"), true);
  assert.equal(await table.delete("two"), false);
  assert.equal(table.size, 1);
  assert.equal(b.global.get(), 7);
  const path = join(dir, "storage", "notes.json");
  assert.deepEqual(JSON.parse(await readFile(path, "utf8")), {
    version: 1, global: 7, tables: { items: { one: 3 }, other: { keep: 4 } },
  });
  await items.put("object", { count: 1 });
  await assert.rejects(items.update("object", (value: { count: number }) => {
    value.count++;
    return { value, invalid: 1n };
  }), TypeError);
  await writeFile(path, "{");
  await assert.rejects(items.put("failed", 5), SyntaxError);
  assert.equal(await readFile(path, "utf8"), "{");
  assert.deepEqual(items.entries(), [["one", 3], ["object", { count: 1 }]]);
  assert.deepEqual(events, ["domain/changed", "domain/changed", "domain/changed"]);
});

it("DSH cron 完整校验字段，星期 7 在范围展开后映射到周日", async (t) => {
  const schedule = createSchedule(await fixture(t));
  const create = (expression: string) => schedule.create("s", { prompt: expression, cron: { expression, time_zone: "UTC" } });
  for (const expression of ["0 9 * * 5-7", "0 9 * * 5,6,7", "0 9 * * 0-6/7", "0 9 * * 7", "0 9 * * 0"]) {
    await create(expression);
  }
  for (const expression of ["62 27 * * *", "0 24 * * *", "0 1 0 * *", "0 1 1 13 *", "0 1 1 1 8", "* * * * 7-5",
    "*,x * * * *", "*/0 * * * *", "* * */1.5 * *", "* * * * 1/2/3", "* * * * 0,", "* * * * */999"]) {
    await assert.rejects(create(expression), { code: "SCHEDULE_INPUT" });
  }
  assert.equal((await schedule.catalog()).length, 5);
  const counts = [];
  for (let day = 1; day <= 7; day++) {
    const fired = await schedule.tick(new Date(Date.UTC(2026, 10, day, 9)), () => {});
    counts.push(fired.length);
  }
  assert.deepEqual(counts, [5, 0, 0, 0, 0, 2, 2]);
});

it("DSH 调度在交付前逐条领取，等待期间的删改和新增都保留", async (t) => {
  const dataDir = await fixture(t);
  const a = createSchedule(dataDir);
  const b = createSchedule(dataDir);
  const sessionId = "s";
  const first = await a.create(sessionId, { prompt: "first", every_seconds: 60 });
  const later = await b.create(sessionId, { prompt: "later", every_seconds: 60 });
  const edited = await b.create(sessionId, { prompt: "edited", every_seconds: 60 });
  const now = new Date(Date.now() + 61000);
  const calls: string[] = [];
  const fired = await a.tick(now, async (_id: string, prompt: string) => {
    calls.push(prompt);
    assert.equal(await b.delete({ sessionId, id: first.id }), true);
    await b.delete({ sessionId, id: later.id });
    await b.update({ sessionId, id: edited.id, prompt: "changed", every_seconds: 600 });
    await b.create(sessionId, { prompt: "new", every_seconds: 600 });
    assert.deepEqual(await b.tick(now, () => calls.push("duplicate")), []);
    throw new Error("fixture failure");
  });
  assert.equal(calls.length, 1);
  assert.equal(fired[0].error, "fixture failure");
  assert.deepEqual(await b.history(), fired);
  assert.deepEqual((await b.list({ sessionId })).map((item: any) => item.prompt), ["changed", "new"]);
  assert.deepEqual(await b.tick(new Date(+now + 60000), () => calls.push("cancelled")), []);
  await writeFile(join(dataDir, "schedules.json"), "{");
  await assert.rejects(a.create(sessionId, { prompt: "broken", every_seconds: 60 }), SyntaxError);
  assert.equal(await readFile(join(dataDir, "schedules.json"), "utf8"), "{");
});

it("两个 DSH 调度实例在交付中交错 tick，各自的执行历史都能保留", async (t) => {
  const dir = await fixture(t);
  const first = createSchedule(dir);
  const second = createSchedule(dir);
  const a = await first.create("s", { prompt: "a", every_seconds: 60 });
  const b = await first.create("s", { prompt: "b", every_seconds: 60 });
  const now = new Date(Date.now() + 61000);
  const calls: string[] = [];
  const outer = await first.tick(now, async () => {
    calls.push("outer");
    const inner = await second.tick(now, () => calls.push("inner"));
    assert.deepEqual(inner.map((item: any) => item.id), [b.id]);
  });
  assert.equal(outer[0].error, undefined);
  assert.deepEqual(outer.map((item: any) => item.id), [a.id]);
  assert.deepEqual(calls, ["outer", "inner"]);
  assert.deepEqual((await second.history()).map((item: any) => item.id), [b.id, a.id]);
});

it("DSH 多进程并发修改同一目录，任务只交付一次，设置字段和新增任务全部落盘", async (t) => {
  const root = await fixture(t);
  const schedule = createSchedule(root);
  await schedule.create("s", { prompt: "due", at: "2020-01-01T00:00:00Z" });
  const worker = `
    const { createSettings } = await import(process.argv[1]);
    const { createSchedule, createStorageDomain } = await import(process.argv[2]);
    const settings = createSettings({ dataDir: ".", rowId: "demo", config: {} });
    const schedule = createSchedule(".");
    const domain = await createStorageDomain(".").open({ name: "demo", tables: { counts: {} } });
    const counts = domain.table("counts");
    const key = process.argv[3];
    let count = 0;
    await schedule.tick(new Date(), async () => {
      count++;
      await new Promise((done) => setTimeout(done, 50));
    });
    let won = false;
    try {
      await settings.update("demo", { winner: key }, 1);
      won = true;
    } catch (error) {
      if (error.code !== "SETTINGS_CONFLICT") throw error;
    }
    for (let i = 0; i < 5; i++) {
      await counts.update("all", value => (value ?? 0) + 1);
      await counts.put(key, i);
      await settings.update("demo", { [key]: i });
      await schedule.create("s", { prompt: key + i, every_seconds: 600 });
    }
    process.stdout.write(JSON.stringify({ count, won, key }));
  `;
  const results = await Promise.all(["a", "b", "c"].map((name) => runNode(process.execPath,
    ["--input-type=module", "-e", worker, hostModule("settings-services.mjs"), hostModule("services.mjs"), name],
    { cwd: root, timeout: 15000 })));
  const outcomes = results.map((result) => JSON.parse(result.stdout));
  assert.deepEqual(outcomes.map((result) => result.count).sort(), [0, 0, 1]);
  const winners = outcomes.filter((result) => result.won);
  assert.equal(winners.length, 1);
  assert.equal((await schedule.history()).length, 1);
  assert.equal((await schedule.list({ sessionId: "s" })).length, 16);
  assert.deepEqual(JSON.parse(await readFile(join(root, "settings", "demo.json"), "utf8")),
    { value: { winner: winners[0].key, a: 4, b: 4, c: 4 }, revision: 17 });
  assert.deepEqual(JSON.parse(await readFile(join(root, "storage", "demo.json"), "utf8")).tables.counts,
    { all: 15, a: 4, b: 4, c: 4 });
  assert.deepEqual((await readdir(root)).sort(), ["schedules.json", "settings", "storage"]);
  assert.deepEqual(await readdir(join(root, "settings")), ["demo.json"]);
});

it("DSH 状态文件被其他进程短暂占用时只在 Windows 上重试，一直占用则报错", () => {
  const busy = (failures: number, code = "EPERM") => {
    let calls = 0;
    return { run: () => { if (++calls <= failures) throw Object.assign(new Error(code), { code }); return calls; }, calls: () => calls };
  };
  assert.equal(retryBusy(busy(2).run, { platform: "win32" }), 3);
  for (const [op, options] of [
    [busy(1), { platform: "linux" }],
    [busy(1, "ENOSPC"), { platform: "win32" }],
  ] as const) {
    assert.throws(() => retryBusy(op.run, options));
    assert.equal(op.calls(), 1);
  }
  assert.throws(() => retryBusy(busy(Infinity, "EBUSY").run, { platform: "win32", timeout: 30 }), { code: "EBUSY" });
});

it("同一 DSH 宿主中的插件按包共用自己的定时任务目录", async (t) => {
  const root = await fixture(t);
  const { Host } = await import(hostModule("host.mjs"));
  const host = new Host();
  t.after(() => host.dispose());
  await loadPlugin(host, root, "alpha", "export function apply() {}");
  const report = await loadPlugin(host, root, "bravo", `
    export const inject = ["schedule"]
    export function apply(ctx) {
      ctx.tools.register({ name: "schedule", execute: () => ctx.schedule.create("s", { prompt: "bravo", every_seconds: 60 }) })
    }
  `);
  assert.equal(report.bridge.schedule, true);
  await host.tools.get("schedule").def.execute();
  assert.deepEqual(await createSchedule(join(root, "data", "alpha")).catalog(), []);
  const second = await createSchedule(join(root, "data", "bravo")).catalog();
  assert.deepEqual(second.map((task: any) => task.prompt), ["bravo"]);
});

it("调度插件的后台任务结束或移除后，合并写不会重新生成已删除的任务快照", async (t) => {
  const dir = await fixture(t);
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval"] });
  const jobs = createJobs(undefined, { dir });
  for (const early of [false, true]) {
    let finish!: () => void;
    const done = new Promise<void>((resolve) => { finish = resolve; });
    let append!: (text: string) => void;
    const id = jobs.start({ run(handle: any) { append = handle.append; return { done }; } });
    append("done");
    if (early) jobs.remove(id);
    finish();
    if (!early) {
      await jobs.wait(id, 1000);
      jobs.remove(id);
    }
    await new Promise((resolve) => setImmediate(resolve));
    t.mock.timers.tick(101);
    assert.deepEqual(await readdir(dir), []);
  }
});

it("DSH 任务滚动输出用绝对字节游标，远端拒绝移除仍在运行或停止中的任务", async (t) => {
  const dir = await fixture(t);
  const jobs = createJobs(undefined, { dir });
  const peer = createJobs(undefined, { dir });
  let handle: any;
  let finish!: () => void;
  const done = new Promise<void>((resolve) => { finish = resolve; });
  const id = jobs.start({ outputLimitBytes: 4, run(job: any) { handle = job; return { done }; } });
  handle.append("abcd");
  const cursor = jobs.get(id).output.total;
  handle.append("ef");
  handle.updateProgress("step");
  for (const service of [jobs, peer]) {
    assert.deepEqual(service.get(id).output, { total: 6, earliest: 2 });
    assert.deepEqual(service.readAt(id, cursor).chunks, [{ text: "ef" }]);
    assert.equal(service.readAt(id, cursor).lossy, false);
    assert.equal(service.readAt(id, 0).lossy, true);
    assert.equal(service.read(id).lossy, true);
    assert.deepEqual(service.read(id).chunks, [{ text: "cdef" }]);
  }
  handle.append("我好");
  handle.updateProgress("next");
  assert.deepEqual(peer.get(id).output, { total: 12, earliest: 9 });
  assert.deepEqual(peer.readAt(id, 9).chunks, [{ text: "好" }]);
  assert.throws(() => peer.remove(id), /请先停止/);
  jobs.kill(id);
  assert.throws(() => peer.remove(id), /请先停止/);
  finish();
  assert.equal((await jobs.wait(id, 1000)).status, "killed");
  peer.remove(id);
  handle.updateProgress("late");
  assert.deepEqual(peer.list(), []);

  const large = jobs.start({ run(job: any) { job.append("x".repeat(65540)); } });
  await jobs.wait(large, 1000);
  assert.deepEqual(jobs.get(large).output, { total: 65540, earliest: 0 });
  assert.deepEqual(peer.get(large).output, { total: 65540, earliest: 4 });
  assert.deepEqual(peer.readAt(large, 65537).chunks, [{ text: "xxx" }]);
  assert.equal(peer.readAt(large, 3).lossy, true);

  await writeFile(join(dir, "legacy.json"), JSON.stringify({
    view: { id: "legacy", status: "completed" }, output: "原文", outputTotal: 4,
  }));
  assert.deepEqual(peer.get("legacy").output, { total: 4, earliest: 2 });
  assert.deepEqual(peer.readAt("legacy", 3).chunks, [{ text: "文" }]);
  assert.equal(peer.readAt("legacy", 1).lossy, true);
});

it("DSH 任务启动同步失败撤回进度快照，异步失败结束等待", async (t) => {
  const dir = await fixture(t);
  const jobs = createJobs(undefined, { dir });
  assert.throws(() => jobs.start({ run(job: any) {
    job.updateProgress("initializing");
    job.append("test");
    throw new Error("init");
  } }), /init/);
  assert.deepEqual(jobs.list(), []);
  assert.deepEqual(await readdir(dir), []);
  const id = jobs.start({ run: () => ({ done: Promise.reject(new Error("failed")) }) });
  const job = await jobs.wait(id, 1000);
  assert.equal(job.status, "failed");
  assert.equal(job.detail, "failed");
  assert.ok(job.finishedAt);
});

it("DSH 等待任务识别预取消，结束、超时和取消后释放监听器与定时器", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const jobs = createJobs();
  let finish!: () => void;
  const done = new Promise<void>((resolve) => { finish = resolve; });
  const id = jobs.start({ run: () => ({ done }) });
  const cancelled = new AbortController();
  cancelled.abort();
  assert.equal((await jobs.wait(id, 1000, undefined, cancelled.signal)).status, "running");
  assert.equal(getEventListeners(cancelled.signal, "abort").length, 0);
  const controller = new AbortController();
  const timed = jobs.wait(id, 10, undefined, controller.signal);
  t.mock.timers.tick(10);
  assert.equal((await timed).status, "running");
  assert.equal(getEventListeners(controller.signal, "abort").length, 0);
  const aborted = jobs.wait(id, 1000, undefined, controller.signal);
  controller.abort();
  assert.equal((await aborted).status, "running");
  assert.equal(getEventListeners(controller.signal, "abort").length, 0);
  const signal = new AbortController().signal;
  const complete = jobs.wait(id, 1000, undefined, signal);
  finish();
  assert.equal((await complete).status, "completed");
  await jobs.wait(id, 1000, undefined, signal);
  assert.equal(getEventListeners(signal, "abort").length, 0);
});

it("DSH 各包按自己的作用域查找同名服务，依赖声明不会借用别的包的服务", async (t) => {
  const root = await fixture(t);
  const { Host } = await import(hostModule("host.mjs"));
  const host = new Host();
  t.after(() => host.dispose());
  for (const name of ["first", "second"]) {
    await loadPlugin(host, root, name, `
      export function apply(ctx) {
        ctx.set("store", { values: [], get() { return this.values } })
        ctx.isolate("store", "scope").set("store", { name: "${name}" })
        ctx.tools.register({ name: "${name}", execute(value) {
          ctx.store.values.push(value)
          return [ctx.get("store").values, ctx.isolate("store", "scope").store.name]
        } })
        ctx.typert.register({ invocations: [{ namespace: "${name}", method: "get", service: "store" }] })
      }
    `);
  }
  assert.deepEqual(host.tools.get("first").def.execute(1), [[1], "first"]);
  assert.deepEqual(host.tools.get("second").def.execute(2), [[2], "second"]);
  assert.deepEqual(await host.invokeTypert("first/get", {}), [1]);
  const report = await loadPlugin(host, root, "consumer", 'export const inject = ["store"]; export function apply() {}');
  assert.equal(report.rows[0].status, "incompatible");
});

it("DSH 分析在 ready 后收集映射和工具，常驻宿主等显式通知才执行 ready", async (t) => {
  const root = await fixture(t);
  const { Host } = await import(hostModule("host.mjs"));
  const source = `
    export function apply(ctx) {
      let count = 0
      ctx.on("ready", async () => {
        await Promise.resolve()
        count++
        ctx.on("agent/turn-stopping", () => true)
        ctx.tools.register({ name: "late", description: "late tool", execute: () => count })
      })
    }
  `;
  const dir = await writePlugin(root, "ready", source);
  const inspect = new Host();
  const runtime = new Host();
  t.after(() => Promise.all([inspect.dispose(), runtime.dispose()]));
  const report = await inspect.loadPackage(dir, "ready", { inspect: true });
  assert.deepEqual(report.bridge.hooks, ["Stop"]);
  assert.deepEqual(report.rows[0].mappings, ["Stop"]);
  assert.deepEqual(report.rows[0].tools, [{ name: "late", description: "late tool" }]);
  assert.equal(inspect.tools.get("late").def.execute(), 1);
  await runtime.loadPackage(dir, "ready");
  assert.ok(!runtime.tools.has("late"));
  await runtime.emitReady();
  assert.equal(runtime.tools.get("late").def.execute(), 1);
});

it("DSH 退出时单个同步异常不会跳过其他会话保存监听器", async (t) => {
  const root = await fixture(t);
  const { Host } = await import(hostModule("host.mjs"));
  const host = new Host();
  await loadPlugin(host, root, "bad-flush", 'export function apply(ctx) { ctx.on("session/flush", () => { throw Error("bad") }) }');
  await loadPlugin(host, root, "good-flush", `
    export const saved = []
    export function apply(ctx) { ctx.on("session/flush", async session => { await Promise.resolve(); saved.push(session.id) }) }
  `);
  host.mirror.ensure("fixture");
  await host.dispose();
  const plugin = await import(pathToFileURL(join(root, "good-flush", "index.js")).href);
  assert.deepEqual(plugin.saved, ["fixture"]);
});

it("DSH apply 抛错后按模块逆序回滚，已加载的其他模块仍可用", async (t) => {
  const root = await fixture(t);
  const { Host } = await import(hostModule("host.mjs"));
  const host = new Host();
  t.after(() => host.dispose());
  await loadPlugin(host, root, "sibling", `
    export function apply(ctx) {
      ctx.set("demo", "ok")
      ctx.connection.rpc.handle("/demo", () => ({ ok: true, value: "ok" }))
      ctx.tools.register({ name: "ok", execute() { return "ok" } })
    }
  `);
  const report = await loadPlugin(host, root, "broken", `
    export const calls = []
    export async function apply(ctx) {
      ctx.effect(() => () => calls.push("first"))
      ctx.set("demo", "broken")
      ctx.connection.rpc.handle("/demo", () => ({ ok: true, value: "broken" }))
      ctx.tools.register({ name: "bad", execute() { return "bad" } })
      ctx.commands.register({ name: "broken", handler() {} })
      ctx.on("ready", () => calls.push("ready"))
      ctx.on("dispose", () => calls.push("dispose"))
      ctx.on("agent/created", () => calls.push("event"))
      ctx.shellEnv.register({ variables: ["bad"], resolve() { return {} } })
      await ctx.plugin(child => child.tools.register({ name: "child", execute() {} }))
      ctx.effect(() => async () => { calls.push("last"); throw new Error("cleanup") })
      throw new Error("apply")
    }
  `);
  const plugin = await import(pathToFileURL(join(root, "broken", "index.js")).href);
  await host.emitReady();
  host.emitEvent("agent/created", []);
  assert.equal(report.rows[0].status, "error");
  assert.deepEqual(report.rows[0].tools, []);
  assert.deepEqual(report.rows[0].mappings, []);
  assert.deepEqual(plugin.calls, ["last", "dispose", "first"]);
  assert.equal((await host.executeTool({ name: "bad" })).isError, true);
  assert.deepEqual([...host.tools.keys()], ["ok"]);
  assert.equal(host.commands.size, 0);
  assert.equal(host.findService("demo", { packageKey: "sibling" }), "ok");
  assert.equal(host.findService("demo", { packageKey: "broken" }), undefined);
  assert.equal((await host.runRpc({ channel: "/demo", endpoint: "probe" })).value, "ok");
  assert.deepEqual(host.sharedServices().shellEnv.list(), []);
  assert.deepEqual([...host.loaderEntries.keys()], ["sibling/sibling"]);
  assert.deepEqual([...host.pluginAttachments.keys()], ["sibling/sibling"]);
});

it("DSH 父行捕获子插件启动失败时恢复原服务，报告只包含成功的注册", async (t) => {
  const root = await fixture(t);
  const { Host } = await import(hostModule("host.mjs"));
  const host = new Host();
  t.after(() => host.dispose());
  const report = await loadPlugin(host, root, "parent", `
    export const calls = []
    export async function apply(ctx) {
      ctx.set("name", "parent")
      ctx.sessionProjections.register({ key: "demo", init: () => "parent", apply() {} })
      ctx.typert.register({ package: "p", face: "host", schemas: [{ name: "demo", create: () => "parent" }] })
      class Child {
        constructor(child) {
          child.set("name", "child")
          child.sessionProjections.register({ key: "demo", init: () => "child", apply() {} })
          child.typert.register({ package: "p", face: "host", schemas: [{ name: "demo", create: () => "child" }] })
          child.commands.register({ name: "bad", handler() {} })
          child.tools.register({ name: "bad", execute() {} })
          child.on("ready", () => calls.push("bad-ready"))
          child.on("bad/event", () => calls.push("bad-event"))
        }
        start() { throw new Error("failed") }
        stop() { calls.push("stop") }
      }
      try { await ctx.plugin(Child) } catch (error) { calls.push(error.message) }
      calls.push(ctx.get("name"), ctx.typert.get("p#demo"), ctx.typert.getPackage("p", "host").face)
      await ctx.plugin(child => child.tools.register({ name: "ok", execute() {} }))
    }
  `);
  const plugin = await import(pathToFileURL(join(root, "parent", "index.js")).href);
  await host.emitReady();
  host.emitEvent("bad/event", []);
  assert.equal(report.rows[0].status, "compatible");
  assert.deepEqual(report.rows[0].tools.map((tool: any) => tool.name), ["ok"]);
  assert.deepEqual(report.rows[0].commands, []);
  assert.equal(report.rows[0].listens, undefined);
  assert.deepEqual([...host.tools.keys()], ["ok"]);
  assert.equal(host.mirror.projections.get("demo").init(), "parent");
  assert.deepEqual(plugin.calls, ["stop", "failed", "parent", "parent", "host"]);
});

it("并行子插件按注册顺序先后失败时，撤销后一层不会复活已失败的前一层", async (t) => {
  const root = await fixture(t);
  const { Host } = await import(hostModule("host.mjs"));
  const host = new Host();
  t.after(() => host.dispose());
  const report = await loadPlugin(host, root, "overlap", `
    export const seen = []
    function register(ctx, name) {
      ctx.set("demo", name)
      ctx.connection.rpc.handle("/demo", () => ({ ok: true, value: name }))
      ctx.webServer.registerFallback(() => name)
      ctx.sessionProjections.register({ key: "demo", init: () => name, apply() {} })
      ctx.typert.register({ package: "p", face: "host", schemas: [{ name: "demo", create: () => name }] })
    }
    export async function apply(ctx) {
      const first = ctx.plugin(async child => {
        register(child, "first")
        throw new Error("first")
      })
      const second = ctx.plugin(async child => {
        register(child, "second")
        await first.catch(() => {})
        seen.push(child.get("demo"), child.typert.getPackage("p", "host")?.face)
        throw new Error("second")
      })
      await Promise.allSettled([first, second])
      seen.push(ctx.get("demo"), ctx.typert.getPackage("p", "host"), ctx.typert.get("p#demo"))
    }
  `);
  const plugin = await import(pathToFileURL(join(root, "overlap", "index.js")).href);
  assert.equal(report.rows[0].status, "compatible");
  assert.deepEqual(plugin.seen, ["second", "host", undefined, undefined, undefined]);
  assert.equal(host.rpcHandlers.has("/demo"), false);
  assert.equal(host.webFallback, undefined);
  assert.equal(host.mirror.projections.has("demo"), false);
});

it("DSH 批量适配器注册中途失败时不会泄漏已经处理的提供方", async (t) => {
  const root = await fixture(t);
  const { Host } = await import(hostModule("host.mjs"));
  const host = new Host();
  t.after(() => host.dispose());
  const report = await loadPlugin(host, root, "adapter", `
    export function apply(ctx) {
      ctx.llm.registerAdapter(["first", "second"], {
        stream() {},
        providerInfo(provider) { if (provider === "second") throw new Error("broken adapter") },
      })
    }
  `);
  assert.equal(report.rows[0].status, "error");
  assert.equal(host.sharedServices().llm.listProviders().length, 1);
});

it("DSH apply 和异步 effect 超时都回滚，并阻止超时后注册工具和 ready", async (t) => {
  const root = await fixture(t);
  const { Host } = await import(hostModule("host.mjs"));
  const host = new Host();
  t.after(() => host.dispose());
  t.mock.timers.enable({ apis: ["setTimeout"] });
  for (const kind of ["apply", "effect"]) {
    const dir = await writePlugin(root, kind, `
      export let release
      export const calls = []
      let start
      export const started = new Promise((resolve) => { start = resolve })
      export async function apply(ctx) {
        ctx.tools.register({ name: "early", execute() {} })
        const late = async () => {
          await new Promise(resolve => { release = resolve; start() })
          ctx.on("ready", () => calls.push("ready"))
          ctx.tools.register({ name: "late", execute() {} })
          ctx.skills.registerProvider(() => { calls.push("provider"); return {} })
          ctx.llm.registerAdapter(["late"], { stream() {}, providerInfo() { calls.push("adapter") } })
          return () => calls.push("late-cleanup")
        }
        if ("${kind}" === "apply") return late()
        ctx.effect(late)
      }
    `);
    const plugin = await import(pathToFileURL(join(dir, "index.js")).href);
    const pending = host.loadPackage(dir, kind, { skipSkills: true });
    await plugin.started;
    t.mock.timers.tick(15001);
    const report = await pending;
    assert.equal(report.rows[0].status, "error");
    assert.match(report.rows[0].reasons[0], /超过/);
    plugin.release();
    await new Promise((resolve) => setImmediate(resolve));
    await host.emitReady();
    assert.deepEqual(plugin.calls, ["late-cleanup"]);
    assert.equal(host.tools.size, 0);
  }
});

it("DSH 失败行的异步撤销卡住时仍按启动超时返回错误，工具已同步移除", async (t) => {
  const root = await fixture(t);
  const { Host } = await import(hostModule("host.mjs"));
  const host = new Host();
  t.after(() => host.dispose());
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const dir = await writePlugin(root, "stuck", `
    export let release
    let start
    export const started = new Promise(resolve => { start = resolve })
    export function apply(ctx) {
      ctx.tools.register({ name: "stuck", execute() {} })
      ctx.effect(() => () => new Promise(resolve => { release = resolve; start() }))
      throw new Error("failed")
    }
  `);
  const plugin = await import(pathToFileURL(join(dir, "index.js")).href);
  const pending = host.loadPackage(dir, "stuck", { skipSkills: true });
  await plugin.started;
  assert.equal(host.tools.size, 0);
  t.mock.timers.tick(15001);
  const status = await Promise.race([
    pending.then((report: any) => report.rows[0].status),
    new Promise((done) => setImmediate(() => done("pending"))),
  ]);
  plugin.release();
  await pending;
  assert.equal(status, "error");
});

it("DSH 宿主退出时连同正在启动的模块一起撤销，完成启动后也不会复活", async (t) => {
  const root = await fixture(t);
  const { Host } = await import(hostModule("host.mjs"));
  const host = new Host();
  const dir = await writePlugin(root, "loading", `
    export let release
    let start
    export const started = new Promise(resolve => { start = resolve })
    export async function apply(ctx) {
      ctx.tools.register({ name: "early", execute() {} })
      await new Promise(resolve => { release = resolve; start() })
      ctx.tools.register({ name: "late", execute() {} })
    }
  `);
  const plugin = await import(pathToFileURL(join(dir, "index.js")).href);
  const pending = host.loadPackage(dir, "loading", { skipSkills: true });
  await plugin.started;
  await host.dispose();
  assert.equal(host.tools.size, 0);
  plugin.release();
  assert.equal((await pending).rows[0].status, "error");
  assert.equal(host.tools.size, 0);
  assert.equal(host.loaderEntries.size, 0);
});

it("DSH 宿主在模块导入期间退出，导入完成后跳过 apply", async (t) => {
  const root = await fixture(t);
  const { Host } = await import(hostModule("host.mjs"));
  const host = new Host();
  const dir = await writePlugin(root, "importing", `
    export function apply(ctx) {
      ctx.tools.register({ name: "orphan", execute() {} })
    }
  `);
  const pending = host.loadPackage(dir, "importing", { skipSkills: true });
  await host.dispose();
  assert.equal((await pending).rows[0].status, "error");
  assert.equal(host.tools.size, 0);
  assert.equal(host.disposers.length, 0);
});

it("DSH 流关闭后立即唤醒挂起的 pull，忽略迟到数据，宿主销毁回收其余流", async (t) => {
  const { Host } = await import(hostModule("host.mjs"));
  const host = new Host();
  const signals: AbortSignal[] = [];
  host.typertInvocations.set("demo/watch", {});
  host.invokeTypert = async function* (_key: string, _payload: unknown, signal: AbortSignal) {
    signals.push(signal);
    await new Promise((done) => signal.addEventListener("abort", done, { once: true }));
    yield "late";
  };
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const request = { channel: "/api", endpoint: "demo/watch" };
  const first = await host.openRpcStream(request);
  const pull = host.pullRpcStream({ id: first.id, waitMs: 25000 });
  const secondPull = host.pullRpcStream({ id: first.id, waitMs: 25000 });
  host.closeRpcStream(first);
  assert.deepEqual(await pull, { items: [], done: true });
  assert.deepEqual(await secondPull, { items: [], done: true });
  await host.openRpcStream(request);
  let released = 0;
  host.invokeTypert = async (_key: string, _payload: unknown, signal: AbortSignal) => {
    signals.push(signal);
    await new Promise((done) => signal.addEventListener("abort", done, { once: true }));
    return { return() { released++; } };
  };
  const opening = host.openRpcStream(request);
  await host.dispose();
  assert.equal((await opening).error.code, "CANCELLED");
  assert.equal((await host.openRpcStream(request)).error.code, "CANCELLED");
  assert.equal(released, 1);
  assert.equal(host.rpcStreams.size, 0);
  assert.deepEqual(signals.map((signal) => signal.aborted), [true, true, true]);
});
