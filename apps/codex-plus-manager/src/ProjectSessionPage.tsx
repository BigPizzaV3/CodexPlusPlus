import { useEffect, useRef, useState, type ReactNode } from "react";
import { Archive, ArchiveRestore, ArrowLeft, ArrowRight, Check, ChevronDown, ChevronsDownUp, ChevronsUpDown, Copy, FolderInput, FolderSymlink, ListFilter, Loader2, RefreshCw, SlidersHorizontal, Trash2, X } from "lucide-react";
import { t, tf } from "./i18n";
import { homePath } from "./lib/utils";
import { matchesManagementQuery, sameLocalSessionFilter, sessionArchiveFilter, sessionGroups, sessionResumeCommand, sessionSourceGroups, type ListSourceGroupSessionsRequest, type LocalSessionFilter, type ManagedSession, type SessionArchiveView, type SessionProjectCount, type SessionSourceGroupSummary, type SessionSourceRule } from "./management-model";
import type { LocalSessionsResult, SaveSessionRetentionPolicyResult, SaveSessionSourceRulesResult, SessionRetentionPolicy, SessionRetentionPolicyInput } from "./app-types";
import { isSuccessStatus } from "./app-shared";
import { AppSelect } from "./AppSelect";
import { relativeTime } from "./gateway-model";
import { ManagementDrawer, PageButton as Button } from "./ManagementPages";
import { SessionRelocateDrawer, type SessionRelocationRequest } from "./SessionRelocateDrawer";
import { SessionSourceManagement, type SessionSourceTarget } from "./SessionSourceManagement";
import { SessionSourceGroupMenu, sessionSourceCaptions, sessionSourceCopyText, sessionSourceLabel } from "./SessionSourceGroups";
import { CxBadge, CxBanner, CxCard, CxEmpty, CxLoading, CxRow, CxToolbar } from "./cx-layout";
import { TopbarActions } from "./TopbarActions";
import "./ManagementPages.css";

/**
 * 会话的 `model_provider`（Codex 配置里的供应商键）换成看得懂的名字：
 * `openai` 是官方会话身份（经本地服务时也是它），`custom` 是直连的自定义供应商，其余照原样显示。
 * 原始键放在悬停提示里。
 */
export function sessionProviderLabel(provider: string): string {
  switch (provider.trim()) {
    case "":
    case "openai": return t("OpenAI 会话");
    case "custom": return t("自定义供应商");
    case "codexplus":
    case "codex_plus_gateway": return t("Codex++ 本地服务");
    default: return provider;
  }
}

type SessionPageData = {
  sessions: ManagedSession[]; totalCount: number; hasMore: boolean; offset: number; limit: number;
  projects?: SessionProjectCount[]; query?: string; archived?: boolean | null; status?: string; message?: string;
  sourceGroups?: SessionSourceGroupSummary[]; sourceGroupKey?: string | null; sourceRulesRevision?: string;
};
/** 停止输入多久后才去后端搜索。 */
const SEARCH_DEBOUNCE_MS = 300;
const SOURCE_PAGE_SIZE = 8;
const SOURCE_PAGE_CONCURRENCY = 4;
type SourcePage = { rows: ManagedSession[]; nextOffset: number; hasMore: boolean; loading?: boolean; error?: string };
type SourceBrowse = { filter: LocalSessionFilter; list: SessionPageData | null; pages: Map<string, SourcePage> };

/** 复制后按钮短暂变成对勾；复制失败时记下是哪一个，由调用方显示提示。 */
export function useCopyFeedback() {
  const [copied, setCopied] = useState<string | null>(null);
  const [failed, setFailed] = useState<string | null>(null);
  const copy = async (key: string, text: string) => {
    try {
      if (!navigator.clipboard) throw new Error(t("剪贴板不可用"));
      await navigator.clipboard.writeText(text);
      setFailed(null);
      setCopied(key);
      setTimeout(() => setCopied((current) => (current === key ? null : current)), 1500);
      return true;
    } catch {
      setCopied(null);
      setFailed(key);
      setTimeout(() => setFailed((current) => (current === key ? null : current)), 2500);
      return false;
    }
  };
  return { copied, failed, copy };
}

/** 各 Agent 会话列表共用的一行：标题、相对时间（悬停看完整时间）、复制恢复命令、删除。 */
export function SessionRow({ title, updatedAtMs, now, icon, badges, detail, tooltip, selected, onOpen, copied, copyFailed, onCopy, onDelete, deleting, deleteDisabled }: {
  title: string; updatedAtMs: number | null; now: number; icon?: ReactNode; badges?: ReactNode; detail?: ReactNode; tooltip?: string;
  selected?: boolean; onOpen?: () => void; copied: boolean; copyFailed?: boolean; onCopy: () => void; onDelete?: () => void; deleting?: boolean; deleteDisabled?: boolean;
}) {
  const when = updatedAtMs ? relativeTime(updatedAtMs, now) : null;
  return <CxRow className="cx-session-row" icon={icon} title={title} badges={badges} detail={detail} tooltip={tooltip} selected={selected} onClick={onOpen}>
    <time className="cx-session-time" title={updatedAtMs ? new Date(updatedAtMs).toLocaleString() : undefined}>{when ? (when.args.length ? tf(when.text, when.args) : t(when.text)) : t("未知时间")}</time>
    <button type="button" className="mg-icon-button" onClick={onCopy} aria-label={tf("复制恢复命令：{0}", [title])} title={copyFailed ? t("复制失败") : t("复制恢复命令")}>{copied ? <Check size={15} aria-hidden="true" /> : <Copy size={15} aria-hidden="true" />}</button>
    {onDelete ? <button type="button" className="mg-icon-button cx-session-delete" disabled={deleteDisabled} onClick={onDelete} aria-label={tf("删除会话：{0}", [title])} title={t("删除会话")}>{deleting ? <Loader2 className="animate-spin" size={15} aria-hidden="true" /> : <Trash2 size={15} aria-hidden="true" />}</button> : null}
  </CxRow>;
}

