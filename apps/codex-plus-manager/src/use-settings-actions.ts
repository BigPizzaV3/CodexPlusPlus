import type { Dispatch, RefObject } from "react";
import type { SetStateAction } from "react";
import type {
  AutoSaveOutcome,
  BackendSettings,
  CommandResult,
  SettingsResult,
} from "./app-types";
import {
  isSuccessStatus,
  normalizeSettings,
  stringifyError,
  webSearchSettingsValidationMessage,
} from "./app-shared";
import { webSearchSettingsIssue } from "./web-search-settings";
import { t, tf } from "@/i18n";
import { appConfirm } from "./app-dialog";
import { invoke } from "@tauri-apps/api/core";
import { rebaseSettingsReceipt } from "./settings-rebase";
import type { DesktopCodexCliResult } from "./app-support";
import { open, save as saveDialog } from "@tauri-apps/plugin-dialog";
import type { AppCore } from "./app-core";

export type AcceptSavedSettings = (result: SettingsResult, before: BackendSettings) => BackendSettings;

export type SettingsActionsDeps = Pick<AppCore, "run" | "call" | "setSettings" | "setSettingsForm" | "showNotice" | "settingsForm" | "settings" | "showResultNotice" | "route"> & {
  setLaunchForm: Dispatch<SetStateAction<{ appPath: string; debugPort: string; helperPort: string; }>>;
  refreshOverview: (silent?: boolean) => Promise<unknown>;
  settingsRef: RefObject<SettingsResult | null>;
};

