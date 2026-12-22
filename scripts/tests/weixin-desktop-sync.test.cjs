"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const { test } = require("node:test");
const path = require("node:path");
const source = fs.readFileSync(path.join(__dirname, "../../assets/inject/renderer-inject/85-weixin-desktop-sync.js"), "utf8");
const assembled = fs.readFileSync(path.join(__dirname, "../../assets/inject/renderer-inject.js"), "utf8");
const id = "00000000-0000-4000-8000-000000000001";
const revision = "00000000-0000-4000-8000-000000000002";
const secondId = "00000000-0000-4000-8000-000000000003";
const nextRevision = "00000000-0000-4000-8000-000000000004";

test("桌面提交的文件按消息恢复，图片不重复，正文路径、其他会话和远程端不授权", async () => {
  const remote = fs.readFileSync(path.join(__dirname, "../../assets/inject/renderer-inject/91-remote-sessions.js"), "utf8");
  const rpc = fs.readFileSync(path.join(__dirname, "../../assets/inject/renderer-inject/91-extension-rpc.js"), "utf8");
  const start = assembled.indexOf(remote);
  assert.ok(start >= 0 && assembled.startsWith(rpc, start + remote.length));
  const sent = [];
  class MessagePort { postMessage(frame) { sent.push(frame); } }
  const window = { MessagePort };
  const content = [{ type: "text", text: "# Files mentioned by the user:\n\n## a.txt: C:/work/a.txt\n\n## My request:\nHi" },
    { type: "mention", path: "C:/work/a.txt" }, { type: "localImage", path: "C:\\work\\b.png" }];
  const cards = [[{ label: "a.txt", fsPath: "C:\\work\\a.txt" }, { label: "b.png", fsPath: "C:/work/b.png" }]];
  const ids = ["first", "next", "steer", "text", "remote"];
  const items = ids.map(clientId => ({ type: clientId === "steer" ? "steeringUserMessage" : "userMessage", clientId, content }));
  items[2] = { type: "steeringUserMessage", clientUserMessageId: "steer", input: content };
  const client = {
    getHostId: () => "local", getConversation: () => null,
    sendRequest: (_method, params) => ({ thread: { id: params.threadId, turns: [{ id: "turn", items }] } }),
  };
  new Function("window", "codexPlusInjectionStillCurrent", "codexRspackRuntime", "codexPlusAppServerClient",
    "codexPlusExtensionListeners", "codexPlusExtensionInterceptors",
    assembled.slice(start, start + remote.length + rpc.length))(window, () => true, () => true, () => client, new Map(), new Map());
  const port = new MessagePort();
  port.postMessage(["push", ["pipeline", -1, ["subscribe"], [{ key: { hostId: "local" } }]]]);
  port.postMessage(["push", ["pipeline", -1, ["startConversation"], [{ clientUserMessageId: "first", input: [content], attachments: cards }]]]);
  const created = ["resolve", 2, { conversationId: id, status: "created" }];
  assert.equal(window.__codexPlusRpcIncomingFrame(port, created), created);
  port.postMessage(["resolve", 1, { executionHostId: "local", conversationId: id,
    start: { request: { threadId: id, clientUserMessageId: "next", input: [content] }, context: { attachments: cards } } }]);
  for (const key of ["steer", "remote"]) {
    port.postMessage(["resolve", 2, { executionHostId: key === "remote" ? "other" : "local", conversationId: id,
      steer: { clientUserMessageId: key, input: [content], attachments: cards } }]);
  }
  assert.equal(sent.length, 5);
  const view = async threadId => (await window.__codexPlusRemoteSession("view", { threadId, limit: 10 })).value.turns[0].items;
  const result = await view(id);
  for (const item of result.slice(0, 3)) {
    assert.deepEqual(item.attachments, [{ kind: "file", name: "a.txt", path: "C:\\work\\a.txt", fsPath: "C:\\work\\a.txt" }]);
  }
  assert.equal(result[3].attachments, undefined);
  assert.equal(result[4].attachments, undefined);
  assert.ok((await view(secondId)).every(item => !item.attachments));
  assert.deepEqual(await view(id), result);
  assert.ok(items.every(item => !item.attachments));
});

function setup(notifyThread, extra = {}) {
  let now = 1000000;
  const timers = [];
  const schedule = (...args) => timers.push(args);
  const catalog = { notifyThread, readEntries() {} };
  const state = extra.state || { projectsByHome: {}, assignments: {} };
  const keys = {
    APP_SERVER_PROJECT_ID_BY_LEGACY_PROJECT_ID_BY_HOST: "projectsByHome",
    THREAD_PROJECT_ASSIGNMENTS: "assignments",
  };
  const services = {
    localThreadCatalog: catalog,
    projects: { getLocalProjects: async () => ({}) },
    executionPaths: { readCodexHome: async () => "C:/codex-home" },
    threadProjectAssignments: { setProjectless: async () => {}, assignIfUnassigned: async () => {} },
    ...extra,
  };
  class NativeClient {
    static getInstance() { return new NativeClient(); }
    async post(route, body) {
      assert.equal(route, "vscode://codex/get-global-state");
      return { body: { value: state[JSON.parse(body).key] ?? null } };
    }
    sendRequest() {}
    onFetchResponse() {}
    cancelStream() {}
  }
  const context = vm.createContext({
    window: { setTimeout: schedule, setInterval: schedule },
    Date: { now: () => now }, setTimeout: schedule, setInterval: schedule,
    codexPlusBackendSettingsLoaded: true,
    codexPlusBackendSettings: { weixinDesktopSync: [{ threadId: id, revision }] },
    loadOptionalCodexAppModule: async () => ({
      arbitraryExport: services, arbitraryConstants: keys, arbitraryClient: NativeClient,
      misleadingStateUpdater: () => { throw Error("get-global-state set-global-state params"); },
      permissiveRpc: new Proxy(() => {}, {
        get: (_, key) => key === "prototype" ? NativeClient.prototype : () => {},
      }),
    }),
    codexRspackRuntime: async () => null,
    codexRspackModuleExports: (runtime) => Object.values(runtime?.c || {}).map((record) => record?.exports).filter(Boolean),
    getCodexGlobalState: () => assert.fail("Do not use the ambiguous state-function matcher"),
  });
  const reinject = () => vm.runInContext(`(() => { ${source}\nwindow.syncWeixinDesktopThreads = syncWeixinDesktopThreads; })()`, context);
  reinject();
  return {
    context, state, timers, reinject,
    sync: context.window.__codexPlusWeixinDesktopSync,
    run: () => context.window.syncWeixinDesktopThreads(),
    advance: (milliseconds) => { now += milliseconds; },
  };
}

