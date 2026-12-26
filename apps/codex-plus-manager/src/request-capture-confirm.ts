import { invoke } from "@tauri-apps/api/core";
import { useEffect, useSyncExternalStore } from "react";
import { appConfirm } from "./app-dialog";
import { t } from "./i18n";
import { subscribeWindowVisibility } from "./window-visibility";

// 两处开关共用。开关会持久化，但关闭不会清空 capture.rs 的内存缓冲区。
export function confirmEnableBodyCapture(): Promise<boolean> {
  return appConfirm([
    t("将采集经过本地网关的请求和响应正文，包括协议转换前后的内容。正文可能含提示词、对话历史、代码、文件内容和密钥。"),
    t("报文只存内存，最多保留最近 80 条，每阶段最多 192 KiB。没有固定过期时间，超限时替换最早的记录，清空请求日志或进程退出时清除。"),
    t("开关会保存。关闭只停止新采集，不清除已有报文。"),
  ].join("\n\n"), { title: t("开启报文抓包？"), confirmText: t("开启抓包"), danger: true });
}

// 日志和网关设置页会互相卸载。把确认、写入和回执留在模块中，所有开关订阅同一状态。
type CaptureState = { enabled: boolean | null; pending: boolean };
let state: CaptureState = { enabled: null, pending: false };
let revision = 0;
const listeners = new Set<() => void>();

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

function publish(next: CaptureState) {
  if (next.enabled === state.enabled && next.pending === state.pending) return;
  state = next;
  for (const listener of listeners) listener();
}

export async function refreshRequestCapture() {
  if (state.pending) return;
  const read = ++revision;
  try {
    const result = await invoke<{ status: string; enabled?: boolean }>("request_inspect_request", { action: "status" });
    if (read === revision && result.status === "ok" && typeof result.enabled === "boolean") {
      publish({ enabled: result.enabled, pending: false });
    }
  } catch {
    // 状态读取失败时保留最后一次确认的值，回到前台或刷新时重试。
  }
}

export async function setRequestCapture(enabled: boolean): Promise<boolean> {
  if (state.pending) return false;
  revision++;
  publish({ ...state, pending: true });
  try {
    if (enabled && !(await confirmEnableBodyCapture())) return false;
    const result = await invoke<{ status: string; enabled?: boolean; message?: string }>("request_inspect_request", {
      action: "setEnabled", payload: { enabled },
    });
    if (result.status !== "ok" || result.enabled !== enabled) throw new Error(result.message || t("操作失败"));
    publish({ enabled, pending: true });
    return true;
  } finally {
    publish({ ...state, pending: false });
    void refreshRequestCapture();
  }
}

export function useRequestCapture(fallback?: boolean) {
  const snapshot = useSyncExternalStore(subscribe, () => state);
  useEffect(() => {
    void refreshRequestCapture();
    const unsubscribe = subscribeWindowVisibility((visible) => {
      if (visible) void refreshRequestCapture();
    });
    if (typeof window !== "undefined") window.addEventListener("focus", refreshRequestCapture);
    return () => {
      unsubscribe();
      if (typeof window !== "undefined") window.removeEventListener("focus", refreshRequestCapture);
    };
  }, [fallback]);
  return { enabled: snapshot.enabled ?? fallback ?? false, pending: snapshot.pending };
}
