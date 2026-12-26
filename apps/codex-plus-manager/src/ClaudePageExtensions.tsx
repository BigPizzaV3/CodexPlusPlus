import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import { BadgeCheck, Check, Download, ExternalLink, FolderOpen, Loader2, PackagePlus, Plus, RefreshCw, Settings, Star, Trash2 } from "lucide-react";
import { AppSelect } from "./AppSelect";
import { appConfirm } from "./app-dialog";
import { CxBadge, CxFilters, CxLoading, CxToolbar } from "./cx-layout";
import { ExtensionCard, ExtensionDetailDialog, githubAvatar, type ExtensionDetailInfo } from "./ExtensionCard";
import { Switch } from "./gateway-ui";
import { MenuItem } from "./ManagementPages";
import { t, tf } from "./i18n";
import { countUpdates, marketAction, matchesQuery, pageRuntimeSummary, sortMarket, type PageExtension, type PageMarketEntry, type PageMarketSort } from "./claude-page-extensions-model";
import type { ClaudeDelivery } from "./claude-enhance";
import { ExtensionConfigForm } from "./extension-config-form";
import type { ClaudePageStatus } from "./extension-host-model";

type Result<T> = T & { status: string; message: string };
type ExtensionResult = Result<{
  extensions?: PageExtension[];
  pageStatus?: Record<string, ClaudePageStatus>;
  downgrade?: { id: string; from: string; to: string };
}>;

const MARKET_REPO_URL = "https://github.com/BigPizzaV3/claude-mom-extensions";

/** 市场目录跨挂载留着：切走再回来不用重新拉。 */
const marketMemo: { entries: PageMarketEntry[] | null } = { entries: null };

/**
 * Claude 页面扩展：注入 Claude 页面的包，格式和扩展市场（BigPizzaV3/claude-mom-extensions）与 ClaudeMom 相同，
 * 装好的放在 Codex++ 自己的状态目录里。两种格式在同一个列表里：页面扩展（manifest.json，js / css）和
 * Codex++ 拓展包（codexpp.json，带页面接口、配置和后台）。完整功能模式由本地服务注入，刷新页面即生效；
 * 补丁副本里拓展包也是刷新页面生效，页面扩展要重启补丁版。
 */
export type ClaudeExtensionPane = "installed" | "market";

/**
 * 胶囊和 Codex 那边一样一排：「已安装」「扩展市场」。「已安装」里除了这里的列表，拓展页还会在下面接着列出
 * Codex++ 拓展目录里适配 Claude 的拓展包（`packageCount` 是它们的数量，算进「已安装」的计数里）。
 */
