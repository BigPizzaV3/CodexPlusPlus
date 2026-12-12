// 拓展页（用户脚本、脚本市场、内置拓展）与启动急救页。
import { invoke } from "@tauri-apps/api/core";
import { Blocks, Check, Download, ExternalLink, Info, Loader2, Palette, Plus, PowerOff, RefreshCw, RotateCcw, Settings, Sparkles, Trash2, AppWindow, Upload, Wand2 } from "lucide-react";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { isGitHubRepositoryHomepage } from "./github-repository";
import { appConfirm } from "./app-dialog";
import { DshPluginsPanel } from "./DshPluginsPanel";
import { CommunityExtensionsPanel, request as communityRequest, type CommunityMergedBundle, type CommunitySort, type MarketQuickFilter } from "./CommunityExtensionsPanel";
import { ExtensionRemixDialog, type RemixResult } from "./ExtensionEcosystem";
import { ExtensionCard, ExtensionCover, ExtensionDetailDialog, githubAvatar, type ExtensionDetailInfo } from "./ExtensionCard";
import { CuratedPackagesSection } from "./CuratedPackages";
import { ExtensionPublishDialog } from "./ExtensionPublishDialog";
import { MyPublishedPanel } from "./MyPublishedPanel";
import { AppSelect } from "./AppSelect";
import { ClaudePageExtensions } from "./ClaudePageExtensions";
import { useClaudeEnhance } from "./claude-enhance";
import { ExtensionConfigForm } from "./extension-config-form";
import { ExtensionManagerPanel } from "./ExtensionManagerPanel";
import { AgentGlyph } from "./hub-shared";
import { TopbarActions } from "./TopbarActions";
import { defaultMarketSort, parseMarketTime, relativeAge, sortMarketScripts, type LocalScriptState, type ScriptMarketSort } from "./script-market-model";
import { claudeParts, extensionEnabledForHost, extensionsForHost, extensionStateForHost, type ClaudePageStatus, type ExtensionHost } from "./extension-host-model";
import { Menu, MenuItem } from "./ManagementPages";
import {
  builtinSettingValue,
  enhancementItem,
  isEnhancementItemMasterGated,
  managerBuiltinCards,
  managerStandaloneGroup,
  type EnhancementSettingItem,
} from "./enhancement-catalog";
import { getLanguage, t, tf } from "@/i18n";
import { CxBadge, CxBanner, CxCard, CxEmpty, CxFilters, CxRow, CxSection, CxStatusIcon, CxToolbar } from "./cx-layout";
import { Puzzle } from "lucide-react";
import * as AgentCx from "./cx-layout"; // cx-pages:agents：Agent 页面在函数内解构，避免和别的分组的具名导入重名
import type { Actions, BackendSettings, BuiltinExtension, ScriptMarketItem, ScriptMarketResult, SettingsResult, UserScriptInventory } from "./app-types";
import type { WebSearchSettings } from "./web-search-settings";
import { webSearchSettingsIssue } from "./web-search-settings";
import type { ManagerExtensionPage, ManagerPageConflict } from "./extension-manager-pages";
import { isKnownRoute, localServiceRoutes, routeTitle } from "./routes";
import { AutoSaveStatus, enhancementPlatform, ToggleVisual, useEnhanceAutoSave, webSearchSettingsValidationMessage } from "./app-shared";

const SCRIPT_MARKET_REPOSITORY_URL = "https://github.com/BigPizzaV3/CodexPlusPlusScriptMarket";

/// 「启动急救」页：把所有能让 Codex 恢复启动 / 恢复正常显示的开关放在一处——
/// 增强总开关（关掉后 Codex 不再注入，没法在 Codex 里再打开）、总开关关掉后仍生效的独立模式补丁、
/// 本地拓展总开关与「下次启动跳过拓展」、恢复默认皮肤。其余内置拓展的开关、语音输入与下一步建议的
/// 服务配置都只在 Codex 里的 Codex++ 设置页里改。旧的 dreamSkin 路由也落到这一页。
export function EnhanceScreen({
  dirty,
  form,
  onFormChange: applyForm,
  settings,
  launchPending,
  skinRestartPending,
  actions,
}: {
  dirty: boolean;
  form: BackendSettings;
  onFormChange: (value: BackendSettings) => void;
  settings: SettingsResult | null;
  launchPending: boolean;
  /** 恢复默认皮肤（或网页一键换肤）已保存，重启 Codex 才完整生效。 */
  skinRestartPending: boolean;
  actions: Actions;
}) {
  const { CxBadge, CxBanner, CxCard, CxRow, CxSection, CxStatusIcon } = AgentCx;
  const standaloneGroup = managerStandaloneGroup();
  const standaloneCards = useMemo(() => managerBuiltinCards(managerStandaloneGroup().id, enhancementPlatform), []);
  // 说明里写了要重启 Codex 的开关：改动时记下改之前的值，页面顶部汇总成一条「重启 Codex 生效」。
  const restartItems = useMemo(() => standaloneCards
    .flatMap((card) => (card.item ? [{ key: card.item.key, title: card.item.title, description: card.item.description }] : []))
    .filter((item) => RESTART_HINT.test(t(item.description))), [standaloneCards]);
  const restartOriginal = useRef(new Map<string, unknown>());
  const [restartBusy, setRestartBusy] = useState(false);
  const [restoringSkin, setRestoringSkin] = useState(false);
  const [fullAccessLock, setFullAccessLock] = useState<{ locked: boolean; managed: boolean; path: string; hasBackup: boolean; template: string } | null>(null);
  const [fullAccessBusy, setFullAccessBusy] = useState(false);
  useEffect(() => {
    void invoke<{ status: string; locked?: boolean; managed?: boolean; path?: string; hasBackup?: boolean; template?: string }>("get_full_access_lock_status")
      .then((res) => {
        if (typeof res?.locked === "boolean") {
          setFullAccessLock({
            locked: res.locked,
            managed: Boolean(res.managed),
            path: res.path || "",
            hasBackup: Boolean(res.hasBackup),
            template: res.template || "",
          });
        }
      })
      .catch(() => {});
  }, []);
  const onFormChange = (next: BackendSettings) => {
    for (const item of restartItems) {
      const before = builtinSettingValue(form, item.key);
      if (before !== builtinSettingValue(next, item.key) && !restartOriginal.current.has(item.key)) restartOriginal.current.set(item.key, before);
    }
    applyForm(next);
  };
  const restartPending = restartItems.filter((item) => restartOriginal.current.has(item.key)
    && restartOriginal.current.get(item.key) !== builtinSettingValue(form, item.key));
  // 皮肤的待重启状态在 App 里（重启后清掉）；「稍后」只在本页收起这一项。
  const [skinDismissed, setSkinDismissed] = useState(false);
  const skinPending = skinRestartPending && !skinDismissed;
  const restartLabels = [
    ...restartPending.map((item) => t(item.title).replace(EXPERIMENTAL_TITLE, "")),
    ...(skinPending ? [t("恢复默认皮肤")] : []),
  ];
  const [, setRestartDismissed] = useState(0);
  const clearRestartPending = () => { restartOriginal.current.clear(); setSkinDismissed(true); setRestartDismissed((value) => value + 1); };
  const autoSave = useEnhanceAutoSave(dirty, form, actions.autoSaveSettings);
  const masterEnabled = form.enhancementsEnabled;
  const masterItem = enhancementItem("enhancementsEnabled");
  const inventory = settings?.user_scripts;
  const localEnabled = inventory?.enabled !== false;
  const skipNextStart = Boolean(inventory?.skip_next_start);
  const skinActive = masterEnabled && form.codexAppDreamSkinEnabled && !form.codexAppDreamSkinPaused;
  const skinState = !masterEnabled
    ? t("内置拓展已关闭")
    : !form.codexAppDreamSkinEnabled
      ? t("皮肤未启用")
      : form.codexAppDreamSkinPaused
        ? t("已恢复原始外观")
        : t("皮肤已启用");
  const themeName = form.codexAppDreamSkinThemeConfig?.name?.trim() || t("未记录");
  return (
    <div className="settings-page enhance-page sectioned-page cx-enhance-page">
      <div
        className="cx-enhance-bar"
        hidden={autoSave.state === "idle"}
        id="enhance-page-controls"
        style={autoSave.state === "idle" ? { display: "none" } : undefined}
      >
        <span className="cx-toolbar-spacer" />
        <span className="enhance-save-actions cx-enhance-save">
          <AutoSaveStatus state={autoSave} />
        </span>
      </div>
      <div className="sectioned-body cx-enhance-body">
      {restartLabels.length ? (
        <CxBanner
          detail={restartLabels.join(t("、"))}
          icon={<RotateCcw />}
          title={tf("{0} 项改动重启 Codex 后生效", [restartLabels.length])}
          tone="warn"
        >
          <button className="cx-secondary" onClick={clearRestartPending} type="button">{t("稍后")}</button>
          <button
            className="cx-primary"
            disabled={restartBusy || launchPending}
            onClick={() => void (async () => {
              setRestartBusy(true);
              try {
                if (await actions.restart()) clearRestartPending();
              } finally {
                setRestartBusy(false);
              }
            })()}
            type="button"
          >
            {restartBusy ? <Loader2 className="cx-dash-spin" /> : <RotateCcw />}
            {t("重启 Codex")}
          </button>
        </CxBanner>
      ) : null}
      {masterEnabled ? null : (
        <CxBanner icon={<PowerOff />} title={t("内置拓展已全部暂停")} detail={t("独立模式里的补丁仍然生效；服务配置会保留。")} tone="warn">
          <button className="cx-primary" onClick={() => onFormChange({ ...form, enhancementsEnabled: true })} type="button">{t("全部启用")}</button>
        </CxBanner>
      )}
      <CxCard>
        <div className="feature-toggle cx-enhance-moved" data-enhance-moved="codex">
          <span>
            <strong>{t("Codex 打不开或显示异常时在这里处理")}</strong>
            <small>{t("这里只放能让 Codex 恢复启动的开关；各项内置拓展的开关在 Codex 左侧栏的「Codex++」设置页里。")}</small>
          </span>
        </div>
      </CxCard>
      {/* 总开关和下面几组一样放进卡片：一行标题 + 说明，右侧开关。 */}
      <CxSection className="cx-feature-group" id="enhance-group-master" title={t("内置拓展")}>
        <CxCard className="cx-feature-card">
          <FeatureToggle
            checked={form.enhancementsEnabled}
            detail={t(masterItem.description)}
            onChange={(value) => onFormChange({ ...form, enhancementsEnabled: value })}
            title={t(masterItem.title)}
          />
        </CxCard>
      </CxSection>
      <FeatureGroup id="enhance-group-standalone" title={t(standaloneGroup.title)} detail={t(standaloneGroup.description ?? "")}>
        {standaloneCards.map((card) => (card.item ? (
          <EnhancementSettingControl key={card.id} item={card.item} form={form} onFormChange={onFormChange} masterEnabled={masterEnabled} />
        ) : null))}
      </FeatureGroup>
      <WebSearchSettingsPanel form={form} onFormChange={onFormChange} />
      {/* 本地拓展的整体开关立即生效（不走设置表单的自动保存），和「万物皆拓展」页的三点菜单是同一份状态。 */}
      <CxSection className="cx-feature-group" id="enhance-group-extensions" title={t("本地拓展")}>
        <CxCard className="cx-feature-card">
          <FeatureToggle
            checked={localEnabled}
            detail={t("关掉后 Codex 不再注入任何本地拓展；各拓展的启停设置不会改变")}
            disabled={!inventory}
            onChange={(value) => void actions.setUserScriptsEnabled(value, "codex")}
            title={t("启用本地拓展")}
          />
          <FeatureToggle
            checked={skipNextStart}
            detail={t("拓展导致黑屏或卡死时，下一次启动先跳过拓展；各拓展的启停设置不会改变")}
            disabled={!inventory}
            onChange={(value) => void actions.setUserScriptsSkipNextStart(value)}
            title={t("下次启动跳过拓展")}
          />
        </CxCard>
      </CxSection>
      <CxSection className="cx-feature-group" id="enhance-group-permissions" title={t("主窗口权限策略")}>
        <CxCard className="cx-feature-card">
          <FeatureToggle
            checked={Boolean(fullAccessLock?.locked)}
            detail={tf("通过写入机器级策略文件 {0} 强制锁定「完全访问权限」，防止 Codex 重启或恢复会话时回退为「帮我批准」。会影响本机所有 Codex 实例，关闭时自动还原备份。", [fullAccessLock?.path || "requirements.toml"])}
            disabled={fullAccessBusy || !fullAccessLock}
            onChange={(value) => {
              if (fullAccessBusy) return;
              void (async () => {
                if (value) {
                  const ok = await appConfirm(
                    t("开启后将写入机器级 requirements.toml，对本机所有 Codex 会话（含多开实例）强制锁定「完全访问权限」。关闭时会自动恢复备份。确认开启吗？"),
                    { title: t("锁定完全访问权限"), confirmText: t("确认锁定"), danger: true },
                  );
                  if (!ok) return;
                }
                setFullAccessBusy(true);
                try {
                  const res = await invoke<{ status: string; message: string; locked?: boolean; managed?: boolean; path?: string; hasBackup?: boolean; template?: string }>("set_full_access_lock", { enabled: value });
                  if (typeof res?.locked === "boolean") {
                    setFullAccessLock({
                      locked: res.locked,
                      managed: Boolean(res.managed),
                      path: res.path || "",
                      hasBackup: Boolean(res.hasBackup),
                      template: res.template || "",
                    });
                  }
                  if (res?.status !== "ok") {
                    await actions.showMessage(t("锁定完全访问权限"), t(res?.message || "操作失败"), "failed");
                  }
                } catch (error) {
                  await actions.showMessage(t("锁定完全访问权限"), String(error), "failed");
                } finally {
                  setFullAccessBusy(false);
                }
              })();
            }}
            title={t("锁定完全访问权限")}
          />
        </CxCard>
      </CxSection>
      {/* 皮肤的界面已移到 Codex 里（Codex++ → 设置 → 皮肤，见 96-dream-skin-page.js），这里只留恢复默认皮肤。 */}
      <CxSection className="enhance-skin-section" id="enhance-group-skin" title={t("皮肤")}>
        <CxCard>
          <CxRow
            badges={<CxBadge tone={skinActive ? "ok" : "neutral"}>{skinState}</CxBadge>}
            detail={<span role="status">{tf("当前主题：{0}", [themeName])}</span>}
            icon={<CxStatusIcon tone={skinActive ? "ok" : "off"}><Palette /></CxStatusIcon>}
            title={t("当前皮肤")}
            tooltip={t("皮肤已移到 Codex 里：打开 Codex 左侧的 Codex++ → 设置 → 皮肤，可以换主题、装社区和市场主题、编辑主题。")}
          />
          <CxRow
            detail={t("皮肤让 Codex 显示异常或打不开时使用：关掉皮肤并清掉当前窗口里的皮肤，主题库不受影响；重启 Codex 后完整生效。")}
            icon={<CxStatusIcon tone="warn"><RotateCcw /></CxStatusIcon>}
            title={t("恢复默认皮肤")}
          >
            <button
              className="cx-secondary"
              disabled={restoringSkin}
              onClick={() => void (async () => {
                if (restoringSkin) return;
                if (!(await appConfirm(t("确定恢复默认皮肤？会关闭当前皮肤并清掉当前窗口的皮肤样式，主题库不受影响。"), { title: t("恢复默认皮肤"), confirmText: t("恢复默认皮肤") }))) return;
                setRestoringSkin(true);
                setSkinDismissed(false);
                try {
                  await actions.restoreDreamSkin();
                } finally {
                  setRestoringSkin(false);
                }
              })()}
              type="button"
            >
              {restoringSkin ? <Loader2 className="cx-dash-spin" /> : <RotateCcw />}
              {restoringSkin ? t("恢复中…") : t("恢复默认皮肤")}
            </button>
          </CxRow>
        </CxCard>
        <p className="dream-skin-about">
          {t("项目来源：Fei-Away/Codex-Dream-Skin · 原作者 Fei-Away · MIT License · 第三方图片需自行确认授权")}
        </p>
      </CxSection>
      </div>
    </div>
  );
}

