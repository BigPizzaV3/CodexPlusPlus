import assert from "node:assert/strict";
import test from "node:test";
import { find, gatewayData, gatewayUI } from "./gateway-ui.test-helper.ts";
import type { BackendSettings, RelayProfile } from "./app-types.ts";

const ui = gatewayUI();
const ids = (form: BackendSettings) => form.relayProfiles.map(p => p.id);
function direct(id: string): RelayProfile {
  return { ...ui.createRelayProfile(ui.defaultSettings), id, name: id, relayMode: "pureApi", baseUrl: "https://example.test", apiKey: "fake", model: "m" };
}

function fixture(activeRelayId = "agg"): BackendSettings {
  const members = ["member", "unused"].map(profileId => ({ profileId, weight: 1 }));
  const aggregate = { ...direct("agg"), relayMode: "aggregate", aggregate: { members, routes: [], defaultRelayId: "member" } };
  return { ...ui.defaultSettings, activeRelayId, relayProfilesEnabled: true,
    relayProfiles: [direct("default"), direct("member"), direct("unused"), aggregate] };
}

test("实际直连列表排序时，隐藏的托管条目保留原位，当前供应商不会被切换", () => {
  const managed = ui.CODEX_GATEWAY_RELAY_ID;
  const form = { ...fixture("first"), relayProfiles: [direct("first"), direct(managed), direct("last")] };
  const saved: BackendSettings[] = [];
  ui.publishGatewayPayload(gatewayData());
  const screen = ui.mount(ui.RelayScreen, { form, actions: { saveSettingsValue: async (next: BackendSettings) => saved.push(next) } });
  const list = ui.mount(find(screen(), p => p.onAdd && p.mode === "direct"));
  const rows = ui.mount(find(list(), p => p.renderRow && p.onReorder));
  const items = find(rows(), p => Array.isArray(p.items) && p.strategy).props.items;
  assert.deepEqual(items, ["relay:first", "relay:last"]);
  rows().props.onDragEnd({ active: { id: items[1] }, over: { id: items[0] } });
  assert.equal(saved.length, 1);
  assert.deepEqual(ids(saved[0]), ["last", managed, "first"]);
  assert.equal(saved[0].activeRelayId, "first");
  assert.deepEqual(ids(form), ["first", managed, "last"]);
});

test("删除非默认成员后清理引用，不论当前是否选中聚合供应商", () => {
  for (const active of ["agg", "default"]) {
    const form = fixture(active);
    assert.equal(ui.relayProfileDeleteIssue(form, "unused"), null);
    const next: BackendSettings = ui.removeRelayProfile(form, "unused");
    assert.equal(next.activeRelayId, active);
    assert.deepEqual(ids(next), ["default", "member", "agg"]);
    assert.deepEqual(next.relayProfiles[2].aggregate?.members.map(m => m.profileId), ["member"]);
    assert.equal(form.relayProfiles[3].aggregate?.members.length, 2);
  }
});

test("复制或排序时真实归一化逻辑保留聚合成员和当前身份", () => {
  const form = fixture();
  const copy = ui.duplicateRelayProfile(form, "member");
  assert.equal(copy.relayProfiles.length, 5);
  assert.notEqual(copy.relayProfiles[2].id, "member");
  const reordered = ui.reorderRelayProfiles(form, "unused", "default");
  assert.deepEqual(ids(reordered), ["unused", "default", "member", "agg"]);
  for (const next of [copy, reordered] as BackendSettings[]) {
    assert.equal(next.activeRelayId, "agg");
    const group = next.relayProfiles.find(p => p.id === "agg")?.aggregate;
    assert.deepEqual(group?.members.map(m => m.profileId), ["member", "unused"]);
    assert.equal(group?.defaultRelayId, "member");
  }
});

test("保护当前项、默认成员和最后一个有效成员；已失效引用不能绕过保护", () => {
  const form = fixture("default");
  const blocked = (id: string, reason: RegExp) => {
    assert.match(ui.relayProfileDeleteIssue(form, id), reason);
    assert.equal(ui.removeRelayProfile(form, id), form);
  };
  blocked("default", /当前正在使用/);
  blocked("member", /默认成员/);
  const group = form.relayProfiles[3].aggregate!;
  group.defaultRelayId = "";
  group.members = [{ profileId: "member", weight: 3 }];
  blocked("member", /最后成员/);
  group.strategy = "weightedRoundRobin";
  group.defaultRelayId = "ghost";
  group.members.push({ profileId: "ghost", weight: 1 });
  blocked("member", /最后成员/);
  assert.equal(ui.relayProfileDeleteIssue(form, "unused"), null);
});
