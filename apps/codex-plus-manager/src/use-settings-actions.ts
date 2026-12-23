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
import { t } from "@/i18n";
import { invoke } from "@tauri-apps/api/core";
import { mergeRotatedAuthContents, rebaseSettingsEdits } from "./settings-rebase";
import { backendSettingsEqual, type DesktopCodexCliResult } from "./app-support";
import { open, save as saveDialog } from "@tauri-apps/plugin-dialog";
import type { AppCore } from "./app-core";

export type SettingsActionsDeps = Pick<AppCore, "run" | "call" | "setSettings" | "setSettingsForm" | "showNotice" | "settingsForm" | "settings" | "showResultNotice" | "route"> & {
  setLaunchForm: Dispatch<SetStateAction<{ appPath: string; debugPort: string; helperPort: string; }>>;
  refreshOverview: (silent?: boolean) => Promise<void>;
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
        setSettings(result);
        setSettingsForm(normalizeSettings(result.settings));
      }
      showNotice(t("设置保存"), route === "weixin" && result.status === "ok"
        ? t("已保存，下一条微信消息生效。")
        : result.message, result.status);
    }
  };

  const saveSettingsValue = async (next: BackendSettings, silent = true) => {
    const normalized = normalizeSettings(next);
    const webSearchIssue = webSearchSettingsValidationMessage(webSearchSettingsIssue(normalized.webSearch));
    if (webSearchIssue) {
      showNotice(t("Web 搜索"), webSearchIssue, "failed");
      return null;
    }
    const result = await run(() => call<SettingsResult>("save_settings", { settings: normalized }));
    if (result && isSuccessStatus(result.status)) {
      const saved = normalizeSettings(result.settings);
      setSettings(result);
      setSettingsForm(saved);
      if (!silent) showNotice(t("设置保存"), result.message, result.status);
      return saved;
    }
    if (result) showNotice(t("设置保存"), result.message, result.status);
    // 保留草稿供用户重载后合并，不能拿最新版本号自动重试旧快照。
    return null;
  };

  const saveCommonTemplate = async (original: string, contents: string) => {
    const current = await run(() => invoke<BackendSettings>("read_relay_common_config", { draft: contents }));
    if (!current) return null;
    if ((current.relayCommonConfigContents ?? "") !== original) {
      showNotice(t("通用配置文件"), t("供应商配置已变更。请保留需要的草稿，再返回列表重新打开。"), "failed");
      return null;
    }
    // 模板草稿不能用全局保存的自动重试覆盖刚被外部修改的模板。
    const result = await run(() => invoke<SettingsResult>("save_settings", {
      settings: { ...current, relayCommonConfigContents: contents },
      expectedRevision: current.revision,
    }));
    if (!result || !isSuccessStatus(result.status)) {
      if (result) showNotice(t("设置保存"), result.message, result.status);
      return null;
    }
    const saved = normalizeSettings(result.settings);
    const previous = normalizeSettings(settingsRef.current?.settings ?? current);
    setSettings(result);
    setSettingsForm(form => {
      if (form.revision !== previous.revision) return form;
      const merged = mergeRotatedAuthContents(rebaseSettingsEdits(form, previous, saved), previous, saved);
      return { ...merged, relayCommonConfigContents: saved.relayCommonConfigContents };
    });
    showNotice(t("通用配置文件"), t("已保存。请重新应用使用通用配置的供应商。"), "ok");
    return result;
  };

  /// 自动保存：不弹成功提示；校验不过就不保存，把原因交给页面显示，避免输入到一半就弹窗。
  ///
  /// 保存期间用户又改了表单时，保留新草稿、只同步版本号（否则下一次保存会撞版本冲突），
  /// 草稿仍是「有修改」，由页面下一轮再存。
  const autoSaveSettings = async (snapshot: BackendSettings): Promise<AutoSaveOutcome> => {
    const normalized = normalizeSettings(snapshot);
    const webSearchIssue = webSearchSettingsValidationMessage(webSearchSettingsIssue(normalized.webSearch));
    if (webSearchIssue) return { status: "invalid", message: webSearchIssue };
    try {
      const result = await call<SettingsResult>("save_settings", { settings: normalized });
      if (!isSuccessStatus(result.status)) return { status: "failed", message: result.message };
      const saved = normalizeSettings(result.settings);
      setSettings(result);
      setSettingsForm((current) => (backendSettingsEqual(current, snapshot) ? saved : { ...current, revision: saved.revision }));
      return { status: "saved" };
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
      setSettings(result);
      setSettingsForm(normalizeSettings(result.settings));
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
      setSettings(settings ?? result);
      setSettingsForm({ ...normalizeSettings(result.settings), importPreviewRevision: result.settings.revision });
      showNotice(t("导入 Codex++ 配置"), result.message, "ok");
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
    const result = await run(() => call<SettingsResult>("save_settings", { settings: next }));
    if (result) {
      setSettings(result);
      const normalized = normalizeSettings(result.settings);
      setSettingsForm(normalized);
      setLaunchForm((current) => ({ ...current, appPath: normalized.codexAppPath }));
      await refreshOverview(true);
    }
    return result;
  };

  return {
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
