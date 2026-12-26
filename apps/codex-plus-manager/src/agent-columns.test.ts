import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import * as columns from "./agent-columns.ts";
import { errorText, homePath } from "./lib/utils.ts";
import { maskAccountName } from "./gateway-model.ts";
import * as mcp from "./agent-mcp-model.ts";
import * as image from "./image-mcp-model.ts";
import * as deepseek from "./deepseek-tools-model.ts";
import { matchesManagementQuery } from "./management-model.ts";
import { skillAgentLabel, skillBatchRegistry } from "./skill-agent-batch.ts";

const { AGENT_COLUMN_KEY, defaultColumns, orderAgentColumns, readAgentColumns } = columns;
const catalog = [
  { id: "codex", name: "Codex", skills: "skills/codex", mcp: "codex.toml", installed: true },
  { id: "claude", name: "Claude Code", skills: "skills/claude", mcp: "claude.json", installed: true },
  { id: "opencode", name: "OpenCode", skills: "skills/opencode", mcp: "opencode.json", installed: true },
  { id: "test", name: "Test Agent" },
];
const tick = () => new Promise<void>(resolve => setImmediate(resolve));
const code = ["AgentColumnSettings", "ManagementPages", "AgentColumnDialog"].map(name => {
  const source = readFileSync(new URL(`./${name}.tsx`, import.meta.url), "utf8");
  return ts.transpileModule(source + (name === "ManagementPages" ? "\nexport { McpEditor, McpImport };" : ""), {
    compilerOptions: { jsx: ts.JsxEmit.React, jsxFactory: "jsx", jsxFragmentFactory: "fragment", module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText;
});

// 每个夹具单独挂载一个组件，第一次渲染后运行加载效果；所有写入只进内存。
function fixture(storage = new Map<string, string>(), scrollBar?: object, mockInvoke?: (command: string, args: any) => unknown) {
  const slots: any[] = [];
  let cursor = 0;
  const effects: (() => void)[] = [];
  const writes: string[] = [];
  const nodes: { type: string; props: any; children: any[] }[] = [];
  const components: Record<string, any> = {};
  const icons = new Proxy({}, { get: (_, name) => name });
  const imports: Record<string, any> = {
    react: {
      useState: (initial: any) => {
        const i = cursor++;
        if (!(i in slots)) slots[i] = typeof initial === "function" ? initial() : initial;
        return [slots[i], (next: any) => { slots[i] = typeof next === "function" ? next(slots[i]) : next; }];
      },
      useMemo: (compute: () => unknown, deps: any[]) => {
        const i = cursor++;
        if (!slots[i] || deps.some((dep, k) => !Object.is(dep, slots[i].deps[k]))) slots[i] = { deps, value: compute() };
        return slots[i].value;
      },
      useRef: (current: unknown) => slots[cursor++] ??= { current },
      useLayoutEffect: (effect: () => void) => effects.push(effect),
      useEffect: (effect: () => void, deps: any[]) => {
        const previous = slots[cursor];
        if (!previous || deps.some((dep, i) => !Object.is(dep, previous[i]))) effects.push(effect);
        slots[cursor++] = deps;
      },
      lazy: () => "Dialog",
    },
    "./gateway-model": { maskAccountName }, "./lib/utils": { errorText, homePath },
    "./agent-columns": columns, "./agent-mcp-model": mcp,
    "./image-mcp-model": image, "./deepseek-tools-model": deepseek, "./management-model": { matchesManagementQuery },
    "./skill-agent-batch": { skillAgentLabel, skillBatchRegistry },
    "./AgentColumnSettings": components, "./ManagementPages": components, "lucide-react": icons,
    "./SortableRows": icons, "./cx-layout": icons, "./hub-shared": icons, "./tablist-keys": {}, "./gateway-ui": {},
    "./TopbarActions": {}, "./AppSelect": {}, "@tauri-apps/plugin-dialog": { open: async () => "/agent/skills" }, "react-dom": {},
    "./i18n": { t: (s: string) => s, tf: (s: string) => s },
    "@tauri-apps/api/core": { invoke: async (command: string, args: any) => {
      const mocked = mockInvoke?.(command, args);
      if (mocked !== undefined) return mocked;
      const { agent, paths, action, payload } = args;
      if (command === "resource_import_request" && action === "buildMcpLink") {
        writes.push(...payload.agents);
        return { status: "ok", url: "fixture://import" };
      }
      if (command === "save_management_agent_paths") { writes.push(JSON.stringify(paths)); return catalog; }
      if (command === "load_agent_mcp") return { status: "ok", config: { configPath: `${agent}.json`, entries: [{ id: "one", enabled: true, tomlBody: `command = "${agent}"` }] } };
      if (command === "save_agent_mcp") { writes.push(agent); return { status: "ok" }; }
      if (command === "build_mcp_entry") return { status: "ok", tomlBody: 'command = "test"' };
      if (command === "parse_mcp_entry") return { status: "ok", form: { transport: "http" } };
      if (command === "deepseek_tools_request" || command === "image_mcp_request") return null;
      throw new Error(command);
    } },
  };
  for (const source of code) vm.runInNewContext(source, {
    exports: components, fragment: "fragment",
    navigator: { clipboard: { writeText: async (url: string) => assert.equal(url, "fixture://import") } },
    ResizeObserver: class {
      observe: () => void;
      constructor(measure: () => void) { this.observe = measure; }
    },
    localStorage: { getItem: (key: string) => storage.get(key) ?? null, setItem: (key: string, value: string) => storage.set(key, value) },
    require: (name: string) => {
      if (name.endsWith(".css")) return {};
      if (!(name in imports)) throw new Error(name);
      return imports[name];
    },
    jsx: (type: any, props: any, ...children: any[]) => {
      const node = { type: typeof type === "function" ? type.name : type, props: props ?? {}, children };
      if (scrollBar && props?.ref) props.ref.current = scrollBar;
      nodes.push(node);
      if (type === "SortableRows") for (const item of props.items) props.renderRow(item, {});
      return node;
    },
  });
  const render = (component: string, props: object) => {
    cursor = 0;
    nodes.length = 0;
    components[component](props);
    effects.splice(0).forEach(effect => effect());
  };
  const button = (label: string) => nodes.find(node => node.children.includes(label))!.props;
  return { nodes, render, button, writes };
}

test("默认已接入优先，手动顺序不复活受限列，新探测到的列追加；损坏的偏好不静默启用所有列", () => {
  const available = ["codex", "claude", "dsh", "cursor"];
  assert.deepEqual(orderAgentColumns(available, defaultColumns, ["dsh", "claude"], ["cursor"]), ["dsh", "claude", "cursor", "codex"]);
  assert.deepEqual(orderAgentColumns(available, { order: ["grok", "cursor", "codex"], hidden: [] }, ["dsh"]), ["cursor", "codex", "dsh", "claude"]);
  assert.throws(() => readAgentColumns('{"skills":{"hidden":"codex"}}'), SyntaxError);
});

test("按接入、安装或手动指定排序；有适配路径但未检测到的 Agent 默认不显示，旧偏好仍生效", () => {
  const available = [
    { ...catalog[0], installed: false }, catalog[1], catalog[2], catalog[3],
    { id: "manual", name: "Manual", customSkills: true, skills: "/manual/skills" },
  ];
  const settings = readAgentColumns(JSON.stringify({
    skills: { order: [], hidden: [], shown: [] },
    mcp: { order: ["claude", "codex", "manual", "opencode", "test"], hidden: ["test"], shown: ["codex"] },
  }));
  const { render, nodes, button } = fixture();
  const draw = () => render("default", { page: "skills", available, connected: ["test", "opencode"], settings });
  const selected = () => nodes.filter(node => node.props.type === "checkbox" && node.props.checked).map(node => node.props["aria-label"]);
  draw();
  assert.deepEqual(selected(), ["Test Agent", "OpenCode", "Claude Code", "Manual"]);
  assert.deepEqual(nodes.find(node => node.type === "SortableRows")!.props.items, ["test", "opencode", "claude", "manual", "codex"]);
  button("MCP").onClick();
  draw();
  assert.deepEqual(selected(), ["Claude Code", "Codex", "OpenCode"]);
  button("恢复默认").onClick();
  draw();
  assert.deepEqual(selected(), ["Test Agent", "OpenCode", "Claude Code"]);
});

test("全新安装没有默认项时仍能单独保存 Skills 的手动勾选，重开可见且可恢复默认", async () => {
  const storage = new Map<string, string>();
  const available = [{ ...catalog[0], installed: false }];
  const props = { page: "skills", available, connected: [], settings: readAgentColumns(null), onClose: () => {}, onSave: () => {} };
  const dialog = fixture(storage);
  dialog.render("default", props);
  const checkbox = dialog.nodes.find(node => node.props.type === "checkbox")!.props;
  assert.equal(checkbox.checked, false);
  checkbox.onChange({ currentTarget: { checked: true } });
  dialog.render("default", props);
  assert.equal(dialog.button("保存").disabled, false);
  await dialog.button("保存").onClick();
  const settings = readAgentColumns(storage.get(AGENT_COLUMN_KEY)!);
  assert.deepEqual(settings.mcp, defaultColumns);
  assert.deepEqual(settings.skills.shown, ["codex"]);
  const reopened = fixture(storage);
  const draw = () => reopened.render("default", { ...props, settings });
  draw();
  assert.equal(reopened.nodes.find(node => node.props.type === "checkbox")!.props.checked, true);
  reopened.button("恢复默认").onClick();
  draw();
  assert.equal(reopened.nodes.find(node => node.props.type === "checkbox")!.props.checked, false);
});

test("Skills 和 MCP 可独立调整和重置；未绑定列可主动显示", () => {
  const storage = new Map<string, string>();
  const { render, button, nodes } = fixture(storage);
  const props = { page: "skills", available: catalog, connected: ["claude"],
    settings: readAgentColumns(null), onClose: () => {}, onSave: () => {} };
  const draw = () => render("default", props);
  const sortable = () => nodes.find(node => node.type === "SortableRows")!.props;
  const check = (name: string) => nodes.find(node => node.props["aria-label"] === name)!.props;
  draw();
  sortable().onReorder(["opencode", "codex", "claude", "test"]);
  draw();
  check("Codex").onChange({ currentTarget: { checked: false } });
  draw();
  button("MCP").onClick();
  draw();
  assert.deepEqual([...sortable().items], ["claude", "codex", "opencode", "test"]);
  assert.equal(check("Test Agent").checked, false);
  check("OpenCode").onChange({ currentTarget: { checked: false } });
  draw();
  check("Claude Code").onChange({ currentTarget: { checked: false } });
  draw();
  assert.equal(check("Codex").disabled, true);
  check("Test Agent").onChange({ currentTarget: { checked: true } });
  draw();
  assert.equal(check("Test Agent").checked, true);
  button("恢复默认").onClick();
  draw();
  assert.equal(check("Claude Code").checked, true);
  assert.equal(storage.size, 0);
  button("保存").onClick();
  assert.deepEqual(readAgentColumns(storage.get(AGENT_COLUMN_KEY)!), {
    mcp: defaultColumns, skills: { order: ["opencode", "codex", "claude", "test"], hidden: ["codex"] },
  });
});

test("从 MCP 打开 Skills 标签时仍可选完整清单，搜索结果不影响其他项，取消不保存", () => {
  const storage = new Map<string, string>();
  const { render, button, nodes } = fixture(storage);
  const draw = () => render("default", { page: "mcp", available: catalog, connected: ["opencode"],
    settings: readAgentColumns(null), onClose: () => {}, onSave: () => assert.fail("unexpected save") });
  draw();
  button("Skills").onClick();
  draw();
  const list = nodes.find(node => node.type === "SortableRows")!.props;
  assert.deepEqual([...list.items], ["opencode", "codex", "claude", "test"]);
  nodes.find(node => node.type === "SearchBox")!.props.onChange("OpenCode");
  draw();
  assert.deepEqual([...nodes.find(node => node.type === "SortableRows")!.props.items], ["opencode"]);
  button("取消").onClick();
  assert.equal(storage.size, 0);
});

test("绑定只在保存时提交选择的自定义路径，不包含原生路径", async () => {
  const storage = new Map<string, string>();
  const { render, nodes, writes, button } = fixture(storage);
  let registered = false;
  const draw = () => render("default", { page: "skills", available: catalog, connected: [], settings: readAgentColumns(null),
    onClose: () => {}, onSave: () => {}, onManagementAgentsChange: () => { registered = true; } });
  draw();
  nodes.find(node => node.props["aria-label"] === "绑定 Skills 目录 · Test Agent")!.props.onClick();
  await tick();
  draw();
  assert.equal(writes.length, 0);
  assert.equal(nodes.find(node => node.props["aria-label"] === "Test Agent")!.props.checked, true);
  await button("保存").onClick();
  assert.equal(registered, true);
  assert.deepEqual(JSON.parse(writes[0]), [{ id: "test", skills: "/agent/skills" }]);
  assert.deepEqual(readAgentColumns(storage.get(AGENT_COLUMN_KEY)!).skills, defaultColumns);
});

test("解除仅有的手动绑定后不再勾选，允许保存无自动候选的标签", async () => {
  const { render, nodes, writes, button } = fixture();
  const available = [{ ...catalog[3], customSkills: true, skills: "/manual/skills" }];
  const draw = () => render("default", { page: "skills", available, connected: [], settings: readAgentColumns(null),
    onClose: () => {}, onSave: () => {}, onManagementAgentsChange: () => {} });
  draw();
  assert.equal(nodes.find(node => node.props.type === "checkbox")!.props.checked, true);
  nodes.find(node => node.props["aria-label"] === "解除绑定 · Test Agent")!.props.onClick();
  draw();
  assert.equal(nodes.find(node => node.props.type === "checkbox")!.props.checked, false);
  assert.equal(button("保存").disabled, false);
  await button("保存").onClick();
  assert.deepEqual(JSON.parse(writes[0]), []);
});

test("MCP 实际列遵循接入顺序，不显示只存在默认路径的 Agent，已接入未适配的列禁用", async () => {
  const { nodes, render } = fixture();
  const managementAgents = [{ ...catalog[0], installed: false }, ...catalog.slice(1)];
  const draw = () => render("McpPage", { entries: [], managementAgents, connected: ["test", "opencode"] });
  draw();
  await tick();
  draw();
  const toggles = nodes.filter(node => node.type === "AgentToggle");
  assert.deepEqual(toggles.map(node => node.props.agent), ["test", "opencode", "claude"]);
  assert.equal(toggles[0].props.disabled, true);
  assert.equal(toggles[0].props.hint, "未适配此 Agent 的 MCP 配置");
  assert.ok(!toggles[1].props.disabled);
});

test("单列处理中只替换该列图标、禁用重复操作，保持原启用状态", () => {
  const { render, nodes } = fixture();
  const props = { name: "one", agent: "codex", enabled: true };
  render("AgentToggle", { ...props, pending: true });
  const button = nodes.find(node => node.type === "button")!.props;
  assert.equal(button["aria-busy"], true);
  assert.equal(button["aria-pressed"], true);
  assert.equal(button.disabled, true);
  assert.equal(nodes.find(node => node.type === "LoaderCircle")!.props.size, 13);
  assert.ok(!nodes.some(node => node.type === "AgentGlyph"));
  render("AgentToggle", { ...props, agent: "claude" });
  assert.ok(nodes.some(node => node.type === "AgentGlyph"));
  assert.ok(!nodes.find(node => node.type === "button")!.props["aria-busy"]);
});

test("滚动某行或共用滚动条时只同步 Agent 列，容器本身不移动", () => {
  const row = () => ({ scrollLeft: 0, clientWidth: 150, scrollWidth: 245, classList: { contains: (name: string) => name === "cx-agent-toggles" } });
  const rows = [row(), row()];
  let scroll: (event: { target: object }) => void;
  const list = {
    scrollLeft: 0,
    dataset: {} as Record<string, string>,
    querySelectorAll: (selector: string) => { assert.equal(selector, ".cx-agent-toggles"); return rows; },
    addEventListener: (type: string, handler: typeof scroll) => { assert.equal(type, "scroll"); scroll = handler; },
  };
  const bar = { ...row(), parentElement: list, hidden: true, style: { width: "" }, firstElementChild: { style: { width: "" } } };
  fixture(undefined, bar).render("AgentColumnScroll", {});
  assert.equal(bar.hidden, false);
  assert.equal(bar.style.width, "150px");
  assert.equal(bar.firstElementChild.style.width, "245px");
  rows[1].scrollLeft = 50;
  scroll!({ target: rows[1] });
  assert.equal(bar.scrollLeft, 50);
  assert.equal(rows[0].scrollLeft, 50);
  bar.scrollLeft = 19;
  scroll!({ target: bar });
  assert.deepEqual(rows.map(item => item.scrollLeft), [19, 19]);
  assert.equal(list.scrollLeft, 0);
  assert.equal(list.dataset.agentsMore, "true");
  bar.scrollLeft = 95;
  scroll!({ target: bar });
  assert.equal(list.dataset.agentsMore, "false");
});

test("搜索 MCP 同名服务时匹配各可见 Agent 的配置，展示命中的命令", async () => {
  const { nodes, render, writes } = fixture();
  const draw = () => render("McpPage", {
    entries: [{ id: "one", kind: "mcp", enabled: true, tomlBody: 'command = "codex"' }],
    managementAgents: catalog, connected: ["claude"],
  });
  draw();
  nodes.find((node) => node.type === "CxToolbar")!.props.onQuery("one claude");
  draw();
  assert.ok(nodes.some((node) => node.type === "CxLoading"));
  await tick();
  draw();
  const row = nodes.find((node) => node.type === "CxRow" && node.props.title === "one");
  assert.match(row?.props.detail, /Claude Code · command = "claude"/);
  assert.deepEqual(writes, []);
});

test("MCP 重开沿用隐藏偏好，行开关、编辑、删除与 JSON 导入均不触及隐藏的 Codex", async () => {
  const storage = new Map([[AGENT_COLUMN_KEY, JSON.stringify({ mcp: { order: ["opencode", "claude"], hidden: ["codex"], shown: ["test"] }, skills: defaultColumns })]]);
  const { nodes, render, button, writes } = fixture(storage);
  const draw = () => render("McpPage", { entries: [{ id: "one", kind: "mcp", enabled: true, tomlBody: 'command = "codex"' }], managementAgents: catalog, connected: [] });
  draw();
  await tick();
  draw();
  assert.deepEqual(nodes.filter(node => node.type === "AgentToggle").map(node => node.props.agent), ["opencode", "claude", "test"]);
  assert.ok(nodes.find(node => node.type === "AgentToggle" && node.props.agent === "test")!.props.disabled);
  assert.ok(!nodes.some(node => node.children.includes("导入 JSON")));
  button("编辑").onClick();
  draw();
  assert.ok(!nodes.some(node => node.type === "McpEditor"));
  button(skillAgentLabel("opencode")).onClick();
  draw();
  const edit = nodes.find(node => node.type === "McpEditor")!.props;
  assert.equal(edit.entry.tomlBody, 'command = "opencode"');
  assert.deepEqual([...edit.present], ["opencode"]);
  assert.deepEqual([...edit.hiddenAffected], ["codex"]);
  assert.equal(await edit.onSave("one", 'command = "edited"', edit.present), true);
  draw();
  button("删除").onClick();
  draw();
  button("确认删除").onClick();
  await tick();
  assert.deepEqual(writes, ["opencode", "opencode", "claude"]);
});

test("未支持的 Agent 不能生成会回退到 Codex 的链接", async () => {
  const { render, button, writes } = fixture();
  let failed = false;
  const draw = () => render("McpPage", { entries: [], managementAgents: catalog.slice(1), connected: [],
    notify: async (_title: string, _message: string, status: string) => { failed = status === "failed"; } });
  draw(); await tick(); draw();
  button("复制一键导入链接").onClick(); await tick();
  assert.ok(failed);
  assert.deepEqual(writes, []);
});

test("复制 MCP 链接只携带可见且已启用的目标，不回填已停用的 Codex", async () => {
  const { render, button, writes } = fixture();
  const draw = () => render("McpPage", {
    entries: [{ id: "one", kind: "mcp", enabled: false, tomlBody: 'command = "test"' }],
    managementAgents: catalog.slice(0, 2), connected: [],
    notify: async (_title: string, _message: string, status: string) => assert.equal(status, "ok"),
  });
  draw();
  await tick();
  draw();
  button("复制一键导入链接").onClick();
  await tick();
  assert.deepEqual(writes, ["claude"]);
});

test("已连接和停用的 MCP 均按实际关联显示更新按钮和分组提示，保留菜单入口", () => {
  const { render, button, nodes } = fixture();
  const targets: string[] = [];
  const installers = {
    byMcp: new Map([["my-alias", "tool"]]),
    states: { tool: { phase: "idle", available: true, latest: "2.0.0", info: { version: "1.0.0" } } },
    open: (id: string) => targets.push(id),
  };
  const draw = (enabled: boolean) => render("McpPage", { entries: [{ id: "my-alias", kind: "mcp", enabled, tomlBody: 'command = "node"' }],
    managementAgents: catalog, connected: ["codex"], installers });
  for (const enabled of [true, false]) {
    draw(enabled);
    assert.ok(nodes.find(n => n.type === "CxSection" && n.props.title === (enabled ? "已连接" : "未启用"))?.props.aside);
    nodes.find(n => n.props["aria-label"] === "my-alias · 可更新")!.props.onClick();
  }
  button("管理联合更新").onClick();
  assert.deepEqual(targets, ["tool", "tool", "tool"]);
  installers.byMcp.clear();
  draw(true);
  assert.ok(!nodes.some(n => n.children.includes("管理联合更新") || n.props["aria-label"] === "my-alias · 可更新"));
});

test("其他 Agent 的同名服务没有 Codex 的联合管理按钮", async () => {
  const { render, nodes } = fixture();
  const draw = () => render("McpPage", { entries: [], managementAgents: catalog, connected: ["claude"],
    installers: { byMcp: new Map([["one", "tool"]]), states: { tool: { available: true } } } });
  draw();
  await tick();
  draw();
  assert.ok(nodes.some(n => n.type === "CxRow" && n.props.title === "one"));
  assert.ok(!nodes.some(n => n.children.includes("管理联合更新") || n.props["aria-label"] === "one · 可更新"));
});

test("MCP 新建切换 TOML 后仍可选目标，后续不可见的 Agent 不参与保存", async () => {
  const { render, nodes, button } = fixture();
  const saved: string[] = [];
  const draw = (agents: string[]) => render("McpEditor", { kind: "mcp", present: null, agents, onSave: (_: string, _body: string, targets: string[]) => saved.push(...targets) });
  const checkboxes = () => nodes.filter(node => node.props.type === "checkbox");
  draw(["claude", "grok", "codex"]);
  nodes.find(node => node.props.placeholder === "context7")!.props.onChange({ target: { value: "test" } });
  button("TOML").onClick();
  await tick();
  draw(["claude", "grok", "codex"]);
  assert.equal(checkboxes().length, 3);
  assert.deepEqual(checkboxes().map(node => node.props.checked), [true, false, false]);
  checkboxes()[1].props.onChange({ currentTarget: { checked: true } });
  draw(["claude", "codex"]);
  assert.deepEqual(checkboxes().map(node => node.props.checked), [true, false]);
  button("保存").onClick();
  await tick();
  assert.deepEqual(saved, ["claude"]);
});

test("Claude 开关独立使用本机条目，关闭先确认，首次复制必须指定来源", async () => {
  const calls: any[] = [];
  const { render, nodes, button } = fixture(undefined, undefined, (command, args) => {
    if (command === "load_agent_mcp" && args.agent === "opencode") {
      return { status: "ok", config: { configPath: "opencode.json", entries: [] } };
    }
    if (command !== "save_agent_mcp") return;
    calls.push(args);
    const entry = { id: args.id, tomlBody: args.tomlBody, enabled: args.enabled };
    return { status: "ok", config: { configPath: args.configPath, entries: [entry] } };
  });
  const draw = () => render("McpPage", {
    entries: [{ id: "one", kind: "mcp", enabled: true, tomlBody: 'command = "codex"' }],
    managementAgents: catalog, connected: [],
  });
  const toggle = (agent: string) => nodes.find(n => n.type === "AgentToggle" && n.props.agent === agent)!.props.onToggle();
  draw();
  await tick();
  draw();
  toggle("claude");
  draw();
  assert.equal(calls.length, 0);
  button("确认停用").onClick();
  await tick();
  draw();
  toggle("claude");
  await tick();
  draw();
  assert.deepEqual(calls.map(call => [call.agent, call.enabled, call.toggleOnly, call.tomlBody]), [
    ["claude", false, true, 'command = "claude"'],
    ["claude", true, true, 'command = "claude"'],
  ]);
  toggle("opencode");
  draw();
  assert.equal(calls.length, 2);
  button(skillAgentLabel("claude")).onClick();
  await tick();
  assert.equal(calls[2].agent, "opencode");
  assert.equal(calls[2].tomlBody, 'command = "claude"');
  assert.equal(calls[2].enabled, true);
});

test("MCP 多目标新增失败后可直接重试，改过草稿仍检查同名冲突", async () => {
  const calls: string[] = [];
  const notices: string[] = [];
  let fail = true;
  const { render, nodes, button } = fixture(undefined, undefined, (command, args) => {
    if (command !== "save_agent_mcp") return;
    calls.push(args.agent);
    if (args.agent === "opencode" && fail) {
      fail = false;
      return { status: "failed", message: "fixture failed" };
    }
    return { status: "ok", config: { configPath: args.configPath, entries: [
      { id: args.id, tomlBody: args.tomlBody, enabled: args.enabled },
    ] } };
  });
  const draw = () => render("McpPage", {
    entries: [], managementAgents: catalog, connected: [],
    notify: async (_title: string, message: string) => { notices.push(message); },
  });
  const editor = () => nodes.find(n => n.type === "McpEditor")?.props;
  const save = (body: string) => editor().onSave("new", body, ["claude", "opencode"]);
  draw();
  await tick();
  draw();
  button("添加服务器").onClick();
  draw();
  assert.equal(await save("command = 'one'"), false);
  draw();
  assert.equal(editor().results.claude.state, "saved");
  assert.equal(editor().results.opencode.state, "failed");
  assert.equal(await save("command = 'changed'"), false);
  assert.match(notices.at(-1)!, /同名服务器/);
  assert.deepEqual(calls, ["claude", "opencode"]);
  draw();
  assert.equal(await save("command = 'one'"), true);
  draw();
  assert.equal(editor(), undefined);
  assert.deepEqual(calls, ["claude", "opencode", "opencode"]);
});

test("Codex 开关提交原始表体和独立启停值，新建后同步失败只重试同步", async () => {
  const { render, nodes, button, writes } = fixture();
  const body = "command = 'fixture'\n[tools.search]\nenabled = false # keep\n";
  const options: any[] = [];
  const entries = [{ id: "one", kind: "mcp", enabled: true, tomlBody: body }];
  const draw = () => render("McpPage", {
    entries, managementAgents: catalog, connected: [],
    onSave: async (_kind: string, id: string, submitted: string, flags: any) => {
      assert.equal(submitted, body);
      options.push(flags);
      if (id === "new" && flags.retrySyncContents === undefined) {
        entries.push({ id, kind: "mcp", enabled: true, tomlBody: body });
        flags.onSyncFailed("persisted");
        return false;
      }
      return true;
    },
  });
  draw();
  await tick();
  draw();
  nodes.find(n => n.type === "AgentToggle" && n.props.agent === "codex")!.props.onToggle();
  await tick();
  assert.equal(options[0].enabled, false);
  assert.equal(options[0].toggleOnly, true);
  draw();
  button("添加服务器").onClick();
  draw();
  const save = () => nodes.find(n => n.type === "McpEditor")!.props.onSave("new", body, ["codex", "claude"]);
  assert.equal(await save(), false);
  assert.deepEqual(writes, []);
  draw();
  assert.equal(await save(), true);
  assert.equal(options[2].retrySyncContents, "persisted");
  assert.deepEqual(writes, ["claude"]);
});

test("MCP 表单清空参数时提交空数组，保留有意填写的末行空实参", async () => {
  for (const [input, expected] of [["", []], ["one\n", ["one", ""]]] as const) {
    const submitted: string[][] = [];
    const { render, button, nodes } = fixture(undefined, undefined, (command, args) => {
      if (command === "build_mcp_entry") submitted.push([...args.form.args]);
    });
    const draw = () => render("McpEditor", {
      kind: "mcp", agents: ["codex"], present: null, busy: false, onSave: async () => true,
    });
    const args = () => nodes.find(node => node.type === "textarea" && node.props.rows === 3)!.props;
    draw();
    nodes.find(n => n.props.placeholder === "context7")!.props.onChange({ target: { value: "demo" } });
    nodes.find(n => n.props.placeholder === "npx")!.props.onChange({ target: { value: "fixture" } });
    args().onChange({ target: { value: "old" } });
    draw();
    args().onChange({ target: { value: input } });
    draw();
    button("保存").onClick();
    await tick();
    assert.deepEqual(submitted, [expected]);
  }
});

test("MCP 表单与 TOML 转换和保存期间锁定编辑、切换、关闭和目标选择", async () => {
  let convert!: (value: object) => void;
  let save!: (value: boolean) => void;
  let builds = 0;
  const submitted: string[] = [];
  const { render, button, nodes } = fixture(undefined, undefined, (command) => {
    if (command === "build_mcp_entry") {
      builds++;
      return new Promise(resolve => { convert = resolve; });
    }
  });
  const draw = () => render("McpEditor", {
    kind: "mcp", agents: ["codex", "claude"], present: null, busy: false,
    onSave: (_id: string, body: string) => {
      submitted.push(body);
      return new Promise(resolve => { save = resolve; });
    },
  });
  const checkLocked = () => {
    const fields = nodes.filter(n => ["input", "textarea", "PairEditor"].includes(n.type) || n.props.role === "tab");
    assert.ok(fields.length >= 5 && fields.every(n => n.props.disabled));
    assert.equal(button("取消").disabled, true);
    assert.equal(nodes.find(n => n.type === "ManagementDrawer")!.props.closeDisabled, true);
  };
  draw();
  nodes.find(n => n.props.placeholder === "context7")!.props.onChange({ target: { value: "demo" } });
  nodes.find(n => n.props.placeholder === "npx")!.props.onChange({ target: { value: "old" } });
  draw();
  const command = nodes.find(n => n.props.placeholder === "npx")!.props;
  const tab = button("TOML");
  tab.onClick();
  tab.onClick();
  command.onChange({ target: { value: "late" } });
  draw();
  checkLocked();
  assert.equal(button("保存").disabled, true);
  assert.equal(nodes.find(n => n.props.placeholder === "npx")!.props.value, "old");
  assert.equal(builds, 1);
  convert({ status: "ok", tomlBody: "command = 'old'" });
  await tick();
  draw();
  const submit = button("保存");
  assert.equal(submit.disabled, false);
  const editor = nodes.find(n => n.type === "textarea")!.props;
  submit.onClick();
  submit.onClick();
  editor.onChange({ target: { value: "late" } });
  await tick();
  draw();
  checkLocked();
  assert.equal(button("保存中…").disabled, true);
  assert.deepEqual(submitted, ["command = 'old'"]);
  save(false);
  await tick();
  draw();
  assert.equal(button("保存").disabled, false);
  assert.equal(nodes.find(n => n.type === "textarea")!.props.value, "command = 'old'");
});

test("手写 TOML 新建时采用后端解析的根级开关", async () => {
  const body = 'command = "fixture"\n"en\\u0061bled" = false';
  const saves: boolean[] = [];
  const { render, nodes, button } = fixture(undefined, undefined, (command, args) => {
    if (command === "parse_mcp_entry") {
      assert.equal(args.tomlBody, body);
      return { status: "ok", form: { transport: "stdio", enabled: false } };
    }
  });
  const draw = () => render("McpEditor", {
    kind: "mcp", agents: ["codex"], present: null, busy: false,
    onSave: (_id: string, _body: string, _targets: string[], enabled: boolean) => saves.push(enabled),
  });
  draw();
  nodes.find(n => n.props.placeholder === "context7")!.props.onChange({ target: { value: "demo" } });
  button("TOML").onClick();
  await tick();
  draw();
  nodes.find(n => n.props.rows === 16)!.props.onChange({ target: { value: body } });
  draw();
  button("保存").onClick();
  await tick();
  assert.deepEqual(saves, [false]);
});

test("新建停用的 MCP 在 Codex 和 OpenCode 保持停用，跳过 Claude 并提交仅新建标志", async () => {
  const writes: Array<[string, boolean, boolean]> = [];
  const notices: string[] = [];
  const { render, nodes, button } = fixture(undefined, undefined, (command, args) => {
    if (command === "save_agent_mcp") {
      writes.push([args.agent, args.enabled, args.createOnly]);
      return { status: "ok" };
    }
  });
  const draw = () => render("McpPage", {
    entries: [], managementAgents: catalog, connected: [],
    onSave: async (_kind: string, _id: string, _body: string, options: any) => {
      writes.push(["codex", options.enabled, options.createOnly]);
      return true;
    },
    notify: async (_title: string, message: string) => { notices.push(message); },
  });
  draw();
  await tick();
  draw();
  button("添加服务器").onClick();
  draw();
  const editor = nodes.find(n => n.type === "McpEditor")!.props;
  assert.equal(await editor.onSave("new", "command='local'\nenabled = false", ["claude", "codex", "opencode"]), true);
  assert.deepEqual(writes, [["codex", false, true], ["opencode", false, true]]);
  assert.ok(notices.some(message => message.includes("跳过停用项")));
});

test("Claude 启用失败时按回执中的当前原生配置刷新开关", async () => {
  const config = (enabled: boolean) => ({
    configPath: "claude.json", entries: [{ id: "paused", enabled, tomlBody: "command='fixture'" }],
  });
  const { render, nodes } = fixture(undefined, undefined, (command, args) => {
    if (args.agent !== "claude") return;
    if (command === "load_agent_mcp") return { status: "ok", config: config(false) };
    if (command === "save_agent_mcp") {
      assert.equal(args.enabled, true);
      return { status: "failed", message: "cleanup failed", config: config(true) };
    }
  });
  const draw = () => render("McpPage", {
    entries: [], managementAgents: catalog, connected: [], notify: async () => {},
  });
  const toggle = () => nodes.find(n => n.type === "AgentToggle" && n.props.agent === "claude" && n.props.name === "paused")!.props;
  draw();
  await tick();
  draw();
  assert.equal(toggle().enabled, false);
  toggle().onToggle();
  await tick();
  draw();
  assert.equal(toggle().enabled, true);
});

test("一键导入通知使当前 MCP 页重读原生配置，拦截与新导入项重名的新建", async () => {
  let loads = 0;
  const notices: string[] = [];
  const { render, nodes, button, writes } = fixture(undefined, undefined, (command, args) => {
    if (command === "load_agent_mcp" && args.agent === "claude") {
      loads++;
      return { status: "ok", config: {
        configPath: "claude.json",
        entries: loads === 1 ? [] : [{ id: "added", enabled: true, tomlBody: "command = 'actual'" }],
      } };
    }
  });
  const draw = (mcpImportRevision: number) => render("McpPage", {
    entries: [], managementAgents: catalog, connected: [], mcpImportRevision,
    notify: async (_title: string, message: string) => { notices.push(message); },
  });
  draw(0);
  await tick();
  draw(0);
  assert.equal(loads, 1);
  draw(1);
  await tick();
  draw(1);
  assert.equal(loads, 2);
  assert.ok(nodes.some(n => n.type === "CxRow" && n.props.title === "added"));
  button("添加服务器").onClick();
  draw(1);
  const editor = nodes.find(n => n.type === "McpEditor")!.props;
  assert.equal(await editor.onSave("added", "command = 'replacement'", ["claude"]), false);
  assert.ok(notices.some(message => message.includes("同名服务器")));
  assert.deepEqual(writes, []);
});

test("MCP 预览返回时已改输入则失效，晚到的成功、失败及旧确认回调都不能提交", async () => {
  const pending = new Map<string, { resolve: (value: object) => void; reject: (reason: Error) => void }>();
  const imported: string[] = [];
  const { render, nodes, button } = fixture(undefined, undefined, (command, args) => {
    assert.equal(command, "preview_mcp_servers_json");
    return new Promise<object>((resolve, reject) => pending.set(args.json, { resolve, reject }));
  });
  const draw = () => render("McpImport", { onImport: async (json: string) => { imported.push(json); return true; } });
  const edit = (value: string) => {
    nodes.find(n => n.type === "textarea")!.props.onChange({ target: { value } });
    draw();
  };
  const result = (id: string) => ({ status: "ok", entries: [{ id }], warnings: [] });
  draw();
  edit("A");
  button("预览").onClick();
  draw();
  edit("B");
  pending.get("A")!.resolve(result("A"));
  await tick();
  draw();
  assert.ok(button("确认导入").disabled);
  button("确认导入").onClick();
  assert.deepEqual(imported, []);
  button("预览").onClick();
  draw();
  edit("C");
  button("预览").onClick();
  pending.get("C")!.resolve(result("C"));
  await tick();
  pending.get("B")!.reject(new Error("stale"));
  await tick();
  draw();
  assert.ok(!nodes.some(n => n.props.role === "alert"));
  const confirmC = button("确认导入");
  assert.ok(!confirmC.disabled);
  edit("D");
  edit("C");
  confirmC.onClick();
  assert.deepEqual(imported, []);
  button("预览").onClick();
  pending.get("C")!.resolve(result("C"));
  await tick();
  draw();
  button("确认导入").onClick();
  assert.deepEqual(imported, ["C"]);
});

test("多个目标含本地命令专用 Agent 时，HTTP TOML 会在第一次写入前被拒绝", async () => {
  const { render, nodes, button } = fixture();
  const draw = () => render("McpEditor", { kind: "mcp", present: null, agents: ["codex", "zcode"], localOnly: ["zcode"],
    onSave: () => assert.fail("不应部分写入") });
  draw();
  nodes.find(node => node.props.placeholder === "context7")!.props.onChange({ target: { value: "test" } });
  nodes.filter(node => node.props.type === "checkbox")[1].props.onChange({ currentTarget: { checked: true } });
  button("TOML").onClick();
  await tick();
  draw();
  nodes.find(node => node.props.rows === 16)!.props.onChange({ target: { value: 'url = "https://mcp.example.test"' } });
  draw();
  button("保存").onClick();
  await tick();
  draw();
  assert.match(nodes.find(node => node.props.role === "alert")!.children.join(), /仅支持本地命令/);
});