function WebSearchSettingsPanel({ form, onFormChange }: {
  form: BackendSettings;
  onFormChange: (value: BackendSettings) => void;
}) {
  const { CxCard, CxSection, CxStatusIcon } = AgentCx;
  const updateWebSearch = (patch: Partial<WebSearchSettings>) => onFormChange({
    ...form,
    webSearch: { ...form.webSearch, ...patch },
  });
  const issue = webSearchSettingsValidationMessage(webSearchSettingsIssue(form.webSearch));
  const providerKey = form.webSearch.provider === "exa" ? form.webSearch.exaApiKey : form.webSearch.tavilyApiKey;
  const providerKeyEnv = form.webSearch.provider === "exa" ? form.webSearch.exaApiKeyEnv : form.webSearch.tavilyApiKeyEnv;
  const number = (value: unknown, fallback: number, min: number, max: number) => {
    const parsed = Number(value);
    return Number.isFinite(parsed) ? Math.min(max, Math.max(min, Math.round(parsed))) : fallback;
  };
  return (
    <CxSection className="cx-feature-group" id="enhance-web-search" title={t("Web 搜索")}>
      <CxCard className="cx-feature-card">
        <FeatureToggle
          checked={form.webSearch.enabled}
          detail={t("模型请求 web_search 时，由 Codex++ 调用搜索服务并把结果回填给模型。")}
          disabled={!form.enhancementsEnabled}
          onChange={(enabled) => updateWebSearch({ enabled })}
          title={t("启用服务端 Web 搜索")}
        />
        <div className="form-row">
          <Label className="field">
            <span>{t("搜索提供商")}</span>
            <AppSelect
              ariaLabel={t("搜索提供商")}
              onChange={(provider) => updateWebSearch({ provider })}
              options={[
                { value: "exa", label: "Exa" },
                { value: "tavily", label: "Tavily" },
              ]}
              value={form.webSearch.provider}
            />
          </Label>
          <Label className="field">
            <span>{t("结果数量")}</span>
            <Input
              max={20}
              min={1}
              onChange={(event) => updateWebSearch({ resultLimit: number(event.currentTarget.value, 5, 1, 20) })}
              type="number"
              value={form.webSearch.resultLimit}
            />
          </Label>
        </div>
        <Label className="field">
          <span>API Key</span>
          <Input
            autoComplete="off"
            onChange={(event) => updateWebSearch(
              form.webSearch.provider === "exa"
                ? { exaApiKey: event.currentTarget.value }
                : { tavilyApiKey: event.currentTarget.value },
            )}
            spellCheck={false}
            type="password"
            value={providerKey}
          />
        </Label>
        <details className="stepwise-advanced enhance-service-advanced">
          <summary>{t("高级参数")}</summary>
          <div className="form-row">
            <Label className="field">
              <span>{t("API Key 环境变量")}</span>
              <Input
                onChange={(event) => updateWebSearch(
                  form.webSearch.provider === "exa"
                    ? { exaApiKeyEnv: event.currentTarget.value }
                    : { tavilyApiKeyEnv: event.currentTarget.value },
                )}
                placeholder={form.webSearch.provider === "exa" ? "EXA_API_KEY" : "TAVILY_API_KEY"}
                spellCheck={false}
                value={providerKeyEnv}
              />
            </Label>
            <Label className="field">
              <span>{t("搜索超时（秒）")}</span>
              <Input
                max={60}
                min={1}
                onChange={(event) => updateWebSearch({ timeoutSeconds: number(event.currentTarget.value, 20, 1, 60) })}
                type="number"
                value={form.webSearch.timeoutSeconds}
              />
            </Label>
            <Label className="field">
              <span>{t("最大搜索轮数")}</span>
              <Input
                max={10}
                min={1}
                onChange={(event) => updateWebSearch({ maxRounds: number(event.currentTarget.value, 3, 1, 10) })}
                type="number"
                value={form.webSearch.maxRounds}
              />
            </Label>
          </div>
        </details>
        {issue ? <p className="field-hint" role="alert">{issue}</p> : null}
        <div className="hint-line enhance-service-note">
          <CxStatusIcon tone="off"><Info /></CxStatusIcon>
          <span>{t("仅 Chat Completions 供应商会使用此能力；Responses 原生搜索仍由上游执行。查询词会发送到所选搜索服务。")}</span>
        </div>
      </CxCard>
    </CxSection>
  );
}

