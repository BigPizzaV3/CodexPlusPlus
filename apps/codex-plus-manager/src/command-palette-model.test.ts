import assert from "node:assert/strict";
import test from "node:test";
import { filterCommands, paletteShortcutLabel, type PaletteCommand } from "./command-palette-model.ts";

const command = (id: string, group: string, label: string, keywords = ""): PaletteCommand => ({ id, group, label, keywords, run: () => undefined });
const commands = [
  command("a", "网关", "共享供应商", "gatewayProviders gateway"),
  command("b", "Codex", "供应商配置", "relay codex"),
  command("c", "Claude Code", "供应商配置", "claudeRelay claude"),
  command("d", "操作", "重启 Codex", "codex restart"),
];

test("空查询返回全部", () => {
  assert.equal(filterCommands(commands, "  ").length, 4);
});

test("多个词都要命中，可以跨标签、分组与关键词", () => {
  assert.deepEqual(filterCommands(commands, "供应商").map((item) => item.id), ["a", "b", "c"]);
  assert.deepEqual(filterCommands(commands, "claude 供应商").map((item) => item.id), ["c"]);
  assert.deepEqual(filterCommands(commands, "RESTART").map((item) => item.id), ["d"]);
  assert.deepEqual(filterCommands(commands, "不存在"), []);
});

test("设置搜索可命中具体字段，跨字段查询保留分类名，清空后不残留上一次命中的标签", () => {
  const settings = [{ ...command("general", "设置", "通用", "settings general"), searchLabels: ["管理器缩放", "界面主题"] }];
  const [match] = filterCommands(settings, "设置 管理器 缩放");
  assert.equal(match.label, "通用 · 管理器缩放");
  assert.equal(match.matchedLabel, "管理器缩放");
  assert.equal(filterCommands(settings, "theme").length, 0);
  assert.equal(filterCommands(settings, "缩放 主题")[0].label, "通用");
  assert.equal(filterCommands(settings, "")[0].label, "通用");
  const codex = [{ label: "Codex", searchLabels: ["应用与入口", "Codex 应用"] }];
  assert.equal(filterCommands(codex, "Codex 应用")[0].matchedLabel, "Codex 应用");
});

test("快捷键提示按平台显示：macOS 是 ⌘K，Windows / Linux 是 Ctrl K（#2778）", () => {
  assert.equal(paletteShortcutLabel("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15"), "⌘K");
  assert.equal(paletteShortcutLabel("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Edg/130.0"), "Ctrl K");
  assert.equal(paletteShortcutLabel("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36"), "Ctrl K");
});
