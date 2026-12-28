import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const shard = (name: string) => readFileSync(new URL(`../../../assets/inject/renderer-inject/${name}`, import.meta.url), "utf8");
const refs = shard("60-plugin-marketplace.js");
const deletion = shard("80-session-share.js");
const actionGroups = shard("90-action-groups.js");
const extensionHost = shard("92-extension-host.js");
const refHelpers = refs.slice(refs.indexOf("  function isClientNewThreadId(value)"), refs.indexOf("  if (window.__CODEX_PLUS_TEST_SESSION_REF__)"));
const singleFunction = (source: string, name: string) => source.match(new RegExp(`^  (?:async )?function ${name}\\([^]*?^  \\}`, "m"))?.[0] ?? "";
const uuid = "11111111-1111-4111-8111-111111111111";
const otherUuid = "22222222-2222-4222-8222-222222222222";

class Element {
  nodeType = 1;
  attributes = new Map<string, string>();
  parentElement: Element | null = null;
  // 有 parentElement 时所在区域：侧栏列表（aside）或导航栏（nav rail）。
  region: "aside" | "rail" = "aside";
  visible = true;
  disabled = false;
  removed = false;
  clicks = 0;
  textContent = "";
  __reactFiber$fixture: any = null;
  constructor(attributes: Record<string, string> = {}) { for (const [key, value] of Object.entries(attributes)) this.attributes.set(key, value); }
  getAttribute(key: string) { return this.attributes.get(key) ?? null; }
  setAttribute(key: string, value: string) { this.attributes.set(key, value); }
  removeAttribute(key: string) { this.attributes.delete(key); }
  querySelector() { return null; }
  querySelectorAll(_selector?: string): Element[] { return []; }
  get isConnected() { return !this.removed; }
  closest(selector: string): Element | null {
    if (selector === "[data-app-action-sidebar-thread-id]" && this.getAttribute("data-app-action-sidebar-thread-id") !== null) return this;
    if (selector.includes("data-codex-plus-ext") && this.getAttribute("data-codex-plus-ext")) return this;
    if (!this.parentElement) return null;
    if (selector.includes("aside") && this.region === "aside") return this.parentElement;
    if (selector.includes("nav") && this.region === "rail") return this.parentElement;
    return null;
  }
  contains() { return false; }
  blur() {}
  remove() { this.removed = true; }
  click() { this.clicks += 1; }
}

function row(id = uuid, host: string | null = null, props: any = null) {
  const element = new Element({ "data-app-action-sidebar-thread-id": id, href: `/thread/${id}` });
  if (host !== null) element.setAttribute("data-app-action-sidebar-thread-host-id", host);
  element.__reactFiber$fixture = { pendingProps: props, memoizedProps: null, return: null };
  return element;
}

function refFixture() {
  const context = vm.createContext({ selectors: { threadTitle: ".title" } });
  vm.runInContext(refHelpers, context);
  return (element: Element) => JSON.parse(JSON.stringify(context.sessionRefFromRow(element)));
}

// 26.930 静态原生合同：sidebarThreadRow({id,hostId,active})；kDo 的
// {conversationId,hostId,threadSummary} 以 hostId ?? threadSummary?.hostId 配对；
// 行组件还构造 {hostId,threadId:conversationId} locator。不是从 UUID 猜本机。
test("session host resolves paired native locators and thread summaries", () => {
  const resolve = refFixture();
  for (const props of [
    { conversationId: uuid, hostId: "local" },
    { threadId: uuid, hostId: "local" },
    { id: uuid, hostId: "local" },
    { conversationId: uuid, threadSummary: { id: uuid, hostId: "local" } },
    { conversationId: uuid, threadSummary: { hostId: "local" } },
    { thread: { id: uuid, hostId: "local" } },
    { children: { props: { threadId: uuid, hostId: "local" } } },
    { threadId: `local:${uuid}` },
  ]) assert.equal(resolve(row(uuid, null, props)).host_id, "local", JSON.stringify(props));
  assert.equal(resolve(row(uuid, null, { thread: { id: uuid, hostId: "ssh:fixture" } })).host_id, "ssh:fixture");
  assert.equal(resolve(row(`local:${uuid}`)).host_id, "local");
});

test("unknown, unrelated and conflicting host metadata remains refused", () => {
  const resolve = refFixture();
  for (const props of [
    null,
    { hostId: "local" },
    { threadId: otherUuid, hostId: "local" },
    { conversationId: uuid, hostId: "local", threadSummary: { id: uuid, hostId: "ssh:fixture" } },
    { conversationId: uuid, threadId: otherUuid, hostId: "local" },
    { conversationId: uuid, threadSummary: { id: otherUuid, hostId: "local" } },
  ]) assert.equal(resolve(row(uuid, null, props)).host_id, null, JSON.stringify(props));
  assert.equal(resolve(row(`local:${uuid}`, null, { threadId: uuid, hostId: "ssh:fixture" })).host_id, null);
  const element = row(uuid);
  element.__reactFiber$fixture.return = { pendingProps: { conversationId: otherUuid, hostId: "local" }, return: null };
  assert.equal(resolve(element).host_id, null);
});

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}
const flush = () => new Promise<void>((done) => setImmediate(done));

