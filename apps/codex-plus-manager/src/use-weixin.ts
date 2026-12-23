import type { BackendSettings, WeixinConnectStatusResult, WeixinQrResult } from "./app-types";
import { useEffect, useState } from "react";
import { t } from "@/i18n";
import { open } from "@tauri-apps/plugin-dialog";
import { isSuccessStatus, stringifyError } from "./app-shared";
import { isWindowVisible, subscribeWindowVisibility } from "./window-visibility";
import { keepIfSame, usePolling } from "./use-polling";
import { invoke } from "@tauri-apps/api/core";
import type { AppCore } from "./app-core";

export type WeixinDeps = Pick<AppCore, "run" | "call" | "showResultNotice" | "settingsForm" | "setSettingsForm" | "showNotice" | "route"> & {
  saveSettingsValue: (next: BackendSettings, silent?: boolean) => Promise<BackendSettings | null>;
  refreshSettings: (silent?: boolean) => Promise<BackendSettings | null>;
};

/** 微信连接：扫码登录、启停与状态轮询。 */
export function useWeixin({
  run,
  call,
  showResultNotice,
  settingsForm,
  saveSettingsValue,
  refreshSettings,
  setSettingsForm,
  showNotice,
  route,
}: WeixinDeps) {
  const [weixinStatus, setWeixinStatus] = useState<WeixinConnectStatusResult | null>(null);
  const [weixinQr, setWeixinQr] = useState<WeixinQrResult | null>(null);

  const refreshWeixinStatus = async (silent = false) => {
    const result = await run(() => call<WeixinConnectStatusResult>("weixin_connect_status"));
    if (result) {
      setWeixinStatus(result);
      if (!silent) showResultNotice(t("微信连接"), result, { silentSuccess: true });
    }
    return result;
  };

  const beginWeixinQrLogin = async () => {
    const result = await run(() => call<WeixinQrResult>("weixin_connect_qr_start", {
      baseUrl: settingsForm.weixinConnectBaseUrl,
      routeTag: settingsForm.weixinConnectRouteTag,
    }));
    if (!result) return;
    setWeixinQr(result);
    showResultNotice(t("微信扫码登录"), result, { silentSuccess: true });
  };

  const startWeixinConnect = async () => {
    const saved = await saveSettingsValue(settingsForm, true);
    if (!saved) return;
    const result = await run(() => call<WeixinConnectStatusResult>("weixin_connect_start"));
    if (!result) return;
    setWeixinStatus(result);
    showResultNotice(t("微信连接"), result);
    await refreshSettings(true);
  };

  const stopWeixinConnect = async () => {
    const result = await run(() => call<WeixinConnectStatusResult>("weixin_connect_stop"));
    if (!result) return;
    setWeixinStatus(result);
    showResultNotice(t("微信连接"), result);
    await refreshSettings(true);
  };

  const chooseWeixinPath = async (kind: "workDir" | "codexPath") => {
    try {
      const selected = await open({
        directory: kind === "workDir",
        multiple: false,
        title: kind === "workDir" ? t("选择微信连接工作目录") : t("选择 Codex CLI"),
      });
      if (typeof selected !== "string" || !selected.trim()) return;
      if (kind === "codexPath") {
        await saveSettingsValue({ ...settingsForm, weixinConnectCodexPath: selected.trim() }, false);
      } else {
        setSettingsForm((current) => ({ ...current, weixinConnectWorkDir: selected.trim() }));
      }
    } catch (error) {
      showNotice(t("微信连接"), stringifyError(error), "failed");
    }
  };

  useEffect(() => {
    if (route !== "weixin" || !weixinQr || !["", "wait", "scaned"].includes(weixinQr.qrStatus)) return;
    let cancelled = false;
    let running = false;
    let timer: number | undefined;
    const clearTimer = () => {
      if (timer !== undefined) {
        window.clearTimeout(timer);
        timer = undefined;
      }
    };
    const poll = async () => {
      if (cancelled || running || !isWindowVisible()) return;
      running = true;
      try {
        const result = await call<WeixinQrResult>("weixin_connect_qr_status");
        if (cancelled) return;
        setWeixinQr(result);
        if (result.qrStatus === "confirmed") {
          await refreshSettings(true);
          await refreshWeixinStatus(true);
          showNotice(t("微信扫码登录"), result.message, result.status);
          return;
        }
        if (!isSuccessStatus(result.status) || result.qrStatus === "expired") {
          showResultNotice(t("微信扫码登录"), result);
          return;
        }
        if (isWindowVisible()) {
          clearTimer();
          timer = window.setTimeout(() => {
            timer = undefined;
            void poll();
          }, 1_000);
        }
      } catch (error) {
        if (!cancelled) showNotice(t("微信扫码登录"), stringifyError(error), "failed");
      } finally {
        running = false;
      }
    };
    const unsubscribe = subscribeWindowVisibility((visible) => {
      if (visible) {
        clearTimer();
        void poll();
      } else {
        clearTimer();
      }
    });
    if (isWindowVisible()) void poll();
    return () => {
      cancelled = true;
      clearTimer();
      unsubscribe();
    };
  }, [route, weixinQr?.qrStatus, weixinQr?.qrContent]);

  // 微信页轮询连接状态：静默读，失败不弹提示（等下一轮），状态没变不重渲染。
  usePolling(async () => {
    const result = await invoke<WeixinConnectStatusResult>("weixin_connect_status");
    setWeixinStatus((previous) => keepIfSame(previous, result));
  }, 2_000, { enabled: route === "weixin", immediate: false });

  return {
    refreshWeixinStatus,
    weixinStatus,
    weixinQr,
    beginWeixinQrLogin,
    startWeixinConnect,
    stopWeixinConnect,
    chooseWeixinPath,
  };
}
