import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import postcss from "postcss";
import ts from "typescript";
import * as model from "./gateway-model.ts";
import * as safety from "./gateway-agent-safety.ts";
import * as providers from "./codex-unified-providers.ts";
import { EN_PLAIN } from "./i18n-en.ts";

const read = (name: string) => readFileSync(new URL(name, import.meta.url), "utf8");
const source = ts.transpileModule(`${read("./GatewayAgents.tsx")}\nexport { AgentRow, AgentDetail, ModelPicker, VsCodeClaudeLauncher };`, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2022 },
}).outputText;

type Element = { type: string | Function; props: Record<string, any> };
const jsx = (type: Element["type"], props: Element["props"]) => ({ type, props });
function elements(tree: any): Element[] {
  if (Array.isArray(tree)) return tree.flatMap(elements);
  return tree?.props ? [tree, ...elements(tree.props.children)] : [];
}
function one(tree: any, type: Element["type"]) {
  const found = elements(tree).filter((element) => element.type === type);
  assert.equal(found.length, 1, String(typeof type === "function" ? type.name : type));
  return found[0].props;
}

// 实际执行行、下拉和详情，只替换宿主命令、叶子组件和 React 的状态存储。
function mount(agent: string, codexRun?: object, status = {}, payload = {}, confirmLaunch = false) {
  const calls: any[][] = [];
  const state: any[] = [];
  let cursor = 0;
  let mounted = false;
  const modules: Record<string, unknown> = {
    "react/jsx-runtime": { jsx, jsxs: jsx, Fragment: "Fragment" },
    react: {
      useContext: () => ({ openImageSettings: () => calls.push(["openImageSettings"]) }),
      useState(initial: any) {
        const index = cursor++;
        if (!(index in state)) state[index] = typeof initial === "function" ? initial() : initial;
        return [state[index], (value: any) => { state[index] = typeof value === "function" ? value(state[index]) : value; }];
      },
      useEffect: (fn: () => void) => { if (!mounted) fn(); },
      useRef: (current: unknown) => ({ current }),
    },
    "./gateway-model": model, "./gateway-agent-safety": safety, "./codex-unified-providers": providers,
    "./i18n": { t: (value: string) => value, tf: (value: string, args: string[]) => value.replace("{0}", args[0]) },
    "./app-dialog": { appConfirm: async (message: string) => { calls.push(["confirm", message]); return confirmLaunch; } },
    "@tauri-apps/api/core": { invoke: async (command: string, args?: unknown) => {
      calls.push([command, args]);
      if (command === "launch_vscode_claude") return "requested";
      return command === "claude_local_status" ? { status: "ok", supported: true, ...status } : { status: "failed", message: "启动失败" };
    } },
  };
  const components: Record<string, any> = {};
  const leaves = new Proxy({}, { get: (_, name) => name });
  new Function("exports", "require", source)(components, (id: string) => modules[id] ?? leaves);
  function render() {
    cursor = 0;
    const tree = components.AgentRow({
      agent: { agent, name: agent, enabled: true, defaultModel: "", configPath: `/test/${agent}` },
      payload: { gateway: { bindings: {} }, pool: [], groups: [], ...payload }, busy: null, expanded: true, codexRun,
      onToggleExpand: () => calls.push(["expand"]),
      run: (_: string, command: string, args: unknown) => calls.push([command, args]),
      notify: (...args: any[]) => calls.push(args),
    });
    mounted = true;
    return tree;
  }
  const row = render();
  const controls = () => elements(render()).find(({ props }) => props.className === "cx-row-controls")!.props.children;
  const runButtons = () => elements(controls()).filter(({ props }) => props.className?.split(" ").includes("gw-agent-run"));
  function runButton() {
    const [button] = runButtons();
    assert.equal(runButtons().length, 1);
    const order = elements(controls()).map(({ type, props }) => props.className?.includes("gw-agent-run") ? "run" : type);
    assert.deepEqual(order.filter((item) => [components.ModelPicker, "run", "Switch"].includes(item)), [components.ModelPicker, "run", "Switch"]);
    return button.props;
  }
  function renderLauncher(props: any) {
    cursor = 100;
    return components.VsCodeClaudeLauncher(props);
  }
  return { row, render, components, calls, runButtons, runButton, renderLauncher };
}

test("已接入行显示状态，点击主体展开，点击开关先预览，确认时携带本行 token", () => {
  const { row, render, calls } = mount("codex");
  const items = elements(row);
  assert.ok(items.find(({ props }) => props.className === "gw-agent-badge")?.props.children);
  items.find(({ props }) => props.className?.split(" ").includes("gw-agent-row"))!.props.onClick({
    currentTarget: { contains: () => true }, target: { closest: () => null },
  });
  const toggle = one(row, "Switch");
  assert.equal(toggle.label, "codex 接入 Codex++");
  toggle.onToggle();
  assert.deepEqual(calls, [["expand"]]);
  one(render(), "AgentDisconnectDialog").onApply("preview");
  assert.deepEqual(calls[1], ["disable_gateway_binding", { agent: "codex", previewToken: "preview" }]);
});

