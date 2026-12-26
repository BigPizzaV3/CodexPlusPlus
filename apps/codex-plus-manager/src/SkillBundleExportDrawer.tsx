import { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Upload } from "lucide-react";
import { ManagementDrawer } from "./ManagementPages";
import { t, tf } from "./i18n";
import { skillBundleSelections, type SkillBundleExportGroup } from "./skill-groups";
import { skillAgentLabel, skillAgents, skillCodexStatusError } from "./skill-agent-batch";
import { versionLabel, type LocalSkillVersion } from "./SkillVersionPicker";
import type { Skill } from "./SkillDrawers";
import "./SkillSourceMatchDrawer.css";

type BundleChoice = { root: string; revision: string; agents: string[] };
export type SkillBundleChoices = ReadonlyMap<string, BundleChoice | null>;

export function BundleVersionPicker({ id, agents, choice, busy, onSelect }: {
  id: string; agents: string[]; choice?: BundleChoice | null; busy: boolean;
  onSelect: (choice: BundleChoice | null) => void;
}) {
  const [versions, setVersions] = useState<LocalSkillVersion[] | null>(null);
  const [error, setError] = useState("");
  useEffect(() => {
    let active = true;
    invoke<LocalSkillVersion[]>("list_skill_versions", { id }).then(
      (rows) => {
        if (!active) return;
        setVersions(rows);
        if (!rows.some((version) => version.revision)) onSelect(null);
      },
      (reason) => { if (active) setError(String(reason)); },
    );
    return () => { active = false; };
  }, [id]);
  return <div className="sk-candidates">
    <strong>{id} · {t("选择要导出的版本")}</strong>
    {agents.length > 0 && <small>{tf("导入后，{0} 将使用所选版本。", [agents.map(skillAgentLabel).join(", ")])}</small>}
    {error ? <span className="mg-warning" role="alert">{t(error)}</span> : !versions && <span role="status">{t("加载中…")}</span>}
    {versions?.length === 0 && <span role="status">{t("没有可操作的本地版本。")}</span>}
    {versions?.map(({ root, revision, version, path, repoKey, repoPath, modifiedAtMs, comparisonError }) => <label key={root}>
      <input type="radio" name={`bundle-${id}`} disabled={busy || !revision} checked={choice?.root === root && choice.revision === revision}
        onChange={() => revision && onSelect({ root, revision, agents })}/>
      <span><strong>{versionLabel(root)}{version && ` · ${version}`}</strong><code>{path}</code>
        {modifiedAtMs != null && <small>{new Date(modifiedAtMs).toLocaleString()}</small>}
        {repoKey?.includes("/") && <small>{repoKey} / {repoPath || "/"}</small>}
        {comparisonError && <small className="mg-warning">{t(comparisonError)}</small>}</span>
    </label>)}
    <label><input type="radio" name={`bundle-${id}`} disabled={busy} checked={choice === null} onChange={() => onSelect(null)}/>{t("跳过")}</label>
  </div>;
}

