import { useEffect, useId, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { loadExtensionPreview } from "./extension-markdown.js";
import { Check, ChevronLeft, ChevronRight, Copy, Image as ImageIcon, Loader2, Wand2, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { t, tf } from "./i18n";
import { errorText } from "./lib/utils";
import { useModalShell } from "./use-modal-shell";
import {
  WEB_PLAZA_BASE_URL,
  buildExtensionShareMarkdown,
  extensionDeepLinkUrl,
  extensionWebPlazaUrl,
  resolveSafetyProfile,
  safetyTone,
  type RemixResult,
  type SafetyLevel,
  type SafetyProfile,
} from "./extension-ecosystem-model";

export {
  WEB_PLAZA_BASE_URL,
  buildExtensionShareMarkdown,
  extensionDeepLinkUrl,
  extensionWebPlazaUrl,
  resolveSafetyProfile,
  safetyTone,
  type RemixResult,
  type SafetyLevel,
  type SafetyProfile,
};

/** 本地图片在接近可见区域时再取内容，远程图片保留浏览器原生懒加载。 */
export function ExtensionPreviewImage({ src, alt = "", className, loading, onStatus }: {
  src: string;
  alt?: string;
  className?: string;
  loading?: boolean;
  onStatus?: (status: "loaded" | "failed") => void;
}) {
  const image = useRef<HTMLImageElement>(null);
  const [error, setError] = useState("");
  const local = src.startsWith("codexpp-preview:");
  useEffect(() => {
    if (!local) return;
    const node = image.current!;
    let active = true;
    const observer = new IntersectionObserver(([entry]) => {
      if (!entry.isIntersecting) return;
      observer.disconnect();
      void loadExtensionPreview(src, (action, payload) => invoke("extension_community_request", { action, payload })).then((url) => {
        if (active) node.src = url;
      }, (reason) => {
        if (!active) return;
        setError(errorText(reason));
        onStatus?.("failed");
      });
    }, { rootMargin: "200px" });
    observer.observe(node.parentElement!);
    return () => { active = false; observer.disconnect(); };
  }, [local, src, onStatus]);

  if (error) return <span role="status" title={error}>{t("加载失败")}</span>;
  return (
    <img
      ref={image}
      alt={alt}
      className={className}
      data-loading={loading || undefined}
      decoding="async"
      loading={local ? "eager" : "lazy"}
      onError={() => { setError(t("加载失败")); onStatus?.("failed"); }}
      onLoad={() => onStatus?.("loaded")}
      referrerPolicy="no-referrer"
      src={local ? undefined : src}
    />
  );
}

/** 预览图高清灯箱（支持单图或多张 screenshots 切换）。 */
export function ExtensionPreviewModal({
  name,
  images,
  initialIndex = 0,
  onClose,
}: {
  name: string;
  images: string[];
  initialIndex?: number;
  onClose: () => void;
}) {
  const [index, setIndex] = useState(initialIndex);
  const titleId = useId();
  const { backdropProps, dialogProps } = useModalShell<HTMLDivElement>({ onClose, labelledBy: titleId });
  const current = images[index] ?? images[0] ?? "";
  return (
    <div className="modal-backdrop app-dialog-backdrop" {...backdropProps}>
      <div
        className="modal-card confirm-modal app-dialog ext-preview-modal"
        {...dialogProps}
        onKeyDown={(event) => {
          if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
          event.preventDefault();
          setIndex((i) => (i + (event.key === "ArrowLeft" ? -1 : 1) + images.length) % images.length);
        }}
      >
        <div className="modal-head">
          <div className="ext-preview-head-title">
            <ImageIcon size={15} />
            <h2 id={titleId}>{tf("{0} · 效果预览", [name])}</h2>
            {images.length > 1 ? <span className="ext-preview-counter">{index + 1} / {images.length}</span> : null}
          </div>
          <button aria-label={t("关闭")} className="toast-close" onClick={onClose} type="button"><X size={16} /></button>
        </div>
        <div className="ext-preview-stage">
          {current ? (
            <ExtensionPreviewImage key={current} alt={name} className="ext-preview-full" src={current} />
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
