import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { readAppSource } from "./app-source.test-helper.ts";
import { groupMemberDropOrder, groupMemberKeys, orderGroupMembers, type GroupMode } from "./gateway-model.ts";

const read = (name: string) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");


test("总览「最近请求」是真实请求列表，对得上路由记录的那条可展开看这次怎么走的，右上角去请求日志", () => {
  const hub = read("HubOverview.tsx");
  assert.match(hub, /title=\{t\("最近请求"\)\}/);
  assert.match(hub, /onNavigate\("requestLog"\)/);
  assert.doesNotMatch(hub, /gatewayRouting/);
  assert.match(hub, /useRequestFlow\(FLOW_REFRESH_MS\)/);
  assert.match(hub, /<FlowRequestRow entry=\{entry\} payload=\{payload\} \/>/);
  assert.match(hub, /routeNarrative\(agent, record, payload\)/);
});

test("界面不再出现「路由组」，统一叫模型组", () => {
  for (const name of ["GatewayPage.tsx", "GatewayAgents.tsx", "HubOverview.tsx", "gateway-model.ts"]) {
    assert.doesNotMatch(read(name), /"[^"\n]*路由组[^"\n]*"/, name);
  }
});



test("路由页：「我的组」和「自动组」两段卡片，卡片上直接改路由方式、会话固定、隐藏成员，手动模式点成员锁定", () => {
  const page = read("GatewayPage.tsx");
  assert.match(readAppSource(), /id: "gatewayRouting", get label\(\) \{ return t\("路由"\); \}/);
  assert.doesNotMatch(page, /RouteDiagram|RouteCard|routeNarrative|DispatchTable|<ModelMatrix/);
  assert.match(page, /\{t\("我的组"\)\}/);
  assert.match(page, /\{t\("自动组"\)\}/);
  // 路由组按 Agent 各自一份（#2972）：改的是当前选中的 Agent 那份。
  assert.match(page, /"save_gateway_group_settings", \{\s*settings: \{ id, \.\.\.patch \},\s*agent,\s*\}/);
  assert.match(page, /onChange=\{\(patch\) => saveMine\(group\.id, patch\)\}/);
  assert.match(page, /"save_gateway_auto_group_settings", \{\s*model: group\.name,\s*settings: patch,/);
  assert.match(page, /onPick=\{\(\) => onChange\(\{ pick: member\.model \}\)\}/);
  // 隐藏成员在组卡片标题行的三点菜单里（打勾项），卡片不再有底栏。
  assert.match(page, /<MenuItem checked=\{group\.hideMembers === true\} disabled=\{disabled\} onClick=\{\(\) => onChange\(\{ hideMembers: !group\.hideMembers \}\)\}>/);
  assert.doesNotMatch(page, /gw-route-group-foot/);
  // 编辑器不管隐藏成员与手动选中：保存时沿用卡片上的。
  assert.match(page, /hideMembers: previous\?\.hideMembers \?\? false, pick: previous\?\.pick \?\? ""/);
});

test("模型组仅在依次和轮换模式提交有效移位", () => {
  const members = ["a/model", "b/model", "c/model"].map((model) => ({ model, weight: 1 }));
  for (const mode of ["inOrder", "rotate"] as const) {
    assert.deepEqual(groupMemberDropOrder({ mode, members }, "c/model", "a/model"), ["c/model", "a/model", "b/model"]);
  }
  for (const mode of ["weighted", "usage", "fast", "manual"] satisfies GroupMode[]) {
    assert.equal(groupMemberDropOrder({ mode, members }, "c/model", "a/model"), null);
  }
  const group = { mode: "inOrder", members } as const;
  for (const over of [null, "a/model", "another/model"]) {
    assert.equal(groupMemberDropOrder(group, "a/model", over), null);
  }
  assert.equal(groupMemberDropOrder({ ...group, members: members.slice(0, 1) }, "a/model", "b/model"), null);
  assert.deepEqual(members.map((member) => member.model), ["a/model", "b/model", "c/model"]);

  // 旧数据里重复的成员：标识不撞，按出现次数移位和对回成员。
  const duplicated = [{ model: "a/model", weight: 1 }, { model: "b/model", weight: 1 }, { model: "a/model", weight: 2 }];
  const keys = groupMemberKeys(duplicated);
  assert.equal(new Set(keys).size, 3);
  assert.equal(keys[0], "a/model");
  assert.deepEqual(groupMemberDropOrder({ mode: "inOrder", members: duplicated }, keys[2], keys[0]), ["a/model", "a/model", "b/model"]);
  assert.deepEqual(orderGroupMembers(duplicated, ["b/model", "a/model", "a/model"])?.map((member) => member.weight), [1, 1, 2]);
  assert.equal(orderGroupMembers(duplicated, ["b/model", "a/model", "c/model"]), null);

  const page = read("GatewayPage.tsx");
  assert.match(page, /onReorder=\{\(models\) => run\([^,]+, "reorder_gateway_group_members", \{ id: group\.id, models, agent \}/);
  assert.match(page, /onReorder=\{\(models\) => run\([^,]+, "reorder_gateway_auto_group_members", \{ model: group\.name, models \}/);
  assert.doesNotMatch(page, /preserveMemberOrder/);
  assert.match(page, /key=\{memberKeys\[index\]\}/);
  assert.match(page, /<SortableContext items=\{memberKeys\}/);
  assert.match(page, /"save_gateway_auto_group", \{ model: group\.name, settings: \{\} \}, t\("恢复默认"\)/);
});

test("本地服务的顺序：总览 → 服务与接入 → 路由（不再单独放供应商或设置页）；共享供应商代码里没有「按模型」矩阵", () => {
  const app = readAppSource();
  assert.match(app, /const gatewayNavigationRoutes: Route\[\] = \["hub", "gateway", "gatewayRouting"\];/);
  const providers = read("GatewayProviders.tsx");
  assert.doesNotMatch(providers, /<ModelMatrix\s|t\("按模型"\)/);
  assert.match(providers, /placeholder=\{t\("查找供应商"\)\}/);
  assert.match(read("GatewayAgents.tsx"), /section\.key === "group" && nav\.openModelGroups \?/);
});

test("模型组编辑器有「图像输入」下拉（#3150）：跟随默认 / 组内成员 / 从池里另选，保存时带上 imageInputModel", () => {
  const page = read("GatewayPage.tsx");
  assert.match(page, /<span>\{t\("图像输入"\)\}<\/span>/);
  assert.match(page, /\{ value: "", label: t\("跟随默认"\), hint: t\("图片能力取各成员的交集"\) \}/);
  assert.match(page, /listed\.map\(\(member\) => option\(member\.model, t\("组内成员"\)\)\)/);
  assert.match(page, /if \(value === IMAGE_INPUT_PICK\) setPickingImage\(true\);/);
  assert.match(page, /onSave\(\{ id: group\?\.id \?\? "", name: name\.trim\(\), mode, sticky, members, imageInputModel, sharedWith: owner\?\.sharedFrom \? sharedWith : undefined \}\)/);
  assert.match(page, /"save_gateway_group", \{ group, agent, original: previous \}, t\("保存组"\)/);
  assert.match(read("gateway-model.ts"), /imageInputModel\?: string;/);
  const en = read("i18n-en.ts");
  for (const key of ["图像输入", "跟随默认", "选择其他模型…", "请求里带图片时改发给 {0}"]) assert.ok(en.includes(`"${key}":`), key);
});

test("自动组切换到按权重后支持在成员行直接编辑并保存权重 (#3846)", () => {
  const page = read("GatewayPage.tsx");
  const css = read("GatewayPage.css");
  assert.match(page, /onWeightChange=\{\(model, weight\) => saveAuto\(group, \{ memberWeights: \{ \[model\]: weight \} \}\)\}/);
  assert.match(page, /className="gw-inline-field gw-route-member-weight gw-route-member-weight-editor"/);
  assert.match(page, /const parsed = parseWeight\(raw\);/);
  assert.doesNotMatch(css, /\.gw-route-member-row > \.gw-route-member-weight\s*\{\s*display:\s*none;/);
});

test("自动组支持按共享供应商顺序一键同步，统计全量自定义顺序并标出自定义顺序卡片 (#3899)", async () => {
  const { autoGroupOrderSyncScope } = await import("./gateway-model.ts");
  assert.deepEqual(autoGroupOrderSyncScope(null), { visible: 0, inactive: 0, total: 0 });
  assert.deepEqual(
    autoGroupOrderSyncScope({
      gateway: {
        version: 3,
        bindings: {},
        keyPolicy: { mode: "sticky" },
        restoreOnExit: false,
        autoGroups: {
          "model-x": { memberOrder: ["a", "b"] },
          "model-y": { memberOrder: [] },
          "stale-model": { memberOrder: ["b", "a"] },
        },
      },
      port: 63130,
      helperRunning: true,
      pool: [],
      groups: [],
      agents: [],
      health: { keys: [], providers: [] },
      codexProviders: [],
      claudeProviders: [],
      grokProfiles: [],
      autoGroups: [
        { id: "auto:model-x", name: "Model-X", mode: "inOrder", members: [], hidden: false, customized: true, orderCustomized: true },
        { id: "auto:model-y", name: "model-y", mode: "rotate", members: [], hidden: false, customized: true, orderCustomized: false },
      ],
    }),
    { visible: 1, inactive: 1, total: 2 },
  );
  // 兼容不含 gateway.autoGroups 的旧后端或 web-preview 载荷。
  assert.deepEqual(
    autoGroupOrderSyncScope({
      gateway: { version: 3, bindings: {}, keyPolicy: { mode: "sticky" }, restoreOnExit: false },
      port: 63130,
      helperRunning: true,
      pool: [],
      groups: [],
      agents: [],
      health: { keys: [], providers: [] },
      codexProviders: [],
      claudeProviders: [],
      grokProfiles: [],
      autoGroups: [
        { id: "auto:gpt-5.5", name: "gpt-5.5", mode: "inOrder", members: [], hidden: false, customized: true, orderCustomized: true },
      ],
    }),
    { visible: 1, inactive: 0, total: 1 },
  );

  const page = read("GatewayPage.tsx");
  assert.match(page, /autoGroupOrderSyncScope\(payload\)/);
  assert.match(page, /"sync_gateway_auto_groups_to_provider_order"/);
  assert.match(page, /t\("按供应商顺序同步"\)/);
  assert.match(page, /t\("自定义顺序"\)/);
  assert.match(page, /orderCustomized/);

  const shim = read("../web-preview/tauri-web-shim.ts");
  assert.match(shim, /"sync_gateway_auto_groups_to_provider_order"/);
  assert.match(shim, /orderCustomized/);

  const en = read("i18n-en.ts");
  const tw = read("i18n-zh-tw.ts");
  for (const key of [
    "按供应商顺序同步",
    "自定义顺序",
    "已单独调整成员顺序，不会自动跟随共享供应商顺序",
    "清空所有自动组的自定义成员顺序，恢复按共享供应商顺序排列",
  ]) {
    assert.ok(en.includes(`"${key}":`), `i18n-en.ts 缺少 ${key}`);
    assert.ok(tw.includes(`"${key}":`), `i18n-zh-tw.ts 缺少 ${key}`);
  }
});
