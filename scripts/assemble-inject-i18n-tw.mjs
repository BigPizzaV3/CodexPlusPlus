/**
 * 组装注入页繁中词典。与英文一样，管理器词典只收被引用的条目，注入专属译文从
 * i18n-zh-tw.json 读取。OpenCC 只用于维护词典，不在组装、测试和客户端中运行。
 * 运行 node scripts/assemble-inject-i18n-tw.mjs [--check]，写回后重新组装 renderer。
 */
import { createRequire } from "node:module";
import { readRecordEntries } from "../tools/i18n-scan.mjs";
import { readFile, readdir, writeFile } from "node:fs/promises";
import path from "node:path";

const root = path.resolve(import.meta.dirname, "..");
const managerDir = path.join(root, "apps/codex-plus-manager");
const fragmentDir = path.join(root, "assets/inject/renderer-inject");
const injectDictPath = path.join(fragmentDir, "i18n-zh-tw.json");
const managerTwDictPath = path.join(managerDir, "src/i18n-zh-tw.ts");
const enhancementCatalogPath = path.join(root, "crates/codex-plus-core/assets/enhancement-settings.json");
const outputPath = path.join(fragmentDir, "01-i18n-tw.generated.js");
const checkOnly = process.argv.includes("--check");

const require = createRequire(path.join(managerDir, "package.json"));
const ts = require("typescript");

const zhRe = /[\u4e00-\u9fff]/;

