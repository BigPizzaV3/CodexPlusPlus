import assert from "node:assert/strict";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { action, find, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";

const local = {
  id: "sample", name: "Sample", version: "2.0.0", enabled: true, builtin: false,
  configSchema: [{ key: "word", type: "string", default: "" }], config: { word: "saved" },
};
const entry = { ...local, source: "official", repo: "fixture/sample", commit: "a".repeat(40), version: "1.0.0" };
const loaded = { status: "ok", extensions: [local], message: "ok" };

async function extensions(pane: "installed" | "market", serve: (command: string, args: any) => unknown) {
  let mounted = false;
  const ui = gatewayUI(async (command, args) => {
    if (command === "claude_page_extension_market") return { status: "ok", entries: [entry] };
    return serve(command, args);
  }, {
    useEffect(effect) {
      if (mounted) return;
      mounted = true;
      effect();
    },
  });
  const render = ui.mount(ui.ClaudePageExtensions, {
    search: "", pane, packageCount: 0, onPageStatus() {}, notify() {},
  });
  render();
  await setImmediate();
  const card = () => find(render(), p => p.name === local.name && p.primary).props;
  return { ui, render, card };
}

test("Claude 配置保存失败或繁忙时保留草稿，明确成功才收起", async () => {
  let finishToggle!: (result: unknown) => void;
  const submitted: string[] = [];
  const { ui, render, card } = await extensions("installed", (command, args) => {
    if (command === "claude_page_extensions") return loaded;
    if (command === "claude_page_extension_enable") return new Promise(resolve => { finishToggle = resolve; });
    assert.equal(command, "claude_page_extension_config");
    submitted.push(args.values.word);
    if (submitted.length === 1) return { status: "failed", message: "write failed", extensions: [] };
    if (submitted.length === 2) throw Error("IPC failed");
    return loaded;
  });
  action(card().menu, "设置").onClick();
  const form = () => find(render(), p => p.onSave && p.saveLabel);
  const props = { ...form().props };
  const renderForm = ui.mount(form().type, props);
  const field = () => find(renderForm(), p => p.field?.key === "word").props;
  const submit = async () => {
    renderForm().props.onSubmit({ preventDefault() {} });
    await setImmediate();
  };
  field().onChange("draft");
  card().primary.props.onToggle();
  Object.assign(props, form().props);
  assert.equal(find(renderForm(), p => p.type === "submit").props.disabled, true);
  await submit();
  assert.deepEqual(submitted, []);
  finishToggle(loaded);
  await setImmediate();
  Object.assign(props, form().props);
  for (const message of ["write failed", "IPC failed"]) {
    await submit();
    Object.assign(props, form().props);
    assert.equal(field().value, "draft");
    assert.ok(text(find(renderForm(), p => p.role === "alert")).includes(message));
  }
  await submit();
  assert.deepEqual(submitted, ["draft", "draft", "draft"]);
  assert.equal(nodes(render()).some(n => n.props.onSave), false);
});

test("市场等本地清单，读取拒绝、失败或缺失清单时允许重试且不开放安装", async () => {
  let finish!: (result: unknown) => void;
  let requests = 0;
  const { render, card } = await extensions("market", command => {
    assert.equal(command, "claude_page_extensions");
    if (++requests === 1) return new Promise(resolve => { finish = resolve; });
    if (requests === 2) throw Error("IPC failed");
    if (requests === 3) return { status: "ok", message: "ok" };
    if (requests === 4) return { status: "ok", extensions: [{}], message: "ok" };
    return loaded;
  });
  const hasCard = () => nodes(render()).some(n => n.props.primary);
  assert.equal(hasCard(), false);
  finish({ status: "failed", extensions: [], message: "unavailable" });
  await setImmediate();
  for (let attempt = 0; attempt < 4; attempt++) {
    assert.equal(hasCard(), false);
    action(render(), "重试").onClick();
    await setImmediate();
  }
  assert.equal(card().primary.props["aria-label"], "已安装");
});

test("市场发布时检测到更高版本，只有明确确认才重试同一降级", async () => {
  for (const agree of [false, true]) {
    const downgrade = { id: entry.id, from: local.version, to: entry.version };
    const installs: unknown[] = [];
    const { ui, card } = await extensions("market", (command, args) => {
      if (command === "claude_page_extensions") return { ...loaded, extensions: [] };
      assert.equal(command, "claude_page_extension_install");
      installs.push(args.confirmedDowngrade);
      return installs.length === 1 ? { status: "failed", message: "downgrade?", downgrade } : loaded;
    });
    card().primary.props.onClick();
    await setImmediate();
    const dialog = ui.mount(ui.mount(ui.AppDialogHost)())();
    assert.ok(text(dialog).includes("downgrade?"));
    action(dialog, agree ? "安装" : "取消").onClick();
    await setImmediate();
    assert.deepEqual(installs, agree ? [undefined, downgrade] : [undefined]);
  }
});

test("开关请求期间打开的详情跟随最新清单，下一次切换方向正确", async () => {
  const submitted: boolean[] = [];
  let finish!: (result: unknown) => void;
  const { render, card } = await extensions("installed", (command, args) => {
    if (command === "claude_page_extensions") return loaded;
    assert.equal(command, "claude_page_extension_enable");
    submitted.push(args.enabled);
    return submitted.length === 1 ? new Promise(resolve => { finish = resolve; }) : loaded;
  });
  card().primary.props.onToggle();
  card().onOpenDetail();
  const detail = () => find(render(), p => p.detail).props.detail;
  assert.equal(action(detail().actions, "关闭该拓展").disabled, true);
  finish({ ...loaded, extensions: [{ ...local, enabled: false }] });
  await setImmediate();
  assert.equal(detail().metadata.find((m: { label: string }) => m.label === "状态").value, "未启用");
  action(detail().actions, "启用该拓展").onClick();
  await setImmediate();
  assert.deepEqual(submitted, [false, true]);
});
