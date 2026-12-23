import type { Dispatch } from "react";
import type { AutoTakeoverResult, BackendSettings, WatcherResult } from "./app-types";
import { type SetStateAction, useEffect, useRef, useState } from "react";
import { t } from "@/i18n";
import { keepIfSame, usePolling } from "./use-polling";
import { invoke } from "@tauri-apps/api/core";
import type { AppCore } from "./app-core";

export type AutoTakeoverDeps = Pick<AppCore, "settings" | "run" | "call" | "showResultNotice" | "setSettings" | "route"> & {
  saveSettingsValue: (next: BackendSettings, silent?: boolean) => Promise<BackendSettings | null>;
  setWatcher: Dispatch<SetStateAction<WatcherResult | null>>;
};

/** 自动接管官方 App 的开关与状态轮询。 */
export function useAutoTakeover({
  settings,
  run,
  call,
  showResultNotice,
  saveSettingsValue,
  setSettings,
  route,
  setWatcher,
}: AutoTakeoverDeps) {
  const [autoTakeover, setAutoTakeoverState] = useState<AutoTakeoverResult | null>(null);

  /**
   * 读取自动接管状态。总开关关闭时不探测：守护线程本来就不工作，
   * 读到的只会是「未运行」，徒增一次 IPC。
   * `enabled` 由刚保存开关的调用方传入：那时闭包里的 settings 还是旧值（关），
   * 照旧值判断会把刚打开的状态清空，状态行一直显示「未运行」。
   */
  const refreshAutoTakeover = async (silent = false, enabled = settings?.settings.codexAppAutoTakeover) => {
    if (enabled === false) {
      setAutoTakeoverState(null);
      return;
    }
    const result = await run(() => call<AutoTakeoverResult>("load_auto_takeover_state"));
    if (result) {
      setAutoTakeoverState(result);
      if (!silent) showResultNotice(t("自动接管状态"), result, { silentSuccess: true });
    }
  };

  /** 开关必须走既有设置保存链路，才能在设置文件里持久化并被守护线程读到。 */
  const setAutoTakeover = async (enabled: boolean) => {
    if (!settings) return;
    const saved = await saveSettingsValue({ ...settings.settings, codexAppAutoTakeover: enabled }, false);
    if (!saved) return;
    setSettings((current) => (current ? { ...current, settings: saved } : current));
    if (enabled) {
      await refreshAutoTakeover(true, true);
    } else {
      setAutoTakeoverState(null);
    }
  };

  const runAutoTakeoverCommand = async (command: string) => {
    const result = await run(() => call<AutoTakeoverResult>(command));
    if (result) {
      setAutoTakeoverState(result);
      showResultNotice(t("自动接管"), result, { silentSuccess: false });
    }
  };

  // 首页和设置页都显示接管状态：开着时轮询，接管、跳过、出错都能马上看到（原先只在进页面时读一次）。
  // 首页的「Codex++ 没开机自启」提示要用到 watcher，进首页时顺带读一次。
  const autoTakeoverOn = Boolean(settings?.settings.codexAppAutoTakeover);
  const autoTakeoverVisible = route === "home" || route === "agentSettings";
  const autoTakeoverPolling = autoTakeoverVisible && autoTakeoverOn;
  // 关掉开关或离开页面后，还在路上的那一轮结果不再写回（关开关时状态已清空）。
  const autoTakeoverPollingRef = useRef(autoTakeoverPolling);
  autoTakeoverPollingRef.current = autoTakeoverPolling;
  // 状态没变时沿用旧对象，免得每 3 秒整个 App 重渲染；窗口不可见时暂停。
  usePolling(async () => {
    const result = await invoke<AutoTakeoverResult>("load_auto_takeover_state");
    if (autoTakeoverPollingRef.current) setAutoTakeoverState((previous) => keepIfSame(previous, result));
  }, 3000, { enabled: autoTakeoverPolling });
  useEffect(() => {
    if (route !== "home" || !autoTakeoverOn) return;
    let cancelled = false;
    void invoke<WatcherResult>("load_watcher_state").then((result) => { if (!cancelled) setWatcher(result); }).catch(() => {});
    return () => { cancelled = true; };
  }, [autoTakeoverOn, route]);

  return {
    refreshAutoTakeover,
    setAutoTakeover,
    runAutoTakeoverCommand,
    autoTakeover,
    autoTakeoverOn,
  };
}
