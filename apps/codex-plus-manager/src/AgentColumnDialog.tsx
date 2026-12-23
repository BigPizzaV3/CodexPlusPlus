import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import { FolderOpen, RotateCcw, Unlink } from "lucide-react";
import { t, tf } from "./i18n";
import { Action, ManagementDrawer, SearchBox } from "./ManagementPages";
import { SortableRows } from "./SortableRows";
import { onTabListKeyDown } from "./tablist-keys";
import { skillBatchRegistry } from "./skill-agent-batch";
import { AgentGlyph } from "./hub-shared";
import { homePath } from "./lib/utils";
import { AGENT_COLUMN_KEY, columnShown, columnSource, defaultColumns, orderAgentColumns, readAgentColumns, type AgentColumnSettings, type AgentPage, type ManagementAgent } from "./agent-columns";

export default function AgentColumnDialog({ page, available, connected, settings, onManagementAgentsChange, onSave, onClose }: {
  page: AgentPage; available: ManagementAgent[]; connected: readonly string[]; settings: AgentColumnSettings | null;
  onManagementAgentsChange: (next: ManagementAgent[]) => void;
  onSave: (next: AgentColumnSettings) => void; onClose: () => void;
}) {
  const [tab, setTab] = useState(page);
  const [draft, setDraft] = useState(() => settings ?? readAgentColumns(null));
  const [query, setQuery] = useState("");
  const [bindings, setBindings] = useState(available);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState("");
  const search = query.trim().toLowerCase();
  const byId = new Map(bindings.map(agent => [agent.id, agent]));
  const { order, hidden, shown = [] } = draft[tab];
  const known = bindings.filter(agent => columnSource(agent, tab, draft[tab], connected) !== "unknown").map(agent => agent.id);
  const agents = orderAgentColumns(bindings.filter(agent => `${agent.id} ${agent.name}`.toLowerCase().includes(search)).map(agent => agent.id), draft[tab], connected, known);
  const count = known.filter(id => !hidden.includes(id)).length;
  const hasDefault = (page: AgentPage) => bindings.some(agent => columnShown(agent, page, defaultColumns, connected));
  const empty = (["mcp", "skills"] as const).find(page => hasDefault(page) && !bindings.some(agent => columnShown(agent, page, draft[page], connected)));
  const sourceLabels = { connected: t("已接入"), manual: t("已手动指定"), installed: t("已安装"), unknown: t("未检测到") };
  const check = (agent: ManagementAgent, display: boolean) => {
    const next = { ...draft[tab], hidden: display ? hidden.filter(id => id !== agent.id) : [...hidden, agent.id] };
    if (display) next.shown = [...shown, agent.id];
    else if (shown.includes(agent.id)) next.shown = shown.filter(id => id !== agent.id);
    setDraft({ ...draft, [tab]: next });
  };
  const bind = async (agent: ManagementAgent, remove: boolean) => {
    setSaveError("");
    try {
      const path = remove ? undefined : await open(tab === "skills"
        ? { directory: true, title: t("选择已有的 skills 目录") }
        : { filters: [{ name: "mcpServers", extensions: ["json"] }], title: t("选择包含 mcpServers 的 JSON 文件") });
      if (path === null) return;
      setBindings(bindings.map(item => item.id === agent.id ? { ...item, [tab]: path,
        [tab === "mcp" ? "customMcp" : "customSkills"]: !!path, [tab === "mcp" ? "mcpError" : "skillsError"]: undefined } : item));
      if (path) setDraft({ ...draft, [tab]: { ...draft[tab], hidden: hidden.filter(id => id !== agent.id) } });
    } catch (error) { setSaveError(String(error)); }
  };
  const save = async () => {
    setSaving(true);
    setSaveError("");
    try {
      if (bindings !== available) {
        if (skillBatchRegistry.getSnapshot().length || skillBatchRegistry.getUpdates().length) {
          throw new Error(t("正在处理 Skills，请等操作结束后再修改绑定。"));
        }
        const paths = bindings.filter(agent => agent.customMcp || agent.customSkills).map(agent => ({
          id: agent.id, mcp: agent.customMcp ? agent.mcp : undefined, skills: agent.customSkills ? agent.skills : undefined,
        }));
        const next = await invoke<ManagementAgent[]>("save_management_agent_paths", { paths });
        onManagementAgentsChange(next);
      }
      localStorage.setItem(AGENT_COLUMN_KEY, JSON.stringify(draft));
      onSave(draft);
      onClose();
    } catch (error) { setSaveError(String(error)); }
    finally { setSaving(false); }
  };
  const bindTitle = tab === "mcp" ? t("绑定 MCP 配置") : t("绑定 Skills 目录");
  return <ManagementDrawer title={t("管理 Agent")} modal="form" onClose={onClose} closeDisabled={saving} footer={<>
    <Action onClick={onClose} disabled={saving}>{t("取消")}</Action>
    <Action primary onClick={save} disabled={saving || !!empty}>{t("保存")}</Action>
  </>}>
    <div className="mg-agent-columns">
      <div className="mg-agent-columns-head">
        <div className="mg-tabs" role="tablist" aria-label={t("Agent 列")} onKeyDown={onTabListKeyDown}>
          {(["mcp", "skills"] as const).map(id => <button type="button" key={id} role="tab" data-active={id === tab}
            aria-selected={id === tab} tabIndex={id === tab ? 0 : -1} onClick={() => setTab(id)}>{id === "mcp" ? "MCP" : "Skills"}</button>)}
        </div>
        <button type="button" className="cx-secondary" onClick={() => setDraft({ ...draft, [tab]: defaultColumns })}>
          <RotateCcw size={14} />{t("恢复默认")}
        </button>
      </div>
      <SearchBox value={query} onChange={setQuery} placeholder={t("搜索 Agent")} />
      {!settings && <p role="alert" className="mg-warning">{t("列设置读取失败，请恢复默认或重新选择。")}</p>}
      {empty && <p role="alert" className="mg-warning">{empty === "mcp" ? "MCP" : "Skills"} · {t("至少保留一个显示的 Agent")}</p>}
      {!empty && !count && <p role="status" className="mg-warning">{t("未检测到已安装的 Agent")}</p>}
      {!agents.length ? <p role="status">{t("没有匹配的 Agent")}</p> : <>
          <div className="mg-agent-columns-summary">
            <span>{order.length ? t("自定义顺序") : t("默认：已接入优先")}</span>
            <span>{tf("已显示 {0}/{1}", [count, bindings.length])}</span>
          </div>
          <div className="mg-agent-column-list" role="tabpanel" aria-label={tab === "mcp" ? "MCP" : "Skills"}>
            <SortableRows key={tab} items={agents} getId={agent => agent}
              onReorder={next => setDraft({ ...draft, [tab]: { ...draft[tab], order: [...next, ...order.filter(id => !next.includes(id))] } })}
              renderRow={(id, { handle, rowRef, style, dragging }) => {
                const agent = byId.get(id)!;
                const checked = columnShown(agent, tab, draft[tab], connected);
                const last = checked && count === 1 && hasDefault(tab);
                const source = columnSource(agent, tab, draft[tab], connected);
                const custom = tab === "mcp" ? agent.customMcp : agent.customSkills;
                const error = tab === "mcp" ? agent.mcpError : agent.skillsError;
                return <div ref={rowRef} style={style} data-dragging={dragging} className="mg-agent-column">
                  {!search && !saving && handle}
                  <label title={last ? t("至少保留一个显示的 Agent") : undefined}>
                    <AgentGlyph agent={id} />
                    <span className="mg-agent-identity">{agent.name}
                      <small title={agent[tab]} className={error ? "mg-error" : undefined}>{error || homePath(agent[tab]) || t("尚未绑定")}</small>
                    </span>
                    <small data-source={source}>{sourceLabels[source]}</small>
                    <input type="checkbox" aria-label={agent.name} checked={checked} disabled={last || saving} onChange={event => check(agent, event.currentTarget.checked)}/>
                  </label>
                  <div className="mg-agent-bindings">
                    {(custom || !agent[tab]) && <button type="button" className="mg-icon-button" title={bindTitle} aria-label={`${bindTitle} · ${agent.name}`} disabled={saving} onClick={() => void bind(agent, false)}><FolderOpen size={15}/></button>}
                    {custom && <button type="button" className="mg-icon-button" title={t("解除绑定")} aria-label={`${t("解除绑定")} · ${agent.name}`} disabled={saving} onClick={() => void bind(agent, true)}><Unlink size={15}/></button>}
                  </div>
                </div>;
              }} />
          </div>
        </>}
      {saveError && <p role="alert" className="mg-error">{saveError}</p>}
    </div>
  </ManagementDrawer>;
}
