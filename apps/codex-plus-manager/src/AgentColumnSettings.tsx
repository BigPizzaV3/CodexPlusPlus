import { lazy, Suspense, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Columns3, TriangleAlert } from "lucide-react";
import { t } from "./i18n";
import { AGENT_COLUMN_KEY, columnShown, orderAgentColumns, readAgentColumns, type AgentPage, type ManagementAgent } from "./agent-columns";
import "./AgentColumnSettings.css";

const AgentColumnDialog = lazy(() => import("./AgentColumnDialog"));
export function useAgentColumns(page: AgentPage, available: ManagementAgent[], connected: readonly string[] = [], busy: boolean,
  onManagementAgentsChange: (agents: ManagementAgent[]) => void) {
  const [open, setOpen] = useState(false);
  const [settings, setSettings] = useState(() => {
    try { return readAgentColumns(localStorage.getItem(AGENT_COLUMN_KEY)); }
    catch (error) {
      if (!(error instanceof SyntaxError)) throw error;
      return null;
    }
  });
  const preferences = settings?.[page];
  const columns = useMemo(() => preferences
    ? orderAgentColumns(available.filter(agent => columnShown(agent, page, preferences, connected)).map(agent => agent.id), preferences, connected)
    : [], [available, preferences, connected]);
  const button = <>
    <button type="button" className="cx-secondary mg-agent-settings-button" disabled={busy || !available.length} title={t("管理 Agent")} aria-label={t("管理 Agent")} aria-haspopup="dialog" onClick={() => setOpen(true)}>
      {settings ? <Columns3 size={15} /> : <TriangleAlert size={15} />}<span>{t("管理 Agent")}</span>
    </button>
    {/* 按钮在顶栏里，弹窗挂到外壳上，遮罩才盖得住侧栏。 */}
    {open && createPortal(<Suspense fallback={<span role="status">{t("读取中…")}</span>}>
      <AgentColumnDialog page={page} available={available} connected={connected} settings={settings}
        onManagementAgentsChange={onManagementAgentsChange} onSave={setSettings} onClose={() => setOpen(false)} />
    </Suspense>, document.querySelector(".shell") ?? document.body)}
  </>;
  return { columns, button };
}

/** 同步每行独立的滚动区。列和行增删后重新测量，行名、操作菜单始终留在原位。 */
export function AgentColumnScroll() {
  const ref = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const bar = ref.current!;
    const list = bar.parentElement!;
    const rows = list.querySelectorAll<HTMLElement>(".cx-agent-toggles");
    const first = rows[0];
    if (!first) { bar.hidden = true; return; }
    let offset = bar.scrollLeft;
    const align = () => {
      offset = bar.scrollLeft;
      for (const row of rows) {
        if (row.scrollLeft !== offset) row.scrollLeft = offset;
      }
      // 样式据此在右边缘淡出，提示还能往右滚；滚到头就不淡了。
      list.dataset.agentsMore = String(first.scrollLeft + first.clientWidth < first.scrollWidth - 1);
    };
    const sync = (event: Event) => {
      const source = event.target as HTMLElement;
      if (source !== bar && !source.classList.contains("cx-agent-toggles")) return;
      if (source.scrollLeft === Math.min(offset, source.scrollWidth - source.clientWidth)) return;
      if (source !== bar) bar.scrollLeft = source.scrollLeft;
      align();
    };
    const measure = () => {
      bar.hidden = first.scrollWidth <= first.clientWidth;
      bar.style.width = `${first.clientWidth}px`;
      (bar.firstElementChild as HTMLElement).style.width = `${first.scrollWidth}px`;
      align();
    };
    const observer = new ResizeObserver(measure);
    observer.observe(first);
    list.addEventListener("scroll", sync, true);
    return () => { observer.disconnect(); list.removeEventListener("scroll", sync, true); };
  });
  return <div ref={ref} className="cx-skill-agent-scroll" tabIndex={0} aria-label={t("横向滚动 Agent 列")} hidden><div/></div>;
}
