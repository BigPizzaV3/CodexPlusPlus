import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { FolderOpen, Trash2 } from "lucide-react";
import { open } from "@tauri-apps/plugin-dialog";
import { ManagementDrawer } from "./ManagementPages";
import { appConfirm } from "./app-dialog";
import { t, tf } from "./i18n";
import { skillAgentLabel } from "./skill-agent-batch";
import { SkillFileTimes } from "./SkillFileTimes";
import "./SkillSourceMatchDrawer.css";

export type LocalSkillVersion = {
  root: string; path: string; modifiedAtMs: number | null; revision: string | null; comparisonError: string | null;
  linked: boolean; managed: boolean; version: string | null; managementMode: "unified" | "independent";
  contentId: string | null; baseline: boolean; canSeparate: boolean; defaultUnified: boolean; repoKey: string; repoPath: string;
};
export type VersionTask = { id: string; mode: "archive" | "enable" | "resolve" | "local"; agent?: string }
  | { id: string; mode: "restore" | "export"; backup: string; date: string; version?: string | null };
export const versionLabel = (root: string) => root === "source" ? t("本地基准") : root === "shared" ? t("共享") : skillAgentLabel(root);
export const revisionsOf = (versions: LocalSkillVersion[]) => Object.fromEntries(versions.map(v => [v.root, v.revision]));

export function compareSkillVersions(versions: LocalSkillVersion[]) {
  const different = new Set(versions.flatMap(v => v.contentId ? [v.contentId] : [])).size > 1;
  const sameNumber = different && versions.some(v => v.version && v.contentId && versions.some(other =>
    other.version === v.version && other.contentId && other.contentId !== v.contentId));
  const bound = versions.filter(v => v.repoKey?.includes("/"));
  const differentSources = bound.some(v => v.repoKey !== bound[0].repoKey || v.repoPath !== bound[0].repoPath);
  // 只有内容和来源都无需取舍时才跳过选择。保留唯一已绑定的仓库，不能用无来源的副本覆盖它。
  const candidates = bound.length ? bound : versions;
  const single = different || differentSources || versions.some(v => v.comparisonError || !v.contentId)
    ? undefined : candidates.find(v => v.root !== "source") || candidates[0];
  return { different, differentSources, sameNumber, single };
}

export async function confirmUnify(id: string, versions: LocalSkillVersion[], selected: LocalSkillVersion) {
  const targets = versions.filter(item => item.root !== selected.root).map(item => item.path);
  const origin = selected.repoKey?.includes("/") ? `${selected.repoKey} / ${selected.repoPath || "/"}` : t("仅本地管理");
  const message = [t("将以此版本的内容和来源统一管理，覆盖前自动备份。"), selected.path, origin];
  if (targets.length) message.push("", t("同步到"), ...targets);
  return appConfirm(message.join("\n"), { title: t("确认统一版本"), confirmText: t("备份并同步") });
}

export function backupDate(timestamp: string) {
  return /^\d+$/.test(timestamp) ? new Date(Number(timestamp) * 1000).toLocaleString() : timestamp || t("未记录");
}

export async function confirmSeparate(id: string, versions: LocalSkillVersion[], run: (action: Record<string, unknown>) => Promise<unknown>) {
  const message = t("保留各位置的内容和来源。共用链接会改为独立副本，不再使用的本地基准将移入备份。");
  if (await appConfirm(`${id}\n${message}`, { title: t("切换为独立管理"), confirmText: t("独立管理") })) {
    await run({ kind: "separate", id, revisions: revisionsOf(versions) });
  }
}