test("notifies only local IDs, deduplicates revisions and survives reinjection", async () => {
  const calls = [];
  const { context, sync, timers, reinject, run } = setup(async (...args) => calls.push(args));
  await run();
  await run();
  reinject();
  await run();
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0].hostId, "local");
  assert.equal(calls[0][0].threadId, id);
  assert.equal(calls[0][1], "update");
  assert.equal(context.window.__codexPlusWeixinDesktopSync, sync);
  context.codexPlusBackendSettings.weixinDesktopSync[0].revision = id;
  await run();
  assert.equal(calls.length, 2);
  assert.equal(timers.length, 0);
});

test("failures are retried without acknowledging or parallel notification", async () => {
  let calls = 0, release;
  const { sync, timers, reinject, advance, run } = setup(() => {
    calls += 1;
    if (calls > 1) return Promise.resolve();
    return new Promise((_, reject) => { release = () => reject(Error("not active")); });
  });
  const first = run();
  await new Promise((resolve) => setImmediate(resolve));
  const flight = sync.flight;
  reinject();
  await run();
  assert.equal(calls, 1);
  assert.equal(sync.flight, flight);
  release();
  await first;
  const retry = sync.retries.get(id);
  reinject();
  await run();
  assert.equal(calls, 1);
  assert.equal(sync.revisions.size, 0);
  assert.equal(sync.retries.get(id), retry);
  assert.equal(retry.revision, revision);
  assert.equal(retry.retryAt, 1030000);
  assert.equal(sync.retryAt, 0);
  advance(29999);
  await run();
  assert.equal(calls, 1);
  advance(1);
  await run();
  await run();
  assert.equal(calls, 2);
  assert.equal(sync.revisions.get(id), revision);
  assert.equal(sync.retries.size, 0);
  assert.equal(sync.flight, null);
  assert.equal(timers.length, 0);
});

test("reinjection upgrades old state without losing acknowledged revisions", async () => {
  let calls = 0;
  const { context, sync, timers, reinject, run } = setup(async () => { calls += 1; });
  await run();
  delete sync.retries;
  reinject();
  await run();
  assert.equal(context.window.__codexPlusWeixinDesktopSync, sync);
  assert.equal(sync.revisions.get(id), revision);
  assert.equal(sync.retries.size, 0);
  assert.equal(calls, 1);
  assert.equal(timers.length, 0);
});

test("a broken selected project does not block good entries or their new revisions", async () => {
  const notified = [], assigned = [];
  let projectReads = 0;
  const { context, state, sync, advance, run } = setup(async ({ threadId }) => notified.push(threadId), {
    state: { projectsByHome: { "local:C:\\codex-home": { desktop: project.id } }, assignments: {} },
    projects: {
      getLocalProjects: async () => {
        projectReads += 1;
        return { desktop: {}, repaired: {} };
      },
    },
    threadProjectAssignments: {
      setProjectless: async () => {},
      assignIfUnassigned: async ([request]) => assigned.push(request),
    },
  });
  context.codexPlusBackendSettings.weixinDesktopSync = [
    { threadId: id, revision, project: { ...project, id: nextRevision } },
    { threadId: secondId, revision, project },
  ];
  await run();
  assert.deepEqual(notified, [secondId]);
  assert.equal(sync.revisions.has(id), false);
  assert.equal(sync.revisions.get(secondId), revision);
  assert.equal(sync.retries.get(id).revision, revision);
  assert.equal(sync.retryAt, 0);
  assert.equal(assigned[0].assignment.projectId, "desktop");
  assert.equal(projectReads, 2);
  await run();
  context.codexPlusBackendSettings.weixinDesktopSync[1].revision = nextRevision;
  await run();
  assert.deepEqual(notified, [secondId, secondId]);
  assert.equal(projectReads, 3);
  assert.equal(sync.revisions.get(secondId), nextRevision);
  state.projectsByHome["local:C:\\codex-home"].repaired = nextRevision;
  advance(29999);
  await run();
  assert.equal(projectReads, 3);
  advance(1);
  await run();
  await run();
  assert.deepEqual(notified, [secondId, secondId, id]);
  assert.equal(assigned[2].assignment.projectId, "repaired");
  assert.equal(projectReads, 4);
  assert.equal(sync.revisions.get(id), revision);
  assert.equal(sync.retries.size, 0);
});

