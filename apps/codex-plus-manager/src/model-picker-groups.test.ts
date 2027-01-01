import assert from "node:assert/strict";
import { it } from "node:test";
import { readFile } from "node:fs/promises";

/**
 * 模型选择器供应商入口（聚合供应商场景）的契约与行为测试。
 *
 * DOM 相关逻辑用最小替身验证，真实浏览器交互另由实测覆盖。这里钉死三件事：
 *   1. 与后端约定的字段名不能漂（`codex_plus_group` / `codex_plus_group_id`）；
 *   2. 影响别人的行为约束：不搬动 React 管理的行、隐藏原生标签要退出无障碍树、
 *      单供应商不接管、聚合目录里"默认成员"那一组要能看懂；
 *   3. 供应商入口与模型列表切换、自检重建和清理不能丢状态或留下隐藏行。
 */

const SHARD_URL = new URL(
  "../../../assets/inject/renderer-inject/71-model-picker-groups.js",
  import.meta.url,
);
const MANIFEST_URL = new URL(
  "../../../assets/inject/renderer-inject/manifest.json",
  import.meta.url,
);

async function readShard() {
  return await readFile(SHARD_URL, "utf8");
}

function functionSource(source: string, name: string) {
  const body = source.match(new RegExp(`^  function ${name}\\([^]*?^  \\}`, "m"))?.[0];
  assert.ok(body, `${name} 必须存在`);
  return body;
}

it("供应商入口分片在 manifest 里排在模型目录之后、并在组装产物里", async () => {
  const manifest = JSON.parse(await readFile(MANIFEST_URL, "utf8")) as {
    fragments: Array<{ name: string }>;
  };
  const names = manifest.fragments.map((fragment) => fragment.name);
  const index = names.indexOf("71-model-picker-groups.js");
  assert.ok(index > 0, "分片必须登记进 manifest.json");
  assert.ok(
    names.indexOf("70-model-catalog.js") < index,
    "要排在 70-model-catalog.js 之后：它依赖 codexModelCatalog 快照",
  );
  assert.ok(
    names.indexOf("99-tail.js") > index,
    "必须排在 IIFE 收尾之前，否则代码不在主闭包里",
  );

  const artifact = await readFile(
    new URL("../../../assets/inject/renderer-inject.js", import.meta.url),
    "utf8",
  );
  assert.match(artifact, /codexPlusModelPickerGroupsRuntime/, "组装产物里要有本分片");
});

it("供应商入口读的字段名与后端发布一致", async () => {
  const source = await readShard();
  // 后端 aggregate_catalog.rs 发布 / model_suffix.rs 放行的两个键。
  assert.match(source, /entry\.codex_plus_group\b/);
  assert.match(source, /entry\.codex_plus_group_id\b/);
});

