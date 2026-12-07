/** 侧栏与首页中可按需隐藏的 Agent 列表及其纯逻辑。 */

/** 用户可以在「设置 → 通用」里按需隐藏的侧栏 Agent（顺序与侧栏一致）。 */
export const toggleableSidebarAgents = ["codex", "claude", "claude-desktop"] as const;
export type ToggleableSidebarAgent = (typeof toggleableSidebarAgents)[number];

/** 规范化用户隐藏的 Agent 列表：过滤未知项、去重；不允许全隐藏（至少保留一个可见 Agent）。 */
export function normalizeHiddenSidebarAgents(raw: readonly string[] | null | undefined): ToggleableSidebarAgent[] {
  const allowed = new Set<string>(toggleableSidebarAgents);
  const result: ToggleableSidebarAgent[] = [];
  for (const item of raw ?? []) {
    if (allowed.has(item) && !result.includes(item as ToggleableSidebarAgent)) {
      result.push(item as ToggleableSidebarAgent);
    }
  }
  // 防止全隐藏导致侧栏无可用 Agent：至少保留 codex（与后端规则一致）。
  if (result.length >= toggleableSidebarAgents.length) {
    return result.filter((id) => id !== "codex");
  }
  return result;
}

/**
 * 切换单个 Agent 的显示状态。
 * - `visible = true`：从隐藏列表移除；
 * - `visible = false`：加入隐藏列表；若已是最后一个可见 Agent 则返回 null（不允许隐藏）。
 */
export function toggleSidebarAgentHidden(
  current: readonly string[] | null | undefined,
  agentId: ToggleableSidebarAgent,
  visible: boolean,
): ToggleableSidebarAgent[] | null {
  const hidden = normalizeHiddenSidebarAgents(current);
  if (visible) {
    return hidden.filter((id) => id !== agentId);
  }
  if (hidden.includes(agentId)) return hidden;
  const next = [...hidden, agentId];
  if (next.length >= toggleableSidebarAgents.length) return null;
  return next;
}

/** 按用户隐藏设置过滤侧栏 / 首页 / ⌘K 要展示的 Agent 列表。 */
export function filterVisibleSidebarTools<T extends { id: string }>(
  tools: readonly T[],
  hiddenAgents: readonly string[] | null | undefined,
): T[] {
  const userHidden = new Set<string>(normalizeHiddenSidebarAgents(hiddenAgents));
  return tools.filter((tool) => !userHidden.has(tool.id));
}

/** 计算当前应选中的可见 Agent：若目标被固定隐藏或被用户隐藏，则回退到第一个可见 Agent。 */
export function resolveVisibleActiveTool(
  toolId: string | null | undefined,
  fixedHidden: ReadonlySet<string>,
  hiddenAgents?: readonly string[] | null,
): string {
  const userHidden = new Set<string>(normalizeHiddenSidebarAgents(hiddenAgents));
  if (toolId && !fixedHidden.has(toolId) && !userHidden.has(toolId)) return toolId;
  return toggleableSidebarAgents.find((id) => !fixedHidden.has(id) && !userHidden.has(id)) ?? "codex";
}

/** 按用户隐藏设置过滤 MCP / Skills 页要展示的 Agent 列：隐藏用户在通用设置里关闭的 Agent，且 Grok 仅在已接入本地服务时展示（#3516）。 */
export function filterVisibleMcpAgents<T extends string>(
  agents: readonly T[],
  hiddenAgents?: readonly string[] | null,
  showGrok = false,
): T[] {
  const userHidden = new Set<string>(normalizeHiddenSidebarAgents(hiddenAgents));
  const filtered = agents.filter((agent) => {
    if (agent === "grok" && !showGrok) return false;
    return !userHidden.has(agent);
  });
  return filtered.length ? filtered : [...agents];
}

/** 按用户隐藏设置过滤「会话」页的 Agent 页签：Claude 会话页合并了 Claude Code 与 Claude Desktop，两者都隐藏时才隐去该页签；Grok 仅在已接入本地服务时展示（#3516）。 */
export function filterVisibleSessionAgents<T extends string>(
  agents: readonly T[],
  hiddenAgents?: readonly string[] | null,
  showGrok = false,
): T[] {
  const userHidden = new Set<string>(normalizeHiddenSidebarAgents(hiddenAgents));
  const hideClaudeSessions = userHidden.has("claude") && userHidden.has("claude-desktop");
  const filtered = agents.filter((agent) => {
    if (agent === "claude") return !hideClaudeSessions;
    if (agent === "grok" && !showGrok) return false;
    return !userHidden.has(agent);
  });
  return filtered.length ? filtered : [...agents];
}

/** 计算「会话」页当前应选中的页签：若当前 Agent 已被用户隐藏，回退到第一个可见 Agent。 */
export function resolveVisibleSessionTab<T extends string>(
  current: T,
  visibleAgents: readonly T[],
): T {
  if (current === "all" && visibleAgents.length > 1) return current;
  if (visibleAgents.includes(current)) return current;
  return visibleAgents[0] ?? current;
}
