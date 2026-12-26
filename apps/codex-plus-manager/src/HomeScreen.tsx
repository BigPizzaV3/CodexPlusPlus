// 首页：双卡启动台（Codex / Claude）+ 今日数字 + 左图右文精选推荐 + 紧凑赞助商列表。
import { useState, type CSSProperties } from "react";
import {
  ArrowRight,
  ChevronRight,
  ExternalLink,
  Play,
  RefreshCw,
  RotateCcw,
  Sparkles,
} from "lucide-react";
import { isAdExpired } from "./ads-cache";
import { AgentGlyph, useGatewayPayload, useTodayUsage } from "./hub-shared";
import { ClaudeAutoTakeoverRow } from "./ClaudeAutoTakeover";
import { providerEnabled, type UsageRange } from "./gateway-model";
import { TodayStats } from "./TodayStats";
import { intlLocale, t, tf } from "@/i18n";
import { CxBanner, CxSection, CxStatusIcon } from "./cx-layout";
import type { Actions, AdItem, AdsResult, AutoTakeoverResult, ToolEntry } from "./app-types";
import { autoTakeoverView, enhancementPlatform, StatusBadge, ToggleVisual } from "./app-shared";
import { type Route, type ToolId } from "./routes";

/// 置顶赞助位：只读广告源的 `top_ad/topAds`（`top_ad` 可以是单个对象或数组），过期的不显示。
function featuredAds(ads: AdsResult | null): AdItem[] {
  const sourceAds = ads?.topAds?.length ? ads.topAds : ads?.topAd ? [ads.topAd] : [];
  return sourceAds.filter((ad) => !isAdExpired(ad.expires_at));
}

