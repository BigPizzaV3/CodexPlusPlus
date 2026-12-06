import { useCallback, useEffect, useId, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Copy, Download, Globe, Loader2, RefreshCw, ShieldAlert, ShieldCheck, Star, Wand2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import { CxBadge, CxBanner, CxCard, CxEmpty, CxSection } from "./cx-layout";
import { MenuItem } from "./ManagementPages";
import { Switch } from "./gateway-ui";
import { t, tf } from "./i18n";
import { ExtensionCard } from "./ExtensionCard";
import { CurationReviewDialog, useCurationStatus } from "./ExtensionCuration";
import {
  ExtensionPreviewModal,
  ExtensionRemixDialog,
  StarterPacksBar,
  WEB_PLAZA_BASE_URL,
  extensionDeepLinkUrl,
  extensionWebPlazaUrl,
  resolveSafetyProfile,
  safetyTone,
  type RemixResult,
  type SafetyProfile,
} from "./ExtensionEcosystem";
import { errorText } from "./lib/utils";
import { useModalShell } from "./use-modal-shell";
import "./CommunityExtensionsPanel.css";

// 与 crates/codex-plus-core/src/extension_discovery.rs 的 manifest_permissions 对应。
// 后加的字段都是可选的：社区列表有缓存，旧缓存里的条目没有它们。
export type Permissions = {
  backend: string | null;
  backendHttp?: boolean;
  schedules?: number;
  launchBefore?: string | null;
  launchAfter?: string | null;
  launchArgs?: string[];
  mcpServers?: string[];
  dsh?: string | null;
  hooks: { event: string; matcher: string }[];
  toolPipeline?: number;
  gatewayRequest: number;
  gatewayResponse: number;
  gatewayError?: number;
  gatewayReplaces?: string[];
  providers?: string[];
  tools: string[];
  skills?: string[];
  agents?: string[];
  prompts?: string[];
  instructions?: boolean;
  replaces?: string[];
  managerReplaces?: string[];
  managerData?: string[];
  routes: string[];
  preload?: string[];
  renderer: string[];
};
// channel 为 "local"：本机就是这个仓库的源码（自己写的、从这里发布的），不是从 GitHub 装的。
type Installed = { version: string; tag: string | null; sha: string; fromDefaultBranch: boolean; channel?: Channel | "local" } | null;
/** 安装渠道：社区（未审核）、精选（锁定到审核过的提交）、官方。 */
export type Channel = "community" | "curated" | "official";
type Entry = {
  repo: string;
  url: string;
  owner: string;
  ownerAvatar: string;
  description: string;
  stars: number;
  license: string;
  pushedAt: string;
  id: string;
  name: string;
  version: string;
  author: string;
  homepage: string;
  icon: string;
  preview?: string;
  screenshots?: string[];
  keywords: string[];
  engine: number | string;
  compatible: boolean;
  permissions: Permissions;
  safetyProfile?: SafetyProfile;
  lowQuality?: boolean;
  installed: Installed;
  /** 精选清单给出的警示：与官方 / 精选拓展同 id、自称官方。 */
  warnings?: string[];
};
type Listing = {
  enabled: boolean;
  entries: Entry[];
  fetchedAt: number;
  stale: boolean;
  problems: string[];
  message: string;
};
export type Prepared = {
  token: string;
  repo: string;
  id: string;
  name: string;
  version: string;
  tag: string | null;
  sha: string;
  fromDefaultBranch: boolean;
  fromAsset: boolean;
  permissions: Permissions;
  safetyProfile?: SafetyProfile;
  /** 本机已装着的同 id 包声明的能力（更新、重新安装、替换时有）；没装时为 null。 */
  previousPermissions?: Permissions | null;
  channel?: Channel;
  conflict: { source: "local" | "github"; repo?: string; channel?: Channel } | null;
};
export type CommunitySort = "stars" | "updated" | "name";

export function request<T>(action: string, payload?: unknown): Promise<T> {
  return invoke<T>("extension_community_request", { action, payload: payload ?? null });
}

function engineWarning(engine: Entry["engine"]): string {
  return typeof engine === "number"
    ? tf("需要拓展 API v{0}，请先更新 Codex++", [engine])
    : tf("需要 Codex++ {0}，当前版本不兼容", [engine]);
}

/**
 * 按风险从高到低列出声明的能力；空数组表示清单什么也没声明。
 * 高：在页面之外以你的用户权限运行，或能看到 / 改写模型请求与工具调用；中：改 Codex 的配置与行为；低：只在页面里。
 * Codex 页内的安装确认框（40-backend-settings.js 的 codexPlusPackagePermissionLines）是同一套文案，改这里要同步改那边。
 */
export function permissionLines(permissions: Permissions, previous?: Permissions | null): PermissionLine[] {
  const lines = describePermissions(permissions);
  if (!previous) return lines;
  // 已装着旧版本：按文案逐条比，旧版本没有的就是这一版新增（或改了内容）的能力。
  const before = new Set(describePermissions(previous).map((line) => line.text));
  return lines.map((line) => (before.has(line.text) ? line : { ...line, added: true }));
}

export type PermissionLine = { risk: "high" | "medium" | "low"; text: string; added?: boolean };

function describePermissions(permissions: Permissions): PermissionLine[] {
  const lines: PermissionLine[] = [];
  const list = (items?: string[]) => (items ?? []).join("、");
  if (permissions.backend) {
    lines.push({ risk: "high", text: tf("常驻后台进程 {0}：可读写本机文件、访问网络", [permissions.backend]) });
    if (permissions.backendHttp) lines.push({ risk: "high", text: t("后台处理本机 HTTP 请求：本机其它程序可以调用它") });
    if (permissions.schedules) lines.push({ risk: "medium", text: tf("定时任务 {0} 条：按时调用它的后台", [permissions.schedules]) });
  }
  if (permissions.launchBefore) lines.push({ risk: "high", text: tf("启动前脚本 {0}：每次启动 Codex 前在本机运行，可读写本机文件、访问网络", [permissions.launchBefore]) });
  if (permissions.launchAfter) lines.push({ risk: "high", text: tf("退出后脚本 {0}：每次 Codex 退出后在本机运行，可读写本机文件、访问网络", [permissions.launchAfter]) });
  if (permissions.mcpServers?.length) lines.push({ risk: "high", text: tf("MCP 服务器 {0}：写进 Codex 配置，由 Codex 在本机启动它指定的命令", [list(permissions.mcpServers)]) });
  if (permissions.dsh) lines.push({ risk: "high", text: tf("dsh 插件 {0}：插件代码在本机常驻进程里运行", [permissions.dsh]) });
  for (const hook of permissions.hooks) {
    lines.push({ risk: "high", text: hook.matcher ? tf("Codex 钩子 {0}（匹配 {1}）：可拦截或改写工具调用", [hook.event, hook.matcher]) : tf("Codex 钩子 {0}：可拦截或改写工具调用", [hook.event]) });
  }
  if (permissions.toolPipeline) lines.push({ risk: "high", text: tf("工具调用管线 {0} 个：可改参数、拦截、代为执行工具调用或改写结果", [permissions.toolPipeline]) });
  if (permissions.gatewayRequest) lines.push({ risk: "high", text: tf("网关请求中间件 {0} 个：可读取并改写发往模型的完整请求", [permissions.gatewayRequest]) });
  if (permissions.gatewayResponse) lines.push({ risk: "high", text: tf("网关响应中间件 {0} 个：可读取并改写模型回复", [permissions.gatewayResponse]) });
  if (permissions.gatewayError) lines.push({ risk: "high", text: tf("网关失败重试 {0} 个：请求失败后可改写并重发", [permissions.gatewayError]) });
  if (permissions.gatewayReplaces?.length) {
    lines.push({
      risk: "high",
      text: permissions.gatewayReplaces.includes("builtin:auth-headers")
        ? tf("关掉内置网关环节 {0}：由它接管，其中鉴权头会把供应商 Key 交给它", [list(permissions.gatewayReplaces)])
        : tf("关掉内置网关环节 {0}：由它接管", [list(permissions.gatewayReplaces)]),
    });
  }
  if (permissions.providers?.length) lines.push({ risk: "high", text: tf("模型供应商 {0}：并入供应商池，选用时请求发往它指定的地址", [list(permissions.providers)]) });
  if (permissions.tools.length) lines.push({ risk: "medium", text: tf("模型工具：{0}", [permissions.tools.join("、")]) });
  if (permissions.launchArgs?.length) lines.push({ risk: "medium", text: tf("Codex 启动参数：{0}", [permissions.launchArgs.join(" ")]) });
  if (permissions.instructions) lines.push({ risk: "medium", text: t("全局指令：追加到 Codex 的系统指令") });
  if (permissions.skills?.length) lines.push({ risk: "medium", text: tf("Skills：{0}（同步进 Codex 的技能目录）", [list(permissions.skills)]) });
  if (permissions.agents?.length) lines.push({ risk: "medium", text: tf("子 Agent：{0}", [list(permissions.agents)]) });
  if (permissions.prompts?.length) lines.push({ risk: "medium", text: tf("提示词：{0}", [list(permissions.prompts)]) });
  if (permissions.replaces?.length) lines.push({ risk: "medium", text: tf("顶替内置拓展 {0}：对应的内置功能停用，由它接管", [list(permissions.replaces)]) });
  if (permissions.managerReplaces?.length) lines.push({ risk: "medium", text: tf("顶替管理器页面：{0}", [list(permissions.managerReplaces)]) });
  if (permissions.managerData?.length) lines.push({ risk: "medium", text: tf("读取管理器数据：{0}", [list(permissions.managerData)]) });
  for (const route of permissions.routes) lines.push({ risk: "medium", text: tf("本地路由 {0}", [route]) });
  if (permissions.preload?.length) lines.push({ risk: "medium", text: tf("页面最早期脚本 {0}：在 Codex 自己的脚本之前运行", [list(permissions.preload)]) });
  if (permissions.renderer.length) lines.push({ risk: "low", text: tf("在 Codex 页面里运行脚本：{0}", [permissions.renderer.join("、")]) });
  return lines;
}

export function riskBadges(permissions: Permissions): string[] {
  const badges: string[] = [];
  if (permissions.backend || permissions.dsh) badges.push(t("后台进程"));
  if (permissions.launchBefore || permissions.launchAfter) badges.push(t("启动脚本"));
  if (permissions.mcpServers?.length) badges.push("MCP");
  if (permissions.hooks.length || permissions.toolPipeline) badges.push(t("钩子"));
  if (permissions.gatewayRequest || permissions.gatewayResponse || permissions.gatewayError || permissions.gatewayReplaces?.length || permissions.providers?.length) badges.push(t("网关"));
  if (permissions.tools.length) badges.push(t("模型工具"));
  return badges;
}

function versionText(installed: NonNullable<Installed>): string {
  return installed.fromDefaultBranch ? tf("{0}（{1}）", [installed.version, installed.sha.slice(0, 7)]) : installed.tag || installed.version;
}

function minutesAgo(seconds: number): number {
  return Math.max(0, Math.floor((Date.now() / 1000 - seconds) / 60));
}

/** 搜索、排序由拓展页的工具条统一控制，与精选合在「市场」一处浏览；支持按仓库去重。 */
export function CommunityExtensionsPanel({
  search,
  sort,
  onInstalled,
  onCurated,
  onOpenUrl,
  excludeRepos,
  embedded = false,
  hideEmpty = false,
  refreshNonce = 0,
  onCountChange,
  onMatchCountChange,
}: {
  search: string;
  sort: CommunitySort;
  onInstalled: () => Promise<void>;
  onCurated?: () => Promise<void>;
  onOpenUrl: (url: string) => void;
  /** 已在精选栏展示的仓库（小写 owner/repo），合并视图下自动去重。 */
  excludeRepos?: string[];
  /** 嵌入在「市场」合并视图下展示时，用「社区 · 已安装 / 可安装」区分分节并避免重复空态。 */
  embedded?: boolean;
  /** 合并视图下精选区域已有匹配结果时，社区无匹配不重复画空卡片。 */
  hideEmpty?: boolean;
  /** 外部「刷新列表」触发强制重载社区缓存。 */
  refreshNonce?: number;
  /** 回传去重后的社区可见总数（用于「市场」胶囊计数）。 */
  onCountChange?: (count: number | null) => void;
  /** 回传当前筛选后的社区匹配条数（用于协调合并视图空态）。 */
  onMatchCountChange?: (count: number) => void;
}) {
  const [listing, setListing] = useState<Listing | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [preparing, setPreparing] = useState("");
  const [prepared, setPrepared] = useState<Prepared | null>(null);
  // 维护者（gh 账号对市场仓库有写权限）才有「审核」入口。
  const curation = useCurationStatus();
  const [reviewing, setReviewing] = useState("");
  const [safetyFilter, setSafetyFilter] = useState<"all" | "appearance" | "readonly" | "withPreview">("all");
  const [showHiddenLowQuality, setShowHiddenLowQuality] = useState(false);
  const [previewTarget, setPreviewTarget] = useState<{ name: string; images: string[] } | null>(null);
  const [remixTarget, setRemixTarget] = useState<{ name: string; repo: string } | null>(null);

  const load = useCallback(async (force: boolean) => {
    setLoading(true);
    setError("");
    try {
      setListing(await request<Listing>("list", { force }));
    } catch (failure) {
      setError(errorText(failure));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load(refreshNonce > 0);
  }, [load, refreshNonce]);

  const excludedRepoSet = useMemo(
    () => new Set((excludeRepos ?? []).map((repo) => repo.toLowerCase())),
    [excludeRepos],
  );

  const dedupedTotalCount = useMemo(() => {
    if (!listing) return null;
    if (!listing.enabled) return 0;
    return listing.entries.filter((entry) => {
      if (excludedRepoSet.has(entry.repo.toLowerCase())) return false;
      return !entry.lowQuality || Boolean(entry.installed);
    }).length;
  }, [listing, excludedRepoSet]);

  useEffect(() => {
    onCountChange?.(dedupedTotalCount);
  }, [dedupedTotalCount, onCountChange]);

  const { entries, hiddenLowQualityCount } = useMemo(() => {
    const query = search.trim().toLocaleLowerCase();
    let hiddenCount = 0;
    const list = (listing?.entries ?? []).filter((entry) => {
      if (excludedRepoSet.has(entry.repo.toLowerCase())) return false;
      const matched = !query || [entry.name, entry.id, entry.repo, entry.description, entry.author, ...entry.keywords].join(" ").toLocaleLowerCase().includes(query);
      if (!matched) return false;
      // 非搜索状态下默认隐藏明显测试/占位仓库，保持社区列表整洁。
      if (!query && !showHiddenLowQuality && entry.lowQuality && !entry.installed) {
        hiddenCount += 1;
        return false;
      }
      if (safetyFilter === "withPreview") {
        return Boolean(entry.preview || entry.screenshots?.length);
      }
      if (safetyFilter === "appearance" || safetyFilter === "readonly") {
        const profile = resolveSafetyProfile(entry.permissions, entry.safetyProfile);
        return profile.level === safetyFilter;
      }
      return true;
    });
    const sorted = [...list];
    if (sort === "updated") sorted.sort((a, b) => b.pushedAt.localeCompare(a.pushedAt));
    else if (sort === "name") sorted.sort((a, b) => a.name.localeCompare(b.name));
    else sorted.sort((a, b) => b.stars - a.stars);
    // 需要更新 Codex++ 的排到最后。
    return {
      entries: sorted.sort((a, b) => Number(b.compatible) - Number(a.compatible)),
      hiddenLowQualityCount: hiddenCount,
    };
  }, [listing, excludedRepoSet, search, sort, safetyFilter, showHiddenLowQuality]);

  useEffect(() => {
    onMatchCountChange?.(listing?.enabled === false ? 0 : entries.length);
  }, [entries.length, listing?.enabled, onMatchCountChange]);

  const installedRepos = useMemo(() => {
    const set = new Set<string>();
    for (const entry of listing?.entries ?? []) {
      if (entry.installed) set.add(entry.repo.toLowerCase());
    }
    return set;
  }, [listing]);

  const setEnabled = async (enabled: boolean) => {
    setError("");
    try {
      setListing(await request<Listing>("setEnabled", { enabled }));
      if (enabled) void load(false);
    } catch (failure) {
      setError(errorText(failure));
    }
  };

  const prepareRepo = async (repo: string) => {
    setPreparing(repo);
    setError("");
    setNotice("");
    try {
      setPrepared(await request<Prepared>("prepare", { repo }));
    } catch (failure) {
      setError(tf("准备安装 {0} 失败：{1}", [repo, errorText(failure)]));
    } finally {
      setPreparing("");
    }
  };

  const prepare = async (entry: Entry) => {
    await prepareRepo(entry.repo);
  };

  const copyText = async (text: string, label: string) => {
    try {
      await navigator.clipboard.writeText(text);
      setNotice(tf("已复制{0}。", [label]));
    } catch {
      setError(t("无法写入剪贴板。"));
    }
  };

  const cancel = () => {
    if (prepared) void request("discard", { token: prepared.token }).catch(() => undefined);
    setPrepared(null);
  };

  const install = async (enable: boolean) => {
    if (!prepared) return;
    const target = prepared;
    setPrepared(null);
    setPreparing(target.repo);
    try {
      const result = await request<{ hooksAdded?: boolean; hooksError?: string | null }>("install", { token: target.token, enable, replace: target.conflict !== null });
      const parts = [enable ? t("拓展已安装并启用。") : t("拓展已安装，尚未启用，可在「本地拓展」里启用。")];
      if (result.hooksError) parts.push(tf("Codex 钩子配置未能同步：{0}", [result.hooksError]));
      else if (result.hooksAdded) parts.push(t("Codex 配置里新增了「Codex++ 拓展钩子」，请在 Codex 的 Hooks 设置里信任一次，新开对话生效。"));
      setNotice(`${target.name} ${target.tag ?? target.sha.slice(0, 7)}：${parts.join("")}`);
      await onInstalled();
      await load(false);
    } catch (failure) {
      setError(tf("安装 {0} 失败：{1}", [target.repo, errorText(failure)]));
    } finally {
      setPreparing("");
    }
  };

  const enabled = listing?.enabled ?? true;
  const row = (entry: Entry) => {
    const facts = [
      entry.author || entry.owner,
      entry.version ? `v${entry.version}` : "",
      entry.license,
      entry.pushedAt ? tf("更新于 {0}", [entry.pushedAt.slice(0, 10)]) : "",
      !entry.compatible ? engineWarning(entry.engine) : "",
    ].filter(Boolean).join(" · ");
    const local = entry.installed?.channel === "local";
    const safety = resolveSafetyProfile(entry.permissions, entry.safetyProfile);
    const images = [entry.preview, ...(entry.screenshots ?? [])].filter((item, idx, arr): item is string => Boolean(item) && arr.indexOf(item) === idx);
    return (
      <ExtensionCard
        badges={
          <>
            {embedded ? <CxBadge title={t("来自 GitHub 社区，未经 Codex++ 审核")}>{t("社区")}</CxBadge> : null}
            <CxBadge title={t("GitHub 星数")}><Star size={11} />{entry.stars}</CxBadge>
            <CxBadge title={safety.summary} tone={safetyTone(safety.level)}>{safety.label}</CxBadge>
            {riskBadges(entry.permissions).map((badge) => <CxBadge key={badge} title={t("安装前会列出它要的全部权限")}>{badge}</CxBadge>)}
            {entry.warnings?.length ? <CxBadge title={entry.warnings.join("\n")} tone="danger">{t("可疑")}</CxBadge> : null}
            {!entry.compatible ? <CxBadge title={facts} tone="warn">{t("需要更新 Codex++")}</CxBadge> : null}
          </>
        }
        description={entry.description}
        dimmed={!entry.compatible}
        icon={entry.icon || entry.ownerAvatar}
        key={entry.repo}
        link={{ url: entry.url, text: entry.repo }}
        menu={
          <>
            <MenuItem onClick={() => setRemixTarget({ name: entry.name, repo: entry.repo })}>
              <span className="ext-row-menu-item"><Wand2 size={14} />{t("用 AI 改造（Remix）")}</span>
            </MenuItem>
            <MenuItem onClick={() => void copyText(extensionWebPlazaUrl(entry.repo), t("拓展广场分享链接"))}>
              <span className="ext-row-menu-item"><Copy size={14} />{t("复制拓展广场链接")}</span>
            </MenuItem>
            <MenuItem onClick={() => void copyText(extensionDeepLinkUrl(entry.repo), t("一键安装链接"))}>
              <span className="ext-row-menu-item"><Download size={14} />{t("复制一键安装链接")}</span>
            </MenuItem>
            {entry.installed && !local ? (
              <MenuItem disabled={!entry.compatible || preparing !== ""} onClick={() => void prepare(entry)}>
                <span className="ext-row-menu-item"><Download size={14} />{t("重新安装")}</span>
              </MenuItem>
            ) : null}
            {curation?.maintainer ? (
              <MenuItem disabled={reviewing !== ""} onClick={() => setReviewing(entry.repo)}>
                <span className="ext-row-menu-item"><ShieldCheck size={14} />{t("审核")}</span>
              </MenuItem>
            ) : null}
          </>
        }
        meta={facts}
        name={entry.name}
        onOpenUrl={onOpenUrl}
        onPreview={images.length ? () => setPreviewTarget({ name: entry.name, images }) : undefined}
        preview={images[0]}
        primary={
          // 本机源码不给安装按钮：从 GitHub 重装会覆盖本机源码；已安装的重装收进菜单。
          entry.installed ? null : (
            <button className="cx-secondary" disabled={!entry.compatible || preparing !== ""} onClick={() => void prepare(entry)} type="button">
              {preparing === entry.repo ? <Loader2 className="animate-spin" /> : <Download />}
              {t("安装")}
            </button>
          )
        }
        status={
          local
            ? { text: tf("本机源码 {0}", [entry.installed!.version]), title: t("你在本机编写并发布的拓展，在「本地拓展」里管理") }
            : entry.installed
            ? { text: tf("已安装 {0}", [versionText(entry.installed)]) }
            : null
        }
        tags={entry.keywords}
      />
    );
  };
  const installed = entries.filter((entry) => entry.installed);
  const available = entries.filter((entry) => !entry.installed);
  const refreshed = enabled && listing?.fetchedAt ? (
    <>
      <span title={listing.problems.length ? tf("{0} 个仓库暂时读不到，下次刷新再试", [listing.problems.length]) : undefined}>
        {tf("列表更新于 {0} 分钟前", [minutesAgo(listing.fetchedAt)])}
      </span>
      <button aria-label={t("刷新")} className="mg-icon-button" disabled={loading} onClick={() => void load(true)} title={t("刷新")} type="button">
        {loading ? <Loader2 className="animate-spin" size={14} /> : <RefreshCw size={14} />}
      </button>
    </>
  ) : null;
  return (
    <>
      {/* 未审核提醒和「显示社区拓展」开关合成一条；长说明放进悬停。 */}
      <CxBanner
        detail={<span title={t("这里列出 GitHub 上打了 codexpp-extension 标签的拓展包仓库。作者可以在新版本里加入任意代码，只安装你信任的作者的拓展。安装时锁定到作者发布的版本，并在安装前列出它要的权限。")}>{t("只安装你信任的作者的拓展；安装前会列出它要的权限。")}</span>}
        icon={<ShieldAlert />}
        title={t("社区拓展未经 Codex++ 审核")}
        tone="warn"
      >
        <Switch label={t("显示社区拓展")} on={enabled} onToggle={() => void setEnabled(!enabled)} />
      </CxBanner>
      {listing?.message ? <div className={`community-ext-notice${listing.stale ? " is-error" : ""}`}>{listing.message}</div> : null}
      {error ? <div className="community-ext-notice is-error" role="alert">{error}</div> : null}
      {notice ? <div className="community-ext-notice" role="status">{notice}</div> : null}
      {enabled ? (
        <div className="community-ext-filter-bar">
          <div aria-label={t("按安全级别筛选")} className="community-ext-filter-pills" role="group">
            {(
              [
                ["all", t("全部")],
                ["appearance", t("仅改外观")],
                ["readonly", t("只读本地")],
                ["withPreview", t("带预览图")],
              ] as const
            ).map(([key, label]) => (
              <button
                aria-pressed={safetyFilter === key}
                className="community-ext-filter-pill"
                data-active={safetyFilter === key ? "true" : undefined}
                key={key}
                onClick={() => setSafetyFilter(key)}
                type="button"
              >
                {label}
              </button>
            ))}
          </div>
          <button className="cx-link" onClick={() => onOpenUrl(WEB_PLAZA_BASE_URL)} type="button">
            <Globe size={13} style={{ display: "inline", verticalAlign: "-2px", marginRight: 4 }} />
            {t("在 Web 拓展广场浏览 ↗")}
          </button>
        </div>
      ) : null}
      {enabled && !search.trim() && safetyFilter === "all" ? (
        <StarterPacksBar installedRepos={installedRepos} onPrepareRepo={(repo) => void prepareRepo(repo)} preparingRepo={preparing} />
      ) : null}
      {enabled && installed.length ? (
        <CxSection aside={refreshed} count={installed.length} title={embedded ? t("社区 · 已安装") : t("已安装")}>
          <CxCard>{installed.map(row)}</CxCard>
        </CxSection>
      ) : null}
      {enabled && available.length ? (
        <CxSection aside={installed.length ? null : refreshed} count={available.length} title={embedded ? t("社区 · 可安装") : t("可安装")}>
          <CxCard>{available.map(row)}</CxCard>
        </CxSection>
      ) : null}
      {enabled && hiddenLowQualityCount > 0 ? (
        <div className="community-ext-hidden-row">
          <span>{tf("已自动折叠 {0} 个测试或无说明的占位仓库。", [hiddenLowQualityCount])}</span>
          <button className="cx-link" onClick={() => setShowHiddenLowQuality(true)} type="button">{t("展开查看")}</button>
        </div>
      ) : null}
      {!enabled ? (
        embedded ? null : (
          <CxCard>
            <CxEmpty title={t("社区拓展已关闭，不会访问 GitHub。")}>
              <button className="cx-secondary" onClick={() => void setEnabled(true)} type="button">{t("显示社区拓展")}</button>
            </CxEmpty>
          </CxCard>
        )
      ) : !entries.length && !(embedded && hideEmpty && !loading && safetyFilter === "all") ? (
        <CxCard>
          <CxEmpty title={loading ? t("正在读取社区拓展…") : listing?.entries.length ? t("没有匹配的拓展。") : t("还没有社区拓展。给仓库加上 codexpp-extension 标签即可出现在这里。")} />
        </CxCard>
      ) : null}
      {prepared ? <InstallDialog onCancel={cancel} onInstall={(enable) => void install(enable)} prepared={prepared} /> : null}
      {previewTarget ? <ExtensionPreviewModal images={previewTarget.images} name={previewTarget.name} onClose={() => setPreviewTarget(null)} /> : null}
      {remixTarget ? (
        <ExtensionRemixDialog
          onClose={() => setRemixTarget(null)}
          onCreated={onInstalled}
          onRun={(idea) => request<RemixResult>("remix", { repo: remixTarget.repo, idea })}
          targetLabel={remixTarget.repo}
          targetName={remixTarget.name}
        />
      ) : null}
      {reviewing ? (
        <CurationReviewDialog
          onApproved={(message) => {
            setReviewing("");
            setNotice(message);
            // 收录后它会从社区栏移到精选栏。
            void load(false);
            void onCurated?.();
          }}
          onClose={() => setReviewing("")}
          onOpenUrl={onOpenUrl}
          repo={reviewing}
        />
      ) : null}
    </>
  );
}

export function InstallDialog({ prepared, onCancel, onInstall }: { prepared: Prepared; onCancel: () => void; onInstall: (enable: boolean) => void }) {
  // 装上就启用：大多数人装了就是要用，不想用的可以在这里取消勾选。
  const [enable, setEnable] = useState(true);
  const lines = permissionLines(prepared.permissions, prepared.previousPermissions);
  const safety = resolveSafetyProfile(prepared.permissions, prepared.safetyProfile);
  const addedCount = lines.filter((line) => line.added).length;
  // 精选 / 官方拓展审核过，不用危险样式吓人；社区拓展保持红色确认。
  const reviewed = prepared.channel === "official" || prepared.channel === "curated";
  // 已装的官方 / 精选版本不能被社区里同 id 的拓展替换：后端会拒绝（extension_discovery.rs），这里只给「关闭」。
  const blocked = Boolean(prepared.conflict && prepared.conflict.source === "github" && prepared.conflict.channel
    && prepared.conflict.channel !== "community" && prepared.channel === "community");
  const titleId = useId();
  const { backdropProps, dialogProps } = useModalShell<HTMLDivElement>({ onClose: onCancel, labelledBy: titleId });
  return (
    <div className="modal-backdrop app-dialog-backdrop" {...backdropProps}>
      <div className="modal-card confirm-modal app-dialog community-ext-dialog" data-danger={reviewed || blocked ? undefined : true} {...dialogProps}>
        <div className="modal-head">
          <div>
            <h2 id={titleId}>{tf("安装 {0}", [prepared.name])}</h2>
          </div>
          <button aria-label={t("关闭")} className="toast-close" onClick={onCancel} type="button">×</button>
        </div>
        <div className="confirm-modal-body">
          {prepared.channel === "official" ? (
            <p className="community-ext-dialog-trusted">{t("Codex++ 官方拓展，安装的是审核过的版本。")}</p>
          ) : prepared.channel === "curated" ? (
            <p className="community-ext-dialog-trusted">{t("经 Codex++ 审核的精选拓展，安装的是审核过的那一版；作者之后的改动要再审核才会更新。")}</p>
          ) : (
            <p className="community-ext-dialog-warning">{t("未经 Codex++ 审核，作者可以在新版本里加入任意代码。只安装你信任的作者的拓展。")}</p>
          )}
          <div className="community-ext-dialog-version">
            <code>{prepared.repo}</code>
            <span>
              {prepared.fromDefaultBranch
                ? tf("作者未发布版本，将安装默认分支的提交 {0}", [prepared.sha.slice(0, 7)])
                : tf("版本 {0}，锁定提交 {1}", [prepared.tag ?? prepared.version, prepared.sha.slice(0, 7)])}
            </span>
          </div>
          <div className="community-ext-dialog-section">
            <CxBadge title={safety.summary} tone={safetyTone(safety.level)}>{safety.label}</CxBadge>
            {" "}
            <span>{safety.summary}</span>
          </div>
          <div className="community-ext-dialog-section">{t("它会获得这些能力：")}</div>
          {lines.length ? (
            <ul className="community-ext-permissions">
              {lines.map((line, index) => (
                <li data-added={line.added ? "true" : undefined} data-risk={line.risk} key={index}>
                  {line.added ? <span className="community-ext-permission-added">{t("新增")}</span> : null}{line.text}
                </li>
              ))}
            </ul>
          ) : (
            <p className="community-ext-dialog-section">{t("没有声明任何能力。")}</p>
          )}
          {addedCount ? (
            <p className="community-ext-dialog-warning">{tf("相比本机已装的版本，这一版新增了 {0} 项能力（上面标了「新增」）。", [addedCount])}</p>
          ) : null}
          {prepared.conflict ? (
            <p className="community-ext-dialog-warning">
              {blocked
                ? tf("本机已装 {0} 的{1}版本 {2}，社区里的同 id 拓展不能替换它。", [prepared.conflict.repo ?? "", prepared.conflict.channel === "official" ? t("官方") : t("精选"), prepared.id])
                : prepared.conflict.source === "github"
                ? tf("本机已有来自 {0} 的同名拓展 {1}，安装会替换它（旧版本移到备份目录）。", [prepared.conflict.repo ?? "", prepared.id])
                : tf("本机已有手动或对话生成的同名拓展 {0}，安装会替换它（旧版本移到备份目录）。", [prepared.id])}
            </p>
          ) : null}
          {blocked ? null : (
            <label className="community-ext-dialog-enable">
              <input checked={enable} onChange={(event) => setEnable(event.currentTarget.checked)} type="checkbox" />
              {t("安装后立即启用")}
            </label>
          )}
        </div>
        <div className="app-dialog-actions">
          {blocked ? (
            <Button onClick={onCancel} variant="secondary">{t("关闭")}</Button>
          ) : (
            <>
              <Button onClick={onCancel} variant="secondary">{t("取消")}</Button>
              <Button className={reviewed ? undefined : "app-dialog-danger"} onClick={() => onInstall(enable)}>
                {prepared.conflict ? t("替换并安装") : t("安装")}
              </Button>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
