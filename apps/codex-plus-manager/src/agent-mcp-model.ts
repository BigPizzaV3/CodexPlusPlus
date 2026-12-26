/** 按服务器名合并各 Agent 的 MCP 条目。配置格式统一在后端转换。 */
import { contextEntryEnabledState as bodyEnabledState } from "./context-config-text.ts";

export { bodyEnabledState };

export type McpAgentId = string;

export type McpSaveOptions = {
  enabled: boolean;
  toggleOnly?: boolean;
  createOnly?: boolean;
  /** Codex 已保存到公共配置，但同步 live 失败时，重试只做同步。 */
  retrySyncContents?: string;
  onSyncFailed?: (contents: string) => void;
};

export type AgentMcpEntry = { id: string; tomlBody: string; enabled: boolean };
export type AgentMcpConfig = { agent: string; configPath: string; exists: boolean; entries: AgentMcpEntry[] };

export type McpRow = {
  id: string;
  /** 用于展示与编辑的表体：优先取 Codex 的，其次按可见列顺序。 */
  body: string;
  /** 每家的条目；没有的就是 undefined。 */
  byAgent: Partial<Record<McpAgentId, AgentMcpEntry>>;
};

/** 某家是否「在用」这台服务器：有条目且没停用。 */
export function mcpOn(row: McpRow, agent: McpAgentId): boolean {
  const entry = row.byAgent[agent];
  return Boolean(entry && entry.enabled);
}

/** 编辑和删除按可见列的顺序，只写入已有条目的 Agent（不论是否停用）。 */
export function mcpPresent(row: McpRow, agents: readonly McpAgentId[] = Object.keys(row.byAgent)): McpAgentId[] {
  return agents.filter((agent) => row.byAgent[agent]);
}

export function mergeMcpRows(codex: AgentMcpEntry[], others: Record<string, AgentMcpEntry[]>): McpRow[] {
  const rows = new Map<string, McpRow>();
  const add = (agent: McpAgentId, entries: AgentMcpEntry[]) => {
    for (const entry of entries) {
      const row = rows.get(entry.id) ?? { id: entry.id, body: entry.tomlBody, byAgent: {} };
      row.byAgent[agent] = entry;
      rows.set(entry.id, row);
    }
  };
  add("codex", codex);
  for (const [agent, entries] of Object.entries(others)) add(agent, entries);
  // Codex 的条目保持原有顺序排在前面，其余按名称排。
  const codexOrder = new Map(codex.map((entry, index) => [entry.id, index]));
  return [...rows.values()].sort((left, right) => {
    const a = codexOrder.get(left.id);
    const b = codexOrder.get(right.id);
    if (a !== undefined && b !== undefined) return a - b;
    if (a !== undefined) return -1;
    if (b !== undefined) return 1;
    return left.id.localeCompare(right.id);
  });
}

/** 某一列「已启用」的数量，用于列头。 */
export function mcpCount(rows: McpRow[], agent: McpAgentId): number {
  return rows.filter((row) => mcpOn(row, agent)).length;
}

/** 编辑器里用户亲手改了启停（例如插件把 `enabled = true` 改成 `false`）时返回新状态，否则 undefined。
 *  没改启停行时保存仍沿用各 Agent 原来的启停（表体可能取自另一家停用的条目）；改了就以用户为准（#3115）。 */
export function editedEnabledState(original: string | undefined, edited: string): boolean | undefined {
  const next = bodyEnabledState(edited);
  if (next === undefined) return undefined;
  return next === (bodyEnabledState(original) ?? true) ? undefined : next;
}
