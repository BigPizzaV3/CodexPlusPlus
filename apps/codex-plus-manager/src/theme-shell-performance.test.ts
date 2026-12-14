import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { it } from "node:test";

const asset = (name: string) => readFile(new URL(`../../../assets/inject/${name}`, import.meta.url), "utf8");

for (const platform of ["windows"]) {
  it(`${platform}: removes stylesheet :has() dependencies from base and community themes`, async () => {
    const renderer = await asset(`upstream/dream-skin/${platform}/renderer-inject.js`);
    const css = [
      await asset(`upstream/dream-skin/${platform}/dream-skin.css`),
      await asset("dream-skin-native-shell-compat.css"),
      await asset("dream-skin-community-compat.css"),
    ].join("\n");
    const start = renderer.indexOf("  const CSS_PREDICATES =");
    const end = renderer.indexOf("  const ART =", start);
    assert.ok(start >= 0 && end > start);
    const compile = new Function("cssText", `${renderer.slice(start, end)}\nreturn cssText;`);
    const compiled = compile(css);
    // 不仅检查新规则：防止添加样式后遗漏预计算表，重新引入常驻依赖。
    assert.doesNotMatch(compiled.replace(/\/\*[\s\S]*?\*\//g, ""), /:has\(/);
  });
}

it("removes the old popup parent rule during reinjection", async () => {
  const pageSource = await asset("renderer-inject/40-backend-settings.js");
  const extract = (source: string, name: string) => {
    const match = source.match(new RegExp(`^  function ${name}\\([^]*?^  \\}`, "m"));
    assert.ok(match, name);
    return match[0];
  };
  let open = false;
  const nodes = new Map([["codex-delete-style-page-popups", { remove() { nodes.delete("codex-delete-style-page-popups"); } }]]);
  const attributes = new Map<string, string>();
  const document = {
    getElementById: (id: string) => nodes.get(id),
    querySelector: (selector: string) => open && [".codex-plus-page-overlay", "body > .codex-plus-page-overlay:not([data-codex-plus-workspace-page])"].includes(selector) ? {} : null,
    documentElement: {
      toggleAttribute: (name: string, show: boolean) => show ? attributes.set(name, "") : attributes.delete(name),
      setAttribute: (name: string, value: string) => attributes.set(name, value),
      removeAttribute: (name: string) => attributes.delete(name),
      style: { setProperty() {}, removeProperty() {} },
    },
  };
  const sync = new Function("document", `
    const styleId = "codex-delete-style";
    const codexPlusIsWindowsPlatform = true;
    const codexPlusPageClass = "codex-plus-page-overlay";
    const codexPlusRailSelector = "nav[data-app-navigation-rail]";
    const codexPlusRailDestinationSelector = "[data-sidebar-destination]";
    const window = {};
    ${extract(pageSource, "syncCodexPlusLegacyPageStacking")}
    ${extract(pageSource, "syncCodexPlusRailNativeSelection")}
    return syncCodexPlusRailNativeSelection;
  `)(document);
  sync();
  assert.equal(nodes.size, 0);
  open = true;
  sync();
  sync();
  assert.equal(nodes.size, 0, "repeated scans must not recreate the stylesheet");
  assert.equal(attributes.has("data-codex-plus-page-open"), true);
  assert.equal(attributes.has("data-codex-plus-legacy-page-open"), true);
  open = false;
  sync();
  assert.equal(nodes.size, 0);
  assert.equal(attributes.has("data-codex-plus-page-open"), false);
  assert.equal(attributes.has("data-codex-plus-legacy-page-open"), false);
  open = true;
  sync();
  assert.equal(nodes.size, 0);
});

it("leaves native popup stacking untouched on every platform", async () => {
  const source = await asset("renderer-inject/10-style.js");
  const install = source.match(/^  function installStyle\([^]*?^  \}/m)![0];
  const names = [...new Set(["styleId", "codexDeleteStyleVersion",
    ...Array.from(install.matchAll(/\$\{([A-Za-z_$][A-Za-z0-9_$]*)/g), m => m[1])])];
  for (const windows of [false, true]) {
    let text = "";
    const document = {
      getElementById: () => null,
      createElement: () => ({id: "", dataset: {}, textContent: ""}),
      documentElement: {appendChild: (style: {textContent: string}) => {text = style.textContent;}},
    };
    new Function("document", ...names, `${install}\ninstallStyle();`)(document,
      ...names.map(name => name === "codexPlusIsWindowsPlatform" ? windows : name === "selectors" ? {} : name));
    assert.doesNotMatch(text, /html\[data-codex-plus-page-open\] div:has\(/);
  }
});
