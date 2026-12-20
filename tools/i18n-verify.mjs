// Verifies the dictionaries cover the keys actually referenced by t("…") /
// tf("…") calls in the frontend source:
//   - English (src/i18n-en.ts): exact match — no missing keys, no stale extras.
//   - Traditional Chinese (src/i18n-zh-tw.ts): subset — every referenced key
//     must convert (the generator unions EN dictionary keys with call sites,
//     so extras beyond the scanned set are expected and not stale).
// Scanning real call sites (rather than trusting tools/i18n-keys.json) means
// hand-added wrapped strings are validated too, not just the codemod's output.
//
// Run after editing the dictionary, adding a t()/tf() call, or re-running the
// codemod / TW generator:
//   node tools/i18n-verify.mjs

import { readFileSync } from "node:fs";
import path from "node:path";
import { appRoot, collectUsedKeys, readRecordEntries } from "./i18n-scan.mjs";

// ── Collect the keys referenced by t()/tf() across the source. ──────────────
const { usedPlain, usedTemplate } = collectUsedKeys();

// ── Read the dictionary keys out of i18n-en.ts. ─────────────────────────────
const dictSource = readFileSync(path.join(appRoot, "src", "i18n-en.ts"), "utf8");

function recordKeys(varName) {
  return new Set(readRecordEntries(dictSource, varName).map(([key]) => key));
}

let ok = true;

function check(label, usedSet, dictSet) {
  const missing = [...usedSet].filter((k) => !dictSet.has(k));
  const extra = [...dictSet].filter((k) => !usedSet.has(k));
  console.log(`${label}: ${usedSet.size} referenced, ${dictSet.size} translated`);
  if (missing.length) {
    ok = false;
    console.log(`  MISSING from dictionary (${missing.length}):`);
    for (const k of missing) console.log(`    ${JSON.stringify(k)}`);
  }
  if (extra.length) {
    ok = false;
    console.log(`  STALE in dictionary (${extra.length}):`);
    for (const k of extra) console.log(`    ${JSON.stringify(k)}`);
  }
}

check("plain", usedPlain, recordKeys("EN_PLAIN"));
check("template", usedTemplate, recordKeys("EN_TEMPLATE"));

// ── Traditional Chinese coverage (subset check). ────────────────────────────
const twSource = readFileSync(path.join(appRoot, "src", "i18n-zh-tw.ts"), "utf8");
const twPlain = new Set(readRecordEntries(twSource, "TW_PLAIN").map(([key]) => key));
const twTemplate = new Set(readRecordEntries(twSource, "TW_TEMPLATE").map(([key]) => key));

function checkCovered(label, usedSet, dictSet) {
  const missing = [...usedSet].filter((k) => !dictSet.has(k));
  console.log(`${label}: ${usedSet.size} referenced, ${dictSet.size} translated`);
  if (missing.length) {
    ok = false;
    console.log(`  MISSING from dictionary (${missing.length}):`);
    for (const k of missing) console.log(`    ${JSON.stringify(k)}`);
  }
}

checkCovered("plain (zh-TW)", usedPlain, twPlain);
checkCovered("template (zh-TW)", usedTemplate, twTemplate);

if (!ok) {
  console.error("\nDictionary does not match t()/tf() usage in source.");
  process.exit(1);
}
console.log("\nDictionary matches every t()/tf() call site exactly.");
