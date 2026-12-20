/**
 * 组装注入页繁体中文词典分片 assets/inject/renderer-inject/01-i18n-tw.generated.js：
 *
 * 1. 从管理器繁体词典 apps/codex-plus-manager/src/i18n-zh-tw.ts（由 tools/i18n-gen-zh-tw.mjs
 *    用 OpenCC s2twp 生成）里提取注入分片实际出现过的繁中词条，避免把管理器独有词条塞进注入产物。
 * 2. 补上 catalog 文案（分组/条目 title、下拉选项 label、codexInputs 的 label/hint）的繁中版本：
 *    设置页的长说明由后端 /settings/catalog 动态下发，繁体走 catalog 自带的 descriptionTw 字段
 *    （镜像 EN 生成器排除 descriptionEn 的做法），不复制进词典，避免同一份长文案存在两处。
 * 3. 注入页专属词典 i18n-en.json 里上面没覆盖到的 plain / templates 键，用 OpenCC 就地转换
 *    （键本身就是简中源文案，s2twp + tools/i18n-tw-terms.mjs 术语覆盖与管理器词典同一套转换）。
 *
 * 不做 patterns：正则规则无法机械转换成繁体，TW 未命中时回退简中原文（与 EN 模式未命中同语义）。
 *
 * 用法：
 *   node scripts/assemble-inject-i18n-tw.mjs           # 写回分片
 *   node scripts/assemble-inject-i18n-tw.mjs --check   # 只校验，不写（测试 / CI 用）
 *
 * 写回分片后需再跑 node scripts/assemble-renderer-inject.mjs 重新组装单体产物。
 */
import { createRequire } from "node:module";
import { readFile, readdir, writeFile } from "node:fs/promises";
import path from "node:path";
import { applyTwTerms } from "../tools/i18n-tw-terms.mjs";

const root = path.resolve(import.meta.dirname, "..");
const managerDir = path.join(root, "apps/codex-plus-manager");
const fragmentDir = path.join(root, "assets/inject/renderer-inject");
const injectDictPath = path.join(fragmentDir, "i18n-en.json");
const managerTwDictPath = path.join(managerDir, "src/i18n-zh-tw.ts");
const enhancementCatalogPath = path.join(root, "crates/codex-plus-core/assets/enhancement-settings.json");
const outputPath = path.join(fragmentDir, "01-i18n-tw.generated.js");
const checkOnly = process.argv.includes("--check");

const require = createRequire(path.join(managerDir, "package.json"));
const ts = require("typescript");
let OpenCC;
try {
  OpenCC = require("opencc-js");
} catch {
  console.error("opencc-js is missing. Run:\n  cd apps/codex-plus-manager && npm install --no-save --no-package-lock opencc-js");
  process.exit(1);
}
// twp = s2twp：简繁转换 + 台湾地区用语转换（设置→設定、保存→儲存、刷新→重新整理 等）；
// 项目术语（拓展→擴充套件、配置→組態 等）再由 applyTwTerms 覆盖，与管理器词典一致。
const twp = OpenCC.Converter({ from: "cn", to: "twp" });
const convert = (zh) => applyTwTerms(twp(zh));

function loadManagerPack(source) {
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

const managerPack = loadManagerPack(await readFile(managerTwDictPath, "utf8"));
const twPlain = managerPack.TW_PLAIN || {};
const twTemplates = managerPack.TW_TEMPLATE || {};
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
  // codexInputs 的 label/hint 不进扫描也不在注入词典里，这里就地转换补收（见下方兜底循环）。
  for (const input of item.codexInputs ?? []) {
    if (typeof input?.label === "string" && input.label) catalogStrings.add(input.label);
    if (typeof input?.hint === "string" && input.hint) catalogStrings.add(input.hint);
  }
}

const mergedPlain = {};
// 管理器繁中词典：只收注入页真正会用到的键（分片字面量、发布消息、catalog 文案）。
for (const [zh, tw] of Object.entries(twPlain)) {
  if ((referenced.has(zh) || catalogStrings.has(zh)) && typeof tw === "string") {
    mergedPlain[zh] = tw;
  }
}
// 注入页专属条目：管理器词典没覆盖到的键，键本身就是简中源文案，OpenCC 就地转换。
// catalog 长说明由 descriptionTw 下发，不进词典（catalogForbiddenDescriptions）。
for (const [sectionName, out] of [["plain", mergedPlain]]) {
  for (const [zh, value] of Object.entries(injectPack[sectionName] || {})) {
    if (typeof value !== "string" || !zh || out[zh] !== undefined || catalogForbiddenDescriptions.has(zh)) continue;
    if (twPlain[zh] !== undefined) continue; // 管理器繁中词典优先（上面已收）。
    const tw = convert(zh);
    if (zhRe.test(tw)) out[zh] = tw;
  }
}

// codexInputs 的 label/hint：扫描与两份词典都没收录，注入页按词典查找翻译，就地转换补上。
for (const zh of catalogStrings) {
  if (mergedPlain[zh] !== undefined || catalogForbiddenDescriptions.has(zh)) continue;
  const tw = convert(zh);
  if (zhRe.test(tw) && tw !== zh) mergedPlain[zh] = tw;
}

// 兜底：分片引用到、但两份词典都没有的源文案（英文界面同样不翻的那些）。
// OpenCC 就地转换，转换结果没变（品牌名、繁中正向标记等）就不登记；跳过 HTML 片段与选择器形态。
const looksUiText = (key) => !key.includes("<") && !/[[\]=]/.test(key);
for (const key of referenced) {
  if (mergedPlain[key] !== undefined || !looksUiText(key)) continue;
  const tw = convert(key);
  if (zhRe.test(tw) && tw !== key) mergedPlain[key] = tw;
}
// 兜底删除：catalog 下发的长说明不因分片引用或发布消息兜底混进词典。
for (const desc of catalogForbiddenDescriptions) {
  delete mergedPlain[desc];
}

const mergedTemplates = {};
for (const [zh, tw] of Object.entries(twTemplates)) {
  if (referenced.has(zh) && typeof tw === "string") {
    mergedTemplates[zh] = tw;
  }
}
for (const [zh, tw] of Object.entries(injectPack.templates || {})) {
  if (typeof tw !== "string" || !zh || mergedTemplates[zh] !== undefined) continue;
  if (twTemplates[zh] !== undefined) continue;
  mergedTemplates[zh] = convert(zh);
}
// 兜底：带占位符、两份词典都缺的模板同样就地转换（只收含 {数字} 的键，避免混入纯文案）。
for (const key of referenced) {
  if (mergedTemplates[key] !== undefined || !/\{\d+\}/.test(key) || !looksUiText(key)) continue;
  const tw = convert(key);
  if (zhRe.test(tw) && tw !== key) mergedTemplates[key] = tw;
}

const sortedObject = (obj) => {
  const out = {};
  for (const key of Object.keys(obj).sort()) {
    out[key] = obj[key];
  }
  return out;
};

const content = [
  "  // GENERATED FILE — do not edit by hand.",
  "  // Source: assets/inject/renderer-inject/i18n-en.json + apps/codex-plus-manager/src/i18n-zh-tw.ts",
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
