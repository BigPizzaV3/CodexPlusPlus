// Shared scanning helpers for the manager i18n tooling (i18n-verify.mjs and
// i18n-gen-zh-tw.mjs):
//   - collectUsedKeys() walks the real t()/tf() call sites in the frontend
//     source plus the enhancement-settings catalog strings, so hand-added
//     wrapped strings are covered, not just the codemod's output.
//   - readRecordEntries() pulls an ordered `Record<string, string>` out of a
//     dictionary source file from the TypeScript AST without executing it.

import { createRequire } from "node:module";
import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import path from "node:path";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const repoRoot = path.resolve(__dirname, "..");
export const appRoot = path.join(repoRoot, "apps", "codex-plus-manager");
const require = createRequire(path.join(appRoot, "package.json"));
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

/** 注入页在组装时按这些引用复用管理器词典，不能把只在页面使用的词条判为过期。 */
export function collectInjectReferences(fragmentDir = path.join(repoRoot, "assets/inject/renderer-inject")) {
  const fragmentFiles = (readdirSync(fragmentDir, { withFileTypes: true }))
    // 两个生成词典都是纯词条字面量，不参与「分片里实际出现的文案」扫描，否则词典会自我引用导致漂移。
    .filter((entry) => entry.isFile() && entry.name.endsWith(".js")
      && entry.name !== "01-i18n-en.generated.js" && entry.name !== "01-i18n-tw.generated.js")
    .map((entry) => entry.name)
    .sort();

  const referenced = new Set();
  // 可选皮肤与注入页共用翻译机制。只收集词条，不把运行时代码打进默认分片。
  fragmentFiles.push("../dream-skin-runtime.js");
  for (const fileName of fragmentFiles) {
    const src = readFileSync(path.join(fragmentDir, fileName), "utf8");
    collectReferencedZhTexts(src, fileName, referenced);
  }
  return referenced;
}

/**
 * 要扫描的源文件：apps/codex-plus-manager/src 下全部 .ts/.tsx。
 * 排除测试文件与两份词典（i18n-en.ts / i18n-zh-tw.ts 是键的来源，不是调用点）。
 * 之前只列 5 个文件，其他文件里的 t() 字面量（如 CloudSyncPanel 的 WebDAV 区）会被漏掉，
 * 繁中词典缺键、运行时回退简中（2026-12-20 截图问题之一）。
 */
export function listSrcFiles() {
  const out = [];
  const walk = (dir) => {
    const entries = readdirSync(dir, { withFileTypes: true })
      .sort((a, b) => a.name.localeCompare(b.name));
    for (const entry of entries) {
      const abs = path.join(dir, entry.name);
      if (entry.isDirectory()) walk(abs);
      else if (/\.(ts|tsx)$/.test(entry.name)
        && !/\.(test|test-helper|spec)\.tsx?$/.test(entry.name)
        && entry.name !== "i18n-en.ts"
        && entry.name !== "i18n-zh-tw.ts") out.push(abs);
    }
  };
  walk(path.join(appRoot, "src"));
  return out;
}

// 这些模型把翻译推迟到渲染时，调用处可能只剩下组件参数或数组元素。
// 只登记有明确翻译约定的构造器和字段，不把所有中文字符串都算成翻译引用。
const textModels = new Set(["gateway-model.ts", "codex-wsl-sync-model.ts", "model-reasoning-probe.ts"]);
const plainFields = new Map([
  ["gateway-model.ts", ["zh"]], // routeNarrative 的文案参数，在 HubOverview 翻译
  ["gateway-agent-safety.ts", ["badge"]],
  ["compat-toggle-options.ts", ["title", "description", "directNote"]],
  ["pool-provider-tabs.ts", ["label"]],
  ["ClaudeDesktopPage.tsx", ["bashTimeoutWarning"]],
]);