it("不搬动 React 管理的行，只用类名隐藏", async () => {
  const source = await readShard();
  // 行必须留在原位：只允许插标题/工具条、加类名和属性。
  assert.doesNotMatch(source, /appendChild\(entry\.row\)|appendChild\(row\)/);
  assert.doesNotMatch(source, /\.row\.remove\(\)/);
  assert.match(source, /codex-plus-model-group-collapsed\{display:none!important\}/);
  // 保留已发布的隐藏类名，导航只控制可见性，不重排 DOM。
  assert.match(source, /classList\.toggle\("codex-plus-model-group-collapsed"/);
});

it("隐藏原生标签时同步退出无障碍树，避免读屏念两遍", async () => {
  const source = await readShard();
  assert.match(source, /native\.setAttribute\("aria-hidden", "true"\)/);
  assert.match(source, /native\.removeAttribute\("aria-hidden"\)/);
});

it("只有一个供应商时图标模式也用三栏，不退回原生平铺列表，仍提供视图切换", async () => {
  const source = await readShard();
  assert.doesNotMatch(source, /groups\.length >= 2|groups\.length < 2/);
  assert.doesNotMatch(source, /if \(!grouped\)/);
  // 三栏时左栏有收藏，最近使用只在列表模式或没认出分组时出现。
  assert.match(source, /if \(state\.viewMode !== "list" && groups\.length\) \{\n\s+block\?\.remove\(\);/);
  assert.match(source, /codexPlusModelPickerViewControls\(list\)/);
  assert.match(source, /codexPlusModelPickerClear\(list\)/);
  assert.match(source, /list\.removeAttribute\("data-codex-plus-model-groups"\)/);
});

it("默认成员的裸名模型归到默认供应商分组，不产生空标题", async () => {
  const source = await readShard();
  // 分组名解析：优先 codex_plus_group，其次 description 的 "上游 · 供应商"。
  assert.match(source, /const separator = description\.lastIndexOf\(" · "\)/);
  assert.match(source, /codexPlusModelPickerDefaultProviderName/);
  // 空名兜底成固定 id，避免导航串组。
  assert.match(source, /group\.id = "__ungrouped__"/);
});

it("扫描器自己插的节点都带归属标记，避免自喂扫描循环", async () => {
  const source = await readShard();
  assert.match(
    source,
    /registerCodexPlusExtensionSelector\('\[data-codex-plus-ext="builtin-model-picker-groups"\]'\)/,
    "必须登记扩展选择器，否则扫描调度器会把我们插的标题当成 Codex 原生节点",
  );
  const marks = source.match(/data-codex-plus-ext", codexPlusModelPickerGroupsExtMark/g) ?? [];
  assert.ok(marks.length >= 4, "标题、工具条、行、标签都要打标记");
});

it("菜单关闭或组件重建后能自愈，不留下清不掉的残留", async () => {
  const source = await readShard();
  // React 回收注入节点后入口会消失，指纹没变也必须重建。
  assert.match(source, /codexPlusModelPickerHeadersIntact/);
  assert.match(functionSource(source, "codexPlusModelPickerHeadersIntact"), /codex-plus-model-rail/);
  // 恢复时要摘干净自己加的类名与属性。
  assert.match(source, /row\.removeAttribute\(codexPlusModelPickerGroupAttr\)/);
  assert.match(source, /native\.removeAttribute\("data-codex-plus-ext"\)/);
});

it("重注入时与上一个实例交接，不先拆再建造成闪烁", async () => {
  const source = await readShard();
  assert.match(source, /window\.__codexPlusModelPickerGroupsRuntime\?\.dispose\?\.\(\)/);
  const dispose = source.match(/dispose\(\) \{[\s\S]*?\n    \},/)?.[0];
  assert.ok(dispose, "要有 dispose 实现");
  assert.doesNotMatch(dispose, /codexPlusModelPickerClear/, "dispose 不能顺手拆 DOM：重注入会闪");
  assert.match(source, /releaseDom\(\)/, "彻底还原要有单独出口");
});

it("内置拓展停用时清理重注入前遗留的分组列表", async () => {
  const source = await readShard();
  const orphan = { id: "orphan" };
  const state = { disposed: false, activeList: null, observer: null };
  const cleared: unknown[] = [];
  const scan = new Function(
    "codexPlusModelPickerGroupsState", "globalThis", "document", "codexPlusModelPickerClear",
    `${functionSource(source, "codexPlusModelPickerScan")}\nreturn codexPlusModelPickerScan;`,
  )(state, { __codexPlusBuiltinInactive: new Set(["model-picker-groups"]) },
    { querySelectorAll: (selector: string) => {
      assert.equal(selector, "[data-codex-plus-model-groups]");
      return [orphan];
    } }, (list: unknown) => cleared.push(list));
  scan();
  assert.deepEqual(cleared, [orphan]);
  assert.match(source, /if \(globalThis\.__codexPlusBuiltinInactive\?\.has\("model-picker-groups"\)\) codexPlusModelPickerScan\(\);/);
});

it("入口使用独立供应商图标，并通过导航显示模型列表", async () => {
  const source = await readShard();
  assert.match(source, /codex-plus-model-rail/);
  assert.match(source, /codex-plus-model-search/);
  assert.match(source, /codex-plus-model-reasoning/);
  assert.match(source, /codex-plus-model-provider-icon/);
  assert.match(source, /function codexPlusModelPickerNavigate\(list, groupId\)/);
  assert.match(source, /function codexPlusModelPickerSyncNavigation\(list, groups\)/);
  const controls = functionSource(source, "codexPlusModelPickerViewControls");
  assert.match(controls, /state\.viewMode === "list"/);
  assert.match(controls, /\[\["list", text\.listView\]\]/);
  // 入口的无障碍名称仍要包含供应商、模型数和默认身份。
  assert.match(source, /groupAria/);
});

it("默认模型名称只使用后端有效配置身份，缺失时明确显示未获取状态", async () => {
  const source = await readShard();
  const resolveName = (catalog: unknown) => new Function(
    "codexModelCatalog", "codexPlusModelPickerText",
    `${functionSource(source, "codexPlusModelPickerDefaultModelName")}\nreturn codexPlusModelPickerDefaultModelName();`,
  )(catalog, () => ({ defaultUnavailable: "未获取到默认模型" }));
  const catalog = {
    effective_config_model: "provider-b/model-b",
    default_model: "provider-a/model-a",
    model: "provider-a/model-a",
    models: ["provider-a/model-a"],
    modelMetadata: {
      "provider-a/model-a": { displayName: "Model A" },
      "provider-b/model-b": { displayName: "Model B（供应商 B）" },
    },
  };
  assert.equal(resolveName(catalog), "Model B（供应商 B）");
  const gateway = { ...catalog, model_provider: "codex-plus-gateway", effective_config_model: "provider-a/model-a", default_model: "provider-b/model-b" };
  assert.equal(resolveName(gateway), "Model B（供应商 B）");
  assert.equal(resolveName({ ...gateway, default_model: "" }), "未获取到默认模型");
  assert.equal(resolveName({ ...catalog, effective_config_model: "group/123" }), "group/123");
  assert.equal(resolveName({ ...catalog, effective_config_model: "" }), "未获取到默认模型");
  assert.equal(resolveName({ ...catalog, effective_config_model: null }), "未获取到默认模型");
  assert.equal(resolveName({ models: catalog.models, modelMetadata: catalog.modelMetadata }), "未获取到默认模型");
  assert.equal(resolveName({
    effective_config_model: "route/auto",
    model_metadata: { "route/auto": { display_name: "自动路由" } },
  }), "自动路由");
});

it("只持久化供应商身份，不把当前列表或旧折叠状态带到下一次打开", async () => {
  const source = await readShard();
  const state = {
    providerNames: new Map([["example-model", { name: "供应商 A", parsed: false }]]),
    defaultGroupId: "provider-a",
    activeGroupId: "provider-b",
    collapsed: new Set(["provider-a"]),
    touched: new Set(["provider-b"]),
  };
  let saved: Record<string, unknown> | undefined;
  const persist = new Function(
    "window", "codexPlusModelPickerGroupsState", "codexPlusModelPickerGroupsStoreKey",
    `${functionSource(source, "codexPlusModelPickerPersist")}\nreturn codexPlusModelPickerPersist;`,
  )(
    { localStorage: { setItem: (_key: string, value: string) => { saved = JSON.parse(value); } } },
    state,
    "test-model-picker",
  );
  persist();
  assert.ok(saved);
  assert.equal(saved.defaultGroupId, "provider-a");
  assert.ok(saved.providers);
  for (const key of ["activeGroupId", "collapsed", "touched"]) {
    assert.equal(Object.hasOwn(saved, key), false, `${key} 不应跨菜单保存`);
  }
});

it("兼容旧身份缓存，但忽略其中的展开状态和导航状态", async () => {
  const source = await readShard();
  const state = {
    stored: false,
    providerNames: new Map<string, { name: string; parsed: boolean }>(),
    defaultGroupId: "",
    activeGroupId: "",
  };
  const cached = {
    defaultGroupId: "provider-a",
    providers: {
      first: "供应商 A",
      second: { name: "供应商 B", parsed: true },
    },
    activeGroupId: "provider-b",
    collapsed: ["provider-a"],
    touched: ["provider-b"],
  };
  const store = new Function(
    "window", "codexPlusModelPickerGroupsState", "codexPlusModelPickerGroupsStoreKey",
    `${functionSource(source, "codexPlusModelPickerStore")}\nreturn codexPlusModelPickerStore;`,
  )(
    { localStorage: { getItem: () => JSON.stringify(cached) } },
    state,
    "test-model-picker",
  );
  store();
  assert.equal(state.activeGroupId, "", "打开菜单仍从供应商入口开始");
  assert.equal(state.defaultGroupId, "provider-a");
  assert.deepEqual(state.providerNames.get("first"), { name: "供应商 A", parsed: false });
  assert.deepEqual(state.providerNames.get("second"), { name: "供应商 B", parsed: true, groupId: "" });
  assert.equal(Object.hasOwn(state, "collapsed"), false);
  assert.equal(Object.hasOwn(state, "touched"), false);
});

async function navigationRuntime() {
  const source = await readFile(new URL("./70-model-catalog.js", SHARD_URL), "utf8") + await readShard();
  let focused = "";
  const element = (id: string, selected = false) => {
    const attributes = new Map<string, string>();
    const classes = new Set<string>();
    const fields: Record<string, unknown> = {};
    return {
      id, attributes, classes, fields,
      textContent: "", title: "", hidden: false, value: "",
      parentElement: null as unknown,
      setAttribute: (name: string, value: string) => attributes.set(name, value),
      querySelector: (selector: string) => fields[selector] ?? null,
      matches: () => selected,
      classList: {
        contains: (name: string) => classes.has(name),
        toggle: (name: string, enabled: boolean) => enabled ? classes.add(name) : classes.delete(name),
      },
      focus: () => { focused = id; },
    };
  };
  const headers = new Map(["a", "b"].map((id) => {
    const header = element(`header-${id}`);
    header.fields[".codex-plus-model-group-title"] = element(`title-${id}`);
    header.fields[".codex-plus-model-group-count"] = element(`count-${id}`);
    return [id, header];
  }));
  const favBtn = element("rail-fav");
  const searchInput = element("search-input");
  const empty = element("empty");
  const list = Object.assign(element("list"), {
    isConnected: true,
    scrollTop: 80,
    querySelector: (selector: string) => {
      if (selector === ".codex-plus-model-rail-fav") return favBtn;
      if (selector === ".codex-plus-model-search-input") return searchInput;
      if (selector === ".codex-plus-model-empty") return empty;
      if (selector === ".codex-plus-model-group-header") return headers.get("a");
      const id = selector.match(/^\[data-codex-plus-model-group-id="([^"]*)"\]$/)?.[1];
      return id ? headers.get(id) ?? null : null;
    },
  });
  const entry = (groupId: string, id: string, selected = false, favorite = false) => {
    const row = element(id, selected);
    row.parentElement = list;
    return { groupId, provider: `供应商 ${groupId.toUpperCase()}`, row, name: id, label: id, slug: id, favorite };
  };
  let rows = [entry("a", "a-1", false, true), entry("b", "b-1", true, false), entry("a", "a-2", false, false)];
  let reads = 0;
  const state = { activeGroupId: "", viewMode: "icons", searchQuery: "", previewModelSlug: "", reasoningSignature: "" };
  const functions = [
    "codexPlusModelPickerText",
    "codexPlusModelPickerGroups",
    "codexPlusModelPickerUniqueGroupIds",
    "codexPlusModelPickerSelectedRow",
    "codexPlusIsModelGroup",
    "codexPlusModelPickerMemberGroup",
    "codexPlusModelPickerShell",
    "codexPlusModelPickerContainer",
    "codexPlusModelPickerDefaultGroup",
    "codexPlusModelPickerMatchesSearch",
    "codexPlusModelPickerSyncGroup",
    "codexPlusModelPickerNavigate",
    "codexPlusModelPickerSyncNavigation",
    "cssEscapeValue",
  ].map((name) => functionSource(source, name)).join("\n");
  const api = new Function(
    "document", "navigator", "codexPlusModelPickerGroupsState", "codexPlusModelPickerRows",
    "codexPlusModelPickerDefaultProviderName", "codexPlusModelPickerDefaultGroupId",
    "codexPlusModelPickerSyncDefaultBadge", "codexPlusModelPickerGroupAttr", "codexPlusModelPickerGroupIdAttr",
    "codexPlusModelPickerFavScope", "codexPlusModelPickerSyncReasoning",
    `${functions}
      return {
        navigate: codexPlusModelPickerNavigate,
        sync: codexPlusModelPickerSyncNavigation,
        groups: () => codexPlusModelPickerUniqueGroupIds(codexPlusModelPickerGroups(codexPlusModelPickerRows())),
      };`,
  )(
    { documentElement: { lang: "zh-CN" }, body: null }, { language: "zh-CN" }, state,
    () => { reads++; return rows; }, () => "供应商 A", () => "a", () => {},
    "data-codex-plus-model-group", "data-codex-plus-model-group-id",
    "__favorites__", () => {},
  );
  return {
    api, state, list, favBtn, searchInput, empty, headers, entry,
    get rows() { return rows; },
    set rows(value) { rows = value; },
    get focused() { return focused; },
    get reads() { return reads; },
  };
}

it("左侧栏默认定位到当前选中模型所在供应商，支持切供应商、切收藏与按关键字过滤", async () => {
  const runtime = await navigationRuntime();
  const { api, state, list, favBtn, empty, headers } = runtime;
  const order = runtime.rows.map((entry) => entry.row);
  const hidden = () => runtime.rows.map((entry) => entry.row.classes.has("codex-plus-model-group-collapsed"));
  api.sync(list, api.groups());
  assert.equal(state.activeGroupId, "b", "打开时自动选中当前模型所在供应商");
  assert.equal(list.attributes.get("data-codex-plus-model-provider-view"), "rail");
  assert.equal(headers.get("b")?.attributes.get("data-active"), "true");
  assert.equal(headers.get("b")?.attributes.get("data-current"), "true");
  assert.deepEqual(hidden(), [true, false, true], "只显示当前供应商下的模型行");
  assert.equal(empty.hidden, true);

  api.navigate(list, "a");
  assert.equal(state.activeGroupId, "a");
  assert.equal(headers.get("a")?.attributes.get("data-active"), "true");
  assert.equal(headers.get("b")?.attributes.get("data-active"), "false");
  assert.deepEqual(hidden(), [false, true, false]);
  assert.equal(runtime.focused, "a-1", "切换供应商后聚焦第一个模型");
  assert.equal(list.scrollTop, 0);

  api.navigate(list, "__favorites__");
  assert.equal(state.activeGroupId, "__favorites__");
  assert.equal(favBtn.attributes.get("data-active"), "true");
  assert.deepEqual(hidden(), [false, true, true], "收藏视图只显示已收藏模型");
  assert.equal(runtime.focused, "a-1");

  state.searchQuery = "b-1";
  api.sync(list, api.groups());
  assert.deepEqual(hidden(), [true, false, true], "搜索跨所有供应商匹配");
  assert.equal(empty.hidden, true);

  state.searchQuery = "not-exist";
  api.sync(list, api.groups());
  assert.deepEqual(hidden(), [true, true, true]);
  assert.equal(empty.hidden, false, "无匹配时显示空状态");

  assert.deepEqual(runtime.rows.map((entry) => entry.row), order, "原生行保持顺序和身份");
  assert.ok(runtime.rows.every((entry) => entry.row.parentElement === list), "原生行不搬动");
});

it("导航使用当前行快照，当前供应商被移除时回落到剩余供应商", async () => {
  const runtime = await navigationRuntime();
  const { api, state, list } = runtime;
  api.navigate(list, "b");
  runtime.rows = [runtime.entry("a", "new-a"), runtime.entry("b", "new-b", true)];
  api.navigate(list, "b");
  assert.equal(runtime.focused, "new-b", "React 替换行后不能聚焦旧节点");
  assert.equal(runtime.rows[1].row.classes.has("codex-plus-model-group-collapsed"), false);

  runtime.rows = [runtime.rows[0]];
  api.sync(list, api.groups());
  assert.equal(state.activeGroupId, "a", "原供应商消失时自动切到剩余供应商");
  assert.equal(runtime.rows[0].row.classes.has("codex-plus-model-group-collapsed"), false);

  const reads = runtime.reads;
  list.isConnected = false;
  api.navigate(list, "a");
  assert.equal(runtime.reads, reads, "已关闭的菜单不能再被旧事件操作");
});

it("同一菜单扫描保留当前供应商，重新打开时回到供应商入口", async () => {
  const source = await readShard();
  const firstList = {};
  const secondList = {};
  const cleared: unknown[] = [];
  const observed: unknown[] = [];
  let disconnected = 0;
  class Observer {
    observe(list: unknown) { observed.push(list); }
    disconnect() { disconnected++; }
  }
  const state = { activeList: firstList, activeGroupId: "b", collapsed: new Set(["a"]), observer: new Observer() };
  const observe = new Function(
    "codexPlusModelPickerGroupsState", "codexPlusModelPickerClear", "MutationObserver",
    "codexPlusModelPickerNeedsRescan", "codexPlusModelPickerScheduleRescan",
    `${functionSource(source, "codexPlusModelPickerObserveList")}\nreturn codexPlusModelPickerObserveList;`,
  )(state, (list: unknown) => cleared.push(list), Observer, () => false, () => {});
  observe(firstList);
  assert.equal(state.activeGroupId, "b", "轮询不能把用户带回首页");
  assert.deepEqual(cleared, []);

  observe(secondList);
  assert.equal(state.activeGroupId, "");
  assert.equal(state.activeList, secondList);
  assert.deepEqual([...state.collapsed], ["a"], "换列表不能清空已折叠的分组");
  assert.deepEqual(cleared, [firstList]);
  assert.deepEqual(observed, [secondList]);
  assert.equal(disconnected, 1);

  state.activeGroupId = "a";
  observe(secondList);
  assert.equal(state.activeGroupId, "a");
  assert.deepEqual(observed, [secondList], "同一个菜单只注册一个观察器");
});

it("视图切换和批量展开折叠保持状态与原生焦点", async () => {
  const source = await readShard();
  const state = { viewMode: "icons", collapsed: new Set<string>() };
  const stored: string[] = [];
  const focused: string[] = [];
  let cleared = 0;
  let patched = 0;
  let persisted = 0;
  const list = { isConnected: true, querySelector: (selector: string) => ({
    focus: () => { focused.push(selector); },
  }) };
  const action = new Function(
    "codexPlusModelPickerGroupsState", "window", "codexPlusModelPickerViewStoreKey",
    "codexPlusModelPickerClear", "codexPlusModelPickerUniqueGroupIds", "codexPlusModelPickerGroups",
    "codexPlusModelPickerRows", "codexPlusModelPickerDefaultProviderName", "codexPlusModelPickerPatch",
    "codexPlusModelPickerPersistCollapsed",
    `${functionSource(source, "codexPlusModelPickerViewAction")}\nreturn codexPlusModelPickerViewAction;`,
  )(state, { localStorage: { setItem: (_key: string, value: string) => stored.push(value) } },
    "view", () => { cleared++; }, (groups: unknown) => groups, () => [{ id: "a" }, { id: "b" }],
    () => [], () => "", () => { patched++; }, () => { persisted++; });
  action(list, "list");
  assert.equal(state.viewMode, "list");
  assert.deepEqual(stored, ["list"]);
  assert.match(focused.at(-1)!, /icons/);
  action(list, "collapse");
  assert.deepEqual([...state.collapsed], ["a", "b"]);
  action(list, "expand");
  assert.equal(state.collapsed.size, 0);
  action(list, "icons");
  assert.equal(state.viewMode, "icons");
  assert.deepEqual(stored, ["list", "icons"]);
  assert.match(focused.at(-1)!, /list/);
  assert.equal(cleared, 2);
  assert.equal(patched, 4);
  // 批量折叠 / 展开要落盘，切换视图不碰折叠记录（#3073）。
  assert.equal(persisted, 2);
  action({ ...list, isConnected: false }, "list");
  assert.equal(patched, 4);
});

it("观察器忽略自身属性但响应原生选中与结构变化", async () => {
  const source = await readShard();
  const list = {};
  const state = { activeList: null as unknown, activeGroupId: "", observer: null as any,
    patchedLists: new WeakSet(), viewMode: "list", signature: "list:old" };
  let scheduled = 0;
  let callback: (records: any[]) => void = () => {};
  let options: any;
  class Observer {
    constructor(cb: (records: any[]) => void) { callback = cb; }
    observe(_list: unknown, value: unknown) { options = value; }
    disconnect() {}
  }
  const needs = new Function(
    "codexPlusModelPickerGroupsExtMark", "codexPlusModelPickerList", "codexPlusModelPickerMenu",
    "codexPlusModelPickerRows", "codexPlusModelPickerGroups", "codexPlusModelPickerDefaultProviderName",
    "codexPlusModelPickerUniqueGroupIds", "codexPlusModelPickerFingerprint", "codexPlusModelPickerHeadersIntact",
    "codexPlusModelPickerGroupsState",
    `${functionSource(source, "codexPlusModelPickerNeedsRescan")}\nreturn codexPlusModelPickerNeedsRescan;`,
  )("model-groups", () => list, () => ({}), () => [], () => [{}], () => "",
    (groups: unknown) => groups, () => "new", () => true, state);
  const observe = new Function(
    "codexPlusModelPickerGroupsState", "codexPlusModelPickerClear", "MutationObserver",
    "codexPlusModelPickerNeedsRescan", "codexPlusModelPickerScheduleRescan",
    `${functionSource(source, "codexPlusModelPickerObserveList")}\nreturn codexPlusModelPickerObserveList;`,
  )(state, () => {}, Observer, needs, () => { scheduled++; });
  observe(list);
  assert.deepEqual(options.attributeFilter, ["aria-checked", "data-state", "data-model-selected"]);
  assert.equal(options.childList, true);
  assert.equal(options.subtree, true);
  const deliverAttribute = (name: string, radio: boolean) => {
    if (options.attributeFilter.includes(name)) {
      callback([{ type: "attributes", attributeName: name, target: { matches: () => radio } }]);
    }
  };
  for (const name of ["style", "class", "data-codex-plus-model-ordering",
    "data-codex-plus-model-order", "data-codex-plus-model-view-mode", "data-codex-plus-model-heading"]) {
    deliverAttribute(name, true);
  }
  assert.equal(scheduled, 0);
  for (const name of options.attributeFilter) deliverAttribute(name, true);
  assert.equal(scheduled, 3);
  const own = { nodeType: 1, closest: () => ({}) };
  callback([{ type: "childList", addedNodes: [own], removedNodes: [] }]);
  assert.equal(scheduled, 3);
  const native = { nodeType: 1, closest: () => null };
  callback([{ type: "childList", addedNodes: [native], removedNodes: [] }]);
  assert.equal(scheduled, 4);
});

it("左侧图标栏支持上下方向键与 Home/End，保留 Enter 激活", async () => {
  const source = await readShard();
  let focused = -1;
  const buttons = Array.from({ length: 5 }, (_, index) => ({
    parentElement: {},
    focus: () => { focused = index; },
  }));
  const list = { querySelectorAll: () => buttons };
  const state = { activeGroupId: "a", viewMode: "icons" };
  const keydown = new Function(
    "codexPlusModelPickerGroupsState", "codexPlusModelPickerContainer",
    `${functionSource(source, "codexPlusModelPickerNavigationKeydown")}\nreturn codexPlusModelPickerNavigationKeydown;`,
  )(state, (node: unknown) => node);
  const press = (key: string, index: number) => {
    let prevented = false;
    let stopped = false;
    keydown({
      key, currentTarget: list, target: { closest: (sel: string) => sel.includes("group-header") ? buttons[index] : null },
      preventDefault: () => { prevented = true; }, stopPropagation: () => { stopped = true; },
    });
    return { prevented, stopped };
  };
  assert.deepEqual(press("ArrowDown", 0), { prevented: true, stopped: true });
  assert.equal(focused, 1);
  press("End", 0);
  assert.equal(focused, 4);
  press("Home", 4);
  assert.equal(focused, 0);
  assert.deepEqual(press("Enter", 0), { prevented: false, stopped: true }, "保留按钮原生激活");
});

it("提前捕获 Escape 先清空搜索词，空搜索或菜单外按键继续交给原生", async () => {
  const source = await readShard();
  const child = {};
  const outside = {};
  const input = { value: "claude", classList: { contains: (name: string) => name === "codex-plus-model-search-input" } };
  const list = {
    isConnected: true,
    contains: (target: unknown) => target === child || target === input || target === list,
    querySelector: (selector: string) => selector === ".codex-plus-model-search-input" ? input : null,
  };
  const state = { activeGroupId: "b", activeList: list as typeof list | null, searchQuery: "claude" };
  let synced = 0;
  const keydown = new Function(
    "codexPlusModelPickerGroupsState", "codexPlusModelPickerContainer",
    "codexPlusModelPickerUniqueGroupIds", "codexPlusModelPickerGroups", "codexPlusModelPickerRows",
    "codexPlusModelPickerSyncNavigation",
    `${functionSource(source, "codexPlusModelPickerEscapeKeydown")}\nreturn codexPlusModelPickerEscapeKeydown;`,
  )(state, (node: unknown) => node, (g: unknown) => g, () => [], () => [], () => { synced += 1; });
  const press = (overrides: Record<string, unknown> = {}) => {
    let prevented = false;
    let stopped = false;
    keydown({
      key: "Escape", isComposing: false, target: child,
      preventDefault: () => { prevented = true; },
      stopPropagation: () => { stopped = true; },
      ...overrides,
    });
    return { prevented, stopped };
  };
  assert.deepEqual(press(), { prevented: true, stopped: true });
  assert.equal(state.searchQuery, "", "先清空搜索词，阻止原生关闭弹层");
  assert.equal(input.value, "");
  assert.equal(synced, 1);

  // 搜索框内键入字母时阻断冒泡，防止落进聊天输入框。
  assert.deepEqual(press({ key: "a", target: input }), { prevented: false, stopped: true });

  synced = 0;
  const passthrough = (overrides: Record<string, unknown>, message: string) => {
    assert.deepEqual(press(overrides), { prevented: false, stopped: false }, message);
    assert.equal(synced, 0, message);
  };
  passthrough({}, "空搜索词时保留原生 Escape 关闭行为");
  state.searchQuery = "gpt";
  passthrough({ key: "Enter" }, "列表里其它按键不由全局 Escape 监听处理");
  passthrough({ isComposing: true }, "输入法组合期间不接管 Escape");
  passthrough({ target: outside }, "菜单外的 Escape 不受影响");
  list.isConnected = false;
  passthrough({}, "已断开的菜单不能响应旧事件");
  list.isConnected = true;
  state.activeList = null;
  passthrough({}, "没有活动菜单时不拦截 Escape");
});

it("Escape 在 window 捕获阶段注册，菜单清理和重注入时移除同一监听", async () => {
  const source = await readShard();
  assert.match(
    functionSource(source, "codexPlusModelPickerPatch"),
    /window\.addEventListener\("keydown", codexPlusModelPickerEscapeKeydown, true\)/,
    "必须早于 document 捕获阶段的原生关闭监听",
  );
  assert.match(
    functionSource(source, "codexPlusModelPickerClear"),
    /window\.removeEventListener\("keydown", codexPlusModelPickerEscapeKeydown, true\)/,
    "关闭菜单和退回单供应商时解除全局监听",
  );
  const dispose = source.match(/dispose\(\) \{[\s\S]*?\n    \},/)?.[0];
  assert.ok(dispose);
  assert.match(
    dispose,
    /window\.removeEventListener\("keydown", codexPlusModelPickerEscapeKeydown, true\)/,
    "热重注入不能遗留旧实例的 Escape 监听",
  );
});

it("右侧推理强度与原生滑杆同源：档位、当前档、中文文案都照原生", async () => {
  const source = await readShard();
  // 档位取原生 powerSelections（按 powerSettingIndex 排序），拿不到才回落模型目录。
  assert.match(source, /function codexPlusModelPickerNativeEfforts\(fiber\)/);
  assert.match(source, /\(Number\(a\?\.powerSettingIndex\) \|\| 0\) - \(Number\(b\?\.powerSettingIndex\) \|\| 0\)/);
  assert.match(source, /const efforts = native \? native\.efforts : codexPlusModelPickerEffortsFor\(target\)/);
  assert.doesNotMatch(source, /selectedEffortOverride/);
  // 中文与 Codex 原生一致。
  assert.match(source, /reasoningTitle: "推理强度"/);
  for (const label of ['low: "轻度"', 'medium: "中"', 'high: "高"', 'xhigh: "极高"', 'max: "Max"', 'ultra: "Ultra"', 'persistent: "Persistent"']) {
    assert.ok(source.includes(label), label);
  }
  const normalize = new Function(
    `${functionSource(source, "codexPlusModelPickerNormalizeEffort")}\nreturn codexPlusModelPickerNormalizeEffort;`,
  )();
  assert.equal(normalize("persistent"), "persistent");
  assert.equal(normalize("Persistent"), "persistent");
  assert.equal(normalize("循环思考"), "persistent");
  assert.equal(normalize("持续"), "persistent");
});

it("旧版推理档位只调用当前弹层所属输入框的处理函数，等原生确认后才切换高亮", async () => {
  const source = await readShard();
  const edits: string[] = [];
  const makeTrigger = (id: string, selectedReasoningEffort: string, hidden = false) => ({
    id, hidden, isConnected: true,
    __reactProps$test: { selectedReasoningEffort, onReasoningEffortChange: (effort: string) => edits.push(id + effort) },
    closest: (_selector: string) => null as any,
  });
  const background = makeTrigger("A", "medium", true);
  const foreground = makeTrigger("B", "low");
  const composer = { querySelectorAll: () => [foreground] };
  const otherComposer = { querySelectorAll: () => [background] };
  foreground.closest = (selector: string) => selector.includes("data-codex-composer-root") ? composer : null;
  background.closest = (selector: string) => selector.includes("data-codex-composer-root") ? otherComposer : null;
  const menu = { id: "", label: "", getAttribute: (key: string) => key === "aria-labelledby" ? menu.label : null };
  const list = {
    isConnected: true,
    closest: (selector: string) => selector === '[role="menu"]' ? menu : null,
  };
  const document = {
    getElementById: (id: string) => [foreground, background].find(node => node.id === id),
    querySelectorAll: (selector: string) => selector.startsWith("[aria-controls") ? [foreground] : [background, foreground],
  };
  const functions = source.slice(source.indexOf("  function codexPlusModelPickerNormalizeEffort("),
    source.indexOf("  function codexPlusModelPickerSyncReasoning("));
  const api = new Function("document", "visibleElement", "codexPlusModelPickerGroupsState", `${functions}
    function cssEscapeValue(value) { return value; }
    return {
      apply: codexPlusModelPickerApplyEffort,
      active(list) {
        const trigger = codexPlusModelPickerFindReasoningTrigger(list);
        const fiber = codexPlusModelPickerReadFiberReasoning(list, trigger);
        return codexPlusModelPickerActiveEffort(fiber, trigger, ["low", "medium", "high"].map(value => ({ value })));
      },
    };`)(document, () => true, { activeList: list });
  assert.equal(api.active(list), "low");
  api.apply(list, "high");
  assert.deepEqual(edits, ["Bhigh"]);
  assert.equal(api.active(list), "low", "原生还没接受这次切换");
  foreground.__reactProps$test.selectedReasoningEffort = "high";
  assert.equal(api.active(list), "high");
  background.hidden = false;
  api.apply(list, "low");
  assert.deepEqual(edits, ["Bhigh"], "多个可见输入框且无归属时不猜");
  assert.equal(api.active(list), "");
  menu.label = foreground.id;
  api.apply(list, "medium");
  assert.deepEqual(edits, ["Bhigh", "Bmedium"]);
  menu.id = "menu";
  menu.label = background.id;
  assert.equal(api.active(list), "", "弹层的两个关联指向不同输入框");
  menu.label = "";
  assert.equal(api.active(list), "high", "通过 aria-controls 找到菜单的打开按钮");
  foreground.hidden = true;
  api.apply(list, "low");
  assert.deepEqual(edits, ["Bhigh", "Bmedium"], "原生触发按钮已隐藏时不切到其他输入框");
});

it("重注入复用并更新已有样式，包含三栏壳、左侧图标栏、搜索框与右侧推理面板样式", async () => {
  const source = await readShard();
  const attributes = new Map<string, string>();
  const style = {
    id: "picker-style", isConnected: true, textContent: "old collapsed layout",
    setAttribute: (name: string, value: string) => attributes.set(name, value),
  };
  const install = new Function(
    "document", "codexPlusModelPickerGroupsStyleId", "codexPlusModelPickerGroupsExtMark",
    "codexPlusModelPickerNativeLabelClass", "codexPlusModelPickerOwnLabelClass", "codexPlusModelPickerFavoriteClass",
    `${functionSource(source, "codexPlusModelPickerInstallStyle")}\nreturn codexPlusModelPickerInstallStyle;`,
  )({
    getElementById: () => style,
    createElement: () => { throw new Error("不应创建重复样式"); },
    head: { appendChild: () => { throw new Error("不应重复挂载已有样式"); } },
  }, "picker-style", "builtin-model-picker-groups", "native-label", "own-label", "favorite");
  install();
  assert.match(style.textContent, /--model-picker-content-width:min\(540px,calc\(100vw - 24px\)\)!important/);
  assert.match(style.textContent, /\[role="menu"\]\[data-side="bottom"\].*translate:0 calc\(-100% - 8px\)!important/);
  assert.match(style.textContent, /\[data-codex-plus-model-shell="true"\]\{display:grid!important/);
  assert.match(style.textContent, /\.codex-plus-model-rail\{display:flex/);
  assert.match(style.textContent, /\.codex-plus-model-search:focus-within\{border-bottom-color:var\(--color-text-link,/);
  assert.match(style.textContent, /\.codex-plus-model-reasoning\{display:flex/);
  assert.equal(attributes.get("data-codex-plus-ext"), "builtin-model-picker-groups");
  const current = style.textContent;
  install();
  assert.equal(style.textContent, current, "重复注入保持同一份样式");
});

it("默认供应商带「默认」标志，身份来自目录而不是猜名字", async () => {
  const source = await readShard();
  // 顶层 id 优先，其次目录条目的 default 标记，最后才是会话内记住的值。
  assert.match(source, /codex_plus_default_group_id/);
  assert.match(source, /codex_plus_default\b/);
  assert.match(source, /defaultGroupId/);
  // 标志要能随扫描补齐/摘掉，而不是建标题时定一次。
  assert.match(source, /codexPlusModelPickerSyncDefaultBadge/);
  assert.match(source, /codex-plus-model-group-default/);
  assert.match(source, /defaultBadge: "默认"/);
  // 默认分组在 id 去重改写之前先认出来，且按组内任意一行命中判定。
  assert.match(source, /group\.isDefault = !!defaultGroupId/);
  // 默认身份仅用于标志，不应跳过供应商入口直接进入默认模型列表。
  assert.doesNotMatch(source, /function codexPlusModelPickerAutoCollapse/);
});

it("目录条目按别名匹配，且只用它补分组 id、不用它决定显示归属", async () => {
  const source = await readShard();
  // 目录的展示名（GPT-6.1-Sol）与选择器里的行（6.1 Sol）不一样，必须登记别名。
  assert.match(source, /codexPlusModelPickerCatalogAliases/);
  assert.match(source, /replace\(\/\^gpt\[-\\s\]\*\/iu, ""\)/);
  // 早期版本的教训：拿目录展示名去拟合行文本会把同一家切成好几段。
  assert.match(source, /const groupId = known\?\.groupId/);
  // 只有整行精确命中目录（含 `（后缀）` 的完整展示名）时，才用目录里的分组名做显示归属：
  // 网关把同名模型的后几家写成 `名字（供应商 id）`，标题要显示打过码的完整账号名；别名命中仍不决定归属。
  assert.match(source, /const provider = exactKnown\?\.provider \|\| split\.provider \|\| known\?\.provider/);
  // 先按原文比（网关关掉「模型名后带供应商」时同名几份只差零宽字符），再按宽松归一化比。
  const rows = functionSource(source, "codexPlusModelPickerRows");
  assert.match(rows, /const current = model \? exact\.get\(`model\\u0000\$\{model\}`\)/);
  assert.match(rows, /exact\.get\(`raw\\u0000\$\{identity\.text\}`\)/);
  assert.match(rows, /codexPlusModelPickerNativeLabelKey\(identity\.text\)/);
  assert.match(source, /const rawKey = `raw\\u0000\$\{String\(displayName\)/);
  // 组内任意一行命中默认分组即认定该组是默认（裸名行的 id 可能来自目录）。
  assert.match(source, /group\.entries\.some\(\(entry\) => entry\.groupId === defaultGroupId/);
});

it("供应商名称允许收缩，计数不靠 auto 外边距定位", async () => {
  const source = await readShard();
  const title = source.match(/\.codex-plus-model-group-title\{([^}]+)\}/)?.[1];
  assert.ok(title, "保留供应商标题的既有类名");
  assert.match(title, /min-width:0/);
  assert.match(title, /overflow:hidden/);
  assert.doesNotMatch(
    source,
    /codex-plus-model-group-count\{flex:0 0 auto;margin-left:auto/,
    "计数不能再用 margin-left:auto 定位",
  );
});

it("默认标志不改变无障碍语义：读屏会念出「默认供应商」", async () => {
  const source = await readShard();
  assert.match(source, /（默认供应商）/);
  assert.match(source, /\(default provider\)/);
});

it("在 Codex++ 里收藏的模型在选择器行尾画星标，取消收藏或还原时拿掉", async () => {
  const source = await readShard();
  assert.match(source, /favorite: entry\.codex_plus_favorite === true/);
  assert.match(source, /favorite: exactKnown\?\.favorite === true/);
  assert.match(source, /codexPlusModelPickerFavoriteClass = "codex-plus-model-group-favorite"/);
  // 星标节点带归属标记，扫描不会把它当成原生标签，也不会自喂循环。
  assert.match(source, /star\.setAttribute\("data-codex-plus-ext", codexPlusModelPickerGroupsExtMark\)/);
  assert.match(source, /content\.querySelector\(`\.\$\{codexPlusModelPickerFavoriteClass\}`\)\?\.remove\(\)/);
});

it("菜单认不出时记一次结构诊断：只在真有目录里的模型时记，不带模型名（#2753）", async () => {
  const source = await readShard();
  const body = source.match(/^  function codexPlusModelPickerReportUnrecognized\(\) \{[^]*?^  \}/m)?.[0];
  assert.ok(body, "诊断函数必须存在");
  const element = (attributes: Record<string, string>, text = "", children: unknown[] = []) => ({
    textContent: text,
    attributes: Object.entries(attributes).map(([name, value]) => ({ name, value })),
    getAttribute: (name: string) => attributes[name] ?? null,
    closest: () => null,
    querySelectorAll: (selector: string) => (selector === '[role="menuitemradio"]' ? children : selector === "[class]" ? children : []),
  });
  const radios = [
    element({ role: "menuitemradio", "data-state": "checked", class: "_Row_abc" }, "GPT-6 Sol（官方）"),
    element({ role: "menuitemradio", class: "_Row_abc" }, "DeepSeek-V4-Pro（DeepSeek）"),
  ];
  const run = (menus: unknown[], catalog: Map<string, unknown>) => {
    const sent: Array<{ event: string; detail: Record<string, unknown> }> = [];
    const state: Record<string, unknown> = {};
    const report = new Function(
      "document", "codexPlusModelPickerGroupsState", "codexPlusModelPickerCatalogExactMap",
      "codexPlusModelPickerNormalizeLoose", "visibleElement", "sendCodexPlusDiagnostic",
      `${body}\nreturn codexPlusModelPickerReportUnrecognized;`,
    )(
      { querySelectorAll: (selector: string) => (selector === '[role="menu"]' ? menus : []) },
      state, () => catalog, (value: string) => value.toLowerCase(), () => true,
      (event: string, detail: Record<string, unknown>) => { sent.push({ event, detail }); },
    );
    report();
    report();
    return sent;
  };
  const catalog = new Map([["gpt-6 sol（官方）", {}]]);
  const menu = element({ role: "menu", "data-side": "top", "data-state": "open", class: "_Menu_x1" }, "", radios);

  const sent = run([menu], catalog);
  assert.equal(sent.length, 1, "每个页面只记一次");
  assert.equal(sent[0].event, "model_picker_groups_menu_unrecognized");
  assert.equal(sent[0].detail.radios, 2);
  assert.equal(sent[0].detail.catalogMatches, 1);
  assert.deepEqual(sent[0].detail.menuData, ["data-side", "data-state"]);
  assert.deepEqual(sent[0].detail.modulePrefixes, ["Menu", "Row"]);
  assert.doesNotMatch(JSON.stringify(sent[0].detail), /GPT|DeepSeek|官方/, "诊断里不能有模型名");

  assert.equal(run([menu], new Map()).length, 0, "目录里没有对应模型（例如别的单选菜单）时不记");
  assert.equal(run([element({ role: "menu" }, "", radios.slice(0, 1))], catalog).length, 0, "只有一个选项的菜单不记");
});

it("认不出归属的行收进同一个「其他供应商」组，不被有名分组切成多段（#2860）", async () => {
  const source = await readShard();
  const groupsOf = new Function(
    `${functionSource(source, "codexPlusModelPickerGroups")}\nreturn codexPlusModelPickerGroups;`,
  )() as (rows: unknown[], defaultProviderName?: string) => Array<{ name: string; entries: unknown[] }>;
  const row = (name: string, provider = "", groupId = "") => ({
    name, provider, groupId, authoritativeGroupId: Boolean(groupId),
  });
  const groups = groupsOf([
    row("a1"),
    row("b1", "供应商 B", "provider-b"),
    row("a2"),
    row("c1", "供应商 C", "provider-c"),
    row("a3"),
  ]);
  const unnamed = groups.filter((group) => !group.name);
  assert.equal(unnamed.length, 1, "无名的行只能有一个分组");
  assert.equal(unnamed[0].entries.length, 3);
  assert.equal(groups.length, 3);
});

it("同一权威分组即使在列表里交错也只生成一个入口", async () => {
  const source = await readShard();
  const groupsOf = new Function(
    `${functionSource(source, "codexPlusModelPickerGroups")}\nreturn codexPlusModelPickerGroups;`,
  )() as (rows: unknown[]) => Array<{ id: string; name: string; entries: Array<{ name: string }> }>;
  const groups = groupsOf([
    { name: "group-1", provider: "模型组", groupId: "groups", authoritativeGroupId: true },
    { name: "hanhe-1", provider: "寒鹤", groupId: "hanhe", authoritativeGroupId: true },
    { name: "group-2", provider: "模型组", groupId: "groups", authoritativeGroupId: true },
    { name: "fusheng-1", provider: "浮生", groupId: "fusheng", authoritativeGroupId: true },
    { name: "hanhe-2", provider: "寒鹤", groupId: "hanhe", authoritativeGroupId: true },
    { name: "group-3", provider: "模型组", groupId: "groups", authoritativeGroupId: true },
  ]);
  assert.deepEqual(groups.map(group => [group.name, group.entries.map(entry => entry.name)]), [
    ["模型组", ["group-1", "group-2", "group-3"]],
    ["寒鹤", ["hanhe-1", "hanhe-2"]],
    ["浮生", ["fusheng-1"]],
  ]);
});

it("同名但不同权威身份不能被合并，无法确认的条目也不猜测身份", async () => {
  const source = await readShard();
  const groupsOf = new Function(
    `${functionSource(source, "codexPlusModelPickerGroups")}\nreturn codexPlusModelPickerGroups;`,
  )() as (rows: unknown[]) => Array<{ id: string; entries: Array<{ name: string }> }>;
  const groups = groupsOf([
    { name: "one", provider: "同名", groupId: "id-a", authoritativeGroupId: true },
    { name: "unknown", provider: "同名", groupId: "", authoritativeGroupId: false },
    { name: "two", provider: "同名", groupId: "id-b", authoritativeGroupId: true },
  ]);
  assert.deepEqual(groups.map(group => group.entries.map(entry => entry.name)), [["one"], ["unknown"], ["two"]]);
});

it("目录快照缺元数据时用记下的权威归属兜底，后缀猜出来的不套给裸名行（#2860）", async () => {
  const source = await readShard();
  const state = {
    providerNames: new Map<string, { name: string; parsed: boolean; groupId?: string }>([
      ["bare-model", { name: "默认供应商", parsed: false, groupId: "provider-default" }],
      ["shared-model", { name: "别家", parsed: true, groupId: "provider:别家" }],
    ]),
  };
  const build = (catalog: unknown) => new Function(
    "codexModelCatalog", "codexPlusModelPickerGroupsState", "providerNameOf",
    "codexPlusModelPickerCatalogAliases", "codexPlusModelPickerRememberProvider",
    `${functionSource(source, "codexPlusModelPickerCatalogProviderMap")}\nreturn codexPlusModelPickerCatalogProviderMap;`,
  )(
    catalog,
    state,
    (entry: { codex_plus_group?: string }) => entry.codex_plus_group || "",
    (displayName: string) => [displayName],
    () => undefined,
  ) as () => Map<string, { provider?: string; groupId?: string }>;

  // 拉取失败：快照里没有元数据。
  const fallback = build({ models: [] })();
  assert.deepEqual(fallback.get("bare-model"), { provider: "默认供应商", groupId: "provider-default", parsed: false });
  assert.equal(fallback.has("shared-model"), false, "从后缀猜的归属不能兜底给裸名行");

  // 快照正常：目录里的权威值优先于记下的旧值。
  const fresh = build({
    models: ["bare-model"],
    modelMetadata: {
      "bare-model": { displayName: "bare-model", codex_plus_group: "新供应商", codex_plus_group_id: "provider-new" },
    },
  })();
  assert.equal(fresh.get("bare-model")?.provider, "新供应商");
  assert.equal(fresh.get("bare-model")?.groupId, "provider-new");
});

it("模型列表按结构定位（模型行的共同父节点），类名只在没有模型行时兜底（#2893）", async () => {
  const source = await readShard();
  const listIn = new Function(`${functionSource(source, "codexPlusModelPickerListIn")}\nreturn codexPlusModelPickerListIn;`)() as (root: unknown) => unknown;
  type Node = { parentElement: Node | null; contains(other: Node): boolean; querySelectorAll(selector: string): Node[]; querySelector(selector: string): Node | null; name: string };
  const node = (name: string, parent: Node | null): Node => {
    const self: Node = {
      name,
      parentElement: parent,
      contains(other) { for (let n: Node | null = other; n; n = n.parentElement) if (n === self) return true; return false; },
      querySelectorAll: () => [],
      querySelector: () => null,
    };
    return self;
  };
  // 根 → 动画容器 → 列表（类名换成什么都行）→ 三个模型行
  const root = node("root", null);
  const motion = node("motion", root);
  const list = node("list-with-any-class", motion);
  const rows = [node("row1", list), node("row2", list), node("row3", list)];
  root.querySelectorAll = (selector) => (selector.includes("menuitemradio") ? rows : []);
  assert.equal(listIn(root), list, "不看类名，取模型行的共同父节点");

  // 还没有模型行：回落到类名，新旧格式都认，且不误中 ModelListMotion-。
  const fallback = node("class-list", root);
  root.querySelectorAll = () => [];
  let asked = "";
  root.querySelector = (selector) => { asked = selector; return fallback; };
  assert.equal(listIn(root), fallback);
  assert.match(asked, /\[class\*="_ModelList_"\]/);
  assert.match(asked, /\[class\^="ModelList-"\], \[class\*=" ModelList-"\]/);

  // 行分散到面板根下的不同分支（共同父节点退到根）：结构变了，也回落到类名。
  const a = node("a", root);
  const b = node("b", root);
  root.querySelectorAll = (selector) => (selector.includes("menuitemradio") ? [node("r1", a), node("r2", b)] : []);
  assert.equal(listIn(root), fallback);

  const matchesNew = (className: string) => className.startsWith("ModelList-") || className.includes(" ModelList-");
  assert.equal(matchesNew("ModelList-I4a0SH"), true);
  assert.equal(matchesNew("ModelListMotion-iyH7rX"), false);
});
