import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { RefreshCw, Save, Search, Undo2 } from "lucide-react";
import { ManagementDrawer, PageButton } from "./ManagementPages";
import { CxBanner } from "./cx-layout";
import { findEnhancementDataSetting } from "./enhancement-catalog";
import { t, tf } from "./i18n";
import { sessionSourceIdentity, type SessionSourceGroupSummary } from "./management-model";
import type { SaveSessionRetentionPolicyResult, SessionRetentionPolicy, SessionRetentionPolicyInput, SessionRetentionStatusResult, SessionRetentionUndoResult } from "./app-types";

type PolicyDraft = { enabled: boolean; days: string; count: string; includeArchived: boolean };
type RetentionRecord = SessionRetentionStatusResult["records"][number];
type RecoveryReport = { operationId: string; action: "inspect" | "undo"; result: SessionRetentionUndoResult | null };

function policyDraft(policy?: SessionRetentionPolicy): PolicyDraft {
  return {
    enabled: policy?.enabled ?? false,
    days: policy?.olderThanDays?.toString() ?? "",
    count: policy?.keepLatestCount?.toString() ?? "",
    includeArchived: policy?.includeArchived ?? false,
  };
}

function optionalPositiveInteger(value: string, max: number): number | null {
  if (value === "") return null;
  const number = Number(value);
  return /^\d+$/.test(value) && number >= 1 && number <= max ? number : NaN;
}

async function readRetentionStatus() {
  try {
    return await invoke<SessionRetentionStatusResult>("get_session_retention_status");
  } catch {
    return null;
  }
}

function undoStatusLabel(status: SessionRetentionUndoResult["undoStatus"]): string {
  return t({
    available: "可以撤销", missing: "备份缺失", corrupt: "备份损坏", conflict: "恢复冲突",
    partial: "部分恢复", alreadyRestored: "已恢复", unverified: "未能验证",
  }[status]);
}

function canRestore(report: RecoveryReport | null, record: RetentionRecord): boolean {
  return report?.action === "inspect" && report.operationId === record.operationId &&
    report.result?.status === "ok" && report.result.threadId === record.threadId && report.result.canUndo === true;
}

function recoveryDetails(report: RecoveryReport) {
  const result = report.result;
  return <div className="mg-session-retention-inspection">
    <p>{undoStatusLabel(result?.undoStatus ?? "unverified")}</p>
    {report.action === "inspect" && result?.status === "failed" ? <p>{t(result.message)}</p> : null}
    {result?.parts.length ? <ul>{result.parts.map((part) => <li key={part.token} className="mg-session-source-value">
      {part.dbPath || part.token} · {undoStatusLabel(part.status)}{part.reason ? `: ${t(part.reason)}` : ""}
    </li>)}</ul> : null}
  </div>;
}