function translatedArgument(call, file) {
  if (!ts.isIdentifier(call.expression) || !call.arguments.length) return;
  const name = call.expression.text;
  if (name === "t") return "plain";
  if (name === "tf" || name === "tfNodes") return "template";
  if (name === "tr" || (name === "hint" && ["provider-test.ts", "model-fingerprint.ts"].includes(file))) {
    return call.arguments.length === 1 ? "plain" : "template";
  }
  // ConfigDoctorPanel 对 DoctorText 一律调用 tf，包括没有参数的提示。
  if (file === "config-doctor-model.ts" && name === "text") return "template";
  if (file === "log-view-model.ts" && ["pushStatus", "pushValue"].includes(name)) return "plain";
}

function modelTextKind(node) {
  if (!textModels.has(path.basename(node.getSourceFile().fileName))) return;
  const args = node.properties.find((item) => item.name?.text === "args")?.initializer;
  if (args) return ts.isArrayLiteralExpression(args) && !args.elements.length ? "plain" : "template";
}

/** 只沿翻译参数的来源找字面量。保留字段路径，避免把同一对象里的 ID、颜色等误收为键。 */
export function collectSourceKeys(files) {
  // 用现有 TypeScript 绑定跨文件的 import 和局部变量；不加载词典、依赖和测试文件。
  const program = ts.createProgram(files, {
    target: ts.ScriptTarget.Latest, jsx: ts.JsxEmit.ReactJSX,
    module: ts.ModuleKind.ESNext, moduleResolution: ts.ModuleResolutionKind.Bundler,
    noResolve: true, noLib: true, types: [],
  });
  const checker = program.getTypeChecker();
  const usedPlain = new Set();
  const usedTemplate = new Set();
  const unresolved = new Set();

  function collect(argument, kind) {
    const keys = kind === "plain" ? usedPlain : usedTemplate;
    const active = new Set();
    const unknown = () => unresolved.add(argument);

    function follow(node, fields = []) {
      if (!node || active.has(node)) return unknown();
      active.add(node);
      try {
        resolve(node, fields);
      } finally {
        active.delete(node);
      }
    }

    function followDeclaration(decl, fields) {
      if (!decl) return unknown();
      if (ts.isVariableDeclaration(decl)) return follow(decl.initializer, fields);
      if (ts.isBindingElement(decl)) {
        const binding = decl.parent;
        const field = ts.isArrayBindingPattern(binding)
          ? String(binding.elements.indexOf(decl)) : (decl.propertyName ?? decl.name).text;
        return followDeclaration(binding.parent, [field, ...fields]);
      }
      if (ts.isParameter(decl) && decl.parent.parameters[0] === decl) {
        const call = decl.parent.parent;
        if (ts.isCallExpression(call) && ts.isPropertyAccessExpression(call.expression)
          && ["map", "filter", "find", "some", "forEach"].includes(call.expression.name.text)) {
          return follow(call.expression.expression, [null, ...fields]);
        }
      }
      unknown();
    }

    function followCall(node, fields) {
      const method = node.expression;
      const callback = node.arguments[0];
      // 诊断面板等通过 new Map([[状态码, 文案], ...]).get(状态码) 查找原文。
      if (ts.isPropertyAccessExpression(method) && method.name.text === "get") {
        const init = checker.getSymbolAtLocation(method.expression)?.valueDeclaration?.initializer;
        if (init && ts.isNewExpression(init) && init.expression.text === "Map" && init.arguments?.length) {
          return follow(init.arguments[0], [null, "1", ...fields]);
        }
      }
      let fn = checker.getResolvedSignature(node)?.declaration;
      if (ts.isPropertyAccessExpression(method) && method.name.text === "filter" && fields[0] === null) {
        return follow(method.expression, fields);
      }
      if (ts.isPropertyAccessExpression(method) && method.name.text === "map" && fields[0] === null) {
        fn = callback;
        fields = fields.slice(1);
      } else if (ts.isIdentifier(method) && method.text === "useMemo") {
        fn = callback;
      }
      if (!fn?.body || ["t", "tf", "tr"].includes(fn.name?.text)) return unknown();
      if (ts.isBlock(fn.body)) {
        const visitReturn = (child) => {
          if (ts.isReturnStatement(child)) follow(child.expression, fields);
          else if (!ts.isFunctionLike(child)) ts.forEachChild(child, visitReturn);
        };
        visitReturn(fn.body);
      } else follow(fn.body, fields);
    }

    function resolve(node, fields) {
      if (ts.isStringLiteralLike(node) && !fields.length) {
        if (node.text) keys.add(node.text);
      } else if (node.kind === ts.SyntaxKind.NullKeyword) {
        return;
      } else if (ts.isConditionalExpression(node)) {
        follow(node.whenTrue, fields);
        follow(node.whenFalse, fields);
      } else if (ts.isBinaryExpression(node)
        && [ts.SyntaxKind.QuestionQuestionToken, ts.SyntaxKind.BarBarToken].includes(node.operatorToken.kind)) {
        follow(node.left, fields);
        follow(node.right, fields);
      } else if (ts.isParenthesizedExpression(node) || ts.isAsExpression(node)
        || ts.isNonNullExpression(node) || ts.isSatisfiesExpression(node)) {
        follow(node.expression, fields);
      } else if (ts.isPropertyAccessExpression(node)) {
        follow(node.expression, [node.name.text, ...fields]);
      } else if (ts.isElementAccessExpression(node)) {
        const index = node.argumentExpression;
        // 动态索引可能取任意一项，固定索引则只读取对应的值。
        const field = ts.isStringLiteralLike(index) || ts.isNumericLiteral(index) ? index.text : null;
        follow(node.expression, [field, ...fields]);
      } else if (ts.isObjectLiteralExpression(node) && fields.length) {
        const [field, ...rest] = fields;
        if (field === "text" && modelTextKind(node)) return; // 由有参数/无参数的模型约定收集
        for (const item of node.properties) {
          if (ts.isSpreadAssignment(item)) follow(item.expression, fields);
          else if (field === null || item.name?.text === field) {
            if (ts.isPropertyAssignment(item)) follow(item.initializer, rest);
            else if (ts.isShorthandPropertyAssignment(item)) {
              followDeclaration(checker.getShorthandAssignmentValueSymbol(item)?.valueDeclaration, rest);
            }
          }
        }
      } else if (ts.isArrayLiteralExpression(node) && fields.length) {
        const [field, ...rest] = fields;
        if (field === null) node.elements.forEach((item) => follow(item, rest));
        else follow(node.elements[Number(field)], rest);
      } else if (ts.isIdentifier(node)) {
        let symbol = checker.getSymbolAtLocation(node);
        if (symbol?.flags & ts.SymbolFlags.Alias) symbol = checker.getAliasedSymbol(symbol);
        followDeclaration(symbol?.valueDeclaration, fields);
      } else if (ts.isCallExpression(node)) {
        followCall(node, fields);
      } else unknown();
    }

    follow(argument);
  }

  for (const abs of files) {
    const file = path.basename(abs);
    const visit = (node) => {
      if (ts.isCallExpression(node)) {
        const kind = translatedArgument(node, file);
        if (kind) collect(node.arguments[0], kind);
        if (file === "relay-local-proxy.ts" && ts.isPropertyAccessExpression(node.expression)
          && node.expression.expression.getText() === "reasons" && node.expression.name.text === "push") {
          node.arguments.forEach((argument) => collect(argument, "plain"));
        }
      } else if (ts.isPropertyAssignment(node) && plainFields.get(file)?.includes(node.name.text)) {
        collect(node.initializer, "plain");
      } else if (textModels.has(file) && ts.isObjectLiteralExpression(node)) {
        const kind = modelTextKind(node);
        const text = node.properties.find((item) => item.name?.text === "text")?.initializer;
        if (kind && text) collect(text, kind);
      }
      ts.forEachChild(node, visit);
    };
    visit(program.getSourceFile(abs));
  }
  const unresolvedArguments = [...unresolved].map((argument) => {
    const source = argument.getSourceFile();
    const { line, character } = source.getLineAndCharacterOfPosition(argument.getStart());
    return `${path.relative(repoRoot, source.fileName)}:${line + 1}:${character + 1}`;
  });
  return { usedPlain, usedTemplate, unresolvedArguments };
}