type BooleanSettingKey = { [K in keyof BackendSettings]-?: BackendSettings[K] extends boolean ? K : never }[keyof BackendSettings];

/// 按设置项清单渲染一个增强设置：bool 是开关卡，select 是带下拉的卡片。
/// 受总开关控制的项在增强关闭时禁用；独立模式补丁（masterGated: false）始终可改，
/// 并按总开关状态切换说明（descriptionWhenEnhancementsOn）。
function EnhancementSettingControl({
  item,
  form,
  onFormChange,
  masterEnabled,
  onToggle,
}: {
  item: EnhancementSettingItem;
  form: BackendSettings;
  onFormChange: (value: BackendSettings) => void;
  masterEnabled: boolean;
  /** 需要在写入前插入确认等步骤时覆盖默认写入。 */
  onToggle?: (value: boolean) => void;
}) {
  const disabled = isEnhancementItemMasterGated(item) && !masterEnabled;
  const detail = t(masterEnabled && item.descriptionWhenEnhancementsOn ? item.descriptionWhenEnhancementsOn : item.description);
  if (item.control === "select") {
    const key = item.key as keyof BackendSettings;
    return (
      <div className={`feature-toggle ${disabled ? "disabled" : ""}`}>
        <span>
          <strong>{t(item.title)}</strong>
          <small title={detail}>{detail}</small>
        </span>
        <AppSelect<string>
          ariaLabel={t(item.title)}
          value={String(form[key] ?? "")}
          disabled={disabled}
          onChange={(value) => onFormChange({ ...form, [key]: value })}
          options={(item.options ?? []).map((option) => ({ value: option.value, label: t(option.label) }))}
        />
      </div>
    );
  }
  const key = item.key as BooleanSettingKey;
  return (
    <FeatureToggle
      title={t(item.title)}
      detail={detail}
      checked={form[key]}
      disabled={disabled}
      onChange={onToggle ?? ((value) => onFormChange({ ...form, [key]: value }))}
    />
  );
}

