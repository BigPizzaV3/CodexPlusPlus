import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ChevronRight, RefreshCw, Save, Search, Undo2 } from "lucide-react";
import { ManagementDrawer, PageButton } from "./ManagementPages";
import { CxBanner } from "./cx-layout";
import { Switch } from "./gateway-ui";
import { sessionSourceCaptions, sessionSourceLabel, sessionSourceSummaryFromKey } from "./SessionSourceGroups";
import { t, tf } from "./i18n";
import type { SessionSourceGroupSummary } from "./management-model";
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

function retentionReasonLabel(reason: string): string {
  switch (reason) {
    case "codex_not_idle": return t("Codex 正在使用会话");
    case "ambiguous_copies": return t("会话副本无法确认");
    case "archive_status_unverified": return t("归档状态无法确认");
    case "timestamp_unverified": return t("会话时间无法确认");
    case "ranking_unverified": return t("会话排序无法确认");
    case "candidate_unverified": return t("会话未通过检查");
    case "native_writer_lock_unavailable": return t("会话库正在被占用");
    case "vanished": return t("会话已不存在");
    case "candidate_changed": return t("会话已变化");
    case "settings_revision_changed": return t("设置已变化");
    case "undo_protected": return t("会话处于恢复保护期");
    case "retention_backup_byte_limit": return t("达到本轮备份大小上限");
    case "sidebar_host_unverified": return t("会话所属设备无法确认");
    case "native_writer_protocol_unverified": return t("无法确认会话库的写入状态");
    case "session_mutation_busy": return t("正在执行其他会话操作");
    case "retention_batch_limit": return t("达到本轮清理上限");
    case "retention_record_capacity_full": return t("清理记录已满");
    case "retention_disk_space_unverified": return t("无法确认备份所需的可用空间");
    case "retention_backup_failed": return t("备份失败");
    case "retention_recovery_partial": return t("上次未完成的恢复仍需检查");
    case "retention_delete_partial": return t("部分会话未能删除");
    case "retention_final_recheck_failed": return t("清理前最后一次检查失败");
    default: return reason;
  }
}

function policySummary(draft: PolicyDraft): string {
  return [
    draft.days && tf("早于 {0} 天", [draft.days]),
    draft.count && tf("保留最近 {0} 个", [draft.count]),
    draft.includeArchived && t("包含已归档会话"),
  ].filter(Boolean).join(" · ");
}

function retentionRuleError(draft: PolicyDraft): string {
  const days = optionalPositiveInteger(draft.days, 36500);
  const count = optionalPositiveInteger(draft.count, 1000000);
  if (Number.isNaN(days)) return t("天数须为 1 到 36500 的整数。");
  if (Number.isNaN(count)) return t("保留数量须为 1 到 1000000 的整数。");
  return draft.enabled && days === null && count === null ? t("启用前至少设置一个保留条件。") : "";
}