function deleteFixture() {
  const rows = [row(uuid, "local"), row(otherUuid, "local")];
  const button = new Element();
  const native = new Element({ "aria-label": "New chat" }); native.parentElement = new Element();
  const outside = new Element({ "aria-label": "New chat" });
  const extension = new Element({ "aria-label": "New chat", "data-codex-plus-ext": "fixture" }); extension.parentElement = new Element();
  const buttons = [native, outside, extension];
  const request = deferred<any>();
  const confirmations: string[] = [], requests: any[] = [], diagnostics: any[] = [], toasts: string[] = [], timers: number[] = [], refreshes: any[] = [];
  let reloads = 0;
  const settings: Record<string, unknown> = {};
  const location: any = { href: "", pathname: "", search: "", hash: "", reload: () => { reloads += 1; } };
  const setLocation = (href: string) => { const url = new URL(href); Object.assign(location, { href: url.href, pathname: url.pathname, search: url.search, hash: url.hash }); };
  const activate = (id: string) => {
    setLocation(`app://-/thread/${id}`);
    rows.forEach((element) => element.setAttribute("data-app-action-sidebar-thread-active", String(element.getAttribute("data-app-action-sidebar-thread-id") === id)));
  };
  activate(uuid);
  // 删除后隐藏行用的样式表（#2614）：stub 只需支持按 id 取回与追加到 head。
  const styles = new Map<string, Element & { id?: string }>();
  const listeners = new Map<string, Function>();
  const head = { appendChild: (node: Element & { id?: string }) => { node.removed = false; node.remove = () => { node.removed = true; styles.delete(node.id ?? ""); }; styles.set(node.id ?? "", node); return node; } };
  const context = vm.createContext({ Element, HTMLElement: Element, URL, window: { location },
    CSS: { escape: (value: string) => value.replace(/["\\]/g, "\\$&") },
    document: {
      activeElement: null, querySelectorAll: () => buttons, head,
      addEventListener: (name: string, callback: Function) => listeners.set(name, callback),
      removeEventListener: (name: string, callback: Function) => { if (listeners.get(name) === callback) listeners.delete(name); },
      querySelector: (selector: string) => rows.find((element) => element.isConnected && selector.includes("data-codex-plus-deleted-session-row") && element.getAttribute("data-codex-plus-deleted-session-row") !== null) ?? null,
      getElementById: (id: string) => styles.get(id) ?? null,
      createElement: () => new Element(),
    }, selectors: { threadTitle: ".title", sidebarThread: "[data-app-action-sidebar-thread-id]" },
    sessionRows: () => rows.filter((element) => element.isConnected),
    visibleElement: (element: Element) => element.visible && element.isConnected,
    isExtensionUiNode: (element: Element) => !!element.getAttribute("data-codex-plus-ext"),
    codexPlusSettings: () => settings,
    confirmDelete: (title: string) => { confirmations.push(title); return Promise.resolve(true); },
    postJson: (_path: string, ref: any) => { requests.push(ref); return request.promise; },
    showToast: (text: string) => { toasts.push(text); },
    sendCodexPlusDiagnostic: (event: string, details: any) => { diagnostics.push({ event, details }); },
    setTimeout: (_fn: Function, delay: number) => { timers.push(delay); return 1; },
    rpc: { sendRequest: (method: string, params: any) => { refreshes.push({ method, params }); return Promise.resolve({}); } },
  });
  vm.runInContext(`${refHelpers}\n${singleFunction(refs, "locationThreadId")}\n${singleFunction(refs, "currentSessionRef")}\n${deletion.slice(deletion.indexOf("  function rowHref(row)"), deletion.indexOf("  async function exportMarkdown(ref)"))}\n${singleFunction(deletion, "uncreatedSessionActionFromRow")}\n${singleFunction(deletion, "deleteUncreatedSession")}\n${singleFunction(deletion, "installDeleteButtonEventDelegation")}\n${singleFunction(deletion, "refreshRecentConversationsForHost")}\nfunction signal(e,t){return rpc.sendRequest(e,t)}; loadOptionalCodexAppModule=async()=>({signal});`, context);
  const begin = async (element = rows[0]) => { context.openDeleteConfirmForRow(element, button, context.sessionRefFromRow(element), { preventDefault() {}, stopPropagation() {}, stopImmediatePropagation() {} }); await flush(); };
  const finish = async (result = { status: "local_deleted", session_id: requests[0]?.session_id, message: "deleted" }) => { request.resolve(result); await flush(); };
  return { context, settings, rows, native, buttons, button, listeners, requests, confirmations, diagnostics, timers, toasts, refreshes, styles, begin, finish, activate, setLocation, reloads: () => reloads };
}

function uncreatedFixture(prefix = "local:") {
  const f = deleteFixture();
  const clientId = `client-new-thread:${uuid}`;
  const rawId = `${prefix}${clientId}`;
  const pending = { clientThreadId: clientId, hostId: "local", status: "failed" };
  const calls: string[] = [];
  const binding = {
    dataAttributes: { "data-app-action-sidebar-thread-id": rawId },
    onArchive: () => { calls.push(clientId); },
  };
  const owner = { pending };
  const element = row(rawId, "local");
  element.__reactFiber$fixture.return = {
    memoizedProps: binding,
    return: { memoizedProps: owner, return: null },
  };
  f.rows[0] = element;
  return { ...f, element, binding, owner, pending, calls, clientId, rawId };
}

function attachButtonFixture(id: string) {
  class ActionElement extends Element {
    dataset: Record<string, string> = {};
    children: ActionElement[] = [];
    className = "";
    appendChild(child: ActionElement) {
      child.parentElement = this;
      this.children.push(child);
      return child;
    }
  }
  const element = new ActionElement({ "data-app-action-sidebar-thread-id": id });
  const body = new ActionElement();
  const mounted: string[] = [];
  const items = [
    { id: "delete", scriptKey: "builtin:session-delete", placement: "inline" },
    { id: "export", scriptKey: "builtin:session-export", placement: "menu" },
    { id: "custom-inline", scriptKey: "fixture", placement: "inline" },
  ].map((item) => ({ ...item, onMount: () => mounted.push(item.id), onActivate() {} }));
  const context = vm.createContext({
    Element: ActionElement,
    selectors: { threadTitle: ".title" },
    document: { body, createElement: () => new ActionElement() },
    codexPlusBackendSettings: {},
    codexPlusRegistry: { rowActions: items },
    codexPlusExtensionItems: (registered: unknown) => registered,
    actionGroupClass: "actions",
    actionButtonClass: "action",
    moreButtonClass: "more",
    moreMenuClass: "menu",
    codexActionGroupVersion: "fixture",
    removeActionGroups: () => { element.children = []; },
    actionGroupFromRow: () => null,
    configureSvgActionButton() {},
    ellipsisIconSvg: () => "",
    sessionRowActionIconMarkup: () => "",
    applyNativeSessionActionStyle() {},
    installMoreButtonEvents() {},
    installSessionMoreMenuAutoClose() {},
    installActionButtonEvents() {},
    syncNativeSessionActionStyle() {},
    installNativeSessionActionStyleSync() {},
    syncActionGroupLayout() {},
    setTimeout() {},
    runCodexPlusExtensionCallback: (_key: string, _name: string, callback: Function) => ({ ok: true, value: callback() }),
    markCodexPlusExtensionNode: (node: ActionElement, key: string) => node.setAttribute("data-codex-plus-ext", key),
    createSessionMoreMenuItem: () => new ActionElement(),
  });
  vm.runInContext(`${refHelpers}\n${singleFunction(actionGroups, "sessionRowActionItems")}\n${singleFunction(extensionHost, "appendCodexPlusExtensionRowActions")}\n${singleFunction(actionGroups, "attachButton")}`, context);
  context.attachButton(element);
  const inline = element.children.flatMap((group) => group.children)
    .map((button) => button.getAttribute("data-codex-plus-row-action")).filter(Boolean);
  const menu = body.children.flatMap((container) => container.children)
    .map((item) => item.dataset.codexPlusExtensionItem);
  return { element, inline, menu, mounted };
}

test("attachButton mounts only native deletion on an uncreated row", () => {
  for (const prefix of ["", "local:"]) {
    const f = attachButtonFixture(`${prefix}client-new-thread:${uuid}`);
    assert.deepEqual(f.inline, ["delete"]);
    assert.deepEqual(f.menu, []);
    assert.deepEqual(f.mounted, ["delete"]);
    assert.equal(f.element.children.length, 1);
  }
});

test("attachButton leaves unknown rows without actions and preserves formal row actions", () => {
  const unknown = attachButtonFixture("");
  assert.deepEqual(unknown.inline, []);
  assert.deepEqual(unknown.menu, []);
  assert.equal(unknown.element.children.length, 0);
  const formal = attachButtonFixture(uuid);
  assert.deepEqual(formal.inline, ["delete", "custom-inline"]);
  assert.deepEqual(formal.menu, ["export"]);
  assert.deepEqual(formal.mounted, ["delete", "custom-inline"]);
});

test("uncreated deletion invokes the native pending action without deleting its UUID suffix", async () => {
  for (const prefix of ["", "local:"]) {
    const f = uncreatedFixture(prefix);
    // 草稿没有撤销备份，即使普通本机会话启用快速删除也仍要确认。
    f.settings.sessionDeleteSkipConfirm = true;
    await f.begin();
    assert.deepEqual(f.calls, [f.clientId]);
    assert.equal(f.confirmations.length, 1);
    assert.equal(f.requests.length, 0, "临时 id 及其 UUID 后缀都不能发给 /delete");
    assert.equal(f.refreshes.length, 0);
    assert.equal(f.styles.size, 0, "草稿不能写入按正式 UUID 匹配的隐藏表");
    assert.equal(f.element.removed, false, "清理交给原生状态操作，不直接移除 DOM");
    assert.match(f.toasts.join(" "), /已关闭未创建成功/);
  }
});

test("uncreated deletion cancellation leaves the native pending state untouched", async () => {
  const f = uncreatedFixture();
  f.context.confirmDelete = () => Promise.resolve(false);
  await f.begin();
  assert.equal(f.calls.length, 0);
  assert.equal(f.requests.length, 0);
  assert.equal(f.element.removed, false);
  assert.equal(f.toasts.length, 0);
});

test("uncreated deletion rechecks identity after confirmation", async () => {
  const changes: Array<(f: ReturnType<typeof uncreatedFixture>) => void> = [
    (f) => { f.element.setAttribute("href", `/thread/${uuid}`); },
    (f) => { f.element.setAttribute("data-app-action-sidebar-thread-id", uuid); },
    (f) => { f.owner.pending = { ...f.pending }; },
    (f) => { f.element.setAttribute("data-app-action-sidebar-thread-host-id", "ssh:fixture"); },
    (f) => { f.element.removed = true; },
  ];
  for (const change of changes) {
    const f = uncreatedFixture();
    const confirmation = deferred<boolean>();
    f.context.confirmDelete = () => confirmation.promise;
    await f.begin();
    assert.equal(f.calls.length, 0);
    change(f);
    confirmation.resolve(true);
    await flush();
    assert.equal(f.calls.length, 0);
    assert.equal(f.requests.length, 0, "不能把确认期间生成的正式会话当作原草稿删除");
    assert.match(f.toasts.join(" "), /会话已变化/);
  }
});

test("uncreated deletion refuses callbacks without a matching pending row identity", async () => {
  const changes: Array<(f: ReturnType<typeof uncreatedFixture>) => void> = [
    (f) => { f.owner.pending = { ...f.pending, clientThreadId: `client-new-thread:${otherUuid}` }; },
    (f) => { f.owner.pending = { ...f.pending, hostId: "ssh:fixture" }; },
    (f) => { f.owner.pending = { ...f.pending, hostId: "" }; },
    (f) => { f.binding.dataAttributes["data-app-action-sidebar-thread-id"] = `local:client-new-thread:${otherUuid}`; },
    (f) => { f.binding.onArchive = undefined as any; },
    (f) => { f.element.__reactFiber$fixture.return = null; },
  ];
  for (const change of changes) {
    const f = uncreatedFixture();
    change(f);
    await f.begin();
    assert.equal(f.calls.length, 0);
    assert.equal(f.requests.length, 0);
    assert.equal(f.confirmations.length, 0);
    assert.match(f.toasts.join(" "), /未找到.*原生关闭入口/);
  }
});

test("uncreated deletion reports native callback failures explicitly", async () => {
  const f = uncreatedFixture();
  f.binding.onArchive = () => { throw new Error("pending dismiss failed"); };
  await f.begin();
  assert.match(f.toasts.join(" "), /关闭待创建会话失败：pending dismiss failed/);
  assert.doesNotMatch(f.toasts.join(" "), /已关闭/);
  assert.equal(f.requests.length, 0);
  assert.equal(f.element.removed, false);
});

test("delete button document delegation reaches the uncreated native action", async () => {
  const f = uncreatedFixture();
  f.context.buttonClass = "codex-delete-button";
  const stopped: string[] = [];
  const event = {
    target: { closest: (selector: string) => selector === ".codex-delete-button" ? f.button : null },
    preventDefault() { stopped.push("default"); },
    stopPropagation() { stopped.push("propagation"); },
    stopImmediatePropagation() { stopped.push("immediate"); },
  };
  f.button.closest = (selector: string) => selector === "[data-app-action-sidebar-thread-id]" ? f.element : null;
  f.context.installDeleteButtonEventDelegation();
  f.listeners.get("click")!(event);
  await flush();
  assert.deepEqual(f.calls, [f.clientId]);
  assert.deepEqual(stopped, ["default", "propagation", "immediate"]);
  assert.equal(f.requests.length, 0);
});

test("local current deletion uses native navigation and refresh without a page reload", async () => {
  const f = deleteFixture(); await f.begin(); await f.finish();
  assert.equal(f.native.clicks, 1);
  assert.equal(f.rows[0].removed, true);
  assert.equal(f.refreshes.length, 1);
  assert.equal(f.timers.length, 0);
  assert.equal(f.reloads(), 0);
});

test("a chat Codex still has loaded is deleted by Codex after an explicit irreversible confirmation", async () => {
  // #4012：后端拿不到写锁时什么都没删。即使开了「不再确认」，没有备份的删除也要确认。
  for (const accept of [true, false]) {
    const f = deleteFixture();
    f.settings.sessionDeleteSkipConfirm = true;
    const confirms: any[] = [], native: any[] = [];
    f.context.confirmDelete = (...args: any[]) => { confirms.push(args); return Promise.resolve(accept); };
    f.context.deleteLoadedLocalSession = (ref: any) => {
      native.push(ref);
      return Promise.resolve({ status: "server_deleted", session_id: ref.session_id, message: "已由 Codex 永久删除，无法撤销", undo_token: null });
    };
    await f.begin();
    await f.finish({ status: "writer_busy", session_id: uuid, message: "busy" });
    assert.equal(confirms.length, 1);
    assert.equal(confirms[0][3], true, "确认框要说明由 Codex 永久删除");
    assert.equal(native.length, accept ? 1 : 0);
    assert.equal(f.rows[0].removed, accept);
    assert.deepEqual(f.toasts, accept ? ["已由 Codex 永久删除，无法撤销"] : []);
  }
});

test("other local delete failures never fall back to the irreversible Codex deletion", async () => {
  const f = deleteFixture();
  f.context.deleteLoadedLocalSession = () => { throw new Error("must not run"); };
  await f.begin();
  await f.finish({ status: "failed", session_id: uuid, message: "forked history still references it" });
  assert.equal(f.rows[0].removed, false);
  assert.deepEqual(f.toasts, ["forked history still references it"]);
});

test("deleteLoadedLocalSession sends the bare thread id only to the local Codex client", async () => {
  const run = async (ref: any, send: ((method: string, params: any) => any) | null) => {
    const calls: any[] = [];
    const client = send && { sendRequest: async (method: string, params: any) => { calls.push({ method, params }); return send(method, params); } };
    const context = vm.createContext({ discoverNativeHostClient: async () => client, nativeHostClient: () => null });
    vm.runInContext(`${singleFunction(refs, "normalizedCodexThreadUuid")}\n${singleFunction(refs, "deleteLoadedLocalSession")}`, context);
    return { result: await context.deleteLoadedLocalSession(ref), calls: JSON.parse(JSON.stringify(calls)) };
  };
  const local = { session_id: `local:${uuid}`, host_id: "local" };
  const ok = await run(local, () => ({}));
  assert.equal(ok.result.status, "server_deleted");
  assert.equal(ok.result.undo_token, null);
  assert.deepEqual(ok.calls, [{ method: "thread/delete", params: { threadId: uuid } }]);
  const refused = await run(local, () => { throw new Error("forked history still references it"); });
  assert.equal(refused.result.status, "failed");
  assert.match(refused.result.message, /forked history still references it/);
  assert.equal((await run(local, null)).result.status, "failed");
  const remote = await run({ session_id: uuid, host_id: "ssh:fixture" }, () => ({}));
  assert.equal(remote.result.status, "failed");
  assert.equal(remote.calls.length, 0);
});

test("local deletion hides React-rebuilt rows of the deleted thread until undo", async () => {
  // #2614：进设置页再返回时 React 会按内存列表重建侧栏，被删行需按 id 持续隐藏。
  const f = deleteFixture(); await f.begin(); await f.finish();
  const style = f.styles.get("codex-plus-deleted-session-rows");
  assert.ok(style, "本地删除后应写入隐藏样式表");
  assert.equal(style.getAttribute("data-codex-plus-ext"), "deleted-session-rows");
  assert.match(style.textContent, /\[data-codex-plus-deleted-session-row="true"\]\{display:none !important\}/);
  assert.doesNotMatch(style.textContent, /data-app-action-sidebar-thread-id/, "属性本身不能区分所有本机和远程行");
  f.context.unhideDeletedSessionRows([uuid]);
  assert.equal(f.styles.has("codex-plus-deleted-session-rows"), false, "撤销后应移除样式表");
});

test("remote or mismatched deletions never add hide rules", async () => {
  const remote = deleteFixture(); remote.rows[0].setAttribute("data-app-action-sidebar-thread-host-id", "ssh:fixture");
  await remote.begin(); await remote.finish({ status: "server_deleted", session_id: uuid, message: "deleted" });
  assert.equal(remote.styles.size, 0);
  const mismatch = deleteFixture(); await mismatch.begin();
  await mismatch.finish({ status: "local_deleted", session_id: otherUuid, message: "deleted" });
  assert.equal(mismatch.styles.size, 0);
});

test("async deletion cannot navigate away from a conversation selected in the meantime", async () => {
  const f = deleteFixture(); await f.begin(); f.activate(otherUuid); await f.finish();
  assert.equal(f.native.clicks, 0);
  assert.equal(f.rows[0].removed, true);
  assert.equal(f.rows[1].removed, false);
  assert.equal(f.timers.length, 0);
});

test("async deletion cannot remove a DOM row reused for another thread or host", async () => {
  for (const changeHost of [false, true]) {
    const f = deleteFixture(); await f.begin();
    f.rows[0].setAttribute(changeHost ? "data-app-action-sidebar-thread-host-id" : "data-app-action-sidebar-thread-id", changeHost ? "ssh:fixture" : otherUuid);
    await f.finish();
    assert.equal(f.rows[0].removed, false);
    assert.equal(f.rows[0].getAttribute("data-codex-plus-deleted-session-row"), null);
    assert.equal(f.native.clicks, 0);
    assert.equal(f.timers.length, 0);
  }
});

test("local deletion and undo distinguish SSH copies, unresolved hosts and reused rows with the same ID", async () => {
  const f = deleteFixture();
  const marker = "data-codex-plus-deleted-session-row";
  const local = row(uuid, "local");
  const others = [
    row(uuid, "ssh:fixture"), row(`ssh:fixture:${uuid}`), row(uuid),
    row(`local:${uuid}`, "ssh:fixture"), row(uuid, null, { conversationId: uuid, hostId: "ssh:fixture" }),
  ];
  f.rows.push(local, ...others);
  await f.begin();
  await f.finish();
  assert.equal(local.getAttribute(marker), "true");
  for (const item of others) assert.equal(item.getAttribute(marker), null);
  local.setAttribute("data-app-action-sidebar-thread-host-id", "ssh:fixture");
  others[0].setAttribute("data-app-action-sidebar-thread-host-id", "local");
  f.context.hideDeletedSessionRowsInMutations([local, ...others].map(target => ({ type: "attributes", target })));
  assert.equal(local.getAttribute(marker), null);
  assert.equal(others[0].getAttribute(marker), "true");
  f.context.unhideDeletedSessionRows([`local:${uuid}`]);
  assert.equal(others[0].getAttribute(marker), null);
  assert.match(shard("99-startup.js"), /attributeFilter:\s*\[[^\]]*"data-app-action-sidebar-thread-host-id"/);
});

test("native navigation cannot remove a row synchronously repurposed by React", async () => {
  const f = deleteFixture();
  f.native.click = () => { f.native.clicks += 1; f.rows[0].setAttribute("data-app-action-sidebar-thread-id", otherUuid); };
  await f.begin(); await f.finish();
  assert.equal(f.native.clicks, 1); assert.equal(f.rows[0].removed, false);
  assert.equal(f.timers.length, 0);
});

test("a row changing host while confirmation is pending is rejected before deletion", async () => {
  const f = deleteFixture(), confirmation = deferred<boolean>();
  f.context.confirmDelete = () => confirmation.promise;
  await f.begin(); f.rows[0].setAttribute("data-app-action-sidebar-thread-host-id", "ssh:fixture");
  confirmation.resolve(true); await flush();
  assert.equal(f.requests.length, 0); assert.equal(f.rows[0].removed, false);
  assert.match(f.toasts[0], /会话已变化/);
});

test("remote deletion continues to rely on native host notifications", async () => {
  const f = deleteFixture(); f.rows[0].setAttribute("data-app-action-sidebar-thread-host-id", "ssh:fixture");
  await f.begin(); await f.finish({ status: "server_deleted", session_id: uuid, message: "deleted" });
  assert.equal(f.requests[0].host_id, "ssh:fixture");
  assert.equal(f.native.clicks, 0); assert.equal(f.rows[0].removed, false);
  assert.equal(f.refreshes.length, 0); assert.equal(f.timers.length, 0);
});

test("a mismatched deletion result does not mutate the requested conversation view", async () => {
  const f = deleteFixture(); await f.begin(); await f.finish({ status: "local_deleted", session_id: otherUuid, message: "deleted" });
  assert.equal(f.rows[0].removed, false); assert.equal(f.native.clicks, 0);
  assert.match(f.toasts[0], /结果与请求会话不一致/);
});

test("non-current deletion refreshes the list without changing the selected thread", async () => {
  const f = deleteFixture(); await f.begin(f.rows[1]); await f.finish();
  assert.equal(f.native.clicks, 0);
  assert.equal(f.rows[1].removed, true);
  assert.equal(f.rows[0].removed, false);
  assert.equal(f.refreshes.length, 1);
  assert.equal(f.timers.length, 0);
});

test("unknown hosts retain the safe refusal and emit metadata-only evidence", async () => {
  const f = deleteFixture(); f.rows[0].attributes.delete("data-app-action-sidebar-thread-host-id"); await f.begin();
  assert.equal(f.requests.length, 0); assert.equal(f.confirmations.length, 0);
  assert.match(f.toasts[0], /无法确定会话主机归属/);
  assert.equal(f.diagnostics.length, 1);
  assert.ok(!JSON.stringify(f.diagnostics).includes(uuid));
});

test("route identity must match rather than merely sharing the same pathname", () => {
  const f = deleteFixture(); f.rows[0].attributes.delete("data-app-action-sidebar-thread-active");
  f.rows[0].setAttribute("href", `app://-/index.html?thread=${uuid}`);
  f.setLocation(`app://-/index.html?thread=${otherUuid}`);
  assert.equal(f.context.isCurrentSessionRow(f.rows[0], f.context.sessionRefFromRow(f.rows[0])), false);
});

test("当前会话只为可能命中的行解析标题和主机，保留旧版路由兜底", () => {
  const f = deleteFixture();
  f.setLocation("app://-/index.html");
  f.rows[0].removeAttribute("data-app-action-sidebar-thread-active");
  f.rows[1].setAttribute("data-app-action-sidebar-thread-active", "true");
  let parsed = 0;
  const parse = f.context.sessionRefFromRow;
  f.context.sessionRefFromRow = (element: Element) => { parsed++; return parse(element); };
  assert.equal(f.context.currentSessionRef().session_id, otherUuid);
  assert.equal(parsed, 1);
  f.rows[1].setAttribute("data-app-action-sidebar-thread-active", "false");
  f.rows[1].setAttribute("aria-current", "page");
  assert.equal(f.context.currentSessionRef().session_id, "");
  f.rows[1].removeAttribute("data-app-action-sidebar-thread-active");
  assert.equal(f.context.currentSessionRef().session_id, otherUuid);
  f.setLocation("app://-/index.html?thread=" + otherUuid);
  f.rows[1].removeAttribute("aria-current");
  parsed = 0;
  assert.equal(f.context.currentSessionRef().host_id, "local");
  assert.equal(parsed, 1);
  f.rows[1].removeAttribute("data-app-action-sidebar-thread-id");
  f.rows[1].setAttribute("href", "/thread/" + otherUuid);
  assert.equal(f.context.currentSessionRef().session_id, otherUuid);
  assert.equal(f.context.currentSessionRef().host_id, "local");
});

test("Esc 关闭更多菜单时只纠正紧随其后的原生输入框抢焦点，尊重后续操作", () => {
  for (const interrupt of ["", "pointerdown", "keydown", "blur", "removed", "reopened", "other"]) {
    const target = new EventTarget();
    const editor = { matches: () => true };
    const doc = { activeElement: null as unknown };
    const button = { isConnected: true, setAttribute() {}, focus() { doc.activeElement = button; } };
    const menu = { hidden: false, isConnected: true, __codexSessionMoreGroup: { querySelector: () => button } };
    let expire!: () => void;
    const win = Object.assign(target, { setTimeout(fn: () => void) { expire = fn; return 1; }, clearTimeout() {} });
    const ctx = vm.createContext({ document: doc, window: win, moreButtonClass: "more", AbortController });
    vm.runInContext(singleFunction(actionGroups, "closeSessionMoreMenu"), ctx);
    ctx.closeSessionMoreMenu(menu, { refocus: true });
    assert.equal(doc.activeElement, button);
    if (interrupt === "removed") button.isConnected = false;
    else if (interrupt === "reopened") menu.hidden = false;
    else if (interrupt) target.dispatchEvent(new Event(interrupt));
    doc.activeElement = interrupt === "other" ? { matches: () => false } : editor;
    expire();
    assert.equal(doc.activeElement === button, !interrupt);
  }
});

test("native new-chat affordances never trigger a reload", async () => {
  for (const ambiguous of [false, true]) {
    const f = deleteFixture();
    const duplicate = new Element({ "aria-label": "New chat" }); duplicate.parentElement = new Element();
    if (ambiguous) f.buttons.push(duplicate);
    else f.native.visible = false;
    await f.begin(); await f.finish();
    // 不可见但唯一时照常跳转；多个候选时按固定优先级挑第一个（#2671）。两种情况都不能整页刷新。
    assert.equal(f.native.clicks, 1);
    assert.equal(duplicate.clicks, 0);
    assert.equal(f.timers.length, 0); assert.equal(f.reloads(), 0);
  }
});

test("hide rules follow the thread uuid across id spellings (#2671)", async () => {
  const f = deleteFixture();
  f.rows[0].setAttribute("data-app-action-sidebar-thread-id", `local:${uuid}`);
  await f.begin(); await f.finish();
  const rebuilt = [row(uuid, "local"), row(`local:${uuid}`), row(uuid, null, { conversationId: uuid, hostId: "local" })];
  f.rows.push(...rebuilt);
  f.context.filterDeletedSessionRows();
  for (const item of rebuilt) assert.equal(item.getAttribute("data-codex-plus-deleted-session-row"), "true");
  assert.deepEqual(Array.from(f.context.window.__codexPlusDeletedSessionRowIds), [`local:${uuid}`]);
  const opaque = row("opaque-thread-key", "local");
  const remote = row("opaque-thread-key", "ssh:fixture");
  f.rows.push(opaque, remote);
  f.context.hideDeletedSessionRows("opaque-thread-key");
  assert.equal(opaque.getAttribute("data-codex-plus-deleted-session-row"), "true");
  assert.equal(remote.getAttribute("data-codex-plus-deleted-session-row"), null);
  f.context.unhideDeletedSessionRows([uuid]);
  for (const item of rebuilt) assert.equal(item.getAttribute("data-codex-plus-deleted-session-row"), null);
  assert.equal(opaque.getAttribute("data-codex-plus-deleted-session-row"), "true");
});

test("deletion still navigates when the new chat button is not visible (#2671)", async () => {
  const f = deleteFixture();
  f.native.visible = false;
  await f.begin(); await f.finish();
  assert.equal(f.native.clicks, 1, "侧栏折叠时也要能跳到新会话");
  assert.doesNotMatch(f.toasts.join(" "), /请点击新聊天/, "跳转成功就不再提示手动点击");
  assert.ok(f.diagnostics.some((entry: any) => entry.event === "delete_session_new_chat_fallback"));
});

test("multiple invisible new chat candidates still navigate deterministically (#2671)", async () => {
  const f = deleteFixture();
  f.native.visible = false;
  const twin = new Element({ "aria-label": "新聊天" });
  twin.parentElement = new Element();
  twin.visible = false;
  f.buttons.push(twin);
  await f.begin(); await f.finish();
  assert.equal(f.native.clicks, 1, "同等候选按 DOM 顺序取第一个");
  assert.equal(twin.clicks, 0);
  assert.doesNotMatch(f.toasts.join(" "), /请点击新聊天/);
  const entry = f.diagnostics.find((item: any) => item.event === "delete_session_new_chat_multiple");
  assert.ok(entry, "多候选要写诊断");
  assert.equal(entry.details.candidateCount, 2);
  assert.equal(entry.details.visibleCount, 0);
  assert.ok(!JSON.stringify(f.diagnostics).includes(uuid), "诊断不带会话 id");
});

test("new chat prefers a visible sidebar button over the navigation rail (#2671)", async () => {
  for (const sidebarVisible of [true, false]) {
    const f = deleteFixture();
    const rail = new Element({ "aria-label": "New chat" });
    rail.parentElement = new Element(); rail.region = "rail";
    // 导航栏按钮排在 DOM 前面，验证挑选不是简单取第一个。
    f.buttons.unshift(rail);
    f.native.visible = sidebarVisible;
    await f.begin(); await f.finish();
    // 侧栏按钮可见时选侧栏；侧栏按钮不可见时选可见的导航栏按钮。
    assert.equal(f.native.clicks, sidebarVisible ? 1 : 0);
    assert.equal(rail.clicks, sidebarVisible ? 0 : 1);
    const entry = f.diagnostics.find((item: any) => item.event === "delete_session_new_chat_multiple");
    assert.equal(entry?.details.chosenInNavigationRail, !sidebarVisible);
  }
});

test("missing new chat buttons keep the manual hint and log a diagnostic (#2671)", async () => {
  const f = deleteFixture();
  f.buttons.splice(0, f.buttons.length);
  await f.begin(); await f.finish();
  assert.match(f.toasts.join(" "), /请点击新聊天/);
  assert.ok(f.diagnostics.some((entry: any) => entry.event === "delete_session_new_chat_missing"));
});

test("deleted thread stays hidden even if its row was replaced during the request (#2671)", async () => {
  const f = deleteFixture();
  await f.begin();
  // React 在删除请求期间换掉了这一行，删除完成时已读不到原始属性。
  f.rows[0].removed = true;
  await f.finish();
  const style = f.styles.get("codex-plus-deleted-session-rows");
  assert.ok(style, "后端确认删除后应按规范 uuid 记录");
  const rebuilt = row(`local:${uuid}`);
  f.rows.push(rebuilt);
  f.context.filterDeletedSessionRows();
  assert.equal(rebuilt.getAttribute("data-codex-plus-deleted-session-row"), "true");
});

test("sidebar rebuilds hide rows resolved to a deleted thread until undo (#2671)", async () => {
  const f = deleteFixture(); await f.begin(); await f.finish();
  // 折叠再展开后 Codex 按缓存重建出的行：属性是临时 id，uuid 只在 React props 里。
  const rebuilt = row("client-new-thread:fixture", "local", { conversationId: uuid, hostId: "local" });
  rebuilt.setAttribute("href", "");
  f.rows.push(rebuilt);
  f.context.filterDeletedSessionRows();
  assert.equal(rebuilt.getAttribute("data-codex-plus-deleted-session-row"), "true");
  assert.equal(f.rows[1].getAttribute("data-codex-plus-deleted-session-row"), null, "其它会话不受影响");
  // React 把同一个节点复用给别的会话时要摘掉标记。
  rebuilt.__reactFiber$fixture.pendingProps = { conversationId: otherUuid, hostId: "local" };
  f.context.filterDeletedSessionRows();
  assert.equal(rebuilt.getAttribute("data-codex-plus-deleted-session-row"), null);
  rebuilt.__reactFiber$fixture.pendingProps = { conversationId: uuid, hostId: "local" };
  f.context.filterDeletedSessionRows();
  assert.equal(rebuilt.getAttribute("data-codex-plus-deleted-session-row"), "true");
  // 撤销后恢复显示。
  f.context.unhideDeletedSessionRows([`${uuid}`]);
  assert.equal(rebuilt.getAttribute("data-codex-plus-deleted-session-row"), null);
});

test("observer callback hides rebuilt rows of a deleted thread before the first paint (#2791)", async () => {
  const f = deleteFixture(); await f.begin(); await f.finish();
  // 折叠再展开：Codex 一次插入整个分组，已删会话的行属性是临时 id，uuid 只在 React props 里。
  const rebuilt = row("client-new-thread:fixture", "local", { conversationId: uuid, hostId: "local" });
  rebuilt.setAttribute("href", "");
  const sibling = row(otherUuid, "local");
  const group = new Element();
  group.querySelectorAll = () => [rebuilt, sibling];
  // 不经过扫描（200ms 定时器 + rAF），在观察器回调里同步打标记。
  f.context.hideDeletedSessionRowsInMutations([{ type: "childList", addedNodes: [group], removedNodes: [] }]);
  assert.equal(rebuilt.getAttribute("data-codex-plus-deleted-session-row"), "true");
  assert.equal(sibling.getAttribute("data-codex-plus-deleted-session-row"), null, "其它会话不受影响");
  // React 复用同一节点给别的会话（只改身份属性）时，同步摘掉标记，避免反向闪烁。
  rebuilt.__reactFiber$fixture.pendingProps = { conversationId: otherUuid, hostId: "local" };
  f.context.hideDeletedSessionRowsInMutations([{ type: "attributes", target: rebuilt, addedNodes: [], removedNodes: [] }]);
  assert.equal(rebuilt.getAttribute("data-codex-plus-deleted-session-row"), null);
  // 没有删除记录时直接返回，不解析任何行。
  const idle = deleteFixture();
  const untouched = row(uuid, "local");
  idle.context.hideDeletedSessionRowsInMutations([{ type: "childList", addedNodes: [untouched], removedNodes: [] }]);
  assert.equal(untouched.getAttribute("data-codex-plus-deleted-session-row"), null);
  const mixed = "abcd1234-1111-4111-8111-111111111111";
  f.context.hideDeletedSessionRows(mixed);
  const uppercase = row(mixed.toUpperCase(), "local");
  const ssh = row(mixed.toUpperCase(), "ssh:fixture");
  f.context.hideDeletedSessionRowsInMutations([{ type: "childList", addedNodes: [uppercase, ssh] }]);
  assert.equal(uppercase.getAttribute("data-codex-plus-deleted-session-row"), "true");
  assert.equal(ssh.getAttribute("data-codex-plus-deleted-session-row"), null);
  // 观察器回调先同步过滤，再排常规扫描。
  const startup = shard("99-startup.js");
  // 只断言先后顺序：#2791 要求先同步过滤再排常规扫描；观察器回调里后来加的步骤
  // （阅读位置对齐）不改变这个顺序，不该因为多一行就让正则整体失效。
  const observer = startup.slice(startup.indexOf("new MutationObserver((mutations) => {"));
  const hideAt = observer.indexOf("hideDeletedSessionRowsInMutations(mutations)");
  const scanAt = observer.indexOf("scheduleScan(mutations);");
  assert.ok(hideAt > 0, "观察器回调里要同步过滤已删会话");
  assert.ok(scanAt > hideAt, "过滤要在排常规扫描之前");
});

test("quick delete skips confirmation only for local sessions (#48)", async () => {
  // 默认关闭：本机会话照常弹确认。
  const off = deleteFixture(); await off.begin();
  assert.equal(off.confirmations.length, 1);
  // 打开后本机会话直接删除，仍带撤销提示。
  const local = deleteFixture(); local.settings.sessionDeleteSkipConfirm = true;
  await local.begin();
  assert.equal(local.confirmations.length, 0, "本机会话不再弹确认");
  assert.equal(local.requests.length, 1);
  assert.equal(local.requests[0].host_id, "local");
  await local.finish();
  assert.equal(local.rows[0].removed, true);
  // 远端 / SSH 会话无法撤销，开关打开也必须确认。
  const remote = deleteFixture(); remote.settings.sessionDeleteSkipConfirm = true;
  remote.rows[0].setAttribute("data-app-action-sidebar-thread-host-id", "ssh:fixture");
  await remote.begin();
  assert.equal(remote.confirmations.length, 1, "远端会话仍需确认");
});

// 26.1215 实测结构：新建并已创建成功的侧栏行仍保留 `local:client-new-thread:<clientUuid>`，
// DOM 上多出 `data-sidebar-archive-thread-id=<realUuid>`，无 href；fiber 链经 ~20 层 Radix
// Popover/Slot 包装后到达 y/S（depth 20-21）、e6/e5（22-23）、t2（28）、em（29）。
function buildFiberChain(layers: any[]) {
  let head: any = null;
  for (let i = layers.length - 1; i >= 0; i -= 1) {
    head = { memoizedProps: layers[i], pendingProps: layers[i], return: head };
  }
  return head;
}

function createdClientRow261215(options: {
  clientId?: string;
  conversationId?: string;
  hostId?: string;
  includeArchiveAttr?: boolean;
  includeHostAttr?: boolean;
  wrapperDepth?: number;
  title?: string;
} = {}) {
  const clientId = options.clientId ?? `client-new-thread:${otherUuid}`;
  const rawId = `local:${clientId}`;
  const conversationId = options.conversationId ?? uuid;
  const hostId = options.hostId ?? "local";
  const wrapperDepth = options.wrapperDepth ?? 19;
  const attrs: Record<string, string> = {
    "data-app-action-sidebar-thread-id": rawId,
    "data-app-action-sidebar-thread-kind": "local",
    "data-app-action-sidebar-thread-active": "true",
  };
  if (options.includeArchiveAttr !== false) attrs["data-sidebar-archive-thread-id"] = conversationId;
  if (options.includeHostAttr !== false) attrs["data-app-action-sidebar-thread-host-id"] = hostId;
  const element = new Element(attrs);
  element.textContent = options.title ?? "Created new chat";
  const dataAttributes = {
    "data-sidebar-archive-thread-id": conversationId,
    "data-app-action-sidebar-thread-id": rawId,
    "data-app-action-sidebar-thread-host-id": hostId,
    "data-app-action-sidebar-thread-kind": "local",
    "data-app-action-sidebar-thread-active": "true",
  };
  const layers: any[] = [
    { ...attrs },
    ...Array.from({ length: wrapperDepth }, () => ({})),
    // depth 20-21: y / S (TaskRow)
    { href: `/local/${conversationId}`, hostId, dataAttributes, onArchive: () => {} },
    { href: `/local/${conversationId}`, hostId, dataAttributes, onArchive: () => {} },
    // depth 22-23: e6 / e5
    { conversationId, hostId, href: `/local/${conversationId}`, dataAttributes },
    { conversationId, hostId, dataAttributes },
    // depth 24-25: wrappers
    {}, {},
    // depth 26: l
    { conversationId, hostId },
    // depth 27: memo wrapper
    {},
    // depth 28: t2 (Z.E)
    { conversationId, sidebarThreadKey: rawId, hostId, dataAttributes },
    // depth 29: em
    { threadKey: rawId, entry: { kind: "local", key: rawId, conversationId, hostId } },
    // depth 30-31: R / ep
    {},
    { threadKey: rawId },
    // list container boundary
    { "data-sidebar-archive-list": "codex:chats:project", keys: [`codex:thread:${rawId}`] },
  ];
  element.__reactFiber$fixture = buildFiberChain(layers);
  return { element, rawId, clientId, conversationId, hostId, layers };
}

test("created thread keeping client-new-thread row id deletes by real UUID in 26.1215 (#3900)", async () => {
  // 完整 26.1215 DOM + 深层 fiber、仅靠深层 fiber（无 archive 属性）、无 host 属性仅靠深层 fiber。
  for (const variant of [
    {},
    { includeArchiveAttr: false },
    { includeHostAttr: false },
    { includeArchiveAttr: false, includeHostAttr: false },
  ]) {
    const f = deleteFixture();
    f.setLocation("app://-/index.html");
    const created = createdClientRow261215(variant);
    f.rows[0] = created.element;
    f.rows[1].setAttribute("data-app-action-sidebar-thread-active", "false");
    const resolved = f.context.sessionRefFromRow(created.element);
    assert.equal(resolved.session_id, uuid, JSON.stringify(variant));
    assert.equal(resolved.host_id, "local", JSON.stringify(variant));

    await f.begin(created.element);
    assert.equal(f.confirmations.length, 1);
    assert.equal(f.requests.length, 1);
    assert.equal(f.requests[0].session_id, uuid);
    assert.equal(f.requests[0].host_id, "local");
    await f.finish();
    assert.equal(f.native.clicks, 1, "删除当前新建会话应触发原生新聊天导航");
    assert.equal(created.element.removed, true, "删除完成后应移除侧栏行");
    assert.equal(f.rows[1].removed, false, "其它会话不受影响");
    assert.doesNotMatch(f.toasts.join(" "), /未找到.*原生关闭入口/);
  }
});

test("attachButton mounts export and custom actions on created 26.1215 client-new-thread row (#3900)", () => {
  // 26.1215 已创建成功的行不能再被当成 uncreated，导出和拓展行操作应一并挂载。
  class ActionElement extends Element {
    dataset: Record<string, string> = {};
    children: ActionElement[] = [];
    className = "";
    appendChild(child: ActionElement) {
      child.parentElement = this;
      this.children.push(child);
      return child;
    }
  }
  const created = createdClientRow261215();
  const element = new ActionElement(Object.fromEntries(created.element.attributes));
  element.__reactFiber$fixture = created.element.__reactFiber$fixture;
  const body = new ActionElement();
  const items = [
    { id: "delete", scriptKey: "builtin:session-delete", placement: "inline" },
    { id: "export", scriptKey: "builtin:session-export", placement: "menu" },
    { id: "custom-inline", scriptKey: "fixture", placement: "inline" },
  ].map((item) => ({ ...item, onActivate() {} }));
  const context = vm.createContext({
    Element: ActionElement,
    selectors: { threadTitle: ".title" },
    document: { body, createElement: () => new ActionElement() },
    codexPlusBackendSettings: {},
    codexPlusRegistry: { rowActions: items },
    codexPlusExtensionItems: (registered: unknown) => registered,
    actionGroupClass: "actions",
    actionButtonClass: "action",
    moreButtonClass: "more",
    moreMenuClass: "menu",
    codexActionGroupVersion: "fixture",
    removeActionGroups: () => { element.children = []; },
    actionGroupFromRow: () => null,
    configureSvgActionButton() {},
    ellipsisIconSvg: () => "",
    sessionRowActionIconMarkup: () => "",
    applyNativeSessionActionStyle() {},
    installMoreButtonEvents() {},
    installSessionMoreMenuAutoClose() {},
    installActionButtonEvents() {},
    syncNativeSessionActionStyle() {},
    installNativeSessionActionStyleSync() {},
    syncActionGroupLayout() {},
    setTimeout() {},
    runCodexPlusExtensionCallback: (_key: string, _name: string, callback: Function) => ({ ok: true, value: callback() }),
    markCodexPlusExtensionNode: (node: ActionElement, key: string) => node.setAttribute("data-codex-plus-ext", key),
    createSessionMoreMenuItem: () => new ActionElement(),
  });
  vm.runInContext(`${refHelpers}\n${singleFunction(actionGroups, "sessionRowActionItems")}\n${singleFunction(extensionHost, "appendCodexPlusExtensionRowActions")}\n${singleFunction(actionGroups, "attachButton")}`, context);
  context.attachButton(element);
  const inline = element.children.flatMap((group) => group.children)
    .map((button) => button.getAttribute("data-codex-plus-row-action")).filter(Boolean);
  const menu = body.children.flatMap((container) => container.children)
    .map((item) => item.dataset.codexPlusExtensionItem);
  assert.deepEqual(inline, ["delete", "custom-inline"]);
  assert.deepEqual(menu, ["export"]);
});

test("truly uncreated creating/failed rows in 26.1215 still invoke native onArchive (#3900)", async () => {
  for (const status of ["creating", "failed"]) {
    const f = deleteFixture();
    const clientId = `client-new-thread:${otherUuid}`;
    const rawId = `local:${clientId}`;
    const calls: string[] = [];
    const pending = { clientThreadId: clientId, hostId: "local", title: "Pending", status };
    const attrs = {
      "data-app-action-sidebar-thread-id": rawId,
      "data-app-action-sidebar-thread-host-id": "local",
      "data-app-action-sidebar-thread-kind": "local",
    };
    const element = new Element(attrs);
    // 实测 creating / failed 结构（7-8 层 y/S，10 层 eh，11 层 em），且列表容器带其它会话字段不串台。
    element.__reactFiber$fixture = buildFiberChain([
      { ...attrs },
      {}, {}, {}, {}, {}, {},
      { dataAttributes: { ...attrs }, hostId: "local", statusState: { type: status === "failed" ? "error" : "loading" }, onArchive: () => { calls.push(`${status}:${clientId}`); } },
      { dataAttributes: { ...attrs }, hostId: "local", onArchive: () => { calls.push(`${status}:${clientId}`); } },
      {},
      { pending, dataAttributes: { ...attrs } },
      { threadKey: rawId, entry: { kind: "local", key: rawId, conversationId: null, hostId: "local", pendingThreadStart: pending } },
      {},
      { threadKey: rawId },
      { "data-sidebar-archive-list": "codex:chats:project", conversationId: uuid, keys: [`codex:thread:${rawId}`] },
    ]);
    f.rows[0] = element;
    assert.equal(f.context.sessionRefFromRow(element).session_id, "");
    await f.begin(element);
    assert.deepEqual(calls, [`${status}:${clientId}`]);
    assert.equal(f.requests.length, 0);
    assert.match(f.toasts.join(" "), /已关闭未创建成功/);
  }
});

test("row transitioning from client-new-thread id to real UUID during confirmation (#3900)", async () => {
  // 同一个会话从临时 ID 转成正式 ID：继续删除。
  const same = deleteFixture();
  same.setLocation("app://-/index.html");
  const created = createdClientRow261215();
  same.rows[0] = created.element;
  const confirmSame = deferred<boolean>();
  same.context.confirmDelete = () => confirmSame.promise;
  await same.begin(created.element);
  assert.equal(same.requests.length, 0);
  created.element.setAttribute("data-app-action-sidebar-thread-id", `local:${uuid}`);
  created.element.removeAttribute("data-sidebar-archive-thread-id");
  confirmSame.resolve(true);
  await flush();
  assert.equal(same.requests.length, 1);
  assert.equal(same.requests[0].session_id, uuid);
  assert.equal(same.requests[0].host_id, "local");
  await same.finish();
  assert.equal(created.element.removed, true);

  // 确认期间变成另一个会话或另一个主机：拒绝删除并提示重新选择。
  for (const mutate of [
    (el: Element) => {
      el.setAttribute("data-app-action-sidebar-thread-id", `local:${otherUuid}`);
      el.setAttribute("data-sidebar-archive-thread-id", otherUuid);
    },
    (el: Element) => {
      el.setAttribute("data-app-action-sidebar-thread-id", `local:${uuid}`);
      el.setAttribute("data-app-action-sidebar-thread-host-id", "ssh:fixture");
    },
  ]) {
    const changed = deleteFixture();
    changed.setLocation("app://-/index.html");
    const rowInfo = createdClientRow261215();
    changed.rows[0] = rowInfo.element;
    const confirmChanged = deferred<boolean>();
    changed.context.confirmDelete = () => confirmChanged.promise;
    await changed.begin(rowInfo.element);
    mutate(rowInfo.element);
    confirmChanged.resolve(true);
    await flush();
    assert.equal(changed.requests.length, 0);
    assert.equal(rowInfo.element.removed, false);
    assert.match(changed.toasts.join(" "), /会话已变化/);
  }
});

test("missing or conflicting client-new-thread mappings never delete or dismiss (#3900)", async () => {
  const clientId = `client-new-thread:${otherUuid}`;
  const rawId = `local:${clientId}`;
  const otherRawId = `local:client-new-thread:${uuid}`;
  const cases: Array<{ name: string; build: () => { element: Element; calls: string[] } }> = [
    {
      name: "mapping missing completely",
      build: () => {
        const element = new Element({ "data-app-action-sidebar-thread-id": rawId, "data-app-action-sidebar-thread-host-id": "local" });
        element.__reactFiber$fixture = buildFiberChain([{}, {}, {}]);
        return { element, calls: [] };
      },
    },
    {
      name: "DOM archive attr conflicts with deep fiber conversationId",
      build: () => {
        const created = createdClientRow261215({ conversationId: uuid });
        created.element.setAttribute("data-sidebar-archive-thread-id", otherUuid);
        return { element: created.element, calls: [] };
      },
    },
    {
      name: "deep fiber bound to another row key",
      build: () => {
        const element = new Element({
          "data-app-action-sidebar-thread-id": rawId,
          "data-app-action-sidebar-thread-host-id": "local",
        });
        element.__reactFiber$fixture = buildFiberChain([
          ...Array.from({ length: 20 }, () => ({})),
          {
            conversationId: uuid,
            sidebarThreadKey: otherRawId,
            hostId: "local",
            dataAttributes: { "data-app-action-sidebar-thread-id": otherRawId, "data-sidebar-archive-thread-id": uuid },
          },
        ]);
        return { element, calls: [] };
      },
    },
    {
      name: "unscoped deep ancestor conversationId is not trusted",
      build: () => {
        const element = new Element({
          "data-app-action-sidebar-thread-id": rawId,
          "data-app-action-sidebar-thread-host-id": "local",
        });
        element.__reactFiber$fixture = buildFiberChain([
          ...Array.from({ length: 20 }, () => ({})),
          { conversationId: uuid, hostId: "local" },
        ]);
        return { element, calls: [] };
      },
    },
    {
      name: "formal archive attr conflicts with pending state on same row",
      build: () => {
        const calls: string[] = [];
        const attrs = {
          "data-app-action-sidebar-thread-id": rawId,
          "data-app-action-sidebar-thread-host-id": "local",
          "data-sidebar-archive-thread-id": uuid,
        };
        const element = new Element(attrs);
        const pending = { clientThreadId: clientId, hostId: "local", status: "creating" };
        element.__reactFiber$fixture = buildFiberChain([
          { ...attrs },
          { dataAttributes: { "data-app-action-sidebar-thread-id": rawId }, onArchive: () => { calls.push("dismiss"); } },
          { pending },
        ]);
        return { element, calls };
      },
    },
  ];
  for (const item of cases) {
    const f = deleteFixture();
    const built = item.build();
    f.rows[0] = built.element;
    assert.equal(f.context.sessionRefFromRow(built.element).session_id, "", item.name);
    await f.begin(built.element);
    assert.equal(f.requests.length, 0, item.name);
    assert.equal(built.calls.length, 0, item.name);
    assert.equal(built.element.removed, false, item.name);
    assert.match(f.toasts.join(" "), /未找到.*原生关闭入口/, item.name);
  }
});

test("remote host newly-created client-new-thread row deletes via remote host flow (#3900)", async () => {
  const f = deleteFixture();
  f.settings.sessionDeleteSkipConfirm = true;
  f.setLocation("app://-/index.html");
  const created = createdClientRow261215({ hostId: "ssh:fixture", includeHostAttr: false });
  f.rows[0] = created.element;
  const resolved = f.context.sessionRefFromRow(created.element);
  assert.equal(resolved.session_id, uuid);
  assert.equal(resolved.host_id, "ssh:fixture");
  await f.begin(created.element);
  assert.equal(f.confirmations.length, 1, "远端会话即使开启快速删除也必须确认");
  assert.equal(f.requests.length, 1);
  assert.equal(f.requests[0].session_id, uuid);
  assert.equal(f.requests[0].host_id, "ssh:fixture");
  await f.finish({ status: "server_deleted", session_id: uuid, message: "deleted" });
  assert.equal(created.element.removed, false, "远端由原生通知更新，不直接移除本地 DOM");
  assert.equal(f.styles.size, 0);
});

test("startup observer watches data-sidebar-archive-thread-id for in-place row promotion (#3900)", () => {
  const startup = shard("99-startup.js");
  assert.match(startup, /attributeFilter:\s*\[[^\]]*"data-sidebar-archive-thread-id"/);
});
