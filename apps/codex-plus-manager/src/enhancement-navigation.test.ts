import assert from "node:assert/strict";
import { test } from "node:test";
import { managerNavigationDestination } from "./enhancement-navigation.ts";

test("old settings links with a service section open the enhancement page", () => {
  for (const section of ["stepwise", "dictation"] as const) {
    const intent = { page: "settings", section } as const;
    assert.deepEqual(managerNavigationDestination(intent), { route: "enhance" });
    assert.deepEqual(intent, { page: "settings", section });
  }
  // fork 的服务端 Web 搜索也属于增强页分节；上游结构只保留页面路由，不返回分节。
  const webSearch = { page: "settings", section: "webSearch" } as const;
  assert.deepEqual(managerNavigationDestination(webSearch), { route: "gateway" });
  assert.deepEqual(webSearch, { page: "settings", section: "webSearch" });
});

test("enhancement links open the enhancement page whatever the section", () => {
  assert.deepEqual(managerNavigationDestination({ page: "enhance" }), { route: "enhance" });
  for (const section of ["stepwise", "dictation"] as const) {
    assert.deepEqual(managerNavigationDestination({ page: "enhance", section }), { route: "enhance" });
  }
  assert.deepEqual(managerNavigationDestination({ page: "enhance", section: "webSearch" }), { route: "gateway" });
});

test("ordinary manager settings links still open settings", () => {
  assert.deepEqual(managerNavigationDestination({ page: "settings" }), { route: "settings" });
});

test("pending provider recovery opens session maintenance", () => {
  assert.deepEqual(managerNavigationDestination({ page: "sessions" }), { route: "sessions" });
});

test("侧栏发布只把目标包交给拓展页的确认框", () => {
  assert.deepEqual(managerNavigationDestination({ page: "userScripts", section: "publish:my-notes" }), { route: "userScripts", publishId: "my-notes" });
  assert.deepEqual(managerNavigationDestination({ page: "userScripts" }), { route: "userScripts" });
});

test("plugin market navigation opens its own page", () => {
  assert.deepEqual(managerNavigationDestination({ page: "pluginMarket" }), { route: "pluginMarket" });
  assert.deepEqual(managerNavigationDestination({ page: "pluginMarket", section: "dictation" }), { route: "pluginMarket" });
});

test("Codex 里的微信连接页跳到管理器的微信页", () => {
  assert.deepEqual(managerNavigationDestination({ page: "weixin" }), { route: "weixin" });
  assert.deepEqual(managerNavigationDestination({ page: "weixin", section: "dictation" }), { route: "weixin" });
});