export function ProjectSessionPage({
  sessions,
  readError,
  initialFilter,
  onRefresh,
  onFilterChange,
  onDelete,
  onDeleteMany,
  onArchiveMany,
  onListProjectSessions,
  onListSourceGroupSessions,
  onListSourcePage,
  sourceRules,
  retentionPolicies,
  settingsRevision,
  onSaveSourceRules,
  onSaveRetentionPolicy,
  onPickFolder,
  onRelocated,
  repairPanel,
}: {
  sessions: SessionPageData | null;
  readError?: string;
  initialFilter?: LocalSessionFilter;
  // 不传 filter 时沿用上次的搜索词和归档筛选。
  onRefresh: (offset?: number, filter?: LocalSessionFilter) => Promise<unknown>;
  onFilterChange: (filter: LocalSessionFilter) => void;
  onDelete: (session: ManagedSession) => Promise<boolean | void>;
  // 返回 false 表示用户取消或没有执行，此时保留当前选择。
  onDeleteMany: (sessions: ManagedSession[]) => Promise<boolean | string[] | void>;
  onArchiveMany: (sessions: ManagedSession[], archived?: boolean) => Promise<boolean | string[] | void>;
  onListProjectSessions: (cwd: string) => Promise<ManagedSession[]>;
  onListSourceGroupSessions: (request: ListSourceGroupSessionsRequest) => Promise<LocalSessionsResult | null>;
  onListSourcePage: (offset: number, limit: number, filter: LocalSessionFilter) => Promise<LocalSessionsResult>;
  sourceRules: SessionSourceRule[];
  retentionPolicies: SessionRetentionPolicy[];
  settingsRevision?: string;
  onSaveSourceRules: (rules: SessionSourceRule[], expectedRevision: string) => Promise<SaveSessionSourceRulesResult | null>;
  onSaveRetentionPolicy: (policy: SessionRetentionPolicyInput, expectedRevision: string) => Promise<SaveSessionRetentionPolicyResult>;
  // 让用户选一个文件夹，取消时返回 null。
  onPickFolder: (title: string) => Promise<string | null>;
  // 会话目录改完（或没改成）之后：提示结果并刷新列表。
  onRelocated: (message: string, ok: boolean) => Promise<void>;
  repairPanel?: ReactNode;
}) {
  // 搜索词和归档筛选在后端全部会话里生效；离开页面再回来沿用上次的条件。
  const [query, setQuery] = useState(() => initialFilter?.query ?? sessions?.query ?? "");
  const [archiveView, setArchiveView] = useState<SessionArchiveView>(() => {
    const archived = initialFilter ? initialFilter.archived : sessions?.archived;
    return archived === true ? "archived" : archived === null ? "all" : "active";
  });
  const [sourceGroupKey, setSourceGroupKey] = useState(() => (initialFilter ? initialFilter.sourceGroupKey : sessions?.sourceGroupKey) ?? "");
  const [mode, setMode] = useState<"project" | "time" | "source">("project");
  const [expanded, setExpanded] = useState<Map<string, boolean>>(new Map());
  const [sourceExpanded, setSourceExpanded] = useState<Map<string, boolean>>(new Map());
  const [focusedExpanded, setFocusedExpanded] = useState<Map<string, boolean>>(new Map());
  const [selection, setSelection] = useState(false);
  const [selected, setSelected] = useState<Map<string, ManagedSession>>(new Map());
  const [detail, setDetail] = useState<ManagedSession | null>(null);
  const [projectLoading, setProjectLoading] = useState<string | null>(null);
  const [sourceLoading, setSourceLoading] = useState<string | null>(null);
  const [sourceNotice, setSourceNotice] = useState<{ empty: boolean; detail?: string } | null>(null);
  const [sourceManager, setSourceManager] = useState<SessionSourceTarget | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const [refreshFailed, setRefreshFailed] = useState(false);
  const searchTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const groupRequest = useRef(0);
  const refreshRequest = useRef(0);
  const pageRoot = useRef<HTMLDivElement>(null);
  const requestedPage = useRef<number | null>(null);
  const browseScope = useRef<SourceBrowse | null>(null);
  const mounted = useRef(true);
  const [, redrawSourcePages] = useState(0);
  const filterFor = (nextQuery: string, view: SessionArchiveView, key: string): LocalSessionFilter => ({
    query: nextQuery.trim(), archived: sessionArchiveFilter(view), ...(key ? { sourceGroupKey: key } : {}),
  });
  const sourceScope = useRef({ filter: filterFor(query, archiveView, sourceGroupKey), revision: sessions?.sourceRulesRevision, revisionEpoch: 0 });
  sourceScope.current = {
    filter: filterFor(query, archiveView, sourceGroupKey),
    revision: sessions?.sourceRulesRevision,
    revisionEpoch: sourceScope.current.revisionEpoch + Number(sourceScope.current.revision !== sessions?.sourceRulesRevision),
  };
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      clearTimeout(searchTimer.current);
      groupRequest.current += 1;
      refreshRequest.current += 1;
    };
  }, []);
  const cancelGroupSelection = () => {
    groupRequest.current += 1;
    setSourceLoading(null);
    setSourceNotice(null);
  };
  const clearSelection = () => {
    cancelGroupSelection();
    setSelected(new Map());
  };
  const refreshList = async (offset?: number, filter?: LocalSessionFilter) => {
    clearTimeout(searchTimer.current);
    const sequence = ++refreshRequest.current;
    setRefreshing(true);
    setRefreshFailed(false);
    try {
      const result = await onRefresh(offset, filter);
      if (sequence === refreshRequest.current && result === null) setRefreshFailed(true);
    } catch {
      if (sequence === refreshRequest.current) setRefreshFailed(true);
    } finally {
      if (sequence === refreshRequest.current) setRefreshing(false);
    }
  };
  const turnPage = (offset: number) => {
    requestedPage.current = offset;
    void refreshList(offset);
  };
  useEffect(() => {
    if (!sessions || requestedPage.current === null || refreshing) return;
    const target = requestedPage.current;
    requestedPage.current = null;
    if (refreshFailed || target !== sessions.offset) return;
    const screen = pageRoot.current?.closest(".screen");
    if (screen) screen.scrollTop = 0;
    pageRoot.current?.querySelector<HTMLElement>(".cx-session-group-toggle")?.focus({ preventScroll: true });
  }, [sessions, refreshing, refreshFailed]);
  const all = sessions?.sessions || [];
  const sourceGroups = sessions?.sourceGroups ?? [];
  const sourceCaptions = sessionSourceCaptions(sourceGroups);
  const queryPending = sessions?.query !== undefined && sessions.query !== query.trim();
  const sourceFilterPending = (sessions?.sourceGroupKey ?? "") !== sourceGroupKey ||
    (sessions?.archived !== undefined && sessions.archived !== sessionArchiveFilter(archiveView)) ||
    (mode === "source" && queryPending);
  // 后端结果到来之前，先在当前页里按新输入的词筛一遍，输入时列表立即跟着变。
  const visible = sourceFilterPending ? [] : all.filter((session) => matchesManagementQuery([session.title, session.cwd, session.id, session.modelProvider], query));
  const now = Date.now();
  const sourceFilter = sourceScope.current.filter;
  if (!browseScope.current || browseScope.current.list !== sessions || !sameLocalSessionFilter(browseScope.current.filter, sourceFilter)) {
    browseScope.current = { filter: sourceFilter, list: sessions, pages: new Map() };
  }
  const browse = browseScope.current;
  const groups = mode === "source" ? sessionSourceGroups([], sourceFilterPending ? [] : sourceGroups.filter((summary) => !sourceGroupKey || summary.key === sourceGroupKey))
    : sessionGroups(visible, mode, now, sessions?.projects);
  const sourceTargeted = Boolean(query.trim() || sourceGroupKey);
  const isOpen = (key: string) => mode === "source"
    ? (sourceTargeted ? focusedExpanded : sourceExpanded).get(key) ?? sourceTargeted
    : expanded.get(key) ?? true;
  const loadSourcePage = async (key: string) => {
    if (!sessions?.sourceRulesRevision || sourceFilterPending) return;
    const previous = browse.pages.get(key) ?? { rows: [], nextOffset: 0, hasMore: true };
    if (previous.loading || !previous.hasMore) return;
    const update = (page: SourcePage) => {
      browse.pages.set(key, page);
      redrawSourcePages((old) => old + 1);
    };
    const filter = { ...browse.filter, sourceGroupKey: key };
    const current = () => mounted.current && browseScope.current === browse && sameLocalSessionFilter(sourceScope.current.filter, browse.filter);
    update({ ...previous, loading: true, error: undefined });
    try {
      const result = await onListSourcePage(previous.nextOffset, SOURCE_PAGE_SIZE, filter);
      if (!current()) return;
      if (result.status === "ok" && result.sourceRulesRevision !== sessions.sourceRulesRevision) {
        update({ ...previous, error: t("会话来源规则已更新，请刷新会话列表。") });
      } else if (result.status !== "ok" || !sameLocalSessionFilter(result, filter) || result.offset !== previous.nextOffset ||
        !result.limit || (result.hasMore && !result.sessions.length)) {
        update({ ...previous, error: result.status === "ok" ? t("读取来源组失败") : t(result.message) });
      } else {
        const rows = new Map(previous.rows.map((row) => [row.id, row]));
        result.sessions.forEach((row) => rows.set(row.id, row));
        update({ rows: [...rows.values()], nextOffset: result.offset + result.limit, hasMore: result.hasMore });
      }
    } catch {
      if (current()) update({ ...previous, error: t("读取来源组失败") });
    }
  };
  // 全部展开时限制同时运行的请求；后续页只在用户点击时读取。
  useEffect(() => {
    if (mode !== "source" || sourceFilterPending || !sessions?.sourceRulesRevision) return;
    let available = SOURCE_PAGE_CONCURRENCY - [...browse.pages.values()].filter((page) => page.loading).length;
    for (const group of groups) {
      if (available <= 0) break;
      if (isOpen(group.key) && !browse.pages.has(group.key)) {
        available -= 1;
        void loadSourcePage(group.key);
      }
    }
  });
  const loaded = mode === "source" ? groups.flatMap((group) => isOpen(group.key) ? browse.pages.get(group.key)?.rows ?? [] : []) : visible;
  const selectedRows = [...selected.values()];
  const setFilter = (filter: LocalSessionFilter) => {
    cancelGroupSelection();
    requestedPage.current = null;
    refreshRequest.current += 1;
    setRefreshFailed(false);
    setRefreshing(false);
    sourceScope.current = { ...sourceScope.current, filter };
    onFilterChange(filter);
    clearTimeout(searchTimer.current);
  };
  const search = (value: string) => {
    const filter = filterFor(value, archiveView, sourceGroupKey);
    if (filter.query !== sourceScope.current.filter.query) setFocusedExpanded(new Map());
    setFilter(filter);
    setQuery(value);
    setExpanded(new Map());
    searchTimer.current = setTimeout(() => void refreshList(0, filter), SEARCH_DEBOUNCE_MS);
  };
  const showArchive = (view: SessionArchiveView) => {
    if (view === archiveView) return;
    const filter = filterFor(query, view, sourceGroupKey);
    setFilter(filter);
    setArchiveView(view);
    setSelected(new Map());
    void refreshList(0, filter);
  };
  const showSource = (key: string, nextQuery = query) => {
    const filter = filterFor(nextQuery, archiveView, key);
    setFilter(filter);
    setQuery(nextQuery);
    setSourceGroupKey(key);
    setSelected(new Map());
    setExpanded(new Map());
    setFocusedExpanded(new Map());
    void refreshList(0, filter);
  };
  const toggle = (session: ManagedSession) => setSelected((old) => {
    if (session.readOnly) return old;
    const next = new Map(old);
    if (next.has(session.id)) next.delete(session.id); else next.set(session.id, session);
    return next;
  });
  const addSelected = (rows: ManagedSession[]) => setSelected((old) => {
    const next = new Map(old);
    for (const session of rows) {
      if (!session.readOnly) next.set(session.id, session);
    }
    return next;
  });
  const selectCurrentPage = () => addSelected(loaded);
  const selectSource = async (key: string, cwd: string | null = null) => {
    const { filter, revision, revisionEpoch } = sourceScope.current;
    if (!revision || sourceFilterPending || sourceLoading || projectLoading) return;
    const sequence = ++groupRequest.current;
    const current = () => sequence === groupRequest.current && sourceScope.current.revisionEpoch === revisionEpoch && sameLocalSessionFilter(sourceScope.current.filter, filter);
    setSourceLoading(key);
    setSourceNotice(null);
    try {
      const result = await onListSourceGroupSessions({ sourceGroupKey: key, query: filter.query, cwd, archived: filter.archived, expectedSourceRulesRevision: revision });
      if (!current()) return;
      if (!result || result.status !== "ok") {
        setSourceNotice({ empty: false, detail: result?.message });
      } else if (result.sourceRulesRevision === revision) {
        if (!result.sessions.length) {
          setSourceNotice({ empty: true });
        } else {
          addSelected(result.sessions);
        }
      }
    } catch {
      if (current()) setSourceNotice({ empty: false });
    } finally {
      if (sequence === groupRequest.current) setSourceLoading(null);
    }
  };
  const changeMode = (next: typeof mode) => {
    cancelGroupSelection();
    setMode(next);
  };
  const selectProject = async (cwd: string) => {
    if (!cwd || projectLoading) return;
    if (sourceGroupKey) return selectSource(sourceGroupKey, cwd);
    const sequence = groupRequest.current;
    setProjectLoading(cwd);
    try {
      const projectSessions = await onListProjectSessions(cwd);
      if (sequence !== groupRequest.current) return;
      // 整项目选择也遵守当前的归档筛选，免得把看不见的会话一起删掉。
      const archived = sessionArchiveFilter(archiveView);
      addSelected(projectSessions.filter((session) => archived === null || session.archived === archived));
    } finally {
      setProjectLoading(null);
    }
  };
  const deselectCompleted = (result: boolean | string[] | void) => {
    if (!result) return;
    cancelGroupSelection();
    const completed = new Set(result === true ? selectedRows.map((row) => row.id) : result);
    setSelected((current) => new Map([...current].filter(([id]) => !completed.has(id))));
  };
  const deleteSelected = async () => {
    if (!selectedRows.length) return;
    deselectCompleted(await onDeleteMany(selectedRows));
  };
  const archiveSelected = async (archived: boolean) => {
    if (!selectedRows.length) return;
    deselectCompleted(await onArchiveMany(selectedRows, archived));
  };
  // 会话目录重定位（#1085）：先选文件夹，再在抽屉里预览、确认。
  const [relocation, setRelocation] = useState<SessionRelocationRequest | null>(null);
  const moveSelected = async () => {
    if (!selectedRows.length) return;
    const to = await onPickFolder(t("选择要把会话移到的文件夹"));
    if (to) setRelocation({ kind: "move", threadIds: selectedRows.map((session) => session.id), to });
  };
  const relocateProject = async (from: string) => {
    const to = await onPickFolder(t("选择这个项目现在所在的文件夹"));
    if (to) setRelocation({ kind: "remap", from, to });
  };
  const relocated = async (message: string, ok: boolean) => {
    // 会话可能已移动完，旧目录也会从项目列表消失。部分失败时仍保留原映射以便补做项目根。
    if (ok) {
      setRelocation(null);
      setSelected(new Map());
    }
    await onRelocated(message, ok);
  };
  // 选择可以跨分页（整项目选择），不能按当前页修剪；单删成功的会话要移出选择，
  // 否则随后的批量操作会把已删除的会话再提交一次并报失败。删掉的正是详情里的会话时关掉详情。
  const deleteOne = async (session: ManagedSession) => {
    if (session.readOnly) return;
    if ((await onDelete(session)) === true) {
      setDetail((current) => (current?.id === session.id ? null : current));
      setSelected((old) => {
        if (!old.has(session.id)) return old;
        const next = new Map(old);
        next.delete(session.id);
        return next;
      });
    }
  };
  const { copied, failed: copyFailed, copy } = useCopyFeedback();
  const copySource = (group: SessionSourceGroupSummary) => void copy(`group:${group.key}`, sessionSourceCopyText(group));
  const openSourceManager = (target: SessionSourceTarget) => {
    cancelGroupSelection();
    setSourceManager(target);
  };
  const updateGroupOpen = (key: string, open: boolean) => {
    const setGroup = mode === "source" ? sourceTargeted ? setFocusedExpanded : setSourceExpanded : setExpanded;
    setGroup((old) => new Map(old).set(key, open));
  };
  const setAllSourcesOpen = (open: boolean) => {
    (sourceTargeted ? setFocusedExpanded : setSourceExpanded)((old) => {
      const next = new Map(old);
      groups.forEach((group) => next.set(group.key, open));
      return next;
    });
  };
  // 复制恢复命令（和其他 Agent 的会话列表一致），按钮短暂变成对勾作为反馈。
  const copyResume = (session: ManagedSession) => {
    void copy(session.id, sessionResumeCommand("codex", session.id, session.cwd));
  };
  const pageSize = sessions?.limit || 50;
  const page = sessions ? Math.floor(sessions.offset / pageSize) + 1 : 0;
  const hasOtherPages = Boolean(sessions?.offset || sessions?.hasMore);
  const searching = Boolean(query.trim());
  // 后端整体读取失败时会返回默认的空筛选。此时查询词不同也不能继续等待。
  const listFailed = Boolean(readError || sessions?.status && !isSuccessStatus(sessions.status));
  const errorDetail = readError || (listFailed && sessions?.message ? t(sessions.message) : undefined);
  const waiting = !refreshFailed && !readError && (!sessions || (sourceFilterPending || queryPending) && (refreshing || !listFailed));
  const empty = waiting
    ? <CxLoading label={t("正在读取会话…")} />
    : !sessions || sourceFilterPending || queryPending || listFailed
      ? <CxEmpty title={t("读取会话失败")} detail={errorDetail}><Button className="cx-secondary" onClick={() => void refreshList()}>{t("刷新")}</Button></CxEmpty>
    : sourceGroupKey
      ? <CxEmpty title={t("此来源组没有匹配的会话")}><Button className="cx-secondary" onClick={() => showSource("")}>{t("清除来源筛选")}</Button>{searching ? <Button className="cx-secondary" onClick={() => showSource(sourceGroupKey, "")}>{t("清除搜索")}</Button> : null}</CxEmpty>
    : searching
      ? <CxEmpty title={t("没有匹配的会话")} detail={t("已在全部会话里搜索标题、目录和会话 ID。")}><Button className="cx-secondary" onClick={() => search("")}>{t("清除搜索")}</Button></CxEmpty>
      : archiveView === "archived"
        ? <CxEmpty title={t("没有已归档的会话")}><Button className="cx-secondary" onClick={() => showArchive("active")}>{t("查看未归档")}</Button></CxEmpty>
        : <CxEmpty title={t("还没有会话")} detail={t("在 Codex 里开始对话后，会话会出现在这里。")}><Button className="cx-secondary" onClick={() => void refreshList()}>{t("刷新")}</Button></CxEmpty>;
  const hasResults = mode === "source" ? groups.length > 0 : visible.length > 0;
  const selectedSource = sourceGroups.find((summary) => summary.key === sourceGroupKey);
  return <div className="mg-page cx-page mg-session-page" ref={pageRoot}>
    <TopbarActions>
      <Button className="cx-secondary" onClick={() => openSourceManager({ tab: "rules" })}><SlidersHorizontal size={14} aria-hidden="true" />{t("来源管理")}</Button>
      <Button className="cx-secondary" disabled={refreshing} onClick={() => void refreshList()} title={t("刷新列表")} aria-label={t("刷新列表")}><RefreshCw size={14} aria-hidden="true" className={refreshing ? "animate-spin" : undefined} />{t("刷新")}</Button>
    </TopbarActions>
    <CxToolbar query={query} onQuery={search} placeholder={t("搜索标题、目录或会话 ID")} searchActions={
      <AppSelect className={`mg-session-source-filter${sourceGroupKey ? " is-filtered" : ""}`} size="sm" ariaLabel={t("按来源筛选")}
        title={t("按来源筛选")} value={sourceGroupKey} triggerIcon={<ListFilter size={16} aria-hidden="true" />} menuWidth={245}
        options={[{ value: "", label: t("全部来源") }, ...sourceGroups.map((summary) => ({
          value: summary.key, label: tf("{0} · {1}", [sessionSourceLabel(summary), summary.count]), hint: sourceCaptions.get(summary.key),
        }))]} onChange={(key) => { if (key !== sourceGroupKey) showSource(key); }} />
    }>
      <div className="cx-session-mode" role="group" aria-label={t("归档状态")}>
        {([["active", t("未归档")], ["archived", t("已归档")], ["all", t("全部")]] as Array<[SessionArchiveView, string]>).map(([view, label]) =>
          <button type="button" key={view} data-active={archiveView === view} aria-pressed={archiveView === view} onClick={() => showArchive(view)}>{label}</button>)}
      </div>
      <div className="cx-session-mode" role="group" aria-label={t("会话视图")}>
        <button type="button" data-active={mode === "project"} aria-pressed={mode === "project"} onClick={() => changeMode("project")}>{t("按项目")}</button>
        <button type="button" data-active={mode === "time"} aria-pressed={mode === "time"} onClick={() => changeMode("time")}>{t("按时间")}</button>
        <button type="button" data-active={mode === "source"} aria-pressed={mode === "source"} onClick={() => changeMode("source")}>{t("按来源")}</button>
      </div>
      <Button className={selection ? "cx-primary" : "cx-secondary"} aria-pressed={selection} onClick={() => { setSelection((old) => !old); clearSelection(); }}>{selection ? t("完成") : t("选择多个…")}</Button>
    </CxToolbar>
    {selection ? <div className="cx-session-selection">
      <span className="mg-session-selected-count" role="status" aria-live="polite">{tf("已选择 {0}", [selectedRows.length])}</span>
      <Button className="cx-secondary" disabled={mode === "source" && !loaded.length} onClick={selectCurrentPage}>{t(mode === "source" ? "全选已加载会话" : "全选当前列表")}</Button>
      <Button className="cx-secondary" disabled={!selectedRows.length && !sourceLoading} onClick={clearSelection}>{t("取消全部选择")}</Button>
      <span className="cx-session-selection-spacer" />
      <Button className="cx-secondary" disabled={!selectedRows.length} onClick={() => void moveSelected()} title={t("把选中会话的工作目录改到另一个文件夹；会先列出受影响的会话，确认后才执行。")}><FolderInput size={14} aria-hidden="true" />{t("移动已选…")}</Button>
      {archiveView !== "archived" ? <Button className="cx-secondary" disabled={!selectedRows.length} onClick={() => void archiveSelected(true)}><Archive size={14} aria-hidden="true" />{t("归档已选")}</Button> : null}
      {archiveView !== "active" ? <Button className="cx-secondary" disabled={!selectedRows.length} onClick={() => void archiveSelected(false)}><ArchiveRestore size={14} aria-hidden="true" />{t("取消归档已选")}</Button> : null}
      <Button className="cx-secondary" danger disabled={!selectedRows.length} onClick={() => void deleteSelected()} title={t("删除会创建本地备份；如果 Codex App 正在使用该会话，建议先关闭对应会话窗口再操作。")}><Trash2 size={14} aria-hidden="true" />{tf("删除已选 ({0})", [selectedRows.length])}</Button>
    </div> : null}
    {sourceGroupKey || mode === "source" && hasResults ? <div className="cx-session-source-summary">
      {mode === "source" && hasResults ? <span className="mg-muted">{tf("{0} 个来源组 · {1} 个会话", [groups.length, groups.reduce((total, group) => total + (group.total ?? 0), 0)])}</span> : null}
      {sourceGroupKey ? <Button className="cx-secondary cx-session-source-chip" aria-label={t("清除来源筛选")} onClick={() => showSource("")}>
        <span>{selectedSource ? `${sessionSourceLabel(selectedSource)} · ${sourceCaptions.get(selectedSource.key)}` : t("已筛选来源")}</span><X size={13} aria-hidden="true" />
      </Button> : null}
      {mode === "source" && hasResults ? <div className="cx-session-source-fold">
        {groups.some((group) => !isOpen(group.key)) ? <Button onClick={() => setAllSourcesOpen(true)}><ChevronsUpDown size={14} aria-hidden="true" />{t("全部展开")}</Button> : null}
        {groups.some((group) => isOpen(group.key)) ? <Button onClick={() => setAllSourcesOpen(false)}><ChevronsDownUp size={14} aria-hidden="true" />{t("全部折叠")}</Button> : null}
      </div> : null}
    </div> : null}
    {copied?.startsWith("group:") || copyFailed?.startsWith("group:") ? <div role={copyFailed ? "alert" : "status"}>
      <CxBanner tone={copyFailed ? "warn" : "info"} title={t(copyFailed ? "复制失败" : "已复制")} />
    </div> : null}
    {sourceNotice ? <CxBanner tone={sourceNotice.empty ? "info" : "warn"} title={sourceNotice.empty ? t("此来源组没有匹配的会话") : t("未能完整读取来源组，保留原有选择")} detail={sourceNotice.detail} /> : null}
    {hasResults && errorDetail ? <CxBanner tone="warn" title={t(readError ? "读取会话失败" : "部分会话读取失败")} detail={errorDetail} /> : null}
    {!hasResults ? <CxCard>{empty}</CxCard> : groups.map((group, index) => {
      const open = isOpen(group.key);
      const groupId = `session-group-${mode}-${index}`;
      const summary = group.summary;
      const label = summary ? sessionSourceLabel(summary) : group.translatable ? t(group.label) : group.label;
      const caption = summary ? sourceCaptions.get(summary.key) ?? "" : "";
      const sourcePage = summary ? browse.pages.get(summary.key) : undefined;
      const groupRows = summary ? sourcePage?.rows ?? [] : group.sessions;
      // 分页只截当前页；整个项目在筛选结果里有更多会话时写成「本页 / 共」。
      const partial = group.total !== undefined && group.total > group.sessions.length;
      return <section className="cx-section cx-session-group" key={group.key}>
        <header className="cx-session-group-head" data-mode={mode}>
          <button type="button" className="cx-session-group-toggle" aria-expanded={open} aria-controls={groupId} onClick={() => updateGroupOpen(group.key, !open)}>
            <ChevronDown size={14} aria-hidden="true" className={open ? "" : "mg-chevron-collapsed"} />
            <strong title={label}>{label}</strong>
            {summary ? <><small className="cx-session-source-kind">{caption}</small><span className="cx-section-count">{summary.count}</span></>
              : <span className="cx-section-count" title={partial ? tf("本页 {0} 个，这个项目共 {1} 个", [group.sessions.length, group.total!]) : undefined}>{partial ? `${group.sessions.length} / ${group.total}` : group.sessions.length}</span>}
            {group.path ? <small title={group.path}>{homePath(group.path)}</small> : null}
          </button>
          {mode === "project" && group.path ? <button type="button" className="mg-icon-button cx-session-relocate" onClick={() => void relocateProject(group.path)} aria-label={tf("重新定位目录：{0}", [group.path])} title={t("重新定位目录：项目文件夹挪了位置时，把这个目录下的全部会话改到新的文件夹")}><FolderSymlink size={15} aria-hidden="true" /></button> : null}
          {selection && mode === "project" && group.path ? <Button className="cx-secondary" disabled={projectLoading !== null || sourceLoading !== null || Boolean(sourceGroupKey && !sessions?.sourceRulesRevision)} onClick={() => void selectProject(group.path)}>{projectLoading === group.path ? t("读取中…") : t("全选项目")}</Button> : null}
          {selection && summary ? <Button className="cx-secondary" disabled={sourceLoading !== null || projectLoading !== null || !sessions?.sourceRulesRevision}
            title={tf("选择整组 {0} 个匹配会话，包含尚未加载的会话。", [summary.count])} onClick={() => void selectSource(summary.key)}>{sourceLoading === summary.key ? t("读取中…") : t("全选此来源组")}</Button> : null}
          {!selection && summary ? <SessionSourceGroupMenu group={summary} caption={caption} onCopy={() => copySource(summary)}
            onDetails={() => openSourceManager({ tab: "rules", group: summary, detail: true })}
            onFilter={sourceGroupKey === summary.key ? undefined : () => showSource(summary.key)}
            onRule={settingsRevision && summary.kind !== "unknown" ? () => openSourceManager({ tab: "rules", group: summary }) : undefined}
            onRetention={settingsRevision && summary.kind !== "unknown" ? () => openSourceManager({ tab: "retention", group: summary }) : undefined} /> : null}
        </header>
        <div id={groupId} hidden={!open}>
          {open ? <CxCard>{groupRows.map((session) => <SessionRow key={session.id}
            icon={selection ? <input type="checkbox" aria-label={tf("选择会话：{0}", [session.title || session.id])} disabled={session.readOnly} checked={selected.has(session.id)} onClick={(event) => event.stopPropagation()} onChange={() => toggle(session)} /> : undefined}
            title={session.title || t("未命名会话")}
            badges={session.archived || session.readOnly ? <>
              {session.archived ? <CxBadge>{t("已归档")}</CxBadge> : null}
              {session.readOnly ? <CxBadge title={session.dbPath}>{t("只读")}</CxBadge> : null}
            </> : undefined}
            detail={<span title={mode !== "project" ? session.cwd : `model_provider = ${session.modelProvider || "openai"}`}>{mode !== "project" ? homePath(session.cwd) || t("未记录项目路径") : sessionProviderLabel(session.modelProvider)}</span>}
            updatedAtMs={session.updatedAtMs}
            now={now}
            selected={selection && selected.has(session.id)}
            onOpen={selection ? () => toggle(session) : () => setDetail(session)}
            copied={copied === session.id}
            copyFailed={copyFailed === session.id}
            onCopy={() => copyResume(session)}
            deleteDisabled={session.readOnly}
            onDelete={() => void deleteOne(session)} />)}
            {summary && (!sourcePage || sourcePage.loading) ? <div className="cx-session-source-page-status" role="status"><Loader2 className="animate-spin" size={14} aria-hidden="true" />{t("读取中…")}</div> : null}
            {summary && sourcePage?.error ? <div className="cx-session-source-page-status" role="alert">{sourcePage.error}<Button onClick={() => void loadSourcePage(summary.key)}>{t("重试")}</Button></div> : null}
            {summary && sourcePage && !sourcePage.loading && !sourcePage.error ? sourcePage.hasMore ?
              <Button className="cx-secondary cx-session-source-more" onClick={() => void loadSourcePage(summary.key)}><ChevronDown size={14} aria-hidden="true" />
                {tf("加载更多 · 已显示 {0} / {1}", [groupRows.length, summary.count])}</Button>
              : !groupRows.length ? <div className="cx-session-source-page-status">{t("此来源组没有匹配的会话")}</div> : null : null}
          </CxCard> : null}
        </div>
      </section>;
    })}
    {mode !== "source" && sessions && !queryPending && visible.length ? <div className="cx-session-pagination">
      <span>{hasOtherPages ? tf("第 {0} 页 · 共 {1} 个会话", [page, sessions.totalCount]) : tf("共 {0} 个会话", [sessions.totalCount])}</span>
      {hasOtherPages ? <>
        <Button className="cx-secondary" onClick={() => turnPage(Math.max(0, sessions.offset - pageSize))} disabled={refreshing || !sessions.offset}><ArrowLeft size={14} aria-hidden="true" />{t("上一页")}</Button>
        <Button className="cx-secondary" onClick={() => turnPage(sessions.offset + pageSize)} disabled={refreshing || !sessions.hasMore}>{t("下一页")}<ArrowRight size={14} aria-hidden="true" /></Button>
      </> : null}
    </div> : null}
    {repairPanel}
    {sourceManager ? <SessionSourceManagement initialTarget={sourceManager} rules={sourceRules} policies={retentionPolicies} settingsRevision={settingsRevision} sourceRulesRevision={sessions?.sourceRulesRevision}
      sourceGroups={sourceGroups} sessions={all} onListSourcePage={onListSourcePage} onSaveRules={onSaveSourceRules} onSavePolicy={onSaveRetentionPolicy}
      onCopy={(key, value) => void copy(key, value)} copied={copied} copyFailed={copyFailed}
      onFilter={(group) => { setSourceManager(null); showSource(group.key); }} onClose={() => setSourceManager(null)} onRulesSaved={(result) => {
        clearSelection();
        // 删除或改写当前筛选规则后，旧键不再对应有效分组。
        if (sourceGroupKey.startsWith('["rule",') && !result.rules.some((rule) => JSON.stringify(["rule", rule.field, rule.value]) === sourceGroupKey)) showSource("");
        else void refreshList(0);
      }} onRestored={async () => {
        clearSelection();
        await refreshList();
      }} /> : null}
    {relocation ? <SessionRelocateDrawer request={relocation} onClose={() => setRelocation(null)} onDone={(message, ok) => void relocated(message, ok)} /> : null}
    {detail ? <ManagementDrawer title={detail.title || t("未命名会话")} onClose={() => setDetail(null)} footer={<>
      <Button className="cx-secondary" onClick={() => copyResume(detail)}>{copied === detail.id ? <Check size={14} aria-hidden="true" /> : <Copy size={14} aria-hidden="true" />}{copied === detail.id ? t("已复制") : copyFailed === detail.id ? t("复制失败") : t("复制恢复命令")}</Button>
      <Button className="cx-secondary" onClick={() => void copy(`id:${detail.id}`, detail.id)}>{copied === `id:${detail.id}` ? <Check size={14} aria-hidden="true" /> : <Copy size={14} aria-hidden="true" />}{copied === `id:${detail.id}` ? t("已复制") : copyFailed === `id:${detail.id}` ? t("复制失败") : t("复制会话 ID")}</Button>
      <Button className="cx-secondary" danger disabled={detail.readOnly} onClick={() => void deleteOne(detail)}><Trash2 size={14} aria-hidden="true" />{t("删除会话")}</Button>
    </>}><dl className="mg-detail"><dt>{t("会话 ID")}</dt><dd>{detail.id}</dd><dt>{t("项目目录")}</dt><dd title={detail.cwd || undefined}>{homePath(detail.cwd) || "—"}</dd><dt>{t("模型供应商")}</dt><dd title={`model_provider = ${detail.modelProvider || "openai"}`}>{sessionProviderLabel(detail.modelProvider)}</dd><dt>{t("状态")}</dt><dd>{detail.archived ? t("已归档") : t("未归档")}</dd><dt>{t("数据库")}</dt><dd title={detail.dbPath || undefined}>{homePath(detail.dbPath) || "—"}</dd>
      {(["source", "originator"] as const).map((field) => {
        const value = detail[field];
        const copyKey = `${field}:${detail.id}`;
        const caption = field === "source" ? "Source" : "Originator";
        return <div className="mg-session-source-detail" key={field}>
          <dt>{caption}</dt><dd><span className="mg-session-source-value">{value || "—"}</span>{value ? <Button className="cx-secondary" onClick={() => void copy(copyKey, value)}>
            {copied === copyKey ? <Check size={14} aria-hidden="true" /> : <Copy size={14} aria-hidden="true" />}{copied === copyKey ? t("已复制") : copyFailed === copyKey ? t("复制失败") : tf("复制 {0}", [caption])}
          </Button> : null}</dd>
        </div>;
      })}
    </dl></ManagementDrawer> : null}
  </div>;
}
