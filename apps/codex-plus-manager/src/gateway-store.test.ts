/** 网关共享数据：一个轮询、按最短间隔、窗口不可见时暂停、读取去重、保存后丢旧答复、读失败记错误。 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";

const source = ts.transpileModule(readFileSync(new URL("./gateway-store.ts", import.meta.url), "utf8"), {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
}).outputText;

type Pending = { resolve: (value: unknown) => void; reject: (error: unknown) => void };

function payload(port: number) {
  return { status: "ok", message: "", gateway: { bindings: {} }, pool: [], agents: [], port };
}

function harness() {
  let now = 1_000;
  let nextTimer = 0;
  const timers = new Map<number, { at: number; run: () => void }>();
  const pending: Pending[] = [];
  const scans: boolean[] = [];
  const visibility = new Set<() => void>();
  const document = {
    visibilityState: "visible",
    addEventListener: (_name: string, listener: () => void) => visibility.add(listener),
    removeEventListener: (_name: string, listener: () => void) => visibility.delete(listener),
  };
  const exports: Record<string, any> = {};
  vm.runInNewContext(source, {
    exports,
    document,
    Date: { now: () => now },
    setTimeout: (run: () => void, delay: number) => {
      const id = ++nextTimer;
      timers.set(id, { at: now + delay, run });
      return id;
    },
    clearTimeout: (id: number | undefined) => {
      if (id !== undefined) timers.delete(id);
    },
    require: (name: string) => {
      if (name === "@tauri-apps/api/core") return {
        invoke: (command: string, options?: { rescanAgents?: boolean }) => {
          scans.push(options?.rescanAgents === true);
          assert.equal(command, "load_gateway");
          return new Promise((resolve, reject) => pending.push({ resolve, reject }));
        },
      };
      if (name === "./gateway-model") return { rememberAgentNames: () => {} };
      if (name === "./provider-balances") return { syncProviderBalancePool: () => {} };
      if (name === "./window-visibility") return {
        isWindowVisible: () => document.visibilityState === "visible",
        subscribeWindowVisibility: (listener: (visible: boolean) => void) => {
          const wrapped = () => listener(document.visibilityState === "visible");
          visibility.add(wrapped);
          return () => visibility.delete(wrapped);
        },
      };
      if (name === "react") return {
        createContext: () => ({}),
        useEffect: () => {},
        useSyncExternalStore: () => null,
        useCallback: (callback: unknown) => callback,
        // 每次调用都是一次新的挂载：只跑初始化函数，setter 什么都不做（组件里的 state 不在这里测）。
        useState: (initial: () => unknown) => [initial(), () => {}],
      };
      assert.fail(name);
    },
  });
  const flush = async () => {
    for (let index = 0; index < 10; index += 1) await Promise.resolve();
  };
  return {
    store: exports,
    scans,
    pending,
    timers,
    document,
    flush,
    /** 时间往前走，跑到点的计时器。 */
    advance: async (ms: number) => {
      now += ms;
      for (const [id, timer] of [...timers]) {
        if (timer.at <= now) {
          timers.delete(id);
          timer.run();
        }
      }
      await flush();
    },
    setVisible: async (visible: boolean) => {
      document.visibilityState = visible ? "visible" : "hidden";
      for (const listener of visibility) listener();
      await flush();
    },
  };
}

test("多个组件订阅只有一个计时器，按最短间隔读；同时要读的共用一个请求", async () => {
  const { store, pending, timers, advance, flush } = harness();
  const stopSidebar = store.watchGateway(10_000);
  const stopHub = store.watchGateway(3_000);
  assert.equal(pending.length, 1, "首次读取只发一次");
  pending.shift()!.resolve(payload(1));
  await flush();
  assert.equal(store.getGatewayState().payload.port, 1);
  assert.equal(timers.size, 1, "只有一个计时器");
  await advance(3_000);
  assert.equal(pending.length, 1, "按最短的 3 秒读");
  pending.shift()!.resolve(payload(1));
  await flush();
  stopHub();
  assert.equal(timers.size, 1);
  await advance(3_000);
  assert.equal(pending.length, 0, "总览走了，回到 10 秒");
  await advance(7_000);
  assert.equal(pending.length, 1);
  pending.shift()!.resolve(payload(1));
  await flush();
  stopSidebar();
  assert.equal(timers.size, 0, "没人用就不再读");
});

