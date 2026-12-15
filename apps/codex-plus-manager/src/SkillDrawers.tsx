/** Skills 页的抽屉与共用的类型、工具函数：仓库管理、备份列表、Skill 详情。页面本身在 SkillsPage.tsx。 */
import { useDeferredValue, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Archive, ChevronDown, ChevronUp, CloudDownload, Edit3, ExternalLink, FolderOpen, GitBranch, HardDrive, History, Plus, RefreshCw, Search, Trash2, X } from "lucide-react";
import { invoke } from "@tauri-apps/api/core";
import { t, tf } from "./i18n";
import { appConfirm } from "./app-dialog";
import { matchesManagementQuery, skillRepoKey } from "./management-model";
import { Field, ManagementDrawer, PageButton as Button, SearchBox } from "./ManagementPages";
import "./ManagementPages.css";
import { parseSkillRepository } from "./skill-repository";
import { SkillListViewport } from "./SkillListViewport";
import { skillIdentityKey, type SkillBundleSkill } from "./skill-groups";
import type { SkillBatchRegistry } from "./skill-agent-batch";
import type { InstallerState } from "./SkillInstaller";
import { SkillBackupUsage } from "./SkillBackupUsage";
import { SkillFileTimes } from "./SkillFileTimes";
import { backupDate, compareSkillVersions, confirmSeparate, confirmUnify, revisionsOf, versionLabel, type LocalSkillVersion } from "./SkillVersionPicker";
import { AgentGlyph } from "./hub-shared";
import "./SkillDetail.css";

export type Result = { status: string; message: string };
export type Notify = (title: string, message: string, status?: "ok" | "failed" | "pending") => Promise<void>;
export type SkillLocation = { manifestPath: string; rootKind: string; managed: boolean; enabled: boolean; statusError?: string | null; originalPath?: string | null; selectable?: boolean;
  associationPath?: string | null; repoKey?: string; repoPath?: string; contentHash?: string; remoteHash?: string; updateAvailable?: boolean; updateOwner?: string };
export type SkillMatchContext = { agentLabel?: string; currentRepoKey?: string; currentRepoPath?: string; searchAll?: boolean };
export type Skill = { id: string; name: string; description: string; repoKey: string; repoPath?: string; displayGroupRepoKey?: string | null; installed: boolean; enabled: boolean; bundled: boolean; updateAvailable: boolean;
  contentHash?: string; remoteHash?: string;
  /** 已经启用到哪些 Agent（codex / claude / grok）。 */
  agents?: string[];
  /** Codex++ 的受控源里有它；只在某个 Agent 自己目录里的 Skill 为 false。 */
  managed?: boolean;
  managedSourceDir?: string | null;
  managedSourceStatus?: "stored" | "referenced" | "matching" | "different" | "needs-sync" | "unknown" | null;
  managedSourceError?: string | null;
  sourceVerified?: boolean;
  installChannel?: string;
  originalDir?: string | null;
  updateOwner?: string;
  instanceKey?: string;
  conflict?: string | null;
  conflictKind?: "independent" | "equal-independent" | "managed-modified" | "different-copies" | null;
  safeDisableAgents?: string[];
  safeToggleAgents?: string[];
  locations?: SkillLocation[];
  displayInstances?: Skill[] };
