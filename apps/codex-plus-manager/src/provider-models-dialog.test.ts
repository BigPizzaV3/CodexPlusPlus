import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { action, entry, find, gatewayData, gatewayUI, text } from "./gateway-ui.test-helper.ts";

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

function providerEdit(kind: "edit" | "windows" | "reasoning" | "price", invoke?: Parameters<typeof gatewayUI>[0]) {
  const ui = gatewayUI(invoke);
  const initial = entry("fixture", {
    models: ["a", "b"], defaultModel: "a", modelWindows: { a: 10000 },
    price: { currency: "CNY", input: 2, cachedInput: 1, output: 3, fastMultiplier: 2 },
  });
  const writes: { command: string; args: any }[] = [];
  const props = {
    payload: gatewayData(initial), dialog: { id: initial.id, kind, syncOnOpen: true }, busy: null,
    onClose() {},
    run: async (_key: string, command: string, args: unknown) => {
      writes.push({ command, args });
      return true;
    },
  };
  const host = ui.mount(ui.PoolProviderEditHost, props);
  const child = () => find(host(), p => p.onCancel && (p.onSave || p.onSubmit));
  const dialogProps = { ...child().props };
  const dialog = ui.mount(child().type, dialogProps);
  const refresh = (patch: Partial<typeof initial>) => {
    props.payload = gatewayData({ ...initial, ...patch });
    Object.assign(dialogProps, child().props);
  };
  const submit = () => find(dialog(), p => p.onSubmit).props.onSubmit({ preventDefault() {} });
  return { ui, dialog, refresh, submit, initial, writes };
}

test("常规页改名跟随当前模型和默认值，并保留其它模型的 Fast 倍率", () => {
  const { dialog, refresh, submit, initial, writes } = providerEdit("edit");
  find(dialog(), p => p.value === initial.name).props.onChange({ currentTarget: { value: "renamed" } });
  refresh({ models: ["b", "parallel"], defaultModel: "parallel" });
  submit();
  const [{ command, args: { input, original } }] = writes;
  assert.equal(command, "update_gateway_provider");
  assert.equal(input.name, "renamed");
  assert.equal(input.modelList, "b\nparallel");
  assert.equal(input.model, "parallel");
  assert.equal(input.price.fastMultiplier, 2);
  assert.deepEqual(input.price, original.price);
  assert.equal(input.modelList, original.modelList);
  assert.equal(input.model, original.model);
  assert.equal(input.modelPrices, undefined);
});

test("常规页换站点后再次拉取失败，保存不会带入第一次勾选的模型", async () => {
  const { ui, dialog, submit, initial, writes } = providerEdit("edit", async (command, args) => {
    assert.equal(command, "fetch_provider_models");
    if (args.baseUrl === initial.baseUrl) return { status: "ok", models: ["a", "b", "first-only"] };
    return { status: "failed", message: "fixture failure" };
  });
  const fetch = async () => {
    action(dialog(), "从上游获取").onClick();
    await new Promise<void>(resolve => setImmediate(resolve));
  };
  await fetch();
  const picker = ui.mount(find(dialog(), p => p.picker));
  action(picker(), "全选新增").onClick();
  find(dialog(), p => p.value === initial.baseUrl).props.onChange({ currentTarget: { value: "https://second.invalid" } });
  await fetch();
  assert.match(text(dialog()), /fixture failure/);
  submit();
  assert.equal(writes[0].args.input.baseUrl, "https://second.invalid");
  assert.equal(writes[0].args.input.modelList, "a\nb");
});

test("窗口页提交改过的压缩阈值，跟随其它列的更新并拦截同行同列的冲突", () => {
  for (const conflict of [false, true]) {
    const { dialog, refresh, submit, writes } = providerEdit("windows");
    const percent = () => find(dialog(), p => p["aria-label"] === "自动压缩阈值").props;
    percent().onChange({ currentTarget: { value: "80" } });
    refresh({
      models: ["a", "b", "parallel"], modelWindows: { a: 20000, parallel: 30000 }, modelMaxOutputTokens: { a: 5000 },
      autoCompact: { models: conflict ? { a: 75 } : { b: 75 }, fallback: 90 },
    });
    assert.equal(percent().value, "80");
    submit();
    if (conflict) {
      assert.match(text(dialog()), /设置版本已变化/);
      assert.equal(writes.length, 0);
    } else {
      assert.equal(writes.length, 1);
      const [{ command, args }] = writes;
      assert.equal(command, "save_gateway_provider_windows");
      assert.deepEqual(args.windows, { a: 20000, parallel: 30000 });
      assert.deepEqual(args.original.windows, args.windows);
      assert.deepEqual(args.autoCompact, { models: { a: 80, b: 75 }, fallback: 90 });
      assert.deepEqual(args.maxOutputTokens.models, { a: 5000 });
    }
  }
});

test("等待公开资料期间改过的窗口和价格保留，只填写同一站点未动的行", async () => {
  for (const kind of ["windows", "price"] as const) {
    const pending = deferred();
    const { ui, dialog, submit, writes, initial } = providerEdit(kind, () => pending.promise);
    const fields = () => find(dialog(), p => p.onApplyMatches);
    const props = kind === "price" ? { ...fields().props } : {};
    const render = kind === "price" ? ui.mount(fields().type, props) : dialog;
    action(render(), kind === "windows" ? "按公开资料填写" : "按公开价格填写").onClick();
    const label = kind === "windows" ? "上下文窗口" : "输入";
    find(render(), p => p["aria-label"] === label).props.onChange({ currentTarget: { value: "64000" } });
    if (kind === "price") Object.assign(props, fields().props);
    render();
    const price = { currency: "USD", input: 1, cachedInput: 0, output: 2, context: 128000 };
    pending.resolve({ status: "ok", prices: initial.models.map(model => ({ model, price })) });
    await new Promise<void>(resolve => setImmediate(resolve));
    submit();
    const [{ args }] = writes;
    if (kind === "windows") {
      assert.deepEqual(args.windows, { a: 64000, b: 128000 });
    } else {
      assert.deepEqual(args.modelPrices.a, { currency: "CNY", input: 64000, cachedInput: 0, output: 0 });
      assert.deepEqual(args.modelPrices.b, { currency: "USD", input: 1, cachedInput: 0, output: 2 });
      assert.deepEqual(args.price, initial.price);
    }
  }
});

test("从上游填入后改默认思考等级只发一次命令，手动选择和自动都优先", () => {
  for (const desired of ["low", "", "high"]) {
    const { dialog, submit, writes } = providerEdit("reasoning");
    const suggestion = { model: "a", levels: ["low", "high"], defaultLevel: "high" };
    find(dialog(), p => p.onFill).props.onFill({ reasoning: [suggestion] }, new Set(["a"]));
    const selection = () => find(dialog(), p => p.label === "默认等级").props;
    assert.equal(selection().value, "high");
    selection().onChange(desired);
    submit();
    assert.equal(writes.length, 1);
    const [{ command, args }] = writes;
    assert.equal(command, "save_gateway_provider_metadata");
    assert.equal(JSON.parse(args.modelMetadata).a.default_reasoning_level ?? "", desired);
    assert.deepEqual(args.synced, desired === "high" ? [suggestion] : []);
    assert.equal(args.original, "");
  }
});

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