const backendRoots = [
  path.join(appRoot, "src-tauri", "src"),
  path.join(repoRoot, "crates", "codex-plus-core", "src"),
  path.join(repoRoot, "crates", "codex-plus-data", "src"),
];

// t(result.message) 等的精确来源跨越 IPC。后端源码中存在的原文单列为待核对，
// 不将它们加入已使用的键，也不要求每一条 Rust 日志都有翻译。
export function backendLiteralCandidates(roots = backendRoots) {
  const literals = new Set();
  for (const root of roots) {
    for (const entry of readdirSync(root, { recursive: true, withFileTypes: true })) {
      if (!entry.isFile() || !entry.name.endsWith(".rs") || /(^|_)tests?\.rs$/.test(entry.name)
        || path.relative(root, entry.parentPath).split(path.sep).includes("tests")) continue;
      const source = readFileSync(path.join(entry.parentPath, entry.name), "utf8");
      // 按同级缩进跳过内联测试模块，保留它后面的产品代码（如 relay_config.rs）。
      const production = source.replace(/^([ \t]*)#\[cfg\(test\)\]\s*mod\s+\w+\s*\{[ \t]*\r?\n[\s\S]*?^\1\}[ \t]*\r?$/gm, "");
      for (const match of production.matchAll(/\/\/[^\n]*|\/\*[\s\S]*?\*\/|"((?:\\.|[^"\\\n])*)"/g)) {
        if (match[1] && /\p{Script=Han}/u.test(match[1])) literals.add(match[1]);
      }
    }
  }
  return literals;
}