function collectReferencedZhTexts(source, fileName, out) {
  const sf = ts.createSourceFile(fileName, source, ts.ScriptTarget.Latest, true, ts.ScriptKind.JS);
  const addText = (raw) => {
    const trimmed = String(raw || "").trim();
    if (!trimmed || !zhRe.test(trimmed)) return;
    out.add(trimmed);
    if (/<[a-zA-Z][^>]*>/.test(trimmed)) {
      for (const match of trimmed.matchAll(/\b(?:placeholder|title|aria-label|alt)="([^"]+)"/g)) {
        const attrVal = match[1].trim();
        if (attrVal && zhRe.test(attrVal)) out.add(attrVal);
      }
      const stripped = trimmed
        .replace(/<script[\s\S]*?<\/script>/gi, "")
        .replace(/<style[\s\S]*?<\/style>/gi, "");
      for (const seg of stripped.split(/<[^>]+>/)) {
        const clean = seg.replace(/\s+/g, " ").trim();
        if (clean && zhRe.test(clean)) out.add(clean);
      }
    }
  };
  const visit = (node) => {
    if (ts.isStringLiteral(node) || ts.isNoSubstitutionTemplateLiteral(node)) {
      addText(node.text);
    } else if (ts.isTemplateExpression(node)) {
      let full = node.head.text;
      let idx = 0;
      for (const span of node.templateSpans) {
        full += `{${idx++}}${span.literal.text}`;
      }
      addText(full);
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
}

const managerSource = await readFile(managerTwDictPath, "utf8");
const twPlain = Object.fromEntries(readRecordEntries(managerSource, "TW_PLAIN"));
const twTemplates = Object.fromEntries(readRecordEntries(managerSource, "TW_TEMPLATE"));
const injectPack = JSON.parse(await readFile(injectDictPath, "utf8"));
const catalog = JSON.parse(await readFile(enhancementCatalogPath, "utf8"));

// enhancement-settings.json 是设置项长说明的唯一真源（繁中自带 descriptionTw，由 /settings/catalog 下发），
// 不允许把这些长说明复制进注入词典（镜像 EN 生成器，范围扩到分组、builtins 与 whenOn 说明）。
const catalogForbiddenDescriptions = new Set();
for (const group of catalog.groups || []) {
  if (typeof group?.description === "string" && group.description) catalogForbiddenDescriptions.add(group.description);
}
for (const item of catalog.items || []) {
  if (typeof item?.description === "string" && item.description) catalogForbiddenDescriptions.add(item.description);
  if (typeof item?.descriptionWhenEnhancementsOn === "string" && item.descriptionWhenEnhancementsOn) {
    catalogForbiddenDescriptions.add(item.descriptionWhenEnhancementsOn);
  }
}
for (const builtin of catalog.builtins || []) {
  if (typeof builtin?.description === "string" && builtin.description) catalogForbiddenDescriptions.add(builtin.description);
}

const fragmentFiles = (await readdir(fragmentDir, { withFileTypes: true }))
  .filter((entry) => entry.isFile() && entry.name.endsWith(".js")
    && entry.name !== "01-i18n-en.generated.js" && entry.name !== "01-i18n-tw.generated.js")
  .map((entry) => entry.name)
  .sort();

const referenced = new Set();
// 可选皮肤与注入页共用翻译机制。只收集词条，不把运行时代码打进默认分片。
fragmentFiles.push("../dream-skin-runtime.js");
for (const fileName of fragmentFiles) {
  const src = await readFile(path.join(fragmentDir, fileName), "utf8");
  collectReferencedZhTexts(src, fileName, referenced);
}

// 发布步骤和报错来自后端响应，不会作为字面量出现在侧栏脚本中（镜像 EN 生成器的 publish 检查）。
const publishSource = await readFile(path.join(root, "crates/codex-plus-core/src/extension_publish.rs"), "utf8");
for (const key of Object.keys(twPlain)) {
  if (publishSource.includes(`"${key}"`)) referenced.add(key);
}

// catalog 文案按动态参数翻译，扫描调用点看不到；title / 选项 label 与 tools/i18n-scan.mjs 的 catalog 部分一致。
// 长说明不收：由 catalog 的 descriptionTw 字段下发（见 catalogForbiddenDescriptions）。
const catalogStrings = new Set();
for (const group of catalog.groups || []) {
  catalogStrings.add(group.title);
}
for (const item of catalog.items || []) {
  catalogStrings.add(item.title);
  for (const option of item.options ?? []) catalogStrings.add(option.label);
  // codexInputs 的 label/hint 不进扫描也不在注入词典里，从注入专属源词典补收。
  for (const input of item.codexInputs ?? []) {
    if (typeof input?.label === "string" && input.label) catalogStrings.add(input.label);
    if (typeof input?.hint === "string" && input.hint) catalogStrings.add(input.hint);
  }
}

// 后端返回的提示及动态文本不一定是分片里的字面量，因此保留注入专属源词典的全部条目。
const mergedPlain = { ...injectPack.plain };
const mergedTemplates = { ...injectPack.templates };
for (const [zh, tw] of Object.entries(twPlain)) {
  if (referenced.has(zh) || catalogStrings.has(zh)) mergedPlain[zh] = tw;
}
for (const [zh, tw] of Object.entries(twTemplates)) {
  if (referenced.has(zh)) mergedTemplates[zh] = tw;
}
for (const desc of catalogForbiddenDescriptions) delete mergedPlain[desc];

const sortedObject = (obj) => {
  const out = {};
  for (const key of Object.keys(obj).sort()) {
    out[key] = obj[key];
  }
  return out;
};

const content = [
  "  // GENERATED FILE — do not edit by hand.",
  "  // Source: assets/inject/renderer-inject/i18n-zh-tw.json + apps/codex-plus-manager/src/i18n-zh-tw.ts",
  "  // Regenerate: node scripts/assemble-inject-i18n-tw.mjs && node scripts/assemble-renderer-inject.mjs",
  `  const codexPlusInjectTwDict = ${JSON.stringify(sortedObject(mergedPlain), null, 2).replace(/\n/g, "\n  ")};`,
  `  const codexPlusInjectTwTemplates = ${JSON.stringify(sortedObject(mergedTemplates), null, 2).replace(/\n/g, "\n  ")};`,
  "",
].join("\n");

const existing = await readFile(outputPath, "utf8").catch(() => null);
if (checkOnly) {
  if (existing !== content) {
    console.error("01-i18n-tw.generated.js is out of date; run `node scripts/assemble-inject-i18n-tw.mjs`");
    process.exit(1);
  }
  console.log(`inject i18n TW fragment up to date (${Object.keys(mergedPlain).length} plain, ${Object.keys(mergedTemplates).length} templates)`);
} else {
  await writeFile(outputPath, content, "utf8");
  console.log(`wrote assets/inject/renderer-inject/01-i18n-tw.generated.js (${Object.keys(mergedPlain).length} plain, ${Object.keys(mergedTemplates).length} templates)`);
}
