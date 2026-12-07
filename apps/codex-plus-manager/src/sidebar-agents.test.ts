/** 侧栏隐藏不用的 Agent（#3356）：纯逻辑与界面接线测试。 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  filterVisibleMcpAgents,
  filterVisibleSessionAgents,
  filterVisibleSidebarTools,
  normalizeHiddenSidebarAgents,
  resolveVisibleActiveTool,
  resolveVisibleSessionTab,
  toggleSidebarAgentHidden,
} from "./sidebar-agents.ts";
import { readAppSource } from "./app-source.test-helper.ts";

function readSource(path: string) {
  return readFileSync(new URL(path, import.meta.url), "utf8").replace(/\r\n/g, "\n");
}

test("规范化隐藏 Agent 列表：过滤未知项与重复项，且不允许全部隐藏", () => {
  assert.deepEqual(normalizeHiddenSidebarAgents(undefined), []);
  assert.deepEqual(
    normalizeHiddenSidebarAgents(["claude", "claude-desktop", "claude", "unknown"]),
    ["claude", "claude-desktop"],
  );
  // 三个全传入时至少保留 codex 可见。
  assert.deepEqual(
    normalizeHiddenSidebarAgents(["codex", "claude", "claude-desktop"]),
    ["claude", "claude-desktop"],
  );
});

test("切换单个 Agent 的显示状态：最后一个可见 Agent 不允许关掉", () => {
  assert.deepEqual(toggleSidebarAgentHidden([], "claude", false), ["claude"]);
  assert.deepEqual(toggleSidebarAgentHidden(["claude"], "claude-desktop", false), ["claude", "claude-desktop"]);
  // 只剩 codex 可见，再关 codex 返回 null。
  assert.equal(toggleSidebarAgentHidden(["claude", "claude-desktop"], "codex", false), null);
  // 重新打开 Claude Code。
  assert.deepEqual(toggleSidebarAgentHidden(["claude", "claude-desktop"], "claude", true), ["claude-desktop"]);
});

test("过滤侧栏工具与回退当前选中 Agent", () => {
  const tools = [
    { id: "codex", name: "Codex" },
    { id: "claude", name: "Claude Code" },
    { id: "claude-desktop", name: "Claude Desktop" },
  ];
  assert.deepEqual(
    filterVisibleSidebarTools(tools, ["claude", "claude-desktop"]).map((item) => item.id),
    ["codex"],
  );
  assert.deepEqual(
    filterVisibleSidebarTools(tools, ["codex"]).map((item) => item.id),
    ["claude", "claude-desktop"],
  );

  const fixed = new Set(["grok"]);
  assert.equal(resolveVisibleActiveTool("claude", fixed, ["claude"]), "codex");
  assert.equal(resolveVisibleActiveTool("codex", fixed, ["codex"]), "claude");
  assert.equal(resolveVisibleActiveTool("grok", fixed, ["codex"]), "claude");
  assert.equal(resolveVisibleActiveTool("claude-desktop", fixed, ["claude"]), "claude-desktop");
});

test("设置 → 通用有「显示的 Agent」开关，并连到侧栏、首页与 ⌘K", () => {
  const settings = readSource("./SettingsScreens.tsx");
  assert.match(settings, /<CxSection title=\{t\("显示的 Agent"\)\}>/);
  assert.match(settings, /disabled=\{isLastVisible\}/);
  assert.match(settings, /toggleSidebarAgentHidden\(current\.hiddenSidebarAgents/);

  const app = readAppSource();
  assert.match(app, /tools=\{visibleToolEntries\}/);
  assert.match(app, /for \(const tool of visibleToolEntries\.filter\(\(entry\) => entry\.switchable\)\)/);
  assert.match(app, /onExitSettings=\{\(\) => void navigate\(safeReturnRoute\(lastMainRoute\.current, hiddenSidebarAgents\)\)\}/);

  const home = readSource("./HomeScreen.tsx");
  assert.match(home, /const homeTools = tools\.filter\(\(tool\) => tool\.id !== "claude-desktop" \|\| !hasClaudeCode\);/);
  assert.match(home, /\{homeTools\.map\(renderAgentCard\)\}/);
  assert.match(readSource("./cx-pages-settings.css"), /:root \.shell \.home-agent-grid:has\(> :only-child\)/);
  assert.match(readSource("./cursor-ui.css"), /:root \.shell \.gw-switch\.is-on:disabled/);
});

test("隐藏的 Agent 联动过滤 MCP、Skills 与会话页签，并在当前会话页签被隐藏时自动回退（#3368 / #3516）", () => {
  // 默认 Grok 未接入本地服务时不展示（#3516）。
  assert.deepEqual(filterVisibleMcpAgents(["codex", "claude", "grok"], []), ["codex", "claude"]);
  assert.deepEqual(filterVisibleMcpAgents(["codex", "claude", "grok"], ["claude"]), ["codex"]);
  assert.deepEqual(filterVisibleMcpAgents(["codex", "claude", "grok"], ["codex"]), ["claude"]);
  // Grok 已接入本地服务时才展示 Grok 列。
  assert.deepEqual(filterVisibleMcpAgents(["codex", "claude", "grok"], [], true), ["codex", "claude", "grok"]);
  assert.deepEqual(filterVisibleMcpAgents(["codex", "claude", "grok"], ["claude"], true), ["codex", "grok"]);

  // 会话页的 Claude 页签包含 Claude Desktop 会话：仅当两者都隐藏时才隐去；Grok 未接入时不展示。
  assert.deepEqual(filterVisibleSessionAgents(["codex", "claude", "grok"], ["claude"]), ["codex", "claude"]);
  assert.deepEqual(filterVisibleSessionAgents(["codex", "claude", "grok"], ["claude", "claude-desktop"]), ["codex"]);
  assert.deepEqual(filterVisibleSessionAgents(["codex", "claude", "grok"], ["codex"]), ["claude"]);
  assert.deepEqual(filterVisibleSessionAgents(["codex", "claude", "grok"], ["claude", "claude-desktop"], true), ["codex", "grok"]);

  assert.equal(resolveVisibleSessionTab("codex", ["claude", "grok"]), "claude");
  assert.equal(resolveVisibleSessionTab("claude", ["codex", "grok"]), "codex");
  assert.equal(resolveVisibleSessionTab("all", ["codex", "grok"]), "all");
  assert.equal(resolveVisibleSessionTab("all", ["codex"]), "codex");

  const app = readAppSource();
  assert.match(app, /<SessionAgentTabs hiddenAgents=\{hiddenSidebarAgents\}[\s\S]*?showGrok=\{grokVisible\}/);
  assert.match(app, /<SessionsView agent=\{sessionTab\} hiddenAgents=\{hiddenSidebarAgents\}[\s\S]*?showGrok=\{grokVisible\}/);
  assert.match(app, /<McpPage[\s\S]*?hiddenAgents=\{hiddenSidebarAgents\}[\s\S]*?showGrok=\{grokVisible\}/);
  assert.match(app, /<SkillsPage hiddenAgents=\{hiddenSidebarAgents\}[\s\S]*?showGrok=\{grokVisible\}/);
});
