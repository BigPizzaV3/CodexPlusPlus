/** 「MCP 与 Skills」里 Codex++ 自带的 DeepSeek 工具（联网搜索 / 网页读取，issue #3118）。
 *  条目内容由后端 deepseek_tools 生成（只有启动命令和状态目录，没有 Key）；按 Agent 启停复用 MCP 页的通用写入。 */
import { MCP_AGENTS, type McpAgentId, type McpRow } from "./agent-mcp-model.ts";

export const DEEPSEEK_SERVER_ID = "deepseek_tools";

export type DeepseekToolsConfigView = { configured: boolean; keyHint: string; search: boolean; fetch: boolean };
export type DeepseekToolsStatus = {
  config: DeepseekToolsConfigView;
  serverId: string;
  /** 要写进各 Agent 的 `[mcp_servers.deepseek_tools]` 表体。 */
  tomlBody: string;
  /** 已有条目但不再指向当前 Codex++ 程序的 Agent（应用挪了位置等）。 */
  staleAgents: McpAgentId[];
  verified?: { results: number } | null;
};

export const isDeepseekRow = (row: Pick<McpRow, "id">) => row.id === DEEPSEEK_SERVER_ID;

/** 各 Agent 里已有的条目表体，交给后端判断是否需要更新启动路径。 */
export function deepseekBodies(row: McpRow | undefined): Partial<Record<McpAgentId, string>> {
  const bodies: Partial<Record<McpAgentId, string>> = {};
  for (const agent of MCP_AGENTS) {
    const entry = row?.byAgent[agent];
    if (entry) bodies[agent] = entry.tomlBody;
  }
  return bodies;
}

/** 开放的能力，按界面上的顺序。 */
export function deepseekCapabilities(config: Pick<DeepseekToolsConfigView, "search" | "fetch">): Array<"search" | "fetch"> {
  return (["search", "fetch"] as const).filter((capability) => config[capability]);
}
