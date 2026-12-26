import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const bundle = readFileSync(new URL("../../../assets/inject/renderer-inject.js", import.meta.url), "utf8");
const fragment = readFileSync(new URL("../../../assets/inject/renderer-inject/85-side-chat-save.js", import.meta.url), "utf8");
const start = bundle.indexOf(fragment);
assert.notEqual(start, -1, "组装脚本必须包含当前旁支保存分片");
const source = bundle.slice(start, start + fragment.length);

test("manager and in-app toggles share the persisted setting and obey the master switch", async () => {
  const style = readFileSync(new URL("../../../assets/inject/renderer-inject/10-style.js", import.meta.url), "utf8");
  const writes: any[] = [];
  const context: any = { window: {}, codexPlusBackendSettings: {}, conversationViewDefaultWidth: 900,
    codexPlusSettingsKey: "settings", localStorage: { getItem: () => '{"sideChatSave":true}', setItem: () => assert.fail("must use backend") },
    setBackendSetting: async (key: string, value: any) => { writes.push([key, value]); }, loadBackendSettings() {},
  };
  const start = style.indexOf("  function defaultCodexPlusSettings()");
  const setter = style.indexOf("  function setCodexPlusSetting(");
  vm.runInNewContext(style.slice(start, style.indexOf("  // Dream skin runtime", start))
    + style.slice(setter, style.indexOf("  function syncStepwisePanel(", setter)), context);
  assert.equal(context.defaultCodexPlusSettings().sideChatSave, false);
  context.codexPlusBackendSettings = { codexAppSideChatSave: false };
  assert.equal(context.codexPlusSettings().sideChatSave, false);
  context.codexPlusBackendSettings = { codexAppSideChatSave: true };
  assert.equal(context.codexPlusSettings().sideChatSave, true);
  context.codexPlusBackendSettings.enhancementsEnabled = false;
  assert.equal(context.codexPlusSettings().sideChatSave, false);
  context.setCodexPlusSetting("sideChatSave", false);
  await Promise.resolve();
  assert.deepEqual(writes, [["codexAppSideChatSave", false]]);
});

function harness(options: { source?: string; post?: (path: string, body: any) => Promise<any> } = {}) {
  const calls: any[] = [];
  const context: any = { window: { __CODEX_PLUS_TEST_SIDE_CHAT__: true }, WeakRef, Map, Set, Date, JSON,
    crypto: { randomUUID: () => "22222222-2222-4222-8222-222222222222" },
    codexPlusSettings: () => ({ sideChatSave: true }), registerCodexPlusExtensionSelector() {},
    postJson: async (path: string, body: any) => { calls.push({ path, body }); return options.post?.(path, body) ?? { status: "ok", source_id: body.source_id, content: options.source || "" }; },
    document: { querySelectorAll: () => [] },
    showToast: (...args: any[]) => calls.push({ toast: args }),
    loadOptionalCodexAppModule: async () => ({}),
    refreshRecentConversationsForHost: async () => true,
    codexServiceTierDispatcherFromModule: () => null,
  };
  vm.runInNewContext(source, context);
  return { api: context.window.__codexPlusSideChatTest, calls, context };
}

function conversation() {
  return { id: "side", hostId: "local", ephemeral: true, sideConversation: true, forkedFromId: "parent", createdAt: 2000,
    requests: [], turns: [{ turnId: "t1", status: "completed", items: [{ id: "u1", type: "userMessage", content: [{ type: "text", text: "hello" }] }] }] };
}

test("save mounts only on the native tab header, not its controller or content panel", () => {
  const { api, context } = harness();
  const close = {};
  const header = { querySelector: (selector: string) =>
    selector === ':scope > [data-app-shell-tab-close-button]' || selector === 'button[aria-label]' ? close : null };
  const controller = { querySelector: (selector: string) =>
    selector === '[data-tab-id^="sidechat:"]' ? header : selector === 'button[aria-label]' ? close : null };
  // 内容区有菜单按钮；错误挂载的保存按钮也有 aria-label，不能据此认成标签头。
  const panel = { querySelector: (selector: string) =>
    selector === 'button[aria-label]' || selector.includes('side-chat-save') ? {} : null };
  context.document.querySelectorAll = () => [controller, header, panel];
  const tabs = api.tabs();
  assert.equal(tabs.length, 1);
  assert.equal(tabs[0], header);
});

test("saving keeps its text and exactly one spinner across repeated scans", async () => {
  const { api, context } = harness();
  const children: any[] = [], attributes = new Map<string, string>();
  let label = "";
  const button: any = {
    dataset: {},
    get textContent() { return label; },
    set textContent(value: string) { label = value; children.length = 0; },
    getAttribute: (key: string) => attributes.get(key),
    setAttribute: (key: string, value: string) => attributes.set(key, value),
    removeAttribute: (key: string) => attributes.delete(key),
    appendChild: (child: any) => children.push(child),
  };
  const tab = { getAttribute: () => "sidechat:side", querySelector: (selector: string) =>
    selector.includes("side-chat-save") ? button : selector === ':scope > [data-app-shell-tab-close-button]' ? {} : null };
  context.document.querySelectorAll = () => [tab];
  context.document.createElement = () => ({ setAttribute() {} });
  const manager = { requestClient: {}, getConversation: () => conversation() };
  api.state.manager = new WeakRef(manager);
  const entry = { busy: true };
  api.state.entries.set("side", entry);
  for (let scan = 0; scan < 3; scan++) {
    api.refresh();
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(button.textContent, "保存中");
    assert.equal(children.length, 1);
    assert.equal(children[0].className, "codex-plus-side-chat-save-spinner");
    assert.equal(button.disabled, true);
  }
  entry.busy = false;
  api.refresh();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(button.textContent, "保存");
  assert.equal(children.length, 0);
  assert.equal(button.disabled, false);
});