export function SkillVersionPicker({ task, roots, onRun, onClose }: { task: VersionTask; roots: Record<string, string>; onRun: (action: Record<string, unknown>) => Promise<boolean>; onClose: () => void }) {
  const [versions, setVersions] = useState<LocalSkillVersion[]>([]);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [loading, setLoading] = useState(task.mode !== "export");
  useEffect(() => {
    if (task.mode === "export") return;
    let active = true;
    invoke<LocalSkillVersion[]>("list_skill_versions", { id: task.id }).then(async rows => {
      if (!active) return;
      setVersions(rows);
      const { single } = compareSkillVersions(rows);
      if (single && (task.mode === "enable" || task.mode === "resolve")) {
        if (task.mode === "resolve" && !await confirmUnify(task.id, rows, single)) {
          if (active) onClose();
          return;
        }
        if (active) await apply(task.mode === "resolve"
          ? { kind: "unify", id: task.id, root: single.root, revisions: revisionsOf(rows) }
          : { kind: "enable", id: task.id, root: single.root, revision: single.revision, agent: task.agent });
      }
    },
      (e) => { if (active) setError(String(e)); }).finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, [task]);
  const apply = async (action: Record<string, unknown>) => {
    setBusy(true);
    try { if (await onRun(action)) onClose(); } finally { setBusy(false); }
  };
  const select = async (v: LocalSkillVersion) => {
    if (task.mode === "local") {
      if (await appConfirm(`${t("仅保留本地版本，不再跟随 GitHub 更新？")}\n${v.path}`, {title: t("仅本地管理")})) await apply({kind: "keepLocal", id: task.id, revisions: { [v.root]: v.revision }});
      return;
    }
    if (task.mode === "resolve") {
      if (!await confirmUnify(task.id, versions, v)) return;
      await apply({ kind: "unify", id: task.id, root: v.root, revisions: revisionsOf(versions) });
      return;
    }
    if (task.mode === "archive" && !await appConfirm(`${t("将此版本移入备份？")}\n${v.path}`, { title: t("确认版本操作") })) return;
    await apply({ kind: task.mode, id: task.id, root: v.root, revision: v.revision, ...(task.mode === "enable" && { agent: task.agent }) });
  };
  const incomplete = versions.some((v) => v.comparisonError);
  const { sameNumber, differentSources, different } = compareSkillVersions(versions);
  const visibleVersions = versions.filter((v) => task.mode === "resolve" || task.mode === "enable" || v.root !== "source");
  const title = t(task.mode === "restore" ? "恢复到指定位置" : task.mode === "export" ? "备份另存为" : task.mode === "enable" ? "选择启用的版本" : task.mode === "resolve" ? "选择要保留的版本" : task.mode === "local" ? "仅本地管理" : "卸载本地版本");
  return <ManagementDrawer modal="form" title={title} dismissOnBackdrop={false} onClose={onClose}>
    <strong>{task.id}</strong>
    {error && <p role="alert">{error}</p>}{(busy || loading) && <p role="status">{t(busy ? "处理中…" : "正在读取…")}</p>}
    {task.mode === "export" || task.mode === "restore" ? <div className="mg-version-list">
      <p className="mg-muted">{backupDate(task.date)}{task.version && ` · ${task.version}`}</p>
      {task.mode === "restore" && !loading && !error && Object.entries(roots).map(([root, directory]) => {
        const target = versions.find(v => v.root === root);
        const path = target?.path || `${directory}${directory.includes("\\") ? "\\" : "/"}${task.id}`;
        return <button type="button" key={root} disabled={busy || !!target?.linked || !!target?.comparisonError} onClick={async () => {
          const prompt = t(target ? "将先备份当前位置，再替换文件。保留当前位置的更新来源。" : "将在此位置创建一份本地副本。");
          if (await appConfirm(`${prompt}\n${path}`, { title, confirmText: t("恢复") })) {
            await apply({ kind: "restoreTo", backup: task.backup, root, revision: target?.revision ?? null });
          }
        }}><strong>{versionLabel(root)}</strong><span>{target?.linked ? t("链接目录，不能覆盖") : target?.comparisonError ? t("无法比较")
          : target ? t("备份后替换") : t("新建副本")}</span><small>{path}</small>
          {target?.modifiedAtMs != null && <small>{target.version && `${target.version} · `}{new Date(target.modifiedAtMs).toLocaleString()}</small>}
          {target?.comparisonError && <small role="alert">{target.comparisonError}</small>}</button>;
      })}
      <button type="button" disabled={busy} onClick={async () => { try { const directory = await open({ directory: true, multiple: false }); if (directory) await apply({ kind: "export", backup: task.backup, directory }); } catch (e) { setError(String(e)); } }}><strong><FolderOpen size={15}/> {t("另存到其他目录")}</strong></button></div>
    : !loading && <div className="mg-version-list">
      {sameNumber && <p className="mg-warning" role="status">{t("版本号相同，文件内容不同")}</p>}
      {!different && differentSources && <p className="mg-warning" role="status">{t("内容一致，更新来源不同")}</p>}
      {!loading && !error && !visibleVersions.length && <p className="mg-muted">{t("没有可操作的本地版本。")}</p>}
      {visibleVersions.map((v) => <div key={v.root} className="mg-version-choice"><button type="button" className={v.comparisonError ? "mg-version-unavailable" : undefined} disabled={busy || !!v.comparisonError || task.mode === "resolve" && incomplete || (task.mode === "local" || task.mode === "archive") && v.linked} onClick={() => void select(v)}>
      <strong>{versionLabel(v.root)}{v.version && ` · ${v.version}`} {v.baseline && t("上次同步版本")}</strong>
      <span className="mg-version-meta">{v.modifiedAtMs !== null && <time>{new Date(v.modifiedAtMs).toLocaleString()}</time>}{task.mode === "archive" && <Trash2 size={14} aria-hidden="true"/>}</span>
      <small>{v.path}</small>
      {v.repoKey?.includes("/") && <small>{v.repoKey} / {v.repoPath || "/"}</small>}
      {v.comparisonError && <small role="alert">{tf("无法比较：{0}", [t(v.comparisonError)])}</small>}</button>
      {task.mode === "resolve" && <SkillFileTimes id={task.id} rootKind={v.root}/>}</div>)}
      {task.mode === "resolve" && incomplete && <p role="alert">{t("部分安装位置无法比较，请先处理后重试。")}</p>}
      {task.mode === "resolve" && versions.some(v => v.canSeparate) && <button type="button" disabled={busy || loading || !!error || incomplete} onClick={() => void confirmSeparate(task.id, versions, apply)}>{t("保留各位置的版本")}</button>}
    </div>}
  </ManagementDrawer>;
}