test("默认模型标签在选择按钮内，唯一的还原入口先打开预览", () => {
  const { row, components, render, calls } = mount("claude");
  const picker = components.ModelPicker({ ...one(row, components.ModelPicker), open: true });
  const trigger = one(picker, "button");
  assert.equal(trigger["aria-haspopup"], "listbox");
  assert.ok(elements(trigger.children).some(({ props }) => props.children === "默认模型"));
  const action = one(one(picker, components.ModelList).head, "button");
  assert.ok(action.children.includes("用默认（不经 Codex++）"));
  action.onClick();
  assert.equal(one(render(), "AgentDisconnectDialog").agent.agent, "claude");
  assert.deepEqual(calls, []);
});

test("仅 VS Code Chat 提供独立扩展选择器，模型来源使用各 Agent 自己的绑定和路由组", () => {
  for (const agent of ["vscode", "vscode-insiders", "vscodium", "grok"]) {
    const agents = ["claude", "codex"].map((id) => ({ agent: id, name: id, enabled: true }));
    const groups = [{ id: "shared", members: [] }];
    const agentGroups = [{ agent, groups: [{ id: "chat", members: [] }] }, { agent: "claude", groups: [{ id: "cc", members: [] }] }];
    const { row, components, calls } = mount(agent, undefined, {}, { agents, groups, agentGroups });
    const detail = components.AgentDetail(one(row, components.AgentDetail));
    const pickers = elements(detail).filter(({ type }) => type === components.AgentModelPicker);
    if (agent === "vscodium" || agent === "grok") {
      assert.equal(pickers.length, 0);
      continue;
    }
    assert.deepEqual(pickers.map(({ props }) => props.agentId), ["claude", "codex"]);
    const rendered = pickers.map(({ props }) => one(components.AgentModelPicker(props), components.ModelPicker));
    assert.deepEqual(rendered.map((props) => props.agent.agent), ["claude", "codex"]);
    assert.deepEqual(rendered.map((props) => props.payload.groups), [[{ id: "cc", members: [] }], groups]);
    assert.deepEqual(calls, []);
  }
});

test("详情定位当前 Agent 的配置，断开操作走同一预览", () => {
  const { row, components, render, calls } = mount("grok");
  const detail = components.AgentDetail(one(row, components.AgentDetail));
  const label = "在文件管理器中显示配置文件";
  assert.equal(EN_PLAIN[label], "Show configuration file in file manager");
  assert.ok(elements(detail).some(({ props }) => props.title === "/test/grok"));
  elements(detail).find(({ props }) => props["aria-label"] === label)!.props.onClick();
  const actions = elements(detail).filter(({ props }) => props.children === "断开并还原");
  assert.equal(actions.length, 1);
  actions[0].props.onClick();
  assert.equal(one(render(), "AgentDisconnectDialog").agent.agent, "grok");
  assert.deepEqual(calls, [["reveal_gateway_agent_config", { agent: "grok" }]]);
  assert.equal(elements(one(detail, "details").children)[0].type, "summary");
});

test("Codex 仅主窗口提供启停，忙碌或无法启动时说明原因，运行中仍可停止", () => {
  assert.equal(mount("codex").runButtons().length, 0);
  const actions: string[] = [];
  const run = { running: false, busy: false, onStart: () => actions.push("start"), onStop: () => actions.push("stop") };
  for (const running of [false, true]) {
    const button = mount("codex", { ...run, running, unavailableReason: running ? "未找到" : null }).runButton();
    assert.equal(button["aria-label"], running ? "停止 Codex" : "启动 Codex");
    assert.equal(button.disabled, false);
    button.onClick({ stopPropagation() {} });
  }
  assert.deepEqual(actions, ["start", "stop"]);
  for (const busy of [false, true]) {
    const disabled = mount("codex", { ...run, busy, unavailableReason: "未找到" }).runButton();
    assert.equal(disabled.disabled, true);
    assert.equal(disabled.title, busy ? "处理中…" : "未找到");
  }
});

test("只有 Claude Desktop 探测本地状态，启动失败通知页面，残留进程可停止", async () => {
  for (const id of ["claude", "grok"]) {
    const agent = mount(id, { running: true });
    await setImmediate();
    assert.deepEqual(agent.calls, []);
    assert.equal(agent.runButtons().length, 0);
  }
  for (const localProcess of [false, true]) {
    const agent = mount("claude-desktop", undefined, { localProcess });
    await setImmediate();
    const button = agent.runButton();
    assert.equal(button["aria-label"], localProcess ? "停止本地服务" : "启动 Claude");
    assert.equal(button["data-running"], localProcess);
    button.onClick({ stopPropagation() {} });
    await setImmediate();
    assert.deepEqual(agent.calls, [
      ["claude_local_status", undefined], ["claude_local_action", { action: localProcess ? "stop" : "launch" }],
      ["Claude 本地模式", "启动失败", "failed"], ["claude_local_status", undefined],
    ]);
  }
});

