import type { ChatHistoryItem } from "./chatgpt-history";

export type SyncResource = { label: string; link: string };

// 标题只用于本机筛选，候选项与提交数据均只保留 ID。
export function localResourceChoices(
  skills: readonly SyncResource[], chats: readonly ChatHistoryItem[], query: string,
  outgoing: readonly SyncResource[], limit = 12,
): SyncResource[] {
  const needle = query.trim().toLowerCase();
  const seen = new Set(outgoing.map(item => item.link));
  const result: SyncResource[] = [];
  const append = (label: string, link: string) => {
    if (seen.has(link)) return;
    seen.add(link);
    result.push({ label, link });
  };
  for (const skill of skills) {
    if (result.length >= limit) break;
    if (skill.label.toLowerCase().includes(needle)) append(skill.label, skill.link);
  }
  for (const { id, title } of chats) {
    if (result.length >= limit) break;
    if (!/^[a-z0-9][a-z0-9-]{7,127}$/i.test(id)) continue;
    const label = `ChatGPT · ${id}`;
    if (label.toLowerCase().includes(needle) || title.toLowerCase().includes(needle)) {
      append(label, `https://chatgpt.com/c/${id}`);
    }
  }
  return result;
}
