import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../../../assets/inject/renderer-inject/96-project-picker.js", import.meta.url), "utf8");

function fixture(windows = true) {
  const host = {};
  const local = { textContent: "在此电脑上添加文件夹", parentElement: host };
  const add = { textContent: "添加", className: "native", parentElement: host, after: (node: any) => { fallback = node; } };
  const submit = { type: "submit", textContent: "创建项目" };
  let fallback: any;
  let resolve!: (value: any) => void;
  const messages: any[] = [];
  const calls: unknown[] = [];
  const dialog = {
    isConnected: true,
    querySelector: (sel: string) => sel.startsWith("input") ? { getAttribute: () => "项目名称" } : fallback,
    querySelectorAll: () => [local, add, submit],
  };
  const context = vm.createContext({
    codexPlusIsWindowsPlatform: windows, codexPlusRuntimeGeneration: 1, codexPlusInjectionStillCurrent: () => true,
    document: { querySelectorAll: () => [dialog], createElement: () => ({
      dataset: {}, isConnected: true, parentElement: host,
      addEventListener(name: string, fn: any) { (this as any)[name] = fn; },
      remove() { fallback = null; },
    }) },
    window: { dispatchEvent: (e: any) => messages.push(e.data) }, location: { origin: "app://-" },
    MessageEvent: class { data: unknown; constructor(_: string, init: any) { this.data = init.data; } },
    postJson(route: string, args: any) {
      calls.push([route, args.action]);
      return new Promise(done => { resolve = done; });
    },
    setTimeout: () => {}, showToast: () => {},
  });
  vm.runInContext(source, context);
  const scan = () => { context.installCodexPlusProjectFolderPicker(); return fallback; };
  const click = (isTrusted = true) => fallback.click({ isTrusted, preventDefault() {}, stopPropagation() {} });
  return { scan, click, calls, dialog, local, messages, reply: (picked: any) => resolve({ status: "ok", picked }) };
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
