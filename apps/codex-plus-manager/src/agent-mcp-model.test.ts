import assert from "node:assert/strict";
import test from "node:test";
import { bodyEnabledState, editedEnabledState, mcpCount, mcpOn, mcpPresent, mergeMcpRows } from "./agent-mcp-model.ts";
import { setContextEntryEnabled } from "./context-config-text.ts";
import { readAppSource } from "./app-source.test-helper.ts";

const entry = (id: string, enabled = true, tomlBody = `command = "${id}"\n`) => ({ id, enabled, tomlBody });

test("按名称合并三家，Codex 的顺序在前，其余按名称排", () => {
  const rows = mergeMcpRows([entry("zeta"), entry("alpha")], { claude: [entry("alpha"), entry("beta")], grok: [entry("gamma")] });
  assert.deepEqual(rows.map((row) => row.id), ["zeta", "alpha", "beta", "gamma"]);
  const alpha = rows.find((row) => row.id === "alpha")!;
  assert.deepEqual(mcpPresent(alpha), ["codex", "claude"]);
});

test("展示用表体优先取 Codex，其次 Claude、Grok", () => {
  const rows = mergeMcpRows([], { claude: [entry("x", true, "url = \"https://c\"\n")], grok: [entry("x", true, "url = \"https://g\"\n")] });
  assert.equal(rows[0].body, "url = \"https://c\"\n");
});

test("停用的条目算「在」但不算「在用」，计数只数在用的", () => {
  const rows = mergeMcpRows([entry("a", false), entry("b")], { grok: [entry("a", false)] });
  const a = rows.find((row) => row.id === "a")!;
  assert.equal(mcpOn(a, "codex"), false);
  assert.deepEqual(mcpPresent(a), ["codex", "grok"]);
  assert.equal(mcpCount(rows, "codex"), 1);
  assert.equal(mcpCount(rows, "claude"), 0);
});

test("MCP 动态列可独立合并、显示与筛选已有目标", () => {
  const rows = mergeMcpRows([], { opencode: [entry("docs")], "gemini-cli": [entry("docs", false)] });
  assert.deepEqual(mcpPresent(rows[0]), ["opencode", "gemini-cli"]);
  assert.deepEqual(mcpPresent(rows[0], ["gemini-cli", "vscode"]), ["gemini-cli"]);
  assert.equal(mcpOn(rows[0], "gemini-cli"), false);
});

test("MCP 页按统一管理清单读写，路径与配置命令均已注册", async () => {
  const { readFileSync } = await import("node:fs");
  const page = readFileSync(new URL("./ManagementPages.tsx", import.meta.url), "utf8");
  const lib = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  assert.match(page, /useAgentColumns\("mcp", managementAgents, connectedAgents,/);
  assert.match(page, /configPath: agentConfigs\[agent\]\.configPath/);
  // 各 Agent 的配置并行读取，读完之前页面显示读取中而不是「还没有 MCP 服务器」。
  assert.match(page, /const results = await Promise\.all\(targets\.map\(/);
  // 读取中是和列表行一样高的占位，不是一行文字（数据到了高度不跳）。
  assert.match(page, /kind === "mcp" && agentsLoading\n?\s*\? <CxLoading label=\{t\("正在读取各 Agent 的 MCP 配置…"\)\} \/>/);
  // 删除确认用危险样式，不用品牌主色。
  assert.match(page, /<Action danger disabled=\{busy\}[\s\S]*?>\{t\("确认删除"\)\}<\/Action>/);
  assert.match(page, /invoke<Result & \{ config\?: AgentMcpConfig; backupPath\?: string \}>\("save_agent_mcp"/);
  assert.match(page, /enabled: options\?\.enabled, toggleOnly: options\?\.toggleOnly/);
  for (const command of ["load_agent_mcp", "save_agent_mcp", "list_management_agents", "save_management_agent_paths"]) assert.ok(lib.includes(`agent_mcp_commands::${command}`), command);
});

test("表体的启停只认根字段，子表里的 enabled 不算", () => {
  assert.equal(bodyEnabledState("enabled = false\n"), false);
  assert.equal(bodyEnabledState("command = \"x\"\ndisabled = true\n"), false);
  assert.equal(bodyEnabledState("enabled = true # 注释\n"), true);
  assert.equal(bodyEnabledState("command = \"x\"\n"), undefined);
  assert.equal(bodyEnabledState("command = \"x\"\n[env]\nenabled = false\n"), undefined);
});

test("启停只修改根开关，保留多行字符串、数组、子表和行内注释", () => {
  const prefix = [
    'command = "local"',
    'description = """',
    "enabled = false",
    "disabled = true",
    "[metadata]",
    '"""',
    'args = [',
    '  "enabled = false",',
    ']',
    "# enabled = false",
  ].join("\n");
  const nested = "[tools.search]\nenabled = false # 工具\ndisabled = true\n";
  const original = prefix + '\n"enabled" = true # 服务\n' + nested;
  assert.equal(bodyEnabledState(original), true);
  assert.equal(bodyEnabledState(prefix + "\n" + nested), undefined);
  const disabled = setContextEntryEnabled(original, false);
  assert.equal(disabled, prefix + '\n"enabled" = false # 服务\n' + nested);
  assert.equal(setContextEntryEnabled(disabled, true), original);
  assert.equal(bodyEnabledState("enabled = true\ndisabled = true\n"), false);
  const legacy = setContextEntryEnabled("disabled = true # 历史\n" + nested, true);
  assert.equal(bodyEnabledState(legacy), true);
  assert.ok(legacy.endsWith("disabled = false # 历史\n" + nested));
});

test("#3115：编辑器里把插件改成 enabled = false 要生效，没动启停行时沿用原状态", () => {
  assert.equal(editedEnabledState("enabled = true\n", "enabled = false\n"), false);
  assert.equal(editedEnabledState("enabled = false\n", "enabled = true\n"), true);
  assert.equal(editedEnabledState("enabled = true\n", "enabled = true\nfoo = 1\n"), undefined);
  assert.equal(editedEnabledState("command = \"x\"\n", "command = \"y\"\n"), undefined);
  // 原表体没写 enabled 即默认启用：补一行 enabled = false 是停用，补 true 不算改动。
  assert.equal(editedEnabledState("command = \"x\"\n", "enabled = false\ncommand = \"x\"\n"), false);
  assert.equal(editedEnabledState(undefined, "enabled = true\n"), undefined);
});

test("#3115：保存时 Codex 以编辑器里改过的启停为准，不再一律改回原状态", async () => {
  const { readFileSync } = await import("node:fs");
  const page = readFileSync(new URL("./ManagementPages.tsx", import.meta.url), "utf8");
  assert.match(page, /const edited = editedEnabledState\(editor\.row\?\.body, body\);/);
  assert.match(page, /agent === "codex" && edited !== undefined \? edited : previous\?\.enabled \?\? true/);
});

test("#3115：「切换时保留」在连接页对直连和网关都可见，不再藏在直连供应商编辑里", async () => {
  const { readFileSync } = await import("node:fs");
  const app = readAppSource();
  assert.equal(app.match(/relayPreserveNonproviderSettings:\s*(?:event\.currentTarget\.checked|!\(normalized\.relayPreserveNonproviderSettings === true\))/g)?.length, 1);
  const row = app.indexOf('className="cx-preserve-row"');
  assert.ok(row > 0);
  // 只受配置切换总开关控制，不受「被网关接管」影响。
  const guard = app.lastIndexOf("{normalized.relayProfilesEnabled ? (", row);
  assert.ok(guard > 0 && row - guard < 200, "保留开关应只由 relayProfilesEnabled 控制");
});
