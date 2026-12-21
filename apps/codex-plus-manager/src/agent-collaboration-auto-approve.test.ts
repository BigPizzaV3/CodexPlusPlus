import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import { AutoApproveSession } from "./agent-collaboration-auto-approve.ts";
import * as queue from "./agent-collaboration-queue.ts";
import { EN_PLAIN } from "./i18n-en.ts";

const snapshot = (...ids: string[]) => ({
  config: { enabled: true, agents: [], maxRuntimeMinutes: 10 },
  tasks: ids.map((id) => ({ id, status: "awaiting_approval", createdAtMs: 100, prompt: id })),
});

test("基线前不放行，按时间和 ID 逐条领取，跳过非待批和已请求取消的任务", () => {
  const next = snapshot("b", "a", "later", "running", "cancelled");
  next.tasks[2].createdAtMs = 200;
  next.tasks[3].status = "running";
  Object.assign(next.tasks[4], { cancelRequested: true });
  const session = new AutoApproveSession(next.config);
  assert.equal(session.takeNext(next, false), null);
  session.initialize([]);
  assert.equal(session.takeNext(next, false), "a");
  assert.equal(session.takeNext(next, false), "b");
  assert.equal(session.takeNext(next, false), "later");
  assert.equal(session.takeNext(next, false), null);
});

// 运行实际页面逻辑。只模拟 hooks、视图和 IPC，所有请求都由测试决定何时返回。
const page = readFileSync(new URL("./AgentCollaborationPage.tsx", import.meta.url), "utf8");
const source = ts.transpileModule(page, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2022 },
}).outputText;
const label = "自动批准后续任务";
const flush = () => new Promise<void>((resolve) => setImmediate(resolve));

async function mount(isWindowVisible = () => true) {
  const hooks: any[] = [];
  const effects: Array<() => void> = [];
  const controls: Record<string, any> = {};
  const requests: Array<{ action: string; id?: string; resolve: (value: unknown) => void; reject: (error: Error) => void }> = [];
  let cursor = 0;
  let poll!: () => Promise<void>;
  let unmount!: () => void;
  const jsx = (_type: unknown, props: any) => {
    if (props.onToggle || props.id) controls[props.label ?? props.id] = props;
    if (props.children === "多模型讨论") controls.discuss = props;
  };
  const modules: Record<string, unknown> = {
    react: {
      useState(initial: any) {
        const i = cursor++;
        if (!(i in hooks)) hooks[i] = typeof initial === "function" ? initial() : initial;
        return [hooks[i], (v: any) => { hooks[i] = typeof v === "function" ? v(hooks[i]) : v; }];
      },
      useRef: (current: unknown) => hooks[cursor++] ??= { current },
      useCallback: (fn: unknown) => hooks[cursor++] ??= fn,
      useEffect(fn: () => void | (() => void), deps: unknown[]) {
        const i = cursor++;
        if (hooks[i] && deps.every((v, j) => Object.is(v, hooks[i][j]))) return;
        hooks[i] = deps;
        effects.push(() => { const cleanup = fn(); if (cleanup) unmount = cleanup; });
      },
    },
    "react/jsx-runtime": { jsx, jsxs: jsx },
    "./i18n": { t: String, tf: String, getLanguage: () => "zh", intlLocale: () => "zh-CN" },
    "./lib/utils": { errorText: String },
    "./gateway-store": { useGatewayPayload: () => null },
    "./gateway-model": { groupsForAgent: () => [], groupDisplayName: () => null },
    "./agent-collaboration-auto-approve": { AutoApproveSession },
    "./agent-collaboration-queue": queue,
    "./use-polling": { usePolling: (fn: typeof poll) => { poll = fn; } },
    "./window-visibility": { isWindowVisible },
    "@tauri-apps/api/core": {
      invoke: (_command: string, { action, payload }: any) => new Promise((resolve, reject) => {
        requests.push({ action, id: payload.id, resolve, reject });
      }),
    },
  };
  const exports: Record<string, any> = {};
  vm.runInNewContext(source, { exports, require: (id: string) => modules[id] ?? {} });
  function render() {
    cursor = 0;
    exports.AgentCollaborationPage();
    for (const run of effects.splice(0)) run();
  }
  function request(action: string) {
    const req = requests.shift();
    assert.ok(req, `缺少请求 ${action}`);
    assert.equal(req.action, action);
    return req;
  }
  async function respond(next: ReturnType<typeof snapshot>) {
    request("snapshot").resolve(next);
    await flush();
    render();
  }
  function toggle() {
    assert.equal(controls[label].disabled, false);
    void controls[label].onToggle();
    render();
  }
  render();
  await respond(snapshot("visible"));
  assert.equal(controls[label].on, false);
  return { controls, requests, render, request, respond, toggle, poll: () => void poll(), unmount };
}

test("点击前轮询未返回，基线排除漏看的旧任务，同毫秒内基线后的新 ID 才可批准", async () => {
  const h = await mount();
  h.poll();
  const stale = h.request("snapshot");
  h.toggle();
  await h.respond(snapshot("visible", "missed"));
  stale.resolve(snapshot("visible"));
  await flush();
  h.render();
  assert.equal(h.requests.length, 0);
  h.poll();
  await h.respond(snapshot("visible", "missed", "new"));
  assert.equal(h.request("approve").id, "new");
});

