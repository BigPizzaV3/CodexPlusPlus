import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { applyPluginInstallation, filterMarketPlugins, mergePluginMarketCatalog, pluginMarketConnector, pluginMarketPage, pluginMarketShelves, PluginMarketRequests, type MarketCatalogs, type MarketPlugin, type MarketResult, type MarketSection } from "./plugin-market-model.ts";

function plugin(id: string, overrides: Partial<MarketPlugin> = {}): MarketPlugin {
  return {
    id, name: id, displayName: id, description: "", version: "1.0", author: "", tags: [],
    license: "MIT", path: `plugins/${id}`, tree: "tree", bytes: 100, skills: 1,
    requiresAuth: false, installed: false, installedVersion: "", updateAvailable: false,
    ...overrides,
  };
}

function catalog(source: "public" | "full", plugins: MarketPlugin[]): MarketResult {
  return { status: "ok", message: "", source, repository: "owner/cache", total: plugins.length, plugins };
}

test("search matches multiple terms across plugin metadata without changing entries", () => {
  const entries = [
    plugin("data-browser", { displayName: "数据浏览", description: "Browse SQL records", author: "Example", tags: ["analytics"] }),
    plugin("other", { description: "Browse files", tags: ["files"] }),
  ];
  for (const query of [" DATA-BROWSER ", "数据浏览", "SQL analytics", "example records"]) {
    assert.deepEqual(filterMarketPlugins(entries, query, "all"), [entries[0]]);
  }
  assert.deepEqual(filterMarketPlugins(entries, "SQL files", "all"), []);
  assert.deepEqual(filterMarketPlugins(entries, " \n ", "all"), entries);
  assert.equal(entries[0].installed, false);
});

test("installed and update filters combine with the search", () => {
  const entries = [
    plugin("new"),
    plugin("installed", { installed: true, installedVersion: "1.0" }),
    plugin("outdated", { installed: true, installedVersion: "0.9", updateAvailable: true }),
  ];
  assert.deepEqual(filterMarketPlugins(entries, "", "installed").map((entry) => entry.id), ["installed", "outdated"]);
  assert.deepEqual(filterMarketPlugins(entries, "", "updates").map((entry) => entry.id), ["outdated"]);
  assert.deepEqual(filterMarketPlugins(entries, "new", "installed"), []);
  assert.deepEqual(filterMarketPlugins([plugin("short", { shortDescription: "Read Slack" })], "slack", "all").map((entry) => entry.id), ["short"]);
});

test("shelves follow the official directory like the Codex plugins page", () => {
  const entries = [
    plugin("slack", { category: "Communication" }),
    plugin("figma", { category: "Creativity" }),
    plugin("canva", { category: "Creativity" }),
    plugin("stray", { category: "Developer Tools" }),
    plugin("odd", { category: "Something Else" }),
    plugin("bare"),
  ];
  const sections: MarketSection[] = [
    { slug: "featured", title: { en: "Featured", zh: "热门" }, curated: true, plugins: ["figma", "missing"] },
    { slug: "communication", title: { en: "Communication", zh: "沟通" }, curated: false, plugins: ["slack", "figma"] },
    { slug: "creativity", title: { en: "Creativity", zh: "创意" }, curated: false, plugins: ["canva", "figma"] },
    { slug: "developer-tools", title: { en: "Developer Tools", zh: "开发者工具" }, curated: false, plugins: [] },
    { slug: "other", title: { en: "Other", zh: "其他" }, curated: false, plugins: [] },
  ];
  const shelves = pluginMarketShelves(entries, sections, "zh");
  // 合集照列，分类里一个插件只在第一个列到它的分类；没列到的按包里的分类，认不出的和没分类的进「其他」。
  assert.deepEqual(shelves.map((shelf) => [shelf.title, shelf.plugins.map((entry) => entry.id)]), [
    ["热门", ["figma"]],
    ["沟通", ["slack", "figma"]],
    ["创意", ["canva"]],
    ["开发者工具", ["stray"]],
    ["其他", ["odd", "bare"]],
  ]);
  assert.equal(pluginMarketShelves(entries, sections, "en")[0].title, "Featured");
  // 目录里没有「其他」时补一组；旧索引没有分组时不分组。
  assert.deepEqual(pluginMarketShelves(entries, sections.slice(0, 2), "zh").map((shelf) => [shelf.slug, shelf.plugins.length]), [["featured", 1], ["communication", 2], ["other", 4]]);
  assert.deepEqual(pluginMarketShelves(entries, [], "zh"), []);
});

