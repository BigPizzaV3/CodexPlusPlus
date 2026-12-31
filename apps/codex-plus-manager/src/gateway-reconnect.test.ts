import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { describe, it } from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../../../assets/inject/renderer-inject/30-service-tier.js", import.meta.url), "utf8");
const fragment = source.slice(source.indexOf("  const codexGatewayPreparations"),
  source.indexOf("  function codexManagedSessionConnection("));
const readFragment = source.slice(source.indexOf("  async function readCodexAppServerPreparation("),
  source.indexOf("  async function loadBackendSettingsState("));

function runtime(firstRead?: Promise<any>, active = true) {
  const calls: { method: string; params: any }[] = [];
  const state = {
    active, generation: "one", status: "idle", provider: "custom", target: "custom",
    turns: 1, ephemeral: false, failResume: false, changeDuringResume: false, changeDuringStart: false,
    readFailure: "", preflightFailure: "", pendingDuringRead: false, failUnsubscribe: false, missingMode: false,
    waitingRead: null as Promise<any> | null, failAfterResume: false,
    perModelContext: false, resumeErrors: [] as Error[], onReject: () => {}, delayedUnload: false,
  };
  const window = {} as any;
  const notices: string[] = [];
  const diagnostics: string[] = [];
  const profile = () => state.active ? { id: "codex-plus-gateway" } : { id: "direct" };
  let reads = 0;
  const bridge = async () => {
    if (++reads === 1 && firstRead) return firstRead;
    if (state.readFailure) throw new Error(state.readFailure);
    if (state.waitingRead) return state.waitingRead;
    return { status: "ok", active: state.active, generation: state.generation };
  };
  const api = new Function("window", "codexRemoteSessionActiveProfile",
    "postJson", "codexAppServerPreparationTimeoutMs", "codexBridgePreparationReadTimeoutMs",
    "sendCodexPlusDiagnostic", "showToast",
    "codexPerModelContextEnabled", "codexThreadRuntimeContext", "codexThreadContextConfig",
    `${readFragment}\n${fragment}\nreturn { reconnect: prepareCodexGatewayReconnect, baseline: initializeCodexGatewayBaseline,
      noteStart: noteCodexGatewayThreadStart };`)(
    window, profile, bridge, 30, 30, (name: string) => diagnostics.push(name),
    (message: string) => notices.push(message),
    () => state.perModelContext,
    async () => ({
      model: "chosen",
      config: { model_context_window: 500000, model_auto_compact_token_limit: 450000 },
      signature: '["native",500000,450000]',
    }),
    (config: any, context: any) => ({ thread_unload_delay_secs: 0, ...config, ...context.config }));
  const baseline = api.baseline(active);
  let notifyUnloaded: () => void;
  const client = {
    async getConversation() {
      if (state.preflightFailure === "cache") throw new Error("cache unavailable");
      return { resumeState: state.status === "notLoaded" ? "needs_resume" : "resumed",
        threadRuntimeStatus: { type: state.status } };
    },
    async unsubscribeInactiveConversation() {
      calls.push({ method: "client/unsubscribe", params: {} });
    },
    subscribe({ listener }: { listener: (event: any) => void }) {
      notifyUnloaded = () => listener({ params: { threadId: "thread", status: { type: "notLoaded" } } });
      if (state.preflightFailure === "subscribe") throw new Error("subscribe unavailable");
      const promise = Promise.resolve({ [Symbol.dispose]() {} }) as Promise<any> & { [Symbol.dispose]: () => void };
      promise[Symbol.dispose] = () => {};
      return promise;
    },
  };
  const send = async (method: string, params: any) => {
    calls.push({ method, params });
    if (method === "thread/read") {
      if (state.pendingDuringRead) window.__codexPlusContextRefreshPending = new Set(["thread"]);
      if (state.preflightFailure === "thread/read") throw new Error("thread read unavailable");
      return { thread: {
        status: { type: state.status }, modelProvider: state.provider, model: "saved", ephemeral: state.ephemeral,
      } };
    }
    if (method === "thread/start") {
      if (state.changeDuringStart) state.generation = "three";
      return { thread: { id: "thread" }, modelProvider: state.provider };
    }
    if (method === "turn/start") return { accepted: true };
    if (method === "config/read") {
      if (state.preflightFailure === "config/read") throw new Error("config read unavailable");
      return { config: { model_provider: state.target } };
    }
    if (method === "thread/turns/list") {
      if (state.preflightFailure === "thread/turns/list") throw new Error("turns unavailable");
      return { data: Array.from({ length: state.turns }) };
    }
    if (method === "thread/unsubscribe") {
      if (!state.delayedUnload) state.status = "notLoaded";
      if (state.failUnsubscribe) throw new Error("unsubscribe failed");
      return {};
    }
    if (method === "thread/resume") {
      const error = state.resumeErrors.shift();
      if (error) {
        state.onReject();
        throw error;
      }
      if (state.failResume) throw new Error("resume failed");
      if (state.delayedUnload) notifyUnloaded();
      state.status = "idle";
      if (state.changeDuringResume) state.generation = "two";
      if (state.failAfterResume) state.readFailure = "post-resume read failed";
      return { modelProvider: state.target,
        ...(state.missingMode ? {} : { collaborationMode: { mode: "default", settings: {} } }) };
    }
    if (method === "thread/settings/update") return {};
    throw new Error(`Unexpected method: ${method}`);
  };
  const run = (params: any = { threadId: "thread", model: "chosen", effort: "high" }, signal?: AbortSignal) =>
    api.reconnect("turn/start", params, "local", send, client, signal);
  const start = async () => {
    const generation = await api.reconnect("thread/start", {}, "local", send, client);
    const result = await send("thread/start", {});
    api.noteStart("thread/start", {}, result, "local", generation);
  };
  return { calls, state, window, run, start, send, baseline, notices, diagnostics };
}