test("captures parent history before creating the side, without adding later parent changes", async () => {
  const reference = { byte_length: 160000000, sha256: "captured-prefix", last_turn_id: "t0" };
  const { api, calls } = harness({ post: async () => ({ status: "ok", source_id: "parent", source_ref: reference }) });
  let sends = 0;
  const result = await api.send({ hostId: "local" }, "thread/fork", { threadId: "parent", ephemeral: true, lastTurnId: "t0" }, async () => {
    sends++; assert.equal(calls[0].path, "/side-chat/source"); return { thread: { id: "side" } };
  });
  assert.equal(result.thread.id, "side");
  assert.equal(sends, 1);
  assert.deepEqual(api.state.entries.get("side").source.source_ref, reference);
  assert.equal(api.state.entries.get("side").source.content, undefined);
  assert.equal(calls[0].body.last_turn_id, "t0");
});

test("source capture failure keeps native creation working and blocks an inaccurate save", async () => {
  const { api } = harness({ post: async () => { throw Error("source unavailable"); } });
  await api.send({ hostId: "local" }, "thread/fork", { threadId: "parent", ephemeral: true }, async () => ({ thread: { id: "side" } }));
  await assert.rejects(api.source(conversation(), api.state.entries.get("side")), /source unavailable/);
});

test("slow or hung source capture times out instead of blocking native thread/fork (#3615)", async () => {
  const { api, context } = harness({ post: () => new Promise(() => {}) });
  let cleared = false;
  context.setTimeout = (fn: () => void) => { queueMicrotask(fn); return 42; };
  context.clearTimeout = () => { cleared = true; };
  let sends = 0;
  const result = await api.send({ hostId: "local" }, "thread/fork", { threadId: "parent", ephemeral: true }, async () => {
    sends += 1;
    return { thread: { id: "side" } };
  });
  assert.equal(result.thread.id, "side");
  assert.equal(sends, 1, "采源超时后必须放行原生旁支创建");
  assert.equal(cleared, true);
  await assert.rejects(api.source(conversation(), api.state.entries.get("side")), /超时/);
});

test("does not capture remote forks or ordinary provider requests", async () => {
  const { api, calls } = harness();
  let sends = 0;
  for (const [hostId, method] of [["remote", "thread/fork"], ["local", "turn/start"]]) {
    await api.send({ hostId }, method, { threadId: "parent", ephemeral: true }, async () => { sends++; return {}; });
  }
  assert.equal(sends, 2); assert.equal(calls.length, 0);
});

test("closing a side releases its snapshot only after native success, including when disabled", async () => {
  const { api, context } = harness();
  context.codexPlusSettings = () => ({ sideChatSave: false });
  for (const method of ["thread/stop", "thread/unsubscribe"]) {
    api.state.entries.set("side", { source: "snapshot" });
    await assert.rejects(api.send({ hostId: "local" }, method, { threadId: "side" }, async () => { throw Error("close failed"); }));
    assert.ok(api.state.entries.has("side"));
    await api.send({ hostId: "local" }, method, { threadId: "side" }, async () => ({}));
    assert.equal(api.state.entries.has("side"), false);
  }
});

test("detects active replies, approvals and tools but never saves incomplete history", () => {
  const { api } = harness();
  const active = conversation(); active.turns[0].status = "inProgress";
  assert.equal(api.ready(active).active, true);
  const approval: any = conversation(); approval.requests = [{}];
  assert.equal(api.ready(approval).active, true);
  const tool: any = conversation(); tool.turns[0].items.push({ status: "in_progress" });
  assert.equal(api.ready(tool).active, true);
  assert.equal(api.ready(conversation()).active, false);
  assert.throws(() => api.ready({ ...active, hostId: "remote" }), /本地/);
  assert.throws(() => api.ready({ ...active, turns: [] }), /没有/);
  active.turns[0].turnId = "";
  assert.throws(() => api.ready(active), /完整加载/);
  assert.throws(() => api.ready({ ...conversation(), turnsPagination: { hasLoadedOldest: false } }), /完整加载/);
});

test("the installed button waits for the full reply and approvals, then saves once without navigating", async () => {
  const c: any = conversation();
  c.requests.push({ id: "approval" });
  c.turns[0].status = "inProgress";
  c.turns[0].items[0].content.push({ type: "localImage", path: "clipboard.png" });
  c.turns[0].items.push({ id: "a1", type: "agentMessage", text: "partial" });
  const { api, calls, context } = harness({ post: async (path, body) => {
    assert.equal(path, "/side-chat/save");
    assert.equal(body.turns[0].status, "completed");
    assert.equal(body.turns[0].items[1].text, "full reply");
    assert.equal(body.turns[0].items[0].content[1].path, "clipboard.png");
    assert.equal(body.requests, undefined);
    return { status: "ok", session_id: "saved", path: "/saved.jsonl" };
  } });
  const native: string[] = [];
  const manager = {
    getConversation: async (id: string) => id === "side" ? c : { id: "parent" },
    getRecentConversations: async () => [], getThreadProjectAssignment: async () => null,
    sendRequest: async (method: string) => {
      native.push(method);
      if (method === "thread/read") return { thread: { id: "saved", ephemeral: false, path: "/saved.jsonl",
        turns: [{ id: "t1", status: "completed", items: [
          { id: "u1", content: [{ type: "text", text: "hello" }, { type: "image", url: "https://example.org/test.png" }] }, { id: "a1", text: "full reply" },
        ] }] } };
      return {};
    },
  };
  api.state.manager = new WeakRef(manager);
  api.state.entries.set("side", { source: { source_id: "parent", content: "fixed" } });
  let button: any, scan: any, click: any, tick: any;
  context.setTimeout = (resume: () => void) => { tick = resume; };
  const tab = {
    getAttribute: () => "sidechat:side",
    querySelector: (selector: string) => selector.includes("side-chat-save") ? button : {},
    insertBefore: (node: any) => { button = node; },
    querySelectorAll: () => assert.fail("must not close a running side"),
  };
  context.document.querySelectorAll = () => [tab];
  context.document.createElement = () => ({ style: {}, dataset: {}, getAttribute() {}, setAttribute() {}, removeAttribute() {}, appendChild() {} });
  context.installActionButtonEvents = (_tab: any, _button: any, fn: any) => { click = fn; };
  context.codexPlusAlignWith = (_ctx: any, handler: any) => { scan = handler; };
  context.codexServiceTierDispatcherFromModule = () => assert.fail("must not navigate");
  context.codexPlusSideChatSaveExtension({ intercept() {} });
  scan();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(button.disabled, false);
  assert.match(button.dataset.codexActionLabel, /本轮结束后/);
  const event = { preventDefault() {}, stopPropagation() {} };
  click(event);
  click(event);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(button.textContent, "取消保存");
  assert.equal(button.disabled, false);
  assert.equal(calls.filter(call => call.path).length, 0);
  assert.equal(c.requests.length, 1);
  c.turns[0].status = "completed";
  c.turns[0].items[1].text = "full reply";
  tick();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(calls.filter(call => call.path).length, 0, "尚有审批请求时不能保存");
  c.requests = [];
  tick();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(native, ["thread/resume", "thread/read"]);
  assert.equal(calls.filter(call => call.path).length, 1);
  assert.match(calls.at(-1).toast[0], /已保存为普通会话，可从聊天列表打开/);
  assert.equal(button.textContent, "保存");
});