test("50-entry pages clamp after a search or installation removes rows", () => {
  const entries = Array.from({ length: 101 }, (_, index) => plugin(String(index)));
  assert.equal(pluginMarketPage(entries, 0).visible.length, 50);
  assert.equal(pluginMarketPage(entries, 1).visible[0].id, "50");
  assert.deepEqual(pluginMarketPage(entries, 2).visible.map((entry) => entry.id), ["100"]);
  const narrowed = pluginMarketPage(entries.slice(0, 12), 2);
  assert.equal(narrowed.currentPage, 0);
  assert.equal(narrowed.totalPages, 1);
  assert.equal(narrowed.visible.length, 12);
  assert.deepEqual(pluginMarketPage([], 20), { currentPage: 0, totalPages: 1, visible: [] });
  assert.equal(pluginMarketPage(entries, -1).currentPage, 0);
  assert.equal(pluginMarketPage(entries, Number.NaN).currentPage, 0);
});

test("successful installation updates only its source and ID, preserving same-name variants", () => {
  const first = plugin("first", { name: "same-name" });
  const variant = plugin("second", { name: "same-name" });
  const catalogs: MarketCatalogs = { public: catalog("public", [first]), full: catalog("full", [first, variant]) };
  const installed = { ...first, installed: true, installedVersion: "1.0" };
  const next = applyPluginInstallation(catalogs, "full", installed);
  assert.equal(next.full?.plugins[0].installed, true);
  assert.equal(next.full?.plugins[1], variant);
  assert.equal(next.full?.plugins[1].installed, false);
  assert.equal(next.public, catalogs.public);
  assert.equal(next.public?.plugins[0].installed, false);
  assert.equal(catalogs.full?.plugins[0].installed, false);
});

test("search follows the actual installation key through migration and uninstall", () => {
  const legacy = plugin("notes-v2", {
    name: "notes", installed: true, marketplaceName: "full", installedConfigKey: "notes@public",
  });
  const variant = plugin("other", { name: "notes", installed: true, marketplaceName: "different" });
  const initial = catalog("full", [legacy, variant]);
  assert.deepEqual(filterMarketPlugins(initial.plugins, "notes@public", "installed"), [legacy]);
  const updated = applyPluginInstallation({ full: initial }, "full", { ...legacy, installedConfigKey: "notes@full" });
  assert.deepEqual(filterMarketPlugins(updated.full!.plugins, "notes@public", "installed"), []);
  assert.deepEqual(filterMarketPlugins(updated.full!.plugins, "notes@full", "installed"), [updated.full!.plugins[0]]);
  const removed = applyPluginInstallation(updated, "full", { ...legacy, installed: false, uninstallPending: true });
  assert.equal(removed.full!.plugins[0].installedConfigKey, undefined);
  assert.equal(removed.full!.plugins[0].uninstallPending, false);
  assert.deepEqual(filterMarketPlugins(removed.full!.plugins, "notes@different", "installed"), [variant]);
});

test("installation status updates keep catalog metadata and ignore unknown IDs", () => {
  const entry = plugin("existing", { version: "2.0", tags: ["search"], updateAvailable: true });
  const catalogs = { public: catalog("public", [entry]) };
  const next = applyPluginInstallation(catalogs, "public", { ...entry, description: "different", installed: true, installedVersion: "2.0", updateAvailable: false });
  assert.equal(next.public?.plugins[0].description, entry.description);
  assert.equal(next.public?.plugins[0].tags, entry.tags);
  assert.equal(next.public?.plugins[0].updateAvailable, false);
  assert.equal(applyPluginInstallation(catalogs, "public", plugin("unknown")), catalogs);
  assert.equal(applyPluginInstallation(catalogs, "full", entry), catalogs);
});

test("reading the first catalog cannot start a plugin installation", () => {
  const requests = new PluginMarketRequests();
  assert.equal(requests.beginCatalog(), null);
  assert.equal(requests.beginInstall(), null);
  requests.activate();
  const catalogRequest = requests.beginCatalog()!;
  assert.equal(requests.beginInstall(), null);
  assert.equal(requests.isCurrentCatalog(catalogRequest), true);
  requests.finishCatalog(catalogRequest);
  assert.notEqual(requests.beginInstall(), null);
});

test("installations serialize and prevent catalog refresh even before a repaint", () => {
  const requests = new PluginMarketRequests();
  requests.activate();
  const first = requests.beginInstall()!;
  assert.equal(requests.beginInstall(), null);
  assert.equal(requests.beginCatalog(), null);
  assert.equal(requests.finishInstall(first), true);
  assert.equal(requests.finishInstall(first), false);
  const second = requests.beginInstall()!;
  assert.equal(requests.isCurrentInstall(first), false);
  assert.equal(requests.isCurrentInstall(second), true);
});