export type Repo = { owner: string; name: string; branch: string; subdir: string; enabled: boolean };
export type SkillBackup = { id: string; skillId: string; name: string; version?: string | null; backedUpAt: string; backupPath?: string | null; restorePath?: string | null; purpose?: string | null; missing?: boolean; restoreBlockedReason?: string | null; deleteWarning?: string | null };
export type SkillPayload = Result & { skills: Skill[]; inventoryOk: boolean; overviewOnly?: boolean; scopedId?: string; repos: Repo[]; repositorySkills: Skill[]; repoCounts: Record<string, number>; repoErrors: string[]; skillsDir: string; codexSkillsDir: string; sharedSkillsDir?: string; agentSkillsDirs?: Record<string, string>; backups?: SkillBackup[]; backupsOk: boolean };
export type RepoInspection = Result & { repo: Repo; skills: Skill[]; skillCount: number };
export type SourceApplyResult = SkillPayload & { applied: Array<{ localId: string; fromRepoKey: string; toRepoKey: string; localPath?: string | null }> };
export type SkillBundleImportResult = SkillPayload & { bundle?: { groups: string[]; skills: SkillBundleSkill[] } };
export const ok = (r: Result) => r.status === "ok";
export function repoFromKey(key: string | null): Repo | null {
  const match = key?.match(/^([^/]+)\/([^@]+)@([^:]+)(?::(.*))?$/);
  return match ? { owner: match[1], name: match[2], branch: match[3], subdir: match[4] || "", enabled: false } : null;
}
export function parseRepoInput(value: string, current: Repo): Repo | null {
  const parsed = parseSkillRepository(value);
  return parsed ? { ...parsed, enabled: current.enabled } : null;
}
/** 后端 `LOCAL_IMPORT_REPO_KEY`：从本地目录导入的 Skill（#511）。 */
export const LOCAL_IMPORT_REPO_KEY = "local";
export function sourceLabel(skill: Skill) { if (skill.displayInstances) return t("多个 Agent 安装"); if (skill.bundled) return t("内置"); if (skill.repoKey === "cc-switch" || !skill.repoKey) return t("本地"); if (skill.repoKey === LOCAL_IMPORT_REPO_KEY) return t("本地导入"); return skill.repoKey.split("@", 1)[0]; }
export function skillChannelLabel(skill: Skill) {
  return skill.installChannel === "cc-switch" || (skill.repoKey === "cc-switch" && skill.sourceVerified)
    ? "cc-switch" : skill.installChannel === "github" ? "GitHub" : skill.installChannel === "system" ? t("内置") : skill.installChannel === "local" || skill.repoKey === "cc-switch" ? t("本地安装") : t("未记录");
}
export function repoUrl(skill: Skill) {
  if (!skill.repoKey || skill.repoKey === "cc-switch" || skill.repoKey === LOCAL_IMPORT_REPO_KEY) return "";
  const parts = skill.repoKey.split("@")[0].split("/");
  if (parts.length < 2) return "";
  return `https://github.com/${parts.join("/")}${skill.repoPath ? `/tree/${skill.repoKey.split("@")[1]?.split(":")[0] || "main"}/${skill.repoPath}` : ""}`;
}
/** 粘贴 GitHub 仓库地址再按按钮（或回车）：仓库管理和来源匹配共用这一个输入。 */
export function SkillRepoUrlInput({ value, onChange, onSubmit, disabled, busy, icon, buttonLabel, busyLabel, label = t("仓库地址"), className = "" }: {
  value: string; onChange: (value: string) => void; onSubmit: () => void; disabled?: boolean; busy?: boolean;
  icon: ReactNode; buttonLabel: string; busyLabel: string; label?: string; className?: string;
}) {
  return <div className={`mg-repo-quick ${className}`.trim()}>
    <input disabled={disabled} value={value} aria-label={label} placeholder="https://github.com/owner/repo"
      onChange={(event) => onChange(event.currentTarget.value)}
      onKeyDown={(event) => { if (event.key === "Enter" && value.trim() && !disabled) { event.preventDefault(); onSubmit(); } }} />
    <Button onClick={onSubmit} disabled={disabled || !value.trim()}>{icon}{busy ? busyLabel : buttonLabel}</Button>
  </div>;
}
export function SkillRepoDrawer({ repos, catalog, counts, initialKey, busy, updates, conflictIds, onClose, onSave, onDelete, onInspect, onOpenUrl, onOpenSkill, onRun }: {
  repos: Repo[]; catalog: Skill[]; counts: Record<string, number>; initialKey: string | null; busy: boolean; onClose: () => void;
  onSave: (repo: Repo, previousKey?: string) => Promise<Repo | null>; onDelete: (repo: Repo) => void;
  onInspect: (repo: Repo) => Promise<RepoInspection>; onOpenUrl: (url: string) => void;
  conflictIds: Set<string>;
  updates: ReturnType<SkillBatchRegistry["getUpdates"]>; onOpenSkill: (skill: Skill) => void; onRun: (command: "install_skill", args: { repoKey: string; id: string }) => void;
}) {
  const [draft, setDraft] = useState<Repo>({ owner: "", name: "", branch: "main", subdir: "", enabled: true });
  const [input, setInput] = useState("");
  const [parseError, setParseError] = useState("");
  const [editing, setEditing] = useState<Repo | null>(null);
  const [selected, setSelected] = useState<Repo | null>(() => repos.find((r) => skillRepoKey(r) === initialKey) || repoFromKey(initialKey) || repos[0] || null);
  const [preview, setPreview] = useState<RepoInspection | null>(null);
  const [formOpen, setFormOpen] = useState(false);
  const editorRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (formOpen) editorRef.current?.querySelector<HTMLInputElement>("input")?.focus({ preventScroll: true });
  }, [formOpen, editing]);
  const [query, setQuery] = useState("");
  const [scanning, setScanning] = useState(false);
  const scanRequest = useRef(0);
  useEffect(() => () => { scanRequest.current++; }, []);
  const [feedback, setFeedback] = useState("");
  const cancelScan = () => { scanRequest.current++; setScanning(false); };
  const set = (v: Partial<Repo>) => setDraft((old) => ({ ...old, ...v }));
  const inspect = async (repo: Repo, updateDraft = false) => {
    const request = ++scanRequest.current;
    setScanning(true); setFeedback(""); setSelected(repo); setPreview(null); setQuery("");
    try {
      const result = await onInspect(repo);
      if (request !== scanRequest.current) return;
      if (ok(result)) {
        setSelected(result.repo); setPreview(result); setFeedback(result.message);
        if (updateDraft) setDraft(result.repo);
      } else setFeedback(result.message);
    } catch (e) { if (request === scanRequest.current) setFeedback(String(e)); }
    finally { if (request === scanRequest.current) setScanning(false); }
  };
  const parse = async () => {
    const parsed = parseRepoInput(input, draft);
    if (parsed) { setDraft(parsed); setParseError(""); await inspect(parsed, true); }
    else setParseError(t("无法识别仓库地址，请输入 GitHub 链接或 owner/repo。"));
  };
  const view = (repo: Repo) => {
    cancelScan();
    setSelected(repo); setPreview(null); setFeedback(""); setQuery("");
    if (counts[skillRepoKey(repo)] === undefined) void inspect(repo);
  };
  useEffect(() => { if (selected && counts[skillRepoKey(selected)] === undefined) void inspect(selected); }, []);
  useEffect(() => { if (!selected && repos[0]) view(repos[0]); }, [repos, selected]);
  const edit = (repo: Repo) => { setFormOpen(true); setEditing(repo); setDraft(repo); setInput(`https://github.com/${repo.owner}/${repo.name}/tree/${repo.branch}${repo.subdir ? `/${repo.subdir}` : ""}`); view(repo); };
  const save = async () => {
    const request = ++scanRequest.current;
    setScanning(false);
    if (await onSave(draft, editing ? skillRepoKey(editing) : undefined) && request === scanRequest.current) {
      setSelected(draft); setPreview(null); setFeedback(""); setFormOpen(false);
      setEditing(null);
      setDraft({ owner: "", name: "", branch: "main", subdir: "", enabled: true });
      setInput("");
      setParseError("");
    }
  };
  const active = repos.find((r) => selected && skillRepoKey(r) === skillRepoKey(selected))
    || repos.find((r) => selected && r.owner === selected.owner && r.name === selected.name && r.subdir === selected.subdir)
    || selected;
  const savedCatalog = active && counts[skillRepoKey(active)] !== undefined;
  const activeKey = active ? skillRepoKey(active) : "";
  const skills = useMemo(() => savedCatalog ? catalog.filter((s) => s.repoKey === activeKey) : preview?.skills || [], [savedCatalog, catalog, activeKey, preview]);
  const count = preview?.skillCount ?? (active ? counts[skillRepoKey(active)] : undefined);
  const deferredQuery = useDeferredValue(query);
  const filtered = useMemo(() => skills.filter((s) => matchesManagementQuery([s.id, s.name, s.description, s.repoPath || ""], deferredQuery)), [skills, deferredQuery]);
  const locked = busy || scanning;
  const openAddForm = () => {
    cancelScan();
    setEditing(null);
    setFormOpen(true);
    setInput("");
    setParseError("");
    setDraft({ owner: "", name: "", branch: "main", subdir: "", enabled: true });
  };
  return <ManagementDrawer modal="workspace" closeDisabled={busy} dismissOnBackdrop={false} title={t("管理 Skills 仓库")} onClose={onClose}>
    <div className="mg-repo-workspace" data-editing={formOpen}><aside className="mg-repo-sidebar">
    <div className="mg-repo-manager"><div className="mg-repo-manager-head"><strong>{t("已添加仓库")} <span className="mg-repo-total">{repos.length}</span></strong><button className="mg-icon-button" title={t("添加仓库")} aria-label={t("添加仓库")} onClick={openAddForm}><Plus size={16}/></button></div>
      {!repos.length && <p className="mg-muted">{t("还没有添加仓库。")}</p>}
      {repos.map((repo) => <div className="mg-repo-row" data-selected={active && skillRepoKey(active) === skillRepoKey(repo)} key={skillRepoKey(repo)}>
        <button type="button" className="mg-repo-select" onClick={() => view(repo)}><strong title={`${repo.owner}/${repo.name}`}>{repo.owner}/{repo.name}</strong><small title={`${repo.branch}${repo.subdir ? ` · ${repo.subdir}` : ""}`}>{repo.branch}{repo.subdir ? ` · ${repo.subdir}` : ""}<span>{counts[skillRepoKey(repo)] === undefined ? t("待扫描") : `${counts[skillRepoKey(repo)]} Skills`}{!repo.enabled ? ` · ${t("已停用")}` : ""}</span></small></button>
        <div className="mg-repo-row-actions"><button className={"mg-switch " + (repo.enabled ? "is-on" : "")} type="button" role="switch" aria-checked={repo.enabled} disabled={busy} aria-label={`${repo.owner}/${repo.name} ${t("启用仓库")}`} onClick={() => void onSave({ ...repo, enabled: !repo.enabled })}><span /></button>
        <button type="button" className="mg-icon-button" title={t("编辑仓库")} aria-label={`${t("编辑仓库")} ${repo.owner}/${repo.name}`} onClick={() => edit(repo)}><Edit3 size={14}/></button>
        <button className="mg-icon-button" title={t("删除仓库")} aria-label={`${t("删除仓库")} ${repo.owner}/${repo.name}`} disabled={busy} onClick={() => void (async () => {
          if (!(await appConfirm(tf("删除仓库「{0}/{1}」？已安装的 Skill 不会被删除。", [repo.owner, repo.name]), { title: t("删除仓库"), confirmText: t("删除"), danger: true }))) return;
          cancelScan();
          onDelete(repo);
          if (active && skillRepoKey(active) === skillRepoKey(repo)) {
            setSelected(repos.find((r) => skillRepoKey(r) !== skillRepoKey(repo)) || null);
            setPreview(null);
          }
        })()}><Trash2 size={14}/></button></div></div>)}
    </div>

    </aside><section className="mg-repo-browser">
      {active ? <>
        <div className="mg-repo-detail-head"><h3>{active.owner}/{active.name}</h3><div className="mg-row-actions"><Button disabled={locked} onClick={() => void inspect(active)}><RefreshCw size={14}/>{t("刷新仓库")}</Button><Button onClick={() => onOpenUrl(`https://github.com/${active.owner}/${active.name}`)}><ExternalLink size={14}/>GitHub</Button></div></div>
        <dl className="mg-detail"><dt>{t("分支")}</dt><dd>{active.branch}</dd><dt>{t("子目录")}</dt><dd>{active.subdir || "/"}</dd><dt>{t("Skill 数量")}</dt><dd className="mg-repo-count">{scanning ? t("正在扫描…") : count === undefined ? t("尚未扫描") : `${count} Skills`}</dd></dl>
        {feedback && <p className="mg-notice" role="status">{feedback}</p>}
        {count === 0 && <p className="mg-muted">{t("当前分支和目录中没有 SKILL.md。")}</p>}
        <SearchBox value={query} onChange={setQuery} placeholder={t("搜索此仓库的 Skills")} />
        <SkillListViewport className="mg-repo-results" items={filtered} rowHeight={64} resetKey={`${activeKey}:${deferredQuery}`} busy={scanning}
          empty={<p className="mg-muted" role="status">{scanning ? t("正在扫描…") : count ? t("没有匹配的 Skill") : t("暂无 Skills")}</p>}
          renderRow={(s) => {
            const pending = updates.find((item) => item.id === s.id);
            const state = pending && pending.repoKey !== s.repoKey ? t("同 ID 操作中") : pending ? t(pending.state === "running" ? "安装中" : "排队中") : t("安装");
            return <div className="mg-repo-skill" key={skillIdentityKey(s)}><button type="button" className="mg-skill-name" onClick={() => onOpenSkill(s)}><strong>{s.name || s.id}</strong><small title={s.description}>{s.description || s.repoPath}</small></button><div className="mg-repo-skill-actions"><Button onClick={() => onOpenSkill(s)}>{t("详情")}</Button><div className="mg-repo-install-slot">{repos.some((r) => skillRepoKey(r) === s.repoKey) && (s.installed ? <span className="mg-repo-install-state">{t("已安装")}</span> : <span title={conflictIds.has(s.id) ? t("同名内容存在冲突") : pending ? state : undefined}><Button primary disabled={Boolean(pending) || conflictIds.has(s.id)} onClick={() => onRun("install_skill", { repoKey: s.repoKey, id: s.id })}>{state}</Button></span>)}</div></div></div>;
          }} />
      </> : <div className="mg-repo-empty"><p className="mg-muted">{t("还没有添加仓库。")}</p><Button primary onClick={openAddForm}><Plus size={14}/>{t("添加仓库")}</Button></div>}
    </section>
    {formOpen && <div className="mg-repo-form" ref={editorRef} role="region" aria-label={editing ? t("编辑仓库") : t("添加仓库")}
      onKeyDown={(event) => { if (event.key === "Escape") { event.stopPropagation(); event.preventDefault(); cancelScan(); setFormOpen(false); } }}>
      <div className="mg-repo-manager-head">
        <h3><Edit3 size={15}/>{editing ? t("编辑仓库") : t("添加仓库")}</h3>
        <button className="mg-icon-button" title={t("取消编辑")} aria-label={t("取消编辑")} onClick={() => { cancelScan(); setFormOpen(false); }}><X size={14}/></button>
      </div>
      <div className="mg-repo-form-content">
        <SkillRepoUrlInput value={input} onChange={(value) => { setInput(value); setParseError(""); }} onSubmit={() => void parse()}
          disabled={locked} busy={scanning} icon={<Search size={14}/>} buttonLabel={t("解析")} busyLabel={t("解析中…")} />
        {parseError && <p className="mg-form-error">{parseError}</p>}
        <fieldset disabled={locked} className="mg-form-grid">
          <Field label={t("所有者")}><input value={draft.owner} onChange={(e) => set({ owner: e.target.value })} /></Field>
          <Field label={t("仓库名")}><input value={draft.name} onChange={(e) => set({ name: e.target.value })} /></Field>
          <Field label={t("分支")}><input value={draft.branch} onChange={(e) => set({ branch: e.target.value })} /></Field>
          <Field label={t("子目录")}><input value={draft.subdir} onChange={(e) => set({ subdir: e.target.value })} placeholder={t("可选")} /></Field>
        </fieldset>
      </div>
      <div className="mg-repo-form-footer">
        <label className="mg-check-line"><input type="checkbox" disabled={locked} checked={draft.enabled} onChange={(e) => set({ enabled: e.target.checked })}/>{t("启用仓库")}</label>
        <div className="mg-row-actions">
          <Button disabled={locked || !draft.owner.trim() || !draft.name.trim()} onClick={() => void inspect(draft, true)}>{t("检查仓库")}</Button>
          <Button primary disabled={locked || !draft.owner.trim() || !draft.name.trim()} onClick={() => void save()}>{editing ? t("保存修改") : t("添加仓库")}</Button>
        </div>
      </div>
    </div>}
    </div>
  </ManagementDrawer>;
}
type BackupActions = {
  backups: SkillBackup[]; busy: boolean; onRestore: (backup: SkillBackup) => void;
  onDelete: (backup: SkillBackup) => void; onExport: (backup: SkillBackup) => void; onRestoreTo: (backup: SkillBackup) => void;
};
export function SkillBackupList({ backups, busy, onRestore, onDelete, onExport, onRestoreTo }: BackupActions) {
  const purposes: Record<string, string> = {
    snapshot: t("手动备份"), "before-sync": t("同步前备份"), "before-restore": t("恢复前备份"),
    duplicate: t("重复副本归档"), "managed-source": t("受控源归档"), disabled: t("停用副本备份"),
    update: t("更新前备份"), "local-version": t("卸载前备份"), installer: t("联合更新前备份"),
  };
  return <div className="sk-backups">{backups.map((backup) => <article key={backup.id}>
    <div className="sk-backup-summary">
      <div><strong>{backup.name || backup.skillId}</strong> {backup.version && <span>{backup.version}</span>}
        <small><time>{backupDate(backup.backedUpAt)}</time> · {purposes[backup.purpose || ""] || t("技能备份")}</small></div>
      <div className="sk-actions">
        <Button disabled={busy || !!backup.missing} onClick={() => onRestoreTo(backup)}>{t("恢复到…")}</Button>
        <button type="button" className="mg-icon-button" disabled={busy || !!backup.missing} title={t("备份另存为")} aria-label={t("备份另存为")} onClick={() => onExport(backup)}><FolderOpen size={15}/></button>
        <button type="button" className="mg-icon-button sk-danger" disabled={busy} title={t(backup.missing ? "清除记录" : "删除备份")} aria-label={`${t(backup.missing ? "清除记录" : "删除备份")} ${backup.name || backup.skillId}`} onClick={() => onDelete(backup)}><Trash2 size={15}/></button>
      </div>
    </div>
    {backup.restorePath && <small className="sk-path">{backup.restorePath}</small>}
    {backup.missing && <small className="mg-warning">{t("备份文件已丢失")}</small>}
    {backup.restoreBlockedReason && <small className="mg-warning">{backup.restoreBlockedReason}</small>}
    <details><summary>{t("备份详情")}</summary>
      <small>{tf("备份位置：{0}", [backup.backupPath || t("未知")])}</small>
      <small>{tf("恢复位置：{0}", [backup.restorePath || t("未记录")])}</small>
      {!backup.missing && <SkillFileTimes id={backup.skillId} backupId={backup.id}/>}
      {!["snapshot", "before-sync", "before-restore", "installer"].includes(backup.purpose || "") && <Button disabled={busy || !!backup.missing || !!backup.restoreBlockedReason} onClick={() => onRestore(backup)}>{t(backup.purpose === "update" ? "整组恢复到原位置" : "恢复到原位置")}</Button>}
    </details>
  </article>)}</div>;
}
export function SkillBackupsDrawer({ backups, busy, onClose, ...actions }: BackupActions & { onClose: () => void }) {
  const [query, setQuery] = useState("");
  const filtered = backups.filter(b => matchesManagementQuery([b.name, b.skillId, b.version || "", b.restorePath || ""], query));
  return <ManagementDrawer title={t("Skill 备份")} dismissOnBackdrop={false} onClose={onClose}>
    <SkillBackupUsage backupRevision={JSON.stringify(backups.map((backup) => [backup.id, !!backup.missing]))}/>
    {!!backups.length && <SearchBox value={query} onChange={setQuery} placeholder={t("搜索名称、版本或原路径")} />}
    {filtered.length ? <SkillBackupList backups={filtered} busy={busy} {...actions}/> : <p className="mg-muted">{t(query ? "没有匹配的备份" : "暂无 Skill 备份。")}</p>}
  </ManagementDrawer>;
}
function SkillIntroduction({ text }: { text: string }) {
  const ref = useRef<HTMLParagraphElement>(null);
  const [expanded, setExpanded] = useState(false);
  const [clipped, setClipped] = useState(false);
  useEffect(() => {
    const node = ref.current!;
    const observer = new ResizeObserver(() => { if (!expanded) setClipped(node.scrollHeight > node.clientHeight + 1); });
    observer.observe(node);
    return () => observer.disconnect();
  }, [text, expanded]);
  return <div className="sk-intro">
    <p ref={ref} data-expanded={expanded}>{text}</p>
    {clipped && <button className="mg-link-button" type="button" aria-expanded={expanded} onClick={() => setExpanded(!expanded)}>
      {expanded ? <ChevronUp size={14}/> : <ChevronDown size={14}/>}{t(expanded ? "收起介绍" : "展开介绍")}
    </button>}
  </div>;
}