export function dictionaryIssues(used, translated, fallback = new Set(), candidates = new Set()) {
  const missing = [...used].filter((key) => !translated.has(key) && !fallback.has(key));
  const stale = [];
  const unresolved = [];
  for (const key of translated) {
    if (used.has(key)) continue;
    if (candidates.has(key)) unresolved.push(key);
    else stale.push(key);
  }
  return { missing, stale, unresolved };
}

/** Collect the keys referenced by t()/tf() across the source and the catalog. */
export function collectUsedKeys() {
  const { usedPlain, usedTemplate, unresolvedArguments } = collectSourceKeys(listSrcFiles());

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
  for (const item of [...(catalog.builtins ?? []), ...(catalog.dataSettings ?? [])]) {
    usedPlain.add(item.title);
    usedPlain.add(item.description);
  }

  return { usedPlain, usedTemplate, unresolvedArguments };
}

/** Read an ordered [key, value][] out of `export const NAME: Record<string, string> = {...};`. */
export function readRecordEntries(dictSource, varName) {
  const file = ts.createSourceFile("dictionary.ts", dictSource, ts.ScriptTarget.Latest, false, ts.ScriptKind.TS);
  for (const statement of file.statements) {
    if (!ts.isVariableStatement(statement)) continue;
    for (const decl of statement.declarationList.declarations) {
      if (!ts.isIdentifier(decl.name) || decl.name.text !== varName) continue;
      if (!decl.initializer || !ts.isObjectLiteralExpression(decl.initializer)) break;
      return decl.initializer.properties.map((entry) => {
        if (!ts.isPropertyAssignment(entry) || !ts.isStringLiteralLike(entry.name)
          || !ts.isStringLiteralLike(entry.initializer)) {
          throw new Error(`Expected a literal dictionary entry in ${varName}: ${entry.getText(file).slice(0, 80)}`);
        }
        return [entry.name.text, entry.initializer.text];
      });
    }
  }
  throw new Error(`Could not find ${varName} in the dictionary source`);
}
