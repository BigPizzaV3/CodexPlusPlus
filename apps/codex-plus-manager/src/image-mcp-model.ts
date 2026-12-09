/** 「MCP」页里 Codex++ 自带的生图工具（issue #3564）：把本地服务里的生图模型作为 MCP 工具交给 Claude Code / Grok。
 *  条目内容由后端 image_mcp 生成（只有启动命令、状态目录和 Agent 身份，没有 token）；默认不写，用户按 Agent 手动打开。 */
import type { McpAgentId, McpRow } from "./agent-mcp-model.ts";

export const IMAGE_SERVER_ID = "codex_plus_image";

/** Codex 自带生图，只给另外两家。 */
export type ImageMcpAgent = "claude" | "grok";
export const IMAGE_MCP_AGENTS: readonly ImageMcpAgent[] = ["claude", "grok"];

export type ImageMcpStatus = {
  serverId: string;
  /** 各 Agent 的 `[mcp_servers.codex_plus_image]` 表体（带各自的 `--agent`）。 */
  tomlBodies: Partial<Record<ImageMcpAgent, string>>;
  /** 已有条目但不再指向当前 Codex++ 程序的 Agent（应用挪了位置等）。 */
  staleAgents: ImageMcpAgent[];
  /** 有 Agent 开着本地服务模式：生图要借它的本地 token。 */
  gatewayReady: boolean;
  /** 本地服务里认出的生图模型名。 */
  imageModels: string[];
  /** 不指定目录时图片保存的位置。 */
  outputDir: string;
};

export const isImageRow = (row: Pick<McpRow, "id">) => row.id === IMAGE_SERVER_ID;

export const isImageMcpAgent = (agent: McpAgentId): agent is ImageMcpAgent => agent === "claude" || agent === "grok";

/** 页面上显示的 Agent 里，能接生图工具的那些。 */
export const imageMcpAgents = (agents: readonly McpAgentId[]): ImageMcpAgent[] => agents.filter(isImageMcpAgent);

/** 各 Agent 里已有的条目表体，交给后端判断是否需要更新启动路径。 */
export function imageBodies(row: McpRow | undefined): Partial<Record<ImageMcpAgent, string>> {
  const bodies: Partial<Record<ImageMcpAgent, string>> = {};
  for (const agent of IMAGE_MCP_AGENTS) {
    const entry = row?.byAgent[agent];
    if (entry) bodies[agent] = entry.tomlBody;
  }
  return bodies;
}
