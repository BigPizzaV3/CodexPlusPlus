// 真实 Chromium 回归；沿用现有测试的 NODE_PATH / CODEX_TEST_BROWSER_PATH。
const fs = require("node:fs");
const path = require("node:path");
const assert = require("node:assert/strict");
const { chromium } = require("playwright");
const root = path.resolve(__dirname, "..");
const styles = fs.readFileSync(path.join(root, "assets/inject/renderer-inject/10-style.js"), "utf8");
const pages = fs.readFileSync(path.join(root, "assets/inject/renderer-inject/40-backend-settings.js"), "utf8");
const sync = pages.match(/^  function syncCodexPlusLegacyPageStacking\([^]*?^  \}/m)?.[0];
assert.ok(sync);
const stacking = styles.match(/html\[data-codex-plus-legacy-page-open\][^{]+\{[^}]+\}/g)?.join("\n");
assert.ok(stacking);
assert.equal(stacking.includes(":has("), false);

(async () => {
  const browser = await chromium.launch({ headless: true, executablePath: process.env.CODEX_TEST_BROWSER_PATH || undefined });
  try {
    const page = await browser.newPage({ viewport: { width: 1000, height: 700 } });
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    await page.setContent(`<style>
      body{margin:0} aside{position:absolute;inset:0 auto 0 0;width:300px;z-index:10}
      [data-sidebar-navigation-root]{height:100%;background:#666}
      .codex-plus-page-overlay{position:absolute;inset:40px 0 0 40px;z-index:2147482000;background:#111}
      [data-app-shell-titlebar]{position:absolute;inset:0 0 auto;height:40px}
      .codex-plus-rail-peek{position:absolute;inset:100px auto auto 0;width:200px;height:200px}
      ${stacking}
      </style><aside class="app-shell-left-panel"><div id="nav" data-sidebar-navigation-root></div></aside>
      <header data-app-shell-titlebar></header><main></main>`);
    await page.evaluate(`(() => {const codexPlusPageClass="codex-plus-page-overlay";${sync};window.syncStacking=syncCodexPlusLegacyPageStacking})()`);
    const tick = () => page.evaluate(() => new Promise(resolve => requestAnimationFrame(resolve)));
    const state = () => page.evaluate(() => ({
      legacy: document.documentElement.hasAttribute("data-codex-plus-legacy-page-open"),
      peek: document.querySelector("aside").hasAttribute("data-codex-plus-native-peek-open"),
      z: getComputedStyle(document.querySelector("aside")).zIndex,
      hit: document.elementFromPoint(100, 150)?.id,
      observed: Boolean(window.__codexPlusLegacyPageStacking),
    }));
    await page.evaluate(() => {
      document.querySelector("main").innerHTML='<div data-sidebar-navigation-root class="sidebar-popover-background"></div>';
      window.syncStacking();
    });
    assert.deepEqual(await state(), { legacy: false, peek: false, z: "10", hit: "nav", observed: false });
    await page.evaluate(() => {
      const overlay=document.createElement("div");overlay.className="codex-plus-page-overlay";
      document.body.appendChild(overlay);window.syncStacking();
    });
    assert.equal((await state()).peek, false, "a matching decoy outside aside must not raise the sidebar");
    assert.equal((await state()).hit, "", "closed native sidebar stays below the legacy overlay");
    await page.locator("#nav").evaluate(n => n.className="bg-sidebar-popover-background");
    await tick();
    assert.deepEqual(await state(), { legacy: true, peek: true, z: "2147482002", hit: "nav", observed: true });
    assert.equal(await page.locator("header").evaluate(n => getComputedStyle(n).zIndex), "2147482001");
    await page.evaluate(() => {const peek=document.createElement("div");peek.className="codex-plus-rail-peek";document.body.appendChild(peek)});
    assert.equal(await page.locator(".codex-plus-rail-peek").evaluate(n => getComputedStyle(n).zIndex), "2147482003");
    await page.locator(".codex-plus-rail-peek").evaluate(n => n.remove());
    await page.locator("#nav").evaluate(n => n.removeAttribute("data-sidebar-navigation-root"));
    await tick();assert.equal((await state()).peek, false, "removing the native marker clears the raised layer");
    await page.locator("#nav").evaluate(n => n.setAttribute("data-sidebar-navigation-root", ""));
    await tick();assert.equal((await state()).peek, true);
    await page.locator("#nav").evaluate(n => n.remove());
    await tick();assert.equal((await state()).peek, false, "unmounting the native popover clears its layer");
    await page.locator("aside").evaluate(n => n.innerHTML='<div id="nav" data-sidebar-navigation-root class="sidebar-popover-background"></div>');
    await tick();assert.equal((await state()).peek, true);
    await page.evaluate(() => {
      const old=document.querySelector("aside");window.oldSidebar=old;old.replaceWith(old.cloneNode(true));window.syncStacking();
    });
    assert.equal(await page.evaluate(() => window.oldSidebar.hasAttribute("data-codex-plus-native-peek-open")), false);
    assert.equal((await state()).peek, true, "replacement sidebar is observed");
    await page.locator("#nav").evaluate(n => n.className="");await tick();assert.equal((await state()).peek, false);
    await page.evaluate(() => {
      document.querySelector("main").setAttribute("data-app-shell-workspace", "");
      const overlay=document.querySelector(".codex-plus-page-overlay");overlay.setAttribute("data-codex-plus-workspace-page", "true");
      document.querySelector("main").appendChild(overlay);window.syncStacking();
    });
    assert.equal((await state()).legacy, false);assert.equal((await state()).observed, false);
    assert.equal((await state()).z, "10", "workspace pages retain native sidebar stacking");
    await page.evaluate(() => {document.querySelector(".codex-plus-page-overlay").remove();window.syncStacking()});
    assert.equal((await state()).observed, false);assert.equal((await state()).peek, false);
    assert.deepEqual(errors, []);
    console.log("PASS: legacy popover open/close, hit testing, titlebar/peek layers, marker removal, DOM replacement, workspace isolation and cleanup");
  } finally { await browser.close(); }
})().catch(error => {console.error(error);process.exitCode=1});