test("a failed notification leaves only its own revision pending", async () => {
  const notified = [];
  const { context, sync, advance, run } = setup(async ({ threadId }) => {
    notified.push(threadId);
    if (threadId === id && notified.length === 1) throw Error("catalog unavailable for this thread");
  });
  context.codexPlusBackendSettings.weixinDesktopSync.push({ threadId: secondId, revision });
  await run();
  await run();
  assert.deepEqual(notified, [id, secondId]);
  assert.equal(sync.revisions.has(id), false);
  assert.equal(sync.revisions.get(secondId), revision);
  advance(30000);
  await run();
  await run();
  assert.deepEqual(notified, [id, secondId, id]);
  assert.equal(sync.revisions.get(id), revision);
  assert.equal(sync.retries.size, 0);
});

test("a changed failed revision can retry immediately", async () => {
  let calls = 0;
  const { context, sync, advance, run } = setup(async () => {
    calls += 1;
    if (calls === 1) throw Error("old revision failed");
  });
  await run();
  context.codexPlusBackendSettings.weixinDesktopSync[0].revision = nextRevision;
  await run();
  assert.equal(calls, 2);
  assert.equal(sync.revisions.get(id), nextRevision);
  assert.equal(sync.retries.size, 0);
  advance(30000);
  await run();
  assert.equal(calls, 2);
});

test("an in-flight notification acknowledges only its captured revision", async () => {
  let calls = 0, release;
  const { context, sync, run } = setup(() => {
    calls += 1;
    if (calls > 1) return Promise.resolve();
    return new Promise((resolve) => { release = resolve; });
  });
  const first = run();
  await new Promise((resolve) => setImmediate(resolve));
  context.codexPlusBackendSettings.weixinDesktopSync[0].revision = nextRevision;
  release();
  await first;
  assert.equal(sync.revisions.get(id), revision);
  await run();
  await run();
  assert.equal(calls, 2);
  assert.equal(sync.revisions.get(id), nextRevision);
});

test("shared module discovery failures back off without acknowledging any entry", async () => {
  let loads = 0;
  const notified = [];
  const { context, sync, advance, run } = setup(async ({ threadId }) => notified.push(threadId));
  const load = context.loadOptionalCodexAppModule;
  context.loadOptionalCodexAppModule = async () => {
    loads += 1;
    if (loads === 1) throw Error("desktop is starting");
    return load();
  };
  context.codexPlusBackendSettings.weixinDesktopSync.push({ threadId: secondId, revision });
  await run();
  await run();
  assert.equal(loads, 1);
  assert.equal(sync.revisions.size, 0);
  assert.equal(sync.retries.size, 0);
  assert.equal(sync.retryAt, 1030000);
  advance(30000);
  await run();
  assert.equal(loads, 2);
  assert.deepEqual(notified, [id, secondId]);
});

test("removed entries release both acknowledged and failed state", async () => {
  const { context, sync, run } = setup(async ({ threadId }) => {
    if (threadId === id) throw Error("pending");
  });
  context.codexPlusBackendSettings.weixinDesktopSync.push({ threadId: secondId, revision });
  await run();
  assert.equal(sync.retries.size, 1);
  assert.equal(sync.revisions.size, 1);
  context.codexPlusBackendSettings.weixinDesktopSync = [];
  await run();
  assert.equal(sync.retries.size, 0);
  assert.equal(sync.revisions.size, 0);
});

test("rejects malformed or unbounded snapshots", async () => {
  let calls = 0;
  const { context, run } = setup(async () => { calls += 1; });
  for (const entries of [null, {}, [null], [{ threadId: "remote:any", revision }],
    [{ threadId: id, revision: "invalid" }], Array.from({ length: 129 }, () => ({ threadId: id, revision }))]) {
    context.codexPlusBackendSettings.weixinDesktopSync = entries;
    await run();
  }
  assert.equal(calls, 0);
});

const reserved = "codex-plus-weixin-reserved-v1";
const project = {
  id: revision, name: "Renamed Weixin", rootPaths: ["C:\\work\\weixin"],
};

test("never registers an unrecognized project", async () => {
  for (const registrationKey of [undefined, reserved]) {
    let notifications = 0, upserts = 0, writes = 0;
    const { context, sync, run } = setup(async () => { notifications += 1; }, {
      projects: {
        getLocalProjects: async () => ({}),
        upsertLocal: async () => { upserts += 1; return true; },
      },
      threadProjectAssignments: {
        setProjectless: async () => { writes += 1; },
        assignIfUnassigned: async () => { writes += 1; },
      },
    });
    context.codexPlusBackendSettings.weixinDesktopSync[0].project = { ...project, registrationKey };
    await run();
    assert.equal(notifications, 0);
    assert.equal(upserts, 0);
    assert.equal(writes, 0);
    assert.equal(sync.revisions.size, 0);
    assert.equal(sync.retries.get(id).revision, revision);
  }
});
test("uses the existing desktop project ID instead of duplicating the server project", async () => {
  for (const registrationKey of [undefined, reserved]) {
    let assigned, upserts = 0;
    const { context, run } = setup(async () => {}, {
      state: { projectsByHome: { "local:C:\\codex-home": { desktop: project.id } }, assignments: {} },
      projects: {
        getLocalProjects: async () => ({ desktop: { id: "desktop", rootPaths: ["c:/WORK/weixin/"] } }),
        upsertLocal: async () => { upserts += 1; },
      },
      threadProjectAssignments: {
        setProjectless: async () => {},
        assignIfUnassigned: async ([request]) => { assigned = request; },
      },
    });
    context.codexPlusBackendSettings.weixinDesktopSync[0].project = { ...project, registrationKey };
    await run();
    assert.equal(assigned.assignment.projectId, "desktop");
    assert.equal(upserts, 0);
    assert.equal(context.window.__codexPlusWeixinDesktopSync.revisions.size, 1);
  }
});

