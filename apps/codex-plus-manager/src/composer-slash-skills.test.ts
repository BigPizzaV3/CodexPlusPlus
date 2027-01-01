import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import vm from "node:vm";

const composerSource = await readFile(
  new URL("../../../assets/inject/renderer-inject/96-composer-helpers.js", import.meta.url),
  "utf8",
);

interface FakeNode {
  nodeType: number;
  tagName?: string;
  id: string;
  textContent: string;
  style: Record<string, string>;
  attrs: Record<string, string>;
  children: FakeNode[];
  parentElement: FakeNode | null;
  isConnected: boolean;
  listeners: Map<string, Array<(event: any) => void>>;
  setAttribute(name: string, value: string): void;
  getAttribute(name: string): string | null;
  appendChild(child: FakeNode): FakeNode;
  remove(): void;
  contains(target: any): boolean;
  closest(selector: string): FakeNode | null;
  addEventListener(type: string, fn: (event: any) => void): void;
  getBoundingClientRect(): { left: number; top: number; bottom: number; width: number; height: number };
  focus(): void;
}

function createFakeElement(tag: string, attrs: Record<string, string> = {}): FakeNode {
  let text = "";
  const node: FakeNode = {
    nodeType: 1,
    tagName: tag.toUpperCase(),
    id: attrs.id || "",
    get textContent() { return text; },
    set textContent(value) {
      text = value;
      this.children.length = 0;
    },
    style: { cssText: "" },
    attrs: { ...attrs },
    children: [],
    parentElement: null,
    isConnected: false,
    listeners: new Map(),
    setAttribute(name: string, value: string) {
      this.attrs[name] = value;
      if (name === "id") this.id = value;
    },
    getAttribute(name: string) {
      return name in this.attrs ? this.attrs[name] : null;
    },
    appendChild(child: FakeNode) {
      child.parentElement = this;
      child.isConnected = this.isConnected;
      this.children.push(child);
      return child;
    },
    remove() {
      if (this.parentElement) {
        const idx = this.parentElement.children.indexOf(this);
        if (idx >= 0) this.parentElement.children.splice(idx, 1);
      }
      this.parentElement = null;
      this.isConnected = false;
    },
    contains(target: any): boolean {
      let cur = target;
      while (cur) {
        if (cur === this) return true;
        cur = cur.parentElement;
      }
      return false;
    },
    closest(selector: string): FakeNode | null {
      const parts = selector.split(",").map((s) => s.trim());
      let cur: FakeNode | null = this;
      while (cur) {
        for (const part of parts) {
          if (part === '[contenteditable="true"]' && cur.attrs.contenteditable === "true") return cur;
          if (part === "textarea" && cur.tagName === "TEXTAREA") return cur;
          if (part === "[data-codex-plus-ext]" && "data-codex-plus-ext" in cur.attrs) return cur;
          if (part === "#codex-plus-settings-overlay" && cur.id === "codex-plus-settings-overlay") return cur;
        }
        cur = cur.parentElement;
      }
      return null;
    },
    addEventListener(type: string, fn: (event: any) => void) {
      const list = this.listeners.get(type) || [];
      list.push(fn);
      this.listeners.set(type, list);
    },
    getBoundingClientRect() {
      if (this.id === "codex-plus-slash-skills-bar") {
        // 按每个按钮都换行的最坏情况估算，实际短名称可以共用一行。
        const rows = this.children.filter((child) => child.tagName === "BUTTON").length;
        const height = Math.min(rows ? 6 + rows * 28 : 12, parseFloat(this.style.maxHeight) || Infinity);
        return { left: 40, top: 0, bottom: height, width: 260, height };
      }
      return { left: 40, top: 400, bottom: 448, width: 500, height: 48 };
    },
    focus() {},
  };
  return node;
}

function createTextNode(text: string, parent: FakeNode): FakeNode {
  const node = createFakeElement("#text");
  node.nodeType = 3;
  node.textContent = text;
  node.parentElement = parent;
  node.isConnected = parent.isConnected;
  return node;
}

