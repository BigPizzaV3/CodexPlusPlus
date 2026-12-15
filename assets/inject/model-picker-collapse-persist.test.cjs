// #3073：折叠状态要跨网关变更/重启保留。
// 从分片里抽出折叠持久化相关函数单独执行，给它一套可控的 localStorage 桩。
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { test } = require("node:test");
const vm = require("node:vm");
const path = require("node:path");

const source = readFileSync(path.join(__dirname, "renderer-inject", "71-model-picker-groups.js"), "utf8");

// 替换列表节点的行为由 model-picker-groups.test.ts 执行真实观察器逻辑覆盖。
const start = source.indexOf("function codexPlusModelPickerLoadView()");
const end = source.indexOf("function codexPlusModelPickerRememberAttribute(", start);
assert.ok(start >= 0 && end > start);
const script = new vm.Script(source.slice(start, end));
const key = "codexPlus.modelPicker.collapsedList.v1";

function load(store, inherited = []) {
  const state = { collapsed: new Set(inherited) };
  const ctx = vm.createContext({
    codexPlusModelPickerGroupsState: state,
    window: { localStorage: { getItem: name => store.get(name), setItem: (name, value) => store.set(name, value) } },
    codexPlusModelPickerCollapsedListStoreKey: key,
    codexPlusModelPickerViewStoreKey: "codexPlus.modelPicker.viewMode.v1",
  });
  script.runInContext(ctx);
  ctx.codexPlusModelPickerLoadView();
  return { collapsed: state.collapsed, persist: ctx.codexPlusModelPickerPersistCollapsed };
}

test("重注入合并已有分组，重启后只恢复最后落盘的折叠状态", () => {
  const store = new Map([[key, JSON.stringify(["g1", "g2", "", null, 42])]]);
  const first = load(store, ["old", "g1"]);
  assert.deepEqual(first.collapsed, new Set(["old", "g1", "g2"]));
  first.collapsed.delete("g1");
  first.collapsed.add("new");
  first.persist();
  assert.deepEqual(load(store).collapsed, new Set(["old", "g2", "new"]));
});

test("损坏的折叠缓存不污染本次注入的状态", () => {
  for (const broken of ["bad-json{", "null", "{}", '"not-an-array"']) {
    assert.deepEqual(load(new Map([[key, broken]]), ["old"]).collapsed, new Set(["old"]));
  }
});
