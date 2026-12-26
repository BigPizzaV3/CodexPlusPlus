import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, rmdirSync, rmSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { test } from "node:test";
import { appRoot, backendLiteralCandidates, collectInjectReferences, collectSourceKeys, dictionaryIssues } from "../../tools/i18n-scan.mjs";

test("注入分片、HTML 属性和皮肤里的引用有效，生成词典不能自己引用自己", (context) => {
  const root = mkdtempSync(path.join(tmpdir(), "codex-plus-inject-"));
  const dir = path.join(root, "fragments");
  mkdirSync(dir);
  const sources = {
    "page.js": 'const title = `第 ${index} 页`; const html = \'<b title="次要说明">打开页面</b>\'',
    "01-i18n-en.generated.js": 'const dict = { "旧英文": "old" }',
    "01-i18n-tw.generated.js": 'const dict = { "旧繁中": "old" }',
    "../dream-skin-runtime.js": 'const title = "皮肤设置"',
  };
  context.after(() => {
    for (const file of Object.keys(sources)) unlinkSync(path.join(dir, file));
    rmdirSync(dir);
    rmdirSync(root);
  });
  for (const [file, contents] of Object.entries(sources)) writeFileSync(path.join(dir, file), contents);
  const references = collectInjectReferences(dir);
  for (const key of ["第 {0} 页", "打开页面", "次要说明", "皮肤设置"]) assert.ok(references.has(key), key);
  assert.ok(!references.has("旧英文"));
  assert.ok(!references.has("旧繁中"));
});

test("跨文件追踪翻译参数，只收集被取用的字段和分支", (context) => {
  const dir = mkdtempSync(path.join(tmpdir(), "codex-plus-i18n-"));
  const model = path.join(dir, "model.ts");
  const page = path.join(dir, "page.tsx");
  context.after(() => {
    unlinkSync(model);
    unlinkSync(page);
    rmdirSync(dir);
  });
  writeFileSync(model, `
    export function view(enabled: boolean) {
      function unrelated() { return { title: "嵌套函数的返回值" }; }
      const detail = enabled ? "已开启" : "已关闭";
      if (enabled) return { title: "设置", detail, id: "内部标识" };
      return { title: "帮助", detail, id: "另一个标识" };
    }
    export const rows = [{ key: "未翻译字段", label: "列表项" }] as const;
  `);
  writeFileSync(page, `
    import { view as build, rows } from "./model";
    const data = build(flag);
    t(flag ? data.title : data.detail);
    rows.map((row) => t(row.label));
    [["id", "元组标签"]].map(([id, label]) => t(label));
    tf({ ok: "成功 {0} 次", failed: "失败 {0} 次" }[state], [count]);
    t({ active: "当前", removed: "过期" }["active"]);
    t(result.message ?? "读取失败");
    const loop = () => loop();
    t(loop());
    const unused = "只在源码中出现";
  `);
  const { usedPlain, usedTemplate, unresolvedArguments } = collectSourceKeys([model, page]);
  assert.deepEqual(usedPlain, new Set(["设置", "帮助", "已开启", "已关闭", "列表项", "元组标签", "当前", "读取失败"]));
  assert.deepEqual(usedTemplate, new Set(["成功 {0} 次", "失败 {0} 次"]));
  assert.equal(unresolvedArguments.length, 2);
  assert.match(unresolvedArguments[0], /page\.tsx:9:\d+$/);
  assert.match(unresolvedArguments[1], /page\.tsx:11:\d+$/);

  // 保留模型和调用，仅去掉 title 字段的翻译。未解析的其它调用也不能掩盖过期键。
  writeFileSync(page, `
    import { view } from "./model";
    const data = view(flag);
    console.log(data.title);
    t(data.detail);
    t(result.message);
  `);
  const changed = collectSourceKeys([model, page]);
  const { stale } = dictionaryIssues(changed.usedPlain, new Set(["设置", "帮助", "已开启", "已关闭"]));
  assert.deepEqual(stale, ["设置", "帮助"]);
  assert.equal(changed.unresolvedArguments.length, 1);
});

