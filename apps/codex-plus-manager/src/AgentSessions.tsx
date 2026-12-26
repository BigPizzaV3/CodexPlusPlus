/**
 * 会话：汇总本地会话并复制恢复命令。OpenCode 只读，删除交给其客户端处理。
 * 只读当前页签要看的 Agent，切到别的页签时才去读它的会话；读过的留在内存里，回来不用重读。
 * 删除前确认；Codex 会话走它自己的删除（带备份，可以撤销），Claude Code / Grok 的会话移进废纸篓，可以找回。
 * Claude Desktop 的会话由后端按 Desktop 的会话记录合并（标题、归档状态以 Desktop 为准），删除要求 Desktop 已退出。
 */
import { useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { RefreshCw, TriangleAlert, Undo2, X } from "lucide-react";
import { appConfirm } from "./app-dialog";
import { sessionUndo } from "./session-undo";
import { invalidateCodexSessions, onCodexSessionsInvalidated, sessionDeleteSucceeded, sessionListCache as memo, type AgentList, type AgentLists } from "./session-list-cache";
import { t, tf } from "./i18n";
import { agentName, SESSION_AGENTS, shortPath, type AgentSessionView, type SessionAgent } from "./gateway-model";
import { AgentIcon, type Notify } from "./gateway-ui";
import { CxBadge, CxBanner, CxCard, CxEmpty, CxFilters, CxLoading, CxSection, CxToolbar } from "./cx-layout";
import { normalizeProjectPath, sessionResumeCommand, type ManagedSession } from "./management-model";
import { SessionRow, useCopyFeedback } from "./ProjectSessionPage";
import { TopbarActions } from "./TopbarActions";
import { filterVisibleSessionAgents } from "./sidebar-agents";
import { errorText } from "./lib/utils";

type SessionPage<Row> = { status: string; message: string; sessions?: Row[]; limit?: number; hasMore?: boolean; totalCount?: number };

const SESSION_PAGE_SIZE = 100;
/** 每个项目先显示的会话数；搜索时全部显示。 */
const SESSION_GROUP_PREVIEW = 5;
const SEARCH_DEBOUNCE_MS = 300;

async function loadAgentSessions(agent: SessionAgent, query: string, previous?: AgentList): Promise<AgentList> {
  const offset = previous?.nextOffset ?? 0;
  const limit = SESSION_PAGE_SIZE;
  let page: SessionPage<AgentSessionView>;
  if (agent === "codex") {
    const result = await invoke<SessionPage<ManagedSession>>("list_local_sessions", { request: { offset, limit, query, archived: null, sourceGroupKey: null } });
    page = {
      ...result,
      sessions: result.sessions?.map(({ id, title, cwd, updatedAtMs, archived, dbPath, readOnly }) => ({
        agent, id, title, cwd, updatedAtMs: updatedAtMs ?? 0, archived, dbPath, readOnly,
      })),
    };
  } else {
    page = await invoke<SessionPage<AgentSessionView>>("list_agent_sessions", { agent, query, offset, limit });
  }
  const rows = page.sessions ?? [];
  // 部分库的详情读取失败时，本页返回的行数可能少于已扫描的条数。按后端页长继续读取。
  const nextOffset = offset + Math.max(page.limit ?? 0, rows.length);
  const byId = new Map(previous?.sessions.map((session) => [session.id, session]));
  for (const session of rows) byId.set(session.id, session);
  const sessions = [...byId.values()];
  const total = Math.max(page.totalCount ?? 0, sessions.length);
  return {
    sessions, total, query, nextOffset,
    hasMore: nextOffset > offset && (page.hasMore ?? nextOffset < total),
    // 从不完整的首页继续翻页，只能补上后续记录；从头重读成功才能清除错误。
    error: page.status === "ok" ? previous?.error : page.message || t("会话读取失败"),
  };
}

/** 传入 `agent` 时由外层页签决定显示哪个 Agent 的会话，不再显示本组件自己的筛选条。 */
export function SessionsView({ notify, agent: fixedAgent, hiddenAgents, showGrok = false, reloadCodex = invalidateCodexSessions }: {
  notify: Notify; agent?: SessionAgent | "all"; hiddenAgents?: readonly string[]; showGrok?: boolean;
  reloadCodex?: () => void | Promise<unknown>;
}) {
  const [lists, setLists] = useState<AgentLists>(memo.lists);
  const [ownAgent, setAgentState] = useState<SessionAgent | "all">(memo.agent);
  const agent = fixedAgent ?? ownAgent;
  const [query, setQuery] = useState(memo.query);
  const searchQuery = query.trim();
  const [loading, setLoading] = useState<Set<SessionAgent>>(new Set());
  const [errors, setErrors] = useState<Partial<Record<SessionAgent, string>>>({});
  const setAgent = (next: SessionAgent | "all") => {
    memo.agent = next;
    setAgentState(next);
  };
  const visibleSessionAgents = useMemo(() => filterVisibleSessionAgents(SESSION_AGENTS, hiddenAgents, showGrok), [hiddenAgents, showGrok]);
  const effectiveAgent: SessionAgent | "all" = !fixedAgent && agent !== "all" && !visibleSessionAgents.includes(agent) ? "all" : agent;
  const wanted = useMemo(() => (effectiveAgent === "all" ? visibleSessionAgents : [effectiveAgent]), [effectiveAgent, visibleSessionAgents]);
  const requests = useRef(new Map<SessionAgent, Promise<AgentList>>());
  useEffect(() => {
    const pending = requests.current;
    return () => pending.clear();
  }, []);
  const finishLoading = (item: SessionAgent) => {
    requests.current.delete(item);
    setLoading((old) => {
      const next = new Set(old);
      next.delete(item);
      return next;
    });
  };

  const load = async (agents: SessionAgent[], append = false) => {
    if (!agents.length) return;
    setLoading((old) => new Set([...old, ...agents]));
    await Promise.all(agents.map(async (item) => {
      const request = loadAgentSessions(item, searchQuery, append ? lists[item] : undefined);
      requests.current.set(item, request);
      try {
        const list = await request;
        if (requests.current.get(item) !== request) return;
        // 部分数据库失败时仍展示可读结果。切换页签、重新进入或点击重试都会重读该来源。
        memo.lists = { ...memo.lists, [item]: list.error ? undefined : list };
        setLists((old) => ({ ...old, [item]: list }));
        setErrors((old) => ({ ...old, [item]: list.error }));
      } catch (error) {
        if (requests.current.get(item) !== request) return;
        memo.lists = { ...memo.lists, [item]: undefined };
        setErrors((old) => ({ ...old, [item]: errorText(error) || t("会话读取失败") }));
      } finally {
        if (requests.current.get(item) === request) finishLoading(item);
      }
    }));
  };

  useEffect(() => {
    const invalidate = () => {
      finishLoading("codex");
      setLists((old) => ({ ...old, codex: undefined }));
      setErrors((old) => ({ ...old, codex: undefined }));
      if (wanted.includes("codex")) void load(["codex"]);
    };
    return onCodexSessionsInvalidated(invalidate);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [wanted, searchQuery]);
  useEffect(() => {
    const readMissing = () => void load(wanted.filter((item) => memo.lists[item]?.query !== searchQuery && !requests.current.has(item)));
    if (!searchQuery) {
      readMissing();
      return;
    }
    const timer = setTimeout(readMissing, SEARCH_DEBOUNCE_MS);
    return () => clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [wanted, searchQuery]);
  const search = (value: string) => {
    if (value.trim() !== searchQuery) {
      // 即使新词命中缓存，也要废弃前一次查询的在途结果。
      requests.current.clear();
      setLoading(new Set());
      setErrors({});
      setLists(memo.lists);
    }
    memo.query = value;
    setQuery(value);
  };

  // 每个来源都在分页前完成搜索（Codex 还包括供应商），这里仅合并同一查询的页面。
  const shown = useMemo(() => wanted
    .flatMap((item) => lists[item]?.query === searchQuery ? lists[item].sessions : [])
    .sort((left, right) => right.updatedAtMs - left.updatedAtMs), [wanted, lists, searchQuery]);
  const total = wanted.reduce((sum, item) => sum + (lists[item]?.query === searchQuery ? lists[item].total : 0), 0);
  const now = Date.now();
  const failed = wanted.filter((item) => errors[item]);
  const more = wanted.filter((item) => lists[item]?.query === searchQuery && lists[item].hasMore);

  const [deleting, setDeleting] = useState<string | null>(null);
  const undo = useSyncExternalStore(sessionUndo.subscribe, sessionUndo.current);
  const forget = (key: string) => {
    const item = key.split(":", 1)[0] as SessionAgent;
    const withoutDeleted = (current: AgentLists) => {
      const list = current[item];
      if (!list) return current;
      const sessions = list.sessions.filter((session) => `${session.agent}:${session.id}` !== key);
      if (sessions.length === list.sessions.length) return current;
      return { ...current, [item]: { ...list, sessions, total: list.total - 1, nextOffset: list.nextOffset - 1 } };
    };
    memo.lists = withoutDeleted(memo.lists);
    setLists(withoutDeleted);
  };
  const remove = async (session: AgentSessionView) => {
    if (session.agent === "opencode" || session.readOnly || (session.agent === "codex" && !session.dbPath?.trim())) return;
    const title = session.title || t("（没有标题）");
    const confirmed = await appConfirm(
      session.agent === "codex"
        ? tf("删除 Codex 会话「{0}」？删除前会自动备份。", [title])
        : session.surface === "desktop"
          ? tf("从 Claude Desktop 删除会话「{0}」？会话记录和对话文件会移到废纸篓。需要先退出 Claude Desktop。", [title])
          : tf("删除 {0} 会话「{1}」？会话文件会移到废纸篓，需要时可以找回。", [agentName(session.agent), title]),
      { title: t("删除会话"), confirmText: t("删除"), danger: true },
    );
    if (!confirmed) return;
    const key = `${session.agent}:${session.id}`;
    setDeleting(key);
    try {
      const result = session.agent === "codex"
        ? await invoke<{ status: string; message: string; undo_token?: string | null }>("delete_local_session", { request: { sessionId: session.id, title: session.title, dbPath: session.dbPath } })
        : await invoke<{ status: string; message: string; undo_token?: string | null }>("delete_agent_session", { agent: session.agent, id: session.id });
      // Codex 的删除结果里还有一层自己的 status（server_deleted / local_deleted），摊平后会盖掉外层的 ok。
      const done = sessionDeleteSucceeded(result.status);
      if (session.agent === "codex") {
        sessionUndo.remember(title, result.undo_token, done ? undefined : result.message || t("删除失败"));
      }
      if (done) forget(key);
      await notify(done ? t("会话已删除") : t("删除失败"), result.message, done ? "ok" : "failed");
    } catch (error) {
      await notify(t("删除失败"), String(error), "failed");
    } finally {
      setDeleting(null);
      if (session.agent === "codex") await reloadCodex();
    }
  };
  const undoDelete = async () => {
    if (!undo || !sessionUndo.begin(undo.token)) return;
    let restored = false;
    try {
      const result = await invoke<{ status: string; message: string }>("undo_delete_local_sessions", { token: undo.token });
      restored = result.status === "undone" || result.status === "ok";
      if (restored) sessionUndo.dismiss(undo.token);
      await notify(t("撤销删除"), result.message, restored ? "ok" : "failed");
    } catch (error) {
      await notify(t("撤销删除"), String(error), "failed");
    } finally {
      if (!restored) sessionUndo.retry(undo.token);
      await reloadCodex();
    }
  };
  const { copied, failed: copyFailed, copy } = useCopyFeedback();
  const copyCommand = async (session: AgentSessionView) => {
    const text = sessionResumeCommand(session.agent, session.resumeId ?? session.id, session.cwd);
    if (!(await copy(`${session.agent}:${session.id}`, text))) await notify(t("复制失败"), t("剪贴板不可用"), "failed");
  };

  const filters: Array<{ id: SessionAgent | "all"; label: string; count?: number }> = [
    { id: "all", label: t("全部"), count: visibleSessionAgents.every((item) => lists[item]?.query === searchQuery && !errors[item]) ? visibleSessionAgents.reduce((sum, item) => sum + (lists[item]?.total ?? 0), 0) : undefined },
    ...visibleSessionAgents.map((item) => ({
      id: item,
      label: agentName(item),
      count: lists[item]?.query === searchQuery && !errors[item] ? lists[item].total : undefined,
    })),
  ];
  // 按项目分节（最近用过的项目在前）；每节先露几条，其余点「再显示」。
  const [openGroups, setOpenGroups] = useState<Set<string>>(new Set());
  const groups = useMemo(() => {
    const map = new Map<string, { key: string; label: string; path: string; sessions: AgentSessionView[] }>();
    for (const session of shown) {
      const path = normalizeProjectPath(session.cwd);
      if (!map.has(path)) map.set(path, { key: path, label: path.split("/").at(-1) || t("未知目录"), path, sessions: [] });
      map.get(path)!.sessions.push(session);
    }
    return [...map.values()];
  }, [shown]);
  const preview = query.trim() ? Infinity : SESSION_GROUP_PREVIEW;
  const busy = wanted.some((item) => loading.has(item) || (lists[item]?.query !== searchQuery && !errors[item]));
  const refresh = () => void load(wanted);

  return (
    <div className="cx-page cx-sessions">
      <TopbarActions>
        <button className="cx-secondary" disabled={busy} onClick={refresh} type="button">
          <RefreshCw className={busy ? "animate-spin" : ""} />
          {t("刷新")}
        </button>
      </TopbarActions>
      <CxToolbar onQuery={search} placeholder={t("搜索标题、目录或会话 ID")} query={query} />
      {fixedAgent ? null : (
        <CxFilters
          items={filters.map((item) => ({ id: item.id, label: item.label, count: item.count, icon: item.id !== "all" ? <AgentIcon agent={item.id} className="gw-tab-icon" /> : undefined }))}
          label={t("按 Agent 查看会话")}
          onChange={setAgent}
          value={effectiveAgent}
        />
      )}
      {failed.length ? (
        <div role="alert">
          <CxBanner
            tone="warn"
            icon={<TriangleAlert />}
            title={failed.length === wanted.length && !shown.length ? t("会话读取失败") : t("部分会话读取失败")}
            detail={failed.map((item) => `${agentName(item)}: ${errors[item]}`).join("\n")}
          >
            <button className="cx-secondary" disabled={busy} onClick={() => void load(failed)} type="button">{t("重试")}</button>
          </CxBanner>
        </div>
      ) : null}
      {undo ? (
        <CxBanner tone={undo.warning ? "warn" : "ok"} icon={<Undo2 />}
          title={undo.warning ? undo.title : tf("已删除「{0}」", [undo.title])}
          detail={undo.warning || t("删除前已备份，可以撤销。")}>
          <button className="cx-secondary" disabled={undo.restoring} onClick={() => void undoDelete()} type="button">{t("撤销")}</button>
          <button aria-label={t("关闭")} className="mg-icon-button" disabled={undo.restoring} onClick={() => sessionUndo.dismiss(undo.token)} title={t("关闭")} type="button">
            <X size={14} aria-hidden="true" />
          </button>
        </CxBanner>
      ) : null}
      {groups.map((group) => {
        const expanded = openGroups.has(group.key);
        const visible = expanded ? group.sessions : group.sessions.slice(0, preview);
        const hidden = group.sessions.length - visible.length;
        return (
          <CxSection aside={group.path ? <span className="cx-session-path" title={group.path}>{shortPath(group.path)}</span> : null} count={group.sessions.length} key={group.key} title={group.label}>
            <CxCard>
              {visible.map((session) => {
                const key = `${session.agent}:${session.id}`;
                const title = session.title || t("（没有标题）");
                const readOnly = session.readOnly || session.agent === "opencode";
                return (
                  <SessionRow
                    key={key}
                    icon={<AgentIcon agent={session.agent} className="gw-session-agent" />}
                    title={title}
                    badges={session.surface === "desktop" || session.archived || readOnly ? (
                      <>
                        {session.surface === "desktop" ? <CxBadge title={t("Claude Desktop 里的会话")}>Desktop</CxBadge> : null}
                        {session.archived ? <CxBadge>{t("已归档")}</CxBadge> : null}
                        {readOnly ? <CxBadge title={session.dbPath ?? session.path}>{t("只读")}</CxBadge> : null}
                      </>
                    ) : undefined}
                    tooltip={`${agentName(session.agent)} · ${session.cwd || t("（没有目录）")}`}
                    updatedAtMs={session.updatedAtMs}
                    now={now}
                    copied={copied === key}
                    copyFailed={copyFailed === key}
                    onCopy={() => void copyCommand(session)}
                    deleting={deleting === key}
                    deleteDisabled={deleting !== null || (session.agent === "codex" && (session.readOnly || !session.dbPath?.trim()))}
                    onDelete={session.agent === "opencode" ? undefined : () => void remove(session)}
                  />
                );
              })}
              {hidden > 0 ? (
                <button className="cx-session-more" onClick={() => setOpenGroups((old) => new Set(old).add(group.key))} type="button">
                  {tf("再显示 {0} 个", [hidden])}
                </button>
              ) : null}
            </CxCard>
          </CxSection>
        );
      })}
      {more.length ? (
        <button className="cx-session-more" disabled={busy} onClick={() => void load(more, true)} type="button">
          {tf("加载更多 · 已显示 {0} / {1}", [shown.length, total])}
        </button>
      ) : null}
      {!shown.length && !failed.length ? (
        <CxCard>
          {busy ? (
            <CxLoading label={t("正在读取会话…")} />
          ) : query.trim() ? (
            <CxEmpty title={t("没有匹配的会话")}><button className="cx-secondary" onClick={() => search("")} type="button">{t("清除搜索")}</button></CxEmpty>
          ) : (
            <CxEmpty title={t("还没有会话")} detail={t("在 Agent 里开始对话后，会话会出现在这里。")} />
          )}
        </CxCard>
      ) : null}
    </div>
  );
}