test("数据没变不通知；轮询不加版本号", async () => {
  const { store, pending, flush, advance } = harness();
  let notified = 0;
  store.subscribeGatewayState(() => { notified += 1; });
  store.watchGateway(1_000);
  pending.shift()!.resolve(payload(1));
  await flush();
  const first = store.getGatewayState();
  assert.equal(notified, 1);
  await advance(1_000);
  pending.shift()!.resolve(payload(1));
  await flush();
  assert.equal(notified, 1, "一样的数据不重渲染");
  assert.equal(store.getGatewayState(), first);
});

test("读取期间保存过：旧答复丢掉，不盖回刚保存的状态", async () => {
  const { store, pending, flush } = harness();
  store.watchGateway(1_000);
  store.publishGatewayPayload(payload(2));
  pending.shift()!.resolve(payload(1));
  await flush();
  assert.equal(store.getGatewayState().payload.port, 2);
  // 保存之后再要读：不能共用保存前发出的那一个。
  const again = store.refreshGateway();
  assert.equal(pending.length, 1);
  pending.shift()!.resolve(payload(3));
  assert.equal((await again).port, 3);
  assert.equal(store.getGatewayState().payload.port, 3);
});

test("窗口不可见时不读，重新可见时补一轮", async () => {
  const { store, pending, timers, flush, advance, setVisible } = harness();
  store.watchGateway(1_000);
  pending.shift()!.resolve(payload(1));
  await flush();
  await setVisible(false);
  assert.equal(timers.size, 0);
  await advance(5_000);
  assert.equal(pending.length, 0);
  await setVisible(true);
  assert.equal(pending.length, 1, "回到前台立刻读");
});

test("读取失败：保留上一份数据，记下错误；成功后清掉", async () => {
  const { store, pending, flush } = harness();
  store.watchGateway(1_000);
  pending.shift()!.reject(new Error("boom"));
  await flush();
  assert.equal(store.getGatewayState().payload, null);
  assert.match(store.getGatewayState().error, /boom/);
  const retry = store.refreshGateway();
  pending.shift()!.resolve({ status: "failed", message: "读取网关状态失败：坏了" });
  await retry;
  assert.equal(store.getGatewayState().error, "读取网关状态失败：坏了");
  const ok = store.refreshGateway();
  pending.shift()!.resolve(payload(1));
  await ok;
  assert.deepEqual(store.getGatewayState().error, null);
  assert.equal(store.getGatewayState().payload.port, 1);
});

test("切换页签重新挂载后，搜索词、展开状态还在；跳转指定的行优先", () => {
  const { store } = harness();
  const [query, setQuery] = store.useGatewayViewState("routing.query", "");
  assert.equal(query, "");
  setQuery("gpt");
  assert.equal(store.useGatewayViewState("routing.query", "")[0], "gpt", "重新挂载后还是上次的搜索词");
  assert.equal(store.useGatewayViewState(null, "x")[0], "x", "不记的（弹窗里）每次从初始值开始");
  store.useGatewayViewState("providers.expanded", null)[1]("relay-a");
  store.gatewayJump.provider = "relay-b";
  const jumped = store.takeGatewayJump("provider");
  assert.equal(store.gatewayJump.provider, null, "读一次就清掉");
  assert.equal(store.useGatewayViewState("providers.expanded", null, jumped)[0], "relay-b");
  assert.equal(store.useGatewayViewState("providers.expanded", null)[0], "relay-b", "跳转结果也记下");
});

test("手动检测绕过旧的 Agent 缓存和在途轮询，迟到的旧结果不能覆盖新安装项", async () => {
  const { store, scans, pending } = harness();
  const previous = store.refreshGateway();
  const detected = store.refreshGateway(true);
  assert.equal(store.refreshGateway(), detected);
  assert.deepEqual(scans, [false, true]);
  pending[1].resolve({ ...payload(2), agents: [{ agent: "dsh", name: "DeepSeek Harness" }] });
  await detected;
  pending[0].resolve(payload(1));
  await previous;
  assert.equal(store.getGatewayState().payload.agents[0].agent, "dsh");
});