export function SessionRetentionDrawer({ policies, expectedRevision, sourceGroups, initialGroup, onSave, onDraftState, confirmDiscard }: {
  policies: SessionRetentionPolicy[];
  expectedRevision?: string;
  sourceGroups: SessionSourceGroupSummary[];
  initialGroup?: SessionSourceGroupSummary;
  onSave: (policy: SessionRetentionPolicyInput, expectedRevision: string) => Promise<SaveSessionRetentionPolicyResult>;
  onDraftState: (dirty: boolean, busy: boolean) => void;
  confirmDiscard: (action: () => void) => void;
}) {
  const createEditor = (key: string, revision: string, toggle = false) => {
    const original = policyDraft(policies.find((policy) => policy.groupKey === key));
    return { key, revision, original, draft: { ...original, enabled: toggle ? !original.enabled : original.enabled } };
  };
  const [editor, setEditor] = useState(() => initialGroup && expectedRevision && initialGroup.kind !== "unknown"
    ? createEditor(initialGroup.key, expectedRevision) : null);
  const [saveFeedback, setSaveFeedback] = useState<{ key: string; error?: string } | null>(null);
  const [saving, setSaving] = useState<string | null>(null);
  const savePending = useRef(false);
  const editorRef = useRef<HTMLFieldSetElement>(null);
  const dirty = Boolean(editor && JSON.stringify(editor.draft) !== JSON.stringify(editor.original));
  useEffect(() => { onDraftState(dirty, saving !== null); }, [dirty, saving, onDraftState]);
  const saved = new Map(policies.map((policy) => [policy.groupKey, policy]));
  const visibleSummaries = new Map(sourceGroups.map((group) => [group.key, group]));
  const summaries = new Map(visibleSummaries);
  if (initialGroup && !summaries.has(initialGroup.key)) summaries.set(initialGroup.key, initialGroup);
  for (const key of saved.keys()) {
    const summary = !summaries.has(key) && sessionSourceSummaryFromKey(key);
    if (summary) summaries.set(key, summary);
  }
  const captions = sessionSourceCaptions([...summaries.values()]);
  const groupKeys = [...new Set([...summaries.keys(), ...saved.keys()])];
  const editingKey = editor?.key;
  const editingIndex = editingKey ? groupKeys.indexOf(editingKey) : -1;
  useEffect(() => {
    if (editingIndex >= 0) editorRef.current?.scrollIntoView?.({ block: "nearest" });
  }, [editingKey, editingIndex]);
  const protectedGroup = (key: string) => key === '["unknown"]' || summaries.get(key)?.kind === "unknown";
  const editable = (key: string) => groupKeys.includes(key) && !protectedGroup(key) && Boolean(expectedRevision);
  const leave = (action: () => void) => {
    if (savePending.current) return;
    if (dirty) confirmDiscard(action);
    else action();
  };
  const save = async () => {
    if (savePending.current || !editor || !editable(editor.key) || !dirty || editor.revision !== expectedRevision) return;
    const { key, draft, revision } = editor;
    if (retentionRuleError(draft)) return;
    savePending.current = true;
    setSaving(key);
    setSaveFeedback(null);
    try {
      const result = await onSave({
        groupKey: key, enabled: draft.enabled, olderThanDays: optionalPositiveInteger(draft.days, 36500),
        keepLatestCount: optionalPositiveInteger(draft.count, 1000000), includeArchived: draft.includeArchived,
      }, revision);
      if (result.status !== "ok" || !result.settingsRevision || !result.policies?.some((policy) => policy.groupKey === key)) {
        setSaveFeedback({ key, error: result.status === "failed" && result.message ? t(result.message) : t("未能确认策略已保存，草稿仍保留。") });
        return;
      }
      setEditor(null);
      setSaveFeedback({ key });
    } catch {
      setSaveFeedback({ key, error: t("未能确认策略已保存，草稿仍保留。") });
    } finally {
      savePending.current = false;
      setSaving(null);
    }
  };

  const available = groupKeys.filter((key) => !protectedGroup(key));
  return <div className="mg-session-retention">
    <div className="mg-session-source-section-head">
      <h3>{t("按来源清理")}</h3>
      <small className="mg-muted">{tf("已启用 {0} / {1}", [available.filter((key) => saved.get(key)?.enabled).length, available.length])}</small>
    </div>
    <p className="mg-muted">{t("仅清理本地 Codex 会话；未知来源受保护，不会自动清理。")}</p>
    {!available.length ? <p className="mg-muted">{t("没有可配置的来源组。")}</p> : null}
    <ul className="mg-session-source-list">
      {groupKeys.map((key) => {
        const summary = summaries.get(key);
        const open = editor?.key === key;
        const draft = open ? editor.draft : policyDraft(saved.get(key));
        const persisted = policyDraft(saved.get(key));
        const label = summary ? sessionSourceLabel(summary) : protectedGroup(key) ? t("未知来源") : t("来源组（当前列表未显示）");
        const caption = captions.get(key) ?? t("未记录来源类型");
        const canEdit = editable(key) && saving === null;
        const error = open ? retentionRuleError(draft) : "";
        const stale = open && editor.revision !== expectedRevision;
        const toggleEditor = () => leave(() => setEditor(open ? null : createEditor(key, expectedRevision!)));
        const update = (patch: Partial<PolicyDraft>) => {
          setSaveFeedback(null);
          setEditor((current) => current?.key === key ? { ...current, draft: { ...current.draft, ...patch } } : current);
        };
        const summaryLine = `${protectedGroup(key) ? t("受保护") : persisted.enabled ? t("已启用") : t("未启用")}${policySummary(persisted) ? ` · ${policySummary(persisted)}` : ""}`;
        return <li key={key} className="mg-session-retention-list-item">
          <div className="mg-session-retention-row">
            <button type="button" className="mg-session-source-list-label" disabled={!canEdit} aria-expanded={open} onClick={toggleEditor}>
              <strong>{label}</strong><small title={summaryLine}>{caption} · {summaryLine}{summary && !visibleSummaries.has(key) ? ` · ${t("来源组（当前列表未显示）")}` : ""}</small>
            </button>
            {open && dirty ? <small className="mg-session-dirty">{t("未保存")}</small> : null}
            <Switch on={draft.enabled && !protectedGroup(key)} disabled={!canEdit} label={tf("{0} · {1}：自动清理", [label, caption])} onToggle={() => {
              if (open) update({ enabled: !draft.enabled });
              else leave(() => setEditor(createEditor(key, expectedRevision!, true)));
            }} />
            <button type="button" className="mg-icon-button" disabled={!canEdit} aria-expanded={open} aria-label={t(open ? "收起清理条件" : "编辑清理条件")} title={t(open ? "收起清理条件" : "编辑清理条件")} onClick={toggleEditor}>
              <ChevronRight size={15} aria-hidden="true" className={open ? "mg-session-policy-open" : undefined} />
            </button>
          </div>
          {open ? <fieldset className="mg-session-retention-policy" disabled={saving !== null} ref={editorRef}>
            <legend className="sr-only">{label}</legend>
            <div className="mg-session-retention-conditions">
              <label className="mg-field"><span>{t("早于")}</span><input aria-label={t("早于 N 天")} type="text" inputMode="numeric" value={draft.days}
                onChange={(event) => update({ days: event.currentTarget.value })} /><span>{t("天")}</span></label>
              <label className="mg-field"><span>{t("保留最近")}</span><input aria-label={t("保留最近 N 个")} type="text" inputMode="numeric" value={draft.count}
                onChange={(event) => update({ count: event.currentTarget.value })} /><span>{t("个会话")}</span></label>
            </div>
            <div className="mg-session-retention-check">
              <span>{t("包含已归档会话")}</span><Switch on={draft.includeArchived} disabled={saving !== null} label={t("包含已归档会话")} onToggle={() => update({ includeArchived: !draft.includeArchived })} />
            </div>
            <div className="mg-session-source-preview" aria-live="polite">
              {stale ? <p className="mg-session-source-error">{t("设置版本已变化，草稿无法保存。请重新打开编辑。")}</p>
                : error ? <p className="mg-session-source-error">{error}</p>
                : <p>{!draft.enabled ? t(persisted.enabled ? "保存后停用清理，现有条件会保留。" : "保存条件不会启用自动清理。")
                  : `${policySummary(draft)}${draft.includeArchived ? "" : ` · ${t("不含已归档会话")}`}`}</p>}
              <p className="mg-muted">{t("同时设置天数和保留数量时，只有早于指定天数、且不在最近 N 个之内的会话才符合清理条件。清理前会先创建备份，磁盘空间不会立即等量释放。")}</p>
            </div>
            <div className="mg-session-source-actions">
              <PageButton disabled={saving !== null} onClick={() => leave(() => setEditor(null))}>{t(dirty ? "取消" : "收起")}</PageButton>
              <PageButton className="cx-primary" disabled={saving !== null || !dirty || Boolean(error) || stale} onClick={() => void save()}>
                <Save size={14} aria-hidden="true" />{t(saving === key ? "保存中…" : !draft.enabled ? persisted.enabled ? "确认停用" : "仅保存条件" : persisted.enabled ? "保存更改" : "保存并启用")}
              </PageButton>
            </div>
          </fieldset> : null}
          {saveFeedback?.key === key ? saveFeedback.error ? <p role="alert" className="mg-session-source-error">{saveFeedback.error}</p>
            : <p role="status" className="mg-muted">{t("已保存。")}</p> : null}
        </li>;
      })}
    </ul>
  </div>;
}