test("网关展示模型和延迟翻译的文案按 t 与 tf 分别收集", () => {
  const { usedPlain, usedTemplate } = collectSourceKeys([
    "GatewayPage.tsx", "gateway-model.ts", "config-doctor-model.ts", "provider-test.ts",
  ].map((name) => path.join(appRoot, "src", name)));
  for (const key of ["网关已开启", "配置已生效", "写入 Codex 配置", "改为启用并同步", "连续出错"]) {
    assert.ok(usedPlain.has(key), key);
    assert.ok(!usedTemplate.has(key), key);
  }
  assert.ok(!usedPlain.has("legacyEnabled"));
  for (const key of ["连续出错 · {0} 后恢复", "本次用的是末 4 位为 {0} 的 Key。", "先启用 AI 解释并保存，再用 AI 深度体检。"]) {
    assert.ok(usedTemplate.has(key), key);
    assert.ok(!usedPlain.has(key), key);
  }
});

test("后端候选跳过注释与测试，保留内联测试模块之后的原文", (context) => {
  const dir = mkdtempSync(path.join(tmpdir(), "codex-plus-backend-i18n-"));
  const source = path.join(dir, "commands.rs");
  const tests = path.join(dir, "commands_tests.rs");
  context.after(() => {
    unlinkSync(source);
    unlinkSync(tests);
    rmdirSync(dir);
  });
  writeFileSync(source, [
    'fn first() { ok("操作成功"); }',
    '// "注释里的文字"',
    '#[cfg(test)]',
    'mod tests {',
    '    fn check() {',
    '        assert_eq!(message, "测试夹具");',
    '    }',
    '}',
    'fn second() { failed("操作失败"); }',
  ].join("\n"));
  writeFileSync(tests, 'fn check() { ok("来自测试文件"); }');
  assert.deepEqual(backendLiteralCandidates([dir]), new Set(["操作成功", "操作失败"]));
});

test("动态后端候选、普通词典回退、缺失和确实过时的键分开诊断", () => {
  const result = dictionaryIssues(
    new Set(["已用", "新增", "回退词典中的键"]),
    new Set(["已用", "已移除", "后端原文"]),
    new Set(["回退词典中的键"]),
    new Set(["后端原文", "只在日志里出现"]),
  );
  assert.deepEqual(result, { missing: ["新增"], stale: ["已移除"], unresolved: ["后端原文"] });
});

test("CI 验证器区分执行异常、仅过期和大量诊断中的缺词", (context) => {
  const dir = mkdtempSync(path.join(tmpdir(), "codex-i18n-verify-"));
  context.after(() => rmSync(dir, { recursive: true, force: true }));
  mkdirSync(path.join(dir, "src"));
  for (const file of ["i18n-en.ts", "i18n-zh-tw.ts"]) writeFileSync(path.join(dir, "src", file), "");
  copyFileSync(new URL("../../tools/i18n-verify.mjs", import.meta.url), path.join(dir, "verify.mjs"));
  writeFileSync(path.join(dir, "i18n-scan.mjs"), `
    export const appRoot = process.cwd();
    export function collectUsedKeys() {
      if (process.env.MODE === "error") throw new Error("fixture failure");
      return { usedPlain: new Set(["使用"]), usedTemplate: new Set(), unresolvedArguments: [] };
    }
    export const readRecordEntries = () => [["使用", "Used"]];
    export const collectInjectReferences = () => [];
    export const backendLiteralCandidates = () => new Set();
    export const dictionaryIssues = (keys) => ({
      missing: keys.size && process.env.MODE === "missing" ? ["遗漏"] : [],
      stale: keys.size ? Array.from({ length: 900 }, () => "a".repeat(300)) : [],
      unresolved: [],
    });
  `);
  const run = (mode, args = ["--ci"]) => spawnSync(process.execPath, ["verify.mjs", ...args], {
    cwd: dir, env: { MODE: mode }, encoding: "utf8",
  });
  const error = run("error");
  assert.equal(error.status, 1);
  assert.match(error.stderr, /fixture failure/);
  const missing = run("missing");
  assert.equal(missing.status, 2);
  assert.deepEqual(JSON.parse(missing.stdout), { missing: 1, stale: 900 });
  assert.match(missing.stderr, /遗漏/);
  const stale = run("stale");
  assert.equal(stale.status, 0);
  assert.deepEqual(JSON.parse(stale.stdout), { missing: 0, stale: 900 });
  assert.equal(run("stale", []).status, 3);
});
