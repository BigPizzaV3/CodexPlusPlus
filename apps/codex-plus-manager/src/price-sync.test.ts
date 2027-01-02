import assert from "node:assert/strict";
import test from "node:test";
import { action, entry, find, gatewayData, gatewayUI, nodes, text } from "./gateway-ui.test-helper.ts";

const price = { currency: "USD", input: 2, cachedInput: 1, output: 4 };
const provider = entry("priced", { price, modelPrices: { m: { ...price, input: 3 } }, proxy: "direct" });

function details(selected = provider) {
  const ui = gatewayUI();
  const calls: unknown[] = [];
  const run = async (_key: string, command: string, args: unknown) => calls.push([command, args]);
  const view = ui.mount(ui.ProvidersView, { payload: gatewayData(selected), busy: null, run });
  const row = () => find(view(), p => p.entry === selected);
  row().props.onToggleExpand();
  const render = ui.mount(row());
  const edit = (label: string) => {
    action(render(), label).onClick();
    const dialog = ui.mount(find(render(), p => p.section && p.onSave));
    const submit = () => find(dialog(), p => p.onSubmit).props.onSubmit({ preventDefault() {} });
    return { dialog, submit };
  };
  return { render, edit, calls };
}

test("详情行一键同步当前供应商的价格，无需打开编辑弹窗", () => {
  const { render, calls } = details();
  action(render(), "同步").onClick();
  assert.deepEqual(calls, [["sync_gateway_provider_prices", { id: provider.id }]]);
  assert.ok(!nodes(render()).some(n => n.props.section === "price"));
});

test("修改单个模型的价格保留兜底价格和直连代理设置", () => {
  const { render, edit, calls } = details();
  assert.match(text(render()), /不使用代理（直连）/);
  const { dialog, submit } = edit("编辑价格");
  find(dialog(), p => p.onChangeRow).props.onChangeRow("m", { input: "7.5" });
  submit();
  assert.deepEqual(calls, [["save_gateway_provider_extras", {
    id: provider.id, price, modelPrices: { m: { ...price, input: 7.5 } },
  }]]);
});

test("档案接管时详情只展示生效代理的公开地址，保存价格不提交任何代理", () => {
  const { render, edit, calls } = details({
    ...provider, proxy: "http://a.test:8080", proxyProfileId: "b",
    effectiveProxy: "socks5h://fixture:masked%40value@b.test:1080",
  });
  assert.match(text(render()), /socks5h:\/\/b\.test:1080/);
  assert.doesNotMatch(text(render()), /fixture|masked|a\.test/);
  const { dialog, submit } = edit("编辑价格");
  find(dialog(), p => p.onChangeRow).props.onChangeRow("m", { input: "5" });
  submit();
  assert.deepEqual(calls, [["save_gateway_provider_extras", {
    id: provider.id, price, modelPrices: { m: { ...price, input: 5 } },
  }]]);
});

test("没有命名档案时也可以取消直连接管，保留原独立代理", () => {
  const { render, edit, calls } = details({
    ...provider, proxy: "http://a.test:8080", proxyProfileId: "direct", effectiveProxy: "direct",
  });
  assert.match(text(render()), /不使用代理（直连）/);
  const { dialog, submit } = edit("编辑代理");
  const fields = find(dialog(), p => p.onChangeMode).props;
  assert.equal(fields.proxy, "http://a.test:8080");
  fields.onChangeProxyProfile("");
  submit();
  assert.deepEqual(calls, [["set_gateway_provider_proxy_profile", { id: provider.id, profileId: "" }]]);
});

test("代理三种模式分别保存，非法自定义地址拒绝提交，价格不变", () => {
  for (const [mode, expected] of [["custom", "http://localhost:8888"], ["system", ""], ["direct", "direct"]]) {
    const { edit, calls } = details();
    const { dialog, submit } = edit("编辑代理");
    const fields = () => find(dialog(), p => p.onChangeMode).props;
    assert.equal(fields().mode, "direct");
    assert.equal(fields().proxy, "");
    fields().onChangeMode("custom");
    fields().onChangeProxy("bad-address");
    submit();
    assert.deepEqual(calls, []);
    fields().onChangeProxy(" http://localhost:8888 ");
    fields().onChangeMode(mode);
    submit();
    assert.deepEqual(calls, [["save_gateway_provider_extras", { id: provider.id, price, modelPrices: null, proxy: expected }]]);
  }
});
