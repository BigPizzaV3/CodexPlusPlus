import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import vm from "node:vm";

const read = (name: string) => readFile(new URL(`../../../assets/inject/renderer-inject/${name}.js`, import.meta.url), "utf8");
const [market, host, shell, helpers] = await Promise.all([
  read("60-plugin-marketplace"), read("92-extension-host"), read("96-shell-command"), read("96-composer-helpers"),
]);
const code = [
  market.slice(market.indexOf("  function isClientNewThreadId"), market.indexOf("  if (window.__CODEX_PLUS_TEST_SESSION_REF__")),
  host.slice(host.indexOf("  function codexPlusComposerTarget"), host.indexOf("  function hideCodexPlusCommandHints")),
  helpers.slice(0, helpers.indexOf("  async function codexPlusLoadQuickSkills")),
  shell,
].join("\n");
const first = "10000000-1000-4000-8000-100000000001";
const second = "20000000-1000-4000-8000-200000000002";
const tick = () => new Promise<void>(resolve => setImmediate(resolve));

function fixture() {
  function composer(id: string) {
    const marker = {
      id,
      getAttribute: (name: string): string | null => name === "data-above-composer-conversation-id" ? marker.id : null,
      closest: () => root,
    };
    const root = {
      host: "local",
      getAttribute: (name: string): string | null => name === "data-host-id" ? root.host : null,
      querySelectorAll: () => [marker],
    };
    const editor = {
      isConnected: true, innerText: "!fixture", textContent: "", focusCount: 0, inputCount: 0,
      focus() { this.focusCount++; },
      dispatchEvent(event: Event) { if (event.type === "input") this.inputCount++; },
      closest: (selector: string) => selector === "[data-codex-composer-root]" ? root : selector.includes(".ProseMirror") ? editor : null,
      contains: () => false,
    };
    return { marker, root, editor };
  }
  const a = composer(first);
  const b = composer(second);
  const calls: string[] = [];
  const commands: string[] = [];
  const copied: string[] = [];
  let enhancements = 0;
  let onAction: (() => Promise<void>) | undefined;
  let confirm!: (answer: { value: string }) => void;
  let subscribe!: (handle: { [Symbol.dispose](): void }) => void;
  let deliver!: (result: { status: string; enhanced: string }) => void;
  let dispose!: () => void;
  let keydown!: (event: object) => void;
  let released = 0;
  const timers = new Set<() => void>();
  const client = {
    host: "local",
    async getHostId() { return this.host; },
    subscribe: () => new Promise(resolve => { subscribe = resolve; }),
    async sendRequest(method: string, params: { threadId: string }) {
      calls.push(`${method}:${params.threadId}`);
      if (client.fail) throw Error("模拟提交失败");
    },
    fail: false,
  };
  const document = {
    querySelectorAll: () => [a.marker, b.marker],
    activeElement: b.editor,
    execCommand: (name: string) => commands.push(name),
  };
  const context = vm.createContext({
    window: { location: { pathname: `/local/${first}`, href: `app://local/local/${first}` } },
    document, Symbol, Event, isExtensionUiNode: () => false, visibleElement: () => true,
    sessionRows: () => [], codexPlusCurrentSessionId: () => first,
    setTimeout: (fn: () => void) => { timers.add(fn); return fn; },
    clearTimeout: (fn: () => void) => timers.delete(fn),
    codexPlusAppServerClient: async () => client,
    showToast: (_text: string, options?: { onAction?: () => Promise<void> }) => { onAction = options?.onAction; },
    postJson: () => new Promise(resolve => { enhancements++; deliver = resolve; }),
    navigator: { clipboard: { writeText: async (text: string) => { copied.push(text); } } },
  });
  vm.runInContext(code, context);
  context.codexPlusShellCommandExtension({
    registerSlot: () => ({ refresh() {} }),
    ask: () => new Promise(resolve => { confirm = resolve; }),
    on: (_type: string, handler: () => void) => { dispose = handler; },
    listen: (_win: unknown, _type: string, handler: (event: object) => void) => { keydown = handler; },
  });
  return {
    a, b, client, calls, commands, copied, document, timers,
    dispose: () => dispose(),
    submit: () => keydown({ target: b.editor, key: "Enter", preventDefault() {}, stopImmediatePropagation() {} }),
    confirm: () => confirm({ value: "run" }),
    subscribed: () => subscribe({ [Symbol.dispose]() { released++; } }),
    released: () => released,
    enhance: () => context.codexPlusEnhanceCurrentComposerPrompt(b.editor),
    enhancements: () => enhancements,
    deliver: () => deliver({ status: "ok", enhanced: "增强文本" }),
    copy: () => onAction?.(),
  };
}

