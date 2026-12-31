import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { describe, it } from "node:test";

// Codex 26.1201（rspack）起 app-server 请求在宿主进程里发出、不经过页面：
// 旧的请求客户端补丁（launcher 断点捕获、原型补丁、codex/exchange）不会再跑。
// 这里守住依赖它的功能在新版上的去向：移植到 RPC 帧 / 宿主 facade，或明确停用。
const inject = (name: string) => readFileSync(new URL(`../../../assets/inject/renderer-inject/${name}`, import.meta.url), "utf8");
const rpcSource = inject("91-extension-rpc.js");
const sessionShare = inject("80-session-share.js");
const extensionRuntime = inject("91-extension-runtime.js");

function singleFunction(source: string, name: string) {
  const start = source.search(new RegExp(`\\n  (async )?function ${name}\\(`));
  assert.ok(start >= 0, `${name} not found`);
  const end = source.indexOf("\n  }\n", start);
  return source.slice(start, end + 4);
}

type Frame = any[];

function rpcRuntime() {
  const sent: Frame[] = [];
  const notes: any[] = [];
  const state = {
    managed: { profileId: "p1", provider: "codex_plus_managed", baseUrl: "http://127.0.0.1:41234/v1" } as any,
    gateway: false,
    generation: "g1",
    providerOverride: false,
    provider: "custom",
  };
  class PortMessageEvent extends MessageEvent<any> {
    get data() { return super.data; }
  }
  class MessagePort {
    listeners: any[] = [];
    addEventListener(_type: string, listener: any) { this.listeners.push(listener); }
    postMessage(frame: Frame) { sent.push(frame); }
    dispatchEvent(event: MessageEvent) {
      Object.defineProperty(event, "currentTarget", { value: this });
      for (const listener of this.listeners) listener(event);
      return true;
    }
  }
  const window = { MessagePort, MessageEvent: PortMessageEvent } as any;
  const create = new Function("window", "codexPlusExtensionListeners", "codexPlusExtensionInterceptors",
    "codexPlusRunWaterfall", "codexPlusMarkExtensionFailure", "showToast", "runCodexPlusExtensionCallback",
    "codexManagedSessionConnection", "applyCodexManagedSessionConnection", "codexGatewayRecoveryEnabled",
    "prepareCodexGatewayReconnect", "noteCodexGatewayThreadStart", "noteCodexManagedSessionStart",
    "codexRemoteSessionProviderOverrideEnabled", "applyCodexRemoteSessionProviderOverride",
    "codexPlusRpcMiddlewareTimeoutMsOverride",
    `${rpcSource}\nreturn { install: installCodexPlusRpcFrameInterceptor };`);
  create(window, new Map(), new Map(), async (_name: string, value: any) => value, () => {}, () => {},
    (_key: string, _name: string, run: () => any) => ({ ok: true, value: run() }),
    () => state.managed,
    (method: string, params: any, hostId: string) => {
      if (!state.managed || hostId !== "local" || method !== "thread/start") return params;
      return { ...params, modelProvider: "codex_plus_managed",
        config: { ...params.config, model_provider: "codex_plus_managed",
          "model_providers.codex_plus_managed": { base_url: state.managed.baseUrl } } };
    },
    () => state.gateway,
    async (method: string) => (method === "thread/start" && state.gateway ? state.generation : undefined),
    (...args: any[]) => notes.push(["gateway", ...args]),
    (...args: any[]) => notes.push(["managed", ...args]),
    () => state.providerOverride,
    (_method: string, params: any) => state.providerOverride
      ? { ...params, modelProvider: state.provider }
      : params,
    200);
  const port = new MessagePort();
  const settle = async () => {
    for (let index = 0; index < 4; index += 1) await new Promise((resolve) => setTimeout(resolve, 0));
  };
  const receive = (frame: Frame) => {
    const event = new window.MessageEvent("message", { data: frame });
    port.dispatchEvent(event);
    return event.data;
  };
  port.postMessage(["push", ["pipeline", -19, ["subscribe"], [{
    type: "notification", key: { hostId: "local" }, methods: [["turn/completed"]], listener: ["export", -3],
  }]]]);
  return { port, sent, notes, state, settle, receive };
}