export function UserScriptsScreen({ host, onHostChange, settings, market, onOpenRescue, onOpenPluginMarket, onOpenClaude, actions, managerPages = [], managerPageConflicts = {} }: {
  /** 万物皆拓展按 Agent 拆开后宿主跟着页面走（Codex / Claude Desktop 各一页）；传了 onHostChange 才在页内显示切换。 */
  host: ExtensionHost; onHostChange?: (host: ExtensionHost) => void; settings: SettingsResult | null; market: ScriptMarketResult | null; onOpenRescue: () => void; onOpenPluginMarket?: () => void; onOpenClaude: () => void; actions: Actions;
  /** 当前可用的拓展管理器页面与顶替冲突：App 算好的那一份（侧栏入口、⌘K、顶替都用它），行菜单「打开面板」和冲突提示与之一致。 */
  managerPages?: ManagerExtensionPage[];
  managerPageConflicts?: Record<string, ManagerPageConflict[]>;
}) {
  const codexHost = host === "codex";
  const [reloading, setReloading] = useState(false);
  const reload = async () => {
    if (reloading) return;
    setReloading(true);
    try {
      await actions.reloadUserScripts();
    } finally {
      setReloading(false);
    }
  };
  const inventory = settings?.user_scripts;
  const scripts = extensionsForHost(inventory?.scripts ?? [], host);
  const marketScripts = market?.market.scripts ?? [];
  const marketPackages = market?.market.packages ?? [];
  // 参照 Cursor 的 Customize：一个搜索框管所有筛选（市场 / 本地 / 我发布的 / dsh 插件），
  // 精选与社区合在「市场」同一个已安装 / 可安装双列网格里；本地按「已启用」「未启用」分节。
  const [search, setSearch] = useState("");
  const [marketFilter, setMarketFilter] = useState<MarketQuickFilter>("all");
  const [communityBundle, setCommunityBundle] = useState<CommunityMergedBundle | null>(null);
  const [communityRefreshNonce, setCommunityRefreshNonce] = useState(0);
  const [codexPane, setPane] = useState<"market" | "local" | "mine" | "dsh">("market");
  // Claude 下「已安装」里两类一起列：装在页面扩展目录里的（页面扩展和拓展包，格式和扩展市场与 ClaudeMom 相同），
  // 和 Codex++ 拓展目录里适配 Claude 的拓展包（同一个包也给 Codex 用，开关各管各的）。
  const [claudePane, setClaudePane] = useState<"installed" | "market">("installed");
  // Claude 页面回报的各拓展加载结果，按脚本 key。
  const [claudeStatus, setClaudeStatus] = useState<Record<string, ClaudePageStatus>>({});
  const claudeEnhance = useClaudeEnhance();
  const pane = codexHost ? codexPane : claudePane === "installed" ? "local" : "page";
  // 直接打开本页（命令面板、深链）时市场可能还没读过，自动读一次，不再要用户点「刷新」。
  useEffect(() => {
    if (codexHost && !market) void actions.refreshScriptMarket();
  }, [codexHost]);
  const query = search.trim().toLocaleLowerCase();
  const filteredMarketScripts = useMemo(() => {
    if (!query) return marketScripts;
    return marketScripts.filter((script) => {
      const haystack = [
        script.name,
        script.author,
        script.description,
        script.version,
        script.homepage,
        ...script.tags,
      ]
        .filter(Boolean)
        .join(" ")
        .toLocaleLowerCase();
      return haystack.includes(query);
    });
  }, [query, marketScripts]);
  const curatedRepos = useMemo(
    () => marketPackages.map((item) => String(item.repo ?? "").toLowerCase()).filter(Boolean),
    [marketPackages],
  );
  const filteredMarketPackages = useMemo(() => {
    if (marketFilter === "all" || marketFilter === "curated") return marketPackages;
    if (marketFilter === "withPreview") return marketPackages.filter((pkg) => Boolean(pkg.preview || pkg.screenshots?.length));
    // 「仅改外观 / 只读本地」按社区安全体检分级筛选；精选包未附带权限明细，避免误判。
    return [];
  }, [marketFilter, marketPackages]);
  const visibleMarketScripts = useMemo(() => {
    if (marketFilter === "all" || marketFilter === "curated") return filteredMarketScripts;
    return [];
  }, [filteredMarketScripts, marketFilter]);
  // 本地拓展图标：优先包自带 icon，其次匹配市场包/脚本的 icon 或作者 GitHub 头像，找不到才退回默认拼图图标。
  const localIconFor = useMemo(() => {
    const repoAvatar = (repoOrUrl?: string | null) => {
      const m = /^(?:https?:\/\/github\.com\/)?([A-Za-z0-9-]+)\/[A-Za-z0-9._-]+/.exec(String(repoOrUrl ?? "").trim());
      return m ? `https://github.com/${m[1]}.png?size=64` : "";
    };
    const pkgIcons = new Map<string, string>();
    for (const pkg of marketPackages) {
      const icon = pkg.icon || repoAvatar(pkg.repo);
      if (pkg.id && icon) pkgIcons.set(pkg.id, icon);
    }
    const scriptIcons = new Map<string, string>();
    for (const item of marketScripts) {
      const hp = String(item.homepage ?? "");
      const icon = item.icon || (hp && !hp.includes("CodexPlusPlusScriptMarket") ? repoAvatar(hp) : "");
      if (item.id && icon) scriptIcons.set(item.id, icon);
    }
    return (script: (typeof scripts)[number]): string => {
      if (script.package?.icon) return script.package.icon;
      if (script.package?.id && pkgIcons.has(script.package.id)) return pkgIcons.get(script.package.id)!;
      if (script.market_id && scriptIcons.has(script.market_id)) return scriptIcons.get(script.market_id)!;
      const hp = String(script.homepage ?? "");
      if (hp && !hp.includes("CodexPlusPlusScriptMarket")) return repoAvatar(hp);
      return "";
    };
  }, [marketPackages, marketScripts]);
  // 本地拓展预览封面：优先匹配精选包或社区列表的 preview，让装完切到「本地」页签也能看到实拍效果图。
  const localPreviewFor = useMemo(() => {
    const pkgPreviews = new Map<string, string>();
    for (const pkg of marketPackages) {
      const img = pkg.preview || pkg.screenshots?.[0] || "";
      if (pkg.id && img) pkgPreviews.set(pkg.id, img);
    }
    const communityPreviews = communityBundle?.previewById ?? {};
    return (script: (typeof scripts)[number]): string => {
      const pkgId = script.package?.id;
      if (pkgId && pkgPreviews.has(pkgId)) return pkgPreviews.get(pkgId)!;
      if (pkgId && communityPreviews[pkgId]) return communityPreviews[pkgId];
      return "";
    };
  }, [communityBundle?.previewById, marketPackages]);
  // 用户没手动选排序时跟随数据：清单里每个脚本都标了更新时间就默认「最近更新」，否则保持清单原顺序。
  const [marketSortChoice, setMarketSortChoice] = useState<ScriptMarketSort | "stars" | null>(null);
  const marketSort = marketSortChoice ?? defaultMarketSort(marketScripts);
  const curatedSort: ScriptMarketSort = marketSort === "stars" ? "default" : marketSort;
  const communitySort: CommunitySort = marketSort === "updated" ? "updated" : marketSort === "name" ? "name" : "stars";
  const sortedMarketScripts = useMemo(
    () => sortMarketScripts(visibleMarketScripts, curatedSort),
    [visibleMarketScripts, curatedSort],
  );
  const hasMarketUpdateTimes = marketScripts.some((script) => parseMarketTime(script.updatedAt) !== null);
  // market_id -> 本地脚本 key。只用 user 来源的脚本：内置脚本走的是 builtin: 前缀，
  // 后端 delete_user_script 只接受 user:，映射过去会直接报错。
  const installedKeyByMarketId = useMemo(() => {
    const map = new Map<string, string>();
    for (const script of scripts) {
      if (script.source !== "user" || !script.market_id) continue;
      map.set(script.market_id, script.key);
    }
    return map;
  }, [scripts]);
  const localEnabled = codexHost ? inventory?.enabled !== false : inventory?.claude_enabled === true;
  const skipNextStart = Boolean(inventory?.skip_next_start);
  const localScripts = (query
    ? scripts.filter((script) => [script.name, script.key, script.package?.id, script.package?.description].filter(Boolean).join(" ").toLocaleLowerCase().includes(query))
    : scripts);
  const enabledScripts = localScripts.filter((script) => extensionEnabledForHost(script, host));
  const idleScripts = localScripts.filter((script) => !extensionEnabledForHost(script, host));
  // 抢先顶替的拓展按本地列表里显示的名字说，找不到（不该发生）时退回它的页面标题。
  const overrideConflictsFor = (key: string) => (codexHost ? managerPageConflicts[key] ?? [] : []).map((conflict) => {
    const winner = (inventory?.scripts ?? []).find((item) => item.key === conflict.by.key);
    return { by: winner ? localizedPackageText(winner.package?.locales, "title", winner.name) : conflict.by.title, routes: conflict.routes };
  });
  const scriptRow = (script: (typeof scripts)[number]) => (
    <ScriptRow
      key={`${host}:${script.key}`}
      host={host}
      iconUrl={localIconFor(script)}
      previewUrl={localPreviewFor(script)}
      script={script}
      globalEnabled={localEnabled}
      pageStatus={codexHost ? null : claudeStatus[script.key] ?? null}
      actions={actions}
      managerPageAvailable={codexHost && managerPages.some((page) => page.key === script.key)}
      overrideConflicts={overrideConflictsFor(script.key)}
    />
  );
  const [installingMarketIds, setInstallingMarketIds] = useState<Record<string, boolean>>({});
  const installMarketScript = async (id: string) => {
    if (installingMarketIds[id]) return;
    setInstallingMarketIds((old) => ({ ...old, [id]: true }));
    try {
      await actions.installMarketScript(id);
    } finally {
      setInstallingMarketIds((old) => {
        if (!old[id]) return old;
        const next = { ...old };
        delete next[id];
        return next;
      });
    }
  };
  const marketRow = (script: ScriptMarketItem) => (
    <MarketScriptCard
      actions={actions}
      installedKey={installedKeyByMarketId.get(script.id)}
      installing={Boolean(installingMarketIds[script.id])}
      key={script.id}
      onInstall={() => void installMarketScript(script.id)}
      script={script}
    />
  );
  const switchLabel = codexHost ? t("启用本地拓展") : t("启用 Claude 拓展");
  const panes = [
    { id: "market" as const, label: t("市场"), count: marketScripts.length + marketPackages.length + (communityBundle?.totalCount ?? 0) },
    { id: "local" as const, label: t("本地"), count: scripts.length },
    { id: "mine" as const, label: t("我发布的") },
    // dsh 插件不是又一个拓展来源，而是把 dsh 插件导入成 Codex 的 MCP / Skill。
    { id: "dsh" as const, label: t("导入 dsh 插件") },
  ];
  const sortControl = pane === "market" ? (
    <AppSelect
      ariaLabel={t("拓展市场排序")}
      className="script-market-sort"
      onChange={(value) => setMarketSortChoice(value)}
      options={[
        { value: "default", label: t("默认顺序") },
        {
          value: "updated",
          label: t("最近更新"),
          title: hasMarketUpdateTimes ? undefined : t("市场清单暂未提供更新时间"),
        },
        { value: "stars", label: t("星数") },
        { value: "name", label: t("名称") },
      ]}
      size="sm"
      title={t("拓展市场排序")}
      value={marketSort}
    />
  ) : null;
  const refreshAllMarket = async () => {
    setCommunityRefreshNonce((count) => count + 1);
    await actions.refreshScriptMarket(false, false, true);
    await actions.refreshCurrent();
  };
  return (
    <div className="tp-page cx-page user-scripts-page">
      <TopbarActions>
        {codexHost ? <ExtensionCreatorCard /> : null}
        {codexHost ? <button className="cx-secondary" disabled={reloading} onClick={() => void reload()} title={t("应用本地拓展及开关；旧版脚本可能需要刷新 Codex 页面")} type="button">
          <RefreshCw className={reloading ? "animate-spin" : ""} />
          {t("热重载拓展")}
        </button> : <button className="cx-secondary" onClick={onOpenClaude} type="button">
          <AppWindow />
          {t("Desktop 增强")}
        </button>}
        {/* 不常用的整体开关收进三点菜单；关着时页面顶部会有一条提示带「启用」。 */}
        <Menu label={t("更多操作")}>
          <MenuItem onClick={() => void refreshAllMarket()}>{t("刷新列表")}</MenuItem>
          <MenuItem checked={localEnabled} disabled={!inventory} onClick={() => void actions.setUserScriptsEnabled(!localEnabled, host)}>{switchLabel}</MenuItem>
          {codexHost ? <MenuItem checked={skipNextStart} disabled={!inventory} onClick={() => void actions.setUserScriptsSkipNextStart(!skipNextStart)}>{t("下次启动跳过拓展")}</MenuItem> : null}
          {/* 这两个整体开关在「启动急救」页里也有一份（Codex 打不开时从那里一起处理）。 */}
          {codexHost ? <MenuItem onClick={onOpenRescue}>{t("打开启动急救")}</MenuItem> : null}
        </Menu>
      </TopbarActions>
      {codexHost ? (
        /* 对齐「Codex 插件」页顶部：左边胶囊，右边搜索 + 排序 + 刷新；下面一行极简说明。 */
        <div className="ext-market-head">
          <CxFilters
            items={panes}
            label={t("拓展")}
            onChange={setPane}
            trailing={(
              <CxToolbar onQuery={setSearch} placeholder={t("搜索拓展")} query={search}>
                {sortControl}
                <button
                  aria-label={t("刷新列表")}
                  className="cx-icon-button"
                  onClick={() => void refreshAllMarket()}
                  title={t("刷新列表")}
                  type="button"
                >
                  <RefreshCw aria-hidden="true" />
                </button>
              </CxToolbar>
            )}
            value={codexPane}
          />
          <ExtensionsHero host={host} onHostChange={onHostChange} onOpenPluginMarket={onOpenPluginMarket} />
        </div>
      ) : (
        // 对齐 Codex 拓展页与「Codex 插件」页顶部：一排胶囊 + 右侧圆角搜索框与工具图标，下方一行极简说明。
        <ClaudePageExtensions
          delivery={claudeEnhance?.delivery ?? null}
          onClearSearch={() => setSearch("")}
          onPageStatus={setClaudeStatus}
          onSearchChange={setSearch}
          packageCount={scripts.length}
          visiblePackageCount={localScripts.length}
          notify={(title, message, status) => void actions.showMessage(title, message, status === "ok" ? "ok" : "failed")}
          onOpenUrl={(url) => void actions.openExternalUrl(url)}
          onPaneChange={setClaudePane}
          pane={claudePane}
          search={search}
        >
          <ExtensionsHero host={host} onHostChange={onHostChange} />
        </ClaudePageExtensions>
      )}
      {/* 顶部最多一条状态提示：整体关闭优先，其次是「下次启动跳过」。 */}
      {pane === "page" || (!codexHost && !scripts.length) ? null : inventory && !localEnabled ? (
        <CxBanner
          detail={codexHost ? t("拓展开着，但「启用本地拓展」整体开关关着，暂不注入") : t("打开后，Codex++ 拓展目录里适配 Claude 的拓展包才会进 Claude")}
          icon={<PowerOff />}
          title={codexHost ? t("本地拓展已整体关闭") : t("Claude 拓展已关闭")}
          tone="warn"
        >
          <button className="cx-secondary" onClick={() => void actions.setUserScriptsEnabled(true, host)} type="button">{t("启用")}</button>
        </CxBanner>
      ) : codexHost && skipNextStart ? (
        <CxBanner detail={t("拓展导致黑屏或卡死时，下一次启动先跳过拓展；各拓展的启停设置不会改变")} icon={<PowerOff />} title={t("下次启动会跳过拓展")} tone="warn">
          <button className="cx-secondary" onClick={() => void actions.setUserScriptsSkipNextStart(false)} type="button">{t("取消跳过")}</button>
        </CxBanner>
      ) : null}
      {pane === "page" ? null : pane === "market" ? (
        <div className="ext-market-shelves">
          <CuratedPackagesSection
            blockedInstalled={market?.market.blockedInstalled ?? []}
            communityEmptyText={communityBundle?.emptyText}
            emptyText={market?.status === "failed" ? market.message : marketFilter !== "all" ? t("当前筛选下没有匹配的拓展。") : t("正在读取拓展市场…")}
            extraAvailable={communityBundle?.availableRows ?? []}
            extraInstalled={communityBundle?.installedRows ?? []}
            footerSlot={communityBundle?.hiddenRow}
            hasScripts={visibleMarketScripts.length > 0}
            installedScripts={sortedMarketScripts.filter((script) => script.installed).map(marketRow)}
            noticesSlot={communityBundle?.notices}
            onInstalled={async () => { await actions.reloadUserScripts(); await actions.refreshScriptMarket(false, true); }}
            onOpenUrl={(url) => void actions.openExternalUrl(url)}
            packages={filteredMarketPackages}
            search={search}
            sort={curatedSort}
            topSlot={communityBundle?.bar}
          >
            {sortedMarketScripts.filter((script) => !script.installed).map(marketRow)}
          </CuratedPackagesSection>
          <CommunityExtensionsPanel
            embedded
            excludeRepos={curatedRepos}
            merged
            onCurated={actions.refreshScriptMarket}
            onInstalled={actions.reloadUserScripts}
            onMergedChange={setCommunityBundle}
            onOpenUrl={(url) => void actions.openExternalUrl(url)}
            onQuickFilterChange={setMarketFilter}
            quickFilter={marketFilter}
            refreshNonce={communityRefreshNonce}
            search={search}
            sort={communitySort}
          />
        </div>
      ) : pane === "mine" ? (
        <MyPublishedPanel onOpenUrl={(url) => void actions.openExternalUrl(url)} search={search} />
      ) : pane === "dsh" ? (
        <DshPluginsPanel search={search} />
      ) : (
        <div className="ext-market-shelves">
          {enabledScripts.length ? (
            <CxSection className="ext-market-shelf" count={enabledScripts.length} title={codexHost ? t("已启用") : t("Codex++ 拓展包")}>
              <div className="ext-market-grid">{enabledScripts.map(scriptRow)}</div>
            </CxSection>
          ) : null}
          {idleScripts.length ? (
            <CxSection className="ext-market-shelf" count={idleScripts.length} title={codexHost ? t("未启用") : t("Codex++ 拓展包 · 未启用")}>
              <div className="ext-market-grid">{idleScripts.map(scriptRow)}</div>
            </CxSection>
          ) : null}
          {/* Claude 下空列表由页面扩展那部分说（两类都没有时它给出「浏览扩展市场」）。 */}
          {codexHost && !localScripts.length ? (
            <div className="ext-market-empty" role="status">
              <span>{query ? t("没有匹配的拓展。") : t("还没有本地拓展。")}</span>{" "}
              {query ? <button className="cx-link" onClick={() => setSearch("")} type="button">{t("清除搜索")}</button>
                : <button className="cx-link" onClick={() => setPane("market")} type="button">{t("浏览市场")}</button>}
            </div>
          ) : null}
          {codexHost && inventory?.builtins?.length ? <BuiltinExtensionsSummary builtins={inventory.builtins} /> : null}
        </div>
      )}
    </div>
  );
}