test("route disposal invalidates late catalog and installation responses, including reactivation", () => {
  const requests = new PluginMarketRequests();
  requests.activate();
  const oldCatalog = requests.beginCatalog()!;
  requests.dispose();
  requests.activate();
  const currentCatalog = requests.beginCatalog()!;
  assert.equal(requests.isCurrentCatalog(oldCatalog), false);
  assert.equal(requests.finishCatalog(oldCatalog), false);
  assert.equal(requests.isCurrentCatalog(currentCatalog), true);
  requests.finishCatalog(currentCatalog);
  const oldInstall = requests.beginInstall()!;
  requests.dispose();
  requests.activate();
  const currentInstall = requests.beginInstall()!;
  assert.equal(requests.isCurrentInstall(oldInstall), false);
  assert.equal(requests.finishInstall(oldInstall), false);
  assert.equal(requests.isCurrentInstall(currentInstall), true);
});

test("a failed refresh finishes its request without changing already-installed catalog state", () => {
  const installed = plugin("local", { installed: true, installedVersion: "1.0" });
  const catalogs = { public: catalog("public", [installed]) };
  const requests = new PluginMarketRequests();
  requests.activate();
  const refresh = requests.beginCatalog()!;
  const failed = { ...catalog("public", []), status: "failed", message: "network unavailable" };
  const result = mergePluginMarketCatalog(catalogs, "public", failed);
  assert.equal(result, catalogs);
  assert.equal(mergePluginMarketCatalog(catalogs, "public", catalog("full", [])), catalogs);
  assert.equal(requests.finishCatalog(refresh), true);
  assert.equal(result.public?.plugins[0], installed);
  assert.equal(result.public?.plugins[0].installed, true);
  const fresh = catalog("public", [installed, plugin("new")]);
  assert.equal(mergePluginMarketCatalog(catalogs, "public", fresh).public, fresh);
  assert.notEqual(requests.beginInstall(), null);
});

test("uninstall result clears installed state only for the exact source and id (#2701)", () => {
  const installed = plugin("shared", { installed: true, installedVersion: "1.0" });
  const catalogs: MarketCatalogs = {
    public: catalog("public", [installed, plugin("other", { installed: true, installedVersion: "1.0" })]),
    full: catalog("full", [installed]),
  };
  const next = applyPluginInstallation(catalogs, "public", { ...installed, installed: false, installedVersion: "", updateAvailable: false });
  assert.deepEqual(next.public?.plugins.map((item) => [item.id, item.installed, item.installedVersion]), [["shared", false, ""], ["other", true, "1.0"]]);
  assert.equal(next.full?.plugins[0].installed, true);
});

test("manager plugin details offer an in-app confirmed uninstall for installed plugins (#2701)", () => {
  const source = readFileSync(new URL("./PluginMarketScreen.tsx", import.meta.url), "utf8");
  assert.match(source, /invoke<InstallResult>\("uninstall_plugin_market_item"/);
  assert.match(source, /await appConfirm\(/);
  assert.doesNotMatch(source, /window\.confirm\(|[^.\w]confirm\(/);
  assert.match(source, /detailPlugin\.installed \? \(\s*<button aria-label=\{tf\("卸载插件 \{0\}"[^>]*onClick=\{\(\) => fromDetails\(uninstall, detailPlugin\)\}/);
  // 详情弹窗在顶层，先关掉再弹确认框，确认框才不会被它盖住。
  assert.match(source, /const fromDetails = [^;]*\{\s*detailDialog\.current\?\.close\(\);\s*void action\(plugin\);/);
});

test("connector kind tells where the plugin's connector signs in; old indexes only know it has one", () => {
  assert.equal(pluginMarketConnector(plugin("plain")), "none");
  assert.equal(pluginMarketConnector(plugin("old", { requiresAuth: true })), "unknown");
  assert.equal(pluginMarketConnector(plugin("hosted", { requiresAuth: true, hasApps: true })), "hosted");
  // 两种都带时能在本机登录 MCP，不算「只能靠 ChatGPT」。
  assert.equal(pluginMarketConnector(plugin("both", { requiresAuth: true, hasApps: true, hasMcp: true })), "mcp");
  assert.equal(pluginMarketConnector(plugin("mcp", { requiresAuth: true, hasMcp: true })), "mcp");
});