describe("gateway reconnect on the next turn", () => {
  const closing = new Error("RPC: thread thread is closing; retry thread/resume after the thread is closed");

  for (const delayed of [true, false]) {
    it(`retries only the rejected resume when notLoaded arrives ${delayed ? "during" : "before"} resume`, async () => {
      const env = runtime();
      await env.baseline;
      env.state.generation = "two";
      env.state.delayedUnload = delayed;
      env.state.resumeErrors.push(closing);
      await env.run();
      await env.run();
      assert.deepEqual(env.calls.slice(-4).map(call => call.method),
        ["thread/unsubscribe", "thread/read", "thread/resume", "thread/resume"]);
      assert.equal(env.calls.at(-1)?.params, env.calls.at(-2)?.params);
      assert.equal(env.calls.filter(call => call.method === "thread/unsubscribe").length, 1);
    });
  }

  it("propagates a persistent close after a bounded wait", async () => {
    const env = runtime();
    await env.baseline;
    env.state.generation = "two";
    env.state.resumeErrors = Array(10).fill(closing);
    await assert.rejects(env.run(), error => error === closing);
    assert.equal(env.calls.filter(call => call.method === "thread/resume").length, 7);
    assert.equal(env.window.__codexPlusConnectionRecoveryPending.size, 0);
  });

  it("does not retry unrelated closed errors or another thread's close", async () => {
    for (const message of ["stream closed", closing.message.replace("thread thread", "thread other")]) {
      const env = runtime();
      await env.baseline;
      env.state.generation = "two";
      env.state.resumeErrors.push(new Error(message));
      await assert.rejects(env.run(), { message });
      assert.equal(env.calls.filter(call => call.method === "thread/resume").length, 1);
    }
  });

  it("stops on cancellation or a changed gateway during close", async () => {
    for (const abort of [true, false]) {
      const env = runtime();
      await env.baseline;
      env.state.generation = "two";
      const controller = new AbortController();
      env.state.resumeErrors.push(closing);
      env.state.onReject = () => {
        if (abort) controller.abort();
        else env.state.generation = "three";
      };
      await assert.rejects(env.run(undefined, controller.signal), abort ? /aborted/i : /连接已变化/);
      assert.equal(env.calls.filter(call => call.method === "thread/resume").length, 1);
    }
  });

  it("establishes the page baseline without reloading unchanged existing sessions", async () => {
    const env = runtime();
    await env.run();
    await env.run({ threadId: "another", model: "chosen", effort: "high" });
    assert.equal(env.calls.length, 0);
  });

  it("does not lose a change while the page baseline is still being read", async () => {
    let finish!: (value: any) => void;
    const env = runtime(new Promise((resolve) => { finish = resolve; }));
    env.state.generation = "two";
    const sent = env.run();
    finish({ status: "ok", active: true, generation: "one" });
    await sent;
    assert.equal(env.calls.filter((call) => call.method === "thread/resume").length, 1);
  });

  it("detects a gateway enabled after the page started with a direct connection", async () => {
    const env = runtime(undefined, false);
    await env.baseline;
    env.state.active = true;
    env.state.generation = "two";
    await env.run();
    assert.equal(env.calls.filter((call) => call.method === "thread/resume").length, 1);
  });

  it("allows the turn through after a failed generation read and retries later", async () => {
    const env = runtime();
    await env.baseline;
    env.state.generation = "two";
    env.state.readFailure = "bridge unavailable";
    await env.run();
    assert.equal(env.calls.length, 0);
    env.state.readFailure = "";
    await env.run();
    assert.equal(env.calls.filter((call) => call.method === "thread/resume").length, 1);
  });

  it("allows a timed-out read through and ignores its late result", async () => {
    const env = runtime();
    await env.baseline;
    env.state.generation = "two";
    let finish!: (value: any) => void;
    env.state.waitingRead = new Promise((resolve) => { finish = resolve; });
    await env.run();
    assert.equal(env.calls.length, 0);
    finish({ status: "ok", active: true, generation: "one" });
    env.state.waitingRead = null;
    await Promise.resolve();
    assert.equal(env.calls.length, 0);
    await env.run();
    assert.equal(env.calls.filter((call) => call.method === "thread/resume").length, 1);
  });

  it("allows a send when the post-resume generation check fails and retries later", async () => {
    const env = runtime();
    env.state.generation = "two";
    env.state.failAfterResume = true;
    await env.run();
    env.state.failAfterResume = false;
    env.state.readFailure = "";
    await env.run();
    assert.equal(env.calls.filter((call) => call.method === "thread/resume").length, 2);
  });

  it("establishes a baseline after the startup read fails", async () => {
    const env = runtime(Promise.reject(new Error("startup read failed")));
    await env.baseline;
    await env.run();
    assert.equal(env.calls.length, 0);
    env.state.generation = "two";
    await env.run();
    assert.equal(env.calls.filter((call) => call.method === "thread/resume").length, 1);
  });

  it("reloads a persisted session once per connection generation and preserves its choices", async () => {
    const env = runtime();
    env.state.generation = "two";
    await env.run();
    await env.run();
    let resumes = env.calls.filter((call) => call.method === "thread/resume");
    assert.equal(resumes.length, 1);
    assert.equal(env.calls.some((call) => call.method === "client/unsubscribe"), false);
    assert.deepEqual(resumes[0].params, { threadId: "thread", modelProvider: "custom",
      model: "chosen", config: { model_reasoning_effort: "high" } });
    env.state.generation = "three";
    await env.run();
    resumes = env.calls.filter((call) => call.method === "thread/resume");
    assert.equal(resumes.length, 2);
  });

  it("preserves an explicitly null reasoning effort", async () => {
    const env = runtime();
    env.state.generation = "two";
    await env.run({ threadId: "thread",
      collaborationMode: { mode: "default", settings: { model: "chosen", reasoning_effort: null } } });
    const update = env.calls.find((call) => call.method === "thread/settings/update");
    assert.equal(update?.params.collaborationMode.settings.reasoning_effort, null);
  });

  it("allows a null effort when neither request nor resume has a collaboration mode", async () => {
    const env = runtime();
    env.state.generation = "two";
    env.state.missingMode = true;
    await env.run({ threadId: "thread", model: "chosen" });
    assert.equal(env.calls.some((call) => call.method === "thread/settings/update"), false);
    assert.equal(env.calls.filter((call) => call.method === "thread/resume").length, 1);
  });

  it("keeps active turns and defers attached side-chat recovery until after the first native send", async () => {
    const env = runtime();
    env.state.generation = "two";
    env.state.status = "active";
    await env.run();
    assert.equal(env.calls.some((call) => call.method === "thread/unsubscribe"), false);
    assert.match(env.notices[0], /旧连接/);
    env.state.status = "idle";
    env.state.turns = 0;
    await env.run();
    await env.send("turn/start", { threadId: "thread" });
    assert.ok(env.calls.some((call) => call.method === "thread/turns/list"));
    assert.equal(env.calls.some((call) => ["thread/unsubscribe", "thread/resume"].includes(call.method)), false);
    env.state.turns = 1;
    await env.run();
    await env.send("turn/start", { threadId: "thread" });
    assert.equal(env.calls.filter((call) => call.method === "thread/resume").length, 1);
    assert.deepEqual(env.calls.filter((call) => call.method === "turn/start").map((call) => call.params.threadId),
      ["thread", "thread"]);
  });

  it("does not reload a thread created after the gateway generation changed", async () => {
    const env = runtime();
    await env.baseline;
    env.state.generation = "two";
    env.state.turns = 0;
    await env.start();
    await env.run();
    await env.send("turn/start", { threadId: "thread" });
    env.state.turns = 1;
    await env.run();
    await env.send("turn/start", { threadId: "thread" });
    assert.equal(env.calls.filter((call) => call.method === "turn/start").length, 2);
    assert.equal(env.calls.some((call) => ["thread/read", "thread/turns/list",
      "thread/unsubscribe", "thread/resume"].includes(call.method)), false);
  });

  it("keeps a change made while a thread is starting eligible for recovery", async () => {
    const env = runtime();
    await env.baseline;
    env.state.generation = "two";
    env.state.changeDuringStart = true;
    env.state.turns = 0;
    await env.start();
    await env.run();
    env.state.turns = 1;
    await env.run();
    assert.equal(env.calls.filter((call) => call.method === "thread/resume").length, 1);
  });

  it("still creates a thread when its initial generation cannot be read", async () => {
    const env = runtime();
    await env.baseline;
    env.state.readFailure = "bridge unavailable";
    await env.start();
    assert.equal(env.calls.filter((call) => call.method === "thread/start").length, 1);
    env.state.readFailure = "";
    env.state.generation = "two";
    env.state.turns = 1;
    await env.run();
    assert.equal(env.calls.filter((call) => call.method === "thread/resume").length, 1);
  });

  it("continues ephemeral turns without paging, unloading, resuming, or repeated reads", async () => {
    const env = runtime();
    await env.baseline;
    env.state.generation = "two";
    env.state.ephemeral = true;
    await env.run();
    await env.send("turn/start", { threadId: "thread" });
    env.state.generation = "three";
    await env.run();
    await env.send("turn/start", { threadId: "thread" });
    assert.equal(env.calls.filter((call) => call.method === "thread/read").length, 1);
    assert.equal(env.calls.filter((call) => call.method === "turn/start").length, 2);
    assert.equal(env.calls.some((call) => ["thread/turns/list",
      "thread/unsubscribe", "thread/resume"].includes(call.method)), false);
  });

  for (const failure of ["thread/read", "cache", "config/read", "thread/turns/list", "subscribe"]) {
    it(`continues after ${failure} fails before unloading and retries later`, async () => {
      const env = runtime();
      await env.baseline;
      env.state.generation = "two";
      env.state.preflightFailure = failure;
      await env.run();
      await env.send("turn/start", { threadId: "thread" });
      assert.equal(env.calls.filter((call) => call.method === "turn/start").length, 1);
      assert.equal(env.calls.some((call) => ["thread/unsubscribe", "thread/resume"].includes(call.method)), false);
      assert.match(env.notices[0], /旧连接/);
      assert.ok(env.diagnostics.includes("gateway_recovery_preflight_failed"));
      env.state.preflightFailure = "";
      await env.run();
      assert.equal(env.calls.filter((call) => call.method === "thread/resume").length, 1);
    });
  }

  it("continues a provider mismatch without unloading or rewriting the thread", async () => {
    const env = runtime();
    env.state.generation = "two";
    env.state.provider = "openai";
    await env.run();
    await env.send("turn/start", { threadId: "thread" });
    assert.match(env.notices[0], /供应商与本地服务不一致.*旧连接/);
    assert.ok(env.diagnostics.includes("gateway_recovery_provider_mismatch"));
    assert.equal(env.calls.filter((call) => call.method === "turn/start").length, 1);
    assert.equal(env.calls.some((call) => call.method === "thread/unsubscribe"), false);
    assert.equal(env.calls.some((call) => call.method === "thread/resume"), false);
  });

  it("does not send after an unsubscribe may already have unloaded the thread", async () => {
    const env = runtime();
    env.state.generation = "two";
    env.state.failUnsubscribe = true;
    await assert.rejects(env.run(), /unsubscribe failed/);
    assert.equal(env.state.status, "notLoaded");
    assert.equal(env.calls.some((call) => call.method === "turn/start"), false);
  });

  for (const readFailure of ["", "thread/read"]) {
    it(`does not send when another recovery starts during a thread read, failure=${readFailure}`, async () => {
      const env = runtime();
      await env.baseline;
      env.state.generation = "two";
      env.state.pendingDuringRead = true;
      env.state.preflightFailure = readFailure;
      await assert.rejects(env.run());
      assert.equal(env.calls.some((call) => ["thread/unsubscribe", "thread/resume", "turn/start"]
        .includes(call.method)), false);
    });
  }

  it("retries failed resumes and changes observed during preparation", async () => {
    const env = runtime();
    env.state.generation = "changed";
    env.state.failResume = true;
    await assert.rejects(env.run(), /resume failed/);
    env.state.failResume = false;
    env.state.changeDuringResume = true;
    await assert.rejects(env.run(), /本地服务连接已变化/);
    env.state.changeDuringResume = false;
    await env.run();
    assert.equal(env.calls.filter((call) => call.method === "thread/resume").length, 3);
  });

  it("leaves direct and remote turns untouched and respects an existing context refresh", async () => {
    const env = runtime();
    env.state.active = false;
    await env.run();
    assert.equal(env.calls.length, 0);
    env.state.active = true;
    env.state.generation = "two";
    env.window.__codexPlusContextRefreshPending = new Set(["thread"]);
    await assert.rejects(env.run(), /正在检查连接/);
    assert.equal(env.calls.some((call) => call.method === "thread/unsubscribe"), false);
    env.state.preflightFailure = "thread/read";
    await assert.rejects(env.run(), /正在检查连接/);
  });

  it("includes per-model context config and zero unload delay on gateway reconnect resume (#3837)", async () => {
    const env = runtime();
    await env.baseline;
    env.state.perModelContext = true;
    env.state.generation = "two";
    await env.run();
    const resumeCall = env.calls.find((call) => call.method === "thread/resume");
    assert.ok(resumeCall);
    assert.equal(resumeCall.params.config?.thread_unload_delay_secs, 0);
    assert.equal(resumeCall.params.config?.model_context_window, 500000);
    assert.equal(resumeCall.params.config?.model_auto_compact_token_limit, 450000);
    assert.equal(resumeCall.params.config?.model_reasoning_effort, "high");
  });

  it("restores subscription before rejecting when gateway reconnect unload times out (#3915)", async () => {
    let now = 1000;
    const calls: { method: string; params: any }[] = [];
    let generation = "one";
    const stuckSend = async (method: string, params: any) => {
      calls.push({ method, params });
      if (method === "thread/read") {
        return { thread: { status: { type: "idle" }, modelProvider: "custom", model: "saved", ephemeral: false } };
      }
      if (method === "config/read") return { config: { model_provider: "custom" } };
      if (method === "thread/turns/list") return { data: [{}] };
      if (method === "thread/unsubscribe") return {};
      if (method === "thread/resume") return { modelProvider: "custom", thread: { status: { type: "idle" } } };
      throw new Error(`Unexpected method: ${method}`);
    };
    const window: any = {};
    const api = new Function("window", "codexRemoteSessionActiveProfile",
      "postJson", "codexAppServerPreparationTimeoutMs", "codexBridgePreparationReadTimeoutMs",
      "sendCodexPlusDiagnostic", "showToast", "Date", "setTimeout", "clearTimeout",
      `${readFragment}\n${fragment}\nreturn { reconnect: prepareCodexGatewayReconnect, baseline: initializeCodexGatewayBaseline };`)(
      window,
      () => ({ id: "codex-plus-gateway" }),
      async () => ({ status: "ok", active: true, generation }),
      30, 30, () => {}, () => {},
      { now: () => now },
      (cb: () => void, ms: number) => {
        if (ms >= 100000) return 0; // 不提前触发外层 120s 准备超时
        now += ms;
        cb();
        return 1;
      },
      () => {},
    );
    await api.baseline(true);
    generation = "two";
    await assert.rejects(
      api.reconnect("turn/start", { threadId: "thread", model: "chosen", effort: "high" }, "local", stuckSend, null),
      /会话仍被占用/,
    );
    assert.deepEqual(
      calls.filter((item) => item.method === "thread/resume").at(-1),
      { method: "thread/resume", params: { threadId: "thread", excludeTurns: true } },
      "must re-subscribe before rejecting gateway reconnect timeout",
    );
  });
});

