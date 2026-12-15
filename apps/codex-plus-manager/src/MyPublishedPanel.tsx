import { useCallback, useEffect, useId, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { ArchiveRestore, Check, Copy, ExternalLink, EyeOff, Loader2, RefreshCw, Trash2, Wand2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import { t, tf } from "./i18n";
import { ExtensionCard, ExtensionDetailDialog, githubAvatar, useAvailableDetail, type ExtensionDetailInfo, type InstalledCards } from "./ExtensionCard";
import { extensionDeepLinkUrl, ExtensionRemixDialog, type RemixResult } from "./ExtensionEcosystem";
import { extensionImages, type ExtensionListing } from "./extension-ecosystem-model";
import { request as communityRequest } from "./CommunityExtensionsPanel";
import { CxBadge } from "./cx-layout";
import { MenuItem } from "./ManagementPages";
import { errorText } from "./lib/utils";
import { useModalShell } from "./use-modal-shell";
import "./CommunityExtensionsPanel.css";

// 与 crates/codex-plus-core/src/extension_publish.rs 的 list_published 对应。
type PublishedEntry = {
  repo: string;
  name: string | null;
  url: string;
  description: string;
  stars: number;
  pushedAt: string;
  visibility: string;
  archived: boolean;
  /** 带 codexpp-extension topic：社区栏里能看到。 */
  listed: boolean;
  /** 本机发布记录里的拓展 id / 版本（从别的机器发布的没有）。 */
  id: string | null;
  version: string | null;
  preview?: string;
  screenshots?: string[];
};
type Listing = { account: string; entries: PublishedEntry[] };

function request<T>(action: string, payload?: unknown): Promise<T> {
  return invoke<T>("extension_publish_request", { action, payload: payload ?? null });
}

/** 「我发布的」：当前 gh 账号名下的拓展仓库，可下架（去掉 topic）、重新上架、删除仓库。 */
export function MyPublishedPanel({ onOpenUrl, search = "", installedCards, byRepo, onInstalled }: {
  onOpenUrl: (url: string) => void;
  search?: string;
  installedCards: InstalledCards;
  byRepo: Map<string, ExtensionListing>;
  onInstalled: () => Promise<void>;
}) {
  const [listing, setListing] = useState<Listing | null>(null);
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState("");
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [detailEntry, setDetailEntry] = useAvailableDetail(listing?.entries, installedCards);
  const [remix, setRemix] = useState<PublishedEntry | null>(null);

  const sequence = useRef(0);
  const load = useCallback(async () => {
    const current = ++sequence.current;
    setLoading(true);
    setError("");
    try {
      const result = await request<Listing>("mine");
      if (current === sequence.current) setListing(result);
    } catch (failure) {
      if (current === sequence.current) setError(errorText(failure));
    } finally {
      if (current === sequence.current) setLoading(false);
    }
  }, []);

  useEffect(() => {
    const listener = listen<boolean>("codex-plus-user-scripts-changed", ({ payload }) => {
      if (payload) void load();
    });
    void load();
    return () => { void listener.then((unlisten) => unlisten()); };
  }, [load]);

  const run = async (entry: PublishedEntry, action: "unlist" | "relist" | "deleteRepo", done: string) => {
    setBusy(entry.repo);
    setError("");
    setNotice("");
    try {
      await request(action, { repo: entry.repo });
      setNotice(done);
      await load();
    } catch (failure) {
      setError(errorText(failure));
    } finally {
      setBusy("");
    }
  };

  // 下架可以随时重新上架，不再弹确认；说明放在按钮悬停里。删除仓库仍要输入仓库名确认。
  const unlist = (entry: PublishedEntry) => run(entry, "unlist", tf("已下架 {0}", [entry.repo]));

  const [deleting, setDeleting] = useState<PublishedEntry | null>(null);

  const copyInstall = async (entry: PublishedEntry) => {
    try {
      await navigator.clipboard.writeText(extensionDeepLinkUrl(entry.repo));
      setNotice(t("已复制一键安装链接。"));
    } catch {
      setError(t("无法写入剪贴板。"));
    }
  };
  const listingFor = (entry: PublishedEntry) => {
    const listing = byRepo.get(entry.repo.toLowerCase());
    return !entry.id || listing?.id === entry.id ? listing : undefined;
  };
  const query = search.trim().toLocaleLowerCase();
  const entries = (listing?.entries ?? []).filter((entry) => !query || [entry.name, entry.repo, entry.id, entry.description].join(" ").toLocaleLowerCase().includes(query));
  const row = (entry: PublishedEntry) => {
    const local = installedCards.find(entry);
    const listing = listingFor(entry);
    const images = extensionImages(entry, listing);
    const pending = busy === entry.repo;
    const facts = [
      entry.repo,
      tf("★ {0}", [entry.stars]),
      entry.version ? tf("本机发布 v{0}", [entry.version]) : "",
      entry.pushedAt ? tf("更新于 {0}", [entry.pushedAt.slice(0, 10)]) : "",
    ].filter(Boolean).join(" · ");
    const badges = <>
      {entry.visibility && entry.visibility !== "PUBLIC" ? <CxBadge>{t("私有")}</CxBadge> : null}
      {entry.archived ? <CxBadge>{t("已归档")}</CxBadge> : null}
      <CxBadge>{tf("★ {0}", [entry.stars])}</CxBadge>
    </>;
    const coverBadge = <CxBadge tone={entry.listed ? "ok" : "neutral"}>{entry.listed ? t("已上架") : t("已下架")}</CxBadge>;
    const deleteRepo = (
      <MenuItem danger disabled={busy !== ""} onClick={() => setDeleting(entry)}>
        <span className="ext-row-menu-item"><Trash2 size={14} />{t("删除仓库")}</span>
      </MenuItem>
    );
    const menu = <>
      <MenuItem onClick={() => void copyInstall(entry)}>
        <span className="ext-row-menu-item"><Copy size={14} />{t("复制一键安装链接")}</span>
      </MenuItem>
      {!local ? (
        <MenuItem disabled={busy !== ""} onClick={() => setRemix(entry)}>
          <span className="ext-row-menu-item"><Wand2 size={14} />{t("用 AI 改造（Remix）")}</span>
        </MenuItem>
      ) : null}
    </>;
    if (local) return installedCards.render(local, {
      listing: entry, published: true, badges, coverBadge, menu, busy: pending, deleteRepo, onPublished: load,
      maintenance: (
        <MenuItem disabled={busy !== ""} onClick={() => void (entry.listed ? unlist(entry) : run(entry, "relist", tf("已重新上架 {0}，社区列表刷新后可见", [entry.repo])))}>
          <span className="ext-row-menu-item">{entry.listed ? <EyeOff size={14} /> : <ArchiveRestore size={14} />}{entry.listed ? t("下架") : t("重新上架")}</span>
        </MenuItem>
      ),
      metadata: [
        { label: t("我发布的"), value: coverBadge },
        { label: t("更新时间"), value: entry.pushedAt?.slice(0, 10) },
      ],
    });
    return (
      <ExtensionCard
        badges={badges}
        coverBadge={coverBadge}
        description={entry.description}
        dimmed={!entry.listed}
        footMeta={listing?.author || entry.repo.split("/")[0]}
        footVersion={entry.version || listing?.version || undefined}
        icon={listing?.icon || githubAvatar(entry.repo)}
        preview={images[0]}
        key={entry.repo}
        link={{ url: entry.url, text: t("GitHub 仓库") }}
        subtitle={entry.repo}
        menu={<>{menu}{deleteRepo}</>}
        meta={facts}
        name={entry.name || entry.id || entry.repo.split("/")[1]}
        onOpenDetail={() => setDetailEntry(entry)}
        onOpenUrl={onOpenUrl}
        primary={
          entry.listed ? (
            <button className="cx-secondary" disabled={busy !== ""} onClick={() => void unlist(entry)} title={tf("下架后 {0} 不再出现在社区拓展里，已安装的用户不受影响；仓库和 release 都保留，之后可以重新上架。", [entry.repo])} type="button">
              {pending ? <Loader2 className="animate-spin" /> : <EyeOff />}
              {t("下架")}
            </button>
          ) : (
            <button className="cx-secondary" disabled={busy !== ""} onClick={() => void run(entry, "relist", tf("已重新上架 {0}，社区列表刷新后可见", [entry.repo]))} type="button">
              {pending ? <Loader2 className="animate-spin" /> : <ArchiveRestore />}
              {t("重新上架")}
            </button>
          )
        }
      />
    );
  };
  return (
    <>
      {error ? <div className="community-ext-notice is-error" role="alert">{error}</div> : null}
      {notice ? <div className="community-ext-notice" role="status">{notice}</div> : null}
      <section className="ext-market-shelf">
        <header className="ext-market-shelf-head">
          <h2>
            <span title={t("列出当前 gh 账号名下带 codexpp-extension 标签的仓库，以及从本机发布、已下架的仓库。下架只是去掉标签，仓库保留；删除仓库不可恢复。")}>{listing?.account ? tf("GitHub 账号 {0} 发布的拓展", [listing.account]) : t("我发布的拓展")}</span>
            {listing ? <span className="ext-market-shelf-count">{entries.length}</span> : null}
          </h2>
          <div className="ext-market-shelf-aside">
            <button aria-label={t("刷新")} className="mg-icon-button" disabled={loading || busy !== ""} onClick={() => void load()} title={t("刷新")} type="button">
              {loading ? <Loader2 className="animate-spin" size={14} /> : <RefreshCw size={14} />}
            </button>
          </div>
        </header>
        {entries.length ? (
          <div className="ext-market-grid">{entries.map(row)}</div>
        ) : (
          <p className="ext-market-empty" role="status">
            {loading ? t("正在读取…") : listing?.entries?.length ? t("没有匹配的拓展。") : `${t("还没有发布过拓展。")} ${t("在「本地」里点拓展包的「…」→「发布到 GitHub」。")}`}
          </p>
        )}
      </section>
      <ExtensionDetailDialog
        detail={detailEntry ? (() => {
          const title = detailEntry.name || detailEntry.id || detailEntry.repo.split("/")[1];
          const listing = listingFor(detailEntry);
          const detailInfo: ExtensionDetailInfo = {
            name: title,
            subtitle: [detailEntry.repo, `★ ${detailEntry.stars}`].filter(Boolean).join(" · "),
            icon: listing?.icon || githubAvatar(detailEntry.repo),
            images: extensionImages(detailEntry, listing),
            readme: { repo: detailEntry.repo },
            badges: (
              <>
                <CxBadge tone={detailEntry.listed ? "ok" : "neutral"}>{detailEntry.listed ? t("已上架") : t("已下架")}</CxBadge>
                {detailEntry.visibility && detailEntry.visibility !== "PUBLIC" ? <CxBadge>{t("私有")}</CxBadge> : null}
                {detailEntry.archived ? <CxBadge>{t("已归档")}</CxBadge> : null}
              </>
            ),
            description: detailEntry.description,
            metadata: [
              { label: t("状态"), value: t("未安装") },
              { label: t("标识"), value: detailEntry.id || listing?.id },
              { label: t("仓库"), value: <button className="ext-detail-repo-link" onClick={() => onOpenUrl(detailEntry.url)} type="button">{detailEntry.repo}<ExternalLink size={12} /></button> },
              { label: t("版本"), value: detailEntry.version ? `v${detailEntry.version}` : "" },
              { label: t("更新时间"), value: detailEntry.pushedAt ? detailEntry.pushedAt.slice(0, 10) : "" },
            ],
            actions: (
              <>
                <button
                  className="cx-secondary"
                  onClick={() => void copyInstall(detailEntry)}
                  type="button"
                >
                  <Copy aria-hidden="true" />{t("复制安装链接")}
                </button>
                <button className="cx-secondary" onClick={() => onOpenUrl(detailEntry.url)} type="button">
                  <ExternalLink aria-hidden="true" />GitHub
                </button>
                {detailEntry.listed ? (
                  <button className="cx-secondary" disabled={busy !== ""} onClick={() => { const target = detailEntry; setDetailEntry(null); void unlist(target); }} type="button">
                    <EyeOff aria-hidden="true" />{t("下架")}
                  </button>
                ) : (
                  <button className="cx-primary" disabled={busy !== ""} onClick={() => { const target = detailEntry; setDetailEntry(null); void run(target, "relist", tf("已重新上架 {0}，社区列表刷新后可见", [target.repo])); }} type="button">
                    <ArchiveRestore aria-hidden="true" />{t("重新上架")}
                  </button>
                )}
              </>
            ),
          };
          return detailInfo;
        })() : null}
        onClose={() => setDetailEntry(null)}
      />
      {remix ? (
        <ExtensionRemixDialog
          onClose={() => setRemix(null)}
          onCreated={onInstalled}
          onRun={(idea) => communityRequest<RemixResult>("remix", { repo: remix.repo, idea })}
          targetLabel={remix.repo}
          targetName={remix.name || remix.id || remix.repo}
        />
      ) : null}
      {deleting ? (
        <DeleteRepoDialog
          onCancel={() => setDeleting(null)}
          onConfirm={() => {
            const entry = deleting;
            setDeleting(null);
            void run(entry, "deleteRepo", tf("已删除仓库 {0}", [entry.repo]));
          }}
          repo={deleting.repo}
        />
      ) : null}
    </>
  );
}

/**
 * 删除仓库的确认框：仓库名放在可选中的 code 里并带「复制」按钮，粘贴进输入框、完全一致后才能删。
 * 不用通用的 appPrompt：那里的说明文字不能选中，用户只能手打仓库名。
 */
function DeleteRepoDialog({ repo, onCancel, onConfirm }: { repo: string; onCancel: () => void; onConfirm: () => void }) {
  const [value, setValue] = useState("");
  const [copied, setCopied] = useState(false);
  const matches = value.trim() === repo;
  const titleId = useId();
  const { backdropProps, dialogProps } = useModalShell<HTMLDivElement>({ onClose: onCancel, labelledBy: titleId });
  const copy = () => {
    void navigator.clipboard?.writeText(repo).then(() => {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    }).catch(() => undefined);
  };
  return (
    <div className="modal-backdrop app-dialog-backdrop" {...backdropProps}>
      <div className="modal-card confirm-modal app-dialog" data-danger {...dialogProps}>
        <div className="modal-head">
          <div>
            <h2 id={titleId}>{t("删除 GitHub 仓库")}</h2>
          </div>
          <button aria-label={t("关闭")} className="toast-close" onClick={onCancel} type="button">×</button>
        </div>
        <div className="confirm-modal-body">
          <p className="modal-message app-dialog-message">{t("将永久删除这个 GitHub 仓库（含所有提交、release 和 star），无法恢复；本机的拓展包不会被删除。确认请把仓库名粘贴到下面：")}</p>
          <div className="my-published-repo-copy">
            <code>{repo}</code>
            <Button onClick={copy} size="sm" type="button" variant="secondary">
              {copied ? <Check className="h-4 w-4" /> : <Copy className="h-4 w-4" />}
              {copied ? t("已复制") : t("复制")}
            </Button>
          </div>
          <input
            className="app-dialog-input"
            data-autofocus
            onChange={(event) => setValue(event.currentTarget.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter" && matches) {
                event.preventDefault();
                onConfirm();
              }
            }}
            placeholder={repo}
            value={value}
          />
        </div>
        <div className="app-dialog-actions">
          <Button onClick={onCancel} variant="secondary">{t("取消")}</Button>
          <Button className="app-dialog-danger" disabled={!matches} onClick={onConfirm}>{t("永久删除")}</Button>
        </div>
      </div>
    </div>
  );
}
