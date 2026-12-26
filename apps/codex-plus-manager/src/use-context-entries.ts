import { type RefObject, useEffect, useRef, useState } from "react";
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
  commonConfig?: string;
  acceptSavedSettings: AcceptSavedSettings;
  settingsRequestSeqRef: RefObject<number>;
  syncExternalSettings: () => Promise<void>;
};

/** MCP 等上下文条目的读取、同步与导入。 */
export function useContextEntries({
  run, call, showResultNotice, acceptSavedSettings, settingsRequestSeqRef, syncExternalSettings, commonConfig,
}: ContextEntriesDeps) {
  const [liveContextEntries, setLiveContextEntries] = useState<CodexContextEntries | null>(null);
  const [parsed, setParsed] = useState<{ source: string; entries: CodexContextEntries } | null>(null);
  const liveRequest = useRef(0);

  // 使用与保存时相同的 TOML 解析器，覆盖内联表、点号键和普通子表。
  useEffect(() => {
    if (!commonConfig) return;
    let active = true;
    const request = { settings: { relayContextConfigContents: commonConfig } };
    void run(() => call<ContextEntriesResult>("list_context_entries", { request })).then(result => {
      if (!active || !result) return;
      if (isSuccessStatus(result.status)) setParsed({ source: commonConfig, entries: result.entries });
      else showResultNotice(t("MCP&插件"), result);
    });
    return () => { active = false; };
  }, [commonConfig]);

  const refreshLiveContextEntries = async (silent = false) => {
    const sequence = ++liveRequest.current;
    const result = await run(() => call<LiveContextEntriesResult>("read_live_context_entries"));
    if (result && sequence === liveRequest.current) {
      if (isSuccessStatus(result.status)) setLiveContextEntries(result.entries);
      if (!silent || !isSuccessStatus(result.status)) showResultNotice(t("MCP&插件"), result, { silentSuccess: true });
    }
    return result;
  };

  const syncLiveContextEntries = async (next: BackendSettings, silent = false) => {
    const sequence = ++liveRequest.current;
    const result = await run(() => call<LiveContextEntriesResult>("sync_live_context_entries", { request: { settings: next } }));
    if (result) {
      if (isSuccessStatus(result.status)) {
        if (sequence === liveRequest.current) setLiveContextEntries(result.entries);
        else await refreshLiveContextEntries(true);
      }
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
        showResultNotice(t("MCP&插件"), { status: "failed", message: t("公共配置已变化，请刷新后重新检查 MCP 和插件配置。") });
        return false;
      }
      const synced = await syncLiveContextEntries(current.settings, true);
      return isSuccessStatus(synced?.status);
    }
    const seq = ++settingsRequestSeqRef.current;
    const result = await run(() => call<AppliedContextEntryResult>("apply_context_entry", {
      request: {
        settings: next, kind, id, tomlBody, enabled: options?.enabled,
        toggleOnly: options?.toggleOnly, createOnly: options?.createOnly,
      },
    }));
    if (!result) return false;
    if (result.saved) {
      // 同步实时配置可能耗时较长。此间发生别的读写时，重读当前设置，但重试仍绑定原来保存的内容。
      if (seq === settingsRequestSeqRef.current) {
        // 新建只提交公共配置；其他尚未提交的表单字段要保留在草稿中。
        const before = options?.createOnly
          ? { ...result.saved.settings, revision: next.revision, relayContextConfigContents: next.relayContextConfigContents }
          : next;
        acceptSavedSettings({ status: "ok", message: result.message, ...result.saved }, before);
      } else {
        await syncExternalSettings();
      }
      if (!isSuccessStatus(result.status)) options?.onSyncFailed?.(result.saved.settings.relayContextConfigContents);
    }
    if (result.liveEntries) {
      ++liveRequest.current;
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
    commonContextEntries: parsed && parsed.source === commonConfig ? parsed.entries : undefined,
  };
}
