import type { RefObject } from "react";
import {
  MAIN_WINDOW_READY_EVENT,
  parseTrayRequest,
  TRAY_REQUEST_EVENT,
  TRAY_RESULT_EVENT,
  type TrayRequest,
  type TrayResult,
} from "./tray-panel-model";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import {
  applyResolvedTheme,
  loadThemePreference,
  resolveTheme,
  storeThemePreference,
  syncMainWindowTheme,
  systemPrefersDark,
  type ThemePreference,
  watchSystemTheme,
} from "./theme-mode";
import type { Theme } from "./app-types";
import { emit, listen } from "@tauri-apps/api/event";
import { stringifyError } from "./app-shared";
import { coordinateMainWindowReady } from "./main-window-ready";
import { waitInitialDisplayReady } from "./DisplaySettings";

export type WindowThemeDeps = {
  trayRequestsInFlight: RefObject<number>;
  trayRequestHandlerRef: RefObject<(request: TrayRequest) => Promise<TrayResult>>;
  releaseMainWindowWhenHidden: () => void;
};

/** 主题：跟随系统、窗口外观与其他窗口同步。 */
export function useWindowTheme({ trayRequestsInFlight, trayRequestHandlerRef, releaseMainWindowWhenHidden }: WindowThemeDeps) {
  const [themePreference, setThemePreference] = useState<ThemePreference>(() => loadThemePreference());
  const [systemDark, setSystemDark] = useState(() => systemPrefersDark());
  const theme: Theme = resolveTheme(themePreference, systemDark);

  const themeSyncStateRef = useRef<{ key: string; promise: Promise<Theme> } | null>(null);
  const syncWindowTheme = useCallback((preference: ThemePreference, resolved: Theme): Promise<Theme> => {
    const key = `${preference}:${resolved}`;
    if (themeSyncStateRef.current?.key === key) {
      return themeSyncStateRef.current.promise;
    }
    const promise = syncMainWindowTheme(preference, resolved).then((effective) => {
      if (preference === "system") {
        setSystemDark(effective === "dark");
      }
      return effective;
    });
    themeSyncStateRef.current = { key, promise };
    return promise;
  }, []);

  useEffect(() => {
    let disposed = false;
    let stopListening: (() => void) | undefined;
    const listenReady = listen<unknown>(TRAY_REQUEST_EVENT, (event) => {
      const request = parseTrayRequest(event.payload);
      if (disposed || !request) return;
      trayRequestsInFlight.current += 1;
      void trayRequestHandlerRef.current(request)
        .catch((error): TrayResult => ({ id: request.id, ok: false, message: stringifyError(error) }))
        .then((result) => emit(TRAY_RESULT_EVENT, result))
        .catch(() => {})
        .finally(() => {
          trayRequestsInFlight.current -= 1;
          // 做完仍隐藏就再释放；要显示主窗口的情况（失败、打开某页）后端会取消这次释放。
          releaseMainWindowWhenHidden();
        });
    }).then((unlisten) => {
      if (disposed) {
        unlisten();
      } else {
        stopListening = unlisten;
      }
    });

    // 等托盘监听注册、原生窗口底色同步、初始缩放与双 rAF 首帧绘制提交后再发出就绪信号（#2677、#3909）。
    // 隐藏窗口若 rAF 被系统节流，coordinateMainWindowReady 的短超时兜底会按时放行，不会卡死显示。
    const cancelReady = coordinateMainWindowReady({
      waitForPrerequisites: () =>
        Promise.allSettled([
          listenReady,
          syncWindowTheme(themePreference, theme),
          waitInitialDisplayReady(),
        ]),
      onReady: () => emit(MAIN_WINDOW_READY_EVENT).catch(() => {}),
    });

    return () => {
      disposed = true;
      cancelReady();
      stopListening?.();
    };
    // 仅在主窗口首次挂载时注册监听并协调首帧就绪；运行期主题切换由下方 effect 同步。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => watchSystemTheme(setSystemDark), []);

  useLayoutEffect(() => {
    applyResolvedTheme(theme);
  }, [theme]);

  useEffect(() => {
    void syncWindowTheme(themePreference, theme);
  }, [themePreference, theme, syncWindowTheme]);

  useEffect(() => {
    storeThemePreference(themePreference);
  }, [themePreference]);

  return {
    setThemePreference,
    theme,
    themePreference,
  };
}
