import { useId, useState } from "react";
import { Check, ChevronLeft, ChevronRight, Copy, Download, Image as ImageIcon, Loader2, Sparkles, Wand2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import { CxBadge, CxCard, CxSection } from "./cx-layout";
import { t, tf } from "./i18n";
import { errorText } from "./lib/utils";
import { useModalShell } from "./use-modal-shell";
import {
  BUILTIN_STARTER_PACKS,
  WEB_PLAZA_BASE_URL,
  buildExtensionShareMarkdown,
  extensionDeepLinkUrl,
  extensionWebPlazaUrl,
  resolveSafetyProfile,
  safetyTone,
  type RemixResult,
  type SafetyLevel,
  type SafetyProfile,
  type StarterPack,
  type StarterPackItem,
} from "./extension-ecosystem-model";

export {
  BUILTIN_STARTER_PACKS,
  WEB_PLAZA_BASE_URL,
  buildExtensionShareMarkdown,
  extensionDeepLinkUrl,
  extensionWebPlazaUrl,
  resolveSafetyProfile,
  safetyTone,
  type RemixResult,
  type SafetyLevel,
  type SafetyProfile,
  type StarterPack,
  type StarterPackItem,
};

export function StarterPacksBar({
  installedRepos,
  preparingRepo,
  onPrepareRepo,
}: {
  installedRepos: Set<string>;
  preparingRepo: string;
  onPrepareRepo: (repo: string) => void;
}) {
  const [expanded, setExpanded] = useState(true);
  return (
    <CxSection
      aside={
        <button className="cx-link" onClick={() => setExpanded((value) => !value)} type="button">
          {expanded ? t("收起") : t("展开")}
        </button>
      }
      count={BUILTIN_STARTER_PACKS.length}
      title={t("场景装机包")}
    >
      {expanded ? (
        <div className="ext-starter-grid">
          {BUILTIN_STARTER_PACKS.map((pack) => {
            const doneCount = pack.items.filter((item) => installedRepos.has(item.repo.toLowerCase())).length;
            const nextPending = pack.items.find((item) => !installedRepos.has(item.repo.toLowerCase()));
            return (
              <CxCard className="ext-starter-card" key={pack.id}>
                <div className="ext-starter-head">
                  <div>
                    <div className="ext-starter-title-row">
                      <strong>{t(pack.title)}</strong>
                      <CxBadge tone={doneCount === pack.items.length ? "ok" : "neutral"}>
                        {doneCount}/{pack.items.length}
                      </CxBadge>
                    </div>
                    <p className="ext-starter-tagline">{t(pack.tagline)}</p>
                  </div>
                  {nextPending ? (
                    <button
                      className="cx-secondary"
                      disabled={preparingRepo !== ""}
                      onClick={() => onPrepareRepo(nextPending.repo)}
                      title={tf("下一步准备安装：{0}", [nextPending.label])}
                      type="button"
                    >
                      {preparingRepo === nextPending.repo ? <Loader2 className="animate-spin" size={13} /> : <Download size={13} />}
                      {doneCount > 0 ? t("装下一个") : t("开始装这套")}
                    </button>
                  ) : (
                    <CxBadge tone="ok"><Check size={11} />{t("已配齐")}</CxBadge>
                  )}
                </div>
                <div className="ext-starter-items">
                  {pack.items.map((item) => {
                    const installed = installedRepos.has(item.repo.toLowerCase());
                    return (
                      <button
                        className="ext-starter-chip"
                        data-installed={installed ? "true" : undefined}
                        disabled={installed || preparingRepo !== ""}
                        key={item.repo}
                        onClick={() => onPrepareRepo(item.repo)}
                        title={`${item.repo}\n${t(item.note)}`}
                        type="button"
                      >
                        {installed ? <Check size={12} /> : preparingRepo === item.repo ? <Loader2 className="animate-spin" size={12} /> : <Sparkles size={12} />}
                        <span>{t(item.label)}</span>
                      </button>
                    );
                  })}
                </div>
              </CxCard>
            );
          })}
        </div>
      ) : null}
    </CxSection>
  );
}

/** 预览图高清灯箱（支持单图或多张 screenshots 切换）。 */
export function ExtensionPreviewModal({
  name,
  images,
  onClose,
}: {
  name: string;
  images: string[];
  onClose: () => void;
}) {
  const [index, setIndex] = useState(0);
  const titleId = useId();
  const { backdropProps, dialogProps } = useModalShell<HTMLDivElement>({ onClose, labelledBy: titleId });
  const current = images[index] ?? images[0] ?? "";
  return (
    <div className="modal-backdrop app-dialog-backdrop" {...backdropProps}>
      <div className="modal-card confirm-modal app-dialog ext-preview-modal" {...dialogProps}>
        <div className="modal-head">
          <div className="ext-preview-head-title">
            <ImageIcon size={15} />
            <h2 id={titleId}>{tf("{0} · 效果预览", [name])}</h2>
            {images.length > 1 ? <span className="ext-preview-counter">{index + 1} / {images.length}</span> : null}
          </div>
          <button aria-label={t("关闭")} className="toast-close" onClick={onClose} type="button">×</button>
        </div>
        <div className="ext-preview-stage">
          {current ? (
            <img alt={name} className="ext-preview-full" referrerPolicy="no-referrer" src={current} />
          ) : null}
        </div>
        {images.length > 1 ? (
          <div className="app-dialog-actions">
            <Button onClick={() => setIndex((i) => (i - 1 + images.length) % images.length)} size="sm" variant="secondary">
              <ChevronLeft size={14} />{t("上一张")}
            </Button>
            <Button onClick={() => setIndex((i) => (i + 1) % images.length)} size="sm" variant="secondary">
              {t("下一张")}<ChevronRight size={14} />
            </Button>
          </div>
        ) : null}
      </div>
    </div>
  );
}

/** 「用 AI 改造（Remix）」弹窗：克隆为独立本地草稿并生成可直接粘进 Codex 对话的提示词。 */
export function ExtensionRemixDialog({
  targetName,
  targetLabel,
  onRun,
  onCreated,
  onClose,
}: {
  targetName: string;
  targetLabel: string;
  onRun: (idea: string) => Promise<RemixResult>;
  onCreated?: () => Promise<void>;
  onClose: () => void;
}) {
  const [idea, setIdea] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [result, setResult] = useState<RemixResult | null>(null);
  const [copied, setCopied] = useState(false);
  const titleId = useId();
  const { backdropProps, dialogProps } = useModalShell<HTMLDivElement>({
    onClose: () => { if (!busy) onClose(); },
    labelledBy: titleId,
  });

  const startRemix = async () => {
    setBusy(true);
    setError("");
    try {
      const next = await onRun(idea.trim());
      setResult(next);
      await onCreated?.();
    } catch (failure) {
      setError(errorText(failure));
    } finally {
      setBusy(false);
    }
  };

  const copyPrompt = async () => {
    if (!result) return;
    try {
      await navigator.clipboard.writeText(result.prompt);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 2000);
    } catch {
      setError(t("无法写入剪贴板，请手动全选下方提示词复制。"));
    }
  };

  return (
    <div className="modal-backdrop app-dialog-backdrop" {...backdropProps}>
      <div className="modal-card confirm-modal app-dialog community-ext-dialog ext-remix-dialog" {...dialogProps}>
        <div className="modal-head">
          <div className="ext-preview-head-title">
            <Wand2 size={15} />
            <h2 id={titleId}>{tf("用 AI 改造「{0}」", [targetName])}</h2>
          </div>
          <button aria-label={t("关闭")} className="toast-close" disabled={busy} onClick={onClose} type="button">×</button>
        </div>
        <div className="confirm-modal-body">
          {!result ? (
            <>
              <p className="community-ext-dialog-section">
                {tf("将把 {0} 克隆成一份独立的本地拓展草稿（不会覆盖原拓展，默认保持关闭），并生成给 Codex 对话的改造指令。", [targetLabel])}
              </p>
              <label className="ext-remix-field">
                <span>{t("想改成什么样子？（可留空，让 AI 先分析再问你）")}</span>
                <textarea
                  className="ext-remix-textarea"
                  disabled={busy}
                  onChange={(event) => setIdea(event.currentTarget.value)}
                  placeholder={t("例如：把桌宠贴图换成我家橘猫、把额度接口改成我的中转站、增加暗黑配色开关…")}
                  rows={3}
                  value={idea}
                />
              </label>
            </>
          ) : (
            <>
              <p className="community-ext-dialog-trusted">
                {tf("已创建独立二创草稿「{0}」（id: {1}），复制下方提示词发到 Codex 对话里，AI 会自动读取源码并开始改造。", [result.name, result.id])}
              </p>
              <div className="ext-remix-prompt-box">
                <pre>{result.prompt}</pre>
              </div>
              <div className="community-ext-dialog-version">
                <span>{tf("草稿目录：{0}", [result.directory])}</span>
              </div>
            </>
          )}
          {error ? <p className="community-ext-dialog-warning">{error}</p> : null}
        </div>
        <div className="app-dialog-actions">
          <Button disabled={busy} onClick={onClose} variant="secondary">{result ? t("完成") : t("取消")}</Button>
          {!result ? (
            <Button disabled={busy} onClick={() => void startRemix()}>
              {busy ? <Loader2 className="h-4 w-4 animate-spin" /> : <Wand2 className="h-4 w-4" />}
              {busy ? t("正在克隆草稿…") : t("创建二创草稿")}
            </Button>
          ) : (
            <Button onClick={() => void copyPrompt()}>
              {copied ? <Check className="h-4 w-4" /> : <Copy className="h-4 w-4" />}
              {copied ? t("已复制，去 Codex 粘贴") : t("复制 AI 改造提示词")}
            </Button>
          )}
        </div>
      </div>
    </div>
  );
}
