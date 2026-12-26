import type { BackendSettings, CcsProvidersResult, SettingsResult } from "./app-types";
import { useRef, useState } from "react";
import {
  type PendingProviderImport,
  pendingProviderImportFromResult,
  type PendingProviderImportResult,
} from "./app-support";
import type {
  PendingResourceImportPayload,
  ResourceImportConfirmOptions,
} from "./ResourceImportDialog";
import { isSuccessStatus, normalizeSettings, stringifyError } from "./app-shared";
import { t } from "@/i18n";
import { invoke } from "@tauri-apps/api/core";
import type { AppCore } from "./app-core";

export type ProviderImportsDeps = Pick<AppCore, "run" | "call" | "showResultNotice" | "setSettings" | "setSettingsForm" | "showNotice"> & {
  refreshSettings: (silent?: boolean) => Promise<BackendSettings | null>;
};

/** 从其他应用或链接导入供应商和资源，写入前都要用户确认。 */
export function useProviderImports({
  run,
  call,
  showResultNotice,
  setSettings,
  setSettingsForm,
  showNotice,
  refreshSettings,
}: ProviderImportsDeps) {
  const [ccsProviders, setCcsProviders] = useState<CcsProvidersResult | null>(null);
  const [pendingProviderImport, setPendingProviderImport] = useState<PendingProviderImport | null>(null);
  const [pendingResourceImport, setPendingResourceImport] = useState<PendingResourceImportPayload | null>(null);
  const [resourceImportBusy, setResourceImportBusy] = useState(false);
  const [mcpImportRevision, setMcpImportRevision] = useState(0);
  const resourceAction = useRef(false);
  const resourceLoad = useRef(0);
  const ccsLoad = useRef(0);

  const refreshCcsProviders = async (silent = false) => {
    const sequence = ++ccsLoad.current;
    const result = await run(() => call<CcsProvidersResult>("load_ccs_providers"));
    if (sequence !== ccsLoad.current) return null;
    setCcsProviders(result ?? null);
    if (result && (!silent || !isSuccessStatus(result.status))) {
      showResultNotice(t("cc-switch 导入"), result, { silentSuccess: true });
    }
    return result;
  };

  const importCcsProviders = async (bindings: Record<string, string>, only: string[], previewRevision: string) => {
    const result = await run(() => call<SettingsResult>("import_ccs_providers", { bindings, only, previewRevision }));
    if (result) showResultNotice(t("cc-switch 导入"), result);
    const imported = !!result && isSuccessStatus(result.status);
    if (imported) await refreshSettings(true);
    await refreshCcsProviders(true);
    return imported;
  };

  /** 把 Magpie 里勾选的供应商导入成直连供应商（「从第三方导入」对话框）。 */
  const importMagpieProviders = async (ids: string[]) => {
    const result = await run(() => call<SettingsResult>("import_magpie_providers", { ids }));
    if (result) showResultNotice(t("Magpie 导入"), result);
    if (!result || !isSuccessStatus(result.status)) return false;
    await refreshSettings(true);
    return true;
  };

  const refreshPendingProviderImport = async (silent = true) => {
    const result = await run(() => call<PendingProviderImportResult>("load_pending_provider_import"));
    if (result) {
      setPendingProviderImport(pendingProviderImportFromResult(result));
      if (!silent && !isSuccessStatus(result.status)) showResultNotice(t("Codex++ 导入"), result, { silentSuccess: true });
    }
    return result;
  };

  // 确认 / 取消都带上弹窗展示时的指纹：期间被新链接覆盖时后端拒绝写入，弹窗换成新的那条重新确认。
  const confirmPendingProviderImport = async () => {
    const fingerprint = pendingProviderImport?.fingerprint ?? "";
    const result = await run(() => call<SettingsResult>("confirm_pending_provider_import", { fingerprint }));
    if (result) {
      setSettings(result);
      setSettingsForm(normalizeSettings(result.settings));
      showResultNotice(t("Codex++ 导入"), result);
      if (isSuccessStatus(result.status)) setPendingProviderImport(null);
      else await refreshPendingProviderImport(true);
      await refreshCcsProviders(true);
    }
  };

  const dismissPendingProviderImport = async () => {
    const fingerprint = pendingProviderImport?.fingerprint ?? null;
    const result = await run(() => call<PendingProviderImportResult>("dismiss_pending_provider_import", { fingerprint }));
    if (result) {
      setPendingProviderImport(isSuccessStatus(result.status) ? pendingProviderImportFromResult(result) : null);
      showResultNotice(t("Codex++ 导入"), result, { silentSuccess: true });
    }
  };

  const refreshPendingResourceImport = async () => {
    const sequence = ++resourceLoad.current;
    try {
      const result = await invoke<{ status?: string; pending?: PendingResourceImportPayload["request"] | null; fingerprint?: string }>(
        "resource_import_request",
        { action: "loadPending" },
      );
      if (sequence !== resourceLoad.current || result?.status !== "ok") return;
      const pending = result.pending && result.fingerprint
        ? { request: result.pending, fingerprint: result.fingerprint }
        : null;
      setPendingResourceImport(pending);
      return pending;
    } catch {
      // 忽略后台启动读取失败
    }
  };

  const confirmPendingResourceImport = async (options: ResourceImportConfirmOptions) => {
    if (!pendingResourceImport || resourceAction.current) return;
    resourceAction.current = true;
    const sequence = ++resourceLoad.current;
    setResourceImportBusy(true);
    const refreshImportedMcp = () => {
      setMcpImportRevision(previous => previous + 1);
      void refreshSettings(true);
    };
    const reloadProgress = async () => {
      const pending = await refreshPendingResourceImport();
      if (pending?.request.kind === "mcp" && pending.request.completedAgents?.length) {
        refreshImportedMcp();
      }
    };
    try {
      const result = await invoke<{ status?: string; message?: string; changed?: boolean; kind?: string }>(
        "resource_import_request",
        {
          action: "confirmPending",
          payload: {
            fingerprint: pendingResourceImport.fingerprint,
            targetRevisions: pendingResourceImport.request.kind === "mcp"
              ? pendingResourceImport.request.targetRevisions : undefined,
            agents: options.agents,
            applyPrompt: options.applyPrompt,
          },
        },
      );
      if (result?.status === "ok") {
        setPendingResourceImport(current => current?.fingerprint === pendingResourceImport.fingerprint ? null : current);
        if (sequence !== resourceLoad.current) await refreshPendingResourceImport();
        showNotice(t("一键导入"), result.message || t("导入成功。"), "ok");
        if (result.kind === "mcp") refreshImportedMcp();
      } else {
        showNotice(t("一键导入"), result?.message || t("导入失败。"), "failed");
        if (result?.changed || pendingResourceImport.request.kind === "mcp") await reloadProgress();
      }
    } catch (error) {
      showNotice(t("一键导入"), stringifyError(error), "failed");
      await reloadProgress();
    } finally {
      resourceAction.current = false;
      setResourceImportBusy(false);
    }
  };

  const dismissPendingResourceImport = async () => {
    if (!pendingResourceImport || resourceAction.current) return;
    const fingerprint = pendingResourceImport.fingerprint;
    resourceAction.current = true;
    const sequence = ++resourceLoad.current;
    setResourceImportBusy(true);
    try {
      const result = await invoke<{ status?: string; pending?: PendingResourceImportPayload["request"] | null; fingerprint?: string }>(
        "resource_import_request",
        { action: "dismissPending", payload: { fingerprint } },
      );
      if (sequence !== resourceLoad.current) {
        await refreshPendingResourceImport();
      } else if (result?.status === "ok") {
        setPendingResourceImport(result.pending && result.fingerprint
          ? { request: result.pending, fingerprint: result.fingerprint }
          : null);
      }
    } catch (error) {
      showNotice(t("一键导入"), stringifyError(error), "failed");
    } finally {
      resourceAction.current = false;
      setResourceImportBusy(false);
    }
  };

  return {
    refreshCcsProviders,
    refreshPendingProviderImport,
    refreshPendingResourceImport,
    importCcsProviders,
    importMagpieProviders,
    ccsProviders,
    pendingProviderImport,
    confirmPendingProviderImport,
    dismissPendingProviderImport,
    pendingResourceImport,
    resourceImportBusy,
    mcpImportRevision,
    confirmPendingResourceImport,
    dismissPendingResourceImport,
  };
}
