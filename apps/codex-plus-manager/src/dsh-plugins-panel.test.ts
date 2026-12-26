import assert from "node:assert/strict";
import test from "node:test";
import { action, find, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));
const row = {
  id: "notes", module: "notes", kind: "plugin", status: "compatible", tools: [], notes: [], reasons: [],
  configSchema: { type: "object", dict: { word: { type: "string" }, other: { type: "any" } } },
};
const plugin = {
  id: "ext-kit", name: "notes", owner: "user:kit", source: { type: "local", path: "/fixture/notes" },
  enabled: true, configs: { notes: { word: "old", other: { count: 1 } } }, report: { rows: [row] },
  toolCount: 0, disabledRows: [], importedSkills: [],
};
const snapshot = { plugins: [plugin], message: "", toolchain: { node: "fixture", npm: "fixture" }, integration: { registered: true } };

async function panel(reply: (action: string, payload: any) => unknown) {
  let mounted = false;
  const ui = gatewayUI(async (command, args) => {
    assert.equal(command, "dsh_plugins_request");
    return reply(args.action, args.payload);
  }, { useEffect: (run) => {
    if (mounted) return;
    mounted = true;
    run();
  } });
  const render = ui.mount(ui.DshPluginsPanel);
  render();
  await settle();
  const card = () => ui.mount(find(render(), (p) => p.plugin?.id === plugin.id));
  return { ui, render, card };
}

test("DSH 索引变化或重读失败清空结果，导入确认包含实际来源", async () => {
  let failRefresh = false;
  const { ui, render } = await panel((name, payload) => {
    if (name === "snapshot") return snapshot;
    assert.equal(name, "browse_index");
    if (payload.url === "https://b.invalid/index") throw Error("B unavailable");
    if (failRefresh) throw Error("A unavailable");
    return { entries: [{ title: "Example", name: "example", version: "1", source: "example@1" }] };
  });
  const setUrl = (value: string) => find(render(), p => p["aria-label"] === "dsh 插件索引地址").props.onChange({ currentTarget: { value } });
  setUrl("https://a.invalid/index");
  action(render(), "浏览索引").onClick();
  await settle();
  const results = find(render(), p => p.className?.includes("dsh-plugins-market"));
  action(results, "导入").onClick();
  const dialog = ui.mount(ui.AppDialogHost)();
  assert.match(dialog.props.request.message, /来源：example@1/);
  action(ui.mount(dialog)(), "取消").onClick();
  failRefresh = true;
  action(render(), "浏览索引").onClick();
  await settle();
  assert.match(text(render()), /A unavailable/);
  assert.doesNotMatch(text(render()), /Example/);
  failRefresh = false;
  action(render(), "浏览索引").onClick();
  await settle();
  assert.match(text(render()), /Example/);
  setUrl("https://b.invalid/index");
  assert.doesNotMatch(text(render()), /Example/);
  action(render(), "浏览索引").onClick();
  await settle();
  assert.match(text(render()), /B unavailable/);
  assert.doesNotMatch(text(render()), /Example/);
});

test("DSH 受管包只允许管理行，重新分析失败后保留已保存的行状态并允许重试", async () => {
  const { card, render } = await panel((name, payload) => {
    if (name === "snapshot") return snapshot;
    if (name === "reinspect") {
      const report = { rows: [{ ...row, status: "disabled" }] };
      return { ...snapshot, message: "已重新分析。", plugins: [{ ...plugin, disabledRows: [row.id], report }] };
    }
    assert.equal(name, "set_row_enabled");
    assert.deepEqual(payload, { id: plugin.id, rowId: row.id, enabled: false });
    const report = { stale: true, rows: [{ ...row, status: "disabled" }] };
    return { ...snapshot, partialFailure: true, message: "设置已保存，重新分析失败", plugins: [{ ...plugin, disabledRows: [row.id], report }] };
  });
  const before = card();
  const head = find(before(), p => p.title === plugin.name);
  assert.match(text(head.props.detail), /user:kit/);
  assert.ok(!nodes(head).some(node => node.props.label === "启用插件" || text(node) === "移除"));
  head.props.onClick();
  action(before(), "停用此行").onClick();
  await settle();
  assert.match(text(find(render(), p => p.role === "alert")), /设置已保存，重新分析失败/);
  const after = card();
  const updated = find(after(), p => p.title === plugin.name);
  assert.match(text(updated.props.badges), /待重新分析/);
  updated.props.onClick();
  assert.equal(action(after(), "启用此行").disabled, false);
  const retry = find(after(), p => p.children === "重新分析（改了本地源码或配置后）");
  assert.equal(retry.props.disabled, false);
  retry.props.onClick();
  await settle();
  assert.match(text(render()), /已重新分析。/);
  assert.doesNotMatch(text(find(card()(), p => p.title === plugin.name).props.badges), /待重新分析/);
});

test("DSH 保存配置时连接中断会回读已保存的配置和报告", async () => {
  let saved = false;
  const { render, card } = await panel((name, payload) => {
    if (name === "snapshot") {
      if (!saved) return snapshot;
      const report = { stale: true, rows: [{ ...row, status: "pending" }] };
      return { ...snapshot, plugins: [{ ...plugin, configs: { notes: { word: "new" } }, report }] };
    }
    assert.equal(name, "set_config");
    assert.deepEqual(payload, { id: plugin.id, rowId: row.id, config: { word: "new" } });
    saved = true;
    throw Error("transport closed");
  });
  const before = card();
  find(before(), p => p.title === plugin.name).props.onClick();
  action(before(), "配置").onClick();
  await find(before(), p => p.onEditJson).props.onSave({ word: "new" });
  assert.match(text(find(render(), p => p.role === "alert")), /transport closed/);
  const updated = find(render(), p => p.plugin?.id === plugin.id).props.plugin;
  assert.equal(updated.configs.notes.word, "new");
  assert.equal(updated.report.stale, true);
});

test("DSH 改用 JSON 编辑时合并表单草稿与无法展示的字段", async () => {
  const { ui, card } = await panel(() => snapshot);
  const render = card();
  find(render(), p => p.title === plugin.name).props.onClick();
  action(render(), "配置").onClick();
  const form = ui.mount(find(render(), p => p.onEditJson));
  find(form(), p => p.field?.key === "word").props.onChange("edited");
  action(form(), "改用 JSON 编辑").onClick();
  const value = find(render(), p => p["aria-label"] === "插件配置（JSON）").props.value;
  assert.deepEqual(JSON.parse(value), { word: "edited", other: { count: 1 } });
});