export function SessionRetentionDrawer({ policies, expectedRevision, sourceGroups, onSave, onClose, onRestored }: {
  policies: SessionRetentionPolicy[];
  expectedRevision: string;
  sourceGroups: SessionSourceGroupSummary[];
  onSave: (policy: SessionRetentionPolicyInput, expectedRevision: string) => Promise<SaveSessionRetentionPolicyResult>;
  onClose: () => void;
  onRestored: () => Promise<void>;
}) {
  const setting = findEnhancementDataSetting("sessionRetentionPolicies");
  const [drafts, setDrafts] = useState(new Map<string, PolicyDraft>());
  const [saveFeedback, setSaveFeedback] = useState<{ key: string; error?: string } | null>(null);
  const [saving, setSaving] = useState<string | null>(null);
  const [status, setStatus] = useState<SessionRetentionStatusResult | null>();
  const [report, setReport] = useState<RecoveryReport | null>(null);
  const [recoveryAction, setRecoveryAction] = useState<"refresh" | "inspect" | "undo" | null>(null);
  const savePending = useRef(false);
  const recoveryPending = useRef(false);
  // 只接受本抽屉成功保存后的版本，不静默把旧草稿重新绑定到外部改过的规则。
  const revision = useRef(expectedRevision);

  useEffect(() => {
    let active = true;
    void readRetentionStatus().then((result) => { if (active) setStatus(result); });
    return () => { active = false; };
  }, []);

  const saved = new Map(policies.map((policy) => [policy.groupKey, policy]));
  const summaries = new Map(sourceGroups.map((group) => [group.key, group]));
  const groupKeys = [...new Set([...summaries.keys(), ...saved.keys()])]
    .filter((key) => key !== '["unknown"]' && summaries.get(key)?.kind !== "unknown");
  const statusError = status === null ? t("未能读取自动清理状态。")
    : status?.stateError || (status?.status === "failed" ? status.message || t("未能读取自动清理状态。") : "");
  const statusReady = status?.status === "ok" && !statusError;
  const sweep = status?.lastSweep;
  const reason = status?.deferredReason || sweep?.deferredReason;

  const save = async (key: string, draft: PolicyDraft) => {
    if (savePending.current || !groupKeys.includes(key)) return;
    const olderThanDays = optionalPositiveInteger(draft.days, 36500);
    const keepLatestCount = optionalPositiveInteger(draft.count, 1000000);
    const error = Number.isNaN(olderThanDays) ? t("天数须为 1 到 36500 的整数。")
      : Number.isNaN(keepLatestCount) ? t("保留数量须为 1 到 1000000 的整数。")
      : draft.enabled && olderThanDays === null && keepLatestCount === null ? t("启用前至少设置一个保留条件。") : "";
    if (error) {
      setSaveFeedback({ key, error });
      return;
    }
    savePending.current = true;
    setSaving(key);
    setSaveFeedback(null);
    try {
      const result = await onSave({ groupKey: key, enabled: draft.enabled, olderThanDays, keepLatestCount, includeArchived: draft.includeArchived }, revision.current);
      if (result.status !== "ok" || !result.settingsRevision || !result.policies?.some((policy) => policy.groupKey === key)) {
        setSaveFeedback({ key, error: result.status === "failed" && result.message ? t(result.message) : t("未能确认策略已保存，草稿仍保留。") });
        return;
      }
      revision.current = result.settingsRevision;
      setDrafts((current) => {
        const next = new Map(current);
        next.delete(key);
        return next;
      });
      setSaveFeedback({ key });
    } catch {
      setSaveFeedback({ key, error: t("未能确认策略已保存，草稿仍保留。") });
    } finally {
      savePending.current = false;
      setSaving(null);
    }
  };

  const recover = async (action: "refresh" | "inspect" | "undo", record?: RetentionRecord) => {
    if (recoveryPending.current || status === undefined) return;
    if (action !== "refresh" && (!record || !statusReady || (action === "undo" && !canRestore(report, record)))) return;
    recoveryPending.current = true;
    setRecoveryAction(action);
    setReport(null);
    try {
      if (action === "refresh" || !record) {
        setStatus(await readRetentionStatus());
        return;
      }
      let result: SessionRetentionUndoResult | null = null;
      try {
        const response = await invoke<SessionRetentionUndoResult>(
          action === "inspect" ? "inspect_session_retention_undo" : "undo_session_retention",
          { request: { operationId: record.operationId } },
        );
        if (response.operationId === record.operationId && (response.threadId === record.threadId || response.status === "failed")) result = response;
      } catch {
        // 无响应也不能断言没有发生恢复；刷新列表与持久状态后再判断。
      }
      setReport({ operationId: record.operationId, action, result });
      if (action === "undo") {
        await Promise.all([readRetentionStatus().then(setStatus), onRestored()]);
      }
    } finally {
      recoveryPending.current = false;
      setRecoveryAction(null);
    }
  };

  return <ManagementDrawer title={t(setting?.title ?? "会话自动清理")} onClose={onClose}
    closeDisabled={saving !== null || recoveryAction === "undo"} dismissOnBackdrop={false}>
    <div className="mg-session-retention">
      <ul className="mg-session-retention-notes mg-muted">
        <li>{t("仅清理本地 Codex 会话；未知来源受保护，不会自动清理。")}</li>
        <li>{t("同时设置天数和保留数量时，只有早于指定天数、且不在最近 N 个之内的会话才符合清理条件。清理前会先创建备份，磁盘空间不会立即等量释放。")}</li>
      </ul>
      {groupKeys.length === 0 ? <p className="mg-muted">{t("没有可配置的来源组。")}</p> : null}
      {groupKeys.map((key) => {
        const summary = summaries.get(key);
        const draft = drafts.get(key) ?? policyDraft(saved.get(key));
        const update = (patch: Partial<PolicyDraft>) => {
          setDrafts((current) => new Map(current).set(key, { ...(current.get(key) ?? draft), ...patch }));
          if (saveFeedback?.key === key) setSaveFeedback(null);
        };
        return <fieldset key={key} className="mg-session-retention-policy" disabled={saving !== null}>
          <legend>{summary?.label ?? t("来源组（当前列表未显示）")}</legend>
          <small className="mg-session-source-value mg-muted">{(summary && sessionSourceIdentity(summary)) || key}</small>
          <label className="mg-session-retention-check"><input type="checkbox" checked={draft.enabled}
            onChange={(event) => update({ enabled: event.currentTarget.checked })} />{t("启用此组的自动清理")}</label>
          <div className="mg-session-retention-conditions">
            <label className="mg-field"><span>{t("早于 N 天")}</span><input type="text" inputMode="numeric" value={draft.days}
              onChange={(event) => update({ days: event.currentTarget.value })} /></label>
            <label className="mg-field"><span>{t("保留最近 N 个")}</span><input type="text" inputMode="numeric" value={draft.count}
              onChange={(event) => update({ count: event.currentTarget.value })} /></label>
          </div>
          <label className="mg-session-retention-check"><input type="checkbox" checked={draft.includeArchived}
            onChange={(event) => update({ includeArchived: event.currentTarget.checked })} />{t("包含已归档会话")}</label>
          <div className="mg-session-retention-actions">
            <PageButton className="cx-primary" disabled={saving !== null} onClick={() => void save(key, draft)}>
              <Save size={14} aria-hidden="true" />{saving === key ? t("保存中…") : t("保存")}
            </PageButton>
            {saveFeedback?.key === key ? saveFeedback.error
              ? <p role="alert" className="mg-session-source-error">{saveFeedback.error}</p>
              : <span role="status" className="mg-muted">{t("已保存。")}</span> : null}
          </div>
        </fieldset>;
      })}
      <section className="mg-session-retention-status" aria-busy={status === undefined || recoveryAction !== null}>
        <div className="mg-session-retention-actions">
          <h3>{t("清理状态与恢复")}</h3>
          <PageButton className="cx-secondary" disabled={status === undefined || recoveryAction !== null} onClick={() => void recover("refresh")}>
            <RefreshCw size={14} aria-hidden="true" />{t("刷新状态")}
          </PageButton>
        </div>
        {status === undefined || recoveryAction === "refresh" ? <p role="status" className="mg-muted">{t("正在读取清理状态…")}</p> : null}
        {statusError ? <div role="alert"><CxBanner tone="warn" title={t("清理状态不可用")} detail={t(statusError)} /></div> : null}
        {status?.running ? <p role="status">{t("正在执行清理…")}</p> : null}
        {sweep ? <>
          <p>{tf("上次清理：{0}", [t({
            completed: "完成", deferred: "已延期", partial: "部分完成", failed: "失败", disabled: "未启用",
          }[sweep.status])])} · <time>{new Date(sweep.finishedAtMs).toLocaleString()}</time></p>
          <p className="mg-muted">{tf("删除 {0} · 跳过 {1} · 失败 {2}", [sweep.deleted, Object.values(sweep.skipped).reduce((total, count) => total + count, 0), sweep.failed])}</p>
        </> : statusReady ? <p className="mg-muted">{t("尚无清理结果。")}</p> : null}
        {reason ? <p className="mg-session-source-value">{tf("清理原因：{0}", [t(reason)])}</p> : null}
        {statusReady ? <p className="mg-muted">{tf("受撤销保护的会话：{0}（恢复后保护 7 天，未完成的恢复也受保护）", [status.protectedCount])}</p> : null}
        {report?.action === "undo" ? <div role={report.result?.status === "ok" ? "status" : "alert"}>
          <CxBanner tone={report.result?.status === "ok" ? "info" : "warn"}
            title={report.result?.status === "ok" ? t("已确认恢复") : t("未确认完整恢复")}
            detail={report.result ? t(report.result.message) : undefined} />
        </div> : null}
        {statusReady && status.records.length === 0 ? <p className="mg-muted">{t("暂无清理记录。")}</p> : null}
        <ul className="mg-session-retention-records">
          {status?.records.slice().reverse().map((record) => {
            const currentReport = report?.operationId === record.operationId ? report : null;
            return <li key={record.operationId}>
              <strong>{t({ pending: "待核对", deleted: "已删除", partial: "部分完成", restored: "已恢复" }[record.status])}</strong>
              <small className="mg-session-source-value mg-muted">{tf("会话 ID：{0}", [record.threadId])}</small>
              <small className="mg-session-source-value mg-muted">{tf("操作 ID：{0}", [record.operationId])}</small>
              <div className="mg-session-retention-actions">
                <PageButton className="cx-secondary" disabled={!statusReady || recoveryAction !== null}
                  onClick={() => void recover("inspect", record)}><Search size={14} aria-hidden="true" />{t("检查可撤销")}</PageButton>
                <PageButton className="cx-secondary" disabled={!statusReady || recoveryAction !== null || !canRestore(currentReport, record)}
                  onClick={() => void recover("undo", record)}><Undo2 size={14} aria-hidden="true" />{t("撤销恢复")}</PageButton>
              </div>
              {currentReport ? <div role="status">{recoveryDetails(currentReport)}</div> : null}
            </li>;
          })}
        </ul>
        {report?.action === "undo" && !status?.records.some((record) => record.operationId === report.operationId) ? recoveryDetails(report) : null}
      </section>
    </div>
  </ManagementDrawer>;
}
