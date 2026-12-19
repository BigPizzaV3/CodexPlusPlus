// Shared scanning helpers for the manager i18n tooling (i18n-verify.mjs and
// i18n-gen-zh-tw.mjs):
//   - collectUsedKeys() walks the real t()/tf() call sites in the frontend
//     source plus the enhancement-settings catalog strings, so hand-added
//     wrapped strings are covered, not just the codemod's output.
//   - readRecordEntries() pulls an ordered `Record<string, string>` out of a
//     dictionary source file by scanning braces (no eval of the whole file).

import { createRequire } from "node:module";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import path from "node:path";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const repoRoot = path.resolve(__dirname, "..");
export const appRoot = path.join(repoRoot, "apps", "codex-plus-manager");
const require = createRequire(path.join(appRoot, "package.json"));
const ts = require("typescript");

export const SRC_FILES = [
  "src/App.tsx",
  "src/AgentCollaborationPage.tsx",
  "src/agent-cache.tsx",
  "src/components/ProviderPresetSelector.tsx",
  "src/vlm-test-translation.ts",
];

/** Collect the keys referenced by t()/tf() across the source and the catalog. */
export function collectUsedKeys() {
  const usedPlain = new Set();
  const usedTemplate = new Set();

  const visit = (node) => {
    if (ts.isCallExpression(node) && ts.isIdentifier(node.expression)) {
      const fn = node.expression.text;
      const arg = node.arguments[0];
      const literal =
        arg && (ts.isStringLiteral(arg) || ts.isNoSubstitutionTemplateLiteral(arg)) ? arg.text : null;
      if (literal !== null) {
        // tr 是 vlm-test-translation.ts 注入的翻译回调：1 参->plain，2 参->template。
        if (fn === "t" || (fn === "tr" && node.arguments.length === 1)) usedPlain.add(literal);
        else if (fn === "tf" || (fn === "tr" && node.arguments.length >= 2)) usedTemplate.add(literal);
      }
    }
    ts.forEachChild(node, visit);
  };

  for (const relPath of SRC_FILES) {
    const abs = path.join(appRoot, relPath);
    const text = readFileSync(abs, "utf8");
    const sf = ts.createSourceFile(abs, text, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
    visit(sf);
  }

  // 增强设置项清单的文案在管理器里以 t(item.title) 这类动态参数翻译，扫描调用点看不到，
  // 这里按 src/enhancement-catalog.ts 的 enhancementCatalogStrings() 同样的字段补进来。
  const catalog = JSON.parse(
    readFileSync(path.join(repoRoot, "crates", "codex-plus-core", "assets", "enhancement-settings.json"), "utf8"),
  );
  for (const group of catalog.groups) {
    usedPlain.add(group.title);
    if (group.description) usedPlain.add(group.description);
  }
  for (const item of catalog.items) {
    usedPlain.add(item.title);
    usedPlain.add(item.description);
    if (item.descriptionWhenEnhancementsOn) usedPlain.add(item.descriptionWhenEnhancementsOn);
    for (const option of item.options ?? []) usedPlain.add(option.label);
  }

  return { usedPlain, usedTemplate };
}

/** Read an ordered [key, value][] out of `export const NAME: Record<string, string> = {...};`. */
export function readRecordEntries(dictSource, varName) {
  const re = new RegExp(`export const ${varName}\\s*:\\s*Record<string,\\s*string>\\s*=\\s*\\{`);
  const match = re.exec(dictSource);
  if (!match) throw new Error(`Could not find ${varName} in the dictionary source`);
  const start = match.index + match[0].length - 1; // position of "{"
  let depth = 0;
  let i = start;
  let inStr = null;
  let escaped = false;
  for (; i < dictSource.length; i++) {
    const ch = dictSource[i];
    if (inStr) {
      if (escaped) escaped = false;
      else if (ch === "\\") escaped = true;
      else if (ch === inStr) inStr = null;
      continue;
    }
    if (ch === '"' || ch === "'" || ch === "`") inStr = ch;
    else if (ch === "{") depth++;
    else if (ch === "}") {
      depth--;
      if (depth === 0) { i++; break; }
    }
  }
  const literal = dictSource.slice(start, i);
  // eslint-disable-next-line no-eval
  const obj = (0, eval)(`(${literal})`);
  return Object.entries(obj);
}