test("missing or ambiguous existing project identities leave the revision pending", async () => {
  for (const mode of ["missing-project", "unmapped-roots", "ambiguous-project", "ambiguous-home"]) {
    let notifications = 0, upserts = 0, writes = 0;
    const mappings = mode === "unmapped-roots" ? {} : { first: project.id };
    if (mode === "ambiguous-project") mappings.second = project.id;
    const projectsByHome = { "local:C:\\codex-home": mappings };
    if (mode === "ambiguous-home") projectsByHome["local:c:/CODEX-home/"] = mappings;
    const { context, sync, run } = setup(async () => { notifications += 1; }, {
      state: { projectsByHome, assignments: {} },
      projects: {
        getLocalProjects: async () => mode === "missing-project" ? {} : {
          first: { id: "first", rootPaths: project.rootPaths },
          second: { id: "second", rootPaths: project.rootPaths },
        },
        upsertLocal: async () => { upserts += 1; },
      },
      threadProjectAssignments: {
        setProjectless: async () => { writes += 1; },
        assignIfUnassigned: async () => { writes += 1; },
      },
    });
    context.codexPlusBackendSettings.weixinDesktopSync[0].project = project;
    await run();
    assert.equal(notifications, 0, mode);
    assert.equal(upserts, 0, mode);
    assert.equal(writes, 0, mode);
    assert.equal(sync.revisions.size, 0, mode);
    assert.equal(sync.retries.get(id).retryAt, 1030000, mode);
  }
});

test("never infers identity from shared roots, other homes or overwrites a saved assignment", async () => {
  for (const mode of ["shared-root", "other-home", "remote-host", "already-assigned"]) {
    let notified = false, upserts = 0, writes = 0;
    const mappings = mode === "shared-root" ? { desktop: id } : { desktop: project.id };
    const { context, run } = setup(async () => { notified = true; }, {
      state: {
        projectsByHome: { [mode === "other-home" ? "local:C:\\other-home"
          : mode === "remote-host" ? "remote:C:\\codex-home" : "local:C:\\codex-home"]: mappings },
        assignments: mode === "already-assigned" ? { [id]: { projectKind: "remote", projectId: "user-choice" } } : {},
      },
      projects: {
        getLocalProjects: async () => ({ desktop: { id: "desktop", rootPaths: project.rootPaths } }),
        upsertLocal: async () => { upserts += 1; },
      },
      threadProjectAssignments: {
        setProjectless: async () => { writes += 1; },
        assignIfUnassigned: async () => { writes += 1; },
      },
    });
    context.codexPlusBackendSettings.weixinDesktopSync[0].project = { ...project, registrationKey: undefined };
    await run();
    assert.equal(notified, mode === "already-assigned");
    assert.equal(upserts, 0, mode);
    assert.equal(writes, 0, mode);
  }
});

test("an unreadable native state response cannot be treated as an unassigned thread", async () => {
  const { context, run } = setup(async () => assert.fail("Must leave unreadable state pending"));
  const module = await context.loadOptionalCodexAppModule();
  class UnreadableClient {
    static getInstance() { return new UnreadableClient(); }
    async post() { return { body: {} }; }
    sendRequest() {}
    onFetchResponse() {}
    cancelStream() {}
  }
  context.loadOptionalCodexAppModule = async () => ({ ...module, arbitraryClient: UnreadableClient });
  context.codexPlusBackendSettings.weixinDesktopSync[0].project = project;
  await run();
  assert.equal(context.window.__codexPlusWeixinDesktopSync.revisions.size, 0);
  assert.equal(context.window.__codexPlusWeixinDesktopSync.retries.get(id).retryAt, 1030000);
});

function createFakeElement(tag) {
  const attrs = new Map();
  const listeners = new Map();
  const el = {
    nodeType: 1,
    tag,
    tagName: String(tag).toUpperCase(),
    open: false,
    parentElement: null,
    nextElementSibling: null,
    childNodes: [],
    get firstElementChild() { return this.childNodes[0] || null; },
    get child() { return this.childNodes[0] || null; },
    textContent: "",
    setAttribute(name, value) {
      attrs.set(name, String(value));
      if (name === "open") this.open = true;
    },
    getAttribute(name) { return attrs.has(name) ? attrs.get(name) : null; },
    hasAttribute(name) { return attrs.has(name); },
    removeAttribute(name) {
      attrs.delete(name);
      if (name === "open") this.open = false;
    },
    matches(selector) {
      const m = /^\[([^=\]]+)(?:="([^"]*)")?\]$/.exec(String(selector).trim());
      if (!m) return false;
      return attrs.has(m[1]) && (m[2] === undefined || attrs.get(m[1]) === m[2]);
    },
    closest(selector) {
      if (selector === "[data-codex-plus-weixin-note] > summary") {
        return this.tagName === "SUMMARY" && this.parentElement?.hasAttribute("data-codex-plus-weixin-note") ? this : null;
      }
      return this.matches(selector) ? this : this.parentElement?.closest?.(selector) || null;
    },
    appendChild(child) {
      child.parentElement = this;
      this.childNodes.push(child);
      return child;
    },
    querySelector(selector) {
      if (selector === ":scope > summary") return this.childNodes.find((c) => c.tagName === "SUMMARY") || null;
      return this.childNodes.find((c) => c.matches?.(selector)) || null;
    },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type).add(fn);
    },
    dispatch(type) {
      for (const fn of listeners.get(type) || []) fn({ target: this });
    },
    remove() {
      if (this.nextElementSibling && this.nextElementSibling.note === this) delete this.nextElementSibling.note;
      this.nextElementSibling = null;
      this.parentElement = null;
    },
  };
  return el;
}

