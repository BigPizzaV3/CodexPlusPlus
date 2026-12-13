import { useEffect, useId, useRef, useState } from "react";
import { ArrowLeft, Pencil, Plus, Save, Trash2 } from "lucide-react";
import { AppSelect } from "./AppSelect";
import { ManagementDrawer, PageButton } from "./ManagementPages";
import { CxBanner } from "./cx-layout";
import { SessionSourceDetails, SessionSourceGroupMenu, compactSessionSource, sessionSourceCaptions, sessionSourceCopyText, sessionSourceLabel } from "./SessionSourceGroups";
import { t, tf } from "./i18n";
import type { SaveSessionSourceRulesResult, SessionRetentionPolicy } from "./app-types";
import { sessionSourceRulePreview, sessionSourceRuleSeed, sessionSourceSuggestions, validateSessionSourceRules, type ManagedSession, type SessionSourceGroupSummary, type SessionSourceRule, type SessionSourceRuleField } from "./management-model";

type RuleDraft = { index: number; rule: SessionSourceRule; original: SessionSourceRule; revision: string; group?: SessionSourceGroupSummary };

export function SessionSourceRulesDrawer({
  rules, expectedRevision, policies, sessions, sourceGroups, catalogAvailable, initialGroup, initialDetail,
  onSave, onSaved, onFilter, onRetention, onCopy, copied, copyFailed, onDraftState, confirmDiscard,
}: {
  rules: SessionSourceRule[];
  expectedRevision?: string;
  policies: SessionRetentionPolicy[];
  sessions: ManagedSession[];
  sourceGroups: SessionSourceGroupSummary[];
  catalogAvailable: boolean;
  initialGroup?: SessionSourceGroupSummary;
  initialDetail?: boolean;
  onSave: (rules: SessionSourceRule[], expectedRevision: string) => Promise<SaveSessionSourceRulesResult | null>;
  onSaved: (result: SaveSessionSourceRulesResult) => void;
  onFilter: (group: SessionSourceGroupSummary) => void;
  onRetention: (group: SessionSourceGroupSummary) => void;
  onCopy: (key: string, value: string) => void;
  copied: string | null;
  copyFailed: string | null;
  onDraftState: (dirty: boolean, busy: boolean) => void;
  confirmDiscard: (action: () => void) => void;
}) {
  const namespace = useId();
  const makeDraft = (index: number, revision: string, group?: SessionSourceGroupSummary): RuleDraft => {
    const original = rules[index] ?? sessionSourceRuleSeed(group);
    return { index, group, revision, rule: { ...original }, original };
  };
  const editIndex = (group: SessionSourceGroupSummary) => rules.findIndex((rule) => rule.field === group.ruleField && rule.value === group.ruleValue);
  const [draft, setDraft] = useState<RuleDraft | null>(() => initialGroup && !initialDetail && expectedRevision
    ? makeDraft(editIndex(initialGroup), expectedRevision, initialGroup) : null);
  const [detail, setDetail] = useState<SessionSourceGroupSummary | null>(initialDetail ? initialGroup ?? null : null);
  const [removing, setRemoving] = useState<{ index: number; revision: string; rule: SessionSourceRule } | null>(null);
  const [feedback, setFeedback] = useState<{ error: boolean; message: string } | null>(null);
  const [saving, setSaving] = useState(false);
  const [validationShown, setValidationShown] = useState(false);
  const savePending = useRef(false);
  const listRef = useRef<HTMLDivElement>(null);
  const detailRef = useRef<HTMLDivElement>(null);
  const returnToList = useRef<{ scroll?: number; key: string } | null>(initialDetail && initialGroup ? { key: initialGroup.key } : null);
  const dirty = Boolean(draft && (draft.rule.field !== draft.original.field || draft.rule.value !== draft.original.value || draft.rule.label !== draft.original.label));
  useEffect(() => { onDraftState(dirty, saving); }, [dirty, saving, onDraftState]);
  const captions = sessionSourceCaptions(sourceGroups);
  const startRule = (index: number, group?: SessionSourceGroupSummary) => {
    if (!expectedRevision) return;
    setFeedback(null);
    setValidationShown(false);
    setDraft(makeDraft(index, expectedRevision, group));
  };
  const currentDetail = detail && (sourceGroups.find((group) => group.key === detail.key) ?? detail);
  const detailKey = currentDetail?.key;
  const editing = Boolean(draft);
  const returnSourceAvailable = !detailKey && sourceGroups.some((group) => group.key === returnToList.current?.key);
  useEffect(() => {
    if (editing) return;
    if (detailKey) {
      const body = detailRef.current?.closest(".mg-drawer-body");
      if (body) body.scrollTop = 0;
      detailRef.current?.querySelector("button")?.focus({ preventScroll: true });
      return;
    }
    if (!returnToList.current || !listRef.current) return;
    const { key, scroll } = returnToList.current;
    const list = listRef.current;
    const button = [...list.querySelectorAll<HTMLButtonElement>("button[data-source-key]")].find((item) => item.dataset.sourceKey === key);
    if (scroll === undefined && !button) return;
    button?.focus({ preventScroll: true });
    if (scroll === undefined) button?.scrollIntoView?.({ block: "nearest" });
    else {
      const body = list.closest(".mg-drawer-body");
      if (body) body.scrollTop = scroll;
    }
    returnToList.current = null;
  }, [detailKey, editing, returnSourceAvailable]);
  const showDetail = (group: SessionSourceGroupSummary) => {
    returnToList.current = { scroll: listRef.current?.closest(".mg-drawer-body")?.scrollTop ?? 0, key: group.key };
    setDetail(group);
  };
  const affectsCleanup = policies.some((policy) => policy.enabled);
  const save = async (next: SessionSourceRule[], revision: string) => {
    if (savePending.current) return;
    savePending.current = true;
    setSaving(true);
    setFeedback(null);
    try {
      const result = await onSave(next, revision);
      if (result?.status === "ok" && result.settingsRevision && result.sourceRulesRevision) {
        setDraft(null);
        setRemoving(null);
        setDetail(null);
        setFeedback({ error: false, message: result.disabledPolicyGroupKeys?.length
          ? tf("规则已保存，已停用 {0} 项受影响的清理策略。", [result.disabledPolicyGroupKeys.length]) : t("规则已保存。") });
        onSaved(result);
      } else {
        setFeedback({ error: true, message: result?.message ? t(result.message) : t("未能保存规则，草稿仍保留。") });
      }
    } catch {
      setFeedback({ error: true, message: t("未能保存规则，草稿仍保留。") });
    } finally {
      savePending.current = false;
      setSaving(false);
    }
  };
  const feedbackBanner = feedback ? <div role={feedback.error ? "alert" : "status"}>
    <CxBanner tone={feedback.error ? "warn" : "info"} title={feedback.error ? t("会话来源规则保存失败") : feedback.message} detail={feedback.error ? feedback.message : undefined} />
  </div> : null;
  if (draft) {
    const { rule, index, revision, group } = draft;
    const next = index < 0 ? [...rules, rule] : rules.map((entry, i) => i === index ? rule : entry);
    const invalid = validateSessionSourceRules(next);
    const stale = revision !== expectedRevision;
    const known = sessionSourceRulePreview(rule, rules.filter((_, i) => i !== index), sourceGroups, sessions);
    const suggestions = sessionSourceSuggestions(rule.field, sourceGroups, sessions);
    const fields: { value: SessionSourceRuleField; label: string }[] = [
      { value: "originator", label: t("Originator · 发起方") }, { value: "source", label: t("Source · 来源类型") },
    ];
    const error = validationShown && invalid
      ? invalid.reason === "blank" ? t("匹配原值不能为空。") : t("不能重复匹配同一字段的同一原值。") : null;
    const update = (patch: Partial<SessionSourceRule>) => {
      setFeedback(null);
      setDraft({ ...draft, rule: { ...rule, ...patch } });
    };
    return <div className="mg-session-source-rules" aria-busy={saving}>
      <h3>{t(index < 0 ? "添加规则" : "编辑分组规则")}</h3>
      {feedbackBanner}
      {stale ? <div role="alert"><CxBanner tone="warn" title={t("设置版本已变化，草稿无法保存。请重新打开编辑。")} /></div> : null}
      <fieldset className="mg-session-source-rule" disabled={saving}>
        <label className="mg-field"><span>{t("显示名称（可选）")}</span><input value={rule.label} onChange={(event) => update({ label: event.currentTarget.value })} /></label>
        <div className="mg-field">
          <span>{t("匹配字段")}</span>
          <AppSelect ariaLabel={t("匹配字段")} value={rule.field} options={fields} disabled={saving} onChange={(field) => {
            if (field !== rule.field) update({ field, value: group?.[field] ?? (draft.original.field === field ? draft.original.value : "") });
          }} />
        </div>
        <label className="mg-field" htmlFor={`${namespace}-value`}>
          <span>{t("匹配原值")}</span>
          <textarea id={`${namespace}-value`} rows={2} value={rule.value} aria-invalid={Boolean(error)} aria-describedby={error ? `${namespace}-error` : undefined} onChange={(event) => update({ value: event.currentTarget.value })} />
        </label>
        {error ? <p id={`${namespace}-error`} role="alert" className="mg-session-source-error">{error}</p> : null}
        {suggestions.length ? <AppSelect value="" placeholder={t("选择已见原值…")} ariaLabel={t("选择已见原值…")} disabled={saving}
          options={suggestions.map((value) => ({ value, label: <span className="mg-session-source-value">{value}</span>, title: value }))}
          onChange={(value) => update({ value })} /> : null}
      </fieldset>
      <div className="mg-session-source-preview" aria-live="polite">
        <strong>{t("匹配预览")}</strong>
        {rule.value.trim() ? <>
          <p>{tf("已知至少匹配 {0} 个会话。", [known])}</p>
          <p className="mg-muted">{t(catalogAvailable
            ? "依据本地来源摘要和已读取的会话，包含归档；部分原值未在摘要中记录。"
            : "仅依据当前列表的来源摘要和已读取的会话；未读取的范围不计入预览。")}</p>
        </> : <p className="mg-muted">{t("请选择或输入匹配原值。")}</p>}
      </div>
      <p className="mg-muted">{t("Originator 的精确匹配优先于 Source。规则只改变分组，不修改会话原值。")}</p>
      {(index < 0 || draft.original.field !== rule.field || draft.original.value !== rule.value) && affectsCleanup
        ? <CxBanner tone="warn" title={t("变更匹配条件会停用已启用的自动清理策略。仅改显示名称不影响策略。")} /> : null}
      <div className="mg-session-source-actions">
        <PageButton disabled={saving} onClick={() => dirty ? confirmDiscard(() => setDraft(null)) : setDraft(null)}>{t("取消")}</PageButton>
        <PageButton primary disabled={saving || stale || index >= 0 && !dirty} onClick={() => {
          if (stale || index >= 0 && !dirty) return;
          setValidationShown(true);
          if (!invalid) void save(next, revision);
        }}><Save size={14} aria-hidden="true" />{t(saving ? "保存规则中…" : "保存规则")}</PageButton>
      </div>
    </div>;
  }
  if (currentDetail) {
    const configurable = currentDetail.kind !== "unknown" && Boolean(expectedRevision);
    return <div className="mg-session-source-rules" ref={detailRef}>
      <PageButton onClick={() => setDetail(null)}><ArrowLeft size={14} aria-hidden="true" />{t("返回来源分组")}</PageButton>
      <SessionSourceDetails group={currentDetail} copied={copied} copyFailed={copyFailed} onCopy={onCopy}
        onRule={configurable ? () => startRule(editIndex(currentDetail), currentDetail) : undefined}
        onRetention={configurable ? () => onRetention(currentDetail) : undefined} />
    </div>;
  }
  return <div className="mg-session-source-rules" ref={listRef}>
    {feedbackBanner}
    <div className="mg-session-source-section-head"><h3>{t("自定义规则")}</h3>
      <PageButton disabled={!expectedRevision} onClick={() => startRule(-1)}><Plus size={14} aria-hidden="true" />{t("添加规则")}</PageButton>
    </div>
    {rules.length ? <ul className="mg-session-source-list">{rules.map((rule, index) =>
      <li key={JSON.stringify([rule.field, rule.value])}>
        <button type="button" className="mg-session-source-list-label" disabled={!expectedRevision}
          onClick={() => startRule(index)}><strong>{rule.label || compactSessionSource(rule.value)}</strong>
          <small>{rule.field === "originator" ? "Originator" : "Source"} · {compactSessionSource(rule.value)} · #{index + 1}</small></button>
        <button type="button" className="mg-icon-button" disabled={!expectedRevision} aria-label={tf("编辑规则 {0}", [index + 1])} title={t("编辑分组规则")} onClick={() => startRule(index)}><Pencil size={15} aria-hidden="true" /></button>
        <button type="button" className="mg-icon-button" disabled={!expectedRevision} aria-label={tf("移除规则 {0}", [index + 1])} title={t("移除规则")} onClick={() => expectedRevision && setRemoving({ index, revision: expectedRevision, rule })}><Trash2 size={15} aria-hidden="true" /></button>
      </li>)}</ul> : <p className="mg-muted">{t("暂无自定义规则，当前按原始来源分组。")}</p>}
    <div className="mg-session-source-section-head"><h3>{t("已识别来源")}</h3><small className="mg-muted">{tf("{0} 个来源组", [sourceGroups.length])}</small></div>
    {sourceGroups.length ? <ul className="mg-session-source-list">{sourceGroups.map((group) => {
      const configurable = group.kind !== "unknown" && Boolean(expectedRevision);
      const caption = captions.get(group.key) ?? "";
      return <li key={group.key}>
        <button type="button" className="mg-session-source-list-label" data-source-key={group.key} onClick={() => showDetail(group)}>
          <strong>{sessionSourceLabel(group)}</strong><small>{caption}</small>
        </button>
        <SessionSourceGroupMenu group={group} caption={caption} onCopy={() => onCopy(`group:${group.key}`, sessionSourceCopyText(group))}
          onDetails={() => showDetail(group)} onRule={configurable ? () => startRule(editIndex(group), group) : undefined}
          onFilter={() => onFilter(group)} onRetention={configurable ? () => onRetention(group) : undefined} />
      </li>;
    })}</ul> : <p className="mg-muted">{t("暂无已识别的来源。")}</p>}
    {removing ? <ManagementDrawer modal="confirm" title={t("移除这条规则？")} onClose={() => setRemoving(null)} closeDisabled={saving} footer={<>
      <PageButton disabled={saving} onClick={() => setRemoving(null)}>{t("取消")}</PageButton>
      <PageButton danger disabled={saving || removing.revision !== expectedRevision} onClick={() => {
        if (removing.revision === expectedRevision) void save(rules.filter((_, index) => index !== removing.index), removing.revision);
      }}>{t(saving ? "保存规则中…" : "移除规则")}</PageButton>
    </>}>
      {removing.rule.label ? <p className="mg-session-source-value">{removing.rule.label}</p> : null}
      <p className="mg-session-source-value"><code>{removing.rule.field === "originator" ? "Originator" : "Source"} = {removing.rule.value}</code></p>
      <p>{t("移除规则会停用已启用的自动清理策略，并移除该规则下的策略。")}</p>
      {removing.revision !== expectedRevision ? <p role="alert">{t("设置版本已变化，草稿无法保存。请重新打开编辑。")}</p> : null}
      {feedbackBanner}
    </ManagementDrawer> : null}
  </div>;
}