test("canceling a queued save, disabling the feature or closing the side never writes a partial file", async () => {
  for (const stop of ["cancel", "disable", "close", "lost-turn"]) {
    const { api, calls, context } = harness();
    const c = conversation();
    c.turns[0].status = "inProgress";
    const manager = { getConversation: () => c };
    api.state.manager = new WeakRef(manager);
    let tick: any;
    context.setTimeout = (resume: () => void) => { tick = resume; };
    const saving = api.save("side");
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(api.state.entries.get("side").waiting, true);
    if (stop === "cancel") await api.save("side");
    if (stop === "disable") context.codexPlusSettings = () => ({ sideChatSave: false });
    if (stop === "close") await api.send({ hostId: "local" }, "thread/stop", { threadId: "side" }, async () => ({}));
    if (stop === "lost-turn") c.turns[0].turnId = "replacement";
    c.turns[0].status = "completed";
    tick();
    await saving;
    if (stop === "lost-turn") assert.match(calls.at(-1).toast[0], /完整加载/);
    assert.equal(calls.filter(call => call.path).length, 0);
    assert.ok(!api.state.entries.get("side")?.busy);
  }
});

const flushSideChat = () => new Promise<void>(resolve => setImmediate(resolve));

function pauseSideChat() {
  let resolve!: (result: any) => void;
  const promise = new Promise<any>(done => { resolve = done; });
  return { resolve, promise };
}

function sideChatTabFixture() {
  const { api, calls, context } = harness({ post: async () => ({ status: "ok", session_id: "saved", path: "/saved.jsonl" }) });
  const sides: Record<string, any> = { side: conversation(), other: { ...conversation(), id: "other" } };
  sides.other.turns[0].turnId = "other-t1";
  for (const id of Object.keys(sides)) api.state.entries.set(id, { source: { source_id: "parent", content: "fixed" } });
  const writes = () => calls.filter(call => call.path === "/side-chat/save").map(call => call.body);
  const manager: any = {
    getConversation: async (id: string) => sides[id] || { id },
    getThreadProjectAssignment: async () => null,
    getRecentConversations: async () => [],
    sendRequest: async (method: string) => method === "thread/read" ? { thread: {
      id: "saved", ephemeral: false, path: "/saved.jsonl",
      turns: writes().at(-1).turns.map((turn: any) => ({ ...turn, id: turn.turnId })),
    } } : {},
  };
  api.state.manager = new WeakRef(manager);
  const timers: Array<() => void> = [];
  context.setTimeout = (resume: () => void, delay: number) => { assert.equal(delay, 1500); timers.push(resume); };
  const tab: any = {
    id: "side", isConnected: true, button: null,
    getAttribute: () => `sidechat:${tab.id}`,
    querySelector: (selector: string) => selector.includes("side-chat-save") ? tab.button : {},
    insertBefore: (node: any) => { tab.button = node; },
  };
  context.document.querySelectorAll = (selector: string) => {
    if (!tab.isConnected) return [];
    if (selector.includes("side-chat-save")) return tab.button ? [tab.button] : [];
    return selector.includes("data-tab-id") ? [tab] : [];
  };
  context.document.createElement = () => ({
    style: {}, dataset: {}, getAttribute() {}, setAttribute() {}, removeAttribute() {}, appendChild() {},
    closest: () => tab, remove() { if (tab.button === this) tab.button = null; },
  });
  context.installActionButtonEvents = (_tab: any, button: any, callback: any) => {
    button.click = () => callback({ preventDefault() {}, stopPropagation() {} });
  };
  return { api, calls, context, tab, manager, side: sides.side, writes, timers };
}

test("queued saves stay cancellable through project and title lookup, including disable and tab closure", async () => {
  for (const stop of ["click", "disable", "close", "unmount", "reschedule"]) {
    const { api, context, tab, manager, side, timers, writes } = sideChatTabFixture();
    const lookup = pauseSideChat();
    let pending = false;
    const title = stop === "click" || stop === "reschedule";
    manager[title ? "getRecentConversations" : "getThreadProjectAssignment"] = () => {
      pending = true;
      return lookup.promise;
    };
    side.turns[0].status = "inProgress";
    api.refresh();
    await flushSideChat();
    tab.button.click();
    await flushSideChat();
    side.turns[0].status = "completed";
    timers.shift()!();
    await flushSideChat();
    assert.ok(pending);
    assert.equal(tab.button.textContent, "取消保存");
    assert.equal(tab.button.disabled, false);
    if (stop === "close") await api.send({ hostId: "local" }, "thread/stop", { threadId: "side" }, async () => ({}));
    else if (stop === "unmount") tab.isConnected = false;
    else if (stop === "disable") {
      context.codexPlusSettings = () => ({ sideChatSave: false });
      api.refresh();
      context.codexPlusSettings = () => ({ sideChatSave: true });
    } else {
      tab.button.click();
      if (stop === "reschedule") {
        side.turns[0].status = "inProgress";
        await flushSideChat();
        tab.button.click();
        await flushSideChat();
      }
    }
    lookup.resolve(title ? [] : null);
    await flushSideChat();
    assert.equal(writes().length, 0, stop);
    if (stop === "reschedule") {
      assert.equal(tab.button.textContent, "取消保存");
      side.turns[0].status = "completed";
      timers.shift()!();
      await flushSideChat();
      assert.equal(writes().length, 1);
    }
  }
});

