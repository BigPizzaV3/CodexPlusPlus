import type { Dispatch, RefObject } from "react";
import type {
  BackendSettings,
  OverviewResult,
  ScriptMarketResult,
  SettingsResult,
} from "./app-types";
import { type SetStateAction, useRef, useState } from "react";
import type { Route, RouteTarget } from "./routes";
import type { Prepared as PreparedCommunityExtension } from "./CommunityExtensionsPanel";
import {
  type DreamSkinInstalledThemeActivationResult,
  extensionCommunityRequest,
  parsePort,
  type PendingDreamSkinCommunityResult,
  syncMarketInstalledState,
} from "./app-support";
import { claudeLocalizationMemo, isSuccessStatus, normalizeSettings, stringifyError } from "./app-shared";
import { rebaseSettingsReceipt } from "./settings-rebase";
import { t, tf } from "@/i18n";
import type { ExtensionHost } from "./extension-host-model";
import { appConfirm } from "./app-dialog";
import type { DreamSkinCommunityResult, DreamSkinRuntimeResult } from "./dream-skin";
import type { AppCore } from "./app-core";

export type ExtensionActionsDeps = Pick<AppCore, "run" | "call" | "showResultNotice" | "setSettings" | "setSettingsForm" | "showNotice" | "settings"> & {
  overview: OverviewResult | null;
  launchForm: { appPath: string; debugPort: string; helperPort: string; };
  setSettingsWithRuntime: Dispatch<SetStateAction<SettingsResult | null>>;
  settingsRef: RefObject<SettingsResult | null>;
  navigateRef: RefObject<(target: RouteTarget, { fromSwitch }?: { fromSwitch?: boolean | undefined; }) => Promise<void>>;
  refreshSettings: (silent?: boolean) => Promise<BackendSettings | null>;
  setRoute: (next: Route) => void;
  setDreamSkinRestartPending: Dispatch<SetStateAction<boolean>>;
};