export function ClaudePageExtensions({ search, onSearchChange, delivery, pane, onPaneChange, packageCount, visiblePackageCount, onClearSearch, onPageStatus, onOpenUrl, notify, children }: {
  search: string;
  /** 搜索词变更回调（放在与胶囊同一行的圆角搜索框里，对齐 Codex 插件与拓展页）。 */
  onSearchChange?: (value: string) => void;
  delivery: ClaudeDelivery | null;
  pane: ClaudeExtensionPane;
  onPaneChange: (pane: ClaudeExtensionPane) => void;
  packageCount: number;
  /** 搜索过滤后当前可见的 Codex++ 拓展包数量；用于判断是否整页无搜索结果。 */
  visiblePackageCount?: number;
  onClearSearch?: () => void;
  /** Claude 页面回报的各拓展加载结果（按脚本 key），拓展页拿去标自己那几行。 */
  onPageStatus: (status: Record<string, ClaudePageStatus>) => void;
  onOpenUrl: (url: string) => void;
  notify: (title: string, message: string, status?: string) => void | Promise<void>;
  /** 紧跟在胶囊栏下方的一行说明（ExtensionsHero）。 */
  children?: ReactNode;
}) {
  const [installed, setInstalled] = useState<PageExtension[] | null>(null);
  const [installedError, setInstalledError] = useState<string | null>(null);
  const inventoryRequest = useRef(0);
  const [market, setMarket] = useState<PageMarketEntry[] | null>(marketMemo.entries);
  const [marketError, setMarketError] = useState<string | null>(null);
  const [marketLoading, setMarketLoading] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const operationPending = useRef(false);
  const [marketSort, setMarketSort] = useState<PageMarketSort>("default");
  const [configOpen, setConfigOpen] = useState<string | null>(null);
  const [detailInstalledId, setDetailInstalledId] = useState<string | null>(null);
  const [detailMarket, setDetailMarket] = useState<PageMarketEntry | null>(null);

  const applyList = (result: ExtensionResult) => {
    if (result.status !== "ok" || !Array.isArray(result.extensions)) return false;
    const list = result.extensions;
    if (list.some(item => typeof item?.id !== "string" || !item.id.trim() || typeof item.version !== "string")) return false;
    setInstalled(list);
    setDetailInstalledId((id) => list.some((item) => item.id === id) ? id : null);
    if (result.pageStatus && typeof result.pageStatus === "object") onPageStatus(result.pageStatus);
    return true;
  };
  const report = (result: Result<unknown>) => {
    void notify(t("页面扩展"), result.message, result.status === "ok" ? "ok" : "failed");
  };

  const loadInstalled = async () => {
    const request = ++inventoryRequest.current;
    setInstalled(null);
    setInstalledError(null);
    try {
      const result = await invoke<ExtensionResult>("claude_page_extensions");
      if (request !== inventoryRequest.current) return;
      if (!applyList(result)) setInstalledError(result.status === "ok" ? t("读取失败") : result.message || t("读取失败"));
    } catch (error) {
      if (request === inventoryRequest.current) setInstalledError(String(error) || t("读取失败"));
    }
  };
  const loadMarket = async () => {
    if (marketLoading) return;
    setMarketLoading(true); setMarketError(null);
    try {
      const result = await invoke<Result<{ entries?: PageMarketEntry[] }>>("claude_page_extension_market");
      if (result.status === "ok" && Array.isArray(result.entries)) {
        marketMemo.entries = result.entries;
        setMarket(result.entries);
      } else setMarketError(result.message);
    } catch (error) { setMarketError(String(error)); }
    finally { setMarketLoading(false); }
  };
  useEffect(() => {
    void loadInstalled();
    if (!marketMemo.entries) void loadMarket();
    return () => { inventoryRequest.current++; };
  }, []);

  /** 同一时间只做一件事：扩展目录的读改写在后端是串行的，前端也别并发点。 */
  const run = async (key: string, task: () => Promise<ExtensionResult | null>, quiet = false) => {
    if (operationPending.current) return { status: "failed", message: t("正在执行其他操作，请稍候") };
    operationPending.current = true;
    setBusy(key);
    try {
      const result = await task();
      if (!result) return null;
      if (result.status === "ok" && !applyList(result)) await loadInstalled();
      if (!quiet || result.status !== "ok") report(result);
      return result;
    } catch (error) {
      const result = { status: "failed", message: String(error) || t("操作失败") };
      report(result);
      return result;
    } finally {
      operationPending.current = false;
      setBusy(null);
    }
  };
  const toggle = async (item: PageExtension) => {
    await run(`toggle:${item.id}`, async () => {
      // 带后台的拓展包：启用前说清楚它会在本机运行什么。
      if (!item.enabled && item.capabilities?.includes("backend") && !(await appConfirm(
        tf("「{0}」带后台进程：启用后，Claude 页面用到它时会以你的身份在本机运行包里的 Node 脚本，它能读写文件、联网。只启用自己写的或信得过的拓展。", [item.name]),
        { title: t("启用带后台的拓展"), confirmText: t("启用") },
      ))) return null;
      return invoke<ExtensionResult>("claude_page_extension_enable", { id: item.id, enabled: !item.enabled });
    }, true);
  };
  const remove = async (item: PageExtension) => {
    if (!(await appConfirm(tf("删除「{0}」？扩展文件夹会一起删掉。", [item.name]), { title: t("删除扩展"), confirmText: t("删除"), danger: true }))) return;
    await run(`remove:${item.id}`, () => invoke("claude_page_extension_remove", { id: item.id }));
  };
  const importPackage = async () => {
    const picked = await open({ multiple: false, directory: false, filters: [{ name: t("扩展包"), extensions: ["zip", "json"] }] });
    if (typeof picked !== "string") return;
    await run("import", () => invoke("claude_page_extension_import", { path: picked }));
  };
  const install = async (entry: PageMarketEntry) => {
    if (!installed) return;
    const action = marketAction(entry, installed);
    if (action.kind !== "install" && action.kind !== "update") return;
    await run(`install:${entry.id}`, async () => {
      if (entry.source === "community" && !(await appConfirm(
        tf("「{0}」是社区扩展，来自 {1}，没有经过审核。扩展的代码会在 Claude 页面里运行，能读到页面上的内容。确定安装？", [entry.name, entry.repo]),
        { title: t("安装社区扩展"), confirmText: t("安装") },
      ))) return null;
      const result = await invoke<ExtensionResult>("claude_page_extension_install", { entry });
      const downgrade = result.downgrade;
      if (result.status !== "failed" || !downgrade || downgrade.id !== entry.id || downgrade.to !== entry.version) return result;
      if (!(await appConfirm(result.message, { title: t("安装"), confirmText: t("安装"), danger: true }))) {
        await loadInstalled();
        return null;
      }
      const retried = await invoke<ExtensionResult>("claude_page_extension_install", { entry, confirmedDowngrade: downgrade });
      if (retried.status === "failed" && retried.downgrade) await loadInstalled();
      return retried;
    });
  };

  const list = installed ?? [];
  const detailInstalled = list.find((item) => item.id === detailInstalledId);
  const updates = market ? countUpdates(market, list) : 0;
  const shownInstalled = useMemo(
    () => list.filter((item) => matchesQuery(search, item.name, item.id, item.author, item.description)),
    [list, search],
  );
  const shownMarket = useMemo(
    () => sortMarket(
      (market ?? []).filter((entry) => matchesQuery(search, entry.name, entry.id, entry.author, entry.description, entry.repo)),
      marketSort,
    ),
    [market, search, marketSort],
  );
  const applyHint = delivery === "copy"
    ? t("拓展包刷新 Claude 页面后生效，页面扩展重启补丁版后生效")
    : t("刷新 Claude 页面（⌘R / Ctrl+R）后生效");
  /** 拓展包在 Claude 页面里的运行情况：没加载上、运行出错用警示色，其余是一句淡色说明。 */
  const runtimeNote = (item: PageExtension) => {
    const summary = pageRuntimeSummary(item);
    if (!summary) return null;
    const text = summary.kind === "pending" ? t("还没在 Claude 页面里运行过")
      : summary.kind === "failed" ? tf("加载失败：{0}", [summary.detail || t("脚本没有执行")])
        : summary.kind === "error" ? tf("已加载，运行中出错：{0}", [summary.detail])
          : summary.kind === "partial" ? tf("已加载；这些接口在 Claude 里还不可用：{0}", [summary.detail])
            : t("已在 Claude 页面里运行");
    return { text, danger: summary.kind === "failed" || summary.kind === "error" };
  };

  const marketIconById = useMemo(() => {
    const map = new Map<string, string>();
    for (const entry of market ?? []) {
      const icon = githubAvatar(entry.repo);
      if (entry.id && icon) map.set(entry.id, icon);
    }
    return map;
  }, [market]);

  const installedRow = (item: PageExtension) => {
    const running = runtimeNote(item);
    const schema = item.configSchema ?? [];
    const expanded = configOpen === item.id && schema.length > 0;
    // 一行只有一句说明：清单有误说原因；拓展包先说它在页面里的运行情况和要注意的事，再是描述。
    const details = [item.error, running?.text, ...(item.notes ?? []), item.error ? "" : item.description].filter(Boolean);
    return (
      <div className="ext-market-row-wrap" data-expanded={expanded || undefined} key={item.id}>
        <ExtensionCard
          badges={item.capabilities?.includes("backend") || running?.danger ? <>
            {item.capabilities?.includes("backend") ? <CxBadge title={t("启用后会在本机运行包里的 Node 脚本")}>{t("带后台")}</CxBadge> : null}
            {running?.danger ? <CxBadge title={running.text} tone="danger">{t("运行出错")}</CxBadge> : null}
          </> : undefined}
          coverBadge={item.error
            ? <CxBadge tone="danger">{t("清单有误")}</CxBadge>
            : item.builtin
              ? <CxBadge>{t("内置")}</CxBadge>
              : item.format === "codexpp"
                ? <CxBadge>{t("拓展包")}</CxBadge>
                : <CxBadge>{t("页面扩展")}</CxBadge>}
          description={details.join(" · ")}
          dimmed={!item.enabled}
          footMeta={[item.author, item.version ? `v${item.version}` : ""].filter(Boolean).join(" · ") || item.id}
          icon={marketIconById.get(item.id)}
          subtitle={item.id}
          menu={item.builtin && !schema.length ? undefined : (
            <>
              {schema.length ? (
                <MenuItem onClick={() => setConfigOpen(configOpen === item.id ? null : item.id)}>
                  <span className="ext-row-menu-item"><Settings size={14} />{configOpen === item.id ? t("收起设置") : t("设置")}</span>
                </MenuItem>
              ) : null}
              {item.builtin ? null : (
                <MenuItem danger disabled={busy !== null} onClick={() => void remove(item)}>
                  <span className="ext-row-menu-item"><Trash2 size={14} />{t("删除")}</span>
                </MenuItem>
              )}
            </>
          )}
          meta={[item.author, item.version ? `v${item.version}` : ""].filter(Boolean).join(" · ")}
          name={item.name}
          onOpenDetail={() => setDetailInstalledId(item.id)}
          onOpenUrl={onOpenUrl}
          primary={(
            <Switch
              disabled={busy !== null || (Boolean(item.error) && !item.enabled)}
              label={tf("启用 {0}", [item.name])}
              on={item.enabled}
              onToggle={() => void toggle(item)}
              pending={busy === `toggle:${item.id}`}
            />
          )}
        />
        {expanded ? (
          <div className="cx-row-expand"><ExtensionConfigForm
            fields={schema}
            onCancel={() => setConfigOpen(null)}
            onSave={async (values) => {
              const result = await run(`config:${item.id}`, () => invoke("claude_page_extension_config", { id: item.id, values }));
              if (result?.status !== "ok") throw new Error(result?.message || t("操作失败"));
              setConfigOpen((id) => id === item.id ? null : id);
            }}
            saveDisabled={busy !== null}
            saveLabel={t("保存")}
            values={item.config ?? {}}
          /></div>
        ) : null}
      </div>
    );
  };

  // 对齐「Codex 插件」与 Codex 拓展页：作者头像、精简标签、右侧极简 + / 更新 / 绿勾图标，点击整行弹详情框。
  const marketRow = (entry: PageMarketEntry) => {
    const action = marketAction(entry, list);
    const pending = busy === `install:${entry.id}`;
    const facts = [
      entry.author || entry.repo.split("/")[0],
      `v${entry.version}`,
      tf("锁定 {0}", [entry.commit.slice(0, 7)]),
    ].join(" · ");
    return (
      <ExtensionCard
        badges={entry.source !== "official" && entry.stars != null
          ? <CxBadge title={t("GitHub 星数")}><Star size={11} />{entry.stars}</CxBadge>
          : undefined}
        coverBadge={entry.source === "official"
          ? <CxBadge tone="ok"><BadgeCheck size={12} />{t("官方")}</CxBadge>
          : <CxBadge>{t("社区")}</CxBadge>}
        description={entry.description}
        footMeta={[entry.author || entry.repo.split("/")[0], `v${entry.version}`].filter(Boolean).join(" · ")}
        icon={githubAvatar(entry.repo)}
        key={entry.id}
        link={{ url: entry.url || `https://github.com/${entry.repo}`, text: entry.repo }}
        subtitle={entry.repo}
        meta={facts}
        name={entry.name}
        onOpenDetail={() => setDetailMarket(entry)}
        onOpenUrl={onOpenUrl}
        primary={action.kind === "install" || action.kind === "update" ? (
          <button
            aria-label={action.kind === "update" ? tf("更新 {0}", [entry.name]) : tf("安装 {0}", [entry.name])}
            className="cx-icon-button ext-market-row-action ext-install-pill"
            data-variant={action.kind === "update" ? "update" : undefined}
            disabled={busy !== null}
            onClick={() => void install(entry)}
            title={action.kind === "update" ? t("更新") : t("安装")}
            type="button"
          >
            {pending ? <Loader2 className="animate-spin" /> : action.kind === "update" ? <Download /> : <Plus />}
            <span>{pending ? t("安装中") : action.kind === "update" ? t("更新") : t("安装")}</span>
          </button>
        ) : (
          <span
            aria-label={action.kind === "builtin" ? t("已内置") : t("已安装")}
            className="ext-market-row-action ext-market-row-installed ext-install-pill"
            title={action.kind === "builtin" ? t("随 Codex++ 打包，在「已安装」里开关") : tf("已安装 {0}", [entry.version])}
          >
            <Check aria-hidden="true" />
            <span>{action.kind === "builtin" ? t("已内置") : t("已安装")}</span>
          </span>
        )}
        status={action.kind === "update" ? { text: t("可更新"), highlight: true, title: tf("当前 {0}", [action.from]) } : action.kind === "builtin" ? { text: t("已内置"), title: t("随 Codex++ 打包，在「已安装」里开关") } : null}
      />
    );
  };
  // 和精选一样分「已安装」「可安装」两节；已安装里可更新的排前面。
  const marketInstalled = shownMarket
    .filter((entry) => marketAction(entry, list).kind !== "install")
    .sort((a, b) => Number(marketAction(b, list).kind === "update") - Number(marketAction(a, list).kind === "update"));
  const marketAvailable = shownMarket.filter((entry) => marketAction(entry, list).kind === "install");

  const detailInfo: ExtensionDetailInfo | null = detailMarket && installed ? (() => {
    const action = marketAction(detailMarket, list);
    const repoUrl = detailMarket.url || `https://github.com/${detailMarket.repo}`;
    return {
      name: detailMarket.name,
      subtitle: [detailMarket.author || detailMarket.repo.split("/")[0], detailMarket.source === "official" ? t("官方") : t("社区"), detailMarket.stars != null ? `★ ${detailMarket.stars}` : ""].filter(Boolean).join(" · "),
      icon: githubAvatar(detailMarket.repo),
      badges: detailMarket.source === "official"
        ? <CxBadge tone="ok"><BadgeCheck size={12} />{t("官方")}</CxBadge>
        : <CxBadge>{t("社区")}</CxBadge>,
      description: detailMarket.description,
      metadata: [
        { label: t("版本"), value: `v${detailMarket.version}` },
        { label: t("锁定提交"), value: detailMarket.commit.slice(0, 7) },
        { label: t("仓库"), value: <button className="ext-detail-repo-link" onClick={() => onOpenUrl(repoUrl)} type="button">{detailMarket.repo}<ExternalLink size={12} /></button> },
        { label: t("状态"), value: action.kind === "update" ? tf("当前 {0}，可更新到 v{1}", [action.from, detailMarket.version]) : action.kind === "builtin" ? t("已内置") : action.kind === "installed" ? tf("已安装 {0}", [detailMarket.version]) : t("未安装") },
      ],
      actions: (
        <>
          <button className="cx-secondary" onClick={() => onOpenUrl(repoUrl)} type="button">
            <ExternalLink aria-hidden="true" />GitHub
          </button>
          {action.kind === "install" || action.kind === "update" ? (
            <button
              className="cx-primary"
              disabled={busy !== null}
              onClick={() => { const target = detailMarket; setDetailMarket(null); void install(target); }}
              type="button"
            >
              <Download aria-hidden="true" />{action.kind === "update" ? t("更新") : t("安装")}
            </button>
          ) : null}
        </>
      ),
    };
  })() : detailInstalled ? (() => {
    const running = runtimeNote(detailInstalled);
    const schema = detailInstalled.configSchema ?? [];
    return {
      name: detailInstalled.name,
      subtitle: [detailInstalled.author, detailInstalled.version ? `v${detailInstalled.version}` : ""].filter(Boolean).join(" · "),
      icon: marketIconById.get(detailInstalled.id),
      badges: (
        <>
          {detailInstalled.builtin ? <CxBadge>{t("内置")}</CxBadge> : null}
          {detailInstalled.format === "codexpp" ? <CxBadge>{t("拓展包")}</CxBadge> : null}
          {detailInstalled.capabilities?.includes("backend") ? <CxBadge>{t("带后台")}</CxBadge> : null}
          {detailInstalled.error ? <CxBadge tone="danger">{t("清单有误")}</CxBadge> : null}
        </>
      ),
      description: detailInstalled.description || detailInstalled.error || t("暂无描述。"),
      metadata: [
        { label: t("标识"), value: detailInstalled.id },
        { label: t("状态"), value: detailInstalled.error || running?.text || (detailInstalled.enabled ? t("已启用") : t("未启用")) },
        { label: t("能力声明"), value: detailInstalled.capabilities?.length ? detailInstalled.capabilities.join("、") : "" },
        { label: t("提示"), value: detailInstalled.notes?.length ? detailInstalled.notes.join(" · ") : "" },
      ],
      actions: (
        <>
          {schema.length ? (
            <button className="cx-secondary" onClick={() => { const id = detailInstalled.id; setDetailInstalledId(null); setConfigOpen(configOpen === id ? null : id); }} type="button">
              <Settings aria-hidden="true" />{configOpen === detailInstalled.id ? t("收起设置") : t("设置")}
            </button>
          ) : null}
          {!detailInstalled.builtin ? (
            <button className="cx-secondary plugin-market-uninstall" disabled={busy !== null} onClick={() => { const target = detailInstalled; setDetailInstalledId(null); void remove(target); }} type="button">
              <Trash2 aria-hidden="true" />{t("删除")}
            </button>
          ) : null}
          <button
            className="cx-primary"
            disabled={(Boolean(detailInstalled.error) && !detailInstalled.enabled) || busy !== null}
            onClick={() => { const target = detailInstalled; setDetailInstalledId(null); void toggle(target); }}
            type="button"
          >
            {detailInstalled.enabled ? t("关闭该拓展") : t("启用该拓展")}
          </button>
        </>
      ),
    };
  })() : null;

  return (
    <>
      <div className="ext-market-head">
        <CxFilters
          items={[
            { id: "installed" as const, label: t("已安装"), count: installed ? list.length + packageCount : undefined },
            { id: "market" as const, label: updates ? tf("扩展市场 · {0} 个更新", [updates]) : t("扩展市场"), count: updates ? undefined : market?.length },
          ]}
          label={t("Claude 拓展")}
          onChange={onPaneChange}
          trailing={(
            <CxToolbar onQuery={onSearchChange} placeholder={t("搜索适配 Claude 的拓展")} query={search}>
              {pane === "installed" ? (
                <>
                  <button
                    aria-label={t("导入扩展包")}
                    className="cx-icon-button"
                    disabled={!installed || busy !== null}
                    onClick={() => void importPackage()}
                    title={t("导入扩展包（选 .zip 或 manifest.json / codexpp.json）")}
                    type="button"
                  >
                    <PackagePlus aria-hidden="true" />
                  </button>
                  <button
                    aria-label={t("打开文件夹")}
                    className="cx-icon-button"
                    onClick={() => void invoke<Result<unknown>>("claude_page_extension_open_folder").then((result) => { if (result.status !== "ok") report(result); })}
                    title={t("打开扩展文件夹")}
                    type="button"
                  >
                    <FolderOpen aria-hidden="true" />
                  </button>
                </>
              ) : (
                <>
                  <AppSelect
                    ariaLabel={t("扩展市场排序")}
                    className="script-market-sort"
                    onChange={(value) => setMarketSort(value)}
                    options={[
                      { value: "default" as PageMarketSort, label: t("默认顺序") },
                      { value: "name" as PageMarketSort, label: t("名称") },
                      { value: "stars" as PageMarketSort, label: t("星数") },
                    ]}
                    size="sm"
                    title={t("扩展市场排序")}
                    value={marketSort}
                  />
                  <button aria-label={t("刷新")} className="cx-icon-button" disabled={marketLoading} onClick={() => void loadMarket()} title={t("刷新扩展市场")} type="button">
                    <RefreshCw aria-hidden="true" className={marketLoading ? "animate-spin" : ""} />
                  </button>
                </>
              )}
            </CxToolbar>
          )}
          value={pane}
        />
        {children}
      </div>
      {installedError ? (
        <div className="ext-market-empty" role="alert">
          <span>{t("页面扩展")}：{installedError}</span>{" "}
          <button className="cx-link" onClick={() => void loadInstalled()} type="button">{t("重试")}</button>
        </div>
      ) : installed === null ? (
        <CxLoading label={t("正在读取页面扩展…")} />
      ) : pane === "installed" ? (
        shownInstalled.length ? (
          <section className="ext-market-shelf">
            <header className="ext-market-shelf-head">
              <h2>{t("页面扩展")} <span className="ext-market-shelf-count">{shownInstalled.length}</span></h2>
              <div className="ext-market-shelf-aside">{applyHint}</div>
            </header>
            <div className="ext-market-grid">{shownInstalled.map(installedRow)}</div>
          </section>
        ) : (visiblePackageCount ?? packageCount) ? null : (
          <div className="ext-market-empty" role="status">
            <span>{search ? t("没有匹配的扩展。") : t("还没有页面扩展。")}</span>{" "}
            {search ? (onClearSearch ? <button className="cx-link" onClick={onClearSearch} type="button">{t("清除搜索")}</button> : null)
              : <button className="cx-link" onClick={() => onPaneChange("market")} type="button">{t("浏览扩展市场")}</button>}
          </div>
        )
      ) : marketError && !market ? (
        <div className="ext-market-empty" role="alert">
          <span>{t("读不到扩展市场")}：{marketError}</span>{" "}
          <button className="cx-link" onClick={() => void loadMarket()} type="button">{t("重试")}</button>
        </div>
      ) : !market ? (
        <CxLoading label={t("正在读取扩展市场…")} />
      ) : shownMarket.length ? (
        <div className="ext-market-shelves">
          {marketInstalled.length ? (
            <section className="ext-market-shelf">
              <header className="ext-market-shelf-head">
                <h2>{t("已安装")} <span className="ext-market-shelf-count">{marketInstalled.length}</span></h2>
              </header>
              <div className="ext-market-grid">{marketInstalled.map(marketRow)}</div>
            </section>
          ) : null}
          {marketAvailable.length ? (
            <section className="ext-market-shelf">
              <header className="ext-market-shelf-head">
                <h2>{t("可安装")} <span className="ext-market-shelf-count">{marketAvailable.length}</span></h2>
              </header>
              <div className="ext-market-grid">{marketAvailable.map(marketRow)}</div>
            </section>
          ) : null}
          <p className="ext-hero-lead">
            {t("想上架自己的扩展：在 GitHub 仓库加上 claude-mom-extension 话题，市场每半小时收录一次。")}
            {" "}
            <button className="cx-link" onClick={() => onOpenUrl(MARKET_REPO_URL)} type="button">{t("怎么写扩展")}</button>
          </p>
        </div>
      ) : (
        <p className="ext-market-empty" role="status">{search ? t("没有匹配的扩展。") : t("市场里还没有扩展。")}</p>
      )}
      <ExtensionDetailDialog
        detail={detailInfo}
        onClose={() => { setDetailInstalledId(null); setDetailMarket(null); }}
      />
    </>
  );
}