/** 导出 Skill 迁移包（#2852）：勾选要带走的分组，分组名、成员和各 Agent 的启用状态一起写进包里。 */
export function SkillBundleExportDrawer({ groups, skills, busy, onClose, onReload, onExport }: {
  groups: SkillBundleExportGroup[];
  skills: Skill[];
  busy: boolean;
  onClose: () => void;
  onReload: () => Promise<void>;
  onExport: (selected: ReadonlySet<string>, choices: SkillBundleChoices) => void;
}) {
  const [selected, setSelected] = useState<Set<string>>(() => new Set(groups.map((group) => group.key)));
  const [choices, setChoices] = useState<SkillBundleChoices>(new Map());
  const [reload, setReload] = useState(0);
  const [reloading, setReloading] = useState(false);
  const byId = useMemo(() => {
    const installed = new Map<string, Skill[]>();
    for (const skill of skills) {
      if (!skill.installed || skill.bundled) continue;
      const rows = installed.get(skill.id) || [];
      rows.push(skill);
      installed.set(skill.id, rows);
    }
    return installed;
  }, [skills]);
  const selectedSkills = skillBundleSelections(groups, selected).skills;
  const confirmed = new Map<string, BundleChoice | null>();
  let unresolved = false;
  const issues = selectedSkills.map(({ id }) => {
    const rows = byId.get(id) || [];
    const error = rows.map(skillCodexStatusError).find(Boolean);
    if (error) {
      confirmed.set(id, null);
      return <div key={id} className="sk-candidates mg-warning" role="alert">
        <strong>{id} · {t("Codex 状态未知")} · {t("已跳过")}</strong><small>{t(error)}</small>
      </div>;
    }
    if (!rows.some((row) => row.conflictKind === "different-copies" || (row.conflict && row.conflictKind !== "equal-independent")
      || ["different", "needs-sync", "unknown"].includes(row.managedSourceStatus || ""))) return null;
    const agents = [...new Set(rows.flatMap(skillAgents))];
    const choice = choices.get(id);
    if (choice === null || (choice && choice.agents.length === agents.length && choice.agents.every(agent => agents.includes(agent)))) {
      confirmed.set(id, choice);
    } else {
      unresolved = true;
    }
    return <BundleVersionPicker key={`${reload}-${id}`} id={id} agents={agents} busy={busy || reloading} choice={confirmed.get(id)}
      onSelect={(value) => setChoices((old) => new Map(old).set(id, value))} />;
  }).filter(Boolean);
  const count = selectedSkills.length - [...confirmed.values()].filter((choice) => choice === null).length;
  const refresh = async () => {
    setReloading(true);
    try {
      await onReload();
      setChoices(new Map());
      setReload((value) => value + 1);
    } finally { setReloading(false); }
  };
  const allSelected = groups.length > 0 && groups.every((group) => selected.has(group.key));
  const selectGroups = (next: Set<string>) => {
    setSelected(next);
    const ids = new Set(skillBundleSelections(groups, next).skills.map(({ id }) => id));
    setChoices((old) => new Map([...old].filter(([id]) => ids.has(id))));
  };
  const toggle = (key: string) => {
    const next = new Set(selected);
    if (!next.delete(key)) next.add(key);
    selectGroups(next);
  };
  return <ManagementDrawer title={t("导出 Skill 迁移包")} closeDisabled={busy} dismissOnBackdrop={false} onClose={busy ? () => {} : onClose}
    footer={<>
      <button type="button" className="cx-secondary" disabled={busy || reloading || !groups.length}
        onClick={() => selectGroups(allSelected ? new Set() : new Set(groups.map((group) => group.key)))}>{allSelected ? t("全不选") : t("全选")}</button>
      <button type="button" className="cx-secondary" disabled={busy || reloading} aria-busy={reloading} onClick={() => void refresh()}>{t("重新读取")}</button>
      <button type="button" className="cx-secondary" disabled={busy} onClick={onClose}>{t("取消")}</button>
      <button type="button" className="cx-primary" disabled={busy || reloading || unresolved || !count} onClick={() => onExport(selected, confirmed)}><Upload size={14}/>{tf("导出 {0} 个 Skill…", [count])}</button>
    </>}>
    <p className="mg-muted">{t("选中分组里已安装的 Skill 会连同文件、分组和各 Agent 的启用状态打成一个 zip；在另一台电脑的 Skills 页用「导入迁移包」恢复。内置 Skill 不导出。")}</p>
    {!groups.length && <p className="mg-muted" role="status">{t("没有可导出的 Skill。")}</p>}
    <div className="mg-source-list mg-bundle-list">
      {groups.map((group) => <div className="mg-source-row mg-bundle-row" key={group.key}>
        <label>
          <input type="checkbox" checked={selected.has(group.key)} disabled={busy || reloading} onChange={() => toggle(group.key)} />
          <span><strong>{group.label}</strong><small>{tf("{0} 个 Skill", [group.ids.length])}</small></span>
        </label>
      </div>)}
    </div>
    {issues.length > 0 && <div className="mg-source-list mg-bundle-list">{issues}</div>}
  </ManagementDrawer>;
}