test("窗口隐藏后，在途轮询和批准回包不会触发下一次自动批准", async () => {
  let visible = true;
  const h = await mount(() => visible);
  h.toggle();
  await h.respond(snapshot());
  h.poll();
  visible = false;
  await h.respond(snapshot("a", "b"));
  assert.equal(h.requests.length, 0);

  // 重新可见时 usePolling 立即刷新，按新快照处理，隐藏期间不能把任务记为已尝试。
  visible = true;
  h.poll();
  await h.respond(snapshot("a", "b"));
  const first = h.request("approve");
  assert.equal(first.id, "a");
  h.render();
  visible = false;
  first.resolve(snapshot("b"));
  await flush();
  h.render();
  assert.equal(h.requests.length, 0);
  visible = true;
  h.poll();
  await h.respond(snapshot("b"));
  assert.equal(h.request("approve").id, "b");
});

test("关闭再开启后丢弃上轮迟到的轮询，失败的审批下一次轮询不重试", async () => {
  const h = await mount();
  h.toggle();
  await h.respond(snapshot());
  h.poll();
  const previous = h.request("snapshot");
  h.toggle();
  h.toggle();
  await h.respond(snapshot("backlog"));
  previous.resolve(snapshot("stale"));
  await flush();
  h.render();
  assert.equal(h.requests.length, 0);
  h.poll();
  await h.respond(snapshot("backlog", "failed"));
  const approval = h.request("approve");
  assert.equal(approval.id, "failed");
  h.render();
  approval.reject(new Error("批准失败"));
  await flush();
  h.render();
  h.poll();
  await h.respond(snapshot("backlog", "failed"));
  assert.equal(h.requests.length, 0);
});

test("取消开启、基线失败或离页时，异步返回不会恢复开关", async () => {
  const h = await mount();
  h.toggle();
  h.toggle();
  await h.respond(snapshot());
  assert.equal(h.controls[label].on, false);
  h.toggle();
  h.request("snapshot").reject(new Error("读取失败"));
  await flush();
  h.render();
  assert.equal(h.controls[label].on, false);
  h.toggle();
  h.unmount();
  h.request("snapshot").resolve(snapshot("new"));
  await flush();
  assert.equal(h.requests.length, 0);
});

test("审批中能关闭，旧响应不连带批准下一条，重开重新排除期间积压的任务", async () => {
  const h = await mount();
  h.toggle();
  await h.respond(snapshot());
  h.poll();
  await h.respond(snapshot("a", "b"));
  const approval = h.request("approve");
  assert.equal(approval.id, "a");
  h.render();
  h.toggle();
  approval.resolve(snapshot("b"));
  await flush();
  h.render();
  assert.equal(h.controls[label].on, false);
  h.toggle();
  await h.respond(snapshot("b", "c"));
  h.poll();
  await h.respond(snapshot("b", "c", "d"));
  assert.equal(h.request("approve").id, "d");
});

test("未保存的停用立即生效，保存失败和后续轮询都不重启自动批准", async () => {
  const h = await mount();
  h.toggle();
  await h.respond(snapshot());
  h.controls["启用外部子 Agent"].onToggle();
  h.render();
  assert.equal(h.controls[label].on, false);
  h.request("save_config").reject(new Error("未保存"));
  await flush();
  h.poll();
  await h.respond(snapshot("new"));
  assert.equal(h.controls[label].disabled, true);
  assert.equal(h.requests.length, 0);
});

test("基线读取期间编辑无效配置、外部配置变化或切走委派页都会关闭开关", async () => {
  for (const reason of ["dirty", "external", "discussion"]) {
    const h = await mount();
    h.toggle();
    if (reason === "dirty") h.controls["agent-collaboration-runtime"].onChange({ target: { value: "" } });
    await h.respond(snapshot());
    if (reason === "discussion") h.controls.discuss.onClick();
    const next = snapshot("new");
    if (reason === "external") next.config.maxRuntimeMinutes++;
    h.poll();
    await h.respond(next);
    assert.equal(h.controls[label].on, false, reason);
    assert.equal(h.requests.length, 0, reason);
  }
});

test("自动批准相关中英文文案齐全", () => {
  for (const [, key] of page.matchAll(/\bt\("([^"]*(?:自动批准|仅本页有效|正在读取任务|跳过逐条检查)[^"]*)"\)/g)) {
    assert.ok(EN_PLAIN[key], `缺少英文文案：${key}`);
  }
});

test("指名 CLI 模型的单次问答只能手动确认，普通任务仍可自动批准", () => {
  const state = snapshot("a", "b");
  const session = new AutoApproveSession(state.config);
  session.initialize([]);
  const tasks = [{ ...state.tasks[0], cliModel: "provider/model" }, state.tasks[1]];
  assert.equal(session.takeNext({ ...state, tasks }, false), "b");
  assert.equal(session.takeNext({ ...state, tasks }, false), null);
});
