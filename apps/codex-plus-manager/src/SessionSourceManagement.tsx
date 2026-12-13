import { useCallback, useEffect, useId, useState } from "react";
import { RefreshCw } from "lucide-react";
import { CxBanner } from "./cx-layout";
import { ManagementDrawer, PageButton } from "./ManagementPages";
import { SessionSourceRulesDrawer } from "./SessionSourceRulesDrawer";
import { SessionRetentionDrawer, SessionRetentionHistory } from "./SessionRetentionDrawer";
import { t } from "./i18n";
import { onTabListKeyDown } from "./tablist-keys";
import type { LocalSessionFilter, ManagedSession, SessionSourceGroupSummary, SessionSourceRule } from "./management-model";
import type { LocalSessionsResult, SaveSessionRetentionPolicyResult, SaveSessionSourceRulesResult, SessionRetentionPolicy, SessionRetentionPolicyInput } from "./app-types";

type SessionSourceTab = "rules" | "retention" | "history";
export type SessionSourceTarget = { tab: SessionSourceTab; group?: SessionSourceGroupSummary; detail?: boolean };

export function SessionSourceManagement({
  initialTarget, rules, policies, settingsRevision, sourceRulesRevision, sourceGroups, sessions, onListSourcePage,
  onSaveRules, onSavePolicy, onClose, onRulesSaved, onRestored, onFilter, onCopy, copied, copyFailed,
}: {
  initialTarget: SessionSourceTarget;
  rules: SessionSourceRule[];
  policies: SessionRetentionPolicy[];
  settingsRevision?: string;
  sourceRulesRevision?: string;
  sourceGroups: SessionSourceGroupSummary[];
  sessions: ManagedSession[];
  onListSourcePage: (offset: number, limit: number, filter: LocalSessionFilter) => Promise<LocalSessionsResult>;
  onSaveRules: (rules: SessionSourceRule[], revision: string) => Promise<SaveSessionSourceRulesResult | null>;
  onSavePolicy: (policy: SessionRetentionPolicyInput, revision: string) => Promise<SaveSessionRetentionPolicyResult>;
  onClose: () => void;
  onRulesSaved: (result: SaveSessionSourceRulesResult) => void;
  onRestored: () => Promise<void>;
  onFilter: (group: SessionSourceGroupSummary) => void;
  onCopy: (key: string, value: string) => void;
  copied: string | null;
  copyFailed: string | null;
}) {
  const namespace = useId();
  const [target, setTarget] = useState(initialTarget);
  const [draft, setDraft] = useState({ dirty: false, busy: false });
  const [discard, setDiscard] = useState<{ action: () => void } | null>(null);
  const [catalog, setCatalog] = useState<LocalSessionsResult | null>();
  const [catalogRequest, setCatalogRequest] = useState(0);
  const [savedRevision, setSavedRevision] = useState<string>();
  const expectedSourceRevision = savedRevision ?? sourceRulesRevision;
  useEffect(() => {
    if (sourceRulesRevision && sourceRulesRevision === savedRevision) setSavedRevision(undefined);
  }, [sourceRulesRevision, savedRevision]);
  const onDraftState = useCallback((dirty: boolean, busy: boolean) => setDraft({ dirty, busy }), []);
  useEffect(() => {
    let active = true;
    setCatalog(undefined);
    void onListSourcePage(0, 1, { query: "", archived: null }).then((result) => {
      if (active) setCatalog(result.status === "ok" ? result : null);
    }, () => { if (active) setCatalog(null); });
    return () => { active = false; };
    // 只在打开、刷新或规则版本变化时读取（App 的调用回调会随顶层渲染更新）。
  }, [catalogRequest, expectedSourceRevision]);
  const complete = catalog && (!expectedSourceRevision || catalog.sourceRulesRevision === expectedSourceRevision) ? catalog : null;
  const summaries = complete?.sourceGroups ?? sourceGroups;
  const previewRows = complete ? [...complete.sessions, ...(sourceRulesRevision === complete.sourceRulesRevision ? sessions : [])] : sessions;
  const confirmDiscard = (action: () => void) => setDiscard({ action });
  const leave = (action: () => void) => {
    if (draft.busy) return;
    if (draft.dirty) confirmDiscard(action);
    else action();
  };
  const switchTab = (tab: SessionSourceTab, group?: SessionSourceGroupSummary) => leave(() => {
    onDraftState(false, false);
    setTarget({ tab, group });
  });
  const tabs: Array<[SessionSourceTab, string]> = [["rules", t("来源分组")], ["retention", t("自动清理")], ["history", t("清理记录")]];
  return <ManagementDrawer title={t("来源管理")} onClose={() => leave(onClose)} closeDisabled={draft.busy} dismissOnBackdrop={false}>
    <div className="tp-tabs mg-session-source-tabs" role="tablist" aria-label={t("来源管理")} onKeyDown={onTabListKeyDown}>
      {tabs.map(([tab, label]) => <button key={tab} type="button" role="tab" id={`${namespace}-${tab}`}
        aria-controls={`${namespace}-panel`} aria-selected={target.tab === tab} data-active={target.tab === tab} tabIndex={target.tab === tab ? 0 : -1}
        disabled={draft.busy} onClick={() => { if (target.tab !== tab) switchTab(tab); }}>{label}</button>)}
    </div>
    <section className="mg-session-source-panel" role="tabpanel" id={`${namespace}-panel`} aria-labelledby={`${namespace}-${target.tab}`}>
      {target.tab !== "history" && !target.detail && catalog === undefined ? <p className="mg-muted" role="status">{t("正在读取来源…")}</p> : null}
      {target.tab !== "history" && !target.detail && catalog !== undefined && !complete ? <CxBanner tone="warn" title={t("未能读取完整来源列表。当前只显示已读取的来源。")}>
        <PageButton onClick={() => setCatalogRequest((previous) => previous + 1)}><RefreshCw size={14} aria-hidden="true" />{t("重试")}</PageButton>
      </CxBanner> : null}
      {target.tab === "rules" && (copied?.startsWith("group:") || copyFailed?.startsWith("group:")) ? <div role={copyFailed ? "alert" : "status"}>
        <CxBanner tone={copyFailed ? "warn" : "info"} title={t(copyFailed ? "复制失败" : "已复制")} />
      </div> : null}
      {target.tab === "rules" ? <SessionSourceRulesDrawer rules={rules} expectedRevision={settingsRevision} policies={policies}
        sessions={previewRows} sourceGroups={summaries} catalogAvailable={Boolean(complete)} initialGroup={target.group} initialDetail={target.detail}
        onSave={onSaveRules} onSaved={(result) => {
          setCatalog(undefined);
          setSavedRevision(result.sourceRulesRevision);
          setCatalogRequest((previous) => previous + 1);
          onRulesSaved(result);
        }} onFilter={onFilter} onRetention={(group) => switchTab("retention", group)} onDraftState={onDraftState} confirmDiscard={confirmDiscard}
        onCopy={onCopy} copied={copied} copyFailed={copyFailed} /> : null}
      {target.tab === "retention" ? <SessionRetentionDrawer policies={policies} expectedRevision={settingsRevision} sourceGroups={summaries}
        initialGroup={target.group} onSave={onSavePolicy} onDraftState={onDraftState} confirmDiscard={confirmDiscard} /> : null}
      {target.tab === "history" ? <SessionRetentionHistory onRestored={onRestored} onBusy={(busy) => onDraftState(false, busy)} /> : null}
    </section>
    {discard ? <ManagementDrawer modal="confirm" title={t("放弃未保存的更改？")} onClose={() => setDiscard(null)} footer={<>
      <PageButton onClick={() => setDiscard(null)}>{t("取消")}</PageButton>
      <PageButton danger onClick={() => { setDiscard(null); discard.action(); }}>{t("放弃更改")}</PageButton>
    </>}><p>{t("已保存的规则和策略不受影响。")}</p></ManagementDrawer> : null}
  </ManagementDrawer>;
}
