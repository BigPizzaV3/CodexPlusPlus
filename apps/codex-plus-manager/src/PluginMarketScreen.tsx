import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { ArrowLeft, ArrowRight, Check, CheckCircle2, ChevronRight, Download, KeyRound, LoaderCircle, PackageOpen, Plus, RefreshCw, Trash2, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { getLanguage, t, tf } from "./i18n";
import { appConfirm } from "./app-dialog";
import type { McpSaveOptions } from "./agent-mcp-model";
import { PluginConfigPanel, installedPluginCount, type NativeInstalledPlugin, type PluginConfigEntry } from "./PluginConfigPanel";
import { applyPluginInstallation, filterMarketPlugins, isPluginMarketSuccess, marketPluginConfigKey, mergePluginMarketCatalog, pluginMarketConnector, pluginMarketPage, pluginMarketShelves, PluginMarketRequests, type MarketCatalogs, type MarketConnector, type MarketFilter, type MarketPlugin, type MarketResult, type MarketSource } from "./plugin-market-model";
import { CxBanner, CxCard, CxEmpty, CxFilters, CxToolbar } from "./cx-layout";
import "./PluginMarketScreen.css";

type InstallResult = {
  status: string;
  message: string;
  plugin?: MarketPlugin;
  restartRequired?: boolean;
};

const PAGE_SIZE = 50;
/** 总览里每组列几个，和 Codex 插件页一样。 */
const SHELF_PREVIEW = 6;

/** 连接器的说明；没有连接器时为空。 */
function connectorLabel(kind: MarketConnector): string {
  if (kind === "mcp") return t("连接器在 Codex 的「设置 → MCP」里登录");
  if (kind === "hosted") return t("连接器需要 ChatGPT 登录");
  return kind === "unknown" ? t("需服务授权") : "";
}

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}

/** 官方目录的图标；有深色版的两张都放，按外壳主题显示一张。没有或加载失败画默认图标。 */
function PluginIcon({ plugin }: { plugin: MarketPlugin }) {
  const [failed, setFailed] = useState(false);
  if (!plugin.iconUrl || failed) {
    return <span aria-hidden="true" className="plugin-market-icon"><PackageOpen /></span>;
  }
  const image = (src: string, variant?: string) => (
    <img alt="" data-variant={variant} decoding="async" loading="lazy" onError={() => setFailed(true)} referrerPolicy="no-referrer" src={src} />
  );
  return (
    <span aria-hidden="true" className="plugin-market-icon">
      {plugin.iconUrlDark ? <>{image(plugin.iconUrl, "light")}{image(plugin.iconUrlDark, "dark")}</> : image(plugin.iconUrl)}
    </span>
  );
}