describe("bridge preparation read deadlines (#3137)", () => {
  // 连同两个常量一起取，测的是真实默认值而非注入值。
  const deadlines = source.slice(source.indexOf("  const codexAppServerPreparationTimeoutMs"),
    source.indexOf("  async function loadBackendSettingsState("));

  function clock() {
    let now = 0;
    let nextId = 0;
    const timers = new Map<number, { at: number; fn: () => void }>();
    const diagnostics: any[] = [];
    const replies = new Map<string, number>();
    const setTimeout = (fn: () => void, ms: number) => { timers.set(++nextId, { at: now + ms, fn }); return nextId; };
    const clearTimeout = (id: number) => { timers.delete(id); };
    // 没登记回包时间的路径永远不回包。
    const postJson = (path: string) => new Promise((resolve) => {
      const delay = replies.get(path);
      if (delay !== undefined) setTimeout(() => resolve({ status: "ok", path }), delay);
    });
    const api = new Function("postJson", "setTimeout", "clearTimeout", "sendCodexPlusDiagnostic",
      `${deadlines}\nreturn { read: readCodexAppServerPreparation, slow: codexBridgePreparationReadTimeoutMs };`)(
      postJson, setTimeout, clearTimeout, (event: string, detail: any) => diagnostics.push({ event, detail }));
    const advance = async (ms: number) => {
      const target = now + ms;
      for (;;) {
        const due = [...timers.entries()].filter(([, timer]) => timer.at <= target)
          .sort((a, b) => a[1].at - b[1].at)[0];
        if (!due) break;
        timers.delete(due[0]);
        now = due[1].at;
        due[1].fn();
        for (let index = 0; index < 5; index++) await Promise.resolve();
      }
      now = target;
      for (let index = 0; index < 5; index++) await Promise.resolve();
    };
    const track = (promise: Promise<any>) => {
      const state = { done: false, value: undefined as any, error: undefined as any };
      promise.then((value) => { state.done = true; state.value = value; },
        (error) => { state.done = true; state.error = error; });
      return state;
    };
    return { api, replies, advance, track, diagnostics };
  }

  it("accepts a slow reply on reads that pass the bridge deadline", async () => {
    const env = clock();
    env.replies.set("/codex-model-catalog", 2906);
    const read = env.track(env.api.read("/codex-model-catalog", {}, env.api.slow));
    await env.advance(2905);
    assert.equal(read.done, false);
    await env.advance(1);
    assert.equal(read.error, undefined);
    assert.deepEqual(read.value, { status: "ok", path: "/codex-model-catalog" });
    assert.deepEqual(env.diagnostics, []);
  });

  it("still bounds a bridge-deadline read that never returns at eight seconds", async () => {
    const env = clock();
    const read = env.track(env.api.read("/gateway/connection-generation", {}, env.api.slow));
    await env.advance(7999);
    assert.equal(read.done, false);
    await env.advance(1);
    assert.match(String(read.error?.message), /timed out: \/gateway\/connection-generation/);
    assert.deepEqual(env.diagnostics, [{ event: "app_server_preparation_read_timeout",
      detail: { path: "/gateway/connection-generation", timeoutMs: 8000 } }]);
  });

  it("keeps the two-second default so degradable reads never hold a native request", async () => {
    const env = clock();
    env.replies.set("/codex-model-catalog", 2906);
    const read = env.track(env.api.read("/codex-model-catalog", {}));
    await env.advance(1999);
    assert.equal(read.done, false);
    await env.advance(1);
    assert.match(String(read.error?.message), /timed out: \/codex-model-catalog/);
    assert.deepEqual(env.diagnostics, [{ event: "app_server_preparation_read_timeout",
      detail: { path: "/codex-model-catalog", timeoutMs: 2000 } }]);
    await env.advance(1000);
    assert.equal(read.value, undefined, "a late reply must not resolve an expired read");
  });

  it("widens only the reads a new chat cannot start without", () => {
    const catalog = readFileSync(new URL("../../../assets/inject/renderer-inject/70-model-catalog.js", import.meta.url), "utf8");
    assert.match(source, /readCodexAppServerPreparation\("\/gateway\/connection-generation", \{\},\s*codexBridgePreparationReadTimeoutMs\)/);
    assert.match(catalog, /loadCodexModelCatalog\(true, codexBridgePreparationReadTimeoutMs\)/);
  });
});