test("! 命令只提交到事件所在的本地输入框，卸载释放一次", async () => {
  const f = fixture();
  f.submit();
  f.submit();
  f.confirm();
  await tick();
  f.subscribed();
  await tick();
  assert.deepEqual(f.calls, [`thread/shellCommand:${second}`]);
  assert.deepEqual(f.commands, ["selectAll", "delete"]);
  f.dispose();
  assert.equal(f.released(), 1);
  assert.equal(f.timers.size, 0);
});

test("! 命令遇到不明主机、切换会话、输入变化或订阅迟到时保留输入", async () => {
  for (const step of ["unknown", "remote", "confirm", "switched", "changed", "client", "dispose", "timeout", "rejected"]) {
    const f = fixture();
    if (step === "unknown") f.b.root.host = "";
    if (step === "remote") f.b.root.host = "remote";
    f.submit();
    if (step !== "unknown" && step !== "remote") {
      if (step === "confirm") f.b.marker.id = first;
      f.confirm();
      await tick();
      if (step !== "confirm") {
        if (step === "switched") f.b.marker.id = first;
        if (step === "changed") f.b.editor.innerText += " more";
        if (step === "client") f.client.host = "remote";
        if (step === "dispose") f.dispose();
        if (step === "timeout") f.timers.forEach(fn => fn());
        if (step === "rejected") f.client.fail = true;
        f.subscribed();
        await tick();
        assert.equal(f.released(), 1, step);
      }
    }
    assert.equal(f.timers.size, 0, step);
    assert.equal(f.calls.length, step === "rejected" ? 1 : 0, step);
    assert.deepEqual(f.commands, [], step);
  }
});

test("提示词增强保留原会话、焦点和原文时正常回填", async () => {
  const f = fixture();
  const pending = f.enhance();
  f.deliver();
  await pending;
  assert.equal(f.b.editor.textContent, "增强文本");
  assert.equal(f.b.editor.inputCount, 1);
  assert.equal(f.a.editor.inputCount, 0);
  assert.deepEqual(f.copied, []);
});

test("提示词增强请求前确认会话和主机", async () => {
  for (const step of ["host", "thread", "focus", "detached"]) {
    const f = fixture();
    if (step === "host") f.b.root.host = "";
    if (step === "thread") f.b.marker.id = "";
    if (step === "focus") f.document.activeElement = f.a.editor;
    if (step === "detached") f.b.editor.isConnected = false;
    await f.enhance();
    assert.equal(f.enhancements(), 0, step);
  }
});

test("提示词增强回填前检查原文、焦点、输入框和会话，过期结果可选择复制", async () => {
  for (const step of ["changed", "focus", "detached", "switched"]) {
    const f = fixture();
    const pending = f.enhance();
    if (step === "changed") f.b.editor.innerText += " ";
    if (step === "focus") f.document.activeElement = f.a.editor;
    if (step === "detached") f.b.editor.isConnected = false;
    if (step === "switched") f.b.marker.id = first;
    f.deliver();
    await pending;
    assert.equal(f.b.editor.focusCount, 0, step);
    assert.deepEqual(f.copied, []);
    await f.copy();
    assert.deepEqual(f.copied, ["增强文本"]);
  }
});
