import assert from "node:assert/strict";
import { it } from "node:test";
import {
  AUTO_COVER_PALETTE_COUNT,
  autoCoverPalette,
  buildExtensionShareMarkdown,
  extensionDeepLinkUrl,
  extensionImages,
  extensionWebPlazaUrl,
  formatAutoCoverLabels,
  installedExtensions,
  resolveSafetyProfile,
} from "./extension-ecosystem-model.ts";

it("本地开关、发布和删除只绑定同仓库、同 id、目录一致的用户包", () => {
  const script = {
    key: "user:board", name: "Board", source: "user", kind: "package" as const,
    enabled: true, status: "loaded", error: "",
    package: { repo: "Alice/Board", id: "board", version: "1.1.0-dev", description: "", engine: 1, routes: [] },
  };
  const installed = installedExtensions([script]);
  assert.equal(installed.forPackage({ repo: "alice/board", id: "board" }), script);
  assert.equal(installed.forPackage({ repo: "alice/board", id: null }), script);
  assert.equal(installed.forPackage({ repo: "bob/board", id: "board" }), undefined);
  assert.equal(installed.forPackage({ repo: "alice/board", id: "renamed" }), undefined);
  const other = { ...script, key: "user:renamed", package: { ...script.package, id: "renamed" } };
  assert.equal(installedExtensions([script, other]).forPackage({ repo: "alice/board", id: null }), undefined);
  for (const invalid of [{ ...script, source: "builtin" }, { ...script, key: "user:renamed" }]) {
    assert.equal(installedExtensions([invalid]).forPackage(script.package), undefined);
  }
});

it("预览先展示本地图片，去重后补齐市场和发布截图", () => {
  const local = "codexpp-preview:user:board:3";
  const detail = "https://example.test/detail.png";
  const market = "https://example.test/cover.png";
  assert.deepEqual(extensionImages({ preview: local, screenshots: [local, detail] }, { screenshots: [detail, market] }), [local, detail, market]);
  assert.deepEqual(extensionImages({ preview: "" }, { screenshots: ["file:///folder/cover.png", "http://local/a", market] }), [market]);
});

it("resolveSafetyProfile classifies permissions into appearance / readonly / standard / elevated", () => {
  const base = { backend: null, hooks: [], gatewayRequest: 0, gatewayResponse: 0, tools: [], routes: [], renderer: ["main.js"] };
  assert.equal(resolveSafetyProfile(base).level, "appearance");
  assert.equal(resolveSafetyProfile({ ...base, routes: ["/usage/history"] }).level, "readonly");
  assert.equal(resolveSafetyProfile({ ...base, skills: ["skills/review"] }).level, "standard");
  assert.equal(resolveSafetyProfile({ ...base, backend: "backend/main.mjs" }).level, "elevated");
});

it("share and deep link helpers produce valid codexplusplus:// and codexpp.cc URLs", () => {
  assert.equal(extensionWebPlazaUrl("alice/demo"), "https://codexpp.cc/extensions.html?repo=alice%2Fdemo");
  assert.equal(
    extensionDeepLinkUrl("alice/demo", { source: "publish" }),
    "codexplusplus://v1/extension/install?repo=alice%2Fdemo&source=publish",
  );
  const md = buildExtensionShareMarkdown({ name: "Demo", repo: "alice/demo", description: "测试描述", version: "1.0.0" });
  assert.match(md, /### Demo v1\.0\.0/);
  assert.match(md, /https:\/\/codexpp\.cc\/extensions\.html\?repo=alice%2Fdemo/);
  assert.match(md, /codexplusplus:\/\/v1\/extension\/install\?repo=alice%2Fdemo/);
});

it("autoCoverPalette deterministically maps seeds into valid palette slots", () => {
  const first = autoCoverPalette("BigPizzaV3/codexpp-rice-maid-pet");
  const second = autoCoverPalette("bigpizzav3/codexpp-rice-maid-pet");
  assert.equal(first, second);
  assert.ok(first >= 0 && first < AUTO_COVER_PALETTE_COUNT);
  assert.equal(AUTO_COVER_PALETTE_COUNT, 8);
  const empty = autoCoverPalette("");
  assert.ok(empty >= 0 && empty < AUTO_COVER_PALETTE_COUNT);
});

it("formatAutoCoverLabels extracts owner eyebrow and repo slug without duplicating card title", () => {
  assert.deepEqual(
    formatAutoCoverLabels("YOUIMARK/codexpp-hide-sidebar", "隐藏 Codex++ 侧栏按钮"),
    { eyebrow: "@YOUIMARK", slug: "codexpp-hide-sidebar" },
  );
  assert.deepEqual(
    formatAutoCoverLabels("agent-pet · v1.0.0", "Agent 桌宠"),
    { eyebrow: "Codex++", slug: "agent-pet · v1.0.0" },
  );
  assert.deepEqual(
    formatAutoCoverLabels("同名拓展", "同名拓展"),
    { eyebrow: "Codex++", slug: "extension" },
  );
});
