import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { RefreshCw } from "lucide-react";
import { ManagementDrawer } from "./ManagementPages";
import { appConfirm } from "./app-dialog";
import { t } from "./i18n";
import "./SkillSourceMatchDrawer.css";

export type SkillUpdatePreview = {
  status: string; message: string; previewId: string; id: string; repoKey: string; repoPath: string;
  targetPath: string; currentHash: string; nextHash: string; conflicts: string[];
  currentVersion: string | null; nextVersion: string | null; identical: boolean; localChanges: boolean;
  localOnlyFiles?: string[]; managedPaths?: string[]; followedPaths?: string[]; skippedPaths?: string[];
};

export function SkillInPlaceUpdateDrawer({ id, repoKey, localPath, onClose, onQueue }: {
  id: string; repoKey: string; localPath?: string; onClose: () => void;
  onQueue: (request: Promise<SkillUpdatePreview>, reviewed: boolean) => boolean;
}) {
  const [revision, setRevision] = useState(0);
  const [preview, setPreview] = useState<SkillUpdatePreview | null>(null);
  const pending = useRef<{ request: Promise<SkillUpdatePreview>; queued: boolean } | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  useEffect(() => {
    let active = true;
    let previewId = "";
    const discard = (id: string) => {
      void invoke("discard_skill_in_place_update_preview", { previewId: id })
        .catch((reason) => console.error("释放 Skill 更新预览失败", reason));
    };
    setLoading(true); setPreview(null); setError("");
    const request = invoke<SkillUpdatePreview>("preview_skill_in_place_update", { id, repoKey, localPath: localPath || null });
    const job = { request, queued: false };
    pending.current = job;
    void request.then((result) => {
      if (result.status === "ok") {
        previewId = result.previewId;
        if (active) setPreview(result);
        else if (!job.queued) discard(previewId);
      }
      else if (!active) return;
      else setError(result.message);
    }, (reason) => { if (active) setError(String(reason)); }).finally(() => { if (active) setLoading(false); });
    return () => {
      active = false;
      pending.current = null;
      if (previewId && !job.queued) discard(previewId);
    };
  }, [id, repoKey, localPath, revision]);
  const queue = async () => {
    const job = pending.current;
    if (!job || job.queued || preview?.conflicts.length || preview?.identical) return;
    if (preview?.localChanges && !await appConfirm(`${t("本地文件已修改。将先备份，再用仓库版本替换这些修改。")}\n${preview.targetPath}`, {
      title: t("确认替换本地修改"), confirmText: t("备份并更新"), danger: true,
    })) return;
    if (pending.current !== job) return;
    // 转交正在进行的同一次预览；关闭抽屉后由队列负责执行或释放。
    job.queued = onQueue(job.request, !!preview);
    if (!job.queued) setError(t("同 ID 操作中"));
  };
  return <ManagementDrawer title={t("预览更新")} dismissOnBackdrop={false} onClose={onClose}
    footer={<>
      <button type="button" className="cx-secondary" disabled={loading} onClick={() => setRevision((old) => old + 1)}><RefreshCw size={14}/>{t("重新检查")}</button>
      <button type="button" className="cx-secondary" onClick={onClose}>{t("关闭")}</button>
      {(loading || preview && !preview.identical) && <button type="button" className="cx-primary" disabled={!!preview?.conflicts.length} onClick={() => void queue()}>{t(loading ? "排队更新" : "备份并更新")}</button>}
    </>}>
    <strong>{id}</strong>
    {loading && <>
      <p className="mg-muted" role="status">{t("正在检查更新…")}</p>
      <dl className="mg-detail"><dt>{t("仓库")}</dt><dd>{repoKey}</dd>{localPath && <><dt>{t("安装位置")}</dt><dd>{localPath}</dd></>}</dl>
      <p className="mg-notice">{t("后台核对后先备份再更新；本地有改动或无法确认时暂停。")}</p>
    </>}
    {error && <p className="mg-warning" role="alert">{error}</p>}
    {preview && <>
      <div className="sk-compare">
        <div>{t("当前版本")}<strong>{preview.currentVersion || t("未标版本")}</strong></div>
        <div>{t("待更新版本")}<strong>{preview.nextVersion || t("未标版本")}</strong></div>
      </div>
      <dl className="mg-detail"><dt>{t("仓库")}</dt><dd>{preview.repoKey}</dd><dt>{t("仓库路径")}</dt><dd>{preview.repoPath || "/"}</dd><dt>{t("安装位置")}</dt><dd>{preview.targetPath}</dd></dl>
      {preview.identical && !preview.conflicts.length && <p className="mg-notice" role="status">{t("本地文件与仓库一致，无需更新。")}</p>}
      {preview.localChanges && <p className="mg-warning" role="alert">{t("本地文件已修改。将先备份，再用仓库版本替换这些修改。")}</p>}
      {!preview.currentHash && !preview.identical && <p className="mg-warning" role="alert">{t("尚无一致的更新基线，本地内容可能与仓库不同；确认后会先备份再替换。")}</p>}
      {!!preview.localOnlyFiles?.length && <details className="mg-warning">
        <summary>{t("仓库中没有以下本地文件，更新后仅保留在备份中")} ({preview.localOnlyFiles.length})</summary>
        <ul className="mg-path-list">{preview.localOnlyFiles.map(path => <li key={path}>{path}</li>)}</ul>
      </details>}
      {!preview.identical && !preview.conflicts.length && <p className="mg-muted">{t("更新后由 Codex++ 维护此位置，未选中的独立安装不变。")}</p>}
      <details><summary>{t("内容标识")}</summary><dl className="mg-detail"><dt>{t("更新基线")}</dt><dd>{preview.currentHash || t("未记录")}</dd><dt>{t("仓库版本")}</dt><dd>{preview.nextHash}</dd></dl></details>
      {!!preview.managedPaths?.length && <div><strong>{t("将同步的受控副本")}</strong><ul className="mg-path-list">{preview.managedPaths.map((path) => <li key={path}>{path}</li>)}</ul></div>}
      {!!preview.followedPaths?.length && <div><strong>{t("将随原件或受控副本更新的路径")}</strong><ul className="mg-path-list">{preview.followedPaths.map((path) => <li key={path}>{path}</li>)}</ul></div>}
      {!!preview.skippedPaths?.length && <div><strong>{t("独立或归属未确认的安装，保持不变")}</strong><ul className="mg-path-list">{preview.skippedPaths.map((path) => <li key={path}>{path}</li>)}</ul></div>}
      {preview.conflicts.length > 0 && <div className="mg-warning" role="alert"><strong>{t("存在冲突，无法更新")}</strong><ul className="mg-path-list">{preview.conflicts.map((conflict) => <li key={conflict}>{conflict}</li>)}</ul></div>}
    </>}
  </ManagementDrawer>;
}
