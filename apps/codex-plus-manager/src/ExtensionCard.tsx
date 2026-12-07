import { useEffect, useId, useRef, useState, type ReactNode } from "react";
import { ExternalLink, Image as ImageIcon, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { CxBadge } from "./cx-layout";
import { autoCoverPalette, formatAutoCoverLabels } from "./extension-ecosystem-model";
import { Menu, MenuItem } from "./ManagementPages";
import { t, tf } from "./i18n";

export type ExtensionCardStatus = { text: string; title?: string; highlight?: boolean };

export type ExtensionDetailInfo = {
  name: string;
  subtitle?: string;
  icon?: string;
  badges?: ReactNode;
  description?: string;
  images?: string[];
  metadata: Array<{ label: string; value: ReactNode }>;
  tags?: string[];
  actions?: ReactNode;
};

/** 拓展头像：40px 圆角图标或作者头像，加载中或读不到时显示名字首字，避免出现空白灰方块。 */
export function ExtensionIcon({ src, name }: { src?: string; name: string }) {
  const [status, setStatus] = useState<"loading" | "loaded" | "failed">("loading");
  useEffect(() => { setStatus("loading"); }, [src]);
  const letter = (name.trim()[0] ?? "?").toUpperCase();
  if (!src || status === "failed") return <span aria-hidden className="ext-row-letter">{letter}</span>;
  return (
    <>
      {status !== "loaded" ? <span aria-hidden className="ext-row-letter">{letter}</span> : null}
      {/* 社区列表一次会有几十个 GitHub 头像：懒加载、异步解码，不带 Referer；真正加载成功后再替换首字。 */}
      <img
        alt=""
        className="ext-row-avatar"
        data-loading={status !== "loaded" ? "true" : undefined}
        decoding="async"
        loading="lazy"
        onError={() => setStatus("failed")}
        onLoad={() => setStatus("loaded")}
        referrerPolicy="no-referrer"
        src={src}
      />
    </>
  );
}

/**
 * 拓展详情弹窗（复刻「Codex 插件」页的原生 dialog 详情框）：
 * 展示图标、名称、徽章、完整简介、可选预览图、结构化元数据、标签和底部操作按钮。
 */
export function ExtensionDetailDialog({
  detail,
  onClose,
  onPreviewImages,
}: {
  detail: ExtensionDetailInfo | null;
  onClose: () => void;
  onPreviewImages?: (name: string, images: string[]) => void;
}) {
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const titleId = useId();

  useEffect(() => {
    const dialog = dialogRef.current;
    if (detail && dialog && !dialog.open) {
      dialog.showModal();
    } else if (!detail && dialog?.open) {
      dialog.close();
    }
  }, [detail]);

  if (!detail) return null;
  const images = detail.images?.filter(Boolean) ?? [];
  return (
    <dialog
      aria-labelledby={titleId}
      className="plugin-market-detail-dialog ext-detail-dialog"
      onClick={(event) => {
        if (event.target === event.currentTarget) dialogRef.current?.close();
      }}
      onClose={onClose}
      ref={dialogRef}
    >
      <div className="plugin-market-detail-heading">
        <span aria-hidden="true" className="ext-market-icon">
          <ExtensionIcon name={detail.name} src={detail.icon} />
        </span>
        <div className="plugin-market-detail-title">
          <div className="ext-detail-heading-row">
            <h2 id={titleId}>{detail.name}</h2>
            {detail.badges ? <span className="ext-market-row-badges">{detail.badges}</span> : null}
          </div>
          {detail.subtitle ? <span>{detail.subtitle}</span> : null}
        </div>
        <Button aria-label={t("关闭详情")} autoFocus onClick={() => dialogRef.current?.close()} size="icon" variant="ghost">
          <X aria-hidden="true" />
        </Button>
      </div>
      <p className="plugin-market-detail-description">{detail.description || t("暂无描述。")}</p>
      {images.length ? (
        <div className="ext-detail-previews">
          {images.slice(0, 4).map((img, index) => (
            <button
              aria-label={tf("查看 {0} 预览图", [detail.name])}
              className="ext-detail-preview-item"
              key={`${img}:${index}`}
              onClick={() => {
                if (onPreviewImages) {
                  dialogRef.current?.close();
                  onPreviewImages(detail.name, images);
                }
              }}
              type="button"
            >
              <img alt="" decoding="async" loading="lazy" referrerPolicy="no-referrer" src={img} />
            </button>
          ))}
        </div>
      ) : null}
      <dl className="plugin-market-detail-metadata">
        {detail.metadata.filter((item) => item.value !== null && item.value !== undefined && item.value !== "").map((item, index) => (
          <div key={`${item.label}:${index}`}>
            <dt>{item.label}</dt>
            <dd>{item.value}</dd>
          </div>
        ))}
        {detail.tags?.length ? (
          <div>
            <dt>{t("标签")}</dt>
            <dd className="plugin-market-tags">
              {detail.tags.map((tag, index) => <Badge key={`${tag}:${index}`} variant="outline">{tag}</Badge>)}
            </dd>
          </div>
        ) : null}
      </dl>
      {detail.actions ? <div className="plugin-market-detail-actions">{detail.actions}</div> : null}
    </dialog>
  );
}

/** 拓展卡片封面：有 preview 时展示真实预览图，加载失败或无图时自动生成等高渐变排版封面（不重复渲染主体标题）。 */
export function ExtensionCover({
  preview,
  name,
  subtitle,
  badge,
  tags = [],
  seed,
}: {
  preview?: string;
  name: string;
  subtitle?: string;
  badge?: ReactNode;
  tags?: string[];
  seed?: string;
}) {
  const [imgStatus, setImgStatus] = useState<"loading" | "loaded" | "failed">("loading");
  useEffect(() => { setImgStatus("loading"); }, [preview]);
  const palette = autoCoverPalette(seed || subtitle || name);
  const { eyebrow, slug } = formatAutoCoverLabels(subtitle || "", name);
  const watermark = (slug.replace(/^codexpp-?/i, "").trim()[0] || name.trim()[0] || "C").toUpperCase();
  const chips = tags.map((tag) => tag.trim()).filter((tag) => tag && tag.toLowerCase() !== "codexpp-extension").slice(0, 2);
  const wantImage = Boolean(preview && imgStatus !== "failed");
  const hasImage = Boolean(preview && imgStatus === "loaded");
  return (
    <span aria-hidden="true" className="ext-cover-stage" data-has-image={hasImage || undefined}>
      {!hasImage ? (
        <span className="ext-cover-auto" data-palette={palette}>
          <span className="ext-cover-watermark">{watermark}</span>
          <span className="ext-cover-auto-top">
            <span className="ext-cover-eyebrow">{eyebrow}</span>
            {badge ? <span className="ext-cover-auto-badge">{badge}</span> : null}
          </span>
          <span className="ext-cover-auto-bottom">
            <span className="ext-cover-slug">{slug}</span>
            {chips.length ? (
              <span className="ext-cover-chips">
                {chips.map((chip) => <span className="ext-cover-chip" key={chip}>#{chip}</span>)}
              </span>
            ) : null}
          </span>
        </span>
      ) : null}
      {wantImage ? (
        <img
          alt=""
          className="ext-cover-img"
          data-loading={!hasImage ? "true" : undefined}
          decoding="async"
          loading="lazy"
          onError={() => setImgStatus("failed")}
          onLoad={() => setImgStatus("loaded")}
          referrerPolicy="no-referrer"
          src={preview}
        />
      ) : null}
      {hasImage && badge ? <span className="ext-cover-float-badge">{badge}</span> : null}
    </span>
  );
}

/**
 * 拓展等高自动封面卡片（方案 C，Codex 拓展与 Claude Desktop 拓展统一样式）：
 * 顶部等高封面（有预览图出图，无图自动生成柔和渐变排版封面且不重复标题），中部图标 + 唯一标题 + 徽章 + 两行说明，
 * 底部精简元信息 + 安装/更新/开关主操作与三点菜单；点击卡片主体打开详情弹窗。
 */
export function ExtensionCard({
  icon,
  preview,
  onPreview,
  onOpenDetail,
  name,
  subtitle,
  coverBadge,
  badges,
  meta,
  footMeta,
  status,
  description,
  tags = [],
  primary,
  link,
  menu,
  dimmed,
  onOpenUrl,
}: {
  icon?: string;
  /** 可选封面预览图，展示在顶部封面位，同时保留三点菜单查看大图入口。 */
  preview?: string;
  onPreview?: () => void;
  /** 点击卡片主体打开详情弹窗（优先级高于外部链接）。 */
  onOpenDetail?: () => void;
  name: string;
  /** 自动封面展示用的仓库或标识（如 owner/repo 或包 id）；未传时退回 link 或 meta。 */
  subtitle?: string;
  /** 封面右上角精简徽标（如「官方」「可更新」「安全级别」）。 */
  coverBadge?: ReactNode;
  badges?: ReactNode;
  /** 作者 · 版本 · 协议 · 更新时间等完整事实，放悬停提示里。 */
  meta?: string;
  /** 底栏左侧精简元信息（建议 2 项短事实，避免出现截断尾巴）；未传时退回 meta。 */
  footMeta?: string;
  status?: ExtensionCardStatus | null;
  description?: string;
  tags?: string[];
  /** 安装 / 更新 / 开关 / 已安装状态图标或按钮。 */
  primary?: ReactNode;
  /** 仓库或主页，进三点菜单（未传 onOpenDetail 时也可作为主区点击）。 */
  link?: { url: string; text: string } | null;
  /** 审核、卸载等次要操作（MenuItem），进三点菜单。 */
  menu?: ReactNode;
  dimmed?: boolean;
  onOpenUrl: (url: string) => void;
}) {
  const tagText = tags.map((tag) => `#${tag}`).join(" ");
  const hover = [description, meta, tagText].filter(Boolean).join("\n");
  const mainAction = onOpenDetail ?? onPreview ?? (link ? () => onOpenUrl(link.url) : undefined);
  const coverSub = subtitle || link?.text || meta || "";
  const footText = footMeta ?? meta ?? subtitle ?? "";
  const body = (
    <>
      <ExtensionCover
        badge={coverBadge}
        name={name}
        preview={preview}
        seed={link?.text || subtitle || name}
        subtitle={coverSub}
        tags={tags}
      />
      <span className="ext-cover-body">
        <span className="ext-cover-head">
          <span aria-hidden="true" className="ext-market-icon">
            <ExtensionIcon name={name} src={icon} />
          </span>
          <span className="ext-market-row-text">
            <span className="ext-market-row-title">
              <strong title={name}>{name}</strong>
            </span>
            {badges || status ? (
              <span className="ext-market-row-badges">
                {badges}
                {status ? <CxBadge title={status.title} tone={status.highlight ? "warn" : "neutral"}>{status.text}</CxBadge> : null}
              </span>
            ) : null}
          </span>
        </span>
        <span className="ext-market-row-description" title={hover || undefined}>
          {description || meta || t("暂无描述。")}
        </span>
      </span>
    </>
  );
  return (
    <div className="ext-market-row ext-row ext-cover-card" data-muted={dimmed || undefined}>
      {mainAction ? (
        <button
          aria-label={onOpenDetail ? tf("查看拓展 {0} 的详情", [name]) : onPreview ? tf("查看 {0} 预览图", [name]) : name}
          className="ext-market-row-main"
          onClick={mainAction}
          title={hover || undefined}
          type="button"
        >
          {body}
        </button>
      ) : (
        <div className="ext-market-row-main" title={hover || undefined}>
          {body}
        </div>
      )}
      <div className="ext-market-row-controls">
        <span className="ext-cover-meta" title={hover || footText || undefined}>
          {footText}
        </span>
        <span className="ext-cover-actions">
          {primary}
          {link || menu || (preview && onPreview) ? (
            <span className="ext-market-row-more">
              <Menu label={tf("{0} 的更多操作", [name])}>
                {preview && onPreview ? (
                  <MenuItem onClick={onPreview}>
                    <span className="ext-row-menu-item"><ImageIcon size={14} />{t("查看预览图")}</span>
                  </MenuItem>
                ) : null}
                {link ? (
                  <MenuItem onClick={() => onOpenUrl(link.url)}>
                    <span className="ext-row-menu-item"><ExternalLink size={14} />{link.text}</span>
                  </MenuItem>
                ) : null}
                {menu}
              </Menu>
            </span>
          ) : null}
        </span>
      </div>
    </div>
  );
}

/** GitHub 头像地址：`owner/repo` 或 GitHub 仓库主页。 */
export function githubAvatar(repoOrUrl: string): string {
  const match = /^(?:https?:\/\/github\.com\/)?([A-Za-z0-9-]+)\/[A-Za-z0-9._-]+/.exec(repoOrUrl.trim());
  return match ? `https://github.com/${match[1]}.png?size=64` : "";
}