/** 设置的保存、导入导出、重置与路径选择。 */
export function useSettingsActions({
  run,
  call,
  setSettings,
  setSettingsForm,
  showNotice,
  settingsForm,
  settings,
  showResultNotice,
  setLaunchForm,
  refreshOverview,
  settingsRef,
  route,
}: SettingsActionsDeps) {
  // 只叠加请求发出后产生的编辑，避免把服务端已更新的凭据和其他字段换回旧值。
  const acceptSavedSettings: AcceptSavedSettings = (result, before) => {
    const saved = normalizeSettings(result.settings);
    const observed = settingsRef.current?.settings;
    const submitted = normalizeSettings(before);
    const intermediate = observed && normalizeSettings(observed);
    setSettings(result);
    setSettingsForm((current) => rebaseSettingsReceipt(normalizeSettings(current), submitted, saved, intermediate));
    return saved;
  };

  const saveSettings = async () => {
    const next = normalizeSettings(settingsForm);
    const webSearchIssue = webSearchSettingsValidationMessage(webSearchSettingsIssue(next.webSearch));
    if (webSearchIssue) {
      showNotice(t("Web 搜索"), webSearchIssue, "failed");
      return;
    }
    const result = await run(() => call<SettingsResult>("save_settings", { settings: next }));
    if (result) {
      if (isSuccessStatus(result.status)) {
        acceptSavedSettings(result, settingsForm);
      }
      showNotice(t("设置保存"), route === "weixin" && result.status === "ok"
        ? t("已保存，下一条微信消息生效。")
        : result.message, result.status);
    }
  };

  const saveSettingsValue = async (next: BackendSettings, silent = true, expectedRevision?: string) => {
    const normalized = normalizeSettings(next);
    const webSearchIssue = webSearchSettingsValidationMessage(webSearchSettingsIssue(normalized.webSearch));
    if (webSearchIssue) {
      showNotice(t("Web 搜索"), webSearchIssue, "failed");
      return null;
    }
    const result = await run(() => call<SettingsResult>("save_settings", { settings: normalized, expectedRevision }));
    if (result && isSuccessStatus(result.status)) {
      const saved = acceptSavedSettings(result, settingsForm);
      if (!silent) showNotice(t("设置保存"), result.message, result.status);
      return saved;
    }
    if (result) showNotice(t("设置保存"), result.message, result.status);
    // 保留草稿供用户重载后合并，不能拿最新版本号自动重试旧快照。
    return null;
  };

  const saveCommonTemplate = async (original: string, contents: string) => {
    const before = settingsRef.current?.settings;
    const current = await run(() => invoke<BackendSettings>("read_relay_common_config", { draft: contents }));
    if (!current) return null;
    if ((current.relayCommonConfigContents ?? "") !== original) {
      showNotice(t("通用配置文件"), t("供应商配置已变更。请保留需要的草稿，再返回列表重新打开。"), "failed");
      return null;
    }
    // 模板草稿不能用全局保存的自动重试覆盖刚被外部修改的模板。
    const result = await run(() => call<SettingsResult>("save_settings", {
      settings: { ...current, relayCommonConfigContents: contents },
      expectedRevision: current.revision,
    }));
    if (!result || !isSuccessStatus(result.status)) {
      if (result) showNotice(t("设置保存"), result.message, result.status);
      return null;
    }
    const saved = normalizeSettings(result.settings);
    const previous = normalizeSettings(before ?? current);
    const observed = settingsRef.current?.settings;
    setSettings(result);
    setSettingsForm(form => {
      const merged = rebaseSettingsReceipt(normalizeSettings(form), previous, saved, observed && normalizeSettings(observed));
      return { ...merged, relayCommonConfigContents: saved.relayCommonConfigContents };
    });
    showNotice(t("通用配置文件"), t("已保存。请重新应用使用通用配置的供应商。"), "ok");
    return result;
  };

  /// 自动保存：不弹成功提示；校验不过就不保存，把原因交给页面显示，避免输入到一半就弹窗。
  ///
  /// 保存期间产生的编辑保留在草稿里，由页面下一轮提交。
  const autoSaveSettings = async (snapshot: BackendSettings): Promise<AutoSaveOutcome> => {
    const normalized = normalizeSettings(snapshot);
    const webSearchIssue = webSearchSettingsValidationMessage(webSearchSettingsIssue(normalized.webSearch));
    if (webSearchIssue) return { status: "invalid", message: webSearchIssue };
    try {
      const result = await call<SettingsResult>("save_settings", { settings: normalized });
      if (!isSuccessStatus(result.status)) return { status: "failed", message: result.message };
      const observed = settingsRef.current?.settings;
      const saved = acceptSavedSettings(result, snapshot);
      return { status: "saved", settings: saved, observed };
    } catch (error) {
      return { status: "failed", message: stringifyError(error) };
    }
  };

  const useDesktopCodexCli = async () => {
    const result = await run(() => call<DesktopCodexCliResult>("find_desktop_codex_cli"));
    if (!result) return;
    const path = result.path?.trim();
    if (isSuccessStatus(result.status) && path) {
      const saved = await saveSettingsValue({ ...settingsForm, weixinConnectCodexPath: path }, false);
      if (!saved) return;
    }
    showResultNotice(t("Codex CLI 路径"), result);
  };

  const resetSettings = async () => {
    const result = await run(() => call<SettingsResult>("reset_settings"));
    if (result) {
      if (isSuccessStatus(result.status)) {
        setSettings(result);
        setSettingsForm(normalizeSettings(result.settings));
      }
      showNotice(t("设置重置"), result.message, result.status);
    }
  };

  const exportSettings = async () => {
    try {
      const selected = await saveDialog({
        title: t("导出 Codex++ 配置"),
        defaultPath: "codex-plus-plus-settings.json",
        filters: [{ name: "JSON", extensions: ["json"] }],
      });
      if (!selected) return;
      const result = await run(() => call<CommandResult<{ path: string }>>("export_settings", {
        path: selected,
        settings: normalizeSettings(settingsForm),
      }));
      if (result) showNotice(t("导出 Codex++ 配置"), result.message, result.status);
    } catch (error) {
      showNotice(t("导出 Codex++ 配置"), stringifyError(error), "failed");
    }
  };

  const importSettings = async () => {
    try {
      const selected = await open({
        title: t("导入 Codex++ 配置"),
        multiple: false,
        directory: false,
        filters: [{ name: "JSON", extensions: ["json"] }],
      });
      if (typeof selected !== "string" || !selected.trim()) return;
      const result = await run(() => call<SettingsResult>("preview_import_settings", { path: selected }));
      if (!result || !isSuccessStatus(result.status)) {
        if (result) showNotice(t("导入 Codex++ 配置"), result.message, result.status);
        return;
      }
      const preview = normalizeSettings(result.settings);
      const confirmed = await appConfirm(
        tf("将用备份中的 {0} 个供应商替换当前的 {1} 个供应商，并覆盖连接凭据、公共配置、分组规则、应用偏好和未保存的设置。本机自动清理策略将保留。", [
          preview.relayProfiles.length, settings?.settings.relayProfiles.length ?? 0,
        ]),
        { title: t("导入 Codex++ 配置"), confirmText: t("确认导入"), danger: true },
      );
      if (!confirmed) return;
      const saved = await run(() => call<SettingsResult>("save_imported_settings", {
        settings: preview,
        expectedRevision: result.revision,
      }));
      if (!saved) return;
      if (isSuccessStatus(saved.status)) {
        acceptSavedSettings(saved, settingsForm);
      }
      showNotice(t("导入 Codex++ 配置"), saved.message, saved.status);
    } catch (error) {
      showNotice(t("导入 Codex++ 配置"), stringifyError(error), "failed");
    }
  };

  const chooseSettingsPath = async () => {
    try {
      const selected = await saveDialog({
        title: t("选择配置文件路径"),
        defaultPath: "settings.json",
        filters: [{ name: "JSON", extensions: ["json"] }],
      });
      if (!selected) return;
      const result = await run(() => call<SettingsResult>("set_settings_path", { path: selected }));
      if (result) {
        if (isSuccessStatus(result.status)) {
          setSettings(result);
          setSettingsForm(normalizeSettings(result.settings));
        }
        showNotice(t("配置文件路径"), result.message, result.status);
      }
    } catch (error) {
      showNotice(t("配置文件路径"), stringifyError(error), "failed");
    }
  };

  const resetSettingsPath = async () => {
    const result = await run(() => call<SettingsResult>("reset_settings_path"));
    if (result) {
      if (isSuccessStatus(result.status)) {
        setSettings(result);
        setSettingsForm(normalizeSettings(result.settings));
      }
      showNotice(t("配置文件路径"), result.message, result.status);
    }
  };

  const saveCodexAppPath = async (appPath: string) => {
    const next = { ...settingsForm, codexAppPath: appPath };
    const result = await run(() => call<SettingsResult>("save_settings", { settings: next, validateAppPath: true }));
    if (!result) return null;
    if (!isSuccessStatus(result.status) || Boolean(result.settings.codexAppPath?.trim()) !== Boolean(appPath.trim())) {
      showNotice(t("Codex 应用路径"), isSuccessStatus(result.status)
        ? t("应用路径无效，请选择已安装的 Codex 应用。")
        : result.message, "failed");
      return null;
    }
    const normalized = acceptSavedSettings(result, settingsForm);
    setLaunchForm((current) => ({ ...current, appPath: normalized.codexAppPath }));
    await refreshOverview(true);
    return result;
  };

  return {
    acceptSavedSettings,
    saveSettingsValue,
    saveSettings,
    autoSaveSettings,
    resetSettings,
    exportSettings,
    importSettings,
    chooseSettingsPath,
    resetSettingsPath,
    saveCodexAppPath,
    saveCommonTemplate,
    useDesktopCodexCli,
  };
}
