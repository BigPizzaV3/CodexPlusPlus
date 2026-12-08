import assert from "node:assert/strict";
import test from "node:test";
import { mergeMcpRows } from "./agent-mcp-model.ts";
import { DEEPSEEK_SERVER_ID, deepseekBodies, deepseekCapabilities, isDeepseekRow } from "./deepseek-tools-model.ts";
import { readFileSync } from "node:fs";

test("按条目 id 认出 DeepSeek 工具行，收集各 Agent 已有的表体", () => {
  const body = 'command = "/app/CodexPlusPlus"\nargs = ["--codex-plus-deepseek-mcp"]\n';
  const rows = mergeMcpRows([{ id: DEEPSEEK_SERVER_ID, tomlBody: `enabled = false\n${body}`, enabled: false }, { id: "fetch", tomlBody: "command = \"uvx\"\n", enabled: true }], {
    claude: [{ id: DEEPSEEK_SERVER_ID, tomlBody: body, enabled: true }],
  });
  const row = rows.find(isDeepseekRow)!;
  assert.ok(row);
  assert.equal(rows.filter(isDeepseekRow).length, 1);
  assert.deepEqual(deepseekBodies(row), { codex: `enabled = false\n${body}`, claude: body });
  assert.deepEqual(deepseekBodies(undefined), {});
});

test("开放的能力按搜索、读取的顺序列出", () => {
  assert.deepEqual(deepseekCapabilities({ search: true, fetch: true }), ["search", "fetch"]);
  assert.deepEqual(deepseekCapabilities({ search: false, fetch: true }), ["fetch"]);
  assert.deepEqual(deepseekCapabilities({ search: false, fetch: false }), []);
});

test("后端命令已注册，MCP 页把 DeepSeek 行单独放在「Codex++ 提供」一节", () => {
  const lib = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  assert.ok(lib.includes("deepseek_tools_commands::deepseek_tools_request"));
  const page = readFileSync(new URL("./ManagementPages.tsx", import.meta.url), "utf8");
  assert.match(page, /allRows\.filter\(\(row\) => !isDeepseekRow\(row\)\)/, "通用列表里不再出现 DeepSeek 行");
  assert.match(page, /invoke<DeepseekToolsStatus>\("deepseek_tools_request"/);
  // 没有 Key 时打开开关先去填 Key，而不是写进一个调用必失败的条目。
  assert.match(page, /!on && !deepseek\.config\.configured/);
});
