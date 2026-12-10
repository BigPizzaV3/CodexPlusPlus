import { useEffect, useRef } from "react";
import { isWindowVisible, subscribeWindowVisibility } from "./window-visibility.ts";

export type PollingOptions = {
  /** 关掉时不轮询（例如页面不在前台、开关没开）。 */
  enabled?: boolean;
  /** 挂上时先跑一次；默认是。 */
  immediate?: boolean;
};

/**
 * 按间隔静默轮询：上一轮跑完才排下一轮，窗口不可见（最小化、藏到托盘）时彻底停掉定时器，
 * 重新可见时立刻补一轮并恢复调度。任务抛错只吞掉，保留上一轮的数据。
 */
export function usePolling(task: () => unknown, intervalMs: number, { enabled = true, immediate = true }: PollingOptions = {}) {
  const taskRef = useRef(task);
  taskRef.current = task;
  useEffect(() => {
    if (!enabled) return;
    let cancelled = false;
    let running = false;
    let timer: number | undefined;
    const clearTimer = () => {
      if (timer !== undefined) {
        window.clearTimeout(timer);
        timer = undefined;
      }
    };
    const schedule = () => {
      clearTimer();
      if (cancelled || !isWindowVisible()) return;
      timer = window.setTimeout(() => {
        timer = undefined;
        void runAndSchedule();
      }, intervalMs);
    };
    const runAndSchedule = async () => {
      if (running || cancelled || !isWindowVisible()) return;
      running = true;
      try {
        await taskRef.current();
      } catch {
        // 静默轮询：失败时等下一轮。
      } finally {
        running = false;
        if (!cancelled) schedule();
      }
    };
    const unsubscribe = subscribeWindowVisibility((visible) => {
      if (visible) {
        clearTimer();
        void runAndSchedule();
      } else {
        clearTimer();
      }
    });
    if (isWindowVisible()) {
      if (immediate) void runAndSchedule();
      else schedule();
    }
    return () => {
      cancelled = true;
      clearTimer();
      unsubscribe();
    };
  }, [enabled, intervalMs, immediate]);
}

/** 轮询回来的数据和上一份一样时沿用旧引用，免得每轮都触发重渲染：`setX((prev) => keepIfSame(prev, next))`。 */
export function keepIfSame<T>(previous: T, next: T): T {
  if (previous === next) return previous;
  try {
    return JSON.stringify(previous) === JSON.stringify(next) ? previous : next;
  } catch {
    return next;
  }
}