describe("gateway creation through installed request wrappers", () => {
  const catalog = readFileSync(new URL("../../../assets/inject/renderer-inject/70-model-catalog.js", import.meta.url), "utf8");
  const instancePatch = catalog.slice(catalog.indexOf("  function patchAppServerModelRequestClient("),
    catalog.indexOf("  // issue #2177"));
  const prototypePatch = catalog.slice(catalog.indexOf("    function installCodexAppServerClientPrototypePatch()"),
    catalog.indexOf("  const appServerModelRequestPatchMaxMisses"));
  const prewarm = source.slice(source.indexOf("  async function prewarmCodexManagedSession("),
    source.indexOf("  function codexRemoteSessionStartedThreadId("));
  const prelude = readFileSync(new URL("../../../assets/inject/renderer-inject/00-prelude.js", import.meta.url), "utf8");
  const version = prelude.match(/const codexAppServerModelRequestPatchVersion = "([^"]+)"/)![1];

  for (const mode of ["instance", "prototype", "prewarm", "envelope"]) {
    it(`records the confirmed thread generation through ${mode}`, async () => {
      const calls: string[] = [];
      const state = { generation: "one" };
      class Client {
        hostId = "local";
        async sendRequest(method: string, params: any): Promise<any> {
          if (method === "send-cli-request-for-host") return this.sendNative(params.method, params.params);
          return this.sendNative(method, params);
        }
        async sendNative(method: string, _params: any): Promise<any> {
          calls.push(method);
          if (method === "thread/start") return { thread: { id: "fresh" } };
          if (method === "turn/start") return { turn: { id: "turn" } };
          throw new Error(`Unexpected request: ${method}`);
        }
        async prewarmThreadStart(params: any) { return this.sendNative("thread/start", params); }
      }
      const client = new Client();
      const context = vm.createContext({
        window: { __codexPlusAppServerClientClass: Client }, client,
        codexAppServerModelRequestPatchVersion: version,
        codexRemoteSessionActiveProfile: () => ({ id: "codex-plus-gateway", relayMode: "pureApi" }),
        readCodexAppServerPreparation: async () => ({ status: "ok", active: true, generation: state.generation }),
        codexAppServerPreparationTimeoutMs: 100, sendCodexPlusDiagnostic() {},
        codexPlusBackendSettingsLoaded: true, codexRemoteSessionProviderPatchEnabled: () => true,
        codexRemoteSessionProviderRequestMethod: () => false, codexRemoteSessionProviderOverrideEnabled: () => false,
        codexPlusModelUnlockEnabled: () => false, codexPluginMarketplacePatchEnabled: () => false,
        codexPlusSettings: () => ({}), codexManagedSessionConnection: () => null,
        applyCodexManagedSessionConnection: (_method: string, params: any) => params,
        applyCodexRemoteSessionProviderOverride: (_method: string, params: any) => params,
        prepareCodexPureApiResume: async (_method: string, params: any) => params,
        prepareCodexManagedSessionConnection: async (_method: string, params: any) => params,
        prepareCodexThreadContextStart: async (_method: string, params: any) => params,
        refreshCodexThreadModelBeforeTurn: async () => null, sendCodexManagedSessionTurn: async () => null,
        codexPlusPluginNativeInterceptClient: () => null, registerNativeHostClient() {},
        appServerModelRequestMethod: (method: string, params: any) =>
          method === "send-cli-request-for-host" ? params.method : method,
        verifyCodexPureApiResumeResult() {}, noteCodexManagedSessionStart() {}, noteCodexThreadRuntimeContext() {},
        codexThreadModelRequestState: () => ({}), codexPlusExtensionInterceptors: new Map(),
        AbortController, setTimeout, clearTimeout,
      });
      vm.runInContext(fragment + prewarm + instancePatch + prototypePatch, context);
      vm.runInContext(mode === "prototype" ? "installCodexAppServerClientPrototypePatch()"
        : "patchAppServerModelRequestClient(client)", context);
      await vm.runInContext("initializeCodexGatewayBaseline()", context);
      state.generation = "two";
      if (mode === "prewarm") {
        await client.prewarmThreadStart({ model: "chosen" });
      } else if (mode === "envelope") {
        await client.sendRequest("send-cli-request-for-host",
          { hostId: "local", method: "thread/start", params: { model: "chosen" } });
      } else {
        await client.sendRequest("thread/start", { model: "chosen" });
      }
      await client.sendRequest("turn/start", { threadId: "fresh", input: [] });
      await client.sendRequest("turn/start", { threadId: "fresh", input: [] });
      assert.deepEqual(calls, ["thread/start", "turn/start", "turn/start"]);
    });
  }
});
