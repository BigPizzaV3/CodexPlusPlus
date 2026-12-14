import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const source = readFileSync(new URL("../../../assets/inject/renderer-inject.js", import.meta.url), "utf8");
const extract = (name: string) => source.match(new RegExp(`^  function ${name}\\([^]*?^  \\}`, "m"))![0];

test("all built-in and extension pages mount into one native workspace content layer", () => {
  const parent = { appendChild(node: { parentElement: unknown }) { node.parentElement = this; } };
  let observed = 0;
  const mount = new Function("document", "markCodexPlusExtensionNode", "observeCodexPlusPageLayout", `
    function codexPlusNativePageContext() { return { location: {} }; }
    ${extract("mountCodexPlusPage")}
    return mountCodexPlusPage;
  `)({ querySelector: () => parent }, () => {}, () => observed++);
  const overlay = { dataset: {} as Record<string, string>, parentElement: null, getAttribute: () => null, style: { removeProperty() {} } };
  mount(overlay, "tasks");
  assert.equal(overlay.parentElement, parent);
  assert.equal(overlay.dataset.codexPlusWorkspacePage, "true");
  assert.equal(overlay.dataset.codexPlusRoute, "tasks");
  assert.equal(observed, 1);
  for (const name of ["openCodexPlusModal", "openCodexPlusProviderPage", "openCodexPlusRemoteControlPage",
    "openCodexPlusWeixinConnectPage", "openCodexPlusTaskBoardPage", "openCodexPlusModalForExtension"]) {
    assert.match(extract(name), /mountCodexPlusPage\(overlay,/);
  }
  assert.match(source, /\.\$\{codexPlusPageClass\}\s*\{[^}]*z-index: 2147482000;/);
  assert.match(source, /\.\$\{codexPlusPageClass\}\[data-codex-plus-workspace-page\]\s*\{[^}]*z-index: 1;/);
  assert.match(source, /:not\(\[data-codex-plus-workspace-page\]\)\) \.codex-plus-rail-peek \{\s*z-index: 2147482003;/);
  assert.match(source, /html:has\(body > \.\$\{codexPlusPageClass\}:not\(\[data-codex-plus-workspace-page\]\)\) \[data-app-shell-titlebar\] \{\s*visibility: visible !important;\s*z-index: 2147482001 !important;/);
  assert.doesNotMatch(source, /html\[data-codex-plus-page-open\][^{]*(?:data-radix-popper-content-wrapper|ApplicationMenuTopBar)[^{]*\{[^}]*z-index:/);
});

test("活动页内的标题栏只恢复原生返回、前进和侧栏开关，不露出会话标题", () => {
  const active = 'html[data-codex-plus-page-open] [data-app-shell-active-page="true"]';
  assert.ok(source.includes(`${active} {\n        visibility: hidden !important;`));
  const header = `${active} [data-app-shell-titlebar]`;
  assert.ok(source.includes(`${header} :is([data-app-shell-sidebar-history], [data-app-shell-sidebar-trigger]) {\n        visibility: visible !important;`));
  assert.ok(!source.includes(`${header} {\n        visibility: visible`));
});

test("native selection styling includes Explore without suppressing registered rail entries", () => {
  const selector = 'html[data-codex-plus-page-open] nav[data-app-navigation-rail] button[aria-current="page"]:not([data-codex-plus-rail] button, :hover, [aria-expanded="true"], [data-state="open"])';
  assert.ok(source.includes(`${selector}::before`));
  assert.ok(source.includes(`${selector} {`));
});

test("rebuilding the app rail restores the mounted page selection after all entries are installed", () => {
  const calls: unknown[][] = [];
  let entry: string | null = "tasks";
  let selected = false;
  const install = new Function("document", "entry", "calls", `
    const codexPlusRailPluginMarketId = "rail-plugins";
    const codexPlusSidebarPluginMarketId = "sidebar-plugins";
    const codexPlusRailSelector = "nav[data-app-navigation-rail]";
    function installCodexPlusRailNavigation() { return true; }
    function detachCodexPlusSidebarNavigation() {}
    function refreshCodexPlusRailNavigation() { calls.push(["refresh"]); }
    function codexPlusActiveEntry() { return entry(); }
    function setCodexPlusSidebarNavActive(...args) { calls.push(args); }
    function setCodexPlusExtensionNavActive(id) { calls.push(["extension", id]); }
    ${extract("installCodexPlusNavigationEntries")}
    return installCodexPlusNavigationEntries;
  `)({
    getElementById: () => null,
    querySelector: (selector: string) => {
      assert.equal(selector, 'nav[data-app-navigation-rail] [data-codex-plus-rail] > button[aria-current="page"]');
      return selected ? {} : null;
    },
  }, () => entry, calls);
  install();
  assert.deepEqual(calls.splice(0), [["refresh"], [true, "tasks"]]);
  entry = "ext:third-party";
  install();
  assert.deepEqual(calls.splice(0), [["refresh"], ["extension", "third-party"]]);
  selected = true;
  install();
  assert.deepEqual(calls.splice(0), [["refresh"]]);
  entry = null;
  selected = false;
  install();
  assert.deepEqual(calls, [["refresh"]]);
});