test("queued saves end at the displayed turn even if the next reply starts before the first read or poll", async () => {
  for (const next of ["before-read", "inProgress", "completed"]) {
    const { api, tab, side, timers, writes, calls } = sideChatTabFixture();
    side.turns[0].status = "inProgress";
    api.refresh();
    await flushSideChat();
    tab.button.click();
    if (next !== "before-read") await flushSideChat();
    side.turns[0].status = "completed";
    side.turns.push({ turnId: "t2", status: next === "completed" ? "completed" : "inProgress", items: [] });
    side.threadRuntimeStatus = { type: next === "completed" ? "idle" : "active" };
    if (next !== "before-read") timers.shift()!();
    await flushSideChat();
    assert.deepEqual(writes().map(body => Array.from(body.turns, (turn: any) => turn.turnId)), [["t1"]]);
    assert.match(calls.at(-1).toast[0], /已保存为普通会话/);
    assert.equal(calls.at(-1).toast.length, 1);
  }
});

test("tab reuse invalidates old clicks, scans and pending reads before saving the newly displayed side", async () => {
  for (const phase of ["button", "scan", "save"]) {
    const { api, tab, side, manager, writes } = sideChatTabFixture();
    const read = pauseSideChat();
    const original = manager.getConversation;
    if (phase === "scan") manager.getConversation = () => read.promise;
    api.refresh();
    await flushSideChat();
    const old = tab.button;
    if (phase === "save") {
      manager.getConversation = () => read.promise;
      old.click();
      await flushSideChat();
    }
    tab.id = "other";
    if (phase === "button") old.click();
    manager.getConversation = original;
    api.refresh();
    read.resolve(side);
    await flushSideChat();
    assert.equal(writes().length, 0);
    assert.equal(tab.button.dataset.codexSideChatId, "other");
    old?.click();
    tab.button.click();
    await flushSideChat();
    assert.deepEqual(writes().map(body => [body.side_id, body.turns[0].turnId]), [["other", "other-t1"]]);
  }
});

test("readback rejects missing or changed attachments even when the item ID matches", () => {
  const { api } = harness();
  const url = "https://example.org/image.png";
  const turns = [{ turnId: "t1", status: "completed", items: [{ id: "u1", type: "userMessage", content: [{ type: "image", url }] }] }];
  const item: any = { id: "u1", content: [] };
  const thread = { id: "saved", ephemeral: false, path: "/saved.jsonl", turns: [{ id: "t1", status: "completed", items: [item] }] };
  assert.throws(() => api.verify(thread, "saved", turns), /图片/);
  item.content.push({ type: "image", url: `${url}?other` });
  assert.throws(() => api.verify(thread, "saved", turns), /图片/);
  item.content[0].url = url;
  assert.doesNotThrow(() => api.verify(thread, "saved", turns));
});

test("uses canonical island order and deduplicates live turn overlays", () => {
  const { api } = harness();
  const c: any = conversation();
  c.turnHistory = { kind: "canonical", history: { isComplete: true, entitiesByKey: { z: { turnId: "t0" }, a: { turnId: "t1" } }, islands: [{ entries: [{ value: "z" }, { value: "a" }] }] } };
  assert.equal(JSON.stringify(api.turns(c).map((t: any) => t.turnId)), '["t0","t1"]');
});

test("an existing side can only use unchanged parent history", async () => {
  const { api } = harness({ source: '{"timestamp":"1970-01-01T00:00:01.000Z"}\n' });
  const entry: any = {};
  await api.source(conversation(), entry);
  assert.ok(entry.source);
  const changed = harness({ source: '{"timestamp":"1970-01-01T00:00:03.000Z"}\n' });
  await assert.rejects(changed.api.source(conversation(), {}), /主历史已有变化/);
});

test("old size failures recover only when the parent still predates the side", async () => {
  for (const error of ["会话文件超过分享大小限制", "主会话历史超过 16 MiB 上限"]) {
    for (const changed of [false, true]) {
      const reference = { byte_length: 160000000, sha256: "captured-prefix" };
      const { api, calls } = harness({ post: async () => ({ status: "ok", source_id: "parent", source_ref: reference,
        timestamps: [changed ? "1970-01-01T00:00:03.000Z" : "1970-01-01T00:00:01.000Z"],
      }) });
      const entry: any = { error };
      if (changed) await assert.rejects(api.source(conversation(), entry), /主历史已有变化/);
      else assert.deepEqual((await api.source(conversation(), entry)).source_ref, reference);
      assert.equal(calls[0].body.check_timestamps, true);
    }
  }
});

test("missing saved tools or a remaining ephemeral thread fail verification", () => {
  const { api } = harness();
  const turns = [{ turnId: "t1", status: "completed", items: [{ id: "cmd1" }] }];
  const thread: any = { id: "saved", path: "/saved.jsonl", ephemeral: false, turns: [{ id: "t1", status: "completed", items: [] }] };
  assert.throws(() => api.verify(thread, "saved", turns), /不完整/);
  thread.turns[0].items.push({ id: "cmd1" });
  assert.doesNotThrow(() => api.verify(thread, "saved", turns));
  thread.ephemeral = true;
  assert.throws(() => api.verify(thread, "saved", turns), /校验失败/);
});