function createFakeParagraph(textContent, initialId = "") {
  const attrs = new Map();
  if (initialId) attrs.set("id", initialId);
  return {
    nodeType: 1,
    tagName: "P",
    textContent,
    note: undefined,
    setAttribute(name, value) { attrs.set(name, String(value)); },
    getAttribute(name) { return attrs.has(name) ? attrs.get(name) : null; },
    hasAttribute(name) { return attrs.has(name); },
    removeAttribute(name) { attrs.delete(name); },
    before(el) {
      this.note = el;
      el.nextElementSibling = this;
    },
  };
}

function createFakeBubble(paragraph) {
  return {
    paragraph,
    querySelector(selector) {
      if (selector.endsWith("p:last-child")) return this.paragraph;
      if (selector === "[data-codex-plus-weixin-note]") return this.paragraph?.note || null;
      if (selector === "[data-codex-plus-weixin-note-body]") {
        return this.paragraph?.hasAttribute("data-codex-plus-weixin-note-body") ? this.paragraph : null;
      }
      return null;
    },
    querySelectorAll(selector) {
      if (selector === "[data-codex-plus-weixin-note-body]") {
        return this.paragraph?.hasAttribute("data-codex-plus-weixin-note-body") ? [this.paragraph] : [];
      }
      return [];
    },
  };
}

test("assembled Weixin extension refreshes through Rspack and retries from the heartbeat", async () => {
  const notified = [], assigned = [];
  const { context, state, advance, sync } = setup(async ({ threadId }) => {
    notified.push(threadId);
    if (notified.length === 1) throw Error("catalog busy");
  }, {
    projects: { getLocalProjects: async () => ({ desktop: {} }) },
    executionPaths: { readCodexHome: async () => "C:/codex-home" },
    threadProjectAssignments: {
      readMemberships: async () => ({ assignments: state.assignments }),
      setProjectless: async () => {},
      assignIfUnassigned: async ([request]) => assigned.push(request),
    },
    applicationState: { read: async () => ({ value: state.projectsByHome }) },
  });
  const { arbitraryExport: appServices } = await context.loadOptionalCodexAppModule();
  context.loadOptionalCodexAppModule = async () => null;
  const runtimeSrc = "app://-/assets/348410.792d1c9584.js";
  const marker = "WEIXIN_ATTACHMENTS " + "a".repeat(32);
  const note = `[微信专注回传 ${marker}]仅当上面的用户请求交付图片或文件时，使用 ${marker} []。[/微信专注回传说明]`;
  const paragraphs = [note, "用户原文" + note, note.replace("a".repeat(32), "b".repeat(32)), note + "继续"].map((t) => createFakeParagraph(t));
  const bubbles = paragraphs.map((p) => createFakeBubble(p));
  const winListeners = [];
  context.window.addEventListener = (type, fn, capture) => winListeners.push({ type, fn, capture });
  context.window.removeEventListener = (type, fn, capture) => {
    const idx = winListeners.findIndex((item) => item.type === type && item.fn === fn && item.capture === capture);
    if (idx >= 0) winListeners.splice(idx, 1);
  };
  let styleRemoved = false;
  context.ensureCodexPlusScopedStyle = (_id, css) => {
    assert.match(css, /:not\(\[open\]\) \+ \[data-codex-plus-weixin-note-body\]/);
    assert.doesNotMatch(css, /\+ p:last-child/);
    assert.match(css, /user-select:\s*none/);
    assert.match(css, /::-webkit-details-marker/);
    assert.match(css, /summary::before/);
    assert.match(css, /summary:hover/);
    assert.match(css, /summary:focus-visible/);
    return { remove() { styleRemoved = true; } };
  };
  context.markCodexPlusExtensionNode = (node, key) => { node.owner = key; node.setAttribute("data-codex-plus-ext", key); };
  context.scheduleCodexPlusMessageSlotsRefresh = () => vm.runInContext("codexPlusWeixinMessageRefresh?.()", context);
  context.document = {
    createElement: (tag) => createFakeElement(tag),
    querySelectorAll: (selector) => {
      if (selector === "[data-user-message-bubble]") return bubbles;
      if (selector === "[data-codex-plus-weixin-note]") return paragraphs.map((p) => p.note).filter(Boolean);
      if (selector === "[data-codex-plus-weixin-note-body]") return paragraphs.filter((p) => p.hasAttribute("data-codex-plus-weixin-note-body"));
      return [{ src: "app://-/assets/not-an-entry.js" }, { src: runtimeSrc }];
    },
  };
  context.importWebpackEntry = async (src) => {
    assert.equal(src, runtimeSrc);
    return {
      __webpack_require__: Object.assign(() => assert.fail("must not run module factories"), {
        c: { host: { exports: { appServices, setAppServices() {} } } },
        m: {},
      }),
    };
  };
  assert.ok(assembled.includes(source.trim()), "the distributed renderer contains the current synchronization code");
  assert.match(assembled, /id: "weixin-desktop-sync"[^}]+apply: codexPlusWeixinDesktopSyncExtension/);
  const rspackStart = assembled.indexOf("  let codexRspackRuntimeFound = null;");
  const rspackExportsStart = assembled.indexOf("  function codexRspackModuleExports(", rspackStart);
  const rspackEnd = assembled.indexOf("\n  }", rspackExportsStart) + "\n  }".length;
  assert.ok(rspackStart >= 0 && rspackExportsStart > rspackStart && rspackEnd > rspackExportsStart,
    "the distributed renderer contains the rspack runtime helpers");
  const rspackHelpers = assembled.slice(rspackStart, rspackEnd).replace("await import(src)", "await importWebpackEntry(src)");
  const start = assembled.indexOf("  function codexPlusWeixinDesktopSyncExtension(");
  const end = assembled.indexOf("\n  }", start) + "\n  }".length;
  vm.runInContext(`let codexPlusWeixinSyncHeartbeat = null;
    ${rspackHelpers}
    ${source}
    ${assembled.slice(start, end)}
    window.install = codexPlusWeixinDesktopSyncExtension;
    window.heartbeat = () => codexPlusWeixinSyncHeartbeat?.();`, context);
  const handlers = new Map();
  let dispose;
  context.window.install({
    on(event, callback) { handlers.set(event, callback); },
    effect(install) { dispose = install(); },
  });
  assert.ok(handlers.has("settings/loaded"));
  const disclosure = paragraphs[0].note;
  assert.equal(disclosure.tag, "details");
  assert.equal(disclosure.owner, "weixin-desktop-sync");
  assert.equal(disclosure.child.textContent, "微信附件回传说明");
  assert.equal(disclosure.child.getAttribute("aria-expanded"), "false");
  assert.equal(disclosure.child.getAttribute("aria-controls"), paragraphs[0].getAttribute("id"));
  assert.equal(paragraphs[0].getAttribute("data-codex-plus-weixin-note-body"), marker);
  assert.ok(paragraphs.slice(1).every((p) => !p.note && !p.hasAttribute("data-codex-plus-weixin-note-body")));
  assert.equal(winListeners.length, 1);
  assert.equal(winListeners[0].type, "keydown");
  assert.equal(winListeners[0].capture, true);
  context.scheduleCodexPlusMessageSlotsRefresh();
  assert.equal(paragraphs[0].note, disclosure);
  assert.equal(paragraphs[0].textContent, note);
  context.codexPlusBackendSettings.weixinDesktopSync[0].project = project;
  handlers.get("settings/loaded")();
  await sync.flight;
  assert.deepEqual(notified, [id], "an unregistered project does not suppress a native refresh");
  assert.equal(sync.revisions.has(id), false);
  assert.equal(assigned.length, 0);

  state.projectsByHome = { "local:C:/codex-home": { desktop: project.id } };
  advance(30000);
  context.window.heartbeat();
  await sync.flight;
  assert.deepEqual(notified, [id, id]);
  assert.equal(assigned[0].assignment.projectId, "desktop");
  assert.equal(sync.revisions.get(id), revision);

  dispose();
  assert.ok(styleRemoved);
  assert.ok(!paragraphs[0].note);
  assert.ok(!paragraphs[0].hasAttribute("data-codex-plus-weixin-note-body"));
  assert.equal(paragraphs[0].getAttribute("id"), null);
  assert.equal(winListeners.length, 0);
  context.codexPlusBackendSettings.weixinDesktopSync[0].revision = nextRevision;
  context.window.heartbeat();
  assert.deepEqual(notified, [id, id], "disabling the extension removes its heartbeat listener");
});

