/**
 * 组装注入页英文词典分片 assets/inject/renderer-inject/01-i18n-en.generated.js：
 *
 * 1. 从管理器词典 apps/codex-plus-manager/src/i18n-en.ts 中自动提取注入分片里实际出现过的
 *    中→英词条（含 42-provider-editing.generated.js 的 t()/tf() 词条）及后端消息模式，
 *    避免两边重复维护，也不会把管理器独有词条塞进注入产物。
 * 2. 合并注入页专属词典 assets/inject/renderer-inject/i18n-en.json（plain / templates / patterns）。
 *
 * 用法：
 *   node scripts/assemble-inject-i18n.mjs           # 写回分片
 *   node scripts/assemble-inject-i18n.mjs --check   # 只校验，不写（测试 / CI 用）
 *
 * 写回分片后需再跑 node scripts/assemble-renderer-inject.mjs 重新组装单体产物。
 */
import { createRequire } from "node:module";
import { readFile, readdir, writeFile } from "node:fs/promises";
import path from "node:path";

const root = path.resolve(import.meta.dirname, "..");
const managerDir = path.join(root, "apps/codex-plus-manager");
const fragmentDir = path.join(root, "assets/inject/renderer-inject");
const injectDictPath = path.join(fragmentDir, "i18n-en.json");
const managerDictPath = path.join(managerDir, "src/i18n-en.ts");
const enhancementCatalogPath = path.join(root, "crates/codex-plus-core/assets/enhancement-settings.json");
const outputPath = path.join(fragmentDir, "01-i18n-en.generated.js");
const checkOnly = process.argv.includes("--check");

const require = createRequire(path.join(managerDir, "package.json"));
const ts = require("typescript");

function loadManagerEnPack(source) {
  const transpiled = ts.transpileModule(source, {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2022,
    },
  });
  const mod = { exports: {} };
  new Function("exports", "module", transpiled.outputText)(mod.exports, mod);
  return mod.exports;
}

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

const managerPack = loadManagerEnPack(await readFile(managerDictPath, "utf8"));
const injectPack = JSON.parse(await readFile(injectDictPath, "utf8"));
// enhancement-settings.json 是设置项长说明的唯一真源（自带 descriptionEn，由 /settings/catalog 下发），
// 不允许把这些长说明复制到注入分片里（契约测试 renderer-inject.test.ts 守住这条）。
const catalog = JSON.parse(await readFile(enhancementCatalogPath, "utf8"));
const catalogForbiddenDescriptions = new Set(
  (catalog.items || [])
    .map((item) => (typeof item?.description === "string" ? item.description : ""))
    .filter(Boolean),
);

const fragmentFiles = (await readdir(fragmentDir, { withFileTypes: true }))
  // 两个生成词典都是纯词条字面量，不参与「分片里实际出现的文案」扫描，否则词典会自我引用导致漂移。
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

const mergedPlain = {};
// 发布步骤和报错来自后端响应，不会作为字面量出现在侧栏脚本中。
const publishSource = await readFile(path.join(root, "crates/codex-plus-core/src/extension_publish.rs"), "utf8");
for (const key of Object.keys(managerPack.EN_BACKEND)) {
  if (publishSource.includes(`"${key}"`)) referenced.add(key);
}
const managerPlainSources = [
  managerPack.EN_PLAIN || {},
  managerPack.EN_BACKEND || {},
  managerPack.EN_APPENDED || {},
];
for (const src of managerPlainSources) {
  for (const [zh, en] of Object.entries(src)) {
    if (referenced.has(zh) && typeof en === "string") {
      mergedPlain[zh] = en;
    }
  }
}
for (const [zh, en] of Object.entries(injectPack.plain || {})) {
  if (typeof en === "string" && zh && !catalogForbiddenDescriptions.has(zh)) {
    mergedPlain[zh] = en;
  }
}
for (const desc of catalogForbiddenDescriptions) {
  delete mergedPlain[desc];
}

const mergedTemplates = {};
for (const [zh, en] of Object.entries(managerPack.EN_TEMPLATE || {})) {
  if (referenced.has(zh) && typeof en === "string") {
    mergedTemplates[zh] = en;
  }
}
for (const [zh, en] of Object.entries(injectPack.templates || {})) {
  if (typeof en === "string" && zh) {
    mergedTemplates[zh] = en;
  }
}

const sortedObject = (obj) => {
  const out = {};
  for (const key of Object.keys(obj).sort()) {
    out[key] = obj[key];
  }
  return out;
};

const appended = sortedObject(managerPack.EN_APPENDED || {});

// 先放注入专属模式（通常更贴合注入页文案），再接管理器后端错误模式。
const patterns = [];
const seenPattern = new Set();
const pushPattern = (source, flags, replacement) => {
  if (typeof source !== "string" || typeof replacement !== "string") return;
  // 编译校验，防止坏正则混入产物。
  new RegExp(source, flags);
  const key = `${source}\u0000${flags}`;
  if (seenPattern.has(key)) return;
  seenPattern.add(key);
  patterns.push([source, flags, replacement]);
};

for (const item of injectPack.patterns || []) {
  if (Array.isArray(item) && item.length >= 2) {
    const [source, replacement, flags = ""] = item.length === 3 ? [item[0], item[2], item[1]] : [item[0], item[1], ""];
    pushPattern(source, flags, replacement);
  }
}
for (const pair of managerPack.EN_BACKEND_PATTERNS || []) {
  if (Array.isArray(pair) && pair[0] instanceof RegExp && typeof pair[1] === "string") {
    pushPattern(pair[0].source, pair[0].flags, pair[1]);
  }
}

const patternLines = patterns.map(([source, flags, replacement]) => {
  const literal = `/${source.replace(/(^|[^\\])\//g, "$1\\/")}/${flags}`;
  return `    [${literal}, ${JSON.stringify(replacement)}],`;
});

const content = [
  "  // GENERATED FILE — do not edit by hand.",
  "  // Source: assets/inject/renderer-inject/i18n-en.json + apps/codex-plus-manager/src/i18n-en.ts",
  "  // Regenerate: node scripts/assemble-inject-i18n.mjs && node scripts/assemble-renderer-inject.mjs",
  `  const codexPlusInjectEnDict = ${JSON.stringify(sortedObject(mergedPlain), null, 2).replace(/\n/g, "\n  ")};`,
  `  const codexPlusInjectEnTemplates = ${JSON.stringify(sortedObject(mergedTemplates), null, 2).replace(/\n/g, "\n  ")};`,
  `  const codexPlusInjectEnAppended = ${JSON.stringify(appended, null, 2).replace(/\n/g, "\n  ")};`,
  "  const codexPlusInjectEnPatterns = [",
  ...patternLines,
  "  ];",
  "",
].join("\n");

const existing = await readFile(outputPath, "utf8").catch(() => null);
if (checkOnly) {
  if (existing !== content) {
    console.error("01-i18n-en.generated.js is out of date; run `node scripts/assemble-inject-i18n.mjs`");
    process.exit(1);
  }
  console.log(`inject i18n fragment up to date (${Object.keys(mergedPlain).length} plain, ${Object.keys(mergedTemplates).length} templates, ${patterns.length} patterns)`);
} else {
  await writeFile(outputPath, content, "utf8");
  console.log(`wrote assets/inject/renderer-inject/01-i18n-en.generated.js (${Object.keys(mergedPlain).length} plain, ${Object.keys(mergedTemplates).length} templates, ${patterns.length} patterns)`);
}