test("side chat verifies the captured source and the last parent turn before the fork", async () => {
  const { api } = harness();
  await assert.rejects(api.source(conversation(), { source: { source_id: "another" } }), /来源不符/);
  const turns = [{ turnId: "t1", status: "completed", items: [] }];
  const thread = { id: "saved", path: "/saved.jsonl", ephemeral: false,
    turns: [{ id: "t1", status: "completed", items: [] }] };
  assert.throws(() => api.verify(thread, "saved", turns, "latest"), /主会话历史/);
  thread.turns.unshift({ id: "latest", status: "completed", items: [] });
  assert.doesNotThrow(() => api.verify(thread, "saved", turns, "latest"));
});

test("fork naming numbers the same family and preserves intentional suffixes", () => {
  const { api } = harness();
  const parent = { id: "parent", title: "需求讨论" };
  const fork = { id: "fork", forkedFromId: "parent", title: "需求讨论 (2)" };
  const threads = [parent, fork,
    { id: "descendant", forkedFromId: "fork", title: "需求讨论 (5)" },
    { id: "unrelated", title: "需求讨论 (99)" },
  ];
  assert.equal(api.title(parent, []), "需求讨论 (2)");
  assert.equal(api.title(parent, threads), "需求讨论 (6)");
  assert.equal(api.title(fork, threads), "需求讨论 (6)");
  assert.equal(api.title({ id: "report", title: "报告 (2026)" }, threads), "报告 (2026) (2)");
  assert.equal(api.title({ id: "lost", forkedFromId: "missing", title: "需求讨论 (2)" }, []), "需求讨论 (3)");
  assert.equal(api.title({ ...fork, title: "另一个任务" }, threads), "另一个任务 (2)");
  assert.equal(api.title({ id: "empty", title: "  " }, threads), null);
  const long = { id: "long", title: "长".repeat(80) };
  const next = api.title(long, []);
  assert.equal(next, `${"长".repeat(55)}… (2)`);
  assert.equal(api.title(long, [long, { id: "long-fork", forkedFromId: long.id, title: next }]), `${"长".repeat(55)}… (3)`);
});

test("failed verification retains the original side and reuses the written file on retry", async () => {
  let writes = 0, resumes = 0;
  const { api, context } = harness({ post: async path => {
    assert.equal(path, "/side-chat/save"); writes++;
    return { status: "ok", session_id: "saved", path: "/saved.jsonl" };
  } });
  api.state.entries.set("side", { source: { source_id: "parent", content: "fixed source" } });
  const manager = { requestClient: {}, getConversation: () => conversation(), getRecentConversations: () => [], getThreadProjectAssignment: async () => null, sendRequest: async (method: string) => {
    if (method === "thread/resume") { resumes++; return {}; }
    if (method === "thread/read") return { thread: { id: "saved", path: "/saved.jsonl", ephemeral: false, turns: [] } };
    throw Error(`unexpected native write: ${method}`);
  } };
  api.state.manager = new WeakRef(manager);
  await Promise.all([api.save("side"), api.save("side")]);
  await api.save("side");
  assert.equal(writes, 1); assert.equal(resumes, 2);
  assert.ok(context.window.__codexPlusSideChatSaveState.entries.has("side"));
});

test("failed save initialization does not poison cache on retry", async (t) => {
  const buildScenario = () => {
    const saveRequests: any[] = [];
    const titles: Array<[string, string]> = [];
    const { api, calls, context } = harness({ post: async (path, body) => {
      assert.equal(path, "/side-chat/save");
      saveRequests.push(body);
      return { status: "ok", session_id: "saved", path: "/saved.jsonl" };
    } });
    const c = conversation();
    let failVerify = false;
    let recent: () => Promise<any[]> = async () => [];
    const manager = {
      requestClient: {},
      getConversation: async (id: string) => id === "parent" ? { id: "parent", title: "需求讨论" } : c,
      getRecentConversations: () => recent(),
      getThreadProjectAssignment: async () => null,
      setThreadTitle: async (id: string, title: string) => { titles.push([id, title]); },
      sendRequest: async (method: string) => method === "thread/read" ? { thread: {
        id: "saved", ephemeral: false, path: "/saved.jsonl",
        turns: failVerify ? [] : [{ id: "t1", status: "completed", items: c.turns[0].items }],
      } } : {},
    };
    api.state.manager = new WeakRef(manager);
    api.state.entries.set("side", { source: { source_id: "parent", content: "fixed parent" } });
    return { api, calls, context, saveRequests, titles, setRecent: (fn: () => Promise<any[]>) => { recent = fn; }, setFailVerify: (v: boolean) => { failVerify = v; } };
  };

  await t.test("randomUUID failure recovers save_id, saved_at and fork title on retry", async () => {
    const { api, calls, context, saveRequests, titles } = buildScenario();
    let uuidCalls = 0;
    context.crypto = {
      randomUUID: () => {
        uuidCalls++;
        if (uuidCalls === 1) throw Error("uuid unavailable");
        return "33333333-3333-4333-8333-333333333333";
      },
    };
    await api.save("side");
    assert.equal(saveRequests.length, 0);
    assert.equal(calls.at(-1).toast[0], "uuid unavailable");
    await api.save("side");
    assert.equal(saveRequests.length, 1);
    assert.equal(saveRequests[0].save_id, "33333333-3333-4333-8333-333333333333");
    assert.equal(typeof saveRequests[0].saved_at, "string");
    assert.ok(Number.isFinite(Date.parse(saveRequests[0].saved_at)));
    assert.deepEqual(titles, [["saved", "需求讨论 (2)"]]);
    assert.equal(calls.at(-1).toast[0], "已保存为普通会话「需求讨论 (2)」，可从聊天列表打开");
  });

  await t.test("getRecentConversations failure recovers fork title on retry and preserves post-write reuse", async () => {
    const { api, calls, saveRequests, titles, setRecent, setFailVerify } = buildScenario();
    let recentCalls = 0;
    setRecent(async () => {
      recentCalls++;
      if (recentCalls === 1) throw Error("recent list unavailable");
      return [
        { id: "parent", title: "需求讨论" },
        { id: "fork-2", forkedFromId: "parent", title: "需求讨论 (2)" },
      ];
    });
    await api.save("side");
    assert.equal(saveRequests.length, 0);
    assert.equal(calls.at(-1).toast[0], "recent list unavailable");

    setFailVerify(true);
    await api.save("side");
    assert.equal(saveRequests.length, 1);
    assert.equal(saveRequests[0].save_id, "22222222-2222-4222-8222-222222222222");
    assert.equal(typeof saveRequests[0].saved_at, "string");
    assert.ok(Number.isFinite(Date.parse(saveRequests[0].saved_at)));
    assert.equal(titles.length, 0);
    assert.match(calls.at(-1).toast[0], /不完整/);

    setFailVerify(false);
    await api.save("side");
    assert.equal(saveRequests.length, 1, "已写入后校验失败再重试必须沿用原文件");
    assert.deepEqual(titles, [["saved", "需求讨论 (3)"]]);
    assert.equal(calls.at(-1).toast[0], "已保存为普通会话「需求讨论 (3)」，可从聊天列表打开");
  });
});

