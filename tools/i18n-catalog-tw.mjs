// 原位重產 crates/codex-plus-core/assets/enhancement-settings.json 的繁中字段
// （descriptionTw / descriptionWhenEnhancementsOnTw）：注入设置页的长说明由 catalog
// 的 Tw 字段下发（管理器不读，见 enhancement-settings.test.ts 的覆盖测试），源文是
// 简中的 description / descriptionWhenEnhancementsOn 字段，转换与管理器词典同一套：
// OpenCC s2twp + tools/i18n-tw-terms.mjs 术语覆盖。
//
// 只更新已存在 Tw 字段的值：不插入新键、不删键、保持键序与 2 空格缩进格式；
// 覆盖率由 enhancement-settings.test.ts 守住。
//
// 用法：node tools/i18n-catalog-tw.mjs

import { readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { appRoot, repoRoot } from "./i18n-scan.mjs";
import { applyTwTerms } from "./i18n-tw-terms.mjs";

const require = createRequire(path.join(appRoot, "package.json"));
let OpenCC;
try {
  OpenCC = require("opencc-js");
} catch {
  console.error("opencc-js is missing. Run:\n  cd apps/codex-plus-manager && npm install --no-save --no-package-lock opencc-js");
  process.exit(1);
}
const twp = OpenCC.Converter({ from: "cn", to: "twp" });
const convert = (zh) => applyTwTerms(twp(zh));

const catalogPath = path.join(repoRoot, "crates", "codex-plus-core", "assets", "enhancement-settings.json");
const data = JSON.parse(readFileSync(catalogPath, "utf8"));

// [简中字段, 繁中字段]：条目已有该繁中字段才更新（不给没有 Tw 字段的条目插键）。
const PAIRS = [
  ["description", "descriptionTw"],
  ["descriptionWhenEnhancementsOn", "descriptionWhenEnhancementsOnTw"],
];

const collections = [...(data.groups ?? []), ...(data.items ?? []), ...(data.builtins ?? [])];
let updated = 0;
for (const entry of collections) {
  for (const [baseField, twField] of PAIRS) {
    if (typeof entry?.[twField] !== "string") continue;
    const base = entry[baseField];
    if (typeof base !== "string" || !base.trim()) continue;
    entry[twField] = convert(base);
    updated++;
  }
}

writeFileSync(catalogPath, JSON.stringify(data, null, 2) + "\n");
console.log(`updated ${updated} Tw fields in ${path.relative(process.cwd(), catalogPath)}`);
