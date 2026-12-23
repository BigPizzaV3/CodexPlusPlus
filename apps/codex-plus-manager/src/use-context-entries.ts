import { useState } from "react";
import type { CodexContextEntries, ContextKind } from "./context-config-text";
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

export type ContextEntriesDeps = Pick<AppCore, "run" | "call" | "showResultNotice" | "setSettings" | "setSettingsForm">;

/** MCP 等上下文条目的读取、同步与导入。 */
export function useContextEntries({ run, call, showResultNotice, setSettings, setSettingsForm }: ContextEntriesDeps) {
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
      setLiveContextEntries(result.entries);
      if (!silent || !isSuccessStatus(result.status)) showResultNotice(t("MCP&插件"), result, { silentSuccess: true });
    }
    return result;
  };

  /**
   * MCP 页的开关 / 编辑 / 删除：一次后端调用完成改公共配置、保存设置、同步 live config.toml
   * （原来是三次串行往返）。tomlBody 为 null 表示删除。返回是否全部成功。
   */
  const applyContextEntry = async (next: BackendSettings, kind: ContextKind, id: string, tomlBody: string | null) => {
    const result = await run(() => call<AppliedContextEntryResult>("apply_context_entry", { request: { settings: next, kind, id, tomlBody } }));
    if (!result) return false;
    if (result.saved) {
      setSettings({ status: "ok", message: result.message, ...result.saved });
      setSettingsForm(normalizeSettings(result.saved.settings));
    }
    if (result.liveEntries) setLiveContextEntries(result.liveEntries);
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
    let normalized = normalizeSettings(result.settings);
    const saveResult = await run(() => call<SettingsResult>("save_settings", { settings: normalized }));
    if (saveResult) {
      setSettings(saveResult);
      normalized = normalizeSettings(saveResult.settings);
    }
    setSettingsForm(normalized);
    showResultNotice(t("MCP 导入"), result);
    return isSuccessStatus(result.status) ? normalized : null;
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