test("failed naming retains the side and retries the same saved conversation", async () => {
  let writes = 0, names = 0;
  const { api, calls, context } = harness({ post: async () => {
    writes++; return { status: "ok", session_id: "saved", path: "/saved.jsonl" };
  } });
  let refreshed = false;
  context.refreshRecentConversationsForHost = async () => { refreshed = true; };
  const manager = {
    requestClient: {}, getConversation: (id: string) => id === "parent" ? { id, title: "需求讨论" } : conversation(),
    getRecentConversations: () => [], getThreadProjectAssignment: async () => null,
    setThreadTitle: async (id: string, title: string) => {
      assert.equal(id, "saved"); assert.equal(title, "需求讨论 (2)");
      if (++names === 1) throw Error("title service unavailable");
    },
    sendRequest: async (method: string) => method === "thread/read" ? { thread: {
      id: "saved", ephemeral: false, path: "/saved.jsonl",
      turns: [{ id: "t1", status: "completed", items: conversation().turns[0].items }],
    } } : {},
  };
  api.state.manager = new WeakRef(manager);
  api.state.entries.set("side", { source: { source_id: "parent", content: "fixed parent" } });
  await api.save("side");
  assert.equal(calls.at(-1).toast[0], "title service unavailable");
  assert.equal(refreshed, false);
  await api.save("side");
  assert.equal(writes, 1); assert.equal(names, 2); assert.equal(refreshed, true);
  assert.match(calls.at(-1).toast[0], /^已保存为普通会话/);
});

test("successful save opens the ordinary thread and only closes an unchanged side", async () => {
  for (const navigation of ["opened", "sidebar", "changed", "silent", "moved", "loading", "moved-after-open"]) {
    let closes = 0, dispatched = 0, sidebarClicks = 0;
    const nativeCalls: string[] = [];
    const c = conversation();
    const reference = { byte_length: 160000000, sha256: "captured-prefix" };
    const { api, calls, context } = harness({ post: async (path, body) => {
      assert.equal(path, "/side-chat/save");
      assert.deepEqual(body.source_ref, reference);
      assert.equal(Object.hasOwn(body, "source_content"), false);
      assert.ok(JSON.stringify(body).length < 4096);
      return { status: "ok", session_id: "saved", path: "/saved.jsonl" };
    } });
    context.window.location = { href: "app://-/local/parent" };
    context.setTimeout = (fn: () => void) => queueMicrotask(fn);
    const tab = {
      getAttribute: () => "sidechat:side",
      querySelector: (selector: string) => selector === ":scope > [data-app-shell-tab-close-button]" ? { click: () => { closes++; } } : null,
    };
    const marker = {
      closest: () => ({ getBoundingClientRect: () => ({ width: 100 }),
        closest: (s: string) => navigation === "sidebar" && s.includes("data-codex-inactive-chat-pane") ? {} : null }),
      getAttribute: () => "parent",
    };
    context.document.querySelectorAll = (selector: string) => {
      if (selector.includes("data-tab-id")) return [tab];
      return ["loading", "sidebar"].includes(navigation) && selector.includes("data-above-composer") ? [marker] : [];
    };
    if (navigation === "sidebar") {
      context.sessionRefFromRow = () => ({ host_id: "local", session_id: "saved" });
      context.document.querySelector = (selector: string) => {
        assert.ok(selector.includes('"local:saved"'));
        return { querySelector: () => ({ offsetWidth: 100, click() {
          sidebarClicks++;
          context.window.location.href = "app://-/local/saved";
        } }) };
      };
    }
    // 本测试关注保存完成后的行为，按钮刷新由扫描负责。
    context.codexPlusSettings = () => ({ sideChatSave: true });
    api.state.scanning = true;
    context.codexServiceTierDispatcherFromModule = () => ({ dispatchHostMessage: async (message: any) => {
      assert.equal(message.path, "/local/saved");
      dispatched++;
      if (navigation !== "silent" || dispatched > 1) context.window.location.href = "app://-/local/saved";
      if (navigation === "changed") c.turns.push({ turnId: "new-turn", status: "inProgress", items: [] });
    } });
    const manager = { requestClient: {}, getConversation: (id: string) => {
      if (dispatched && navigation === "moved-after-open") context.window.location.href = "app://-/local/unrelated";
      return id === "parent" ? { id, title: "需求讨论" } : c;
    },
      getRecentConversations: () => [], getThreadProjectAssignment: async () => {
        if (navigation === "moved") context.window.location.href = "app://-/local/unrelated";
        return null;
      },
      setThreadTitle: async (id: string, title: string) => {
        assert.equal(id, "saved"); assert.equal(title, "需求讨论 (2)"); nativeCalls.push("setThreadTitle");
      }, sendRequest: async (method: string) => {
      nativeCalls.push(method);
      if (method === "thread/read") return { thread: { id: "saved", ephemeral: false, path: "/saved.jsonl", turns: [{ id: "t1", status: "completed", items: conversation().turns[0].items }] } };
      return {};
    } };
    api.state.manager = new WeakRef(manager);
    api.state.entries.set("side", { source: { source_id: "parent", source_ref: reference } });
    await api.save("side");
    assert.deepEqual(nativeCalls, ["thread/resume", "thread/read", "setThreadTitle"]);
    assert.equal(closes, ["opened", "sidebar"].includes(navigation) ? 1 : 0, navigation);
    assert.equal(dispatched, ["moved", "sidebar"].includes(navigation) ? 0 : 1, navigation);
    assert.equal(sidebarClicks, navigation === "sidebar" ? 1 : 0, navigation);
    const [message, options] = calls.at(-1).toast;
    if (["silent", "moved", "loading"].includes(navigation)) {
      assert.match(message, /可从聊天列表打开/);
      assert.equal(options.actionLabel, "打开");
      if (navigation === "silent") {
        await options.onAction();
        assert.equal(context.window.location.href, "app://-/local/saved");
        assert.equal(closes, 0);
      }
    } else {
      assert.equal(message, "已保存为普通会话「需求讨论 (2)」");
    }
  }
});

