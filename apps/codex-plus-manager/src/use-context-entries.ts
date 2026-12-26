import { type RefObject, useState } from "react";
import type { CodexContextEntries, ContextKind } from "./context-config-text";
import type { McpSaveOptions } from "./agent-mcp-model";
import type {
  BackendSettings,
  LiveContextEntriesResult,
  McpImportPreviewResult,
  SettingsResult,
} from "./app-types";
import { isSuccessStatus, normalizeSettings } from "./app-shared";
import { t } from "@/i18n";
import type { AppliedContextEntryResult, ContextEntriesResult } from "./app-support";
import type { AppCore } from "./app-core";
import type { AcceptSavedSettings } from "./use-settings-actions";

export type ContextEntriesDeps = Pick<AppCore, "run" | "call" | "showResultNotice"> & {
  acceptSavedSettings: AcceptSavedSettings;
  settingsRequestSeqRef: RefObject<number>;
  syncExternalSettings: () => Promise<void>;
};

/** MCP 等上下文条目的读取、同步与导入。 */
export function useContextEntries({
  run, call, showResultNotice, acceptSavedSettings, settingsRequestSeqRef, syncExternalSettings,
}: ContextEntriesDeps) {
  const [liveContextEntries, setLiveContextEntries] = useState<CodexContextEntries | null>(null);

  const refreshLiveContextEntries = async (silent = false) => {
    const result = await run(() => call<LiveContextEntriesResult>("read_live_context_entries"));
    if (result) {
      setLiveContextEntries(result.entries);
      if (!silent || !isSuccessStatus(result.status)) showResultNotice(t("MCP&插件"), result, { silentSuccess: true });
    }
    return result;
  };

  const syncLiveContextEntries = async (next: BackendSettings, silent = false) => {
    const result = await run(() => call<LiveContextEntriesResult>("sync_live_context_entries", { request: { settings: next } }));
    if (result) {
      if (isSuccessStatus(result.status)) setLiveContextEntries(result.entries);
      if (!silent || !isSuccessStatus(result.status)) showResultNotice(t("MCP&插件"), result, { silentSuccess: true });
    }
    return result;
  };

  /**
   * MCP 页的开关 / 编辑 / 删除：一次后端调用完成改公共配置、保存设置、同步 live config.toml
   * （原来是三次串行往返）。tomlBody 为 null 表示删除。返回是否全部成功。
   */
  const applyContextEntry = async (next: BackendSettings, kind: ContextKind, id: string, tomlBody: string | null, options?: McpSaveOptions) => {
    if (options?.retrySyncContents !== undefined) {
      const current = await run(() => call<SettingsResult>("load_settings"));
      if (!current) return false;
      if (!isSuccessStatus(current.status)) {
        showResultNotice(t("MCP&插件"), current);
        return false;
      }
      if (current.settings.relayContextConfigContents !== options.retrySyncContents) {
        showResultNotice(t("MCP&插件"), { status: "failed", message: t("公共配置已变化，请刷新后重新检查 MCP 配置。") });
        return false;
      }
      const synced = await syncLiveContextEntries(current.settings, true);
      return isSuccessStatus(synced?.status);
    }
    const seq = ++settingsRequestSeqRef.current;
    const result = await run(() => call<AppliedContextEntryResult>("apply_context_entry", {
      request: { settings: next, kind, id, tomlBody, enabled: options?.enabled, toggleOnly: options?.toggleOnly },
    }));
    if (!result) return false;
    if (result.saved) {
      // 同步实时配置可能耗时较长。此间发生别的读写时，重读当前设置，但重试仍绑定原来保存的内容。
      if (seq === settingsRequestSeqRef.current) {
        acceptSavedSettings({ status: "ok", message: result.message, ...result.saved }, next);
      } else {
        await syncExternalSettings();
      }
      if (!isSuccessStatus(result.status)) options?.onSyncFailed?.(result.saved.settings.relayContextConfigContents);
    }
    if (result.liveEntries) {
      if (seq === settingsRequestSeqRef.current) setLiveContextEntries(result.liveEntries);
      else await refreshLiveContextEntries(true);
    }
    if (!isSuccessStatus(result.status)) showResultNotice(t("MCP&插件"), result);
    return isSuccessStatus(result.status);
  };

  const previewMcpServersJson = async (json: string) => {
    const result = await run(() => call<McpImportPreviewResult>("preview_mcp_servers_json", { json }));
    if (result && !isSuccessStatus(result.status)) showResultNotice(t("MCP 导入"), result);
    return result;
  };

  const importMcpServersJson = async (next: BackendSettings, json: string) => {
    const result = await run(() =>
      call<ContextEntriesResult>("import_mcp_servers_json", { request: { settings: next, json } }),
    );
    if (!result) return null;
    if (!isSuccessStatus(result.status)) {
      showResultNotice(t("MCP 导入"), result);
      return null;
    }
    // 解析只生成候选设置。保存失败时保留原草稿，只有已落盘的配置才能同步到 live。
    const candidate = normalizeSettings(result.settings);
    const saved = await run(() => call<SettingsResult>("save_settings", { settings: candidate }));
    if (!saved) return null;
    if (!isSuccessStatus(saved.status)) {
      showResultNotice(t("MCP 导入"), saved);
      return null;
    }
    const persisted = acceptSavedSettings(saved, next);
    const synced = await syncLiveContextEntries(saved.settings, true);
    if (!synced || !isSuccessStatus(synced.status)) return null;
    showResultNotice(t("MCP 导入"), result);
    return persisted;
  };

  return {
    refreshLiveContextEntries,
    syncLiveContextEntries,
    applyContextEntry,
    previewMcpServersJson,
    importMcpServersJson,
    liveContextEntries,
  };
}
