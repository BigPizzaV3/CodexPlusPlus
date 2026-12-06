import assert from "node:assert/strict";
import { it } from "node:test";
import {
  BUILTIN_STARTER_PACKS,
  buildExtensionShareMarkdown,
  extensionDeepLinkUrl,
  extensionWebPlazaUrl,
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

it("starter packs contain valid owner/repo slugs", () => {
  assert.ok(BUILTIN_STARTER_PACKS.length >= 3);
  for (const pack of BUILTIN_STARTER_PACKS) {
    assert.ok(pack.items.length >= 3);
    for (const item of pack.items) {
      assert.match(item.repo, /^[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+$/);
    }
  }
});
