/** 主窗口首帧就绪时序与防闪白回归测试（#3909）。 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import { coordinateMainWindowReady, waitForPaintedFrames } from "./main-window-ready.ts";

function runIndexHtmlHeadScripts(storedTheme: string | null, systemDark: boolean, hash = "") {
  const html = readFileSync(new URL("../index.html", import.meta.url), "utf8");
  const headMatch = html.match(/<head>([\s\S]*?)<\/head>/i);
  assert.ok(headMatch, "index.html 必须包含 <head>");
  const scripts = [...headMatch[1].matchAll(/<script>([\s\S]*?)<\/script>/gi)].map((m) => m[1]);
  assert.ok(scripts.length > 0, "index.html <head> 必须包含内联启动脚本");

  const classes = new Set<string>();
  const style: Record<string, string> = {};
  const documentElement = {
    classList: {
      toggle(name: string, force?: boolean) {
        const next = force === undefined ? !classes.has(name) : Boolean(force);
        if (next) classes.add(name);
        else classes.delete(name);
        return next;
      },
      contains(name: string) {
        return classes.has(name);
      },
    },
    style,
  };
  const windowObj = {
    location: { hash },
    localStorage: {
      getItem: (key: string) => (key === "codex-plus-theme" ? storedTheme : null),
    },
    matchMedia: (query: string) => ({
      matches: query === "(prefers-color-scheme: dark)" ? systemDark : false,
    }),
    addEventListener: () => undefined,
  };
  const documentObj = {
    documentElement,
    getElementById: () => null,
  };

  for (const script of scripts) {
    vm.runInNewContext(script, {
      window: windowObj,
      document: documentObj,
      setTimeout: () => 0,
    });
  }
  return { classes, style };
}

test("index.html 在模块加载前按主题同步写入根元素类名与底色，避免浅/深色首帧闪白（#3909）", () => {
  const lightSystem = runIndexHtmlHeadScripts(null, false);
  assert.equal(lightSystem.classes.has("light"), true);
  assert.equal(lightSystem.classes.has("dark"), false);
  assert.equal(lightSystem.style.colorScheme, "light");
  assert.equal(lightSystem.style.backgroundColor, "#ffffff");

  const darkSystem = runIndexHtmlHeadScripts("system", true);
  assert.equal(darkSystem.classes.has("dark"), true);
  assert.equal(darkSystem.classes.has("light"), false);
  assert.equal(darkSystem.style.colorScheme, "dark");
  assert.equal(darkSystem.style.backgroundColor, "#151516");

  const pinnedDark = runIndexHtmlHeadScripts("dark", false);
  assert.equal(pinnedDark.classes.has("dark"), true);
  assert.equal(pinnedDark.style.backgroundColor, "#151516");

  const pinnedLight = runIndexHtmlHeadScripts("light", true);
  assert.equal(pinnedLight.classes.has("light"), true);
  assert.equal(pinnedLight.style.backgroundColor, "#ffffff");
});

test("waitForPaintedFrames 在双 rAF 正常触发时按帧完成并清理兜底定时器", async () => {
  const rafQueue: Array<{ id: number; cb: FrameRequestCallback }> = [];
  let nextRafId = 1;
  let clearedTimers = 0;

  const handle = waitForPaintedFrames(2, {
    requestAnimationFrame: (cb) => {
      const id = nextRafId++;
      rafQueue.push({ id, cb });
      return id;
    },
    cancelAnimationFrame: () => undefined,
    setTimeout: () => 42 as unknown as ReturnType<typeof setTimeout>,
    clearTimeout: () => {
      clearedTimers += 1;
    },
    fallbackMs: 500,
  });

  let resolved: string | null = null;
  void handle.promise.then((reason) => {
    resolved = reason;
  });

  assert.equal(rafQueue.length, 1);
  rafQueue.shift()!.cb(16);
  await Promise.resolve();
  assert.equal(resolved, null, "仅经过第一帧 rAF 时不应提前结束");
  assert.equal(rafQueue.length, 1);

  rafQueue.shift()!.cb(32);
  const reason = await handle.promise;
  assert.equal(reason, "raf");
  assert.equal(clearedTimers, 1);
});

test("隐藏窗口中 rAF 被节流不触发时，短超时兜底会按时放行且取消未执行的 rAF", async () => {
  let canceledRafId: number | null = null;
  let timerCallback: (() => void) | null = null;

  const handle = waitForPaintedFrames(2, {
    requestAnimationFrame: () => 77,
    cancelAnimationFrame: (id) => {
      canceledRafId = id;
    },
    setTimeout: (cb) => {
      timerCallback = cb;
      return 99 as unknown as ReturnType<typeof setTimeout>;
    },
    clearTimeout: () => undefined,
    fallbackMs: 220,
  });

  assert.ok(timerCallback, "必须注册短超时兜底定时器");
  (timerCallback as () => void)();

  const reason = await handle.promise;
  assert.equal(reason, "timeout");
  assert.equal(canceledRafId, 77);
});

test("coordinateMainWindowReady 等待前置任务与双帧绘制后再发就绪信号，且异常或超时也不阻断显示", async () => {
  const events: string[] = [];
  let finishPrereq: (() => void) | null = null;
  const rafQueue: FrameRequestCallback[] = [];

  const cancel = coordinateMainWindowReady({
    waitForPrerequisites: () =>
      new Promise<void>((resolve) => {
        finishPrereq = () => {
          events.push("prereq");
          resolve();
        };
      }),
    onReady: () => {
      events.push("ready");
    },
    prereqTimeoutMs: 1_000,
    paintDeps: {
      requestAnimationFrame: (cb) => {
        rafQueue.push(cb);
        return rafQueue.length;
      },
      cancelAnimationFrame: () => undefined,
      setTimeout: () => 1 as unknown as ReturnType<typeof setTimeout>,
      clearTimeout: () => undefined,
      fallbackMs: 200,
    },
  });

  await Promise.resolve();
  assert.deepEqual(events, []);
  assert.equal(rafQueue.length, 0, "前置准备未完成前不应开始等绘制帧");

  finishPrereq!();
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.deepEqual(events, ["prereq"]);
  assert.equal(rafQueue.length, 1);

  rafQueue.shift()!(16);
  rafQueue.shift()!(32);
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.deepEqual(events, ["prereq", "ready"]);
  cancel();
});

test("coordinateMainWindowReady 在前置任务异常或超时时仍按兜底放行，绝不让窗口永久隐藏", async () => {
  let readyCount = 0;
  const cancelRejected = coordinateMainWindowReady({
    waitForPrerequisites: () => Promise.reject(new Error("ipc failed")),
    onReady: () => {
      readyCount += 1;
    },
    prereqTimeoutMs: 500,
    paintDeps: {
      requestAnimationFrame: (cb) => {
        queueMicrotask(() => cb(16));
        return 1;
      },
      cancelAnimationFrame: () => undefined,
      fallbackMs: 50,
    },
  });
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal(readyCount, 1);
  cancelRejected();

  let timeoutReadyCount = 0;
  const cancelHung = coordinateMainWindowReady({
    waitForPrerequisites: () => new Promise(() => {}),
    onReady: () => {
      timeoutReadyCount += 1;
    },
    prereqTimeoutMs: 10,
    paintDeps: {
      requestAnimationFrame: () => 1,
      cancelAnimationFrame: () => undefined,
      fallbackMs: 10,
    },
  });
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(timeoutReadyCount, 1);
  cancelHung();
});

test("coordinateMainWindowReady 卸载取消后不再发出过期就绪事件", async () => {
  let emitted = 0;
  let resolvePrereq: (() => void) | null = null;

  const cancel = coordinateMainWindowReady({
    waitForPrerequisites: () =>
      new Promise<void>((resolve) => {
        resolvePrereq = resolve;
      }),
    onReady: () => {
      emitted += 1;
    },
    paintDeps: {
      requestAnimationFrame: (cb) => {
        queueMicrotask(() => cb(16));
        return 1;
      },
      cancelAnimationFrame: () => undefined,
      fallbackMs: 10,
    },
  });

  cancel();
  resolvePrereq!();
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal(emitted, 0);
});

test("Rust 宿主建窗与主题切换同步 HWND / WebView2 底色并处理最大化 WS_CLIPCHILDREN（#3909）", () => {
  const libRs = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  assert.match(libRs, /background_color\(/, "build_main_window 必须按当前主题设置窗口与 WebView 底色");
  assert.match(libRs, /WindowEvent::ThemeChanged/, "主窗口必须监听系统主题变化以同步底色");
  assert.match(libRs, /sync_main_window_theme/, "后端必须提供运行期主题底色同步命令");
  assert.match(libRs, /windows_ensure_window_clip_children/, "Windows 主窗口需补充 WS_CLIPCHILDREN 防止最大化时父窗口背景擦除覆盖 WebView2");
});

test("Computer Use 悬浮预览固定深色，首帧主题脚本不改它", () => {
  const preview = runIndexHtmlHeadScripts("light", false, "#cu-pip");
  assert.equal(preview.classes.size, 0);
  assert.equal(preview.style.backgroundColor, undefined);
  assert.equal(runIndexHtmlHeadScripts("light", false, "#tray-panel").classes.has("light"), true);
});
