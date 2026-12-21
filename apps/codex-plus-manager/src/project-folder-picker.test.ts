import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../../../assets/inject/renderer-inject/96-project-picker.js", import.meta.url), "utf8");

function fixture(windows = true) {
  const host = {};
  const local = { textContent: "在此电脑上添加文件夹", parentElement: host };
  const input = { getAttribute: () => "项目名称" };
  let add = { textContent: "添加", className: "native", parentElement: host, after: (node: any) => { fallback = node; } };
  const submit = { type: "submit", textContent: "创建项目" };
  let fallback: any;
  let resolve!: (value: any) => void;
  const messages: any[] = [];
  const calls: unknown[] = [];
  const dialog = {
    isConnected: true,
    querySelector: (sel: string) => sel.startsWith("input") ? input : fallback,
    querySelectorAll: () => [local, add, submit],
    toggleAttribute: () => {},
  };
  const listeners = new Map<string, Set<(event: any) => void>>();
  const timers = new Map<number, () => void>();
  let id = 0;
  const emit = (name: string, event: any) => { for (const listener of [...listeners.get(name) || []]) listener(event); };
  const win = {
    addEventListener(name: string, listener: (event: any) => void) {
      if (!listeners.has(name)) listeners.set(name, new Set());
      listeners.get(name)!.add(listener);
    },
    removeEventListener(name: string, listener: (event: any) => void) { listeners.get(name)?.delete(listener); },
    dispatchEvent: (e: any) => { messages.push(e.data); emit("message", e); },
  };
  const context = vm.createContext({
    codexPlusIsWindowsPlatform: windows, codexPlusRuntimeGeneration: 1, codexPlusInjectionStillCurrent: () => true,
    document: { querySelectorAll: () => [dialog], createElement: () => ({
      dataset: {}, isConnected: true, parentElement: host,
      addEventListener(name: string, fn: any) { (this as any)[name] = fn; },
      remove() { fallback = null; },
    }) },
    window: win, location: { origin: "app://-" },
    MessageEvent: class { constructor(_: string, init: any) { Object.assign(this, init); } },
    postJson(route: string, args: any) {
      calls.push([route, args.action]);
      return new Promise(done => { resolve = done; });
    },
    setTimeout: (callback: () => void) => { timers.set(++id, callback); return id; },
    clearTimeout: (key: number) => timers.delete(key), showToast: () => {},
  });
  vm.runInContext(source, context);
  const scan = () => { context.installCodexPlusProjectFolderPicker(); return fallback; };
  const click = (isTrusted = true) => fallback.click({ isTrusted, preventDefault() {}, stopPropagation() {} });
  return { scan, click, calls, dialog, local, messages, reply: (picked: any) => resolve({ status: "ok", picked }),
    replaceButton() { add = { ...add }; fallback?.remove(); },
    nativeClick(trusted = true) {
      emit("click", { isTrusted: trusted, target: { closest: (sel: string) => sel === "button" ? add : dialog } });
    },
    picked(root: string, origin = "app://-", source: object = win) {
      emit("message", { origin, source, data: { type: "workspace-root-option-picked", root } });
    },
    tick() { for (const [key, run] of [...timers]) { timers.delete(key); run(); } },
    watching() { return listeners.get("message")?.size || 0; },
    cleanup() { (win as any).__codexPlusProjectPickerCleanup?.(); },
  };
}

test("仅向 Windows 本机新建项目表单回填用户实际选择的目录，仍需原生确认", async () => {
  assert.equal(fixture(false).scan(), undefined);
  const f = fixture();
  const node = f.scan();
  assert.equal(node.className, "native");
  assert.equal(f.scan(), node);
  assert.equal(node.dataset.codexPlusExt, "project-picker");
  await f.click(false);
  assert.equal(f.calls.length, 0);
  const pending = f.click();
  await f.click();
  assert.deepEqual(f.calls, [["/task-board", "pickLocalFolder"]]);
  f.reply("D:\\代码\\项目 A");
  await pending;
  assert.deepEqual(JSON.parse(JSON.stringify(f.messages)), [{ type: "workspace-root-option-picked", root: "D:\\代码\\项目 A" }]);
  f.local.textContent = "在远程电脑上添加文件夹";
  assert.equal(f.scan(), null);
});

test("取消、非路径、切到远程或表单已关闭时均不转发目录", async () => {
  for (const state of ["cancel", "relative", "bad", "remote", "closed"]) {
    const f = fixture();
    f.scan();
    const pending = f.click();
    if (state === "closed") f.dialog.isConnected = false;
    if (state === "remote") f.local.textContent = "SSH";
    f.reply(state === "cancel" ? null : state === "relative" ? "relative" : state === "bad" ? "C:/a\nb" : "D:\\local");
    await pending;
    assert.equal(f.messages.length, 0, state);
  }
});

test("原生按钮重建后接回系统选择器结果，重建期间不能重复打开 (#3795)", async () => {
  const f = fixture();
  f.scan();
  const pending = f.click();
  f.replaceButton();
  const replacement = f.scan();
  assert.equal(replacement.disabled, true);
  await f.click();
  assert.equal(f.calls.length, 1);
  f.reply("D:\\数据\\示例");
  await pending;
  assert.equal(f.messages[0]?.root, "D:\\数据\\示例");
  assert.equal(replacement.disabled, false);
});

test("原生选择消息仅在同一空表单漏接时补发一次，保留多选和顺序 (#3795)", () => {
  const f = fixture();
  f.scan(); f.nativeClick();
  for (const root of ["C:/one", "D:\\二", "C:/one"]) f.picked(root);
  assert.equal(f.messages.length, 0);
  f.tick(); f.tick();
  assert.deepEqual(f.messages.map((m) => m.root), ["C:/one", "D:\\二"]);
  assert.equal(f.watching(), 0);
  assert.equal(f.calls.length, 0);
});

test("已回填、切换表单、跨窗口、取消、超时及热注入均不重放本机目录 (#3795)", () => {
  for (const mode of ["handled", "closed", "remote", "input", "origin", "source", "cancel", "expired", "script", "reload", "device", "wsl"]) {
    const f = fixture();
    f.scan(); f.nativeClick(mode !== "script");
    if (mode === "expired") f.tick();
    if (mode === "origin") f.picked("C:/path", "https://untrusted.invalid");
    else if (mode === "source") f.picked("C:/path", "app://-", {});
    else if (mode === "device") f.picked("\\\\.\\pipe\\bad");
    else if (mode === "wsl") f.picked("\\\\wsl.localhost\\Ubuntu\\home");
    else if (mode !== "cancel") f.picked("C:/path");
    if (mode === "handled") f.local.textContent = "";
    if (mode === "closed") f.dialog.isConnected = false;
    if (mode === "remote") f.local.textContent = "SSH";
    if (mode === "input") f.dialog.querySelector = () => ({ getAttribute: () => "项目名称" });
    if (mode === "reload") f.cleanup();
    f.tick(); f.tick();
    assert.equal(f.messages.length, 0, mode);
    assert.equal(f.watching(), 0, mode);
  }
});
