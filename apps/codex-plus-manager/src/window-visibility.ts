/**
 * 窗口可见性跟踪（#3623）：
 * 结合浏览器原生的 `document.visibilityState` 与 Rust 宿主发出的 `codex-plus-window-visibility` 事件。
 * Windows WebView2 上隐藏窗口到托盘时，某些路径下 `document.visibilityState` 可能滞后或保持 `"visible"`，
 * 宿主事件兜底保证窗口收起到托盘后立刻暂停全部前端轮询、避免后台唤醒主进程。
 */
import { isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

export const WINDOW_VISIBILITY_EVENT = "codex-plus-window-visibility";

type Listener = (visible: boolean) => void;

const listeners = new Set<Listener>();
let hostVisible: boolean | null = null;
let lastKnownVisible: boolean | null = null;
let wired = false;

function documentVisible(): boolean {
  return typeof document === "undefined" || document.visibilityState === "visible";
}

export function isWindowVisible(): boolean {
  return documentVisible() && hostVisible !== false;
}

function notifyIfChanged() {
  const next = isWindowVisible();
  if (lastKnownVisible === next) return;
  lastKnownVisible = next;
  for (const listener of listeners) {
    try {
      listener(next);
    } catch {
      // 单个监听者异常不影响其他轮询器。
    }
  }
}

function ensureWired() {
  if (wired) return;
  wired = true;
  lastKnownVisible = isWindowVisible();
  if (typeof document !== "undefined" && typeof document.addEventListener === "function") {
    document.addEventListener("visibilitychange", notifyIfChanged);
  }
  try {
    if (isTauri()) {
      void listen<boolean>(WINDOW_VISIBILITY_EVENT, (event) => {
        if (typeof event.payload === "boolean") {
          hostVisible = event.payload;
          notifyIfChanged();
        }
      }).catch(() => undefined);
    }
  } catch {
    // 非 Tauri（浏览器预览 / Node 单测）环境下静默退回 document.visibilityState。
  }
}

/** 订阅窗口可见性变化（合并后值真正变化时才回调），返回取消订阅函数。 */
export function subscribeWindowVisibility(listener: Listener): () => void {
  ensureWired();
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}
