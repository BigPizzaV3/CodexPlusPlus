import assert from "node:assert/strict";
import test from "node:test";
import { entry, find, gatewayData, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";
import type { CredentialSettings, CredentialView } from "./gateway-model.ts";
import type { CredentialChanges } from "./ProviderCredentialsDialog.tsx";

function account(id: string, revision: string, settings: CredentialSettings = {}): CredentialView {
  return { id, revision, settings, label: revision, kind: "account", plan: "" };
}

function row(tree: any, id: string) {
  return find(tree, props => props.id === id && props.draggable !== undefined).props;
}

function fields(tree: any, id: string) {
  return row(tree, id).children(null);
}

function submit(tree: any) {
  find(tree, props => props.onSubmit).props.onSubmit({ preventDefault() {} });
}

test("移除主账号后不沿用旧槽位的草稿、展开状态或排序", () => {
  const ui = gatewayUI();
  const restricted = { disabled: true, weight: 3, models: ["m1"], usedPercentLimit: 80 };
  const other = account("third", "carol");
  const props = {
    entry: entry("copilot", {
      account: "copilot",
      credentials: [account("primary", "alice"), account("second", "bob", restricted), other],
    }),
    onSave: () => assert.fail("过期草稿不应触发保存"),
  };
  const render = ui.mount(ui.ProviderCredentialsDialog, props);
  find(fields(render(), "primary"), p => p["aria-expanded"] === false).props.onClick();
  find(fields(render(), "primary"), p => p.placeholder === "全部模型").props.onChange({ currentTarget: { value: "old" } });
  find(render(), p => p.role === "radio" && text(p.children).startsWith("轮换")).props.onClick();
  find(render(), p => p.onDragEnd).props.onDragEnd({ active: { id: "third" }, over: { id: "primary" } });
  assert.equal(find(render(), p => p.type === "submit").props.disabled, false);
  props.entry.credentials = [account("primary", "bob-promoted", restricted), other];
  const next = render();
  assert.equal(row(next, "primary").open, false);
  assert.equal(row(next, "primary").off, true);
  assert.match(text(find(next, p => p.role === "radio" && p["aria-checked"])), /跟随全局/);
  assert.deepEqual(find(next, p => p.items).props.items, ["primary", "third"]);
  assert.match(text(fields(next, "primary")), /bob-promoted.*m1.*80%/);
  assert.equal(find(next, p => p.type === "submit").props.disabled, true);
  submit(next);
});

test("更新列表后只保留身份和设置都没变化的账号草稿", () => {
  const ui = gatewayUI();
  const saved: CredentialChanges[] = [];
  const other = account("third", "carol", { models: ["m2"] });
  const props = {
    entry: entry("copilot", {
      account: "copilot",
      credentials: [account("primary", "alice"), account("second", "bob"), other],
    }),
    onSave: (changes: CredentialChanges) => saved.push(changes),
  };
  const render = ui.mount(ui.ProviderCredentialsDialog, props);
  find(fields(render(), "third"), p => p.onToggle).props.onToggle();
  props.entry.credentials = [account("primary", "bob-promoted", { models: ["m1"] }), other];
  submit(render());
  assert.equal(saved.length, 1);
  assert.deepEqual(saved[0].expected, ["bob-promoted", "carol"]);
  assert.deepEqual(Object.keys(saved[0].settings), ["third"]);
  assert.equal(saved[0].settings.third.disabled, true);
  assert.deepEqual(saved[0].settings.third.models, ["m2"]);
  props.entry.credentials[1] = { ...other, revision: "new-login" };
  assert.equal(row(render(), "third").off, false);
  submit(render());
  assert.equal(saved.length, 1);
});

test("只剩一个账号时仍能撤销它的停用草稿并保存模型设置", () => {
  const ui = gatewayUI();
  const remaining = account("primary", "alice");
  const provider = entry("copilot", {
    account: "copilot",
    credentials: [remaining, account("second", "bob")],
  });
  const saved: CredentialChanges[] = [];
  const render = ui.mount(ui.ProviderCredentialsDialog, {
    entry: provider,
    onSave: (changes: CredentialChanges) => saved.push(changes),
  });
  find(fields(render(), "primary"), p => p.onToggle).props.onToggle();
  provider.credentials = [remaining];
  assert.equal(find(render(), p => p.type === "submit").props.disabled, true);
  find(fields(render(), "primary"), p => p.onToggle).props.onToggle();
  find(fields(render(), "primary"), p => p["aria-expanded"] === false).props.onClick();
  find(fields(render(), "primary"), p => p.placeholder === "全部模型").props.onChange({ currentTarget: { value: "m1" } });
  submit(render());
  assert.equal(saved.length, 1);
  assert.deepEqual(saved[0].expected, ["alice"]);
  assert.deepEqual(saved[0].settings.primary.models, ["m1"]);
  assert.equal(saved[0].settings.primary.disabled, false);
});

test("卡片重新登录只对所选订阅发起一次定向登录", async () => {
  const ui = gatewayUI(undefined, { useEffect: effect => { effect(); } });
  const provider = entry("selected", { account: "chatgpt" });
  const calls: unknown[] = [];
  let finished = 0;
  const host = ui.mount(ui.ProviderCredentialsHost, {
    openId: null, reloginId: provider.id,
    payload: gatewayData(entry("other", { account: "chatgpt" }), provider),
    notify: () => {}, onClose: () => {}, onReloginDone: () => { finished++; },
    run: async (_key: string, command: string, args: unknown) => {
      calls.push([command, args]);
      return true;
    },
  });
  host();
  host();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(calls, [["login_gateway_chatgpt", { skipAgents: undefined, providerId: "selected", relogin: true }]]);
  assert.equal(finished, 1);
});

test("换唯一启用账号、分配方式和顺序只提交一次，并带上原列表的版本", async () => {
  const ui = gatewayUI();
  const provider = entry("copilot", {
    account: "copilot",
    credentials: [account("primary", "alice"), account("second", "bob", { disabled: true })],
  });
  const calls: Array<{ command: string; args: { id: string; changes: CredentialChanges } }> = [];
  let closed = false;
  const host = ui.mount(ui.ProviderCredentialsHost, {
    openId: provider.id,
    payload: gatewayData(provider),
    onClose: () => { closed = true; },
    run: async (_key: string, command: string, args: typeof calls[number]["args"]) => {
      calls.push({ command, args });
      return true;
    },
  });
  const render = ui.mount(find(host(), p => p.entry && p.onSave));
  for (const id of ["second", "primary"]) find(fields(render(), id), p => p.onToggle).props.onToggle();
  find(render(), p => p.role === "radio" && text(p.children).startsWith("轮换")).props.onClick();
  find(render(), p => p.onDragEnd).props.onDragEnd({ active: { id: "second" }, over: { id: "primary" } });
  submit(render());
  await Promise.resolve();
  assert.equal(closed, true);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].command, "save_gateway_credentials");
  assert.equal(calls[0].args.id, provider.id);
  const { expected, settings, rotation, order } = calls[0].args.changes;
  assert.deepEqual(expected, ["alice", "bob"]);
  assert.deepEqual(order, ["second", "primary"]);
  assert.equal(rotation, "rotate");
  assert.equal(settings.primary.disabled, true);
  assert.equal(settings.second.disabled, false);
});

