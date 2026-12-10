import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const source = readFileSync(new URL("../../../assets/inject/renderer-inject.js", import.meta.url), "utf8");
const extract = (name: string) => source.match(new RegExp(`^  function ${name}\\([^]*?^  \\}`, "m"))![0];

test("all built-in and extension pages mount into one native workspace content layer", () => {
  const parent = { appendChild(node: { parentElement: unknown }) { node.parentElement = this; } };
  let observed = 0;
  const mount = new Function("document", "markCodexPlusExtensionNode", "observeCodexPlusPageLayout", `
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
  assert.match(source, /\.\$\{codexPlusPageClass\}\s*\{[^}]*z-index: 1;/);
  assert.doesNotMatch(source, /html\[data-codex-plus-page-open\][^{]*(?:data-radix-popper-content-wrapper|ApplicationMenuTopBar)[^{]*\{[^}]*z-index:/);
});
