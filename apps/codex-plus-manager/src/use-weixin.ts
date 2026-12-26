import type { BackendSettings, WeixinConnectStatusResult, WeixinQrResult } from "./app-types";
import { useEffect, useRef, useState } from "react";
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

export function isWeixinQrPending(qr: WeixinQrResult) {
  return isSuccessStatus(qr.status) && ["", "wait", "scaned"].includes(qr.qrStatus);
}

function failedQr(error: unknown, qr?: WeixinQrResult): WeixinQrResult {
  return {
    qrContent: "",
    qrSvg: "",
    accountId: "",
    linkedUserId: "",
    hasToken: false,
    ...qr,
    status: "failed",
    qrStatus: "failed",
    message: stringifyError(error),
  };
}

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
  const [weixinQrLoading, setWeixinQrLoading] = useState(false);
  const qrRequest = useRef({ generation: 0, loading: false });

  const refreshWeixinStatus = async (silent = false) => {
    const result = await run(() => call<WeixinConnectStatusResult>("weixin_connect_status"));
    if (result) {
      setWeixinStatus(result);
      if (!silent) showResultNotice(t("微信连接"), result, { silentSuccess: true });
    }
    return result;
  };

  const beginWeixinQrLogin = async () => {
    if (qrRequest.current.loading) return;
    const generation = ++qrRequest.current.generation;
    qrRequest.current.loading = true;
    setWeixinQrLoading(true);
    setWeixinQr(null);
    try {
      const result = await call<WeixinQrResult>("weixin_connect_qr_start", {
        baseUrl: settingsForm.weixinConnectBaseUrl,
        routeTag: settingsForm.weixinConnectRouteTag,
      }).catch((error) => failedQr(error));
      if (generation !== qrRequest.current.generation) return;
      setWeixinQr(result);
      showResultNotice(t("微信扫码登录"), result, { silentSuccess: true });
    } finally {
      if (generation === qrRequest.current.generation) {
        qrRequest.current.loading = false;
        setWeixinQrLoading(false);
      }
    }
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
    if (route !== "weixin" || !weixinQr || !isWeixinQrPending(weixinQr)) return;
    const generation = qrRequest.current.generation;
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
      if (cancelled || generation !== qrRequest.current.generation || running || !isWindowVisible()) return;
      running = true;
      try {
        const result = await call<WeixinQrResult>("weixin_connect_qr_status", { qrGeneration: weixinQr.qrGeneration });
        if (cancelled || generation !== qrRequest.current.generation) return;
        setWeixinQr(result);
        if (result.qrStatus === "confirmed") {
          await refreshSettings(true);
          await refreshWeixinStatus(true);
          showNotice(t("微信扫码登录"), result.message, result.status);
          return;
        }
        if (!isWeixinQrPending(result)) {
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
        if (!cancelled && generation === qrRequest.current.generation) {
          const result = failedQr(error, weixinQr);
          setWeixinQr(result);
          showResultNotice(t("微信扫码登录"), result);
        }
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
  }, [route, weixinQr?.qrGeneration, weixinQr?.qrStatus, weixinQr?.qrContent, weixinQr?.status]);

  // 微信页轮询连接状态：静默读，失败不弹提示（等下一轮），状态没变不重渲染。
  usePolling(async () => {
    const result = await invoke<WeixinConnectStatusResult>("weixin_connect_status");
    setWeixinStatus((previous) => keepIfSame(previous, result));
  }, 2_000, { enabled: route === "weixin", immediate: false });

  return {
    refreshWeixinStatus,
    weixinStatus,
    weixinQr,
    weixinQrLoading,
    beginWeixinQrLogin,
    startWeixinConnect,
    stopWeixinConnect,
    chooseWeixinPath,
  };
}