function useSkillVersions(skill: Skill, localRevision: number, verifying: boolean) {
  const [versions, setVersions] = useState<LocalSkillVersion[]>([]);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(true);
  useEffect(() => {
    if (!skill.installed || skill.bundled || verifying) return;
    let active = true;
    setLoading(true);
    invoke<LocalSkillVersion[]>("list_skill_versions", { id: skill.id }).then(rows => {
      if (active) { setVersions(rows); setError(""); }
    }, reason => { if (active) setError(String(reason)); }).finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, [skill.id, skill.installed, skill.bundled, localRevision, verifying]);
  return { versions, error, loading };
}

export type DetailTab = "versions" | "updates" | "backups";
/**
 * Skill 详情是这个 Skill 的操作中心：概览（来源、介绍）、安装位置（各 Agent 的路径和关联）、备份、更新。
 * 从这里打开的关联来源、更新预览、仓库、受控源抽屉关上后会回到这里（由页面负责）。
 */
export function SkillDetailDrawer({ skill, localRevision, backups, busy, verifying = false, installer, onInstaller, onClose, onOpenUrl, onOpenRepo, onMatch, onRestore, onRestoreTo, onDeleteBackup, onUpdate, onManageSource, onExport, onArchive, onLocal, tab, onTab, onRefresh, onResolve, onRun }: {
  installer?: InstallerState; onInstaller: () => void;
  skill: Skill; localRevision: number; verifying?: boolean; tab: DetailTab; onTab: (tab: DetailTab) => void;
  onRefresh: () => void; onResolve: () => void; onRun: (action: Record<string, unknown>) => Promise<boolean>;
  onLocal: () => void; onArchive: () => void; onExport: (backup: SkillBackup) => void;
  backups: SkillBackup[]; busy: boolean; onClose: () => void; onOpenUrl: (url: string) => void;
  onOpenRepo: (key: string) => void; onMatch: (localPath?: string, context?: SkillMatchContext) => void; onRestore: (backup: SkillBackup) => void; onRestoreTo: (backup: SkillBackup) => void; onDeleteBackup: (backup: SkillBackup) => void; onUpdate: (repoKey: string, localPath?: string) => void; onManageSource: () => void;
}) {
  const { versions, error, loading } = useSkillVersions(skill, localRevision, verifying);
  const active = useRef(true);
  useEffect(() => {
    active.current = true;
    return () => { active.current = false; };
  }, []);
  const local = skill.installed && !skill.bundled;
  const unified = versions[0]?.managementMode === "unified";
  const { different, differentSources, sameNumber, single } = compareSkillVersions(versions);
  const incomplete = !!error || versions.some(v => v.comparisonError);
  const locked = busy || loading || !!error || verifying;
  const changed = different || differentSources || (unified && !versions[0].defaultUnified && versions.some(v => !v.baseline));
  const sourceLocked = locked || (unified && (changed || incomplete));
  const separate = versions[0]?.managementMode === "independent";
  const locations = skill.locations || [];
  const linkedSource = skill.managedSourceDir;
  const latest = Math.max(...versions.map(v => v.modifiedAtMs ?? 0));
  type Origin = { path: string; repoKey: string; repoPath: string; roots: string[]; owner?: string; available: boolean };
  const sources = new Map<string, Origin>();
  for (const location of locations) {
    const path = location.selectable && location.originalPath ? location.originalPath : location.associationPath;
    if (!path) continue;
    const instance = skill.displayInstances?.find(item => item.locations?.some(loc => loc.manifestPath === location.manifestPath))
      || (!skill.displayInstances ? skill : undefined);
    // 多位置时，只沿同一原件或工作源继承绑定，不能用另一份安装的仓库兜底。
    const owner = instance && (instance.originalDir === path || instance.managedSourceDir === path ||
      instance.locations?.every(loc => (loc.originalPath || loc.associationPath) === path)) ? instance : undefined;
    const key = location.repoKey || owner?.repoKey || "";
    const source = sources.get(path);
    if (source) {
      source.roots.push(location.rootKind);
      source.available ||= !!location.updateAvailable;
      continue;
    }
    sources.set(path, { path, repoKey: key, repoPath: location.repoKey ? location.repoPath || "" : owner?.repoPath || "",
      roots: [location.rootKind], owner: location.updateOwner || owner?.updateOwner, available: !!(location.updateAvailable || owner?.updateAvailable) });
  }
  if (!sources.size && !skill.conflict && (linkedSource || skill.originalDir)) {
    const path = (skill.originalDir || linkedSource)!;
    sources.set(path, { path, repoKey: skill.repoKey,
      repoPath: skill.repoPath || "", roots: locations.map(l => l.rootKind), owner: skill.updateOwner, available: skill.updateAvailable });
  }
  const primary = versions.find(v => v.root === "shared") || versions.find(v => v.root !== "source");
  const prepareUnified = versions[0]?.defaultUnified && sources.size > 1 && primary && single;
  // 默认统一只展示一个更新入口；明确确认后再将副本纳入统一管理。
  if (prepareUnified) {
    const origin = [...sources.values()].find(item => item.roots.includes(single.root)) || [...sources.values()][0];
    sources.clear();
    sources.set(origin.path, { ...origin, roots: locations.map(item => item.rootKind),
      repoKey: single.repoKey, repoPath: single.repoPath });
  }
  const resolve = async () => {
    if (!single) { onResolve(); return false; }
    if (!await confirmUnify(skill.id, versions, single)) return false;
    return onRun({ kind: "unify", id: skill.id, root: single.root, revisions: revisionsOf(versions) });
  };
  const openOrigin = async (origin: Origin, action: "match" | "search" | "update") => {
    let path = origin.path;
    if (prepareUnified) {
      if (!await resolve() || !active.current) return;
      const location = locations.find(item => item.rootKind === primary.root);
      path = location?.selectable && location.originalPath ? location.originalPath : primary.path;
    }
    if (action === "update") onUpdate(origin.repoKey, path);
    else onMatch(path, { agentLabel: origin.roots.map(versionLabel).join(" / ") || versionLabel("source"),
      currentRepoKey: origin.repoKey, currentRepoPath: origin.repoPath, ...(action === "search" && { searchAll: true }) });
  };
  const jointSource = (source: Origin) => installer && (!installer.info || source.roots.some(root =>
    root === installer.info!.root || Object.hasOwn(installer.info!.targets, root)));
  const tabs = [
    { id: "versions", label: t("本地版本"), count: verifying ? null : locations.length, icon: <HardDrive size={16}/> },
    { id: "updates", label: t("来源与更新"), count: null, icon: <GitBranch size={16}/> },
    { id: "backups", label: t("备份"), count: verifying ? null : backups.length, icon: <History size={16}/> },
  ] as const;
  const backup = async (version: LocalSkillVersion) => {
    if (await onRun({ kind: "backup", id: skill.id, root: version.root, revision: version.revision }) && active.current) onTab("backups");
  };
  const sourceVersion = versions.find(v => v.root === "source");
  return <ManagementDrawer dismissOnBackdrop={false} title={skill.name || skill.id} onClose={onClose}>
    <div className="mg-skill-detail">
      {skill.name && skill.name !== skill.id && <code>{skill.id}</code>}
      <SkillIntroduction text={skill.description || t("暂无描述")}/>
      {!local ? <dl className="mg-detail">
        <dt>{t("来源")}</dt><dd>{repoUrl(skill) ? <Button onClick={() => onOpenRepo(skill.repoKey)}>{sourceLabel(skill)}</Button> : sourceLabel(skill)}</dd>
        {repoUrl(skill) && <><dt>{t("仓库路径")}</dt><dd><button className="mg-link-button" onClick={() => onOpenUrl(repoUrl(skill))}><ExternalLink size={14}/>{skill.repoPath || "/"}</button></dd></>}
      </dl> : <>
        <nav className="sk-tabs" aria-label={t("Skill 详情")}>
          {tabs.map(item => <button key={item.id} type="button" aria-pressed={tab === item.id} onClick={() => onTab(item.id)}>
            {item.icon}{item.label}{item.count !== null && <span>{item.count}</span>}
            {!verifying && item.id === "updates" && (installer?.available || [...sources.values()].some(s => s.available && !jointSource(s))) && <small>{t("可更新")}</small>}
          </button>)}
          <button className="mg-icon-button" type="button" disabled={busy || loading} onClick={onRefresh} aria-label={t("刷新已安装")} title={t("刷新已安装")}><RefreshCw size={15}/></button>
        </nav>
        {verifying ? <p className="mg-muted" role="status">{t("正在核对安装位置、更新来源和备份…")}</p> : <>
        {error && <p role="alert">{error}</p>}
        {unified && changed && !incomplete && <div className="sk-conflict" role="alert">
          <strong>{t("统一管理的副本有改动，尚未同步。")}</strong>
          <Button primary disabled={locked} onClick={() => void resolve()}>{t(single ? "确认统一版本" : "选择要保留的版本")}</Button>
        </div>}
        {tab === "versions" && <>
          <div className="sk-toolbar">
            <div className="sk-actions"><strong>{loading ? t("正在读取…") : incomplete ? t("部分安装位置无法比较，请先处理后重试。")
              : sameNumber ? t("版本号相同，文件内容不同") : different ? t("本地内容不同") : differentSources ? t("内容一致，更新来源不同")
              : versions.length > 1 ? t("内容一致") : t("本地安装")}</strong>
              {prepareUnified && !sourceVersion && <button type="button" className="mg-link-button" disabled={locked}
                onClick={() => void resolve()}>{t("建立同步基准")}</button>}
            </div>
            {locations.length > 0 && !!versions.length && <div className="sk-mode" role="group" aria-label={t("管理方式")}>
              <button type="button" aria-pressed={unified} disabled={locked || incomplete || (unified && !changed)} onClick={() => void resolve()}>{t("统一管理")}</button>
              <button type="button" aria-pressed={separate} disabled={locked || incomplete || !versions[0].canSeparate}
                onClick={() => void confirmSeparate(skill.id, versions, onRun)}>{t("独立管理")}</button>
            </div>}
          </div>
          {skill.conflict && !different && skill.conflictKind !== "equal-independent" && <p className="mg-warning" role="alert">{skill.conflict}</p>}
          <div className="sk-table">
            <div className="sk-grid sk-labels"><span>Agent</span><span>{t("版本与最近修改")}</span><span>{t("更新来源")}</span><span>{t("操作")}</span></div>
            {locations.map(location => {
              const root = location.rootKind;
              const version = versions.find(v => v.root === root);
              const origin = [...sources.values()].find(item => item.roots.includes(root));
              const repo = repoFromKey(origin?.repoKey || "");
              return <article key={location.manifestPath}>
                <div className="sk-grid">
                  <div><strong>{root !== "shared" && <AgentGlyph agent={root}/>}{versionLabel(root)}</strong>
                    <small data-enabled={!location.statusError && location.enabled}>{location.statusError ? t("状态未知") : location.enabled ? t("已启用") : t("未启用")} · {t(version?.linked ? "目录链接" : location.managed ? "受控副本" : "本地安装")}</small>
                  </div>
                  <div><strong>{version?.version || t("未标版本")}</strong>
                    {version?.baseline && different && <span className="sk-tag">{t("上次同步版本")}</span>}
                    {version?.modifiedAtMs != null && <time data-latest={different && latest === version.modifiedAtMs}>{new Date(version.modifiedAtMs).toLocaleString()}</time>}
                  </div>
                  <div>{origin ? <button type="button" className="mg-link-button" disabled={!repo && sourceLocked}
                    onClick={() => repo ? onTab("updates") : void openOrigin(origin, "match")}>
                    {repo ? `${repo.owner}/${repo.name}` : t("关联 GitHub 仓库")}</button> : t("本地")}
                    {repo && <small>{repo.branch}{origin?.available && ` · ${t("可更新")}`}</small>}
                  </div>
                  <Button disabled={locked || !version?.revision} onClick={() => void backup(version!)}><Archive size={14}/>{t("备份")}</Button>
                </div>
                <div className="sk-path">{location.manifestPath}</div>
                {location.statusError && <small role="alert">{location.statusError}</small>}
                {version?.comparisonError && <small role="alert">{tf("无法比较：{0}", [t(version.comparisonError)])}</small>}
                <SkillFileTimes key={version?.revision} id={skill.id} rootKind={root}/>
              </article>;
            })}
          </div>
          {(linkedSource || sourceVersion) && <details className="sk-working"
            open={changed || incomplete || !locations.length || ["different", "unknown", "needs-sync"].includes(skill.managedSourceStatus || "")}>
            <summary>{t("本地基准")} {sourceVersion?.version}</summary>
            <div className="sk-toolbar"><small>{t("Codex++ 保存的本地副本，用于比较修改和同步各安装位置。")}</small>
              <div className="sk-actions">
                {sourceVersion && <Button disabled={locked || !sourceVersion.revision} onClick={() => void backup(sourceVersion)}><Archive size={14}/>{t("备份")}</Button>}
                {linkedSource && <button type="button" className="mg-icon-button" disabled={busy} title={t("管理本地基准")} aria-label={t("管理本地基准")} onClick={onManageSource}><FolderOpen size={16}/></button>}
              </div>
            </div>
            <div className="sk-path">{linkedSource || sourceVersion?.path}</div>
            {sourceVersion?.modifiedAtMs != null && <time>{new Date(sourceVersion.modifiedAtMs).toLocaleString()} {different && sourceVersion.baseline && t("上次同步版本")}</time>}
            {sourceVersion?.comparisonError && <small role="alert">{sourceVersion.comparisonError}</small>}
            {skill.managedSourceStatus === "referenced" && <small>{t("正在被安装位置引用")}</small>}
            {skill.managedSourceStatus === "matching" && <small>{t("未被目录链接引用，内容与安装位置一致")}</small>}
            {skill.managedSourceStatus === "stored" && <small>{t("可从本地基准重新启用")}</small>}
            {!unified && skill.managedSourceStatus === "different" && (skill.displayInstances && !skill.conflict
              ? <small>{t("本地基准与部分 Agent 的独立安装内容不同")}</small>
              : <small className="mg-warning">{t("未被目录链接引用，内容与安装位置不同；启用到其他 Agent 前需处理")}</small>)}
            {skill.managedSourceStatus === "unknown" && <small className="mg-warning">{tf("无法比较本地基准：{0}", [skill.managedSourceError || ""])}</small>}
            <SkillFileTimes key={sourceVersion?.revision} id={skill.id} rootKind="source"/>
          </details>}
          {!!locations.length && <div className="sk-actions sk-remove"><button className="mg-link-button sk-danger" type="button" disabled={locked} onClick={onArchive}><Trash2 size={14}/>{t("卸载本地版本")}</button></div>}
        </>}
        {tab === "updates" && <>
          {installer && <div className="sk-toolbar sk-joint">
            <div><strong>{t("安装器联合管理")}</strong>
              {installer.info && <small>{installer.info.package} · {installer.info.version}{installer.available && ` → ${installer.latest}`}</small>}
              {installer.error && <small role="alert">{installer.error}</small>}
            </div>
            <Button primary onClick={onInstaller}><CloudDownload size={15}/>{t(installer.available ? "联合更新" : "管理联合更新")}</Button>
          </div>}
          {!sources.size && !installer && <p className="mg-muted">{t("没有可单独关联的安装位置。")}</p>}
          {[...sources].map(([key, source]) => {
            const label = source.roots.map(versionLabel).join(" / ") || versionLabel("source");
            const { repoKey, repoPath } = source;
            const repo = repoFromKey(repoKey);
            const joint = jointSource(source);
            const matchLabel = t(repo ? "修改 GitHub 仓库关联" : "关联 GitHub 仓库");
            return <article className="sk-origin" key={key}>
              <div className="sk-toolbar"><strong>{label}</strong>
                {source.roots.length > 1 && <small>{t(prepareUnified ? "确认统一后，所有位置将使用同一来源" : "此来源由多个安装位置共用")}</small>}
              </div>
              <div className="sk-path">{key.replace(/^\\\\\?\\UNC\\/i, "\\\\").replace(/^\\\\\?\\(?=[A-Za-z]:\\)/, "")}</div>
              {repo && <dl className="mg-detail">
                <dt>{t("仓库")}</dt><dd><button className="mg-link-button" onClick={() => onOpenRepo(repoKey)}>{repo.owner}/{repo.name}</button></dd>
                <dt>{t("分支")}</dt><dd>{repo.branch}</dd>
                <dt>{t("仓库路径")}</dt><dd><button className="mg-link-button" onClick={() => onOpenUrl(repoUrl({ ...skill, repoKey, repoPath }))}><ExternalLink size={14}/>{repoPath || "/"}</button></dd>
                <dt>{t("更新方式")}</dt><dd>{t(source.owner === "manager" ? "Codex++ 管理" : source.owner === "in_place" ? "Codex++ 原位维护" : "未接管")}</dd>
              </dl>}
              <div className="sk-actions">
                {repo && !joint && <Button primary disabled={sourceLocked} onClick={() => void openOrigin(source, "update")}>
                  <CloudDownload size={15}/>{t(source.available ? "预览更新" : "检查更新")}</Button>}
                <Button primary={!repo} disabled={sourceLocked} onClick={() => void openOrigin(source, "search")}><Search size={14}/>{t("查询匹配仓库")}</Button>
                <Button disabled={sourceLocked} title={matchLabel} aria-label={matchLabel} onClick={() => void openOrigin(source, "match")}><Edit3 size={14}/>{matchLabel}</Button>
              </div>
            </article>;
          })}
          {!unified && !!locations.length && [...sources.values()].some(s => repoFromKey(s.repoKey)) &&
            <div className="sk-actions"><Button disabled={locked} onClick={onLocal}>{t("仅本地管理")}</Button></div>}
        </>}
        {tab === "backups" && (backups.length ? <SkillBackupList backups={backups} busy={busy} onRestoreTo={onRestoreTo} onRestore={onRestore} onDelete={onDeleteBackup} onExport={onExport}/>
          : <div className="sk-empty"><History size={24}/><p>{t("暂无 Skill 备份。")}</p><Button onClick={() => onTab("versions")}>{t("选择版本备份")}</Button></div>)}
        </>}
      </>}
    </div>
  </ManagementDrawer>;
}