function startFrame(): Frame {
  return ["push", ["pipeline", -19, ["startConversation"], [{
    clientUserMessageId: "message", input: [[{ type: "text", text: "fixture" }]],
    config: { "features.web_search": false },
  }, { onSettled: ["export", -5] }]]];
}

describe("Codex 26.1201 请求不经过页面：RPC 新会话起点", () => {
  it("聚合受管连接并进 startConversation，回包到了按会话 id 记下", async () => {
    const env = rpcRuntime();
    const frame = startFrame();
    env.port.postMessage(frame);
    await env.settle();
    const sent = env.sent.at(-1)!;
    assert.equal(sent[1][2][0], "startConversation");
    assert.equal(sent[1][3][0].config.model_provider, "codex_plus_managed");
    assert.equal(sent[1][3][0].config["model_providers.codex_plus_managed"].base_url, "http://127.0.0.1:41234/v1");
    assert.equal(sent[1][3][1], frame[1][3][1], "回调 export 原样保留");
    // subscribe 是第 1 帧，startConversation 是第 2 帧：宿主按 push 顺序给 import 编号。
    const result = { status: "created", conversationId: "thread-1", firstTurn: { status: "accepted" } };
    const incoming = env.receive(["resolve", 2, result]);
    assert.deepEqual(incoming, ["resolve", 2, result], "回包不改");
    const managed = env.notes.find(([kind]) => kind === "managed");
    assert.deepEqual(managed.slice(1, 2), ["thread/start"]);
    assert.equal(managed[2].config.model_provider, "codex_plus_managed");
    assert.deepEqual(managed[3], { thread: { id: "thread-1" } });
    assert.equal(managed[4], "local");
  });

  it("本地服务开启时记下新会话起点的连接代数，后续轮次不再拿页面加载时的基线比", async () => {
    const env = rpcRuntime();
    env.state.managed = null;
    env.state.gateway = true;
    env.state.generation = "g7";
    env.port.postMessage(startFrame());
    await env.settle();
    assert.equal(env.sent.at(-1)![1][3][0].config.model_provider, undefined, "非聚合不改 provider");
    env.receive(["resolve", 2, { status: "created", conversationId: "thread-2", firstTurn: { status: "accepted" } }]);
    const gateway = env.notes.find(([kind]) => kind === "gateway");
    assert.deepEqual([gateway[1], gateway[3], gateway[4], gateway[5]],
      ["thread/start", { thread: { id: "thread-2" } }, "local", "g7"]);
  });

  it("纯 API 自定义供应商覆盖新版侧边聊天的 startConversation", async () => {
    const env = rpcRuntime();
    env.state.managed = null;
    env.state.providerOverride = true;
    env.port.postMessage(startFrame());
    await env.settle();
    const sentStart = env.sent.at(-1)!;
    assert.equal(sentStart[1][2][0], "startConversation");
    assert.equal(sentStart[1][3][0].modelProvider, "custom");
  });

  it("两者都没开时 startConversation 同步放行、不登记回包", async () => {
    const env = rpcRuntime();
    env.state.managed = null;
    const frame = startFrame();
    env.port.postMessage(frame);
    assert.equal(env.sent.at(-1), frame);
    env.receive(["resolve", 2, { status: "created", conversationId: "thread-3" }]);
    assert.equal(env.notes.length, 0);
  });
});

