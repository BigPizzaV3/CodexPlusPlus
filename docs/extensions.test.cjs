const assert = require("node:assert/strict");
const { test } = require("node:test");
const plaza = require("./extensions.js");

test("resolveAssetUrl allows GitHub URLs and safe relative paths, rejects third-party hosts and traversal", () => {
  assert.equal(
    plaza.resolveAssetUrl("assets/preview.png", "alice/demo", "main"),
    "https://raw.githubusercontent.com/alice/demo/main/assets/preview.png",
  );
  assert.equal(
    plaza.resolveAssetUrl("https://raw.githubusercontent.com/alice/demo/main/shot.png", "alice/demo", "main"),
    "https://raw.githubusercontent.com/alice/demo/main/shot.png",
  );
  assert.equal(plaza.resolveAssetUrl("https://evil.example/tracker.png", "alice/demo", "main"), "");
  assert.equal(plaza.resolveAssetUrl("../secret.png", "alice/demo", "main"), "");
});

test("computeSafetyProfile distinguishes appearance, readonly, standard, and elevated", () => {
  assert.equal(plaza.computeSafetyProfile({ renderer: ["main.js"] }).level, "appearance");
  assert.equal(plaza.computeSafetyProfile({ renderer: ["main.js"], permissions: { routes: ["/usage/history"] } }).level, "readonly");
  assert.equal(plaza.computeSafetyProfile({ skills: ["skills/a"] }).level, "standard");
  assert.equal(plaza.computeSafetyProfile({ backend: { script: "bg.mjs" } }).level, "elevated");
  assert.equal(plaza.computeSafetyProfile({ gateway: { request: [{ script: "r.mjs" }] } }).level, "elevated");
});

test("isLowQualityEntry flags smoke-test and nameless numeric placeholders without flagging real extensions", () => {
  assert.equal(plaza.isLowQualityEntry({ repo: "BigPizzaV3/codexpp-publish-smoke-test", id: "smoke", name: "Smoke", description: "实测包，可以删除", stars: 0 }), true);
  assert.equal(plaza.isLowQualityEntry({ repo: "jkmmd/1", id: "1", name: "1", description: "", stars: 0 }), true);
  assert.equal(plaza.isLowQualityEntry({ repo: "YOUIMARK/codexpp-usage-statusline", id: "usage-statusline", name: "Usage Statusline", description: "显示状态栏", stars: 2 }), false);
});

test("deep link and share link encode repo and channel cleanly", () => {
  const communityLink = plaza.buildInstallDeepLink({ repo: "alice/codexpp-demo", id: "demo", channel: "community" });
  assert.equal(communityLink, "codexplusplus://v1/extension/install?repo=alice%2Fcodexpp-demo&source=web-plaza");
  const curatedLink = plaza.buildInstallDeepLink({ repo: "BigPizzaV3/codexpp-demo", id: "demo", channel: "official" });
  assert.equal(curatedLink, "codexplusplus://v1/extension/install?repo=BigPizzaV3%2Fcodexpp-demo&id=demo&channel=official&source=web-plaza");
  assert.equal(plaza.buildShareLink("alice/codexpp-demo"), "https://codexpp.cc/extensions.html?repo=alice%2Fcodexpp-demo");
});
