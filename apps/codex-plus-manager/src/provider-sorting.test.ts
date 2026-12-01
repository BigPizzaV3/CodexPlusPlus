import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { reorderProviderSlots } from "./provider-pool-layout.ts";

const read = (name: string) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");

test("统一供应商列表能拖动排序：聚合改共享供应商顺序（自动组按它尝试），Codex 直连改直连供应商顺序", () => {
  const codex = read("CodexConnectionMode.tsx");
  assert.match(codex, /<SortableRows[\s\S]*?onReorder=\{reorderPool\}/);
  assert.match(codex, /<SortableRows[\s\S]*?onReorder=\{reorderProfiles\}/);
  assert.match(codex, /"reorder_gateway_providers", \{ ids: next \}/);
  // 聚合按共享供应商的顺序列出来，拖完看到的就是调度顺序。
  assert.match(codex, /poolOrder\.get\(item\.poolEntry\?\.id/);
  const claude = read("ClaudeProviders.tsx");
  assert.match(claude, /<SortableRows[\s\S]*?onReorder=\{reorderPool\}/);
  assert.match(claude, /"reorder_gateway_providers", \{ ids: next \}/);
  // 能拖的列表不再按启用状态重排，否则拖完的位置会被挪走、拖动结果也会把「启用优先」写进调度顺序。
  assert.doesNotMatch(codex, /codexProviderListSections|enabledProvidersFirst/);
  assert.match(claude, /\n\s*: pool;/);
  const row = read("cx-layout.tsx");
  assert.match(row, /\{handle\}/);
});

test("只换列出来的那几家所在的位置，隐藏的其他 Agent 供应商不动", () => {
  // 池里 a、h（隐藏）、b、c：页面上把 c 拖到最前。
  assert.deepEqual(reorderProviderSlots(["a", "h", "b", "c"], ["c", "a", "b"]), ["c", "h", "a", "b"]);
});