/// 首页：整个程序的落脚页。
/// - 顶层：Codex / Claude 双卡启动台（各自整合连接方式摘要与自动接管底栏）
/// - 中层：今日数字一排（调用 / 成功率 / Tokens / 费用），明细去「用量」
/// - 下层：精选推荐（单条置顶左图右文横排，多条均分列排）与全部更多赞助商（紧凑双列，去重且不折叠）
export function HomeScreen({
  ads,
  actions,
  tools,
  codexRunning,
  launchPending,
  onLaunchCodex,
  onNavigate,
  onOpenAgent,
  autoTakeover,
  autoTakeoverOn,
  watcherEnabled,
}: {
  ads: AdsResult | null;
  actions: Actions;
  tools: ToolEntry[];
  codexRunning: boolean;
  launchPending: boolean;
  onLaunchCodex: () => void;
  onNavigate: (route: Route, usageRange?: UsageRange) => void;
  onOpenAgent: (agent: ToolId, destination?: Route) => void;
  autoTakeover: AutoTakeoverResult | null;
  /** 设置还没读到时为 null，开关先禁用。 */
  autoTakeoverOn: boolean | null;
  watcherEnabled: boolean | null;
}) {
  const gateway = useGatewayPayload(10_000);
  const usage = useTodayUsage();
  const [refreshingAds, setRefreshingAds] = useState(false);
  const connected = new Set((gateway?.agents ?? []).filter((agent) => agent.enabled).map((agent) => agent.agent as string));
  const gatewayInUse = connected.size > 0;
  const pool = gateway?.pool ?? [];

  const topAds = featuredAds(ads);
  const topIdentities = new Set(topAds.map(adIdentity));
  const adPool = (ads?.ads ?? []).filter((ad) => !isAdExpired(ad.expires_at) && !topIdentities.has(adIdentity(ad)));
  // 大横幅只放置顶位（top_ad / topAds），没有置顶位就不显示；推荐池里的赞助商只进下面的列表。
  const heroes = topAds;
  const rest = adPool.filter((ad) => ad.type === "sponsor");
  const open = (ad: AdItem) => void actions.openExternalUrl(ad.url);

  // Codex 自动接管状态与提示：收进 Codex 卡底栏，异常或未开登录自启时再展开提醒。
  const takeover = autoTakeoverView(autoTakeover);
  const takeoverNeedsLogin = autoTakeoverOn === true && watcherEnabled === false;
  const codexOffTip = enhancementPlatform === "windows"
    ? t("打开后，直接打开 Codex（开始菜单、任务栏）也会自动接管并注入增强，不用再从 Codex++ 启动。")
    : t("打开后，直接打开 Codex（Dock、启动台）也会自动接管并注入增强，不用再从 Codex++ 启动。");
  const codexWarnTip = t("官方 App 已在运行且没有调试端口时，会先退出再带参数重开（可能中断正在进行的操作）。");
  const codexTakeoverNote = autoTakeoverOn === true && (takeover.status !== "ok" || takeoverNeedsLogin)
    ? [takeover.detail, takeoverNeedsLogin ? t("Codex++ 没有设为登录时打开，退出 Codex++ 后不会接管。") : ""].filter(Boolean).join(" ")
    : "";

  const codexExclude = new Set(gateway?.gateway.bindings?.codex?.poolExclude ?? []);
  const codexPoolCount = pool.filter((entry) => providerEnabled(entry) && !codexExclude.has(entry.id)).length;

  const claudeCodeAgent = gateway?.agents.find((agent) => agent.agent === "claude");
  const claudeDirectName = claudeCodeAgent?.directPoolProvider
    ? pool.find((entry) => entry.id === claudeCodeAgent.directPoolProvider)?.name ?? null
    : null;
  const claudeDesktopConnected = connected.has("claude-desktop");

  const hasClaudeCode = tools.some((tool) => tool.id === "claude");
  const hasClaudeDesktop = tools.some((tool) => tool.id === "claude-desktop");
  const homeTools = tools.filter((tool) => tool.id !== "claude-desktop" || !hasClaudeCode);

  const renderAgentCard = (tool: ToolEntry) => {
    const viaGateway = connected.has(tool.id);

    if (tool.id === "codex") {
      const modeText = viaGateway
        ? (codexPoolCount ? tf("经共享供应商 · {0} 家", [codexPoolCount]) : t("经共享供应商"))
        : tool.activeRelayName
          ? tf("直连 · {0}", [tool.activeRelayName])
          : t("直连");

      return (
        <div className="home-agent-card" key={tool.id}>
          <div className="home-agent-top">
            <div className="home-agent-identity" onClick={() => onOpenAgent(tool.id)} role="button" tabIndex={0} onKeyDown={(event) => { if (event.key === "Enter" || event.key === " ") { event.preventDefault(); onOpenAgent(tool.id); } }}>
              <CxStatusIcon tone={codexRunning ? "ok" : "off"}>
                <AgentGlyph agent="codex" className="home-agent-glyph" />
              </CxStatusIcon>
              <div className="home-agent-title-wrap">
                <div className="home-agent-title-row">
                  <strong>{tool.name}</strong>
                  <span className={`home-status-pill${codexRunning ? " is-ok" : ""}`}>
                    <i aria-hidden="true" className="home-status-dot" />
                    {codexRunning ? t("运行中") : t("未运行")}
                  </span>
                </div>
              </div>
            </div>
            <button
              className={codexRunning ? "cx-secondary" : "cx-primary"}
              disabled={launchPending}
              onClick={onLaunchCodex}
              type="button"
            >
              {codexRunning ? <RotateCcw /> : <Play />}
              {codexRunning ? t("重启") : t("启动")}
            </button>
          </div>

          <div className="home-agent-links">
            <button className="home-agent-link" onClick={() => onOpenAgent("codex", "relay")} type="button">
              <span className="home-agent-link-k">{t("连接与供应商")}</span>
              <span className="home-agent-link-v">
                <span>{modeText}</span>
                <ChevronRight aria-hidden="true" />
              </span>
            </button>
            <button className="home-agent-link" onClick={() => onOpenAgent("codex", "userScripts")} type="button">
              <span className="home-agent-link-k">{t("万物皆拓展")}</span>
              <span className="home-agent-link-v">
                <span>{t("界面、工具与钩子")}</span>
                <ChevronRight aria-hidden="true" />
              </span>
            </button>
          </div>

          <div className="home-takeover-foot">
            <div className="home-takeover-main">
              <div className="home-takeover-title">
                <span>{t("自动接管 Codex")}</span>
                {autoTakeoverOn ? <StatusBadge status={takeover.status} label={takeover.label} /> : null}
                <button
                  aria-label={`${codexOffTip} ${codexWarnTip}`}
                  className="home-help-tip"
                  title={`${codexOffTip}\n${codexWarnTip}`}
                  type="button"
                >
                  ?
                </button>
              </div>
              <div className="home-takeover-controls">
                <label className="switch-row compact relay-master-switch relay-master-switch-compact home-takeover-switch">
                  <input
                    aria-label={t("开启自动接管")}
                    checked={autoTakeoverOn === true}
                    disabled={autoTakeoverOn === null}
                    onChange={(event) => void actions.setAutoTakeover(event.currentTarget.checked)}
                    type="checkbox"
                  />
                  <ToggleVisual />
                </label>
              </div>
            </div>
            {codexTakeoverNote || takeoverNeedsLogin ? (
              <div className="home-takeover-extra">
                {codexTakeoverNote ? <p className="home-takeover-note">{codexTakeoverNote}</p> : null}
                {takeoverNeedsLogin ? (
                  <div className="home-takeover-actions">
                    <button className="cx-secondary" onClick={() => void actions.setWatcherEnabled(true)} type="button">
                      {t("登录时打开 Codex++")}
                    </button>
                  </div>
                ) : null}
              </div>
            ) : null}
          </div>
        </div>
      );
    }

    if (tool.id === "claude" || tool.id === "claude-desktop") {
      const claudeConnected = (hasClaudeCode && viaGateway) || (hasClaudeDesktop && claudeDesktopConnected);
      const codeStatus = viaGateway
        ? t("经本地服务")
        : claudeDirectName
          ? tf("直连 · {0}", [claudeDirectName])
          : t("直连");
      // Claude Desktop 只能经本地服务，没有直连一说：没接入就直说「未接入」，和侧栏一致。
      const desktopStatus = claudeDesktopConnected ? t("经本地服务") : t("未接入");
      const primaryClaudeTool: ToolId = hasClaudeCode ? "claude" : "claude-desktop";
      return (
        <div className="home-agent-card" key="claude">
          <div className="home-agent-top">
            <div className="home-agent-identity" onClick={() => onOpenAgent(primaryClaudeTool)} role="button" tabIndex={0} onKeyDown={(event) => { if (event.key === "Enter" || event.key === " ") { event.preventDefault(); onOpenAgent(primaryClaudeTool); } }}>
              <CxStatusIcon tone={claudeConnected ? "ok" : "off"}>
                <AgentGlyph agent="claude" className="home-agent-glyph" />
              </CxStatusIcon>
              <div className="home-agent-title-wrap">
                <div className="home-agent-title-row">
                  <strong>Claude</strong>
                  <span className={`home-status-pill${claudeConnected ? " is-ok" : ""}`}>
                    <i aria-hidden="true" className="home-status-dot" />
                    {claudeConnected ? t("经本地服务") : hasClaudeCode ? t("直连") : t("未接入")}
                  </span>
                </div>
              </div>
            </div>
            <button className="cx-secondary" onClick={() => onOpenAgent(primaryClaudeTool)} type="button">
              {t("进入管理")}
              <ChevronRight aria-hidden="true" />
            </button>
          </div>

          <div className="home-agent-links">
            {hasClaudeCode ? (
              <button className="home-agent-link" onClick={() => onOpenAgent("claude", "claudeProviders")} type="button">
                <span className="home-agent-link-k">Claude Code</span>
                <span className="home-agent-link-v">
                  <span>{codeStatus}</span>
                  <ChevronRight aria-hidden="true" />
                </span>
              </button>
            ) : null}
            {hasClaudeDesktop ? (
              <button className="home-agent-link" onClick={() => onOpenAgent("claude-desktop", "claudeDesktopProviders")} type="button">
                <span className="home-agent-link-k">Claude Desktop</span>
                <span className="home-agent-link-v">
                  <span>{desktopStatus}</span>
                  <ChevronRight aria-hidden="true" />
                </span>
              </button>
            ) : null}
          </div>

          {hasClaudeDesktop ? (
            <ClaudeAutoTakeoverRow
              key="claude-auto-takeover"
              loginReminder
              onEnableLogin={() => actions.setWatcherEnabled(true)}
              title={t("自动接管 Claude")}
              variant="card-footer"
            />
          ) : null}
        </div>
      );
    }

    return (
      <div className="home-agent-card" key={tool.id}>
        <div className="home-agent-top">
          <div className="home-agent-identity" onClick={() => onOpenAgent(tool.id)} role="button" tabIndex={0} onKeyDown={(event) => { if (event.key === "Enter" || event.key === " ") { event.preventDefault(); onOpenAgent(tool.id); } }}>
            <CxStatusIcon tone={viaGateway ? "ok" : "off"}>
              <AgentGlyph agent={tool.id} className="home-agent-glyph" />
            </CxStatusIcon>
            <div className="home-agent-title-wrap">
              <div className="home-agent-title-row">
                <strong>{tool.name}</strong>
                <span className={`home-status-pill${viaGateway ? " is-ok" : ""}`}>
                  <i aria-hidden="true" className="home-status-dot" />
                  {viaGateway ? t("经本地服务") : gatewayInUse ? t("未接入") : t("直连")}
                </span>
              </div>
            </div>
          </div>
          <button className="cx-secondary" onClick={() => onOpenAgent(tool.id)} type="button">
            {t("进入管理")}
            <ChevronRight aria-hidden="true" />
          </button>
        </div>
      </div>
    );
  };

  // 本地服务一行小字放在「状态」标题右侧：没接入时说明在直连，点进去就是它的总览。
  const serviceRunning = Boolean(gateway?.helperRunning && gatewayInUse);
  const serviceLabel = serviceRunning
    ? `${t("本地服务")} · ${tf("端口 {0}", [gateway?.port ?? 0])}`
    : gatewayInUse ? `${t("本地服务")} · ${t("未运行")}` : `${t("本地服务")} · ${t("直连模式")}`;

  const handleRefreshAds = async () => {
    if (refreshingAds) return;
    setRefreshingAds(true);
    try {
      await actions.refreshAds();
    } finally {
      setRefreshingAds(false);
    }
  };

  const refreshAdsButton = (
    <button
      aria-busy={refreshingAds}
      className="home-refresh-btn"
      disabled={refreshingAds}
      onClick={() => void handleRefreshAds()}
      title={t("刷新推荐")}
      type="button"
    >
      <RefreshCw aria-hidden="true" className={refreshingAds ? "animate-spin" : undefined} />
      <span>{refreshingAds ? t("刷新中…") : t("刷新推荐")}</span>
    </button>
  );

  return (
    <div className="tp-page home-page">
      <CxSection
        aside={gateway ? (
          <button className="home-service-link" onClick={() => onNavigate("hub")} type="button">
            <i aria-hidden="true" className={`home-status-dot${serviceRunning ? " is-ok" : ""}`} />
            {serviceLabel}
            <ChevronRight aria-hidden="true" />
          </button>
        ) : null}
        title={t("状态")}
      >
        <div className="home-agent-grid">
          {homeTools.map(renderAgentCard)}
        </div>
      </CxSection>

      <CxSection
        aside={(
          <span className="home-section-aside">
            {usage.updatedAt !== null ? <span>{t("更新时间")} {new Date(usage.updatedAt).toLocaleTimeString(intlLocale())}</span> : null}
            <button className="home-service-link" onClick={() => onNavigate("gatewayUsage", "today")} type="button">
              {t("用量明细")}
              <ChevronRight aria-hidden="true" />
            </button>
          </span>
        )}
        title={t("今日")}
      >
        {usage.error ? (
          <CxBanner tone="warn" title={usage.summary ? t("刷新失败，当前显示上次读取的用量。") : t("读取失败")}
            detail={usage.error === t("读取失败") ? undefined : t(usage.error)}>
            <button className="home-refresh-btn" disabled={usage.loading} onClick={() => void usage.retry()} type="button">
              {usage.loading ? t("刷新中…") : t("重试")}
            </button>
          </CxBanner>
        ) : null}
        {usage.summary || !usage.error ? <TodayStats usage={usage.summary} /> : null}
      </CxSection>

      {heroes.length ? (
        <CxSection
          aside={(
            <span className="home-section-aside">
              <span>{t("赞助商推荐：支持 Codex++ 的服务")}</span>
              {refreshAdsButton}
            </span>
          )}
          title={t("精选推荐")}
        >
          <div
            className="home-heroes"
            data-dense={heroes.length >= 3 || undefined}
            data-single={heroes.length === 1 || undefined}
            style={{ "--hero-cols": heroes.length } as CSSProperties}
          >
            {heroes.map((ad) => (
              <div
                className="home-hero"
                key={adIdentity(ad)}
                onClick={() => open(ad)}
                onKeyDown={(event) => { if (event.key === "Enter" || event.key === " ") { event.preventDefault(); open(ad); } }}
                role="link"
                tabIndex={0}
                title={`${ad.description}\n${ad.url}`}
              >
                {ad.image ? <img alt="" className="home-hero-image" src={ad.image} /> : <span className="home-hero-image home-hero-placeholder"><Sparkles aria-hidden="true" /></span>}
                <div className="home-hero-body">
                  <div className="home-hero-head">
                    <strong>{formatAdTitle(ad.title)}</strong>
                  </div>
                  <p className="home-hero-text">{ad.description}</p>
                  {ad.highlights?.length ? (
                    <div className="home-hero-chips">
                      {ad.highlights.filter(Boolean).slice(0, 4).map((item) => <span key={item}>{item}</span>)}
                    </div>
                  ) : null}
                  <div className="home-hero-foot">
                    <span className="home-hero-host">{adHost(ad.url)}</span>
                    <span className="home-hero-cta">{t("了解更多")}<ArrowRight aria-hidden="true" /></span>
                  </div>
                </div>
              </div>
            ))}
          </div>
        </CxSection>
      ) : null}

      {rest.length ? (
        <CxSection aside={heroes.length ? undefined : refreshAdsButton} count={rest.length} title={t("更多赞助商")}>
          <div className="home-sponsors">
            {rest.map((ad) => (
              <div
                className="home-sponsor"
                key={adIdentity(ad)}
                onClick={() => open(ad)}
                onKeyDown={(event) => { if (event.key === "Enter" || event.key === " ") { event.preventDefault(); open(ad); } }}
                role="link"
                tabIndex={0}
                title={`${ad.description}\n${ad.url}`}
              >
                {ad.image ? <img alt="" className="home-sponsor-thumb" loading="lazy" src={ad.image} /> : <span className="home-sponsor-thumb home-hero-placeholder"><Sparkles aria-hidden="true" /></span>}
                <div className="home-sponsor-body">
                  <div className="home-sponsor-head">
                    <strong>{formatAdTitle(ad.title)}</strong>
                    {(ad.highlights ?? []).filter(Boolean).slice(0, 2).map((item) => <span className="home-sponsor-chip" key={item}>{item}</span>)}
                  </div>
                  <p className="home-sponsor-text">{ad.description}</p>
                </div>
                <ExternalLink aria-hidden="true" className="home-sponsor-go" />
              </div>
            ))}
          </div>
        </CxSection>
      ) : null}
    </div>
  );
}

/// 卡片右上角显示落地页域名，点之前就知道会打开哪里。
function adHost(url: string): string {
  try {
    return new URL(url).host.replace(/^www\./, "");
  } catch {
    return "";
  }
}

/// 广告标题原样展示。
function formatAdTitle(title: string) {
  return title.trim() || title;
}

/// 广告的「同一家」判据：按落地 URL（去 query / 尾斜杠）比，退回标题。
function adIdentity(ad: AdItem): string {
  const url = (ad.url || "").trim();
  if (url) {
    try {
      const parsed = new URL(url);
      return `${parsed.host}${parsed.pathname}`.replace(/\/+$/, "").toLowerCase();
    } catch {
      return url.replace(/[?#].*$/, "").replace(/\/+$/, "").toLowerCase();
    }
  }
  return (ad.title || "").trim().toLowerCase();
}
