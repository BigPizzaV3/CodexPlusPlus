import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { action, entry, find, gatewayUI, text } from "./gateway-ui.test-helper.ts";

test("Manager 保存供应商各编辑页时在阻塞线程池执行写入", () => {
  const commands = readFileSync(new URL("../src-tauri/src/gateway_commands.rs", import.meta.url), "utf8");
  for (const command of [
    "update_gateway_provider",
    "save_gateway_provider_models",
    "save_gateway_provider_windows",
    "save_gateway_provider_extras",
    "save_gateway_provider_metadata",
    "apply_gateway_provider_models_sync",
    "apply_gateway_provider_windows_sync",
    "apply_gateway_provider_reasoning_sync",
  ]) {
    assert.match(commands, new RegExp(`pub async fn ${command}\\([^]*?\\{\\s*run_provider_save\\(`));
  }
  assert.match(commands, /async fn run_provider_save\([^]*?spawn_blocking\(save\)\.await/);
});

const read = (name: string) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");

function deferred() {
  let resolve!: (value: unknown) => void;
  let reject!: (reason: Error) => void;
  const promise = new Promise<unknown>((done, fail) => { resolve = done; reject = fail; });
  return { promise, resolve, reject };
}

test("模型列表可以手动编辑、从上游同步，后台发现的差异直接带进弹窗；「+N 新模型」和「从上游同步」打开同一个弹窗", () => {
  const dialog = read("ProviderModelsDialog.tsx");
  assert.match(dialog, /const added = entry\.upstreamNew \?\? \[\];/);
  assert.match(dialog, /if \(syncOnOpen\) void load\(\);/);
  const providers = read("GatewayProviders.tsx");
  assert.match(providers, /onClick=\{\(\) => setModelsOpen\("edit"\)\}/);
  // 「+N 新模型」和详情里的「从上游同步」都打开模型弹窗并立刻拉上游（#2785）；没有单独的同步弹窗了。
  assert.equal(providers.match(/onClick=\{\(\) => setModelsOpen\("sync"\)\}/g)?.length, 2);
  assert.doesNotMatch(providers, /ProviderSyncDialog/);
  for (const host of [providers, read("CodexPoolEditHost.tsx")]) {
    assert.match(host, /"save_gateway_provider_models", \{ id: entry\.id, models, defaultModel, edit \}/);
    assert.doesNotMatch(host, /"apply_gateway_provider_models_sync"/);
  }
  assert.match(providers, /\{t\("从上游同步"\)\}/);
  assert.doesNotMatch(providers, /fetch_gateway_provider_models/);
  assert.doesNotMatch(providers, /只属于网关，直连模式里看不到/);
});

test("手动替换最后一个下架模型与同步选择一起提交，刷新属性不改变打开时的版本", () => {
  const ui = gatewayUI();
  const saved: unknown[] = [];
  const props = {
    entry: entry("p", { models: ["old"], upstreamGone: ["old"] }),
    busy: false,
    onSave: (...args: unknown[]) => saved.push(args),
    onCancel() {},
  };
  const dialog = ui.mount(ui.ProviderModelsDialog, props);
  const input = () => find(dialog(), p => p["aria-label"] === "添加模型").props;
  input().onChange({ currentTarget: { value: "manual-new" } });
  input().onBlur();
  props.entry = entry("p", { models: ["old", "parallel"] });
  find(dialog(), p => p.onSubmit).props.onSubmit({ preventDefault() {} });
  assert.deepEqual(saved, [[["manual-new"], "manual-new", {
    originalModels: ["old"], originalDefault: "old", remove: ["old"], add: [],
  }]]);
});

test("重新拉取期间不能提交，失败后要明确重选移除项并保留手工新增", async () => {
  const pending = deferred();
  const ui = gatewayUI(() => pending.promise);
  const saved: string[][] = [];
  const dialog = ui.mount(ui.ProviderModelsDialog, {
    entry: entry("p", { models: ["old", "keep"], upstreamGone: ["old"] }),
    busy: false,
    onSave: (models: string[]) => saved.push(models),
    onCancel() {},
  });
  const submit = () => find(dialog(), p => p.onSubmit).props.onSubmit({ preventDefault() {} });
  const input = () => find(dialog(), p => p["aria-label"] === "添加模型").props;
  input().onChange({ currentTarget: { value: "manual" } });
  input().onBlur();
  action(dialog(), "从上游同步").onClick();
  assert.equal(find(dialog(), p => p.type === "submit").props.disabled, true);
  submit();
  assert.deepEqual(saved, []);
  pending.reject(new Error("timeout"));
  await new Promise<void>(resolve => setImmediate(resolve));
  assert.match(text(dialog()), /失效/);
  submit();
  assert.deepEqual(saved, [["old", "keep", "manual"]]);
  find(dialog(), p => p.type === "checkbox").props.onChange();
  submit();
  assert.deepEqual(saved[1], ["keep", "manual"]);
});

test("切换规则或主开关保留意图草稿，保存意图期间继续修改时保留新值", async () => {
  const effects: (() => unknown)[] = [];
  const pending = deferred();
  const saved: any[] = [];
  const ui = gatewayUI(async (_command, args) => {
    if (args.action === "load") return { dynamicRouting: {
      enabled: true,
      intent: { enabled: true, classifierModel: "old" },
      rules: [{ id: "one", name: "one", enabled: true, agents: [], sourceModels: [], condition: { type: "hasImages" }, targetModel: "target" }],
    } };
    saved.push(args.payload.dynamicRouting);
    if (saved.length === 3) return pending.promise;
    return args.payload;
  }, { useEffect: fn => { effects.push(fn); } });
  const panel = ui.mount(ui.DynamicRoutingPanel, { availableModels: [], agents: [] });
  panel();
  effects.splice(0).forEach(run => run());
  const tick = () => new Promise<void>(resolve => setImmediate(resolve));
  await tick();
  const classifier = () => find(panel(), p => p.ariaLabel === "分类器模型").props;
  classifier().onChange("draft");
  action(panel(), "添加意图").onClick();
  for (const label of ["启用规则 one", "启用动态路由"]) {
    find(panel(), p => p.label === label).props.onToggle();
    await tick();
    assert.equal(saved.at(-1).intent.classifierModel, "old");
    assert.equal(classifier().value, "draft");
    assert.ok(find(panel(), p => p["aria-label"] === "意图键"));
  }
  action(panel(), "保存意图配置").onClick();
  assert.equal(saved[2].intent.classifierModel, "draft");
  classifier().onChange("later");
  pending.resolve({ dynamicRouting: saved[2] });
  await tick();
  assert.equal(classifier().value, "later");
});

test("共享供应商顶栏的搜索框和按钮同高、不带按钮自己的上边距", () => {
  assert.match(read("GatewayPage.css"), /\.shell \.gw-provider-search-row \.cx-primary \{\s*margin-top: 0;/);
});

test("Agent 接入的开关在模型下拉之后", () => {
  const agents = read("GatewayAgents.tsx");
  const row = agents.slice(agents.indexOf('className="gw-agent-row cx-row"'));
  assert.ok(row.indexOf("<ModelPicker") < row.indexOf("<Switch"));
});
