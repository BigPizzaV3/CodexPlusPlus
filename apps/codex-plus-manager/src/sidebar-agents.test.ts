/** 侧栏隐藏不用的 Agent（#3356）：纯逻辑与界面接线测试。 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  filterVisibleSidebarTools,
  normalizeHiddenSidebarAgents,
  resolveVisibleActiveTool,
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
