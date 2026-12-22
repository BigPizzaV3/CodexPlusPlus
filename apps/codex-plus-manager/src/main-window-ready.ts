/**
 * 主窗口首帧就绪时序控制（#3909）：
 * 等待托盘监听注册、原生底色同步、初始缩放等前置动作完成后，再等待双 `requestAnimationFrame`
 * 让浏览器完成首帧布局与绘制提交，最后再通知 Rust 宿主显示主窗口。
 *
 * 注意：Windows 隐藏顶层窗口下 Chromium 可能节流或暂停 `requestAnimationFrame`，
 * 因此所有等待都带有短超时兜底，绝不会让窗口一直隐藏不显示。
 */

/** 隐藏窗口里 rAF 不触发时的短超时兜底（毫秒）。 */
export const DEFAULT_PAINT_FALLBACK_MS = 220;
/** 前置异步准备（主题同步 / 缩放设置等）的最长等待（毫秒），避免单次 IPC 异常卡住显示。 */
export const DEFAULT_PREREQ_TIMEOUT_MS = 1_500;

export interface PaintWaitDeps {
  requestAnimationFrame?: (callback: FrameRequestCallback) => number;
  cancelAnimationFrame?: (handle: number) => void;
  setTimeout?: (callback: () => void, ms: number) => ReturnType<typeof setTimeout>;
  clearTimeout?: (handle: ReturnType<typeof setTimeout>) => void;
  fallbackMs?: number;
}

export interface PaintWaitHandle {
  promise: Promise<"raf" | "timeout">;
  cancel: () => void;
}

export function waitForPaintedFrames(frames = 2, deps: PaintWaitDeps = {}): PaintWaitHandle {
  const targetFrames = Math.max(1, Math.floor(frames));
  const fallbackMs = Math.max(0, deps.fallbackMs ?? DEFAULT_PAINT_FALLBACK_MS);
  const raf =
    deps.requestAnimationFrame ??
    (typeof globalThis.requestAnimationFrame === "function"
      ? globalThis.requestAnimationFrame.bind(globalThis)
      : undefined);
  const cancelRaf =
    deps.cancelAnimationFrame ??
    (typeof globalThis.cancelAnimationFrame === "function"
      ? globalThis.cancelAnimationFrame.bind(globalThis)
      : undefined);
  const setTimer = deps.setTimeout ?? globalThis.setTimeout.bind(globalThis);
  const clearTimer = deps.clearTimeout ?? globalThis.clearTimeout.bind(globalThis);

  let settled = false;
  let rafId: number | undefined;
  let timerId: ReturnType<typeof setTimeout> | undefined;

  const cleanup = () => {
    if (rafId !== undefined && cancelRaf) {
      cancelRaf(rafId);
      rafId = undefined;
    }
    if (timerId !== undefined) {
      clearTimer(timerId);
      timerId = undefined;
    }
  };

  let cancelFn = () => {
    settled = true;
    cleanup();
  };

  const promise = new Promise<"raf" | "timeout">((resolve) => {
    const finish = (reason: "raf" | "timeout") => {
      if (settled) return;
      settled = true;
      cleanup();
      resolve(reason);
    };

    cancelFn = () => {
      settled = true;
      cleanup();
    };

    if (!raf) {
      finish("timeout");
      return;
    }

    timerId = setTimer(() => finish("timeout"), fallbackMs);

    let remaining = targetFrames;
    const step = () => {
      if (settled) return;
      remaining -= 1;
      if (remaining <= 0) {
        finish("raf");
        return;
      }
      rafId = raf(step);
    };
    rafId = raf(step);
  });

  return { promise, cancel: () => cancelFn() };
}

export interface ReadyCoordinationOptions {
  /** 前置准备任务（如托盘监听、主题底色同步、初始缩放）。单任务失败不阻断显示。 */
  waitForPrerequisites: () => Promise<unknown>;
  /** 全部就绪后发给宿主的回调（通常是 emit(MAIN_WINDOW_READY_EVENT)）。 */
  onReady: () => void | Promise<unknown>;
  frames?: number;
  prereqTimeoutMs?: number;
  paintDeps?: PaintWaitDeps;
}

/**
 * 协调主窗口首帧就绪信号：前置任务（带超时兜底） -> 双 rAF（带短超时兜底） -> 发出就绪事件。
 * 返回取消函数，组件卸载时调用可阻止过期回调触发。
 */
export function coordinateMainWindowReady(options: ReadyCoordinationOptions): () => void {
  const prereqTimeoutMs = Math.max(0, options.prereqTimeoutMs ?? DEFAULT_PREREQ_TIMEOUT_MS);
  const setTimer = options.paintDeps?.setTimeout ?? globalThis.setTimeout.bind(globalThis);
  const clearTimer = options.paintDeps?.clearTimeout ?? globalThis.clearTimeout.bind(globalThis);

  let disposed = false;
  let prereqTimer: ReturnType<typeof setTimeout> | undefined;
  let paintHandle: PaintWaitHandle | undefined;

  const boundedPrereqs = new Promise<void>((resolve) => {
    let done = false;
    const finish = () => {
      if (done) return;
      done = true;
      if (prereqTimer !== undefined) {
        clearTimer(prereqTimer);
        prereqTimer = undefined;
      }
      resolve();
    };
    prereqTimer = setTimer(finish, prereqTimeoutMs);
    try {
      Promise.resolve(options.waitForPrerequisites()).then(finish, finish);
    } catch {
      finish();
    }
  });

  void boundedPrereqs.then(async () => {
    if (disposed) return;
    paintHandle = waitForPaintedFrames(options.frames ?? 2, options.paintDeps);
    await paintHandle.promise;
    if (disposed) return;
    await Promise.resolve(options.onReady()).catch(() => {});
  });

  return () => {
    disposed = true;
    if (prereqTimer !== undefined) {
      clearTimer(prereqTimer);
      prereqTimer = undefined;
    }
    paintHandle?.cancel();
  };
}
