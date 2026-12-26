type SessionUndo = { title: string; token: string; warning?: string; restoring: boolean };

// 切换页签会卸载「全部」。令牌只保存在本次窗口内，按删除顺序逐个撤销。
let entries: SessionUndo[] = [];
const listeners = new Set<() => void>();

function publish(next: SessionUndo[]) {
  entries = next;
  listeners.forEach((listener) => listener());
}

export const sessionUndo = {
  subscribe(listener: () => void) {
    listeners.add(listener);
    return () => { listeners.delete(listener); };
  },
  current: (): SessionUndo | undefined => entries[0],
  remember(title: string, rawToken?: string | null, warning?: string) {
    const token = rawToken?.trim();
    if (!token || entries.some((entry) => entry.token === token)) return;
    publish([{ title, token, warning, restoring: false }, ...entries]);
  },
  begin(token: string) {
    const current = entries[0];
    if (current?.token !== token || current.restoring) return false;
    publish([{ ...current, restoring: true }, ...entries.slice(1)]);
    return true;
  },
  retry(token: string) {
    publish(entries.map((entry) => entry.token === token ? { ...entry, restoring: false } : entry));
  },
  dismiss(token: string) {
    publish(entries.filter((entry) => entry.token !== token));
  },
};