/** onOpenExtensions：Codex 插件和 Codex++ 拓展是两回事，页头一行指向「万物皆拓展」。 */
export function PluginMarketScreen({ onOpenExtensions, configEntries, onSaveConfig, onInstalledChanged }: {
  onOpenExtensions?: () => void;
  /** config.toml 里的 `[plugins.*]` 条目：「已安装」按它列（含 Codex 自带的插件）；不传就只列目录里装了的。 */
  configEntries?: PluginConfigEntry[];
  onSaveConfig?: (id: string, body: string | null, options?: McpSaveOptions) => Promise<boolean>;
  /** 操作后同时重读公共设置和 live config.toml。 */
  onInstalledChanged?: () => Promise<void> | void;
} = {}) {
  // 只有完整库一个来源；旧公开库已并入它。
  const source: MarketSource = "full";
  const [catalogs, setCatalogs] = useState<MarketCatalogs>({});
  const [nativeInstalled, setNativeInstalled] = useState<NativeInstalledPlugin[]>([]);
  const [nativeError, setNativeError] = useState("");
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState<MarketFilter>("all");
  // 「已安装」按 config.toml 列：目录装的和别处装的（Codex 自带）都在里面，每行能开关、编辑配置。
  const configList = Boolean(configEntries && onSaveConfig);
  const [shelfSlug, setShelfSlug] = useState<string | null>(null);
  const [page, setPage] = useState(0);
  const [installing, setInstalling] = useState<MarketPlugin | null>(null);
  const [uninstalling, setUninstalling] = useState<MarketPlugin | null>(null);
  const [notice, setNotice] = useState<{ message: string; failed: boolean; restart: boolean; connector?: MarketConnector } | null>(null);
  const [detailPlugin, setDetailPlugin] = useState<MarketPlugin | null>(null);
  const pageRef = useRef<HTMLDivElement | null>(null);
  const overviewScroll = useRef(0);
  const navigation = useRef<{ focus: string; top: number } | null>(null);
  const detailDialog = useRef<HTMLDialogElement | null>(null);
  const detailTrigger = useRef<HTMLButtonElement | null>(null);
  const catalogRef = useRef(catalogs);
  const requestRef = useRef<PluginMarketRequests | null>(null);
  if (!requestRef.current) requestRef.current = new PluginMarketRequests();
  const requests = requestRef.current;

  // 安装或卸载后重读本地记录。只有手动刷新才强制更新远程索引。
  const loadCatalog = useCallback(async (nextSource: MarketSource, refresh: boolean, configRefresh?: Promise<string>) => {
    const sequence = requests.beginCatalog();
    if (sequence === null) return;
    setError("");
    setNativeError("");
    const loadNative = invoke<NativeInstalledPlugin[]>("list_native_installed_plugins").then((result) => {
      if (requests.isCurrentCatalog(sequence)) setNativeInstalled(result);
    }).catch((cause) => {
      if (requests.isCurrentCatalog(sequence)) setNativeError(String(cause));
    });
    setLoading(true);
    try {
      const result = await invoke<MarketResult>("refresh_plugin_market", { source: nextSource, refresh });
      if (!requests.isCurrentCatalog(sequence)) return;
      const next = mergePluginMarketCatalog(catalogRef.current, nextSource, result);
      if (next === catalogRef.current) {
        setError(result.message || t("无法加载插件市场。"));
        return;
      }
      catalogRef.current = next;
      setCatalogs(next);
    } catch (cause) {
      if (requests.isCurrentCatalog(sequence)) {
        setError(String(cause));
      }
    } finally {
      const [, configError] = await Promise.all([loadNative, configRefresh]);
      if (requests.finishCatalog(sequence)) {
        if (configError) setError(configError);
        setLoading(false);
        setInstalling(null);
        setUninstalling(null);
      }
    }
  }, [requests]);

  useEffect(() => {
    requests.activate();
    return () => requests.dispose();
  }, [requests]);

  useEffect(() => {
    setPage(0);
    setNotice(null);
    void loadCatalog(source, false);
  }, [loadCatalog, source]);

  useLayoutEffect(() => {
    const destination = navigation.current;
    const root = pageRef.current;
    if (!destination || !root) return;
    navigation.current = null;
    const screen = root.closest(".screen");
    if (screen) screen.scrollTop = destination.top;
    root.querySelector<HTMLElement>(destination.focus)?.focus({ preventScroll: true });
  }, [shelfSlug, page]);

  useEffect(() => {
    if (detailPlugin && detailDialog.current && !detailDialog.current.open) detailDialog.current.showModal();
  }, [detailPlugin]);

  const closeDetails = () => {
    setDetailPlugin(null);
    if (detailTrigger.current?.isConnected) detailTrigger.current.focus({ preventScroll: true });
    else document.querySelector<HTMLInputElement>(".plugin-market-screen .cx-search input")?.focus({ preventScroll: true });
    detailTrigger.current = null;
  };

  const market = catalogs[source];
  const plugins = market?.plugins ?? [];
  const installedCandidates = useMemo(() => [...plugins, ...(market?.additionalInstalled ?? [])], [plugins, market?.additionalInstalled]);
  const language = getLanguage();
  const shelves = useMemo(() => pluginMarketShelves(plugins, market?.sections ?? [], language), [plugins, market?.sections, language]);
  const filterSource = filter === "installed" ? installedCandidates : plugins;
  const filtered = useMemo(() => filterMarketPlugins(filterSource, query, filter), [filterSource, query, filter]);
  // 搜索或筛选时平铺结果；点开一组时看这一组的全部；否则按组总览（旧索引没有分组，也平铺）。
  const searching = query.trim() !== "" || filter !== "all";
  const shelf = searching ? undefined : shelves.find((item) => item.slug === shelfSlug);
  const overview = !searching && !shelf && shelves.length > 0;
  const listed = searching ? filtered : shelf ? shelf.plugins : plugins;
  const { totalPages, currentPage, visible } = pluginMarketPage(listed, page, PAGE_SIZE);

  const openShelf = (slug: string) => {
    overviewScroll.current = pageRef.current?.closest(".screen")?.scrollTop ?? 0;
    navigation.current = { focus: ".plugin-market-shelf h2 button", top: 0 };
    setShelfSlug(slug);
    setPage(0);
  };
  const returnToOverview = (slug: string) => {
    navigation.current = { focus: `#plugin-market-shelf-${CSS.escape(slug)} button`, top: overviewScroll.current };
    setShelfSlug(null);
    setPage(0);
  };
  const turnPage = (next: number) => {
    navigation.current = { focus: ".plugin-market-row-main", top: 0 };
    setPage(next);
  };
  const changeFilter = (nextFilter: MarketFilter, nextQuery = query) => {
    setFilter(nextFilter);
    setQuery(nextQuery);
    setShelfSlug(null);
    setPage(0);
  };

  const refreshConfig = async () => {
    try {
      await onInstalledChanged?.();
      return "";
    } catch (cause) {
      return cause instanceof Error ? cause.message : String(cause);
    }
  };

  const refresh = () => loadCatalog(source, true, refreshConfig());

  const finishChange = async (sequence: number) => {
    // 切到其他页面后，外层设置依然要接收已经提交的安装或卸载结果。
    const configRefresh = refreshConfig();
    if (!requests.finishInstall(sequence)) {
      await configRefresh;
      return;
    }
    // 卸载可能中途失败，更新也可能留下旧公开库安装。等清单、公共与实时配置都返回后再显示结果。
    await loadCatalog(source, false, configRefresh);
  };

  const install = async (plugin: MarketPlugin) => {
    const sequence = requests.beginInstall();
    if (sequence === null) return;
    setInstalling(plugin);
    setNotice(null);
    const installSource = plugin.source ?? source;
    try {
      const result = await invoke<InstallResult>("install_plugin_market_item", {
        source: installSource, id: plugin.id, configKey: plugin.installed ? marketPluginConfigKey(plugin) : undefined,
      });
      if (!requests.isCurrentInstall(sequence)) return;
      const succeeded = isPluginMarketSuccess(result.status);
      const installedPlugin = result.plugin;
      if (succeeded && installedPlugin) {
        const next = applyPluginInstallation(catalogRef.current, installSource, installedPlugin);
        catalogRef.current = next;
        setCatalogs(next);
      }
      setNotice({
        message: result.message || (succeeded ? t("插件安装完成。") : t("插件安装失败。")),
        failed: !succeeded,
        restart: succeeded && result.restartRequired === true,
        connector: pluginMarketConnector(plugin),
      });
    } catch (cause) {
      if (requests.isCurrentInstall(sequence)) setNotice({ message: String(cause), failed: true, restart: false });
    } finally {
      await finishChange(sequence);
    }
  };

  // 卸载与安装共用同一把请求锁：进行中禁止刷新、切源和其他安装/卸载（#2701）。
  const uninstall = async (plugin: MarketPlugin) => {
    if (installing || uninstalling) return;
    const configKey = marketPluginConfigKey(plugin);
    const title = [plugin.displayName || plugin.name, configKey].filter(Boolean).join(" · ");
    const confirmed = await appConfirm(
      tf("卸载插件“{0}”？将删除它下载到本机的插件文件，并从 Codex 配置中移除该插件；不影响其他插件。", [title]),
      { title: t("卸载插件"), confirmText: t("卸载"), danger: true },
    );
    if (!confirmed) return;
    const sequence = requests.beginInstall();
    if (sequence === null) return;
    setUninstalling(plugin);
    setNotice(null);
    const uninstallSource = plugin.source ?? source;
    try {
      const result = await invoke<InstallResult>("uninstall_plugin_market_item", { source: uninstallSource, id: plugin.id, configKey });
      if (!requests.isCurrentInstall(sequence)) return;
      const succeeded = isPluginMarketSuccess(result.status);
      if (succeeded) {
        // 后端返回最新安装状态；索引缓存缺失时按已卸载在本地更新这一张卡片。
        const next = applyPluginInstallation(catalogRef.current, uninstallSource, result.plugin ?? { ...plugin, installed: false, installedVersion: "", updateAvailable: false });
        catalogRef.current = next;
        setCatalogs(next);
      }
      setNotice({
        message: result.message || (succeeded ? t("插件已卸载。") : t("插件卸载失败。")),
        failed: !succeeded,
        restart: false,
      });
    } catch (cause) {
      if (requests.isCurrentInstall(sequence)) setNotice({ message: String(cause), failed: true, restart: false });
    } finally {
      await finishChange(sequence);
    }
  };
  const busy = !!installing || !!uninstalling;
  const nativePlugins = useMemo(() => new Map(nativeInstalled.map((plugin) => [plugin.id, plugin])), [nativeInstalled]);
  const nativeOnly = useMemo(() => {
    const configured = new Set(configEntries?.map((entry) => entry.id));
    return nativeInstalled.filter((plugin) => !configured.has(plugin.id));
  }, [configEntries, nativeInstalled]);
  // 各筛选的数量只随插件列表变，不必每次输入搜索词都把整份列表再过一遍。
  const filterCounts = useMemo(() => market ? {
    installed: filterMarketPlugins(installedCandidates, "", "installed").length,
    updates: filterMarketPlugins(plugins, "", "updates").length,
  } : null, [market, plugins, installedCandidates]);
  const filterItems: Array<{ id: MarketFilter; label: string; count?: number }> = [
    { id: "all", label: t("全部插件") },
    { id: "installed", label: t("已安装"), count: configList && configEntries ? installedPluginCount(configEntries, installedCandidates, nativeOnly) : filterCounts?.installed },
    { id: "updates", label: t("有更新"), count: filterCounts?.updates },
  ];
  // 顶部最多一条提示：进行中的安装 / 卸载 > 加载错误 > 上一次操作的结果。
  const progress = installing ? tf("正在下载并安装 {0}…", [installing.displayName || installing.name])
    : uninstalling ? tf("正在卸载 {0}…", [uninstalling.displayName || uninstalling.name]) : "";

  // 详情弹窗在顶层：先关掉它再走安装 / 卸载，确认框和进度提示才不会被它盖住。
  const fromDetails = (action: (plugin: MarketPlugin) => Promise<void>, plugin: MarketPlugin) => {
    detailDialog.current?.close();
    void action(plugin);
  };

  // 一行：图标、名称、一句话简介，点开看详情；右边一个操作（没装是 +，有更新是更新，装好了是勾）。
  const row = (plugin: MarketPlugin) => {
    const title = plugin.displayName || plugin.name;
    const connector = connectorLabel(pluginMarketConnector(plugin));
    const pending = installing ?? uninstalling;
    const changing = pending?.id === plugin.id && (pending.source ?? source) === (plugin.source ?? source);
    return (
      <li className="plugin-market-row" data-installed={plugin.installed || undefined} key={`${plugin.source ?? source}:${plugin.id}`}>
        <button
          aria-label={tf("查看插件 {0} 的详情", [title])}
          className="plugin-market-row-main"
          onClick={(event) => { detailTrigger.current = event.currentTarget; setDetailPlugin(plugin); }}
          type="button"
        >
          <PluginIcon plugin={plugin} />
          <span className="plugin-market-row-text">
            <span className="plugin-market-row-title">
              <strong title={title}>{title}</strong>
              {connector ? <span className="plugin-market-row-key" title={connector}><KeyRound aria-hidden="true" /></span> : null}
            </span>
            <span className="plugin-market-row-description">{plugin.shortDescription || plugin.description || t("暂无插件描述。")}</span>
          </span>
        </button>
        {changing ? (
          <span aria-label={installing ? t("安装中…") : t("卸载中…")} className="plugin-market-row-action" role="status"><LoaderCircle aria-hidden="true" className="plugin-market-spinner" /></span>
        ) : plugin.uninstallPending ? (
          <button className="cx-secondary" disabled={loading || busy} onClick={() => void uninstall(plugin)} type="button">{t("重试卸载")}</button>
        ) : !plugin.installed || plugin.updateAvailable ? (
          <button
            aria-label={plugin.updateAvailable ? tf("更新插件 {0}", [title]) : tf("安装插件 {0}", [title])}
            className="cx-icon-button plugin-market-row-action"
            disabled={loading || busy}
            onClick={() => void install(plugin)}
            title={plugin.updateAvailable ? t("更新插件") : t("安装")}
            type="button"
          >
            {plugin.updateAvailable ? <Download aria-hidden="true" /> : <Plus aria-hidden="true" />}
          </button>
        ) : (
          <span aria-label={t("已安装")} className="plugin-market-row-action plugin-market-row-installed" title={t("已安装")}><Check aria-hidden="true" /></span>
        )}
      </li>
    );
  };

  return (
    <div className="cx-page plugin-market-screen" ref={pageRef}>
      {/* 和 Codex 插件页一样：左边页签，右边搜索 + 刷新；下面一行说明目录从哪来。 */}
      <div className="plugin-market-head">
        <CxFilters
          items={filterItems}
          label={t("筛选插件")}
          onChange={changeFilter}
          trailing={(
            <CxToolbar onQuery={(text) => changeFilter(filter, text)} placeholder={t("搜索插件")} query={query}>
              <button aria-label={t("刷新索引")} className="cx-icon-button" disabled={loading || busy} onClick={() => void refresh()} title={t("刷新索引")} type="button">
                <RefreshCw aria-hidden="true" className={loading ? "plugin-market-spinner" : ""} />
              </button>
            </CxToolbar>
          )}
          value={filter}
        />
        <p aria-live="polite" className="plugin-market-summary">
          {market ? tf("安装 Codex 官方插件目录里的插件，CLI 和 Codex App 都能用。目录是 {0} 的快照。", [market.updatedAt || t("未知日期")])
            : loading ? t("正在读取插件清单…") : t("尚未加载插件清单。")}
        </p>
        {onOpenExtensions ? (
          <p className="cx-aggregate-note plugin-market-crosslink">
            <span>{t("这里是 Codex 插件（官方目录）；Codex++ 自己的拓展在「万物皆拓展」里。")}</span>
            <button className="cx-link" onClick={onOpenExtensions} type="button">{t("打开万物皆拓展")}</button>
          </p>
        ) : null}
      </div>

      {error || (filter === "installed" && nativeError) ? (
        <div className="plugin-market-feedback plugin-market-error" role="alert">
          <CxBanner icon={<X aria-hidden="true" />} title={error || nativeError} tone="warn">
            <button className="cx-secondary" disabled={loading || busy} onClick={() => void refresh()} type="button">{t("重试")}</button>
          </CxBanner>
        </div>
      ) : null}
      {progress ? (
        <div aria-live="polite" className="plugin-market-feedback plugin-market-operation" role="status">
          <CxBanner icon={<LoaderCircle aria-hidden="true" className="plugin-market-spinner" />} title={progress} />
        </div>
      ) : notice && (notice.failed || (!loading && !error)) ? (
        <div className={`plugin-market-feedback plugin-market-operation ${notice.failed ? "plugin-market-error" : ""}`} role={notice.failed ? "alert" : "status"}>
          <CxBanner
            detail={!notice.restart ? undefined
              : notice.connector === "mcp" ? t("新开聊天后加载。连接器要先登录：打开 Codex 的「设置 → MCP」，找到这个插件的服务后登录。")
              : notice.connector === "hosted" ? t("新开聊天后加载。连接器由 ChatGPT 托管，要给 Codex 登录 ChatGPT 账号才能连接；Skills 不受影响。")
              : t("新开聊天或重启 Codex++ 后加载已安装插件。")}
            icon={notice.failed ? <X aria-hidden="true" /> : <CheckCircle2 aria-hidden="true" />}
            title={notice.message}
            tone={notice.failed ? "warn" : "ok"}
          >
            <button aria-label={t("关闭")} className="cx-icon-button" onClick={() => setNotice(null)} type="button"><X aria-hidden="true" /></button>
          </CxBanner>
        </div>
      ) : null}

      {filter === "installed" && configEntries && onSaveConfig ? (
        <PluginConfigPanel
          busy={busy || loading}
          entries={configEntries}
          nativePlugins={nativePlugins}
          nativeOnly={nativeOnly}
          icon={(plugin) => <PluginIcon plugin={plugin} />}
          onOpenDetails={(plugin, trigger) => { detailTrigger.current = trigger as HTMLButtonElement; setDetailPlugin(plugin); }}
          onSave={onSaveConfig}
          onUpdate={(plugin) => void install(plugin)}
          plugins={installedCandidates}
          query={query}
          updatingId={installing?.id ?? null}
        />
      ) : !market && loading ? (
        <CxCard><CxEmpty title={<span className="plugin-market-loading"><LoaderCircle aria-hidden="true" className="plugin-market-spinner" />{t("正在读取插件清单…")}</span>} /></CxCard>
      ) : overview ? (
        <div aria-busy={loading} className="plugin-market-shelves">
          {shelves.map((item) => (
            <section aria-labelledby={`plugin-market-shelf-${item.slug}`} className="plugin-market-shelf" key={item.slug}>
              <h2 id={`plugin-market-shelf-${item.slug}`}>
                <button onClick={() => openShelf(item.slug)} title={tf("查看全部 {0} 个", [item.plugins.length])} type="button">
                  {item.title}<span className="plugin-market-shelf-count">{item.plugins.length}</span><ChevronRight aria-hidden="true" />
                </button>
              </h2>
              <ul className="plugin-market-rows">{item.plugins.slice(0, SHELF_PREVIEW).map(row)}</ul>
            </section>
          ))}
        </div>
      ) : visible.length ? (
        <section aria-busy={loading} className="plugin-market-shelf">
          {shelf ? (
            <h2>
              <button aria-label={t("返回全部插件")} className="cx-icon-button" onClick={() => returnToOverview(shelf.slug)} type="button"><ArrowLeft aria-hidden="true" /></button>
              {shelf.title}<span className="plugin-market-shelf-count">{shelf.plugins.length}</span>
            </h2>
          ) : searching ? <h2>{tf("{0} 个结果", [listed.length])}</h2> : null}
          <ul className="plugin-market-rows">{visible.map(row)}</ul>
        </section>
      ) : market && filter === "updates" && !query.trim() && !error ? (
        <CxCard><CxEmpty title={t("没有可用的更新。")} /></CxCard>
      ) : !error ? (
        <CxCard>
          <CxEmpty title={market ? t("没有匹配的插件。") : t("尚未加载插件清单。")}>
            {market && searching ? (
              <button className="cx-secondary" onClick={() => changeFilter("all", "")} type="button">{t("清除筛选")}</button>
            ) : !market ? (
              <button className="cx-secondary" disabled={loading || busy} onClick={() => void refresh()} type="button">{t("刷新索引")}</button>
            ) : null}
          </CxEmpty>
        </CxCard>
      ) : null}

      {!overview && !(filter === "installed" && configList) && listed.length > PAGE_SIZE ? (
        <nav aria-label={t("插件列表分页")} className="plugin-market-pagination">
          <Button disabled={currentPage === 0} onClick={() => turnPage(currentPage - 1)} variant="outline"><ArrowLeft aria-hidden="true" />{t("上一页")}</Button>
          <span aria-live="polite">{tf("第 {0} / {1} 页", [currentPage + 1, totalPages])}</span>
          <Button disabled={currentPage + 1 >= totalPages} onClick={() => turnPage(currentPage + 1)} variant="outline">{t("下一页")}<ArrowRight aria-hidden="true" /></Button>
        </nav>
      ) : null}

      {detailPlugin ? (
        <dialog
          aria-labelledby="plugin-market-detail-title"
          className="plugin-market-detail-dialog"
          onClick={(event) => {
            if (event.target === event.currentTarget) detailDialog.current?.close();
          }}
          onClose={closeDetails}
          ref={detailDialog}
        >
          <div className="plugin-market-detail-heading">
            <PluginIcon plugin={detailPlugin} />
            <div className="plugin-market-detail-title">
              <h2 id="plugin-market-detail-title">{detailPlugin.displayName || detailPlugin.name}</h2>
              {detailPlugin.author ? <span>{detailPlugin.author}</span> : null}
            </div>
            <Button aria-label={t("关闭详情")} autoFocus onClick={() => detailDialog.current?.close()} size="icon" variant="ghost"><X aria-hidden="true" /></Button>
          </div>
          <p className="plugin-market-detail-description">{detailPlugin.description || t("暂无插件描述。")}</p>
          <dl className="plugin-market-detail-metadata">
            <div><dt>{t("版本")}</dt><dd>{detailPlugin.version || t("版本未声明")}</dd></div>
            <div><dt>{t("体积")}</dt><dd>{formatBytes(detailPlugin.bytes) || t("未提供")}</dd></div>
            <div><dt>{t("许可")}</dt><dd>{detailPlugin.license || t("未声明许可")}</dd></div>
            <div><dt>{t("技能数")}</dt><dd>{detailPlugin.skills}</dd></div>
            {connectorLabel(pluginMarketConnector(detailPlugin)) ? <div><dt>{t("连接器")}</dt><dd>{connectorLabel(pluginMarketConnector(detailPlugin))}</dd></div> : null}
            <div><dt>{t("内部名称")}</dt><dd>{detailPlugin.name}</dd></div>
            {detailPlugin.installed && marketPluginConfigKey(detailPlugin) ? <div><dt>{t("配置键")}</dt><dd>{marketPluginConfigKey(detailPlugin)}</dd></div> : null}
            {detailPlugin.installedVersion ? <div><dt>{t("已安装")}</dt><dd>{detailPlugin.installedVersion}</dd></div> : null}
            {detailPlugin.tags.length ? <div><dt>{t("标签")}</dt><dd className="plugin-market-tags">{detailPlugin.tags.map((tag, index) => <Badge key={`${tag}:${index}`} variant="outline">{tag}</Badge>)}</dd></div> : null}
          </dl>
          <div className="plugin-market-detail-actions">
            {detailPlugin.installed ? (
              <button aria-label={tf("卸载插件 {0}", [detailPlugin.displayName || detailPlugin.name])} className="cx-secondary plugin-market-uninstall" disabled={loading || busy} onClick={() => fromDetails(uninstall, detailPlugin)} type="button">
                <Trash2 aria-hidden="true" />{detailPlugin.uninstallPending ? t("重试卸载") : t("卸载")}
              </button>
            ) : null}
            {detailPlugin.installed && !detailPlugin.updateAvailable ? null : (
              <button className="cx-primary" disabled={loading || busy} onClick={() => fromDetails(install, detailPlugin)} type="button">
                <Download aria-hidden="true" />{detailPlugin.updateAvailable ? t("更新插件") : t("安装")}
              </button>
            )}
          </div>
        </dialog>
      ) : null}
    </div>
  );
}