test("详情保留原生折叠，窄窗允许换行，路径可收缩而标签保持宽度", () => {
  assert.match(read("./GatewayProviders.tsx"), /<details className="gw-detail-advanced gw-pool-more">\s*<summary>/);
  const css = postcss.parse(read("./cx-pages-gateway.css"));
  function value(selector: string, prop: string, media?: string) {
    let result: string | undefined;
    css.walkRules((rule) => {
      if (!rule.selectors.includes(`:root .shell ${selector}`)) return;
      if ((rule.parent?.type === "atrule" ? rule.parent.params : undefined) !== media) return;
      rule.walkDecls(prop, (decl) => { result = decl.value; });
    });
    return result;
  }
  assert.equal(value(".gw-detail-advanced > summary svg", "right"), "100%");
  assert.equal(value(".gw-agent .gw-detail-row.gw-detail-foot", "grid-template-columns"), "minmax(0, 1fr) auto");
  assert.equal(value(".gw-agent > .gw-agent-row.cx-row", "flex-wrap"), "wrap");
  assert.equal(value(".gw-agent-row .cx-row-controls", "display", "(max-width: 760px)"), "contents");
  assert.equal(value(".gw-agent-row .gw-picker-button > .gw-picker-label", "flex"), "none");
});


test("仅 Codex 详情提供直达生图设置的按钮，不会顺带切换模型", () => {
  for (const agent of ["codex", "grok"]) {
    const { row, components, calls } = mount(agent);
    const detail = components.AgentDetail(one(row, components.AgentDetail));
    const open = elements(detail).find(({ props }) => props.children === "打开生图设置");
    assert.equal(Boolean(open), agent === "codex");
    open?.props.onClick();
    assert.deepEqual(calls, agent === "codex" ? [["openImageSettings"]] : []);
  }
});

test("内置 Claude 只在确认后携带本行 Agent 和所选模型，取消、断开及过期选择不会发送", async () => {
  for (const confirmed of [false, true]) {
    const { row, components, calls, renderLauncher } = mount("vscode-insiders", undefined, {}, {}, confirmed);
    const detail = components.AgentDetail(one(row, components.AgentDetail));
    const props = one(detail, components.VsCodeClaudeLauncher);
    const agent = { ...props.agent, defaultModel: "a", models: ["a", "b"] };
    const render = () => renderLauncher({ ...props, agent });
    assert.equal(renderLauncher({ ...props, agent: { ...agent, enabled: false } }), null);
    assert.equal(renderLauncher({ ...props, agent: { ...agent, agent: "claude" } }), null);
    assert.equal(one(render(), "AppSelect").value, "a");
    one(render(), "AppSelect").onChange("b");
    assert.equal(one(render(), "AppSelect").value, "b");
    one(render(), "button").onClick();
    await setImmediate();
    assert.equal(calls[0][0], "confirm");
    assert.match(calls[0][1], /用 b .*本机网关令牌/);
    if (confirmed) {
      assert.deepEqual(calls[1], ["launch_vscode_claude", { agent: "vscode-insiders", model: "b" }]);
      assert.equal(calls[2][2], "info");
    } else {
      assert.equal(calls.length, 1);
    }
    agent.models = ["a"];
    assert.equal(one(render(), "AppSelect").value, "a");
    agent.models = [];
    assert.equal(one(render(), "button").disabled, true);
  }
});

test("内置 Claude 模型组展示本 Agent 的组名，提交仍使用原始 ID", async () => {
  const { row, components, calls, renderLauncher } = mount("vscode", undefined, {}, {
    groups: [{ id: "chat", name: "日常编码", members: [{ model: "a" }] }],
  }, true);
  const detail = components.AgentDetail(one(row, components.AgentDetail));
  const props = one(detail, components.VsCodeClaudeLauncher);
  const agent = { ...props.agent, defaultModel: "group/chat", models: ["group/chat", "custom/name"] };
  const launcher = renderLauncher({ ...props, agent });
  assert.deepEqual(one(launcher, "AppSelect").options, [
    { value: "group/chat", label: "日常编码" },
    { value: "custom/name", label: "custom/name" },
  ]);
  one(launcher, "button").onClick();
  await setImmediate();
  assert.match(calls[0][1], /日常编码/);
  assert.deepEqual(calls[1], ["launch_vscode_claude", { agent: "vscode", model: "group/chat" }]);
});
