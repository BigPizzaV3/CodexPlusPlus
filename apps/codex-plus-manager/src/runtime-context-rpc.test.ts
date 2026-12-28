import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { describe, it } from "node:test";

const source = readFileSync(new URL("../../../assets/inject/renderer-inject/91-extension-rpc.js", import.meta.url), "utf8");
type Frame = any[];

function runtime() {
  const sent: Frame[] = [];
  const received: Frame[] = [];
  const calls: any[] = [];
  const toasts: string[] = [];
  const failures: string[] = [];
  const interceptors = new Map<string, boolean>();
  const state = {
    enabled: true,
    startFailure: "",
    preloadFailure: "",
    refreshFailure: "",
    gatewayEnabled: false,
    gatewayFailure: "",
    clientFailure: "",
    resumeWait: Promise.resolve(),
    chain: async (value: any) => value,
    hangRequests: new Set<string>(),
  };
  const acknowledgements = new Map<string, () => void>();
  class PortMessageEvent extends MessageEvent<any> {
    get data() { return super.data; }
  }
  class MessagePort {
    listeners: any[] = [];
    addEventListener(type: string, listener: any, options: any) {
      assert.equal(type, "message");
      assert.equal(options.capture, true);
      this.listeners.push(listener);
    }
    postMessage(frame: Frame) {
      sent.push(frame);
      if (frame[0] === "push") acknowledgements.get(frame[1][2][0])?.();
    }
    dispatchEvent(event: MessageEvent) {
      Object.defineProperty(event, "currentTarget", { value: this });
      for (const listener of this.listeners) listener(event);
      received.push(event.data);
      return true;
    }
  }
  const window = { MessagePort, MessageEvent: PortMessageEvent } as any;
  const port = new MessagePort();
  const client = {
    async sendRequest(method: string, params: any, options: any) {
      if (state.hangRequests.has(method)) return new Promise(() => {});
      calls.push({ method, params, options });
      await new Promise<void>((resolve) => {
        acknowledgements.set(method, resolve);
        port.postMessage(["push", ["pipeline", -19, [method], []]]);
      });
      return {};
    },
    async unsubscribeInactiveConversation(threadId: string) {
      calls.push({ method: "unsubscribeInactiveConversation", threadId });
    },
    async resumeThread(params: any) {
      calls.push({ method: "resumeThread", params });
      await state.resumeWait;
    },
  };
  const create = new Function("window", "codexPlusExtensionListeners", "codexPlusExtensionInterceptors",
    "codexPlusRunWaterfall", "codexPlusMarkExtensionFailure", "showToast", "codexPerModelContextEnabled",
    "prepareCodexThreadContextStart", "preloadCodexThreadColdContext", "noteCodexThreadRuntimeContext", "codexPlusAppServerClient", "refreshCodexThreadModelBeforeTurn",
    "codexGatewayRecoveryEnabled", "prepareCodexGatewayReconnect",
    "runCodexPlusExtensionCallback", "codexPlusRpcMiddlewareTimeoutMsOverride",
    `${source}\nreturn { decode: codexPlusRpcDecode, install: installCodexPlusRpcFrameInterceptor };`);
  const listeners = new Map();
  const notedContexts: any[] = [];
  const install = (catalog?: Map<string, number>) => create(window, listeners, interceptors, (_name: string, value: any) => state.chain(value),
    (_key: string, message: string) => failures.push(message), (message: string) => toasts.push(message),
    () => state.enabled,
    async (method: string, params: any, hostId: string) => {
      calls.push({ method: "prepare", requestMethod: method, params, hostId });
      if (state.startFailure) throw new Error(state.startFailure);
      const contextWindow = catalog?.get(params.collaborationMode?.settings?.model) ?? 262144;
      return { ...params, config: { ...params.config, model_context_window: contextWindow,
        model_auto_compact_token_limit: Math.floor(contextWindow * 0.9) } };
    },
    async (params: any, hostId: string, sendRequest: any) => {
      calls.push({ method: "preload", params, hostId });
      if (state.preloadFailure) throw new Error(state.preloadFailure);
      await sendRequest("thread/read", { threadId: params.conversationId || params.threadId, includeTurns: false }, { timeoutMs: 5000 });
      return true;
    },
    (method: string, params: any, result: any, hostId: string) => {
      calls.push({ method: "noted", requestMethod: method, params, result, hostId });
      notedContexts.push({ method, params, result, hostId });
    },
    async (hostId: string) => {
      assert.equal(hostId, "local");
      if (state.clientFailure) throw new Error(state.clientFailure);
      return client;
    },
    async (host: any, sendRequest: any, method: string, params: any) => {
      calls.push({ method: "refresh", host, requestMethod: method, params });
      if (state.refreshFailure) throw new Error(state.refreshFailure);
      await sendRequest("thread/read", { threadId: params.threadId }, { timeoutMs: 5000 });
      await sendRequest("thread/resume", { threadId: params.threadId, excludeTurns: true }, { timeoutMs: 5000 });
      await sendRequest("thread/unsubscribe", { threadId: params.threadId }, { timeoutMs: 5000 });
      const contextWindow = catalog?.get(params.collaborationMode.settings.model);
      const config = contextWindow ? { model_context_window: contextWindow, model_auto_compact_token_limit: Math.floor(contextWindow * 0.9) } : { model_context_window: 262144 };
      await sendRequest("thread/resume", { threadId: params.threadId, config });
    },
    () => state.gatewayEnabled,
    async (_method: string, params: any, _host: string, sendRequest: any) => {
      calls.push({ method: "gateway", params });
      if (state.gatewayFailure) throw new Error(state.gatewayFailure);
      await sendRequest("gateway/check", { threadId: params.threadId }, { timeoutMs: 5000 });
    },
    (_key: string, _name: string, run: () => any) => ({ ok: true, value: run() }),
    40);
  const api = install();
  const settle = async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
  };
  const subscribe = (hostId: string, receiver = -19, target = port) =>
    target.postMessage(["push", ["pipeline", receiver, ["subscribe"], [{
      type: "notification", key: { hostId }, methods: [["turn/completed"]], listener: ["export", -3],
    }]]]);
  return { api, install, window, port, sent, received, calls, notedContexts, state, toasts, failures, listeners, interceptors, subscribe, settle };
}