describe("Codex 26.1201 请求不经过页面：会话删除后刷新列表", () => {
  const refresh = singleFunction(sessionShare, "refreshRecentConversationsForHost");

  it("rspack 版改调宿主 facade 的 refreshRecentConversations", async () => {
    const calls: any[] = [];
    const run = new Function("codexRspackRuntime", "codexPlusAppServerClient", "loadOptionalCodexAppModule", "window",
      `${refresh}\nreturn refreshRecentConversationsForHost();`);
    const refreshed = await run(async () => ({ c: {}, m: {} }), async (hostId: string) => {
      calls.push(hostId);
      return { refreshRecentConversations: async (...args: any[]) => { calls.push(["refresh", ...args]); return 3; } };
    }, async () => assert.fail("新版不再找旧的 signals 模块"), {});
    assert.equal(refreshed, true);
    assert.deepEqual(calls, ["local", ["refresh"]]);
  });

  it("旧版仍发 refresh-recent-conversations-for-host", async () => {
    const calls: any[] = [];
    const run = new Function("codexRspackRuntime", "codexPlusAppServerClient", "loadOptionalCodexAppModule", "window",
      `${refresh}\nreturn refreshRecentConversationsForHost();`);
    const signals = { signal: new Function("rpc", "return function signal(e,t){return rpc.sendRequest(e,t)}")({
      sendRequest: async (method: string, params: any) => calls.push([method, params]),
    }) };
    const refreshed = await run(async () => null, async () => assert.fail("旧版不走 facade"), async () => signals, {});
    assert.equal(refreshed, true);
    assert.deepEqual(calls, [["refresh-recent-conversations-for-host", { hostId: "local", sortKey: "updated_at" }]]);
  });

  it("facade 调用失败时返回 false，交给隐藏兜底", async () => {
    const window: any = {};
    const run = new Function("codexRspackRuntime", "codexPlusAppServerClient", "loadOptionalCodexAppModule", "window",
      `${refresh}\nreturn refreshRecentConversationsForHost();`);
    const refreshed = await run(async () => ({}), async () => ({
      refreshRecentConversations: async () => { throw new Error("rpc closed"); },
    }), async () => null, window);
    assert.equal(refreshed, false);
    assert.match(window.__codexRecentConversationRefreshFailures[0], /rpc closed/);
  });
});

describe("Codex 26.1201 请求不经过页面：codex/exchange 停用", () => {
  const warn = singleFunction(extensionRuntime, "codexPlusWarnRetiredExchange");
  const load = (runtime: any) => {
    const failures: any[] = [];
    const scripts = { "user:my-extension": {} };
    const run = new Function("codexRspackRuntime", "codexPlusMarkExtensionFailure", "window",
      `${warn}\nreturn codexPlusWarnRetiredExchange;`)(async () => runtime,
      (key: string, message: string) => failures.push([key, message]),
      { __codexPlusUserScripts: { scripts } });
    return { run, failures, scripts };
  };
  const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

  it("intercept 注册 codex/exchange 时检查", () => {
    const intercept = extensionRuntime.slice(extensionRuntime.indexOf("      intercept(name, handler"),
      extensionRuntime.indexOf("      waterfall(name, value)"));
    assert.match(intercept, /name === "codex\/exchange"\) codexPlusWarnRetiredExchange\(scriptKey\)/);
  });

  it("新版上给第三方拓展记一条错误，指向 codex/request", async () => {
    const { run, failures } = load({ c: {}, m: {} });
    run("user:my-extension");
    await settle();
    assert.equal(failures.length, 1);
    assert.equal(failures[0][0], "user:my-extension");
    assert.match(failures[0][1], /26\.1201.*codex\/request/);
  });

  it("检测结束前已重载时不向新实例报错", async () => {
    const { run, failures, scripts } = load({ c: {}, m: {} });
    run("user:my-extension");
    scripts["user:my-extension"] = {};
    await settle();
    assert.deepEqual(failures, []);
  });

  it("内置拓展和旧版 Codex 不提示", async () => {
    const modern = load({ c: {}, m: {} });
    modern.run("builtin:side-chat-save");
    const legacy = load(null);
    legacy.run("user:my-extension");
    await settle();
    assert.equal(modern.failures.length, 0);
    assert.equal(legacy.failures.length, 0);
  });
});
