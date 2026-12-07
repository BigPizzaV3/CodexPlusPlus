import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { readAppSource } from "./app-source.test-helper.ts";

// Windows 检出（core.autocrlf）下源码是 CRLF，先归一化换行。
const app = readAppSource().replace(/\r\n/g, "\n");
const gatewayProviders = readFileSync(new URL("./GatewayProviders.tsx", import.meta.url), "utf8").replace(/\r\n/g, "\n");

test("Codex「连接与供应商」改用新版 ProviderAdder 目录与表单弹窗，老版全屏 ProviderCatalogScreen 已移除", () => {
  assert.doesNotMatch(app, /function ProviderCatalogScreen|<ProviderCatalogScreen/);
  assert.match(app, /const openCatalog = \(\) => \{ setNewProfileDraft\(null\); setDetailProfileId\(null\); setPoolAdding\(true\); \};/);
  assert.match(app, /<PoolProviderAdder[\s\S]*?directOnly=\{mode === "direct"\}[\s\S]*?onSubmitDraft=\{submitCodexFromAdder\}[\s\S]*?scope="codex"/);
});

test("新版 ProviderAdder 从目录进入表单后点取消会返回目录；独立 Agent 模式下隐藏底部全局 Agent 勾选", () => {
  const adder = gatewayProviders.slice(gatewayProviders.indexOf("export function ProviderAdder("));
  assert.match(adder, /if \(startWith === "catalog"\) setCatalogOpen\(true\);/);
  assert.match(adder, /const agentPicks = effectiveScope \? null : <AgentPicks/);
});

test("Codex 页聚合模式下添加供应商（含自定义配置）回退到共享池创建，不再写进直连列表（#3409）", () => {
  const app = readAppSource().replace(/\r\n/g, "\n");
  const submit = app.slice(app.indexOf("const submitCodexFromAdder"));
  assert.match(submit, /if \(mode === "aggregate"\) return "fallback";/);
  assert.match(app, /const mode: CodexConnectionMode = viewMode;/);
});

test("Codex 页空共享池时点「聚合」先进入聚合视图，避免无法添加共享供应商的死循环（#3414）", () => {
  const relay = readFileSync(new URL("./RelayScreen.tsx", import.meta.url), "utf8").replace(/\r\n/g, "\n");
  assert.match(relay, /onAggregate=\{\(\) => \{[\s\S]*?setViewMode\("aggregate"\);[\s\S]*?if \(!takenOverByGateway\) onConnectGateway\?\.\(\);/);
});

test("Codex 与 Claude 供应商页在 Key 冷却/停用或熔断时均提供「重置 Key 状态」入口（#3386）", () => {
  for (const name of ["CodexConnectionMode.tsx", "ClaudeProviders.tsx"]) {
    const source = readFileSync(new URL(`./${name}`, import.meta.url), "utf8").replace(/\r\n/g, "\n");
    assert.match(source, /reset_gateway_key_health/, `${name} should invoke reset_gateway_key_health`);
  }
});

test("直连模式下添加供应商仍保留 ChatGPT 官方订阅，切官方直连时自动补建配置并校验切换结果（#3475）", () => {
  assert.match(gatewayProviders, /kind: "chatgpt", name: "ChatGPT", sub: t\("官方订阅"\), supportsDirect: true/);
  assert.match(gatewayProviders, /filter\(\(item\) => \(!directOnly \|\| item\.supportsDirect\)/);
  const directSwitch = app.slice(app.indexOf("const switchChatgptDirect"), app.indexOf("const codexToolEntry"));
  assert.match(directSwitch, /needsDirectProvider/);
  assert.match(directSwitch, /const switched = await switchRelayProfile\(/);
  assert.match(directSwitch, /if \(!switched\) return;/);
});
