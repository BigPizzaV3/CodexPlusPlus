import assert from "node:assert/strict";
import test from "node:test";
import { action, entry, find, gatewayData, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";

test("Codex 连接方式是互斥单选，直连列表只为需要本地转发的供应商标注依赖", () => {
  const ui = gatewayUI();
  const relayProfiles = ["responses", "chatCompletions"].map(protocol => ({
    id: protocol, name: protocol, protocol, relayMode: "pureApi", baseUrl: "https://example.test",
    configContents: "", authContents: "", apiKey: "fake", model: "m",
  }));
  const view = ui.mount(ui.RelayScreen, { form: { relayProfiles, relayProfilesEnabled: true, activeRelayId: "responses" }, actions: {} });
  const controls = ui.mount(find(view(), p => p.onAggregate))();
  const mode = ui.mount(find(controls, p => p.onAggregate))();
  assert.equal(find(mode, p => p.role === "radiogroup").props["aria-label"], "Codex 的连接方式");
  assert.equal(nodes(mode).filter(n => n.props.role === "radio").length, 2);
  assert.equal(action(mode, "直连")["aria-checked"], true);
  assert.equal(action(mode, "聚合")["aria-checked"], false);
  const list = ui.mount(find(view(), p => p.onAdd && p.mode))();
  const { items, renderRow } = find(list, p => p.renderRow).props;
  const marked = items.filter((item: any) => text(renderRow(item).props.badges).includes("需 Codex++"));
  assert.deepEqual(marked.map((item: any) => item.profile.protocol), ["chatCompletions"]);
});

function claude(connected: boolean, canDisconnect = true) {
  const commands: unknown[] = [];
  const ui = gatewayUI(async (command, args) => {
    commands.push([command, args]);
    return { status: "ok", message: "", preview: { previewToken: "preview", canDisconnect } };
  });
  const api = entry("target", { protocol: "anthropicMessages" });
  const payload = gatewayData(api, entry("wrong-protocol"), { ...api, id: "empty", baseUrl: " " },
    { ...api, id: "suffix", baseUrl: "https://example.test/#" }, { ...api, id: "account", account: "chatgpt" });
  payload.agents.push({ agent: "claude", name: "Claude Code", enabled: connected, requiresDisconnectPreview: connected,
    baseUrl: "", defaultModel: "m", models: ["m"] });
  ui.publishGatewayPayload(payload);
  const view = ui.mount(ui.ClaudeProviders, { notify: async () => {} });
  const mode = () => ui.mount(find(view(), p => p.onDirect))();
  return { ui, commands, view, mode };
}

test("Claude Desktop 始终聚合，Claude Code 直连只允许有可用地址的 Anthropic API 供应商", () => {
  const { ui, commands, view, mode } = claude(false);
  const desktop = ui.mount(ui.ClaudeProviders, { agent: "claude-desktop" })();
  assert.ok(!nodes(desktop).some(n => n.props.onDirect));
  assert.equal(action(mode(), "直连")["aria-checked"], true);
  const choices = nodes(view()).filter(n => n.props.onClick && text(n) === "使用");
  assert.equal(choices.length, 1);
  choices[0].props.onClick();
  assert.deepEqual(commands, [["use_claude_code_pool_provider", { id: "target" }]]);
});

test("从聚合切到直连视图不改配置，选择供应商时必须使用获准的断开预览", async () => {
  for (const allowed of [true, false]) {
    const { commands, view, mode } = claude(true, allowed);
    assert.equal(action(mode(), "聚合")["aria-checked"], true);
    action(mode(), "直连").onClick();
    assert.deepEqual(commands, []);
    action(view(), "使用").onClick();
    await new Promise<void>(resolve => setImmediate(resolve));
    const preview = ["preview_gateway_disconnect", { agent: "claude" }];
    const apply = ["use_claude_code_pool_provider", { id: "target", previewToken: "preview" }];
    if (allowed) assert.deepEqual(commands, [preview, apply]);
    else {
      assert.deepEqual(commands, [preview]);
      await find(view(), p => p.onApply).props.onApply("confirmed");
      assert.deepEqual(commands[1], ["use_claude_code_pool_provider", { id: "target", previewToken: "confirmed" }]);
    }
  }
});