/// 市场脚本更新时间的相对描述：刚刚 / N 小时前 / N 天前 / N 个月前 / N 年前。
function formatRelativeAge(time: number, now = Date.now()): string {
  const age = relativeAge(time, now);
  switch (age.unit) {
    case "justNow":
      return t("刚刚");
    case "hours":
      return tf("{0} 小时前", [age.value]);
    case "days":
      return tf("{0} 天前", [age.value]);
    case "months":
      return tf("{0} 个月前", [age.value]);
    case "years":
      return tf("{0} 年前", [age.value]);
  }
}

function MarketScriptCard({
  script,
  actions,
  installedKey,
  installing = false,
  onInstall,
}: {
  script: ScriptMarketItem;
  actions: Actions;
  /// 已安装市场脚本在本地清单里的 key（`user:market-*.js`）。后端按 id 生成文件名，
  /// 前端不重算，直接取自 user_scripts 清单；为空表示未安装或不可删除。
  installedKey?: string;
  installing?: boolean;
  onInstall?: () => void;
}) {
  const [detailOpen, setDetailOpen] = useState(false);
  // 「未安装」是默认状态：满屏同一个徽标只是噪音，只给已安装 / 可更新打标。
  const status = script.updateAvailable ? t("可更新") : script.installed ? tf("已安装 {0}", [script.installedVersion]) : null;
  const isGitHubHomepage = script.homepage ? isGitHubRepositoryHomepage(script.homepage) : false;
  const updatedTime = parseMarketTime(script.updatedAt);
  // 头像：清单给的图标，否则主页仓库作者的 GitHub 头像；主页就是市场仓库时退回名字首字，免得全是同一个头像。
  const homepageRepo = isGitHubHomepage ? script.homepage.replace(/^https?:\/\/github\.com\//, "").split(/[/?#]/).slice(0, 2).join("/") : "";
  const icon = script.icon || (homepageRepo && !SCRIPT_MARKET_REPOSITORY_URL.includes(homepageRepo) ? githubAvatar(homepageRepo) : "");
  const updatedText = updatedTime !== null ? tf("{0}更新", [formatRelativeAge(updatedTime)]) : "";
  const meta = [script.author || t("未知作者"), `v${script.version}`, updatedText].filter(Boolean).join(" · ");
  // 已安装且是最新版时不再给按钮（重新安装收进菜单），未安装 / 可更新时右侧一个按钮。
  const showInstall = !script.installed || script.updateAvailable;
  const triggerInstall = onInstall ?? (() => void actions.installMarketScript(script.id));
  const detailInfo: ExtensionDetailInfo | null = detailOpen ? {
    name: script.name,
    subtitle: [script.author || t("未知作者"), t("精选")].filter(Boolean).join(" · "),
    icon,
    badges: <CxBadge>{t("精选")}</CxBadge>,
    description: script.description,
    metadata: [
      { label: t("版本"), value: `v${script.version}` },
      { label: t("更新时间"), value: updatedText || script.updatedAt || "" },
      { label: t("主页"), value: script.homepage ? <button className="ext-detail-repo-link" onClick={() => void actions.openExternalUrl(script.homepage)} type="button">{homepageRepo || script.homepage}<ExternalLink size={12} /></button> : "" },
      { label: t("已安装"), value: script.installed ? script.installedVersion || t("已安装") : "" },
    ],
    tags: script.tags,
    actions: (
      <>
        {script.homepage ? (
          <button className="cx-secondary" onClick={() => void actions.openExternalUrl(script.homepage)} type="button">
            <ExternalLink aria-hidden="true" />{isGitHubHomepage ? "GitHub" : t("主页")}
          </button>
        ) : null}
        {installedKey ? (
          <button className="cx-secondary plugin-market-uninstall" disabled={installing} onClick={() => { setDetailOpen(false); void actions.deleteUserScript(installedKey); }} type="button">
            <Trash2 aria-hidden="true" />{t("卸载")}
          </button>
        ) : null}
        {showInstall ? (
          <button className="cx-primary" disabled={installing} onClick={() => { setDetailOpen(false); triggerInstall(); }} type="button">
            <Download aria-hidden="true" />{script.updateAvailable ? t("更新") : t("安装")}
          </button>
        ) : null}
      </>
    ),
  } : null;
  return (
    <>
    <ExtensionCard
      coverBadge={<CxBadge>{t("脚本")}</CxBadge>}
      description={script.description}
      footMeta={[script.author, script.version ? `v${script.version}` : ""].filter(Boolean).join(" · ") || script.id}
      icon={icon}
      link={script.homepage ? { url: script.homepage, text: isGitHubHomepage ? tf("在 GitHub 上支持作者：{0}", [script.name]) : t("主页") } : null}
      subtitle={script.homepage ? script.homepage.replace(/^https?:\/\/(www\.)?github\.com\//i, "").replace(/^https?:\/\/(www\.)?/i, "").replace(/\/$/, "") : (script.author || script.id)}
      menu={
        <>
          {script.installed && !script.updateAvailable ? (
            <MenuItem disabled={installing} onClick={triggerInstall}>
              <span className="ext-row-menu-item">{installing ? <Loader2 className="animate-spin" size={14} /> : <Download size={14} />}{installing ? t("安装中…") : t("重新安装")}</span>
            </MenuItem>
          ) : null}
          {installedKey ? (
            <MenuItem danger disabled={installing} onClick={() => void actions.deleteUserScript(installedKey)}>
              <span className="ext-row-menu-item"><Trash2 size={14} />{t("卸载")}</span>
            </MenuItem>
          ) : null}
        </>
      }
      meta={meta}
      name={script.name}
      onOpenDetail={() => setDetailOpen(true)}
      onOpenUrl={(url) => void actions.openExternalUrl(url)}
      primary={
        showInstall ? (
          <button
            aria-label={script.updateAvailable ? tf("更新 {0}", [script.name]) : tf("安装 {0}", [script.name])}
            className="cx-icon-button ext-market-row-action ext-install-pill"
            data-variant={script.updateAvailable ? "update" : undefined}
            disabled={installing}
            onClick={triggerInstall}
            title={installing ? (script.updateAvailable ? t("更新中…") : t("安装中…")) : script.updateAvailable ? t("更新") : t("安装")}
            type="button"
          >
            {installing ? <Loader2 className="animate-spin" /> : script.updateAvailable ? <Download /> : <Plus />}
            <span>{installing ? (script.updateAvailable ? t("更新中") : t("安装中")) : script.updateAvailable ? t("更新") : t("安装")}</span>
          </button>
        ) : (
          <span aria-label={t("已安装")} className="ext-market-row-action ext-market-row-installed ext-install-pill" title={status ?? t("已安装")}>
            <Check aria-hidden="true" />
            <span>{t("已安装")}</span>
          </span>
        )
      }
      status={script.updateAvailable ? { text: t("可更新"), highlight: true } : null}
      tags={script.tags}
    />
    <ExtensionDetailDialog detail={detailInfo} onClose={() => setDetailOpen(false)} />
    </>
  );
}

// 增强页的一组开关：卡片外的小标题（分组说明收进悬停）+ 一张卡，卡里一行一项。
function FeatureGroup({ title, detail, children, id, hidden = false }: { title: string; detail: string; children: ReactNode; id?: string; hidden?: boolean }) {
  const { CxCard, CxSection } = AgentCx;
  if (hidden) return null;
  return (
    <CxSection className="cx-feature-group" id={id} title={<span title={detail || undefined}>{title}</span>}>
      <CxCard className="cx-feature-card">{children}</CxCard>
    </CxSection>
  );
}

function FeatureToggle({
  title,
  detail,
  checked,
  disabled = false,
  onChange,
}: {
  title: string;
  detail: string;
  checked: boolean;
  disabled?: boolean;
  onChange: (value: boolean) => void;
}) {
  const { CxBadge } = AgentCx;
  // 「（实验）」从标题里拿出来做成小标签；说明里写了要重启 Codex 的，标题旁加「需重启」。
  const experimental = EXPERIMENTAL_TITLE.test(title);
  const needsRestart = RESTART_HINT.test(detail);
  return (
    <label className={`feature-toggle ${disabled ? "disabled" : ""}`}>
      <input
        checked={checked}
        disabled={disabled}
        onChange={(event) => onChange(event.currentTarget.checked)}
        type="checkbox"
      />
      <span>
        <strong>
          {experimental ? title.replace(EXPERIMENTAL_TITLE, "") : title}
          {experimental ? <CxBadge tone="warn">{t("实验")}</CxBadge> : null}
          {needsRestart ? <CxBadge>{t("需重启")}</CxBadge> : null}
        </strong>
        <small title={detail}>{detail}</small>
      </span>
      <ToggleVisual />
    </label>
  );
}

const EXPERIMENTAL_TITLE = /\s*(?:（实验性?）|\(experimental\))$/i;
const RESTART_HINT = /重启 ?Codex|重新启动 ?Codex|下次启动 ?Codex|restart(?:ing)? Codex|relaunch/i;

/// 本地脚本合并状态的文案与悬停说明。`claude` 是这个包在 Claude 里有哪两部分（见 claudeParts）。
function localScriptStateLabel(state: LocalScriptState, host: ExtensionHost = "codex", claude = { page: false, mods: true }): { label: string; hint: string } {
  if (host === "claude") {
    if (state === "off") return { label: t("已关闭"), hint: t("该拓展已在 Claude 中关闭") };
    if (state === "globalOff") return { label: t("整体已关闭"), hint: t("Claude 拓展整体开关已关闭") };
    if (state === "loaded") return { label: t("已加载"), hint: t("已在 Claude 页面里运行") };
    if (state === "failed") return { label: t("加载失败"), hint: t("拓展在 Claude 页面里运行出错") };
    // 页面里的脚本刷新页面就生效；Code 会话里的按钮、工具、事件走 Claude Code Mods，要重启 Claude。
    if (!claude.page) return { label: t("重启后应用"), hint: t("Code 会话里的按钮、工具和事件重新启动 Claude 后加载") };
    return {
      label: t("刷新后生效"),
      hint: claude.mods
        ? t("页面里的脚本刷新 Claude 页面后生效；Code 会话里的按钮、工具和事件重新启动 Claude 后加载")
        : t("刷新 Claude 页面（⌘R / Ctrl+R）后生效"),
    };
  }
  switch (state) {
    case "off":
      return { label: t("已关闭"), hint: t("该拓展已关闭，不会注入 Codex") };
    case "globalOff":
      return { label: t("整体已关闭"), hint: t("拓展开着，但「启用本地拓展」整体开关关着，暂不注入") };
    case "loaded":
      return { label: t("已加载"), hint: t("已在 Codex 里运行") };
    case "loading":
      return { label: t("加载中"), hint: t("正在 Codex 里加载") };
    case "failed":
      return { label: t("加载失败"), hint: t("拓展在 Codex 里运行出错") };
    case "unknown":
      return { label: t("状态待确认"), hint: t("请检查实际效果") };
    case "notLoaded":
      return { label: t("未加载"), hint: t("Codex 未运行或尚未热重载拓展") };
  }
}

type ExtensionCreatorStatus = {
  status: "connected" | "not_connected" | "disconnected" | "conflict";
  message: string;
  configPath?: string;
  extensionsDirectory?: string;
};

/// 「对话造拓展」：把拓展创作 MCP 接入 Codex 后，用户在 Codex 对话里描述需求，agent 直接写出拓展并热重载。
/// 拓展页顶部的理念：Codex++ 的增强能力都以拓展的形式开放，下面列出拓展能改到的地方（放在悬停里）。
const extensionCapabilities = [
  "界面与页面", "斜杠命令", "消息与面板", "模型工具", "Codex 钩子", "网关中间件", "常驻后台", "会话历史", "拓展间服务", "多语言",
] as const;

function ExtensionsHero({ host, onHostChange, onOpenPluginMarket }: { host: ExtensionHost; onHostChange?: (host: ExtensionHost) => void; onOpenPluginMarket?: () => void }) {
  // 页面标题就是「万物皆拓展」：这里只留一句理念（能改到的地方放在悬停里）；传了 onHostChange 时右侧放宿主切换。
  const hosts = ["codex", "claude"] as const;
  return (
    <section className="ext-hero" aria-label={t("万物皆拓展")}>
      <p className="ext-hero-lead" title={host === "codex" ? `${t("Codex++ 构建于万物皆拓展的架构之上：界面、命令、模型能用的工具、agent 循环的钩子、发往模型的请求与回复，都能由拓展接管。在 Codex 对话里说一句，就能造一个属于自己的拓展。")}\n${extensionCapabilities.map((label) => t(label)).join(" · ")}` : undefined}>
        {host === "codex"
          ? t("界面、命令、工具、钩子、模型请求都能由拓展接管；在 Codex 对话里说一句就能造一个。")
          : t("往 Claude 页面里加 js / css 的页面扩展，格式和扩展市场与 ClaudeMom 相同；也能给 Claude Code 装适配它的 Codex++ 拓展。")}
        {/* 和 Codex 官方插件分开：一句话里带个链接，不再单独占一行。 */}
        {onOpenPluginMarket ? (
          <>
            {" "}
            <button className="cx-link" onClick={onOpenPluginMarket} title={t("这里是 Codex++ 拓展；Codex 官方目录里的插件在「Codex 插件」页。")} type="button">{t("官方插件在「Codex 插件」")}</button>
          </>
        ) : null}
      </p>
      {onHostChange ? (
        <div className="tp-tabs cx-pills ext-host-switch" role="group" aria-label={t("拓展宿主")}>
          {hosts.map((target) => (
            <button key={target} type="button" aria-pressed={host === target} data-active={host === target} onClick={() => onHostChange(target)}>
              <AgentGlyph agent={target} />
              {target === "codex" ? "Codex" : "Claude"}
            </button>
          ))}
        </div>
      ) : null}
    </section>
  );
}

/// 工具条右侧的主按钮「对话造拓展」：一键把拓展创作 MCP 接入 Codex；接入后按钮变成「已接入」，再点一次取消接入。
/// 说明放在悬停里，不再单独占一张卡。
function ExtensionCreatorCard() {
  const [state, setState] = useState<ExtensionCreatorStatus | null>(null);
  const [busy, setBusy] = useState<"connect" | "disconnect" | null>(null);
  const [error, setError] = useState("");
  const request = async (action: "status" | "connect" | "disconnect") => {
    setBusy(action === "status" ? null : action);
    setError("");
    try {
      setState(await invoke<ExtensionCreatorStatus>("extension_creator_request", { action }));
    } catch (failure) {
      setError(String(failure));
    } finally {
      setBusy(null);
    }
  };
  useEffect(() => {
    void request("status");
  }, []);
  const connected = state?.status === "connected";
  const hint = error || (connected
    ? t("新开一个 Codex 对话，说「帮我做个拓展：…」即可；不造拓展时可取消接入，省下工具说明占用的上下文")
    : state?.status === "disconnected" ? t("已取消接入，新开的 Codex 对话不再加载拓展创作工具；要造拓展时再接入")
    : state?.status === "conflict" ? state.message : t("在 Codex 对话里描述需求，agent 直接写出拓展并热重载"));
  return (
    <button
      aria-pressed={connected}
      className={connected ? "cx-secondary ext-creator" : "cx-primary ext-creator"}
      data-error={error ? "true" : undefined}
      data-status={state?.status ?? "loading"}
      disabled={busy !== null || !state || (!connected && state.status === "conflict")}
      onClick={() => void request(connected ? "disconnect" : "connect")}
      title={`${hint}${connected ? `\n${t("再点一次取消接入")}` : ""}${state?.extensionsDirectory ? `\n${state.extensionsDirectory}` : ""}`}
      type="button"
    >
      {connected ? <Check /> : <Sparkles />}
      {busy === "connect" ? t("接入中…") : busy === "disconnect" ? t("取消中…") : connected ? t("对话造拓展已接入") : t("对话造拓展")}
    </button>
  );
}

/// 拓展包 locale/<语言>.json 里的本地化名称与描述：先找当前界面语言，再找 en，最后用清单原值。
function localizedPackageText(
  locales: Record<string, { title?: string | null; description?: string | null }> | undefined,
  field: "title" | "description",
  fallback: string,
): string {
  if (!locales) return fallback;
  for (const lang of [getLanguage(), "en"]) {
    const hit = Object.keys(locales).find((key) => key.toLowerCase() === lang || key.toLowerCase().startsWith(`${lang}-`));
    const value = hit ? locales[hit]?.[field] : null;
    if (typeof value === "string" && value.trim()) return value;
  }
  return fallback;
}

/// 本地拓展列表底部的内置拓展摘要：Codex++ 自带的功能都是内置拓展，开关与参数统一在 Codex 里的 Codex++ 设置页管理，
/// 这里只给个数和被顶替的项（只读，不可点），免得两处各有一套开关。
function BuiltinExtensionsSummary({ builtins }: { builtins: BuiltinExtension[] }) {
  const enabled = builtins.filter((builtin) => builtin.enabled && !builtin.replacedBy).length;
  const replaced = builtins.filter((builtin) => builtin.replacedBy);
  return (
    <CxSection title={t("内置")}>
      <CxCard>
        <CxRow
          badges={<CxBadge tone={enabled ? "ok" : "neutral"}>{tf("已启用 {0} / 共 {1} 项", [String(enabled), String(builtins.length)])}</CxBadge>}
          detail={replaced.length
            ? tf("已被顶替：{0}", [replaced.map((builtin) => `${t(builtin.name)} → ${String(builtin.replacedBy).replace(/^user:/, "")}`).join("、")])
            : t("Codex++ 自带的功能，开关与参数在 Codex 里的「Codex++」设置页管理")}
          icon={<Blocks />}
          title={t("内置拓展")}
          tooltip={tf("Codex++ 自带的功能都是内置拓展：已启用 {0} / 共 {1} 项。可以被声明 replaces 的拓展顶替。", [String(enabled), String(builtins.length)])}
        />
      </CxCard>
    </CxSection>
  );
}

/// 清单 manager.replaces 里的路由 id 换成界面上的页面名（不认得的照原样）；
/// 本地服务的几个页签带上「本地服务」，免得「设置」「路由」看不出是哪一页。
function managerRouteLabel(id: string): string {
  if (!isKnownRoute(id)) return id;
  return localServiceRoutes.includes(id) ? `${t("本地服务")} · ${routeTitle(id)}` : routeTitle(id);
}

/// 本地脚本一行：名称 / 来源 / 开关 + 状态 / 操作。
/// 以前「启用 / 关闭」和 loaded / disabled 各占一列、还另有启用按钮，三处说同一件事（#2781）；
/// 现在开关直接放进状态列，状态只补充开关之外的信息（是否真正加载、失败原因）。
function ScriptRow({ host, iconUrl = "", previewUrl = "", script, globalEnabled, pageStatus, actions, managerPageAvailable = false, overrideConflicts = [] }: {
  host: ExtensionHost; iconUrl?: string; previewUrl?: string; script: NonNullable<UserScriptInventory["scripts"]>[number]; globalEnabled: boolean; pageStatus?: ClaudePageStatus | null; actions: Actions;
  /** 这个拓展的管理器页面当前可用（启用中、清单无误、总开关开着；和侧栏入口同一个判断）。 */
  managerPageAvailable?: boolean;
  /** 声明了顶替、但被先声明的拓展抢先的管理器页面：`by` 是抢先那个拓展的名字。 */
  overrideConflicts?: Array<{ by: string; routes: string[] }>;
}) {
  const codexHost = host === "codex";
  const claude = claudeParts(script);
  const enabled = extensionEnabledForHost(script, host);
  const isPackage = script.kind === "package";
  const version = script.package?.version || script.version || "";
  const sourceKind = script.market_id
    ? t("市场")
    : isPackage
      ? t("拓展包")
      : script.source === "builtin" ? t("内置") : t("用户");
  const source = script.market_id
    ? tf("市场 · {0}", [script.version || t("未知版本")])
    : isPackage
      ? tf("拓展包 · {0}", [script.package?.version || t("未知版本")])
      : script.source === "builtin" ? t("内置") : t("用户");
  // 拓展包是文件夹：后端整个移进废纸篓（可找回，#2919），单文件脚本直接删除。
  const canDelete = codexHost && script.source === "user";
  const state = extensionStateForHost(script, host, globalEnabled, pageStatus);
  const { label, hint } = localScriptStateLabel(state, host, claude);
  const failure = codexHost ? script.error : pageStatus?.error;
  const stateHint = state === "failed" && failure ? `${hint}\n${failure}` : hint;
  // 配置是一份，Codex 和 Claude 共用：Claude 页签里也能改。
  const configSchema = script.package?.configSchema ?? [];
  // 拓展自己的设置页（settings.page）优先，没有时用按清单 config 生成的通用表单。
  const settingsPage = codexHost && !!script.package?.settingsPage;
  const hasSettings = settingsPage || configSchema.length > 0;
  const [configOpen, setConfigOpen] = useState(false);
  // 拓展自己的管理器面板（manager.page）：和侧栏入口、顶替同一个条件才能打开（启用中、清单无误）。
  // 拓展在 Codex 页面里运行出错（script.error）不影响它的面板，两处不会一个有一个没有。
  const managerPage = codexHost && enabled && managerPageAvailable ? script.package?.managerPage ?? null : null;
  const [panelOpen, setPanelOpen] = useState(false);
  // 用户自己的拓展包可以一键发布到 GitHub（单文件脚本、内置拓展没有这个入口）。
  const canPublish = codexHost && isPackage && script.source === "user" && !!script.package?.id;
  const [publishOpen, setPublishOpen] = useState(false);
  const [remixOpen, setRemixOpen] = useState(false);
  const [iconFailed, setIconFailed] = useState(false);
  const [detailOpen, setDetailOpen] = useState(false);
  useEffect(() => { setIconFailed(false); }, [iconUrl]);
  const displayName = localizedPackageText(script.package?.locales, "title", script.name);
  const displayDescription = localizedPackageText(script.package?.locales, "description", script.package?.description ?? "");
  // 拓展声明的能力，排成一行小标签；警示类（资源超限、顶替管理器页面被别的拓展抢先）用警告色。
  const pkg = script.package;
  const joined = (parts: unknown[]) => parts.filter((part): part is string => typeof part === "string" && part !== "").join("、");
  // badge：警示类标签在标题旁显示的文字（没给时就是 text）。
  type CapabilityTag = { text: string; tone?: "warn"; title?: string; badge?: string };
  const capabilityCandidates: Array<CapabilityTag | null> = codexHost ? [
    pkg?.claudeDesktop ? { text: "Claude Code" } : null,
    pkg?.hookEvents?.length ? { text: tf("Codex 钩子：{0}", [pkg.hookEvents.join("、")]) } : null,
    pkg?.tools?.length ? { text: tf("模型工具：{0}", [pkg.tools.join("、")]) } : null,
    pkg?.backend ? { text: t("常驻后台") } : null,
    pkg?.services?.length ? { text: tf("提供服务：{0}", [pkg.services.join("、")]) } : null,
    pkg?.providers?.length ? { text: tf("模型供应商：{0}", [pkg.providers.map((provider) => provider.name || provider.id).join("、")]) } : null,
    pkg?.toolPipeline && (pkg.toolPipeline.preExecute || pkg.toolPipeline.execute || pkg.toolPipeline.postExecute)
      ? { text: tf("工具管道：{0}", [joined([pkg.toolPipeline.preExecute && t("改参数"), pkg.toolPipeline.execute && t("代为执行"), pkg.toolPipeline.postExecute && t("改结果")])]) }
      : null,
    pkg?.gatewayRequest || pkg?.gatewayResponse || pkg?.gatewayError
      ? { text: tf("网关中间件：{0}", [joined([!!pkg.gatewayRequest && t("请求"), !!pkg.gatewayResponse && t("响应流"), !!pkg.gatewayError && t("失败重试")])]) }
      : null,
    pkg?.codex?.skills?.length ? { text: tf("技能：{0}", [pkg.codex.skills.join("、")]) } : null,
    pkg?.codex?.agents?.length ? { text: tf("子 agent：{0}", [pkg.codex.agents.join("、")]) } : null,
    pkg?.codex?.mcpServers?.length ? { text: tf("MCP 服务器：{0}", [pkg.codex.mcpServers.join("、")]) } : null,
    pkg?.codex?.instructions ? { text: t("全局指令") } : null,
    pkg?.codex?.prompts?.length || pkg?.codex?.resources?.length
      ? { text: tf("提示词 / 资源：{0}", [[...(pkg.codex.prompts ?? []), ...(pkg.codex.resources ?? [])].join("、")]) }
      : null,
    pkg?.schedules?.length ? { text: tf("定时任务：{0}", [pkg.schedules.map((item) => item.at ? `${item.method} ${item.at}` : tf("{0} 每 {1} 分钟", [item.method, String(item.everyMinutes ?? "")])).join("、")]) } : null,
    pkg?.http ? { text: tf("HTTP 路由：/ext/{0}/", [pkg.id]) } : null,
    pkg?.launch?.before || pkg?.launch?.after || pkg?.launch?.args?.length
      ? { text: tf("启动前后：{0}", [joined([!!pkg.launch.before && t("启动前脚本"), !!pkg.launch.after && t("退出后脚本"), !!pkg.launch.args?.length && tf("启动参数 {0}", [pkg.launch.args.join(" ")])])]) }
      : null,
    pkg?.preload?.scripts ? { text: t("页面最早期脚本") } : null,
    pkg?.gatewayReplaces?.length ? { text: tf("关掉内置网关环节：{0}", [pkg.gatewayReplaces.join("、")]) } : null,
    pkg?.replaces?.length ? { text: tf("顶替内置拓展：{0}", [pkg.replaces.join("、")]) } : null,
    pkg?.managerPage?.replaces?.length ? { text: tf("顶替管理器页面：{0}", [pkg.managerPage.replaces.map(managerRouteLabel).join("、")]) } : null,
    pkg?.dsh ? { text: t("dsh 插件") } : null,
    pkg?.routes?.length ? { text: tf("数据路由：{0}", [pkg.routes.join("、")]) } : null,
    pkg?.skippedAssets?.length
      ? { text: tf("资源超出大小上限未加载：{0}", [pkg.skippedAssets.join("、")]), tone: "warn" as const, title: pkg.skippedAssets.join("\n"), badge: t("资源超限") }
      : null,
    // 非阻塞兼容性提示：脚本照常加载，只在这里说明可能影响页面稳定性的行为。
    script.compatWarning
      ? { text: t(script.compatWarning), tone: "warn" as const, title: t(script.compatWarning), badge: t("兼容性提示") }
      : null,
    // 两个拓展顶替同一页时先声明的生效：这里说清哪一页没顶替上、被谁抢先。
    ...overrideConflicts.map((conflict) => ({
      text: tf("顶替「{0}」未生效：已被「{1}」顶替", [conflict.routes.map(managerRouteLabel).join("、"), conflict.by]),
      tone: "warn" as const,
    })),
  ] : [
    claude.page ? { text: t("页面脚本") } : null,
    claude.mods ? { text: t("Code 会话的按钮与工具") } : null,
    pkg?.backend ? { text: t("常驻后台") } : null,
    // 页面用了 Claude 里还没有的接口：照常运行，只是那几处不出现。
    pageStatus?.unsupported?.length ? { text: tf("Claude 里还不可用：{0}", [pageStatus.unsupported.join("、")]) } : null,
  ];
  const capabilityTags = capabilityCandidates.filter((tag): tag is CapabilityTag => tag !== null);
  // 一行只放一句说明：有描述用描述，没有就列能力；完整的能力清单放进悬停。警示类能力单独打橙色标签。
  const plainTags = capabilityTags.filter((tag) => tag.tone !== "warn");
  const warnTags = capabilityTags.filter((tag) => tag.tone === "warn");
  const detailText = displayDescription || plainTags.map((tag) => tag.text).join(" · ");
  const detailHover = [displayDescription, ...plainTags.map((tag) => tag.text)].filter(Boolean).join("\n");
  // 状态点：已加载 = 绿，加载失败 = 红，整体关闭 / 未加载 = 橙，关着 = 灰。
  const stateTone = state === "loaded" ? "ok" : state === "failed" ? "danger" : state === "off" ? "off" : "warn";
  // 开关本身已经说明「开 / 关」，状态文字只在开关之外还有话说时显示（未加载、失败、整体关闭）。
  const quietState = state === "loaded" || state === "off";
  const expanded = Boolean((panelOpen && managerPage) || (configOpen && hasSettings));
  const resolvedIcon = iconUrl && !iconFailed ? iconUrl : "";
  const localDetail: ExtensionDetailInfo | null = detailOpen ? {
    name: displayName,
    subtitle: [source, label].filter(Boolean).join(" · "),
    icon: resolvedIcon || undefined,
    badges: (
      <>
        <CxBadge>{source}</CxBadge>
        {warnTags.map((tag) => <CxBadge key={tag.text} title={tag.title ?? tag.text} tone="warn">{tag.badge ?? tag.text}</CxBadge>)}
      </>
    ),
    description: displayDescription || detailText || t("暂无描述。"),
    images: previewUrl ? [previewUrl] : undefined,
    metadata: [
      { label: t("状态"), value: stateHint ? `${label} — ${stateHint}` : label },
      { label: t("标识"), value: script.package?.id || script.key },
      { label: t("版本"), value: script.package?.version || script.version || "" },
      { label: t("能力声明"), value: plainTags.length ? plainTags.map((tag) => tag.text).join("、") : "" },
      { label: t("主页"), value: script.homepage ? <button className="ext-detail-repo-link" onClick={() => void actions.openExternalUrl(script.homepage!)} type="button">{script.homepage}<ExternalLink size={12} /></button> : "" },
    ],
    actions: (
      <>
        {hasSettings ? (
          <button className="cx-secondary" onClick={() => { setDetailOpen(false); setConfigOpen((open) => !open); }} type="button">
            <Settings aria-hidden="true" />{configOpen ? t("收起设置") : t("设置")}
          </button>
        ) : null}
        {managerPage ? (
          <button className="cx-secondary" onClick={() => { setDetailOpen(false); setPanelOpen((open) => !open); }} type="button">
            <AppWindow aria-hidden="true" />{panelOpen ? t("收起面板") : t("打开面板")}
          </button>
        ) : null}
        {canPublish ? (
          <button className="cx-secondary" onClick={() => { setDetailOpen(false); setRemixOpen(true); }} type="button">
            <Wand2 aria-hidden="true" />{t("用 AI 改造（Remix）")}
          </button>
        ) : null}
        {canDelete ? (
          <button className="cx-secondary plugin-market-uninstall" onClick={() => { setDetailOpen(false); void actions.deleteUserScript(script.key); }} type="button">
            <Trash2 aria-hidden="true" />{t("删除")}
          </button>
        ) : null}
        <button className="cx-primary" onClick={() => { setDetailOpen(false); void actions.setUserScriptEnabled(script.key, !enabled, host); }} type="button">
          {enabled ? t("关闭该拓展") : t("启用该拓展")}
        </button>
      </>
    ),
  } : null;
  const localSub = script.package?.id || script.key;
  const originLabel = script.source === "builtin" ? t("官方") : script.source === "user" ? t("用户") : "";
  const localFootMeta = [!quietState ? label : "", version ? `v${version}` : "", originLabel].filter(Boolean).join(" · ");
  return (
    <div className="ext-market-row-wrap" data-expanded={expanded || undefined}>
    <div className="ext-market-row ext-local-row ext-cover-card" data-muted={!enabled || undefined}>
      <button
        aria-label={tf("查看拓展 {0} 的详情", [displayName])}
        className="ext-market-row-main"
        onClick={() => setDetailOpen(true)}
        title={detailHover || undefined}
        type="button"
      >
        <ExtensionCover
          badge={
            state === "failed"
              ? <CxBadge tone="danger">{label}</CxBadge>
              : !quietState
                ? <CxBadge tone="warn">{label}</CxBadge>
                : <CxBadge>{sourceKind}</CxBadge>
          }
          name={displayName}
          preview={previewUrl || undefined}
          seed={script.package?.id || script.key || displayName}
          subtitle={localSub}
        />
        <span className="ext-cover-body">
          <span className="ext-cover-head">
            <span aria-hidden="true" className="ext-local-icon-shell">
              <span className="ext-market-icon">
                {resolvedIcon ? (
                  <img alt="" className="ext-row-avatar" decoding="async" loading="lazy" onError={() => setIconFailed(true)} referrerPolicy="no-referrer" src={resolvedIcon} />
                ) : (
                  <Puzzle />
                )}
              </span>
              <i className="ext-local-status-dot" data-tone={stateTone} />
            </span>
            <span className="ext-market-row-text">
              <span className="ext-market-row-title">
                <strong title={displayName}>{displayName}</strong>
              </span>
              {warnTags.length ? (
                <span className="ext-market-row-badges">
                  {warnTags.map((tag) => <CxBadge key={tag.text} title={tag.title ?? tag.text} tone="warn">{tag.badge ?? tag.text}</CxBadge>)}
                </span>
              ) : null}
            </span>
          </span>
          <span className="ext-market-row-description" title={detailHover || undefined}>
            {detailText || t("暂无描述。")}
          </span>
        </span>
      </button>
      <div className="ext-market-row-controls">
        <span className="ext-cover-meta" title={stateHint || localFootMeta}>
          <span className="user-script-state-label" data-state={state} hidden={quietState || undefined} title={stateHint}>{label}</span>
          {quietState ? localFootMeta : null}
        </span>
        <span className="ext-cover-actions">
          {hasSettings ? (
            <button
              type="button"
              className="mg-icon-button"
              title={configOpen ? t("收起设置") : t("设置")}
              aria-label={tf("{0} 设置", [displayName])}
              aria-expanded={configOpen}
              data-active={configOpen || undefined}
              onClick={() => setConfigOpen((open) => !open)}
            >
              <Settings size={16} />
            </button>
          ) : null}
          <label className="relay-bare-switch" title={enabled ? t("关闭该拓展") : t("启用该拓展")}>
            <input
              aria-label={tf("启用 {0}", [script.name])}
              checked={enabled}
              onChange={() => void actions.setUserScriptEnabled(script.key, !enabled, host)}
              type="checkbox"
            />
            <ToggleVisual />
          </label>
          {canPublish || canDelete || managerPage ? (
            <span className="ext-market-row-more">
              <Menu label={tf("{0} 的更多操作", [displayName])}>
                {managerPage ? (
                  <MenuItem onClick={() => setPanelOpen((open) => !open)}>
                    <span className="user-script-menu-item"><AppWindow className="h-4 w-4" />{panelOpen ? t("收起面板") : t("打开面板")}</span>
                  </MenuItem>
                ) : null}
                {canPublish ? (
                  <>
                    <MenuItem onClick={() => setRemixOpen(true)}>
                      <span className="user-script-menu-item"><Wand2 className="h-4 w-4" />{t("用 AI 改造（Remix）")}</span>
                    </MenuItem>
                    <MenuItem onClick={() => setPublishOpen(true)}>
                      <span className="user-script-menu-item"><Upload className="h-4 w-4" />{t("发布到 GitHub")}</span>
                    </MenuItem>
                  </>
                ) : null}
                {canDelete ? (
                  <MenuItem danger onClick={() => void actions.deleteUserScript(script.key)}>
                    <span className="user-script-menu-item"><Trash2 className="h-4 w-4" />{t("删除")}</span>
                  </MenuItem>
                ) : null}
              </Menu>
            </span>
          ) : null}
        </span>
      </div>
    </div>
    <ExtensionDetailDialog detail={localDetail} onClose={() => setDetailOpen(false)} />
    {publishOpen && script.package?.id ? (
      <ExtensionPublishDialog id={script.package.id} onClose={() => setPublishOpen(false)} onOpenUrl={(url) => void actions.openExternalUrl(url)} />
    ) : null}
    {remixOpen && script.package?.id ? (
      <ExtensionRemixDialog
        onClose={() => setRemixOpen(false)}
        onCreated={async () => { await actions.reloadUserScripts(); }}
        onRun={(idea) => communityRequest<RemixResult>("remixLocal", { id: script.package!.id, idea })}
        targetLabel={script.package.id}
        targetName={displayName}
      />
    ) : null}
    {panelOpen && managerPage ? (
      <div className="cx-row-expand"><ExtensionManagerPanel
        scriptKey={script.key}
        config={script.package?.config ?? {}}
        onSaveConfig={(values) => actions.setExtensionConfig(script.key, values, { merge: true })}
        onToast={(message) => actions.showExtensionNotice(managerPage.title || displayName, message)}
        // 行内展开和整页打开是同一个面板：清单声明的只读数据、跳转都要能用（只声明 page 的拓展只有这一个入口）。
        dataSources={managerPage.data ?? []}
        onNavigate={actions.navigateFromExtension}
      /></div>
    ) : null}
    {configOpen && settingsPage ? (
      <div className="cx-row-expand"><ExtensionManagerPanel
        kind="settings"
        scriptKey={script.key}
        config={script.package?.config ?? {}}
        onSaveConfig={(values) => actions.setExtensionConfig(script.key, values, { silent: true, merge: true })}
        onToast={(message) => actions.showExtensionNotice(displayName, message)}
      /></div>
    ) : null}
    {configOpen && !settingsPage && configSchema.length ? (
      <div className="cx-row-expand"><ExtensionConfigForm
        fields={configSchema}
        values={script.package?.config ?? {}}
        onCancel={() => setConfigOpen(false)}
        onSave={async (values) => {
          if (await actions.setExtensionConfig(script.key, values)) setConfigOpen(false);
        }}
      /></div>
    ) : null}
    </div>
  );
}