function setupNotesExtension({ loaded = true, entries = [], paragraphs = [] } = {}) {
  const bubbles = paragraphs.map((p) => createFakeBubble(p));
  const winListeners = [];
  const styleEvents = [];
  const observerStates = [];
  let lang = "zh";
  const dict = {
    en: { "微信附件回传说明": "WeChat attachment delivery instructions" },
    "zh-tw": { "微信附件回传说明": "微信附件回傳說明" },
  };
  const context = vm.createContext({
    window: {
      addEventListener(type, fn, capture) { winListeners.push({ type, fn, capture }); },
      removeEventListener(type, fn, capture) {
        const idx = winListeners.findIndex((item) => item.type === type && item.fn === fn && item.capture === capture);
        if (idx >= 0) winListeners.splice(idx, 1);
      },
    },
    document: {
      createElement: (tag) => createFakeElement(tag),
      querySelectorAll: (selector) => {
        if (selector === "[data-user-message-bubble]") return bubbles;
        if (selector === "[data-codex-plus-weixin-note]") return paragraphs.map((p) => p.note).filter(Boolean);
        if (selector === "[data-codex-plus-weixin-note-body]") return paragraphs.filter((p) => p.hasAttribute("data-codex-plus-weixin-note-body"));
        return [];
      },
    },
    Date,
    codexPlusBackendSettingsLoaded: loaded,
    codexPlusBackendSettings: { weixinDesktopSync: entries },
    codexPlusT: (zh) => dict[lang]?.[zh] || zh,
    ensureCodexPlusScopedStyle: (styleId) => {
      styleEvents.push(`install:${styleId}`);
      return { remove() { styleEvents.push(`remove:${styleId}`); } };
    },
    markCodexPlusExtensionNode: (node, key) => { node.setAttribute("data-codex-plus-ext", key); },
    scheduleCodexPlusMessageSlotsRefresh: () => {
      const hasRefresh = vm.runInContext("typeof codexPlusWeixinMessageRefresh === 'function'", context);
      observerStates.push(hasRefresh);
      if (hasRefresh) vm.runInContext("codexPlusWeixinMessageRefresh()", context);
    },
  });
  const start = assembled.indexOf("  function codexPlusWeixinDesktopSyncExtension(");
  const end = assembled.indexOf("\n  }", start) + "\n  }".length;
  vm.runInContext(`let codexPlusWeixinSyncHeartbeat = null;
    ${source}
    ${assembled.slice(start, end)}
    window.install = codexPlusWeixinDesktopSyncExtension;
    window.matchWeixinNoteMarker = matchWeixinNoteMarker;
    window.refreshWeixinMessageNotes = refreshWeixinMessageNotes;
    window.getRefresh = () => codexPlusWeixinMessageRefresh;`, context);
  const handlers = new Map();
  let dispose;
  context.window.install({
    on(event, callback) { handlers.set(event, callback); },
    effect(install) { dispose = install(); },
  });
  return {
    context, bubbles, winListeners, styleEvents, observerStates, handlers,
    setLang(next) { lang = next; },
    dispose: () => dispose(),
  };
}