export function SessionRetentionHistory({ onRestored, onBusy }: { onRestored: () => Promise<void>; onBusy: (busy: boolean) => void }) {
  const [status, setStatus] = useState<SessionRetentionStatusResult | null>();
  const [report, setReport] = useState<RecoveryReport | null>(null);
  const [recoveryAction, setRecoveryAction] = useState<"refresh" | "inspect" | "undo" | null>(null);
  const [confirm, setConfirm] = useState<RetentionRecord | null>(null);
  const recoveryPending = useRef(false);
  const active = useRef(true);
  useEffect(() => {
    active.current = true;
    void readRetentionStatus().then((result) => { if (active.current) setStatus(result); });
    return () => { active.current = false; };
  }, []);

  const statusError = status === null ? t("未能读取自动清理状态。")
    : status?.stateError || (status?.status === "failed" ? status.message || t("未能读取自动清理状态。") : "");
  const statusReady = status?.status === "ok" && !statusError;
  const sweep = status?.lastSweep;
  const reason = status?.deferredReason || sweep?.deferredReason;

  const recover = async (action: "refresh" | "inspect" | "undo", record?: RetentionRecord) => {
    if (recoveryPending.current || status === undefined) return;
    if (action !== "refresh" && (!record || !statusReady || (action === "undo" && !canRestore(report, record)))) return;
    recoveryPending.current = true;
    setRecoveryAction(action);
    setReport(null);
    if (action === "undo") onBusy(true);
    try {
      if (action === "refresh" || !record) {
        const result = await readRetentionStatus();
        if (active.current) setStatus(result);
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
      if (active.current) setReport({ operationId: record.operationId, action, result });
      if (action === "undo") {
        await Promise.allSettled([readRetentionStatus().then((value) => { if (active.current) setStatus(value); }), onRestored()]);
      }
    } finally {
      recoveryPending.current = false;
      if (active.current) setRecoveryAction(null);
      if (action === "undo") onBusy(false);
    }
  };

  const undoConfirmed = report?.action === "undo" && report.result?.status === "ok" && report.result.undoStatus === "alreadyRestored";
  return <div className="mg-session-retention">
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
          {Object.keys(sweep.skipped).length ? <details>
            <summary>{t("查看跳过原因")}</summary>
            <ul>{Object.entries(sweep.skipped).map(([key, count]) => <li key={key}>{tf("{0}：{1}", [retentionReasonLabel(key), count])}</li>)}</ul>
          </details> : null}
        </> : statusReady ? <p className="mg-muted">{t("尚无清理结果。")}</p> : null}
        {reason ? <p className="mg-session-source-value">{tf("清理原因：{0}", [retentionReasonLabel(reason)])}</p> : null}
        {statusReady ? <p className="mg-muted">{tf("受撤销保护的会话：{0}（恢复后保护 7 天，未完成的恢复也受保护）", [status.protectedCount])}</p> : null}
        {report?.action === "undo" ? <div role={undoConfirmed ? "status" : "alert"}>
          <CxBanner tone={undoConfirmed ? "info" : "warn"}
            title={undoConfirmed ? t("已确认恢复") : t("未确认完整恢复")}
            detail={report.result ? t(report.result.message) : undefined} />
        </div> : null}
        {statusReady && status.records.length === 0 ? <p className="mg-muted">{t("暂无清理记录。")}</p> : null}
        <ul className="mg-session-retention-records">
          {status?.records.slice().reverse().map((record) => {
            const currentReport = report?.operationId === record.operationId ? report : null;
            return <li key={record.operationId}>
              <strong>{t({ pending: "待核对", deleted: "已删除", partial: "部分完成", restored: "已恢复" }[record.status])}</strong>
              <small className="mg-session-source-value mg-muted">{tf("会话 ID：{0}", [record.threadId])}</small>
              <details className="mg-muted"><summary>{t("记录详情")}</summary><small className="mg-session-source-value">{tf("操作 ID：{0}", [record.operationId])}</small></details>
              {record.status !== "restored" ? <div className="mg-session-retention-actions">
                <PageButton className="cx-secondary" disabled={!statusReady || recoveryAction !== null}
                  onClick={() => void recover("inspect", record)}><Search size={14} aria-hidden="true" />{t("检查备份")}</PageButton>
                {canRestore(currentReport, record) ? <PageButton className="cx-secondary" disabled={!statusReady || recoveryAction !== null}
                  onClick={() => setConfirm(record)}><Undo2 size={14} aria-hidden="true" />{t("恢复会话")}</PageButton> : null}
              </div> : null}
              {currentReport ? <div role="status">{recoveryDetails(currentReport)}</div> : null}
            </li>;
          })}
        </ul>
        {report?.action === "undo" && !status?.records.some((record) => record.operationId === report.operationId) ? recoveryDetails(report) : null}
      </section>
      {confirm ? <ManagementDrawer modal="confirm" title={t("恢复会话？")} onClose={() => setConfirm(null)} footer={<>
        <PageButton onClick={() => setConfirm(null)}>{t("取消")}</PageButton>
        <PageButton primary onClick={() => { setConfirm(null); void recover("undo", confirm); }}>{t("恢复会话")}</PageButton>
      </>}><p className="mg-session-source-value">{tf("会话 ID：{0}", [confirm.threadId])}</p>
        <p>{t("恢复后的会话在 7 天内不会被自动清理。")}</p>
      </ManagementDrawer> : null}
  </div>;
}
