// Verifies the dictionaries cover the keys actually referenced by t("…") /
// tf("…") calls in the frontend source:
//   - English (src/i18n-en.ts): check plain-string fallbacks just like translatePlain,
//     while still reporting stale entries in EN_PLAIN and EN_TEMPLATE.
//   - Traditional Chinese (src/i18n-zh-tw.ts): subset — every referenced key
//     must convert (the generator unions EN dictionary keys with call sites,
//     so extras beyond the scanned set are expected and not stale).
// Scanning real call sites (rather than trusting tools/i18n-keys.json) means
// hand-added wrapped strings are validated too, not just the codemod's output.
//
// Run after editing the dictionary, adding a t()/tf() call, or re-running the
// codemod / TW generator:
//   node tools/i18n-verify.mjs
//   node tools/i18n-verify.mjs --ci  # stdout 只输出 JSON，允许仅有过期条目

import { readFileSync } from "node:fs";
import path from "node:path";
import { appRoot, backendLiteralCandidates, collectInjectReferences, collectUsedKeys, dictionaryIssues, readRecordEntries } from "./i18n-scan.mjs";

const ci = process.argv.includes("--ci");
const report = ci ? console.error : console.log;

// ── Collect the keys referenced by t()/tf() across the source. ──────────────
const { usedPlain, usedTemplate, unresolvedArguments } = collectUsedKeys();
if (!ci && unresolvedArguments.length) {
  console.log(`UNRESOLVED dynamic arguments, check the source locations (${unresolvedArguments.length}):`);
  for (const location of unresolvedArguments) console.log(`    ${location}`);
}

// ── Read the dictionary keys out of i18n-en.ts. ─────────────────────────────
const dictSource = readFileSync(path.join(appRoot, "src", "i18n-en.ts"), "utf8");

function recordKeys(varName) {
  return new Set(readRecordEntries(dictSource, varName).map(([key]) => key));
}

let missingCount = 0;
let staleCount = 0;

function check(label, usedSet, dictSet, fallback, candidates) {
  const { missing, stale, unresolved } = dictionaryIssues(usedSet, dictSet, fallback, candidates);
  report(`${label}: ${usedSet.size} referenced, ${dictSet.size} translated`);
  if (missing.length) {
    missingCount += missing.length;
    report(`  MISSING from dictionary (${missing.length}):`);
    for (const k of missing) report(`    ${JSON.stringify(k)}`);
  }
  if (!ci && unresolved.length) {
    console.log(`  UNRESOLVED backend literals, check dynamic use (${unresolved.length}):`);
    for (const k of unresolved) console.log(`    ${JSON.stringify(k)}`);
  }
  if (stale.length) {
    staleCount += stale.length;
    report(`  STALE in dictionary (${stale.length}):`);
    if (!ci) for (const k of stale) report(`    ${JSON.stringify(k)}`);
  }
}

const plainFallback = new Set([...recordKeys("EN_BACKEND"), ...recordKeys("EN_APPENDED")]);
const enPlain = recordKeys("EN_PLAIN");
const enTemplates = recordKeys("EN_TEMPLATE");
// 注入页只从管理器收录分片里实际引用的键。专属词典和未翻译的内部字符串由注入页独立维护。
for (const key of collectInjectReferences()) {
  if (enPlain.has(key)) usedPlain.add(key);
  if (enTemplates.has(key)) usedTemplate.add(key);
}
check("plain", usedPlain, enPlain, plainFallback, backendLiteralCandidates());
check("template", usedTemplate, enTemplates);

// ── Traditional Chinese coverage (subset check). ────────────────────────────
const twSource = readFileSync(path.join(appRoot, "src", "i18n-zh-tw.ts"), "utf8");
const twPlain = new Set(readRecordEntries(twSource, "TW_PLAIN").map(([key]) => key));
const twTemplate = new Set(readRecordEntries(twSource, "TW_TEMPLATE").map(([key]) => key));

function checkCovered(label, usedSet, dictSet) {
  const missing = [...usedSet].filter((k) => !dictSet.has(k));
  report(`${label}: ${usedSet.size} referenced, ${dictSet.size} translated`);
  if (missing.length) {
    missingCount += missing.length;
    report(`  MISSING from dictionary (${missing.length}):`);
    for (const k of missing) report(`    ${JSON.stringify(k)}`);
  }
}

checkCovered("plain (zh-TW)", usedPlain, twPlain);
checkCovered("template (zh-TW)", usedTemplate, twTemplate);

if (ci) console.log(JSON.stringify({ missing: missingCount, stale: staleCount }));
if (missingCount || staleCount) {
  console.error(`\nDictionary check found ${missingCount} missing and ${staleCount} stale entries.`);
  // 退出码 1 留给执行异常，2 表示缺词，3 表示本地严格检查只发现过期项。
  if (missingCount) process.exitCode = 2;
  else if (!ci) process.exitCode = 3;
} else {
  report("\nDictionary covers all statically resolved t()/tf() keys.");
}