test("剩余单个 Key 或账号时仍可清除已有约束，隐藏轮换、拖动和移除", () => {
  const ui = gatewayUI();
  for (const kind of ["account", "key"] as const) {
    const item = account("primary", "remaining", { weight: 3, models: ["m1"], usedPercentLimit: 80 });
    item.kind = kind;
    const provider = entry("single", { account: kind === "account" ? "copilot" : undefined, credentials: [item] });
    assert.equal(ui.hasCredentialSettings(provider), true);
    const saved: CredentialChanges[] = [];
    const render = ui.mount(ui.ProviderCredentialsDialog, {
      entry: provider,
      onSave: (changes: CredentialChanges) => saved.push(changes),
      onRemoveAccount: () => assert.fail(),
    });
    assert.equal(row(render(), "primary").draggable, false);
    assert.equal(nodes(render()).some(node => node.props.role === "radiogroup"), false);
    find(fields(render(), "primary"), p => p["aria-expanded"] === false).props.onClick();
    assert.doesNotMatch(text(fields(render(), "primary")), /移除这个账号/);
    for (const placeholder of ["1", "全部模型", "不限"]) {
      find(fields(render(), "primary"), p => p.placeholder === placeholder).props.onChange({ currentTarget: { value: "" } });
    }
    submit(render());
    assert.equal(saved.length, 1);
    assert.deepEqual(saved[0].settings.primary, { disabled: false, models: [], weight: null, usedPercentLimit: null });
    item.settings = {};
    assert.equal(ui.hasCredentialSettings(provider), kind === "account");
  }
});