function startFrame(receiver = -19): Frame {
  return ["push", ["pipeline", receiver, ["startConversation"], [{
    clientUserMessageId: "message", input: [[{ type: "text", text: "fixture" }]],
    config: { "features.web_search": false },
    collaborationMode: { mode: "default", settings: { model: "supplier/model", reasoning_effort: "high" } },
  }, { onSettled: ["export", -5] }]]];
}

function turnFrame(hostId: string | undefined = "local"): Frame {
  return ["resolve", 7, {
    executionHostId: hostId, conversationId: "thread",
    resume: { conversationId: "thread", collaborationMode: { settings: { model: "supplier/model" } } },
    start: { request: { threadId: "thread", input: [[{ type: "text", text: "fixture" }]],
      collaborationMode: { settings: { model: "supplier/model" } } } },
    steer: { input: [[{ type: "text", text: "fixture" }]] },
  }];
}

describe("runtime context through host RPC", () => {
  it("opens session maintenance from the pending journal notice only when clicked", async () => {
    const notices: any[] = [];
    const requests: any[] = [];
    const notify = new Function("window", "showToast", "postJson", `${source}\nreturn codexPlusRpcRejectNotice;`)(
      {}, (_message: string, options: any) => notices.push(options),
      (route: string, payload: any) => { requests.push({ route, payload }); return { status: "ok" }; });
    notify("普通错误");
    assert.equal(notices[0].onAction, undefined);
    notify("Provider sync recovery is pending: fixture");
    assert.equal(notices[1].actionLabel, "打开会话维护");
    assert.deepEqual(requests, []);
    await notices[1].onAction();
    assert.deepEqual(requests, [{ route: "/manager/open", payload: { page: "sessions" } }]);
  });
  it("passes the original frame through when the gateway client cannot be found", async () => {
    const env = runtime();
    env.state.enabled = false;
    env.state.gatewayEnabled = true;
    env.state.clientFailure = "client unavailable";
    const frame = turnFrame();
    env.port.postMessage(frame);
    await env.settle();
    assert.equal(env.sent.at(-1), frame);
    assert.equal(env.calls.length, 0);
  });

  it("prepares the gateway before context refresh and sends the original turn", async () => {
    const env = runtime();
    env.state.gatewayEnabled = true;
    const frame = turnFrame();
    env.port.postMessage(frame);
    await env.settle();
    assert.deepEqual(env.calls.slice(0, 3).map((call) => call.method), ["gateway", "gateway/check", "refresh"]);
    assert.equal(env.calls[0].params.threadId, "thread");
    assert.equal(env.sent.at(-1)?.[0], "resolve");
  });

  it("rejects a failed gateway preparation and leaves remote turns untouched", async () => {
    const env = runtime();
    env.state.enabled = false;
    env.state.gatewayEnabled = true;
    env.state.gatewayFailure = "gateway unavailable";
    env.port.postMessage(turnFrame());
    await env.settle();
    assert.deepEqual(env.sent.at(-1), ["reject", 7, ["error", "Error", "gateway unavailable"]]);
    assert.equal(env.calls.some((call) => call.method === "refresh"), false);
    const remote = turnFrame("remote");
    env.port.postMessage(remote);
    assert.equal(env.sent.at(-1), remote);
  });

  it("adds fresh settings before creating a proven local conversation and preserves callbacks", async () => {
    const env = runtime();
    env.subscribe("local");
    const frame = startFrame();
    env.port.postMessage(frame);
    await env.settle();
    const created = env.sent.at(-1)![1][3];
    assert.deepEqual(created[0].config, { "features.web_search": false,
      model_context_window: 262144, model_auto_compact_token_limit: 235929 });
    assert.equal(created[1], frame[1][3][1]);
    assert.equal(env.calls[0].requestMethod, "thread/start");
    assert.equal(env.calls.some((call) => call.method === "refresh"), false);
  });

  it("binds the composer selection only to the corresponding successful local start", async () => {
    const env = runtime();
    env.subscribe("local");
    env.port.postMessage(startFrame());
    env.port.postMessage(["pull", 52]);
    await env.settle();
    const reply = (id: number) => env.port.dispatchEvent(new env.window.MessageEvent("message",
      { data: ["resolve", id, { conversationId: "created-" + id }] }));
    reply(51);
    reply(52);
    reply(52);
    const noted = env.calls.filter(c => c.method === "noted");
    assert.equal(noted.length, 1);
    assert.equal(noted[0].result.thread.id, "created-52");
    assert.equal(noted[0].params.config.model_context_window, 262144);
    assert.equal(noted[0].hostId, "local");
  });

  it("leaves remote, unknown and same-receiver other-port starts untouched", () => {
    const env = runtime();
    env.subscribe("local");
    env.subscribe("remote", -20);
    const remote = startFrame(-20);
    const unknown = startFrame(-21);
    const otherPort = new env.window.MessagePort();
    const other = startFrame();
    env.port.postMessage(remote);
    env.port.postMessage(unknown);
    otherPort.postMessage(other);
    assert.equal(env.sent.at(-3), remote);
    assert.equal(env.sent.at(-2), unknown);
    assert.equal(env.sent.at(-1), other);
    assert.equal(env.calls.length, 0);
  });

  it("also adds context to local raw thread/start and thread/fork calls", async () => {
    for (const method of ["thread/start", "thread/fork"]) {
      const env = runtime();
      env.subscribe("local");
      env.port.postMessage(["push", ["pipeline", -19, ["sendRequest"], [method, { model: "supplier/model" }]]]);
      await env.settle();
      assert.equal(env.sent.at(-1)![1][3][1].config.model_context_window, 262144);
      assert.equal(env.calls[0].requestMethod, method);
    }
  });

  it("refreshes a local turn without blocking its own same-port requests", async () => {
    const env = runtime();
    const frame = turnFrame();
    env.port.postMessage(frame);
    await env.settle();
    assert.deepEqual(env.calls.map((call) => call.method),
      ["refresh", "thread/read", "thread/resume", "thread/unsubscribe", "resumeThread"]);
    assert.deepEqual(env.calls[0].host, { hostId: "local" });
    assert.equal(env.calls[3].params.threadId, "thread");
    assert.equal(env.calls[4].params.config.model_context_window, 262144);
    assert.deepEqual(env.sent[0], ["resolve", 7, { ...frame[2], conversationId: ["promise", -0.25] }]);
    assert.deepEqual(env.sent.at(-1), ["resolve", -0.25, "thread"]);
  });

  it("lets a same-port interrupt through while the next turn waits for context", async () => {
    const env = runtime();
    let resume!: () => void;
    env.state.resumeWait = new Promise<void>((resolve) => { resume = resolve; });
    env.subscribe("local");
    env.port.postMessage(turnFrame());
    try {
      await env.settle();
      assert.equal(env.calls.at(-1)?.method, "resumeThread");
      const interrupt: Frame = ["push", ["pipeline", -19, ["sendRequest"],
        ["turn/interrupt", { threadId: "thread", turnId: "running" }]]];
      env.port.postMessage(interrupt);
      assert.deepEqual(env.sent.at(-1), interrupt);
      assert.equal(env.sent.some((frame) => frame[0] === "resolve" && frame[1] === -0.25), false);
    } finally {
      resume();
      await env.settle();
    }
    assert.deepEqual(env.sent.at(-1), ["resolve", -0.25, "thread"]);
  });

  it("waits for an existing push queue, then lets preflight RPC progress", async () => {
    const env = runtime();
    let release!: () => void;
    env.interceptors.set("codex/request", true);
    env.state.chain = async (value) => {
      if (value.method === "hooks/list") await new Promise<void>((resolve) => { release = resolve; });
      return value;
    };
    const first: Frame = ["push", ["pipeline", -19, ["sendRequest"], ["hooks/list", {}]]];
    env.port.postMessage(first);
    await env.settle();
    env.port.postMessage(turnFrame());
    const later: Frame = ["push", ["pipeline", -19, ["markRead"], ["thread"]]];
    env.port.postMessage(later);
    assert.equal(env.sent.length, 0);
    release();
    await env.settle();
    assert.equal(env.sent[0], first);
    assert.equal(env.sent[2], later);
    assert.deepEqual(env.sent.at(-1), ["resolve", -0.25, "thread"]);
    assert.equal(env.calls.at(-1).method, "resumeThread");
  });

  it("rejects a failed refresh without sending the original turn", async () => {
    const env = runtime();
    env.state.refreshFailure = "window refresh failed";
    const frame = turnFrame();
    env.port.postMessage(frame);
    await env.settle();
    assert.deepEqual(env.sent, [
      ["resolve", 7, { ...frame[2], conversationId: ["promise", -0.25] }],
      ["reject", -0.25, ["error", "Error", "window refresh failed"]],
    ]);
    assert.deepEqual(env.toasts, ["window refresh failed"]);
  });

  it("preserves push numbering when reading a new conversation config fails", async () => {
    const env = runtime();
    env.subscribe("local");
    env.state.startFailure = "catalog unreadable";
    env.port.postMessage(startFrame());
    const later: Frame = ["push", ["pipeline", -19, ["markRead"], ["thread"]]];
    env.port.postMessage(later);
    await env.settle();
    assert.deepEqual(env.sent[1], ["push", ["pipeline", -19, ["startConversation"],
      [...startFrame()[1][3], ["promise", -0.5]]]]);
    assert.deepEqual(env.sent[2], ["reject", -0.5, ["error", "Error", "catalog unreadable"]]);
    assert.equal(env.sent[3], later);
    assert.deepEqual(env.toasts, ["catalog unreadable"]);
  });

  it("rejects raw create calls with their original errors and preserves callback exports", async () => {
    for (const method of ["thread/start", "thread/fork"]) {
      const env = runtime();
      env.subscribe("local");
      env.state.startFailure = "catalog unreadable";
      const args = [method, { model: "supplier/model", callback: ["export", -8] }, { onSettled: ["export", -9] }];
      env.port.postMessage(["push", ["pipeline", -19, ["sendRequest"], args]]);
      await env.settle();
      assert.deepEqual(env.sent[1], ["push", ["pipeline", -19, ["sendRequest"], [...args, ["promise", -0.5]]]]);
      assert.deepEqual(env.sent[2], ["reject", -0.5, ["error", "Error", "catalog unreadable"]]);
    }
  });

  it("rejects the native creation-input callback without changing the original start push", async () => {
    const env = runtime();
    env.subscribe("local");
    env.state.startFailure = "catalog unreadable";
    const frame = startFrame();
    frame[1][3][1].readThreadCreationInputs = ["export", -8];
    env.port.postMessage(frame);
    await env.settle();
    assert.deepEqual(env.sent[1], frame);
    assert.equal(env.sent.length, 2);
    const callback: Frame = ["push", ["pipeline", -8, [], [{
      clientUserMessageId: "message", config: { original: true }, nested: ["export", -17],
    }, "full"]]];
    const originalArgs = [...callback[1][3]];
    env.port.dispatchEvent(new env.window.MessageEvent("message", { data: callback }));
    await env.settle();
    assert.deepEqual(env.received, [
      ["push", ["pipeline", -8, [], [...originalArgs, ["promise", -0.5]]]],
      ["reject", -0.5, ["error", "Error", "catalog unreadable"]],
    ]);
    env.port.postMessage(["release", -0.5, 1]);
    assert.equal(env.sent.length, 2);
    env.port.postMessage(["release", -17, 1]);
    assert.deepEqual(env.sent.at(-1), ["release", -17, 1]);
    const creation = env.window.__codexPlusRpcCreationFailures.get(env.port);
    assert.equal(creation.pending.size, 0);
    assert.equal(creation.callbacks.size, 0);
  });

  it("matches creation failures by port, callback export and client message", async () => {
    const env = runtime();
    env.subscribe("local");
    env.state.startFailure = "catalog unreadable";
    const frame = startFrame();
    frame[1][3][1].readThreadCreationInputs = ["export", -8];
    env.port.postMessage(frame);
    await env.settle();
    const unrelated: Frame = ["push", ["pipeline", -8, [], [{ clientUserMessageId: "other" }, "full"]]];
    env.port.dispatchEvent(new env.window.MessageEvent("message", { data: unrelated }));
    assert.deepEqual(unrelated[1][3], [{ clientUserMessageId: "other" }, "full"]);
    const otherPort = new env.window.MessagePort();
    const other: Frame = ["push", ["pipeline", -8, [], [{ clientUserMessageId: "message" }, "full"]]];
    otherPort.dispatchEvent(new env.window.MessageEvent("message", { data: other }));
    assert.deepEqual(other[1][3], [{ clientUserMessageId: "message" }, "full"]);
    env.api.install();
    env.port.dispatchEvent(new env.window.MessageEvent("message", { data: ["release", -8, 1] }));
    assert.equal(env.window.__codexPlusRpcCreationFailures.get(env.port).callbacks.size, 0);
    assert.equal(env.port.listeners.length, 0);
  });

  it("returns untouched data for events without port state and unrelated frames on a tracked port", async () => {
    const env = runtime();
    const data = { marker: "other event" };
    assert.equal(new env.window.MessageEvent("message", { data }).data, data);
    const other = new env.window.MessagePort();
    other.dispatchEvent(new env.window.MessageEvent("message", { data }));
    assert.equal(env.received.at(-1), data);
    env.subscribe("local");
    env.state.startFailure = "catalog unreadable";
    env.port.postMessage(startFrame());
    await env.settle();
    const frame: Frame = ["resolve", 19, { value: "original" }];
    env.port.dispatchEvent(new env.window.MessageEvent("message", { data: frame }));
    assert.equal(env.received.at(-1), frame);
  });

  it("consumes only its synthetic promise releases and continues numbering across failures", async () => {
    const env = runtime();
    env.subscribe("local");
    env.state.startFailure = "catalog unreadable";
    env.port.postMessage(startFrame());
    await env.settle();
    for (const id of [-5, -0.5, -0.5]) {
      env.port.dispatchEvent(new env.window.MessageEvent("message", { data: ["release", id, 1] }));
    }
    assert.deepEqual(env.received, [["release", -5, 1], ["resolve", 0.5, ["undefined"]], ["release", -0.5, 1]]);
    env.port.postMessage(startFrame());
    await env.settle();
    assert.deepEqual(env.sent.at(-1), ["reject", -1.5, ["error", "Error", "catalog unreadable"]]);
    assert.equal(env.port.listeners.length, 0);
  });

  it("preserves extension rejection reasons without preparing context", async () => {
    const env = runtime();
    env.subscribe("local");
    env.state.startFailure = "context must not run";
    env.listeners.set("agent/pre-step", new Set([{ scriptKey: "fixture",
      handler: () => ({ kind: "reject", reason: "blocked by extension" }) }]));
    env.port.postMessage(startFrame());
    await env.settle();
    assert.deepEqual(env.sent[2], ["reject", -0.5, ["error", "Error", "blocked by extension"]]);
    assert.deepEqual(env.toasts, ["blocked by extension"]);
    assert.deepEqual(env.calls, []);
  });

  it("upgrades an older interceptor without wrapping it", () => {
    const env = runtime();
    const original = env.window.__codexPlusRpcFrameInterceptor.original;
    env.window.__codexPlusRpcFrameInterceptor.version = 19;
    env.api.install();
    assert.equal(env.window.__codexPlusRpcFrameInterceptor.version, 22);
    assert.equal(env.window.__codexPlusRpcFrameInterceptor.original, original);
  });

  it("uses the reinjected catalog for both a new conversation and the same idle thread (#3206)", async () => {
    const env = runtime();
    const patched = env.window.MessagePort.prototype.postMessage;
    env.subscribe("local");
    const old = new Map([["supplier/model", 272000], ["supplier/other", 400000]]);
    env.install(old);
    const current = new Map(old);
    env.install(current);
    current.set("supplier/new", 1048576);
    for (const [index, [model, size]] of ([["supplier/model", 500000], ["supplier/model", 272000],
      ["supplier/other", 400000], ["supplier/new", 1048576]] as const).entries()) {
      current.set(model, size);
      const start = startFrame();
      start[1][3][0].collaborationMode.settings.model = model;
      env.port.postMessage(start);
      await env.settle();
      const config = { model_context_window: size, model_auto_compact_token_limit: Math.floor(size * 0.9) };
      assert.deepEqual(env.sent.at(-1)![1][3][0].config, { "features.web_search": false, ...config });
      assert.equal(env.sent.at(-1)![1][3][1], start[1][3][1]);
      const turn = turnFrame();
      turn[2].start.request.collaborationMode.settings.model = model;
      env.port.postMessage(turn);
      await env.settle();
      assert.deepEqual(env.calls.at(-1).params, { threadId: "thread", config });
      assert.deepEqual(env.sent.at(-1), ["resolve", -0.25 - index, "thread"]);
    }
    assert.equal(env.window.MessagePort.prototype.postMessage, patched);
  });

  it("replans a queued start and turn against the catalog installed before the port drains", async () => {
    const env = runtime();
    env.install(new Map([["supplier/model", 272000]]));
    env.subscribe("local");
    let release!: () => void;
    env.interceptors.set("codex/request", true);
    env.state.chain = async (value) => {
      if (value.method === "hooks/list") await new Promise<void>((resolve) => { release = resolve; });
      return value;
    };
    env.port.postMessage(["push", ["pipeline", -19, ["sendRequest"], ["hooks/list", {}]]]);
    await env.settle();
    const turn = turnFrame();
    env.port.postMessage(startFrame());
    env.port.postMessage(turn);
    env.install(new Map([["supplier/model", 500000]]));
    release();
    await env.settle();
    const start = env.sent.find((frame) => frame[1]?.[2]?.[0] === "startConversation")!;
    assert.equal(start[1][3][0].config.model_context_window, 500000);
    assert.deepEqual(env.calls.at(-1).params.config, { model_context_window: 500000, model_auto_compact_token_limit: 450000 });
    assert.deepEqual(env.sent.at(-1), ["resolve", -0.25, "thread"]);
  });

  it("skips remote, unknown, steer-only and disabled context turns synchronously", () => {
    const env = runtime();
    for (const frame of [turnFrame("remote"), turnFrame(""), turnFrame()]) {
      if (frame[2].executionHostId === "local") delete frame[2].start;
      env.port.postMessage(frame);
      assert.equal(env.sent.at(-1), frame);
    }
    env.state.enabled = false;
    const local = turnFrame();
    env.port.postMessage(local);
    assert.equal(env.sent.at(-1), local);
    assert.equal(env.calls.length, 0);
  });

  it("keeps extension failures fail-open while still applying required context", async () => {
    const env = runtime();
    env.interceptors.set("codex/request", true);
    env.state.chain = async () => { throw new Error("extension broken"); };
    env.port.postMessage(turnFrame());
    await env.settle();
    assert.equal(env.sent.at(-1)![0], "resolve");
    assert.ok(env.failures.some((failure) => failure.includes("extension broken")));
    assert.equal(env.calls.at(-1).method, "resumeThread");
  });

  it("forwards a hung context frame unchanged after the middleware timeout (issue #3098)", async () => {
    const env = runtime();
    env.state.enabled = false;
    env.state.gatewayEnabled = true;
    env.state.hangRequests.add("gateway/check");
    const frame = turnFrame();
    env.port.postMessage(frame);
    await new Promise((resolve) => setTimeout(resolve, 150));
    assert.equal(env.sent.at(-1), frame, "超时后原帧必须原样发出，不能让端口队列卡死");
    assert.ok(env.failures.some((failure) => failure.includes("超时")));
  });

  it("does not release a required context turn on the extension timeout", async () => {
    const env = runtime();
    let resume!: () => void;
    env.state.resumeWait = new Promise((resolve) => { resume = resolve; });
    const frame = turnFrame();
    delete frame[2].start.request.threadId;
    env.port.postMessage(frame);
    await new Promise((resolve) => setTimeout(resolve, 85));
    assert.equal(env.calls.at(-1).method, "resumeThread");
    assert.equal(env.calls[0].params.threadId, "thread");
    assert.deepEqual(env.sent[0], ["resolve", 7, { ...frame[2], conversationId: ["promise", -0.25] }]);
    assert.equal(env.sent.some((item) => item[0] === "resolve" && item[1] === -0.25), false);
    resume();
    await env.settle();
    assert.deepEqual(env.sent.at(-1), ["resolve", -0.25, "thread"]);
  });

  it("notes runtime context on local thread/fork, thread/start and startConversation replies (#3615)", async () => {
    const env = runtime();
    env.subscribe("local");

    env.port.postMessage(["push", ["pipeline", -19, ["sendRequest"], [
      "thread/fork", { threadId: "parent-1", model: "supplier/model" },
    ]]]);
    await env.settle();
    const forkReply: Frame = ["resolve", 2, { thread: { id: "side-1" } }];
    env.port.dispatchEvent(new env.window.MessageEvent("message", { data: forkReply }));
    assert.equal(env.notedContexts.length, 1);
    assert.equal(env.notedContexts[0].method, "thread/fork");
    assert.equal(env.notedContexts[0].params.config?.model_context_window, 262144);
    assert.deepEqual(env.notedContexts[0].result, { thread: { id: "side-1" } });
    assert.equal(env.notedContexts[0].hostId, "local");

    env.port.postMessage(startFrame());
    await env.settle();
    const startReply: Frame = ["resolve", 3, { status: "created", conversationId: "new-1" }];
    env.port.dispatchEvent(new env.window.MessageEvent("message", { data: startReply }));
    assert.equal(env.notedContexts.length, 2);
    assert.equal(env.notedContexts[1].method, "thread/start");
    assert.equal(env.notedContexts[1].params.config?.model_context_window, 262144);
    assert.deepEqual(env.notedContexts[1].result, { thread: { id: "new-1" } });
    assert.equal(env.notedContexts[1].hostId, "local");

    // 失败回包不记录上下文签名。
    env.port.postMessage(["push", ["pipeline", -19, ["sendRequest"], [
      "thread/fork", { threadId: "parent-2", model: "supplier/model" },
    ]]]);
    await env.settle();
    env.port.dispatchEvent(new env.window.MessageEvent("message", { data: ["reject", 4, ["error", "Error", "fork failed"]] }));
    assert.equal(env.notedContexts.length, 2);
  });

  it("injects cold context config and notes reply on local resumeThread and sendRequest(thread/resume) (#3837)", async () => {
    const env = runtime();
    env.subscribe("local");

    env.port.postMessage(["push", ["pipeline", -19, ["resumeThread"], [{ threadId: "cold-1" }]]]);
    await env.settle();
    const prepare1 = env.calls.find((call) => call.method === "prepare" && call.requestMethod === "thread/resume");
    assert.ok(prepare1, "resumeThread must invoke prepareCodexThreadContextStart('thread/resume', ...)");
    const resolved1 = env.sent.find((frame) => frame[0] === "resolve" && frame[1] === -0.25);
    assert.equal(resolved1?.[2]?.config?.model_context_window, 262144);
    env.port.dispatchEvent(new env.window.MessageEvent("message", { data: ["resolve", 2, { model: "supplier/model", thread: { id: "cold-1" } }] }));
    assert.equal(env.notedContexts.length, 1);
    assert.equal(env.notedContexts[0].method, "thread/resume");
    assert.equal(env.notedContexts[0].params.config?.model_context_window, 262144);

    env.port.postMessage(["push", ["pipeline", -19, ["sendRequest"], ["thread/resume", { threadId: "cold-2" }]]]);
    await env.settle();
    const resolved2 = env.sent.find((frame) => frame[0] === "resolve" && frame[1] === -1.25);
    assert.equal(resolved2?.[2]?.config?.model_context_window, 262144);
    env.port.dispatchEvent(new env.window.MessageEvent("message", { data: ["resolve", 3, { model: "supplier/model", thread: { id: "cold-2" } }] }));
    assert.equal(env.notedContexts.length, 2);
    assert.equal(env.notedContexts[1].method, "thread/resume");
    assert.equal(env.notedContexts[1].params.threadId, "cold-2");
  });

  it("preloads cold context before local resumeConversation and stays fail-open on preload error (#3837)", async () => {
    const env = runtime();
    env.subscribe("local");

    env.port.postMessage(["push", ["pipeline", -19, ["resumeConversation"], [{ conversationId: "conv-1", intent: "open" }]]]);
    await env.settle();
    assert.equal(env.calls[0]?.method, "preload");
    assert.equal(env.calls[0]?.params?.conversationId, "conv-1");
    assert.equal(env.calls[1]?.method, "thread/read");
    const resolved1 = env.sent.find((frame) => frame[0] === "resolve" && frame[1] === -0.25);
    assert.deepEqual(resolved1?.[2], { conversationId: "conv-1", intent: "open" });

    // 预加载抛错时不能卡死或拒绝打开会话，必须 fail-open 放行原参数。
    env.state.preloadFailure = "catalog unavailable";
    env.port.postMessage(["push", ["pipeline", -19, ["resumeConversation"], [{ conversationId: "conv-2", intent: "view" }]]]);
    await env.settle();
    const resolved2 = env.sent.find((frame) => frame[0] === "resolve" && frame[1] === -1.25);
    assert.deepEqual(resolved2?.[2], { conversationId: "conv-2", intent: "view" });
  });

  it("skips cold context gate for already-configured, excludeTurns, remote, or disabled resumes (#3837)", () => {
    const env = runtime();
    env.subscribe("local");
    env.subscribe("remote", -20);

    const configured: Frame = ["push", ["pipeline", -19, ["resumeThread"], [{ threadId: "t1", config: { model_context_window: 262144 } }]]];
    env.port.postMessage(configured);
    assert.equal(env.sent.at(-1), configured);

    const excluded: Frame = ["push", ["pipeline", -19, ["sendRequest"], ["thread/resume", { threadId: "t2", excludeTurns: true }]]];
    env.port.postMessage(excluded);
    assert.equal(env.sent.at(-1), excluded);

    const remote: Frame = ["push", ["pipeline", -20, ["resumeConversation"], [{ conversationId: "t3", intent: "open" }]]];
    env.port.postMessage(remote);
    assert.equal(env.sent.at(-1), remote);

    env.state.enabled = false;
    const disabled: Frame = ["push", ["pipeline", -19, ["resumeConversation"], [{ conversationId: "t4", intent: "open" }]]];
    env.port.postMessage(disabled);
    assert.equal(env.sent.at(-1), disabled);
    assert.equal(env.calls.length, 0);
  });

  it("bypasses resume gate for internal sendRequest(thread/resume) during context refresh and exposes restore helper (#3915)", async () => {
    const sent: Frame[] = [];
    class Port {
      postMessage(frame: Frame) { sent.push(frame); }
    }
    const win: any = { MessagePort: Port, __codexPlusContextRefreshPending: new Set(["thread"]) };
    const providerCalls: any[] = [];
    const inspectEnv = new Function(
      "window", "codexPlusBackendSettings", "prepareCodexThreadProviderResume",
      "codexPlusExtensionListeners", "codexPlusExtensionInterceptors",
      "codexPlusRunWaterfall", "codexPlusMarkExtensionFailure", "showToast", "codexPerModelContextEnabled",
      "prepareCodexThreadContextStart", "preloadCodexThreadColdContext", "noteCodexThreadRuntimeContext",
      "codexPlusAppServerClient", "refreshCodexThreadModelBeforeTurn",
      "codexGatewayRecoveryEnabled", "prepareCodexGatewayReconnect",
      "runCodexPlusExtensionCallback", "codexPlusRpcMiddlewareTimeoutMsOverride",
      `${source}\nreturn { makeSend: codexPlusRpcContextSendRequest, planFrame: codexPlusRpcPlanFrame };`,
    )(
      win, { providerSyncEnabled: true },
      async (params: any) => { providerCalls.push(params); return null; },
      new Map(), new Map(), (_n: string, v: any) => v, () => {}, () => {}, () => true,
      async (_m: string, p: any) => p, async () => true, () => {}, async () => ({}),
      async () => false, () => false, async () => {}, (_k: string, _n: string, r: any) => ({ ok: true, value: r() }), 40,
    );
    const port = new Port();
    port.postMessage(["push", ["pipeline", -19, ["subscribe"], [{
      type: "notification", key: { hostId: "local" }, methods: [["turn/completed"]], listener: ["export", -3],
    }]]]);
    // 模拟正在刷新上下文时的内部 sendRequest("thread/resume", { excludeTurns: true })，
    // 绝不能被 codexPlusRpcPlanResume 拦进供应商准备闸门而与 __codexPlusContextRefreshPending 自锁。
    const internalRestore: Frame = ["push", ["pipeline", -19, ["sendRequest"],
      ["thread/resume", { threadId: "thread", excludeTurns: true }]]];
    assert.equal(inspectEnv.planFrame(internalRestore, port), null,
      "internal sendRequest(thread/resume) during context refresh must bypass resume gate");
    assert.equal(providerCalls.length, 0);

    // 通过 RPC 通道传入的 sendRequest 应带 restore 方法，即使外层 signal 已中止仍可恢复订阅。
    const restoredCalls: any[] = [];
    const controller = new AbortController();
    controller.abort(new Error("aborted"));
    const wrapped = inspectEnv.makeSend({
      sendRequest: async (method: string, params: any, options: any) => {
        restoredCalls.push({ method, params, options });
        return { thread: { status: { type: "idle" } } };
      },
      resumeThread: async () => ({}),
    }, controller.signal);
    assert.equal(typeof wrapped.restore, "function", "RPC context sendRequest must expose restore() for post-abort resubscribe");
    await wrapped.restore({ threadId: "thread", excludeTurns: true }, { timeoutMs: 5000 });
    assert.deepEqual(restoredCalls, [{
      method: "thread/resume",
      params: { threadId: "thread", excludeTurns: true },
      options: { timeoutMs: 5000 },
    }]);
  });
});
