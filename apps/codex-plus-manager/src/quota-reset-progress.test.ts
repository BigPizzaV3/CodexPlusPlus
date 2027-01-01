import test from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { buildSync } from "esbuild";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { EN_TEMPLATE } from "./i18n-en.ts";
import { TW_TEMPLATE } from "./i18n-zh-tw.ts";
import { resetProgress } from "./quota-reset-progress.ts";

const now = Date.UTC(2026, 11, 18);
const day = 86400000;

function loadGatewayUI() {
  const bundle = buildSync({
    entryPoints: [fileURLToPath(new URL("./gateway-ui.tsx", import.meta.url))],
    bundle: true,
    write: false,
    platform: "node",
    format: "cjs",
    jsx: "automatic",
    packages: "external",
    loader: { ".css": "empty" },
    define: { "import.meta.url": JSON.stringify(import.meta.url) },
  });
  const mod = { exports: {} as typeof import("./gateway-ui") };
  const require = createRequire(import.meta.url);
  new Function("require", "module", "exports", bundle.outputFiles[0].text)(require, mod, mod.exports);
  return mod.exports;
}

test("reset marker tracks elapsed time independently of usage", () => {
  const window = { windowMinutes: 300, usedPercent: 28, resetsAtMs: now + 150 * 60000 };
  assert.equal(resetProgress(window, now), 50);
  assert.equal(resetProgress(window, now + day), null);
  assert.equal(resetProgress({ ...window, windowMinutes: null }, now), null);
});

test("quota bar hover tooltip explains elapsed white vertical line and keeps fallback (#3954)", () => {
  const { quotaWindowTitle, QuotaWindows } = loadGatewayUI();
  assert.equal(quotaWindowTitle(50, "2h 30m"), "时间已过 50%（白线） · 2h 30m 后重置");
  assert.equal(quotaWindowTitle(49.6, ""), "时间已过 50%（白线）");
  assert.equal(quotaWindowTitle(null, "2h 30m"), "2h 30m 后重置");
  assert.equal(quotaWindowTitle(null, ""), undefined);

  const realNow = Date.now();
  const html = renderToStaticMarkup(createElement(QuotaWindows, {
    quota: {
      updatedAtMs: realNow,
      officialAllowed: true,
      windowsComplete: true,
      windows: [
        { windowMinutes: 300, usedPercent: 28, resetsAtMs: realNow + 150 * 60000 },
        { windowMinutes: null, usedPercent: 40, resetsAtMs: realNow + 60 * 60000 },
      ],
    },
  }));
  assert.match(html, /title="时间已过 50%（白线） · .* 后重置"/);
  assert.match(html, /title="[^"]* 后重置"/);

  const compactHtml = renderToStaticMarkup(createElement(QuotaWindows, {
    compact: true,
    quota: {
      updatedAtMs: realNow,
      officialAllowed: true,
      windowsComplete: true,
      windows: [{ windowMinutes: 300, usedPercent: 28, resetsAtMs: realNow + 150 * 60000 }],
    },
  }));
  assert.match(compactHtml, /<small>[^<]+ 后重置<\/small>/, "compact 行应显示额度重置倒计时");

  const weekly = renderToStaticMarkup(createElement(QuotaWindows, {
    compact: true,
    quota: {
      updatedAtMs: realNow,
      windows: [{ windowMinutes: 10080, usedPercent: 100, resetsAtMs: realNow + 6 * day + 23 * 3600000 }],
    },
  }));
  assert.deepEqual(weekly.match(/<b>.*?<\/b>/g), ["<b>7d</b>"]);
  assert.match(weekly, /已用 100%.*6d23h 后重置.*class="gw-reset-time">6d23h/);

  for (const key of ["时间已过 {0}%（白线） · {1} 后重置", "时间已过 {0}%（白线）"]) {
    assert.ok(EN_TEMPLATE[key], `i18n-en.ts 缺少 EN_TEMPLATE["${key}"]`);
    assert.ok(TW_TEMPLATE[key], `i18n-zh-tw.ts 缺少 TW_TEMPLATE["${key}"]`);
  }
});
