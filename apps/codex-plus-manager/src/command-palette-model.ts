/** ⌘K 命令面板的数据与过滤逻辑（不依赖 React，便于测试）。 */
import type { ReactNode } from "react";

export type PaletteCommand = {
  id: string;
  /** 分组标题，例如「网关」「Codex」「操作」。 */
  group: string;
  label: string;
  /** 额外的匹配词（英文名、路由 id 等），不显示。 */
  keywords?: string;
  /** 分类内的设置项名称，命中时在分类名后显示。 */
  searchLabels?: string[];
  icon?: ReactNode;
  run: (matchedLabel?: string) => void;
};

type SearchEntry = Pick<PaletteCommand, "label" | "keywords" | "searchLabels"> & { group?: string };

/** 设置侧栏和命令面板共用：每个词都要命中，优先展示能解释命中的具体设置项。 */
export function filterCommands<T extends SearchEntry>(commands: T[], query: string): Array<T & { matchedLabel?: string }> {
  const terms = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  if (!terms.length) return commands;
  return commands.flatMap((command) => {
    const title = `${command.label} ${command.group ?? ""}`.toLowerCase();
    const extra = terms.filter((term) => !title.includes(term));
    if (!extra.length) return [command];
    const match = command.searchLabels?.find((label) => label.toLowerCase() === terms.join(" "))
      ?? command.searchLabels?.find((label) => extra.every((term) => label.toLowerCase().includes(term)));
    if (match) return [{ ...command, matchedLabel: match, label: `${command.label} · ${match}` }];
    const keywords = [command.keywords, ...(command.searchLabels ?? [])].join(" ").toLowerCase();
    return extra.every((term) => keywords.includes(term)) ? [command] : [];
  });
}

/**
 * 打开命令面板的快捷键提示，按真实绑定显示：macOS 是 ⌘K，Windows / Linux 是 Ctrl K
 * （App 里 metaKey || ctrlKey 加 K 都能打开；#2778：Windows 上原来也写 ⌘K）。
 */
export function paletteShortcutLabel(userAgent: string): string {
  return /\bMacintosh\b|\bMac OS X\b/i.test(userAgent) ? "⌘K" : "Ctrl K";
}

/** 当前平台的快捷键提示；没有 navigator（node 测试）时按 macOS 处理。 */
export const paletteShortcut = paletteShortcutLabel(typeof navigator === "undefined" ? "Macintosh" : navigator.userAgent);
