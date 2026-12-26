/** Codex 页签显示完整的会话管理，其余来源共用多 Agent 会话列表。 */
import { t } from "./i18n";
import { agentName, SESSION_AGENTS, type SessionAgent } from "./gateway-model";
import { AgentGlyph } from "./hub-shared";
import { filterVisibleSessionAgents } from "./sidebar-agents";

export type SessionTab = SessionAgent | "all" | "chatgpt";

export function SessionAgentTabs({
  value,
  onChange,
  hiddenAgents,
  showGrok = false,
}: {
  value: SessionTab;
  onChange: (next: SessionTab) => void;
  hiddenAgents?: readonly string[];
  showGrok?: boolean;
}) {
  const visibleIds = filterVisibleSessionAgents(SESSION_AGENTS, hiddenAgents, showGrok);
  const agentTabs = visibleIds.map((id) => ({ id, label: agentName(id) }));
  const tabs: Array<{ id: SessionTab; label: string }> = agentTabs.length > 1
    ? [...agentTabs, { id: "all", label: t("全部") }]
    : agentTabs;
  if (visibleIds.includes("codex")) tabs.splice(1, 0, { id: "chatgpt", label: "ChatGPT" });
  return (
    // 一组切换按钮（aria-pressed），和「按项目 / 按时间」一样；不是完整的 tab 模式，不声明 tablist / tab。
    <div aria-label={t("按 Agent 查看会话")} className="tp-tabs" role="group">
      {tabs.map((tab) => (
        <button aria-pressed={value === tab.id} data-active={value === tab.id} key={tab.id} onClick={() => onChange(tab.id)} type="button">
          {tab.id !== "all" && tab.id !== "chatgpt" ? <AgentGlyph agent={tab.id} /> : null}
          {tab.label}
        </button>
      ))}
    </div>
  );
}