test("inherits the parent project ID even when two projects have the same name and directory", async () => {
  const projects = [
    { id: "old-chat", name: "chat", rootPaths: ["D:\\projects\\chat"] },
    { id: "current-chat", name: "chat", rootPaths: ["D:\\projects\\chat"] },
  ];
  for (const project of projects) {
    const assignment = { projectKind: "local", projectId: project.id };
    const assignments = new Map<string, any>([["parent", assignment]]);
    const order: string[] = [];
    const { api, calls, context } = harness({ post: async () => ({ status: "ok", session_id: "saved", path: "/saved.jsonl" }) });
    context.refreshRecentConversationsForHost = async () => { order.push("refresh"); };
    const manager = {
      requestClient: {}, getConversation: () => conversation(), getRecentConversations: () => [],
      getThreadProjectAssignment: async (id: string) => assignments.get(id) ?? null,
      runtimeSettings: { saveThreadProjectAssignment: async ({ threadId, assignment }: any) => {
        order.push("assign"); assignments.set(threadId, assignment);
      } },
      sendRequest: async (method: string) => method === "thread/read" ? { thread: {
        id: "saved", ephemeral: false, path: "/saved.jsonl",
        turns: [{ id: "t1", status: "completed", items: conversation().turns[0].items }],
      } } : {},
    };
    api.state.manager = new WeakRef(manager);
    api.state.entries.set("side", { source: { source_id: "parent", content: "fixed parent" } });
    await api.save("side");
    assert.deepEqual(assignments.get("saved"), assignment);
    assert.deepEqual(order, ["assign", "refresh"]);
    assert.equal(calls.at(-1).toast[1].actionLabel, "打开");
    assert.equal(typeof calls.at(-1).toast[1].onAction, "function");
    assert.match(calls.at(-1).toast[0], /^已保存为普通会话/);
  }
});

test("failed or mismatched project assignment retains the side and reuses the saved file", async () => {
  for (const mode of ["reject", "mismatch", "unavailable"]) {
    let writes = 0, attempt = 0;
    const assignment = { projectKind: "local", projectId: "parent-project" };
    let savedAssignment: any = null;
    const { api, calls, context } = harness({ post: async () => {
      writes++; return { status: "ok", session_id: "saved", path: "/saved.jsonl" };
    } });
    context.refreshRecentConversationsForHost = async () => assert.fail("must not open an unassigned thread");
    const manager: any = {
      requestClient: {}, getConversation: () => conversation(), getRecentConversations: () => [],
      getThreadProjectAssignment: async (id: string) => id === "parent" ? assignment : savedAssignment,
      threadWorkspaceStorage: { setProjectAssignment: async (_id: string, value: any) => {
        attempt++;
        if (mode === "reject") throw Error("project service unavailable");
        savedAssignment = { ...value, projectId: "other-project" };
      } },
      sendRequest: async (method: string) => method === "thread/read" ? { thread: {
        id: "saved", ephemeral: false, path: "/saved.jsonl",
        turns: [{ id: "t1", status: "completed", items: conversation().turns[0].items }],
      } } : {},
    };
    if (mode === "unavailable") delete manager.threadWorkspaceStorage;
    api.state.manager = new WeakRef(manager);
    api.state.entries.set("side", { source: { source_id: "parent", content: "fixed parent" } });
    await api.save("side");
    await api.save("side");
    assert.equal(writes, 1);
    assert.equal(attempt, mode === "unavailable" ? 0 : 2);
    assert.equal(calls.at(-1).toast.length, 1);
    assert.match(calls.at(-1).toast[0], /project service unavailable|项目归属校验失败|无法登记项目归属/);
    assert.ok(api.state.entries.has("side"));
  }
});

// ---- Codex 26.1201+（rspack）：管理器在 RPC 另一侧 ----

function rpcStub(conversations: Record<string, any>, extra: Record<string, any> = {}) {
  const calls: string[] = [];
  const stub: any = {
    getConversation: async (id: string) => { calls.push(`getConversation:${id}`); return conversations[id] ?? null; },
    getThreadExecutionState: async () => ({ inProgress: false }),
    sendRequest: async (method: string) => {
      calls.push(method);
      if (method === "thread/read") return { thread: { id: "saved", ephemeral: false, path: "/saved.jsonl",
        turns: [{ id: "t1", status: "completed", items: conversation().turns[0].items }] } };
      return {};
    },
    setThreadTitle: async (id: string, title: string) => { calls.push(`title:${id}:${title}`); },
    refreshRecentConversations: async () => { calls.push("refreshRecentConversations"); return 1; },
    getForkTitleEntries: async () => [
      { conversationId: "parent", forkedFromId: null, title: "需求讨论" },
      { conversationId: "parent", forkedFromId: null, title: "需求讨论" },
    ],
    ...extra,
  };
  return { stub, calls };
}

function membershipStore(initial: { assignments: Record<string, any>; projectlessThreadIds: string[] }) {
  const writes: any[] = [];
  return {
    writes, value: initial,
    store: {
      readMemberships: async () => JSON.parse(JSON.stringify(initial)),
      setAssignment: async ({ threadId, assignment }: any) => { writes.push(["assignment", threadId]); initial.assignments[threadId] = assignment; },
      setProjectless: async ({ threadId, projectless }: any) => {
        writes.push(["projectless", threadId]);
        if (projectless) initial.projectlessThreadIds.push(threadId);
      },
    },
  };
}