/** 拓展与皮肤：市场、本机脚本开关、待确认的安装请求。 */
export function useExtensionActions({
  overview,
  launchForm,
  run,
  call,
  showResultNotice,
  setSettingsWithRuntime,
  settingsRef,
  setSettings,
  setSettingsForm,
  showNotice,
  settings,
  navigateRef,
  refreshSettings,
  setRoute,
  setDreamSkinRestartPending,
}: ExtensionActionsDeps) {
  // 皮肤界面已移到 Codex 里；管理器只留网页一键换肤确认和「恢复默认皮肤」急救入口。
  const [pendingDreamSkinCommunity, setPendingDreamSkinCommunity] = useState("");
  const [dreamSkinCommunityInstalling, setDreamSkinCommunityInstalling] = useState(false);
  const dreamSkinCommunityInstallingRef = useRef(false);
  const [pendingExtensionPrepared, setPendingExtensionPrepared] = useState<PreparedCommunityExtension | null>(null);
  const pendingExtensionBusyRef = useRef(false);
  const [scriptMarket, setScriptMarket] = useState<ScriptMarketResult | null>(null);
  const marketRequest = useRef<Promise<ScriptMarketResult | null> | null>(null);
  const inventorySequence = useRef(0);

  const dreamSkinRequest = () => ({
    request: {
      debugPort: overview?.latest_launch?.debug_port ?? parsePort(launchForm.debugPort, 9229),
      helperPort: overview?.latest_launch?.helper_port ?? parsePort(launchForm.helperPort, 57321),
    },
  });

  /// force 只在「刷新列表」时为 true：后端跳过清单缓存重新下载；其余时候用缓存。
  const refreshScriptMarket = async (silent = false, force = false) => {
    if (!force && marketRequest.current) {
      await marketRequest.current;
      return;
    }
    const request = run(() => call<ScriptMarketResult>("refresh_script_market", { force }));
    marketRequest.current = request;
    const result = await request;
    if (marketRequest.current !== request) return;
    marketRequest.current = null;
    if (!result) return;
    const success = isSuccessStatus(result.status);
    // 后台刷新只更新市场，不用网络请求开始时的清单覆盖刚切换的开关或设置。
    setScriptMarket((current) => {
      if (current && (!success || JSON.stringify(current.market) === JSON.stringify(result.market))) return current;
      return result;
    });
    if (!silent || !success) showResultNotice(t("拓展"), result, { silentSuccess: true });
  };

  const refreshUserScriptInventory = async (external = false) => {
    const sequence = ++inventorySequence.current;
    const result = await run(() => call<SettingsResult>("refresh_user_script_inventory"));
    if (result && sequence === inventorySequence.current) {
      // 这份清单带页面运行状态（Codex 没开时就是实打实的「未加载」）：整份替换，不沿用旧状态。
      if (external) {
        setSettingsWithRuntime((current) => current ? { ...current, user_scripts: result.user_scripts } : result);
      } else {
        setSettingsWithRuntime(result);
      }
      setScriptMarket((current) => syncMarketInstalledState(current, result.user_scripts));
    }
    return result;
  };

  const reloadUserScripts = async (silent = false) => {
    const sequence = ++inventorySequence.current;
    const result = await run(() => call<SettingsResult>("reload_user_scripts"));
    if (result) {
      // 热重载的结果就是最新的运行状态（失败时是「未加载」/「状态待确认」）：整份替换。
      if (sequence === inventorySequence.current) {
        setSettingsWithRuntime(result);
        setScriptMarket((current) => syncMarketInstalledState(current, result.user_scripts));
      }
      showResultNotice(t("本地拓展"), result, { silentSuccess: silent });
    }
    return result?.status;
  };

  const installMarketScript = async (id: string) => {
    const result = await run(() => call<ScriptMarketResult>("install_market_script", { id }));
    if (result) {
      if (isSuccessStatus(result.status)) {
        marketRequest.current = null;
        setScriptMarket(result);
        setSettings((current) => (current ? { ...current, user_scripts: result.user_scripts } : current));
        await reloadUserScripts(true);
      }
      showResultNotice(t("拓展"), result);
    }
  };

  const setUserScriptsEnabled = async (enabled: boolean, host: ExtensionHost = "codex") => {
    const previous = settingsRef.current?.settings;
    const result = await run(() => call<SettingsResult>("set_user_scripts_enabled", { enabled, ...(host === "claude" ? { host } : {}) }));
    if (!result) return;
    if (!isSuccessStatus(result.status)) {
      showResultNotice(t("本地拓展"), result);
      return;
    }
    setSettings(result);
    setScriptMarket((current) => syncMarketInstalledState(current, result.user_scripts));
    if (host === "claude") {
      const saved = normalizeSettings(result.settings);
      const baseline = normalizeSettings(previous ?? result.settings);
      const observed = settingsRef.current?.settings;
      setSettingsForm((current) => ({
        ...rebaseSettingsReceipt(normalizeSettings(current), baseline, saved, observed && normalizeSettings(observed)),
        claudeAppExtensions: saved.claudeAppExtensions,
      }));
      if (claudeLocalizationMemo.status) {
        claudeLocalizationMemo.status = { ...claudeLocalizationMemo.status, extensions: result.user_scripts?.claude_enabled === true };
      }
    }
    showResultNotice(t("本地拓展"), result);
    if (host === "codex") await reloadUserScripts();
  };

  const setUserScriptsSkipNextStart = async (skip: boolean) => {
    const result = await run(() => call<SettingsResult>("set_user_scripts_skip_next_start", { skip }));
    if (!result) return;
    setSettings(result);
    setScriptMarket((current) => syncMarketInstalledState(current, result.user_scripts));
    showResultNotice(t("本地拓展"), result);
  };

  /// 保存拓展配置后热重载，页面侧的 ctx.config 才会读到新值。
  /// merge：通用表单与拓展自己的面板都只覆盖实际改动项。
  const setExtensionConfig = async (key: string, values: Record<string, unknown>, options: { silent?: boolean; merge?: boolean } = {}) => {
    const result = await run(() => call<SettingsResult>("set_extension_config", { key, values, merge: options.merge === true }));
    if (!result) return false;
    ++inventorySequence.current;
    setSettings(result);
    // 自动保存（Agent 桌宠页）成功时不弹提示，失败照常提示。
    showResultNotice(t("本地拓展"), result, { silentSuccess: options.silent === true });
    if (!isSuccessStatus(result.status)) return false;
    // 拓展用 ctx.onConfigUpdate 接住新配置时原地生效，不必整体热重载。
    const live = await call<string>("update_extension_config_live", { key }).catch(() => "reload");
    if (live !== "applied") await reloadUserScripts(options.silent === true);
    return true;
  };

  /// 拓展管理器面板里的 codexPlusManager.toast()：用拓展名作标题的普通提示。
  const showExtensionNotice = (title: string, message: string) => showNotice(title, message, "ok");

  /// 启停单个拓展后热重载，Codex 页面才会真的装上 / 卸下它（与整体开关、保存配置一致）。
  const setUserScriptEnabled = async (key: string, enabled: boolean, host: ExtensionHost = "codex") => {
    const result = await run(() => call<SettingsResult>("set_user_script_enabled", { key, enabled, ...(host === "claude" ? { host } : {}) }));
    if (result) {
      setSettings(result);
      setScriptMarket((current) => syncMarketInstalledState(current, result.user_scripts));
      if (isSuccessStatus(result.status) && host === "codex") {
        await reloadUserScripts();
      } else {
        showResultNotice(t("本地拓展"), result);
        await refreshUserScriptInventory();
      }
    }
  };

  const deleteUserScript = async (key: string) => {
    const script = settings?.user_scripts?.scripts?.find((item) => item.key === key);
    const name = script?.name || key;
    const isPackage = script?.kind === "package";
    const question = isPackage
      ? tf("卸载拓展“{0}”？整个拓展文件夹会移进废纸篓，需要时可以从废纸篓找回。", [name])
      : tf("删除脚本“{0}”？此操作会移除本地脚本文件。", [name]);
    if (!(await appConfirm(question, { title: isPackage ? t("卸载拓展") : t("删除脚本"), confirmText: isPackage ? t("卸载") : t("删除"), danger: true }))) return;
    const result = await run(() => call<SettingsResult>("delete_user_script", { key }));
    if (result) {
      setSettings(result);
      setScriptMarket((current) => syncMarketInstalledState(current, result.user_scripts));
      showResultNotice(t("本地拓展"), result);
      if (isSuccessStatus(result.status)) await reloadUserScripts(true);
    }
  };

  const refreshPendingDreamSkinCommunity = async () => {
    const result = await run(() => call<PendingDreamSkinCommunityResult>("load_pending_dream_skin_community"));
    if (result) setPendingDreamSkinCommunity(result.versionId);
    return result;
  };

  /// 市场和本地卡片直接提供目标；网页链接需先消费请求并切到拓展页。两者共用安装确认。
  const refreshPendingExtensionInstall = async (target?: { repo: string; id?: string | null; channel?: "curated" | "official" }) => {
    if (pendingExtensionBusyRef.current || pendingExtensionPrepared) return;
    pendingExtensionBusyRef.current = true;
    try {
      const link = target ?? (await extensionCommunityRequest<{
        pending?: { repo?: string; id?: string; channel?: string; source?: string } | null;
      }>("takePendingLink")).pending;
      if (!link || (!link.repo && !link.id)) return;
      if (!target) void navigateRef.current("userScripts");
      showNotice(t("拓展安装"), tf("正在准备安装 {0}，请稍候…", [link.repo || link.id || ""]), "ok");
      const prepared = (link.channel === "curated" || link.channel === "official") && link.id
        ? await extensionCommunityRequest<PreparedCommunityExtension>("preparePackage", { id: link.id })
        : await extensionCommunityRequest<PreparedCommunityExtension>("prepare", { repo: link.repo });
      setPendingExtensionPrepared(prepared);
    } catch (error) {
      showNotice(t("拓展安装失败"), stringifyError(error), "failed");
    } finally {
      pendingExtensionBusyRef.current = false;
    }
  };

  const cancelPendingExtensionInstall = () => {
    if (pendingExtensionPrepared) {
      void extensionCommunityRequest("discard", { token: pendingExtensionPrepared.token }).catch(() => undefined);
    }
    setPendingExtensionPrepared(null);
  };

  const confirmPendingExtensionInstall = async (enable: boolean) => {
    const target = pendingExtensionPrepared;
    if (!target) return;
    setPendingExtensionPrepared(null);
    try {
      const result = await extensionCommunityRequest<{ hooksAdded?: boolean; hooksError?: string | null }>("install", {
        token: target.token,
        enable,
        replace: target.conflict !== null,
      });
      const parts = [enable ? t("拓展已安装并启用。") : t("拓展已安装，尚未启用，可在「本地拓展」里启用。")];
      if (result.hooksError) parts.push(tf("Codex 钩子配置未能同步：{0}", [result.hooksError]));
      else if (result.hooksAdded) parts.push(t("Codex 配置里新增了「Codex++ 拓展钩子」，请在 Codex 的 Hooks 设置里信任一次，新开对话生效。"));
      showNotice(tf("已安装 {0}", [target.name]), parts.join(""), "ok");
      await refreshSettings(true);
      await reloadUserScripts(true);
      await refreshScriptMarket(true);
    } catch (error) {
      showNotice(t("拓展安装失败"), stringifyError(error), "failed");
    }
  };

  /// 网页一键换肤（dreamskin:// 链接由系统交给管理器）：确认后下载安装，再按安装出的主题 id 应用。
  /// 主题库和编辑界面已移到 Codex 里，这里只走安装 + 应用两条命令。
  const confirmPendingDreamSkinCommunity = async () => {
    if (dreamSkinCommunityInstallingRef.current) return;
    dreamSkinCommunityInstallingRef.current = true;
    setDreamSkinCommunityInstalling(true);
    try {
      const result = await run(() => call<DreamSkinCommunityResult>("confirm_pending_dream_skin_community"));
      if (!result) return;
      showResultNotice(t("DreamSkin 社区"), result);
      if (!isSuccessStatus(result.status)) return;
      setPendingDreamSkinCommunity("");
      setRoute("enhance");
      const themeId = result.installedThemeId?.trim();
      if (themeId) {
        const activation = await run(() => call<DreamSkinInstalledThemeActivationResult>(
          "activate_installed_dream_skin_theme",
          { id: themeId },
        ));
        if (activation) {
          showResultNotice(t("主题库"), activation);
          if (isSuccessStatus(activation.status) && activation.savedForNextLaunch) setDreamSkinRestartPending(true);
        }
      }
      await refreshSettings(true);
    } finally {
      dreamSkinCommunityInstallingRef.current = false;
      setDreamSkinCommunityInstalling(false);
    }
  };

  const dismissPendingDreamSkinCommunity = async () => {
    if (dreamSkinCommunityInstallingRef.current) return;
    const result = await run(() => call<PendingDreamSkinCommunityResult>("dismiss_pending_dream_skin_community"));
    if (!result) return;
    if (isSuccessStatus(result.status)) setPendingDreamSkinCommunity("");
    else showResultNotice(t("DreamSkin 社区"), result);
  };

  /// 皮肤急救入口：关掉皮肤并恢复 Codex 原始外观；仅在基础主题文件变动或无法实时清理时标记需重启。
  const restoreDreamSkin = async () => {
    const result = await run(() => call<DreamSkinRuntimeResult>("restore_dream_skin", dreamSkinRequest()));
    if (!result) return;
    await refreshSettings(true);
    showResultNotice(t("皮肤管理"), result);
    if (isSuccessStatus(result.status)) setDreamSkinRestartPending(result.restartRequired === true);
  };

  return {
    refreshScriptMarket,
    refreshUserScriptInventory,
    refreshPendingDreamSkinCommunity,
    refreshPendingExtensionInstall,
    restoreDreamSkin,
    reloadUserScripts,
    installMarketScript,
    setUserScriptsEnabled,
    setUserScriptsSkipNextStart,
    setUserScriptEnabled,
    setExtensionConfig,
    showExtensionNotice,
    deleteUserScript,
    scriptMarket,
    pendingDreamSkinCommunity,
    dreamSkinCommunityInstalling,
    confirmPendingDreamSkinCommunity,
    dismissPendingDreamSkinCommunity,
    pendingExtensionPrepared,
    cancelPendingExtensionInstall,
    confirmPendingExtensionInstall,
  };
}
