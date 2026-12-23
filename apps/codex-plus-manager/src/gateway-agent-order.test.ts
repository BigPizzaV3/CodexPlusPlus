import assert from "node:assert/strict";
import test, { type TestContext } from "node:test";
import { action, find, gatewayData, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";

function setup(t: TestContext) {
  const saved = new Map<string, string>();
  const localStorage = {
    getItem: (key: string) => saved.get(key) ?? null,
    setItem: (key: string, value: string) => { saved.set(key, value); },
  };
  const original = Object.getOwnPropertyDescriptor(globalThis, "window");
  Object.defineProperty(globalThis, "window", { configurable: true, value: Object.assign(new EventTarget(), { localStorage }) });
  t.after(() => {
    if (original) Object.defineProperty(globalThis, "window", original);
    else Reflect.deleteProperty(globalThis, "window");
  });
  const payload = gatewayData();
  payload.agents = ["codex", "claude", "grok", "opencode"].map((agent) => ({
    agent, name: agent, enabled: agent !== "grok", models: [], baseUrl: "", defaultModel: "",
  }));
  payload.agentGroups = payload.agents.map(({ agent, name, enabled }) => ({
    agent, name, connected: enabled, groups: [], customized: false, unavailable: {},
  }));
  const ui = gatewayUI();
  ui.publishGatewayPayload(payload);
  const notifications: unknown[][] = [];
  const page = ui.mount(ui.GatewayPage, { tab: "agents", notify: (...args: unknown[]) => notifications.push(args) });
  const agents = () => ui.mount(find(page(), p => p.onManage && p.payload))();
  const sortable = () => find(agents(), p => p.renderRow && p.onReorder);
  return { ui, payload, sortable, agents, notifications, saved, localStorage };
}

test("拖动已接入行通知所有订阅方，展开状态、绑定顺序和轮询去重保持不变", t => {
  const { ui, payload, sortable, saved } = setup(t);
  const updates: string[][] = [];
  t.after(ui.subscribeGatewayState(() => updates.push(ui.connectedAgents(ui.getGatewayState().payload))));
  const list = ui.mount(sortable())();
  const item = ui.mount(find(list, p => p.id === "opencode" && p.render))();
  const row = ui.mount(find(item, p => p.agent?.agent === "opencode"))();
  find(row, p => p.className === "cx-row-grip");
  const click = find(row, p => p.className === "gw-agent-row cx-row").props.onClick;
  click({ currentTarget: { contains: () => true }, target: { closest: (selector: string) => selector.includes(".cx-row-grip") } });
  assert.equal(sortable().props.renderRow(payload.agents[3]).props.expanded, false);
  click({ currentTarget: { contains: () => true }, target: { closest: () => null } });
  find(list, p => p.onDragEnd).props.onDragEnd({ active: { id: "opencode" }, over: { id: "codex" } });
  const next = ["opencode", "codex", "claude"];
  assert.deepEqual(updates, [next]);
  assert.notEqual(ui.getGatewayState().payload, payload);
  assert.deepEqual(payload.agents.map(a => a.agent), ["codex", "claude", "grok", "opencode"]);
  assert.deepEqual(sortable().props.items.map(sortable().props.getId), next);
  assert.equal(sortable().props.renderRow(payload.agents[3]).props.expanded, true);
  ui.publishGatewayPayload(structuredClone(payload));
  assert.deepEqual(updates, [next]);
  assert.equal(saved.size, 1);
  const reopened = gatewayUI();
  assert.deepEqual(reopened.connectedAgents(payload), next);
  assert.deepEqual(reopened.glanceAgents(payload.agents).map((a: { agent: string }) => a.agent), [...next, "grok"]);
  const [key] = saved.keys();
  saved.clear();
  window.dispatchEvent(Object.assign(new Event("storage"), { key }));
  assert.deepEqual(updates[1], ["codex", "claude", "opencode"]);
});

test("模型组及动态路由跟随已接入顺序，新接入的排在后面，暂时断开再接入仍保留原位", t => {
  const { ui, payload, sortable, agents } = setup(t);
  sortable().props.onReorder(["claude", "opencode", "codex"]);
  const page = ui.mount(ui.GatewayPage, { tab: "routing" });
  const settings = ui.mount(ui.mount(find(page(), p => p.view === "settings"))())();
  const select = find(ui.mount(find(settings, p => p.views && p.current))(), p => p.options);
  assert.deepEqual(select.props.options.map((option: { value: string }) => option.value), ["claude", "opencode", "codex", "grok"]);
  action(page(), "动态路由").onClick();
  const dynamic = ui.mount(find(page(), p => p.view === "dynamic"))();
  assert.deepEqual(find(dynamic, p => p.agents).props.agents.map((a: { id: string }) => a.id), ["claude", "opencode", "codex", "grok"]);
  const single = { ...payload, agents: payload.agents.map(a => ({ ...a, enabled: a.agent === "opencode" })) };
  ui.publishGatewayPayload(single);
  assert.ok(!nodes(agents()).some(n => n.props.onReorder));
  const all = { ...payload, agents: payload.agents.map(a => ({ ...a, enabled: true })) };
  ui.publishGatewayPayload(all);
  assert.deepEqual(ui.connectedAgents(all), ["claude", "opencode", "codex", "grok"]);
});

test("本地排序保存失败时保持上次顺序并提示", t => {
  const { ui, payload, sortable, notifications, localStorage } = setup(t);
  localStorage.setItem = () => { throw new DOMException("quota", "QuotaExceededError"); };
  sortable().props.onReorder(["claude", "codex", "opencode"]);
  assert.deepEqual(ui.connectedAgents(payload), ["codex", "claude", "opencode"]);
  assert.deepEqual(notifications, [["保存失败", "QuotaExceededError: quota", "failed"]]);
});