test("rspack: turns read the bare turnHistory snapshot the RPC manager returns", () => {
  const { api } = harness();
  const c: any = { ...conversation(), turns: undefined };
  c.turnHistory = { isComplete: true, generation: 0, entitiesByKey: { k1: { turnId: "t1", status: "completed", items: [] }, k0: { turnId: "t0", status: "completed", items: [] } },
    islands: [{ entries: [{ value: "k0" }, { value: "k1" }] }] };
  assert.equal(JSON.stringify(api.turns(c).map((t: any) => t.turnId)), '["t0","t1"]');
  c.turnHistory.isComplete = false;
  assert.throws(() => api.turns(c), /完整加载/);
});

test("rspack: the native V(scope, host) getter is found by its RPC marker and must be unique", () => {
  const { api, context } = harness();
  // 用 20-menu.js 里真实的工厂源码筛选函数。
  const menu = readFileSync(new URL("../../../assets/inject/renderer-inject/20-menu.js", import.meta.url), "utf8");
  const from = menu.indexOf("  function codexRspackModulesWithSource(");
  vm.runInContext(menu.slice(from, menu.indexOf("  // RPC stub（如 appHost）", from)), context);
  const marker = "AppServerManager RPC is unavailable for hostId:";
  const factory = new Function("e", "t", "n", `/* ${marker} */`);
  const getter = new Function("scope", "host", `return scope.forHost(host); /* ${marker} */`);
  const big = new Function("scope", "host", `return scope.forHost(host); /* ${marker} ${"x".repeat(5000)} */`);
  const rt: any = { c: { a: { exports: { V: getter, big, other: () => 1 } }, z: { exports: { V: getter } } }, m: { a: factory, z: () => {} } };
  assert.equal(api.rpcGetter(rt), getter, "只认千把字的小函数，带 .forHost( 和标记");
  api.state.rpcGetter = null;
  rt.c.b = { exports: { W: new Function("s", "h", `return s.forHost(h); /* ${marker} */`) } }; rt.m.b = factory;
  assert.equal(api.rpcGetter(rt), null, "候选不唯一时不猜");
});

test("rspack: a new side captures the parent at once and rejects a parent that changed after the fork", async () => {
  for (const [latest, ok] of [[2500, true], [3000, false], [null, false]] as const) {
    const posts: any[] = [];
    const { api } = harness({ post: async (path, body) => {
      posts.push({ path, body });
      return { status: "ok", source_id: "parent", source_ref: { byte_length: 10, sha256: "pinned" }, latest_timestamp_ms: latest };
    } });
    api.capture({ ...conversation(), createdAt: 2000 });
    api.capture({ ...conversation(), createdAt: 2000 });
    const entry = api.state.entries.get("side");
    await entry.capture;
    assert.equal(posts.length, 1, "同一旁支只采一次");
    assert.equal(JSON.stringify(posts[0].body), '{"host_id":"local","source_id":"parent","latest_timestamp":true}');
    if (ok) {
      assert.equal(JSON.stringify(entry.source.source_ref), '{"byte_length":10,"sha256":"pinned"}');
      assert.equal(entry.source.latest_timestamp_ms, undefined);
    } else {
      assert.equal(entry.source, undefined);
      await assert.rejects(api.source(conversation(), entry), /主历史已有变化/);
    }
  }
});

test("rspack: save awaits the RPC manager, copies project membership and refreshes natively", async () => {
  for (const parentMembership of [
    { assignments: { parent: { projectKind: "local", projectId: "p1" } }, projectlessThreadIds: [] as string[] },
    { assignments: {}, projectlessThreadIds: ["parent"] },
  ]) {
    const { api, context, calls: toasts } = harness({ post: async () => ({ status: "ok", session_id: "saved", path: "/saved.jsonl" }) });
    context.refreshRecentConversationsForHost = async () => assert.fail("26.1201 上旧的刷新入口不存在");
    const members = membershipStore(parentMembership);
    context.codexHostServices = async () => ({ threadProjectAssignments: members.store });
    const { stub, calls } = rpcStub({ side: conversation(), parent: { id: "parent", title: "需求讨论" } });
    const manager = api.rpcManager(stub);
    api.state.manager = new WeakRef(manager);
    api.state.entries.set("side", { source: { source_id: "parent", source_ref: { byte_length: 10, sha256: "pinned" } } });
    await api.save("side");
    assert.match(toasts.at(-1).toast[0], /^已保存为普通会话「需求讨论 \(2\)」/);
    assert.ok(calls.includes("thread/resume") && calls.includes("thread/read"));
    assert.ok(calls.includes("title:saved:需求讨论 (2)"));
    assert.ok(calls.includes("refreshRecentConversations"));
    const saved = members.value;
    if (parentMembership.projectlessThreadIds.length) assert.ok(saved.projectlessThreadIds.includes("saved"));
    else assert.equal(JSON.stringify(saved.assignments.saved), '{"projectKind":"local","projectId":"p1"}');
  }
});

test("rspack: a membership that does not read back retains the side", async () => {
  const { api, context, calls: toasts } = harness({ post: async () => ({ status: "ok", session_id: "saved", path: "/saved.jsonl" }) });
  const members = membershipStore({ assignments: { parent: { projectKind: "local", projectId: "p1" } }, projectlessThreadIds: [] });
  members.store.setAssignment = async () => {};
  context.codexHostServices = async () => ({ threadProjectAssignments: members.store });
  const { stub } = rpcStub({ side: conversation(), parent: { id: "parent", title: "需求讨论" } });
  api.state.manager = new WeakRef(api.rpcManager(stub));
  api.state.entries.set("side", { source: { source_id: "parent", source_ref: { byte_length: 10, sha256: "pinned" } } });
  await api.save("side");
  assert.equal(toasts.at(-1).toast[0], "新会话的项目归属校验失败，原旁支已保留");
});
