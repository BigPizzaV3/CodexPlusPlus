import assert from "node:assert/strict";
import { it } from "node:test";
import {
  AUTO_COVER_PALETTE_COUNT,
  autoCoverPalette,
  buildExtensionShareMarkdown,
  extensionDeepLinkUrl,
  extensionWebPlazaUrl,
  formatAutoCoverLabels,
  resolveSafetyProfile,
} from "./extension-ecosystem-model.ts";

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
