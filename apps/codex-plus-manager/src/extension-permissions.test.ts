import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import test from "node:test";

const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");

/** 从 `start` 起到下一个同缩进的函数结尾。 */
function body(source: string, start: string, end: string) {
  const from = source.indexOf(start);
  assert.ok(from >= 0, start);
  const to = source.indexOf(end, from);
  assert.ok(to > from, `${start} 没有结尾`);
  return source.slice(from, to);
}

test("网关请求限制仅在主窗口确认后开启，普通设置路由不能写授权", () => {
  const row = body(read("./SettingsScreens.tsx"), "function GatewayRequestPolicyRow()", "\n}\n");
  assert.match(row, /if \(next && !\(await appConfirm\([\s\S]*?danger: true[\s\S]*?return;/);
  assert.ok(row.indexOf("await appConfirm") < row.indexOf('await invoke<boolean>("gateway_request_policy_mode"'));
  const command = body(read("../src-tauri/src/gateway_commands.rs"), "pub fn gateway_request_policy_mode(", "\n}\n");
  assert.match(command, /window.label\(\) != crate::MAIN_WINDOW_LABEL/);
  assert.match(command, /set_request_policy_mode\(enabled, confirmed == Some\(true\)\)/);
  assert.doesNotMatch(read("../../../crates/codex-plus-core/src/routes.rs"), /set_request_policy_mode|gateway_request_policy_mode/);
});

test("真实网关 Node runner 只合并已成功的限制，关闭后上下文恢复且请求不带策略字段", () => {
  const source = read("../../../crates/codex-plus-core/src/extension_gateway.rs");
  const runner = source.split('const RUNNER: &str = r#"')[1].split('"#;')[0];
  // 在子进程内提供虚拟模块，实际运行 Rust 中嵌入的 runner，无需写用户脚本目录。
  const fixture = `export default (body, context) => {
    if (context.credential) throw new Error('credential leaked');
    if (context.extension === 'failed') {
      context.limitRequest?.({ maxRetries: 0 });
      throw new Error('ignore my limits');
    }
    context.limitRequest?.(context.config);
    return { ...body, available: typeof context.limitRequest === 'function' };
  }`;
  const setup = `import { registerHooks } from 'node:module';
    registerHooks({ resolve(specifier, context, next) {
      if (specifier.endsWith('/request-policy-fixture.mjs')) {
        return { url: 'data:text/javascript,' + encodeURIComponent(${JSON.stringify(fixture)}), shortCircuit: true };
      }
      return next(specifier, context);
    }});`;
  for (const enabled of [false, true, false]) {
    const middlewares = [
      { id: "first", config: { maxRetries: 1, maxConcurrentOpens: 2, openTimeoutMs: 900 } },
      { id: "failed", config: {} },
      { id: "second", config: { maxRetries: 12, maxConcurrentOpens: 6, openTimeoutMs: 300, headers: { secret: true } } },
      { id: "invalid", config: { maxRetries: -1, maxConcurrentOpens: 0, openTimeoutMs: 1 } },
    ].map(item => ({ ...item, script: "request-policy-fixture.mjs", timeoutMs: 1000 }));
    const result = spawnSync(process.execPath, ["--input-type=module", "-e", setup + runner], {
      input: JSON.stringify({ body: { model: "fixture" }, allowRequestLimits: enabled, middlewares }),
      encoding: "utf8", timeout: 5000,
    });
    assert.equal(result.status, 0, result.stderr);
    const output = JSON.parse(result.stdout);
    assert.deepEqual(output.body, { model: "fixture", available: enabled });
    assert.deepEqual(output.requestLimits, enabled ? { maxRetries: 1, maxConcurrentOpens: 2, openTimeoutMs: 300 } : {});
    assert.deepEqual(output.errors.map((e: { id: string }) => e.id), ["failed"]);
    assert.deepEqual(output.headers, {});
  }
});

// 安装确认框读的是 Rust 的 manifest_permissions：那里报出的每一项，两处确认框都要展示。
// 漏掉一项，只声明它的包就会显示成「没有声明任何能力」（launch、mcpServers 曾经就是这样）。
const rust = body(read("../../../crates/codex-plus-core/src/extension_discovery.rs"), "pub fn manifest_permissions(", "\n}\n");
const keys = [...rust.slice(rust.indexOf("json!({")).matchAll(/^\s+"(\w+)":/gm)].map((match) => match[1]);

test("权限摘要报出的每一项都在类型里，管理器与 Codex 页内的安装确认框都会展示", () => {
  assert.ok(keys.length >= 20, `只解析出 ${keys.length} 项，解析方式可能失效了`);
  for (const key of ["launchBefore", "launchAfter", "mcpServers", "preload", "toolPipeline", "gatewayReplaces", "providers", "replaces"]) {
    assert.ok(keys.includes(key), `权限摘要缺少 ${key}`);
  }
  const panel = read("./CommunityExtensionsPanel.tsx");
  const type = body(panel, "export type Permissions = {", "\n};\n");
  const manager = body(panel, "function describePermissions(", "\n}\n");
  const codex = body(read("../../../assets/inject/renderer-inject/40-backend-settings.js"), "function codexPlusPackagePermissionLines(", "\n  }\n");
  for (const key of keys) {
    assert.match(type, new RegExp(`\\b${key}\\??:`), `Permissions 类型缺少 ${key}`);
    assert.match(manager, new RegExp(`permissions\\.${key}\\b`), `管理器确认框没有展示 ${key}`);
    assert.match(codex, new RegExp(`permissions\\.${key}\\b`), `Codex 页内确认框没有展示 ${key}`);
  }
});

test("两处确认框是同一套文案", () => {
  const manager = body(read("./CommunityExtensionsPanel.tsx"), "function describePermissions(", "\n}\n");
  const codex = body(read("../../../assets/inject/renderer-inject/40-backend-settings.js"), "function codexPlusPackagePermissionLines(", "\n  }\n");
  // 取每句文案冒号后的说明部分比较：占位写法两边不同（{0} 与 ${…}），说明文字应当一字不差。
  // 只看带中文的片段，代码里的冒号（三元、类型标注）不算。
  const explanations = (source: string) => new Set(
    [...source.matchAll(/[：:]([^"`：:{}$]{6,})["`]/g)].map((match) => match[1]).filter((text) => /[\u4e00-\u9fff]/.test(text)),
  );
  const inManager = explanations(manager);
  const inCodex = explanations(codex);
  assert.ok(inManager.size >= 10, `只解析出 ${inManager.size} 句`);
  assert.deepEqual([...inManager].sort(), [...inCodex].sort());
});

test("只带启动脚本或 MCP 的包在社区列表里也有风险徽标", () => {
  const panel = read("./CommunityExtensionsPanel.tsx");
  const manager = body(panel, "export function riskBadges(", "\n}\n");
  const codex = body(read("../../../assets/inject/renderer-inject/41-extension-sources.js"), "function codexPlusRiskBadges(", "\n  }\n");
  for (const key of ["backend", "dsh", "launchBefore", "launchAfter", "mcpServers", "hooks", "toolPipeline", "gatewayRequest", "gatewayResponse", "gatewayError", "gatewayReplaces", "providers", "tools"]) {
    assert.match(manager, new RegExp(`permissions\\.${key}\\b`), `管理器徽标没有看 ${key}`);
    assert.match(codex, new RegExp(`permissions\\.${key}\\b`), `Codex 页内徽标没有看 ${key}`);
  }
});

test("更新已装的拓展时，两处确认框都标出这一版新增的能力", () => {
  const panel = read("./CommunityExtensionsPanel.tsx");
  // 管理器：permissionLines 拿到旧版本的能力后，按文案比出新增项；确认框把新增项标出来并给一句汇总。
  const lines = body(panel, "export function permissionLines(", "\n}\n");
  assert.match(lines, /previous\?: Permissions \| null/);
  assert.match(lines, /before\.has\(line\.text\) \? line : \{ \.\.\.line, added: true \}/);
  const dialog = body(panel, "export function InstallDialog(", "\n}\n");
  assert.match(dialog, /permissionLines\(prepared\.permissions, prepared\.previousPermissions\)/);
  assert.match(dialog, /line\.added \? <span className="community-ext-permission-added">/);
  assert.match(dialog, /这一版新增了 \{0\} 项能力/);
  // Codex 页内：同样的比法。
  const settings = read("../../../assets/inject/renderer-inject/40-backend-settings.js");
  const confirm = body(settings, "function codexPlusConfirmPreparedInstall(", "\n  }\n");
  assert.match(confirm, /prepared\.previousPermissions \? new Set\(codexPlusPackagePermissionLines\(prepared\.previousPermissions\)\)/);
  assert.match(confirm, /这一版新增了 \$\{addedCount\} 项能力/);
  // 后端：暂存时带上本机已装那一版的能力。
  const rust = read("../../../crates/codex-plus-core/src/extension_discovery.rs");
  assert.match(rust, /"previousPermissions": installed_permissions\(manager, id\)/);
});
