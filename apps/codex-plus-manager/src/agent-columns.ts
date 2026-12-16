export type AgentPage = "mcp" | "skills";
export type ManagementAgent = {
  id: string; name: string; mcp?: string; skills?: string; customMcp?: boolean; customSkills?: boolean;
  installed?: boolean; localOnly?: boolean; mcpError?: string; skillsError?: string;
};
const names = new Map<string, string>();
export function registerManagementAgents(agents: readonly ManagementAgent[]) {
  names.clear();
  for (const agent of agents) names.set(agent.id, agent.name);
}
export function managementAgentName(agent: string) {
  return names.get(agent) ?? agent;
}
export type AgentColumns = { order: string[]; hidden: string[]; shown?: string[] };
export type AgentColumnSettings = Record<AgentPage, AgentColumns>;
export const AGENT_COLUMN_KEY = "codex-plus-plus.agent-columns.v1";
export const defaultColumns: AgentColumns = { order: [], hidden: [] };

export function readAgentColumns(raw: string | null): AgentColumnSettings {
  if (raw === null) return { mcp: defaultColumns, skills: defaultColumns };
  const settings = JSON.parse(raw);
  for (const page of ["mcp", "skills"]) {
    for (const key of ["order", "hidden", "shown"]) {
      const list = settings?.[page]?.[key];
      if (key === "shown" && list === undefined) continue;
      if (!Array.isArray(list) || !list.every(item => typeof item === "string")) throw new SyntaxError("Invalid agent columns");
    }
  }
  return settings;
}

/** 内置路径只表示适配能力，不代表已安装。手动绑定和显示偏好只对当前页生效。 */
export function columnSource(agent: ManagementAgent, page: AgentPage, preferences: AgentColumns, connected: readonly string[]) {
  if (connected.includes(agent.id)) return "connected";
  if (page === "mcp" ? agent.customMcp : agent.customSkills) return "manual";
  if (agent.installed) return "installed";
  return preferences.shown?.includes(agent.id) ? "manual" : "unknown";
}

export function columnShown(agent: ManagementAgent, page: AgentPage, preferences: AgentColumns, connected: readonly string[]): boolean {
  return !preferences.hidden.includes(agent.id) && columnSource(agent, page, preferences, connected) !== "unknown";
}

/** 自定义顺序优先，其余按接入顺序、已安装或手动指定、未检测到分组。 */
export function orderAgentColumns<T extends string>(available: readonly T[], { order }: AgentColumns, connected: readonly string[], known: readonly string[] = []): T[] {
  const rank = (agent: T) => {
    const index = order.indexOf(agent);
    if (index >= 0) return index;
    const active = connected.indexOf(agent);
    return order.length + (active >= 0 ? active : connected.length + Number(!known.includes(agent)));
  };
  return [...available].sort((a, b) => rank(a) - rank(b));
}