function createHarness(options: {
  postJson?: (path: string, body: any) => Promise<any>;
  backendSettings?: Record<string, any>;
} = {}) {
  const body = createFakeElement("body");
  body.isConnected = true;

  const docListeners = new Map<string, Array<(event: any) => void>>();
  const winListeners = new Map<string, Array<(event: any) => void>>();
  const timers: Array<() => void> = [];
  const mutationObservers: Array<{ callback: () => void }> = [];

  class FakeMutationObserver {
    callback: () => void;
    constructor(callback: () => void) {
      this.callback = callback;
      mutationObservers.push(this);
    }
    observe() {}
    disconnect() {}
  }

  let activeSelection: any = null;
  const documentObj: any = {
    body,
    activeElement: body,
    createElement: (tag: string) => createFakeElement(tag),
    getElementById(id: string): FakeNode | null {
      const walk = (node: FakeNode): FakeNode | null => {
        if (node.id === id) return node;
        for (const child of node.children) {
          const hit = walk(child);
          if (hit) return hit;
        }
        return null;
      };
      return walk(body);
    },
    addEventListener(type: string, fn: (event: any) => void) {
      const list = docListeners.get(type) || [];
      list.push(fn);
      docListeners.set(type, list);
    },
    execCommand() {
      return true;
    },
  };

  const historyObj = {
    pushState(_state: any, _title: string, url?: string) {
      if (url) windowObj.location.href = `http://localhost${url}`;
    },
    replaceState(_state: any, _title: string, url?: string) {
      if (url) windowObj.location.href = `http://localhost${url}`;
    },
  };

  const windowObj: any = {
    innerWidth: 1000,
    innerHeight: 800,
    location: { href: "http://localhost/threads/a" },
    history: historyObj,
    getSelection: () => activeSelection,
    addEventListener(type: string, fn: (event: any) => void) {
      const list = winListeners.get(type) || [];
      list.push(fn);
      winListeners.set(type, list);
    },
    setTimeout(fn: () => void) {
      timers.push(fn);
      return timers.length;
    },
  };

  const extensionListeners = new Map<string, Set<{ scriptKey: string; handler: (...args: any[]) => void }>>();
  const backendSettings: Record<string, any> = {
    enhancementsEnabled: true,
    codexAppSlashSkillsBar: true,
    ...(options.backendSettings || {}),
  };

  const context = vm.createContext({
    window: windowObj,
    document: documentObj,
    codexPlusBackendSettings: backendSettings,
    codexPlusExtensionListeners: extensionListeners,
    visibleElement: () => true,
    codexPlusComposerTarget: () => null,
    postJson: options.postJson || (async () => ({
      status: "ok",
      skills: [
        { id: "pdf", name: "PDF Helper", description: "Read PDFs" },
        { id: "review", name: "Code Review", description: "Review code" },
      ],
    })),
    Date,
    Math,
    String,
    Array,
    Set,
    Map,
    Promise,
    Error,
    MutationObserver: FakeMutationObserver,
  });

  vm.runInContext(composerSource, context, { filename: "96-composer-helpers.js" });

  const dispatchDoc = (type: string, event: any) => {
    for (const fn of docListeners.get(type) || []) fn(event);
  };
  const dispatchWin = (type: string, event: any) => {
    for (const fn of winListeners.get(type) || []) fn(event);
  };
  const emitExt = (event: string, ...args: any[]) => {
    for (const entry of extensionListeners.get(event) || []) entry.handler(...args);
  };
  const flushTimers = () => {
    while (timers.length) timers.shift()!();
  };

  return {
    window: windowObj,
    document: documentObj,
    body,
    backendSettings,
    setSelection(node: FakeNode | null, offset = 0) {
      activeSelection = node
        ? {
          rangeCount: 1, isCollapsed: true, anchorNode: node, anchorOffset: offset,
          setBaseAndExtent(from: FakeNode, start: number, to: FakeNode, end: number) {
            assert.equal(from, node);
            assert.equal(to, node);
            activeSelection.replacement = [start, end];
          },
        }
        : null;
    },
    dispatchDoc,
    dispatchWin,
    emitExt,
    flushTimers,
    triggerMutations() {
      for (const observer of mutationObservers) observer.callback();
    },
  };
}

