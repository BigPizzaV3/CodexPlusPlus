import { useId, useRef, useState } from "react";
import { Plus, Save, Trash2 } from "lucide-react";
import { AppSelect } from "./AppSelect";
import { ManagementDrawer, PageButton } from "./ManagementPages";
import { CxBanner } from "./cx-layout";
import { findEnhancementDataSetting } from "./enhancement-catalog";
import { t, tf } from "./i18n";
import { isSuccessStatus } from "./app-shared";
import type { SaveSessionSourceRulesResult } from "./app-types";
import { sessionSourceSuggestions, validateSessionSourceRules, type ManagedSession, type SessionSourceGroupSummary, type SessionSourceRule, type SessionSourceRuleField } from "./management-model";

export function SessionSourceRulesDrawer({ rules, expectedRevision, sessions, sourceGroups, onSave, onClose, onSaved }: {
  rules: SessionSourceRule[];
  expectedRevision: string;
  sessions: ManagedSession[];
  sourceGroups: SessionSourceGroupSummary[];
  onSave: (rules: SessionSourceRule[], expectedRevision: string) => Promise<SaveSessionSourceRulesResult | null>;
  onClose: () => void;
  onSaved: () => void;
}) {
  const setting = findEnhancementDataSetting("sessionSourceRules");
  const namespace = useId();
  const [draft, setDraft] = useState(() => rules.map((rule, id) => ({ id, rule: { ...rule } })));
  const baseRevision = useRef(expectedRevision);
  const nextId = useRef(rules.length);
  const savePending = useRef(false);
  const [saving, setSaving] = useState(false);
  const [validationShown, setValidationShown] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const draftRules = draft.map(({ rule }) => rule);
  const invalid = validateSessionSourceRules(draftRules);
  const suggestions = {
    originator: sessionSourceSuggestions("originator", sourceGroups, sessions),
    source: sessionSourceSuggestions("source", sourceGroups, sessions),
  };
  const fields: { value: SessionSourceRuleField; label: string }[] = [
    { value: "originator", label: "Originator" }, { value: "source", label: "Source" },
  ];
  const update = (id: number, patch: Partial<SessionSourceRule>) => {
    setDraft((current) => current.map((row) => row.id === id ? { ...row, rule: { ...row.rule, ...patch } } : row));
  };
  const add = () => {
    const id = nextId.current++;
    setDraft((current) => [...current, { id, rule: { field: "originator", value: "", label: "" } }]);
  };
  const save = async () => {
    if (savePending.current) return;
    setValidationShown(true);
    setSaveError(null);
    if (invalid) return;
    savePending.current = true;
    setSaving(true);
    let result: SaveSessionSourceRulesResult | null = null;
    try {
      result = await onSave(draftRules, baseRevision.current);
    } catch {
      result = null;
    } finally {
      savePending.current = false;
      setSaving(false);
      if (!result || !isSuccessStatus(result.status)) setSaveError(result?.message || t("未能保存规则，草稿仍保留。"));
    }
    if (result && isSuccessStatus(result.status)) onSaved();
  };
  return <ManagementDrawer title={t(setting?.title ?? "会话来源分组规则")} onClose={onClose} closeDisabled={saving} dismissOnBackdrop={false} footer={<>
    <PageButton className="cx-secondary" disabled={saving} onClick={onClose}>{t("取消")}</PageButton>
    <PageButton className="cx-primary" disabled={saving} onClick={() => void save()}><Save size={14} aria-hidden="true" />{saving ? t("保存规则中…") : t("保存规则")}</PageButton>
  </>}>
    <div className="mg-session-source-rules" aria-busy={saving}>
      {setting?.description ? <p className="mg-muted">{t(setting.description)}</p> : null}
      {saveError ? <div role="alert"><CxBanner tone="warn" title={t("会话来源规则保存失败")} detail={saveError} /></div> : null}
      {draft.map(({ id, rule }, index) => {
        const valueId = `${namespace}-source-${id}`;
        const error = validationShown && invalid?.index === index
          ? invalid.reason === "blank" ? t("匹配原值不能为空。") : t("不能重复匹配同一字段的同一原值。")
          : null;
        return <fieldset className="mg-session-source-rule" key={id} disabled={saving}>
          <legend>{tf("规则 {0}", [index + 1])}</legend>
          <div className="mg-field">
            <span>{t("匹配字段")}</span>
            <AppSelect ariaLabel={t("匹配字段")} value={rule.field} options={fields} disabled={saving} onChange={(field) => update(id, { field })} />
          </div>
          <label className="mg-field" htmlFor={valueId}>
            <span>{t("匹配原值")}</span>
            <textarea id={valueId} rows={2} value={rule.value} aria-invalid={Boolean(error)} aria-describedby={error ? `${valueId}-error` : undefined} onChange={(event) => update(id, { value: event.currentTarget.value })} />
          </label>
          {error ? <p id={`${valueId}-error`} role="alert" className="mg-session-source-error">{error}</p> : null}
          {suggestions[rule.field].length ? <AppSelect value="" placeholder={t("选择已见原值…")} ariaLabel={t("选择已见原值…")} disabled={saving}
            options={suggestions[rule.field].map((value) => ({ value, label: <span className="mg-session-source-value">{value}</span>, title: value }))}
            onChange={(value) => update(id, { value })} /> : null}
          <label className="mg-field"><span>{t("显示名称（可选）")}</span><input value={rule.label} onChange={(event) => update(id, { label: event.currentTarget.value })} /></label>
          <PageButton className="cx-secondary" disabled={saving} aria-label={tf("移除规则 {0}", [index + 1])} onClick={() => setDraft((current) => current.filter((row) => row.id !== id))}><Trash2 size={14} aria-hidden="true" />{t("移除规则")}</PageButton>
        </fieldset>;
      })}
      <PageButton className="cx-secondary" disabled={saving} onClick={add}><Plus size={14} aria-hidden="true" />{t("添加规则")}</PageButton>
    </div>
  </ManagementDrawer>;
}
