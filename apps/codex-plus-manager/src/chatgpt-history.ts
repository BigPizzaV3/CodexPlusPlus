import type { BackendSettings } from "./app-types";

export type ChatHistoryItem = { id: string; title: string; updated: number; archived: boolean };

// 只比较已保存的管理器账号引用，避免读取登录文件或把账号写入索引。
export function chatHistoryScope(settings?: Pick<BackendSettings, "nativeAuthSelection" | "activeRelayId" | "relayProfiles" | "chatgptCompatEnabled">) {
  if (!settings) return "pending";
  const profile = settings.relayProfiles?.find(item => item.id === settings.activeRelayId);
  const auth = settings.nativeAuthSelection;
  return JSON.stringify([settings.activeRelayId, settings.chatgptCompatEnabled === true,
    auth?.mode, auth?.mode === "account" ? auth.accountRef : null, profile?.officialAccountRef]);
}

let currentScope = "pending";
export function switchChatHistoryScope(scope: string) {
  if (currentScope === scope) return;
  currentScope = scope;
  replaceChatHistory([]);
}

// 另存为与原始分卷兼容的最小 JSON，显式选择字段，时间还原为 Unix 秒。
export function chatHistorySnapshot(rows: ChatHistoryItem[]) {
  return rows.map(row => ({
    conversation_id: row.id, title: row.title, update_time: row.updated / 1000, is_archived: row.archived,
  }));
}

// ZIP 对话框取消或读取期间切换账号、清空列表、添加链接时，不能覆盖新的索引。
export async function importChatHistory(previous: ChatHistoryItem[], readers: (() => Promise<unknown>)[]) {
  let next = previous;
  for (const read of readers) {
    const data = await read();
    if (data === null) return "cancelled";
    if (currentChatHistory() !== previous) return "changed";
    next = indexChatHistory(data, next);
  }
  replaceChatHistory(next);
  return "imported";
}

// 同一窗口内共享临时索引。跨设备仅传递用户主动添加的会话地址。
let historyIndex: ChatHistoryItem[] = [];
const listeners = new Set<() => void>();
export function subscribeChatHistory(listener: () => void) {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}
export const currentChatHistory = () => historyIndex;

export function replaceChatHistory(rows: ChatHistoryItem[]) {
  historyIndex = rows;
  listeners.forEach(listener => listener());
}

export function chatIdFromLink(link: string): string | undefined {
  return /^https:\/\/chatgpt\.com\/c\/([a-zA-Z0-9][a-zA-Z0-9-]{7,127})$/.exec(link)?.[1];
}

export function addChatLink(link: string): boolean {
  const id = chatIdFromLink(link);
  if (!id) return false;
  if (!historyIndex.some(row => row.id === id)) {
    replaceChatHistory(indexChatHistory([{ conversation_id: id }], historyIndex));
  }
  return true;
}

// 只接受一行一个明确的会话地址，不在任意正文或 HTML 中搜索 URL。
function parseChatLinkLine(line: string) {
  const value = line.replace(/^[-*+]\s+/, "");
  const markdown = /^\[([^\]]*)\]\(([^()\s]+)\)$/.exec(value);
  let title = "";
  let url = value;
  if (markdown) {
    title = markdown[1].trim();
    url = markdown[2];
  } else {
    const fields = value.split(/[ \t]+/);
    url = fields[0].startsWith("https://") ? fields.shift()! : fields.pop()!;
    title = fields.join(" ");
  }
  const id = chatIdFromLink(url);
  if (!id || title.length > 1024 || /:\/\/|[<>\p{Cc}\p{Bidi_Control}]/u.test(title)) return null;
  return { id, title };
}

export function addChatLinks(text: string) {
  if (text.length > 256 * 1024) return { error: "limit" } as const;
  const links = new Map<string, string>();
  let count = 0;
  for (const [i, raw] of text.split(/\r\n?|\n/).entries()) {
    const line = raw.trim();
    if (!line) continue;
    if (++count > 500) return { error: "limit" } as const;
    const item = parseChatLinkLine(line);
    if (!item) return { error: "invalid", line: i + 1 } as const;
    if (!links.get(item.id)) links.set(item.id, item.title);
  }
  if (!links.size) return { error: "invalid", line: 1 } as const;

  // 全部通过后再一次性发布。只为没有标题的记录补名，保留导出的归档与更新时间。
  const previous = new Map(historyIndex.map(row => [row.id, row]));
  const additions = [];
  let added = 0, named = 0;
  for (const [id, title] of links) {
    const prior = previous.get(id);
    if (prior?.title || (prior && !title)) continue;
    if (prior) named++;
    else added++;
    additions.push({ conversation_id: id, title, update_time: (prior?.updated ?? 0) / 1000 });
  }
  if (additions.length) replaceChatHistory(indexChatHistory(additions, historyIndex));
  return { added, named, singleId: links.size === 1 ? links.keys().next().value : undefined } as const;
}

function exportTimestamp(value: unknown): number {
  if (typeof value !== "number" || !Number.isFinite(value) || value <= 0 || value >= 8.64e12) return 0;
  // 通常为带小数的 Unix 秒，兼容已转成毫秒的分卷。
  return Math.round(value >= 1e12 ? value : value * 1000);
}

// 只保留导出文件的索引字段。消息正文、分享链接和附件不进入列表或本地存储。
export function indexChatHistory(data: unknown, previous: ChatHistoryItem[] = []): ChatHistoryItem[] {
  if (!Array.isArray(data)) throw new Error("invalid_export");
  const byId = new Map(previous.map(item => [item.id, item]));
  let valid = 0;
  for (const row of data) {
    if (!row || typeof row !== "object") continue;
    const id = row.conversation_id ?? row.id;
    if (typeof id !== "string" || !/^[a-z0-9][a-z0-9-]{7,127}$/i.test(id)) continue;
    if (!("mapping" in row || "conversation_id" in row)) continue;
    const updated = exportTimestamp(row.update_time) || exportTimestamp(row.create_time);
    valid++;
    const prior = byId.get(id);
    if (prior && prior.updated > updated) {
      if (!prior.title && typeof row.title === "string") {
        byId.set(id, { ...prior, title: [...row.title.trim()].slice(0, 1024).join("") });
      }
      continue;
    }
    // 重叠分卷可能缺少部分字段，不能把缺失的归档标记当成主动取消归档。
    const title = (typeof row.title === "string" ? [...row.title.trim()].slice(0, 1024).join("") : "") || prior?.title || "";
    const archived = typeof row.is_archived === "boolean" ? row.is_archived : prior?.archived ?? false;
    byId.set(id, { id, title, updated, archived });
  }
  if (data.length && !valid) throw new Error("invalid_export");
  return [...byId.values()].sort((a, b) => b.updated - a.updated || a.id.localeCompare(b.id));
}