test("focused desktop sessions fold notes when Weixin is bound but nothing is queued for sync", () => {
  const marker = "WEIXIN_ATTACHMENTS " + "d".repeat(32);
  const note = `[微信专注回传 ${marker}]\n仅当上面的用户请求交付图片或文件时，使用 ${marker} []。[/微信专注回传说明]`;
  for (const settings of [{ weixinConnectEnabled: true }, { weixinConnectEnabled: false, weixinConnectAccountId: "bot" }]) {
    const paragraph = createFakeParagraph(note);
    const h = setupNotesExtension({ loaded: true, entries: [], paragraphs: [paragraph] });
    assert.equal(h.context.window.getRefresh(), null);
    Object.assign(h.context.codexPlusBackendSettings, settings);
    h.handlers.get("settings/loaded")();
    assert.equal(typeof h.context.window.getRefresh(), "function");
    assert.ok(paragraph.note, "专注电脑端已有会话时也要折叠说明");
    h.dispose();
  }
});

test("without synced Weixin sessions, note folding stays inactive and toggles on settings changes", () => {
  const marker = "WEIXIN_ATTACHMENTS " + "c".repeat(32);
  const note = `[微信专注回传 ${marker}]\n仅当上面的用户请求交付图片或文件时，使用 ${marker} []。[/微信专注回传说明]`;
  const paragraph = createFakeParagraph(note);
  const h = setupNotesExtension({ loaded: false, entries: [{ threadId: id, revision }], paragraphs: [paragraph] });
  assert.equal(h.context.window.getRefresh(), null, "设置未加载时不启用刷新函数");
  assert.deepEqual(h.observerStates, [], "未启用时不触发消息观察器");
  assert.deepEqual(h.styleEvents, []);
  assert.equal(h.winListeners.length, 0);
  assert.equal(paragraph.note, undefined);

  // 设置加载完成但没有微信同步会话，仍不启用观察器。
  h.context.codexPlusBackendSettingsLoaded = true;
  h.context.codexPlusBackendSettings.weixinDesktopSync = [];
  h.handlers.get("settings/loaded")();
  assert.equal(h.context.window.getRefresh(), null);
  assert.deepEqual(h.observerStates, []);
  assert.equal(h.winListeners.length, 0);

  // 出现微信同步会话后自动启用。
  h.context.codexPlusBackendSettings.weixinDesktopSync = [{ threadId: id, revision }];
  h.handlers.get("settings/changed")();
  assert.equal(typeof h.context.window.getRefresh(), "function");
  assert.deepEqual(h.observerStates, [true]);
  assert.equal(h.winListeners.length, 1);
  assert.ok(paragraph.note);
  assert.equal(paragraph.getAttribute("data-codex-plus-weixin-note-body"), marker);

  // 同步会话清空后自动关闭并清理 DOM、样式和监听。
  h.context.codexPlusBackendSettings.weixinDesktopSync = [];
  h.handlers.get("settings/loaded")();
  assert.equal(h.context.window.getRefresh(), null);
  assert.deepEqual(h.observerStates, [true, false]);
  assert.equal(h.winListeners.length, 0);
  assert.equal(paragraph.note, undefined);
  assert.equal(paragraph.hasAttribute("data-codex-plus-weixin-note-body"), false);
  assert.equal(paragraph.getAttribute("id"), null);
  assert.deepEqual(h.styleEvents, ["install:codex-plus-weixin-message-notes", "remove:codex-plus-weixin-message-notes"]);
  h.dispose();
});

