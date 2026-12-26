import type { AgentSessionView, SessionAgent } from "./gateway-model";

export type AgentList = { sessions: AgentSessionView[]; total: number; query: string; nextOffset: number; hasMore: boolean; error?: string };
export type AgentLists = Partial<Record<SessionAgent, AgentList>>;

export const sessionListCache: { lists: AgentLists; agent: SessionAgent | "all"; query: string } = {
  lists: {}, agent: "all", query: "",
};

const codexInvalidations = new Set<() => void>();

export function onCodexSessionsInvalidated(invalidate: () => void) {
  codexInvalidations.add(invalidate);
  return () => { codexInvalidations.delete(invalidate); };
}

/** 也通知已挂载的「全部」页，覆盖从另一个页签发起的操作较晚才返回的情况。 */
export function invalidateCodexSessions() {
  sessionListCache.lists = { ...sessionListCache.lists, codex: undefined };
  for (const invalidate of codexInvalidations) invalidate();
}

/** 只在收到明确的删除成功回执后更新缓存。 */
export function sessionDeleteSucceeded(status: string | undefined): boolean {
  return status === "ok" || status === "server_deleted" || status === "local_deleted";
}