const flushAsync = () => new Promise<void>((resolve) => setImmediate(resolve));

test("原生菜单在 aria-controls 已存在后挂载时，Skills 迁移到新滚动列表", async () => {
  const h = createHarness();
  const editor = createFakeElement("div", { contenteditable: "true", "aria-controls": "commands" });
  h.body.appendChild(editor);
  h.document.activeElement = editor;
  h.setSelection(createTextNode("/", editor), 1);
  h.dispatchDoc("input", { target: editor });
  await flushAsync();

  const bar = h.document.getElementById("codex-plus-slash-skills-bar");
  assert.ok(bar);
  assert.equal(bar.parentElement, h.body);

  const list = createFakeElement("div", { id: "commands", "data-mention-list-scroll-area": "" });
  h.body.appendChild(list);
  h.triggerMutations();
  await flushAsync();
  const inlineBar = h.document.getElementById("codex-plus-slash-skills-bar");
  assert.ok(inlineBar);
  assert.equal(inlineBar.parentElement, list);

  list.remove();
  const replacement = createFakeElement("div", { id: "commands", "data-mention-list-scroll-area": "" });
  h.body.appendChild(replacement);
  h.triggerMutations();
  await flushAsync();
  assert.equal(h.document.getElementById("codex-plus-slash-skills-bar")?.parentElement, replacement);
});

test("输入框贴底时 Skills 跟随原生 / 命令滚动，按下命令时保持列表布局", async () => {
  const h = createHarness();
  const editor = createFakeElement("div", { contenteditable: "true", "aria-controls": "commands" });
  editor.getBoundingClientRect = () => ({ left: 40, top: 730, bottom: 778, width: 500, height: 48 });
  h.body.appendChild(editor);
  const list = createFakeElement("div", { id: "commands", "data-mention-list-scroll-area": "" });
  list.getBoundingClientRect = () => ({ left: 40, top: 222, bottom: 722, width: 500, height: 500 });
  h.body.appendChild(list);
  const commands = list.appendChild(createFakeElement("div"));
  const status = commands.appendChild(createFakeElement("div", { role: "option" }));
  h.document.activeElement = editor;
  h.setSelection(createTextNode("/", editor), 1);
  h.dispatchDoc("input", { target: editor });
  await flushAsync();

  const bar = h.document.getElementById("codex-plus-slash-skills-bar");
  assert.ok(bar);
  assert.equal(list.children[0], commands);
  assert.ok(list.children[1] === bar, "Skills 应在原生列表末尾随命令滚动");
  assert.doesNotMatch(bar.style.cssText, /position:fixed/);
  assert.notEqual(bar.style.position, "fixed");
  h.dispatchWin("pointerdown", { target: list });
  assert.ok(list.contains(bar));
  h.dispatchWin("pointerdown", { target: status });
  assert.ok(list.contains(bar), "不能在原生命令收到 click 前移除 Skills");
  h.document.activeElement = status;
  h.dispatchDoc("focusout", { target: editor });
  h.dispatchDoc("focusin", { target: status });
  h.flushTimers();
  assert.ok(list.contains(bar), "焦点移入原生命令时列表也应保持原位");
  h.setSelection(null);
  h.dispatchDoc("input", { target: editor });
  assert.ok(!list.contains(bar));
});

test("输入框上下都放不下一行 Skills 时不留空条", async () => {
  const h = createHarness();
  h.window.innerHeight = 108;
  const editor = createFakeElement("div", { contenteditable: "true" });
  editor.getBoundingClientRect = () => ({ left: 40, top: 30, bottom: 78, width: 260, height: 48 });
  h.body.appendChild(editor);
  h.document.activeElement = editor;
  h.setSelection(createTextNode("/", editor), 1);
  h.dispatchDoc("input", { target: editor });
  await flushAsync();
  assert.ok(!h.document.getElementById("codex-plus-slash-skills-bar"));
});

