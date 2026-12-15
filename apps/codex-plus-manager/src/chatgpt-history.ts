export type ChatHistoryItem = { id: string; title: string; updated: number; archived: boolean };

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
    if (prior && prior.updated > updated) continue;
    // 重叠分卷可能缺少部分字段，不能把缺失的归档标记当成主动取消归档。
    const title = typeof row.title === "string" ? row.title.trim().slice(0, 1024) : prior?.title ?? "";
    const archived = typeof row.is_archived === "boolean" ? row.is_archived : prior?.archived ?? false;
    byId.set(id, { id, title, updated, archived });
  }
  if (data.length && !valid) throw new Error("invalid_export");
  return [...byId.values()].sort((a, b) => b.updated - a.updated || a.id.localeCompare(b.id));
}