test("reusing a paragraph resets open state, non-matching paragraphs clean up, keyboard capture and i18n update work", () => {
  const markerA = "WEIXIN_ATTACHMENTS " + "a".repeat(32);
  const markerB = "WEIXIN_ATTACHMENTS " + "b".repeat(32);
  const noteA = `[微信专注回传 ${markerA}]\n仅当上面的用户请求交付图片或文件时，使用 ${markerA} []。[/微信专注回传说明]`;
  const noteB = `[微信专注回传 ${markerB}]\n仅当上面的用户请求交付图片或文件时，使用 ${markerB} []。[/微信专注回传说明]`;
  const paragraph = createFakeParagraph(noteA, "existing-p-id");
  const h = setupNotesExtension({ loaded: true, entries: [{ threadId: id, revision }], paragraphs: [paragraph] });

  const firstDetails = paragraph.note;
  const firstSummary = firstDetails.child;
  assert.equal(firstDetails.getAttribute("data-codex-plus-weixin-note"), markerA);
  assert.equal(firstSummary.getAttribute("aria-controls"), "existing-p-id");
  assert.equal(firstSummary.getAttribute("aria-expanded"), "false");

  // window 捕获阶段 Enter / Space 切换展开状态并阻断向 Codex 输入框传播。
  let prevented = 0, stopped = 0;
  h.winListeners[0].fn({
    key: "Enter",
    target: firstSummary,
    preventDefault() { prevented += 1; },
    stopPropagation() { stopped += 1; },
  });
  assert.equal(prevented, 1);
  assert.equal(stopped, 1);
  assert.equal(firstDetails.open, true);
  assert.equal(firstSummary.getAttribute("aria-expanded"), "true");

  // 同一条说明再次刷新保持展开状态。
  h.context.window.refreshWeixinMessageNotes();
  assert.equal(paragraph.note, firstDetails);
  assert.equal(firstDetails.open, true);

  // 语言切换后标题实时更新（简中 -> 英文 -> 繁中 -> 简中）。
  h.setLang("en");
  h.handlers.get("locale/change")();
  assert.equal(firstSummary.textContent, "WeChat attachment delivery instructions");
  h.setLang("zh-tw");
  h.handlers.get("settings/loaded")();
  assert.equal(firstSummary.textContent, "微信附件回傳說明");
  h.setLang("zh");
  h.handlers.get("locale/change")();
  assert.equal(firstSummary.textContent, "微信附件回传说明");

  // 段落被复用成另一条说明时，展开状态不能带过去。
  paragraph.textContent = noteB;
  h.context.window.refreshWeixinMessageNotes();
  const secondDetails = paragraph.note;
  assert.notEqual(secondDetails, firstDetails);
  assert.equal(secondDetails.open, false);
  assert.equal(secondDetails.getAttribute("data-codex-plus-weixin-note"), markerB);
  assert.equal(secondDetails.child.getAttribute("aria-expanded"), "false");
  assert.equal(paragraph.getAttribute("data-codex-plus-weixin-note-body"), markerB);

  // Space 也能展开，原生 toggle 也能同步 aria-expanded。
  h.winListeners[0].fn({
    key: " ",
    target: secondDetails.child,
    preventDefault() { prevented += 1; },
    stopPropagation() { stopped += 1; },
  });
  assert.equal(secondDetails.open, true);
  assert.equal(secondDetails.child.getAttribute("aria-expanded"), "true");
  secondDetails.open = false;
  secondDetails.dispatch("toggle");
  assert.equal(secondDetails.child.getAttribute("aria-expanded"), "false");

  // 段落不再匹配时移除控件和标记属性，保留原本就有的 id，避免把普通正文藏住。
  paragraph.textContent = "普通用户正文：" + "很长的文字".repeat(200);
  h.context.window.refreshWeixinMessageNotes();
  assert.equal(paragraph.note, undefined);
  assert.equal(paragraph.hasAttribute("data-codex-plus-weixin-note-body"), false);
  assert.equal(paragraph.getAttribute("id"), "existing-p-id");

  h.dispose();
  assert.equal(h.winListeners.length, 0);
});

test("contract: jiajia_focus.rs prompt template matches folding rule regardless of middle wording", () => {
  const rustSource = fs.readFileSync(
    path.join(__dirname, "../../crates/codex-plus-core/src/connect/jiajia_focus.rs"),
    "utf8",
  );
  const headerMatch = /const EXPORT_HEADER:\s*&str\s*=\s*"([^"]+)";/.exec(rustSource);
  const keywordMatch = /const EXPORT_KEYWORD:\s*&str\s*=\s*"([^"]+)";/.exec(rustSource);
  assert.ok(headerMatch && keywordMatch, "应能从 jiajia_focus.rs 读到 EXPORT_HEADER 与 EXPORT_KEYWORD");

  const fnStart = rustSource.indexOf("async fn send_focus_turn(");
  assert.ok(fnStart >= 0, "应能定位 send_focus_turn");
  const promptStart = rustSource.indexOf("let prompt = format!(", fnStart);
  assert.ok(promptStart >= 0, "应能定位 send_focus_turn 中的 prompt 模板");
  const literalMatch = /let prompt = format!\(\s*"((?:[^"\\]|\\[\s\S])*)"/.exec(rustSource.slice(promptStart));
  assert.ok(literalMatch, "应能解析 prompt 格式字符串字面量");

  // 还原 Rust 字符串续行与转义换行，再填入示例变量；不断言中间措辞，防止 #3893 调整文案导致误报。
  const rawTemplate = literalMatch[1]
    .replace(/\\\r?\n[ \t]*/g, "")
    .replace(/\\n/g, "\n");
  const marker = `${keywordMatch[1]}${"0123456789abcdef".repeat(2)}`;
  const renderedPrompt = rawTemplate
    .replaceAll("{text}", "请帮我导出截图")
    .replaceAll("{EXPORT_HEADER}", headerMatch[1])
    .replaceAll("{marker}", marker)
    .replaceAll("{workspace}", JSON.stringify("/tmp/weixin-workspace"))
    .replaceAll("{example}", '{"kind":"image","path":"result.png"}')
    .replace(/\{[a-zA-Z0-9_]+\}/g, "placeholder");
  const noteParagraph = renderedPrompt.split("\n\n").slice(1).join("\n\n");

  assert.ok(noteParagraph.startsWith(`[${headerMatch[1]} ${marker}]\n仅当上面的用户请求交付图片或文件时，`));
  assert.ok(noteParagraph.includes(`${marker} [`));
  assert.ok(noteParagraph.endsWith("[/微信专注回传说明]"));

  const paragraph = createFakeParagraph(noteParagraph);
  const h = setupNotesExtension({ loaded: true, entries: [{ threadId: id, revision }], paragraphs: [paragraph] });
  assert.ok(paragraph.note, "jiajia_focus.rs 生成的回传说明必须被折叠");
  assert.equal(paragraph.note.getAttribute("data-codex-plus-weixin-note"), marker);
  assert.equal(paragraph.getAttribute("data-codex-plus-weixin-note-body"), marker);

  // 模拟未来修改模板中间措辞（保留开头首句、标记和结尾），折叠规则仍须匹配。
  const reworded = `[${headerMatch[1]} ${marker}]\n仅当上面的用户请求交付图片或文件时，中间措辞可以任意改写，末尾用 ${marker} [{"kind":"file","path":"out.txt"}] 输出。[/微信专注回传说明]`;
  assert.equal(h.context.window.matchWeixinNoteMarker(reworded), marker);
  h.dispose();
});