test("没有原生菜单时按当前 Skills 候选换行后的高度选择上下位置", async () => {
  const h = createHarness();
  const editor = createFakeElement("div", { contenteditable: "true" });
  editor.getBoundingClientRect = () => ({ left: 40, top: 687, bottom: 735, width: 260, height: 48 });
  h.body.appendChild(editor);
  h.document.activeElement = editor;
  const text = createTextNode("/", editor);
  for (const query of ["/", "/p", "/"]) {
    text.textContent = query;
    h.setSelection(text, query.length);
    h.dispatchDoc("input", { target: editor });
    await flushAsync();
    const bar = h.document.getElementById("codex-plus-slash-skills-bar");
    assert.equal(bar.style.top, query === "/" ? "auto" : "743px");
    assert.equal(bar.style.bottom, query === "/" ? "121px" : "auto");
  }
});

test("输入框上下都放不下 Skills 时在空间较大的一侧滚动并保留窗口边距", async () => {
  for (const top of [60, 72]) {
    const h = createHarness();
    h.window.innerHeight = 180;
    const editor = createFakeElement("div", { contenteditable: "true" });
    editor.getBoundingClientRect = () => ({ left: 40, top, bottom: top + 48, width: 260, height: 48 });
    h.body.appendChild(editor);
    h.document.activeElement = editor;
    h.setSelection(createTextNode("/", editor), 1);
    h.dispatchDoc("input", { target: editor });
    await flushAsync();
    const bar = h.document.getElementById("codex-plus-slash-skills-bar");
    assert.equal(bar.style.top, top === 60 ? "116px" : "auto");
    assert.equal(bar.style.bottom, top === 60 ? "auto" : "116px");
    assert.equal(bar.style.maxHeight, "52px");
    assert.equal(bar.style.overflowY, "auto");
  }
});

test("选择 Skills 时只替换生成候选的斜杠词，移动光标或换词后保留正文", async () => {
  for (const stage of ["same", "moved", "repeated", "replaced", "redrawn"]) {
    const h = createHarness();
    const editor = createFakeElement("div", { contenteditable: "true" });
    h.body.appendChild(editor);
    const text = createTextNode("keep /p this /p", editor);
    h.document.activeElement = editor;
    h.setSelection(text, text.textContent.length);
    h.dispatchDoc("input", { target: editor });
    await flushAsync();
    const bar = h.document.getElementById("codex-plus-slash-skills-bar");
    const button = bar.children.find((node: FakeNode) => node.tagName === "BUTTON");
    if (stage === "moved") h.setSelection(text, 4);
    if (stage === "repeated") h.setSelection(text, 7);
    if (stage === "replaced") text.textContent = "keep /p this /r";
    if (stage === "redrawn") h.setSelection(createTextNode(text.textContent, editor), text.textContent.length);
    const before = text.textContent;
    h.document.execCommand = (command: string, _ui: boolean, value: string) => {
      assert.equal(command, "insertText");
      const [start, end] = h.window.getSelection().replacement;
      text.textContent = text.textContent.slice(0, start) + value + text.textContent.slice(end);
      return true;
    };
    button.listeners.get("mousedown")[0]({ preventDefault() {} });
    assert.equal(text.textContent, stage === "same" ? "keep /p this $pdf " : before, stage);
    assert.equal(h.document.getElementById("codex-plus-slash-skills-bar"), null);
  }
});

test("非聊天文本框的增强快捷键由原页面处理，内容不提交", async () => {
  const routes: string[] = [];
  const h = createHarness({ postJson: async (route) => { routes.push(route); } });
  const field = createFakeElement("textarea");
  h.body.appendChild(field);
  h.document.activeElement = field;
  let prevented = false;
  h.dispatchWin("keydown", {
    key: "e", ctrlKey: true, shiftKey: true, target: field,
    preventDefault() { prevented = true; }, stopPropagation() {},
  });
  await flushAsync();
  assert.equal(prevented, false);
  assert.deepEqual(routes, []);
});

