import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { providerDraftFromEntry } from "./gateway-model.ts";
import { action, entry, find, gatewayData, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";

function codex(aggregate: boolean) {
  const commands: any[] = [];
  const ui = gatewayUI(async (command, args) => {
    commands.push([command, args]);
    return { status: "ok", message: "" };
  });
  ui.publishGatewayPayload(gatewayData());
  const saved: any[] = [];
  let connects = 0;
  const view = ui.mount(ui.RelayScreen, {
    form: { relayProfiles: [], relayProfilesEnabled: true }, onConnectGateway: () => connects++,
    actions: { showMessage: async () => {}, saveSettingsValue: async (settings: unknown) => saved.push(settings) },
  });
  if (aggregate) {
    const controls = ui.mount(find(view(), p => p.onAggregate))();
    action(ui.mount(find(controls, p => p.onAggregate))(), "聚合").onClick();
    assert.equal(connects, 0);
    const list = ui.mount(find(view(), p => p.mode && p.onAdd))();
    action(list, "切换到聚合").onClick();
    assert.equal(connects, 1);
  }
  action(view(), "添加供应商").onClick();
  const props = find(view(), p => p.onSubmitDraft).props;
  assert.equal(props.scope, "codex");
  const adder = ui.mount(ui.ProviderAdder, props);
  const catalog = () => ui.mount(find(adder(), p => p.onCustom))();
  const custom = () => {
    action(catalog(), "自定义配置").onClick();
    return find(adder(), p => p.form).props;
  };
  return { commands, saved, catalog, custom };
}

test("Codex 直连目录保留 ChatGPT 与 ChatGPT auth.json，隐藏代理登录及全局勾选，取消自定义表单返回目录 (#3936)", async () => {
  const { catalog, custom, commands } = codex(false);
  const direct = catalog();
  assert.doesNotMatch(text(direct), /GitHub Copilot|SuperGrok/);
  assert.match(text(direct), /ChatGPT auth\.json/);
  assert.match(text(direct), /粘贴 auth\.json \/ Token/);
  assert.ok(!nodes(direct).some(n => n.type === "footer"));
  const form = custom();
  assert.equal(form.submitLabel, "添加供应商");
  assert.equal(form.agentPicks, null);
  form.onCancel();
  find(catalog(), p => p.onClick && text(p.children).startsWith("ChatGPT") && !text(p.children).includes("auth.json")).props.onClick();
  assert.equal(commands[0][0], "login_gateway_chatgpt");
});

test("Codex 直连目录点击 ChatGPT auth.json 以及从「Codex 登录身份」直达导入弹窗均可提交 import_gateway_chatgpt_auth_json (#3936)", async () => {
  const commands: any[] = [];
  const ui = gatewayUI(async (command, args) => {
    commands.push([command, args]);
    return { status: "ok", message: "" };
  });
  ui.publishGatewayPayload(gatewayData());
  const view = ui.mount(ui.RelayScreen, {
    form: {
      activeRelayId: "pure-api",
      relayProfiles: [{
        id: "pure-api",
        name: "Pure API",
        relayMode: "pureApi",
        protocol: "responses",
        baseUrl: "https://relay.example/v1",
        apiKey: "sk-test",
        configContents: "",
        authContents: "",
      }],
      relayProfilesEnabled: true,
    },
    actions: { showMessage: async () => {}, saveSettingsValue: async () => ({}) },
  });
  // 从「添加供应商」直连目录点 ChatGPT auth.json
  action(view(), "添加供应商").onClick();
  const catalogProps = find(view(), p => p.onSubmitDraft).props;
  assert.equal(catalogProps.directOnly, true);
  assert.equal(catalogProps.startWith, "catalog");
  const adder = ui.mount(ui.ProviderAdder, catalogProps);
  const catalog = ui.mount(find(adder(), p => p.onCustom))();
  find(catalog, p => p.onClick && text(p.children).includes("ChatGPT auth.json")).props.onClick();
  const pasteDialog = find(adder(), p => p.onSubmit && typeof p.value === "string").props;
  const sample = JSON.stringify({ access_token: "at-sample", refresh_token: "rt-sample", account_id: "acct-sample" });
  pasteDialog.onChange(sample);
  find(adder(), p => p.onSubmit && typeof p.value === "string").props.onSubmit();
  await new Promise<void>(resolve => setImmediate(resolve));
  assert.equal(commands[0][0], "import_gateway_chatgpt_auth_json");
  assert.equal(commands[0][1].authJson, sample);

  // 从「Codex 登录身份」的 onImportAuthJson 回调直接以 paste-auth 模式打开弹窗
  find(view(), p => typeof p.onImportAuthJson === "function").props.onImportAuthJson();
  const directPasteProps = find(view(), p => p.onSubmitDraft).props;
  assert.equal(directPasteProps.startWith, "paste-auth");
  const directAdder = ui.mount(ui.ProviderAdder, directPasteProps);
  assert.ok(find(directAdder(), p => p.onSubmit && typeof p.value === "string"), "startWith=paste-auth 应直接打开粘贴 auth.json 弹窗");

  // Claude Code 直连目录不暴露 ChatGPT auth.json
  const claudeAdder = ui.mount(ui.ProviderAdder, {
    ...catalogProps,
    scope: "claude",
    owner: "claude",
    directOnly: true,
    startWith: "catalog",
  });
  const claudeCatalog = ui.mount(find(claudeAdder(), p => p.onCustom))();
  assert.doesNotMatch(text(claudeCatalog), /ChatGPT auth\.json/);
});

test("空池切到聚合后自定义供应商写入共享池；直连按协议决定落点", async () => {
  for (const [aggregate, protocol, shared] of [[true, "responses", true], [false, "responses", false], [false, "anthropicMessages", true]] as const) {
    const { catalog, custom, commands, saved } = codex(aggregate);
    if (aggregate) assert.match(text(catalog()), /GitHub Copilot/);
    const draft = providerDraftFromEntry(entry("custom", { protocol }));
    const form = custom();
    assert.equal(form.codexDirect, !aggregate);
    form.onSubmit({ ...draft, keys: "fake", localCompactionPromptAtEnd: true, maxOutputTokens: "8192" });
    await new Promise<void>(resolve => setImmediate(resolve));
    const creates = commands.filter(([name]) => name === "create_gateway_provider");
    if (shared) {
      assert.equal(saved.length, 0);
      assert.equal(creates.length, 1);
      assert.equal(creates[0][1].input.protocol, protocol);
      assert.equal(creates[0][1].input.maxOutputTokens, 8192);
      assert.equal(creates[0][1].source, "custom");
    } else {
      assert.equal(creates.length, 0);
      assert.equal(saved[0].relayProfiles.at(-1).name, "custom");
      assert.equal(saved[0].relayProfiles.at(-1).localCompactionPromptAtEnd, true);
      assert.equal(saved[0].relayProfiles.at(-1).anthropicMaxTokens, 8192);
    }
  }
});

test("Codex 与 Claude 只在 Key 冷却或供应商熔断时提供重置，命令指向所选供应商", () => {
  const calls: unknown[] = [];
  const ui = gatewayUI(async (cmd, args) => { calls.push([cmd, args]); return { status: "ok" }; });
  const data = gatewayData(entry("good"), entry("cooling"), entry("broken"));
  data.health.keys.push({ relayId: "cooling", keyId: "k", state: "cooling", remainingMs: 5000 });
  data.health.providers.push({ relayId: "broken", breakerOpen: true, remainingMs: null, consecutiveErrors: 3 });
  ui.publishGatewayPayload(data);
  const codex = ui.mount(ui.RelayScreen, { form: { relayProfiles: [], relayProfilesEnabled: true }, actions: {} });
  find(codex(), p => p.onAggregate).props.onAggregate();
  const list = ui.mount(find(codex(), p => p.mode && p.onAdd))();
  for (const page of [list, ui.mount(ui.ClaudeProviders)()]) {
    const { items, renderRow } = find(page, p => p.renderRow).props;
    const buttons = nodes(items.map((item: unknown) => renderRow(item))).filter(n => n.props.title === "重置 Key 状态");
    calls.length = 0;
    for (const button of buttons) button.props.onClick();
    assert.deepEqual(calls, ["cooling", "broken"].map(relayId => ["reset_gateway_key_health", { relayId }]));
  }
});

test("官方直连缺少配置时补建，切换未成功不能继续写登录身份", () => {
  // 该流程是 App 内部闭包，保留预演和身份写入之间的安全边界。
  const app = readFileSync(new URL("./App.tsx", import.meta.url), "utf8");
  const flow = app.slice(app.indexOf("const switchChatgptDirect"), app.indexOf("const codexToolEntry"));
  assert.match(flow, /needsDirectProvider[\s\S]*?"save_settings"[\s\S]*?"preview_gateway_disconnect"/);
  assert.match(flow, /const switched = await switchRelayProfile\([\s\S]*?if \(!switched\) return;[\s\S]*?"set_codex_login_identity"/);
});
