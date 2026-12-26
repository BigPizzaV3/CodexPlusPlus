import { useEffect, useRef, useState } from "react";
import type {
  BackendSettings,
  CommandResult,
  LocalSession,
  LocalSessionsResult,
  NoticeAction,
  SaveSessionRetentionPolicyResult,
  SaveSessionSourceRulesResult,
  SessionIndexCleanupCandidate,
  SessionRetentionPolicyInput,
} from "./app-types";
import {
  type ListSourceGroupSessionsRequest,
  type LocalSessionFilter,
  sameLocalSessionFilter,
  type SessionSourceRule,
} from "./management-model";
import { isSuccessStatus, stringifyError } from "./app-shared";
import { t, tf } from "@/i18n";
import {
  type DeleteLocalSessionResult,
  type DeleteLocalSessionsResult,
  truncateSessionDeletePreview,
} from "./app-support";
import { appConfirm } from "./app-dialog";
import { invalidateCodexSessions, sessionDeleteSucceeded } from "./session-list-cache";
import type { AppCore } from "./app-core";

export type SessionManagementDeps = Pick<AppCore, "run" | "call" | "showResultNotice" | "setSettings" | "setSettingsForm" | "showNotice"> & {
  sessionsVisible: boolean;
};

/** 会话列表：读取、筛选、来源规则、删除（可撤销）与归档。 */
export function useSessionManagement({ run, call, showResultNotice, setSettings, setSettingsForm, showNotice, sessionsVisible }: SessionManagementDeps) {
  const [sessionIndexCleanupDialog, setSessionIndexCleanupDialog] = useState<{
    candidates: SessionIndexCleanupCandidate[];
    resolve: (selectedIds: string[] | null) => void;
  } | null>(null);
  const [localSessions, setLocalSessions] = useState<LocalSessionsResult | null>(null);
  const [recentWeixinSessions, setRecentWeixinSessions] = useState<LocalSession[]>([]);
  const weixinSessionRequest = useRef(0);
  const [sessionReadError, setSessionReadError] = useState("");
  const sessionsVisibleRef = useRef(sessionsVisible);
  sessionsVisibleRef.current = sessionsVisible;
  const localSessionsRef = useRef(localSessions);
  localSessionsRef.current = localSessions;

  /** 会话页的搜索词和归档筛选；导航、删除后的刷新沿用最近一次的条件。 */
  const localSessionFilter = useRef<LocalSessionFilter>({ query: "", archived: false });
  const localSessionRequest = useRef(0);
  const pendingSessionSearch = useRef(false);
  const updateLocalSessionFilter = (filter: LocalSessionFilter) => {
    if (!sameLocalSessionFilter(localSessionFilter.current, filter)) {
      localSessionRequest.current += 1;
      pendingSessionSearch.current = true;
      setSessionReadError("");
    }
    localSessionFilter.current = filter;
  };
  const refreshLocalSessions = async (silent = false, offset = 0, filter?: LocalSessionFilter): Promise<LocalSessionsResult | null> => {
    if (filter) updateLocalSessionFilter(filter);
    // 离开会话页时若新条件尚未发送，重新进入时不能沿用旧条件的页码。
    if (!filter && pendingSessionSearch.current) offset = 0;
    pendingSessionSearch.current = false;
    setSessionReadError("");
    const requestedFilter = localSessionFilter.current;
    const { query, archived, sourceGroupKey = null } = requestedFilter;
    const sequence = ++localSessionRequest.current;
    let result: LocalSessionsResult;
    try {
      result = await call<LocalSessionsResult>("list_local_sessions", {
        request: { offset, limit: 50, query, archived, sourceGroupKey },
      });
    } catch (error) {
      if (sequence !== localSessionRequest.current) return null;
      const message = stringifyError(error) || t("读取会话失败");
      setSessionReadError(message);
      if (!sessionsVisibleRef.current) showNotice(t("调用失败"), message, "failed");
      return null;
    }
    if (sequence !== localSessionRequest.current || !sameLocalSessionFilter(requestedFilter, localSessionFilter.current)) return null;
    if (isSuccessStatus(result.status) && !result.sessions.length && result.offset > 0) {
      return refreshLocalSessions(silent, Math.max(0, result.offset - result.limit));
    }
    setLocalSessions(result);
    if (!sessionsVisibleRef.current && (!silent || !isSuccessStatus(result.status))) showResultNotice(t("会话管理"), result, { silentSuccess: true });
    return result;
  };

  // 输入后立即切换页签会取消页面里的防抖计时器。只补发仍未发出的检索。
  useEffect(() => {
    if (sessionsVisible && pendingSessionSearch.current) void refreshLocalSessions(true);
  }, [sessionsVisible]);

  const listSourceGroupSessions = (request: ListSourceGroupSessionsRequest) =>
    run(() => call<LocalSessionsResult>("list_source_group_sessions", { request }));
  // 组内与管理抽屉的读取不会更新主列表或记住的筛选。
  const listSessionSourcePage = (offset: number, limit: number, filter: LocalSessionFilter) =>
    call<LocalSessionsResult>("list_local_sessions", { request: { offset, limit, ...filter } });

  // 微信的目录选择器只取最近活跃会话，独立于管理页的分页、来源组和待发送的搜索。
  const refreshRecentWeixinSessions = async () => {
    const request = ++weixinSessionRequest.current;
    setRecentWeixinSessions([]);
    try {
      const page = await listSessionSourcePage(0, 50, { query: "", archived: false, sourceGroupKey: null });
      if (request !== weixinSessionRequest.current) return;
      setRecentWeixinSessions(page.sessions ?? []);
      if (!isSuccessStatus(page.status)) showNotice(t("读取会话失败"), page.message, "failed");
    } catch (error) {
      if (request === weixinSessionRequest.current) showNotice(t("读取会话失败"), stringifyError(error), "failed");
    }
  };

  const refreshChangedSessions = () => {
    invalidateCodexSessions();
    const offset = localSessionsRef.current?.offset ?? 0;
    setLocalSessions(null);
    return refreshLocalSessions(true, offset);
  };

  const saveSessionSourceRules = async (rules: SessionSourceRule[], expectedRevision: string) => {
    const result = await run(() => call<SaveSessionSourceRulesResult>("save_session_source_rules", { request: { rules, expectedRevision } }));
    if (result && isSuccessStatus(result.status)) {
      localSessionRequest.current += 1;
      setLocalSessions(null);
      const disabled = new Set(result.disabledPolicyGroupKeys ?? []);
      const applySavedRules = (current: BackendSettings): BackendSettings => {
        const saved = { ...current, sessionSourceRules: result.rules, revision: result.settingsRevision };
        if (disabled.size) {
          saved.sessionRetentionPolicies = (current.sessionRetentionPolicies ?? []).flatMap((policy) => {
            if (!disabled.has(policy.groupKey)) return [policy];
            // 后端会移除不再有匹配规则的策略，而不只是关闭它。
            const [kind, field, value] = JSON.parse(policy.groupKey);
            if (kind === "rule" && !result.rules.some((rule) => rule.field === field && rule.value === value)) return [];
            const { approvedRulesDigest: _approval, ...retained } = policy;
            return [{ ...retained, enabled: false }];
          });
        }
        return saved;
      };
      setSettings((current) => current && { ...current, settings: applySavedRules(current.settings) });
      setSettingsForm(applySavedRules);
      showResultNotice(t("会话来源分组规则"), disabled.size ? {
        ...result,
        message: t("规则匹配条件已更改，受影响的自动清理策略已自动停用。请确认新的匹配范围后再手动启用。"),
      } : result);
    }
    return result;
  };

  const saveSessionRetentionPolicy = async (policy: SessionRetentionPolicyInput, expectedRevision: string) => {
    const result = await call<SaveSessionRetentionPolicyResult>("save_session_retention_policy", { request: { policy, expectedRevision } });
    if (result.status === "ok" && result.settingsRevision && result.policies?.some((saved) => saved.groupKey === policy.groupKey)) {
      const savedFields = { sessionRetentionPolicies: result.policies, revision: result.settingsRevision };
      setSettings((current) => current && { ...current, settings: { ...current.settings, ...savedFields } });
      setSettingsForm((current) => ({ ...current, ...savedFields }));
    }
    return result;
  };

  const listProjectSessions = async (cwd: string): Promise<LocalSession[]> => {
    const result = await run(() => call<LocalSessionsResult>("list_project_sessions", { request: { cwd } }));
    if (!result || !isSuccessStatus(result.status)) {
      if (result) showResultNotice(t("会话管理"), result);
      return [];
    }
    showNotice(t("会话管理"), result.message, "ok");
    return result.sessions;
  };

  const requestDeleteLocalSession = (session: LocalSession) =>
    call<DeleteLocalSessionResult>("delete_local_session", {
      request: { sessionId: session.id, title: session.title, dbPath: session.dbPath },
    });

  /** 删除后提示里的「撤销」：按删除结果里的 token 从备份恢复。 */
  const undoDeleteLocalSessions = async (token: string) => {
    let restored = false;
    let message: string;
    try {
      const result = await call<DeleteLocalSessionResult>("undo_delete_local_sessions", { token });
      restored = result.status === "undone" || result.status === "ok";
      message = result.message;
    } catch (error) {
      message = stringifyError(error);
    }
    const refreshed = await refreshChangedSessions();
    const error = refreshed && !isSuccessStatus(refreshed.status) ? refreshed.message : "";
    showNotice(t("撤销删除"), error ? `${message}\n${error}` : message, restored && !error ? "ok" : "failed", restored ? undefined : undoDeleteAction(token));
  };
  const undoDeleteAction = (token: string | null | undefined): NoticeAction | undefined => {
    const normalized = token?.trim();
    return normalized ? { label: t("撤销"), run: () => void undoDeleteLocalSessions(normalized) } : undefined;
  };

  const selectSessionIndexCleanupCandidates = (candidates: SessionIndexCleanupCandidate[]) =>
    new Promise<string[] | null>((resolve) => {
      setSessionIndexCleanupDialog({
        candidates,
        resolve,
      });
    });

  const deleteLocalSession = async (session: LocalSession) => {
    const title = session.title || session.id;
    const confirmed = await appConfirm(tf("删除会话“{0}”？此操作会删除本地数据库记录和 rollout 文件，并创建备份。", [title]), {
      title: t("删除会话"),
      confirmText: t("删除"),
      danger: true,
    });
    if (!confirmed) return false;
    const result = await run(() => requestDeleteLocalSession(session));
    const deleted = !!result && sessionDeleteSucceeded(result.status);
    const refreshed = await refreshChangedSessions();
    if (result) {
      const error = refreshed && !isSuccessStatus(refreshed.status) ? refreshed.message : "";
      showNotice(t("会话删除"), error ? `${result.message}\n${error}` : result.message, deleted && !error ? "ok" : "failed", undoDeleteAction(result.undo_token));
    }
    return deleted;
  };

  const deleteLocalSessions = async (sessions: LocalSession[]) => {
    const uniqueSessions = Array.from(new Map(sessions.map((session) => [session.id, session])).values());
    if (!uniqueSessions.length) {
      showNotice(t("批量删除会话"), t("请先选择要删除的会话。"), "failed");
      return false;
    }
    const preview = uniqueSessions
      .slice(0, 6)
      .map((session) => `- ${truncateSessionDeletePreview(session.title || session.id)}`)
      .join("\n");
    const extraCount = uniqueSessions.length > 6 ? tf("\n...以及另外 {0} 个会话", [uniqueSessions.length - 6]) : "";
    const confirmed = await appConfirm(
      tf("删除选中的 {0} 个会话？此操作会删除本地数据库记录和 rollout 文件，并为每个会话创建备份。\n\n{1}{2}", [uniqueSessions.length, preview, extraCount]),
      { title: t("批量删除会话"), confirmText: t("删除"), danger: true },
    );
    if (!confirmed) return false;
    // 一次调用在后台逐个删除，不会每删一个就往返一次、卡住窗口；所有备份合成一个撤销 token。
    const result = await run(() => call<DeleteLocalSessionsResult>("delete_local_sessions", {
      request: { sessions: uniqueSessions.map((session) => ({ sessionId: session.id, title: session.title, dbPath: session.dbPath })) },
    }));
    const refreshed = await refreshChangedSessions();
    if (result) {
      const error = refreshed && !isSuccessStatus(refreshed.status) ? refreshed.message : "";
      showNotice(t("批量删除会话"), error ? `${result.message}\n${error}` : result.message, error ? "failed" : result.status, undoDeleteAction(result.undoToken));
    }
    if (!result?.succeeded) return false;
    if (result.succeeded === uniqueSessions.length) return true;
    return result.results?.filter((item) => item.deleted).map((item) => item.sessionId) ?? false;
  };

  const archiveLocalSessions = async (sessions: LocalSession[], archived = true) => {
    const uniqueSessions = Array.from(new Map(sessions.map((session) => [session.id, session])).values());
    if (!uniqueSessions.length) return false;
    const confirmed = await appConfirm(
      archived
        ? tf("归档选中的 {0} 个会话？只改本地归档状态，不删除对话文件，之后可以取消归档。", [uniqueSessions.length])
        : tf("取消归档选中的 {0} 个会话？它们会回到未归档列表。", [uniqueSessions.length]),
      { title: archived ? t("归档会话") : t("取消归档会话"), confirmText: archived ? t("归档") : t("取消归档") },
    );
    if (!confirmed) return false;
    const result = await run(() => call<CommandResult<{ succeeded: number; failed: number; succeededIds: string[] }>>("archive_local_sessions", {
      request: { sessions: uniqueSessions, archived },
    }));
    if (result) showNotice(archived ? t("归档会话") : t("取消归档会话"), result.message, result.status);
    await refreshChangedSessions();
    if (!result?.succeeded) return false;
    return result.succeeded === uniqueSessions.length ? true : result.succeededIds ?? false;
  };

  return {
    localSessionsRef,
    refreshLocalSessions,
    refreshChangedSessions,
    recentWeixinSessions,
    refreshRecentWeixinSessions,
    selectSessionIndexCleanupCandidates,
    listProjectSessions,
    deleteLocalSession,
    deleteLocalSessions,
    archiveLocalSessions,
    localSessions,
    sessionReadError,
    localSessionFilter,
    updateLocalSessionFilter,
    listSourceGroupSessions,
    listSessionSourcePage,
    saveSessionSourceRules,
    saveSessionRetentionPolicy,
    sessionIndexCleanupDialog,
    setSessionIndexCleanupDialog,
  };
}
