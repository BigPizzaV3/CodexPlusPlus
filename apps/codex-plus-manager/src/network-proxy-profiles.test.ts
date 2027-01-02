import assert from "node:assert/strict";
import test from "node:test";
import { action, find, gatewayData, gatewayUI, text } from "./gateway-ui.test-helper.ts";

const profile = { id: "p", name: "P", url: "http://proxy.test:3128", noProxy: ".internal.test" };

function setup(fail = false) {
  const calls: { command: string; args: any }[] = [];
  const initial = {
    ...gatewayData(), proxyProfiles: [profile], showProxyMiddleware: true,
    outboundProxy: { dreamSkinCommunity: { profileId: "p" }, pluginGit: { profileId: "p" }, pluginGitToken: "never" },
  };
  const ui = gatewayUI(async (command, args) => {
    calls.push({ command, args });
    return fail ? { status: "failed", message: "保存失败" } : {
      ...initial, status: "ok", proxyProfiles: args.profiles, outboundProxy: args.outbound,
    };
  });
  ui.publishGatewayPayload(initial);
  const view = ui.mount(ui.GatewayProxyProfiles, { inline: true });
  const select = (label: string) => find(view(), p => p.ariaLabel === label).props;
  const save = async () => {
    action(view(), "保存").onClick();
    await new Promise(resolve => setImmediate(resolve));
  };
  return { calls, view, select, save, current: () => ui.getGatewayState().payload };
}

test("删除共用档案时两个选择器和提交同时清空，保存仅发一条命令", async () => {
  const { calls, view, select, save, current } = setup();
  action(view(), "删除").onClick();
  for (const label of ["Dream Skin 社区的代理", "插件 Git 的代理"]) {
    assert.equal(select(label).value, "");
    assert.deepEqual(select(label).options.map((o: { value: string }) => o.value), ["", "direct"]);
  }
  await save();
  assert.deepEqual(calls, [{ command: "save_gateway_proxy_settings", args: {
    profiles: [], outbound: {
      dreamSkinCommunity: { profileId: "" }, pluginGit: { profileId: "" }, pluginGitToken: "never",
    },
  } }]);
  assert.deepEqual(current().proxyProfiles, []);
  assert.equal(current().outboundProxy.pluginGit.profileId, "");
});

test("新增档案首次保存前可接线，删除旧档案保留其他选择", async () => {
  const { calls, view, select, save } = setup();
  action(view(), "添加代理档案").onClick();
  find(view(), p => p["aria-label"] === "新代理 的代理地址").props.onChange({ currentTarget: { value: "https://new.test" } });
  const git = select("插件 Git 的代理");
  const added = git.options.at(-1).value;
  assert.ok(added && added !== "p");
  git.onChange(added);
  select("Dream Skin 社区的代理").onChange("direct");
  action(view(), "删除").onClick();
  await save();
  assert.equal(calls.length, 1);
  assert.equal(calls[0].args.profiles[0].id, added);
  assert.equal(calls[0].args.outbound.pluginGit.profileId, added);
  assert.equal(calls[0].args.outbound.dreamSkinCommunity.profileId, "direct");
});

test("保存失败时保留未保存的修改，不发布部分状态", async () => {
  const { calls, view, select, save, current } = setup(true);
  action(view(), "删除").onClick();
  await save();
  assert.equal(calls.length, 1);
  assert.match(text(view()), /保存失败/);
  assert.equal(action(view(), "保存").disabled, false);
  assert.equal(select("插件 Git 的代理").value, "");
  assert.deepEqual(current().proxyProfiles, [profile]);
  assert.equal(current().outboundProxy.pluginGit.profileId, "p");
});