test("closing codexAppSlashSkillsBar blocks slash popup and hides an open bar immediately", async () => {
  const h = createHarness();
  const editor = createFakeElement("div", { contenteditable: "true" });
  h.body.appendChild(editor);
  const textNode = createTextNode("/p", editor);
  h.document.activeElement = editor;
  h.setSelection(textNode, 2);

  h.dispatchDoc("input", { target: editor });
  await flushAsync();
  assert.ok(h.document.getElementById("codex-plus-slash-skills-bar"), "slash bar opens when setting is enabled");

  // 关掉独立开关并派发 settings/changed：当前已打开的浮条立刻收起。
  h.backendSettings.codexAppSlashSkillsBar = false;
  h.emitExt("settings/changed", { key: "codexAppSlashSkillsBar", value: false, persisted: false });
  assert.equal(h.document.getElementById("codex-plus-slash-skills-bar"), null);

  // 关闭状态下再次输入 /，不再弹出。
  h.dispatchDoc("input", { target: editor });
  await flushAsync();
  assert.equal(h.document.getElementById("codex-plus-slash-skills-bar"), null);
});

test("switching threads via history.pushState or focusing another composer hides slash bar immediately", async () => {
  const h = createHarness();
  const editorA = createFakeElement("div", { contenteditable: "true" });
  const editorB = createFakeElement("div", { contenteditable: "true" });
  h.body.appendChild(editorA);
  h.body.appendChild(editorB);

  const textA = createTextNode("/", editorA);
  h.document.activeElement = editorA;
  h.setSelection(textA, 1);

  h.dispatchDoc("input", { target: editorA });
  await flushAsync();
  assert.ok(h.document.getElementById("codex-plus-slash-skills-bar"));

  // 切到会话 B（即使自动聚焦了会话 B 的输入框），浮条也必须立刻收起。
  h.window.history.pushState({}, "", "/threads/b");
  assert.equal(h.document.getElementById("codex-plus-slash-skills-bar"), null);

  // 再次在会话 B 弹出后，焦点切回另一个输入框（focusin + focusout），浮条同样收起。
  const textB = createTextNode("/r", editorB);
  h.document.activeElement = editorB;
  h.setSelection(textB, 2);
  h.dispatchDoc("input", { target: editorB });
  await flushAsync();
  assert.ok(h.document.getElementById("codex-plus-slash-skills-bar"));

  h.document.activeElement = editorA;
  h.dispatchDoc("focusin", { target: editorA });
  assert.equal(h.document.getElementById("codex-plus-slash-skills-bar"), null);

  // 聚焦同一个输入框但切走了光标（不再以 / 结尾），focusout 回调也要收起。
  h.document.activeElement = editorB;
  h.setSelection(textB, 2);
  h.dispatchDoc("input", { target: editorB });
  await flushAsync();
  assert.ok(h.document.getElementById("codex-plus-slash-skills-bar"));
  textB.textContent = "hello";
  h.setSelection(textB, 5);
  h.dispatchDoc("focusout", { target: editorB });
  h.flushTimers();
  assert.equal(h.document.getElementById("codex-plus-slash-skills-bar"), null);
});

test("stale async /skills/quick-list response after session switch does not resurrect the slash bar", async () => {
  let resolveSkills!: (value: any) => void;
  const h = createHarness({
    postJson: () => new Promise((resolve) => {
      resolveSkills = resolve;
    }),
  });
  const editorA = createFakeElement("div", { contenteditable: "true" });
  h.body.appendChild(editorA);
  const textA = createTextNode("/", editorA);
  h.document.activeElement = editorA;
  h.setSelection(textA, 1);

  h.dispatchDoc("input", { target: editorA });
  // 列表还在请求中时切走会话。
  h.emitExt("sessionContext/changed");
  h.window.history.pushState({}, "", "/threads/b");

  // 迟到的旧响应回来后不能把浮条重新画出来。
  resolveSkills({
    status: "ok",
    skills: [{ id: "pdf", name: "PDF Helper", description: "Read PDFs" }],
  });
  await flushAsync();
  assert.equal(h.document.getElementById("codex-plus-slash-skills-bar"), null);
});
