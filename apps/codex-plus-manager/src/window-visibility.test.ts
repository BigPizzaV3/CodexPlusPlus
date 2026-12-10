/** 窗口隐藏到托盘后的可见性联动测试（#3623）。 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";

const source = ts.transpileModule(readFileSync(new URL("./window-visibility.ts", import.meta.url), "utf8"), {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
}).outputText;

function harness() {
  const docListeners = new Set<() => void>();
  const eventListeners = new Map<string, (event: { payload: unknown }) => void>();
  const document = {
    visibilityState: "visible",
    addEventListener: (_name: string, listener: () => void) => docListeners.add(listener),
    removeEventListener: (_name: string, listener: () => void) => docListeners.delete(listener),
  };
  const exports: Record<string, any> = {};
  vm.runInNewContext(source, {
    exports,
    document,
    require: (name: string) => {
      if (name === "@tauri-apps/api/core") return { isTauri: () => true };
      if (name === "@tauri-apps/api/event") return {
        listen: (eventName: string, cb: (event: { payload: unknown }) => void) => {
          eventListeners.set(eventName, cb);
          return Promise.resolve(() => eventListeners.delete(eventName));
        },
      };
      assert.fail(name);
    },
  });
  return {
    mod: exports,
    setDocVisible: (visible: boolean) => {
      document.visibilityState = visible ? "visible" : "hidden";
      for (const listener of docListeners) listener();
    },
    emitHostVisibility: (visible: boolean) => {
      eventListeners.get(exports.WINDOW_VISIBILITY_EVENT)?.({ payload: visible });
    },
  };
}

test("Windows 隐藏到托盘即使 document.visibilityState 仍为 visible，宿主事件也能立刻置为不可见并去重通知", () => {
  const { mod, setDocVisible, emitHostVisibility } = harness();
  const seen: boolean[] = [];
  const unsub = mod.subscribeWindowVisibility((visible: boolean) => seen.push(visible));
  assert.equal(mod.isWindowVisible(), true);

  // 宿主发出 hide，即便 document.visibilityState 没变也立刻不可见
  emitHostVisibility(false);
  assert.equal(mod.isWindowVisible(), false);
  assert.deepEqual(seen, [false]);

  // 随后 WebView2 补发 visibilitychange=hidden，不重复通知
  setDocVisible(false);
  assert.deepEqual(seen, [false]);

  // 宿主 show 但 document 仍 hidden 时不提前唤醒
  emitHostVisibility(true);
  assert.equal(mod.isWindowVisible(), false);
  assert.deepEqual(seen, [false]);

  // document 也恢复 visible 时通知一次 true
  setDocVisible(true);
  assert.equal(mod.isWindowVisible(), true);
  assert.deepEqual(seen, [false, true]);
  unsub();
});

test("Rust 宿主在隐藏与显示主窗口和托盘面板时同步底层 WebView 可见性并发出事件（#3623）", () => {
  const libRs = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  const trayRs = readFileSync(new URL("../src-tauri/src/tray_panel.rs", import.meta.url), "utf8");
  const hubShared = readFileSync(new URL("./hub-shared.tsx", import.meta.url), "utf8");
  assert.match(libRs, /WINDOW_VISIBILITY_EVENT: &str = "codex-plus-window-visibility"/);
  assert.match(libRs, /webview\.hide\(\)/);
  assert.match(libRs, /webview\.show\(\)/);
  assert.match(libRs, /sync_webview_visibility\(&close_event_window, false\)/);
  assert.match(libRs, /sync_webview_visibility\(&window, true\)/);
  assert.match(trayRs, /sync_webview_visibility\(window, false\)/);
  assert.match(trayRs, /sync_webview_visibility\(&window, true\)/);
  assert.match(hubShared, /usePolling\(load, USAGE_REFRESH_MS\)/, "首页今日用量轮询必须受窗口可见性控制");
});
