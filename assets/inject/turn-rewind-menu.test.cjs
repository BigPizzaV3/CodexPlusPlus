const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const shard = name => fs.readFileSync(path.join(__dirname, 'renderer-inject', name), 'utf8');

class Element {
  constructor() {
    this.nodeType = 1; this.children = []; this.attributes = {}; this.style = {};
    this.textContent = ''; this.listeners = {}; this.events = []; this.parentElement = null;
  }
  setAttribute(key, value) { this.attributes[key] = String(value); }
  getAttribute(key) { return this.attributes[key] ?? null; }
  hasAttribute(key) { return key in this.attributes; }
  matches(selector) {
    const match = selector.match(/^\[([^=\]]+)(?:="([^"]+)")?\]$/);
    return !!match && this.hasAttribute(match[1]) && (!match[2] || this.getAttribute(match[1]) === match[2]);
  }
  closest(selector) { return this.matches(selector) ? this : this.parentElement?.closest(selector); }
  appendChild(child) { child.parentElement = this; this.children.push(child); return child; }
  querySelectorAll(selector) {
    return this.children.flatMap(child => [...(child.matches(selector) ? [child] : []), ...child.querySelectorAll(selector)]);
  }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  addEventListener(name, callback) { this.listeners[name] = callback; }
  dispatchEvent(event) { this.events.push(event); return true; }
  remove() { this.parentElement.children = this.parentElement.children.filter(child => child !== this); }
  insertAdjacentElement(position, child) {
    assert.equal(position, 'afterend'); child.parentElement = this.parentElement;
    this.parentElement.children.splice(this.parentElement.children.indexOf(this) + 1, 0, child);
  }
  get previousElementSibling() { return this.parentElement?.children[this.parentElement.children.indexOf(this) - 1]; }
  click() { return this.listeners.click?.({ preventDefault() {}, stopPropagation() {} }); }
}

(async () => {
  const body = new Element(), menu = body.appendChild(new Element()); menu.setAttribute('role', 'menu');
  const branch = menu.appendChild(new Element()); branch.setAttribute('role', 'menuitem'); branch.textContent = '分支到新聊天';
  const other = menu.appendChild(new Element()); other.setAttribute('role', 'menuitem'); other.textContent = 'Other';
  const state = { historyMode: 'paginated', resumeState: 'resumed', threadRuntimeStatus: { type: 'idle' } };
  const manager = Object.fromEntries(['loadRemainingTurnItems', 'getCompleteConversationTurns', 'sendFollowUpMessage',
    'addTurnCompletedListener', 'addConversationStateCallback', 'interruptConversation', 'sendRequest', 'applyRevertResponseToConversation']
    .map(name => [name, () => {}]));
  manager.getHostId = () => 'local'; manager.getConversation = () => state;
  const identity = { threadId: 'fixture-chat', turnId: 'fixture-turn' };
  branch.__reactFiber$fixture = { memoizedProps: identity,
    memoizedState: { memoizedState: { registry: { getImplForHostId: () => manager } } } };
  const settings = { turnRewind: false };
  let observes = 0, disconnects = 0, mutationCallback, moduleLoads = 0, disposed = 0;
  const saveRequests = [], toasts = [], diagnostics = [];
  let scopeReads = 0, registryLoads = 0, registryAvailable = false;
  class NativeRegistry {
    getImplForHostId(host) { scopeReads++; return this.scope.get("hosts").includes(host) ? this.scope.get("managers", host) : null; }
    getForHostId() {} getAll() {} addRegistryCallback() {}
  }
  const scope = {
    get(key, host) { return key === "hosts" ? ["local"] : host === "local" ? manager : null; },
    set() { throw Error("Read-only lookup must never write scope"); }, watch() {}
  };
  const context = { KeyboardEvent: class { constructor(type, init) { this.type = type; Object.assign(this, init); } }, TextEncoder, setTimeout, clearTimeout, Symbol, crypto: require('node:crypto').webcrypto,
    document: { body, querySelectorAll: selector => body.querySelectorAll(selector), createElement: () => new Element() },
    MutationObserver: class {
      constructor(callback) { mutationCallback = callback; }
      observe() { observes++; } disconnect() { disconnects++; }
    },
    codexPlusBackendSettingsLoaded: false,
    codexPlusSettings: () => settings, showToast: message => toasts.push(message),
    sendCodexPlusDiagnostic: async (name, detail) => diagnostics.push({ name, detail }),
    loadCodexAppModule: async prefix => {
      if (prefix === 'app-server-manager-hooks-') {
        registryLoads++;
        return { get renamedRegistryExport() { return registryAvailable ? NativeRegistry : undefined; } };
      }
      moduleLoads++;
      return { changedExportName: { workspaceFiles: { saveCopy(request) {
        saveRequests.push(request);
        const operation = Promise.resolve({ path: '/fixture/receipt.json' });
        operation[Symbol.dispose] = () => { disposed++; };
        return operation;
      } } } };
    }
  };
  context.window = context;
  vm.createContext(context);
  vm.runInContext(shard('85-turn-rewind-controller.js') + shard('86-turn-rewind-menu.js'), context);
  const api = context.__codexPlusTurnRewind;
  const runRewind = api.run;
  context.syncCodexPlusTurnRewind();
  assert.equal(observes, 0); assert.equal(menu.children.length, 2); assert.equal(moduleLoads, 0);
  settings.turnRewind = true; context.syncCodexPlusTurnRewind(); assert.equal(observes, 0);
  context.codexPlusBackendSettingsLoaded = true; context.syncCodexPlusTurnRewind();
  const button = menu.children[1];
  assert.equal(button.textContent, '回退到本轮之前 · Codex++'); assert.equal(button.getAttribute('aria-disabled'), 'false');
  assert.equal(button.previousElementSibling, branch); assert.equal(menu.children[2], other);
  context.refreshTurnRewindMenus(); assert.equal(menu.children.length, 3); assert.equal(moduleLoads, 0);
  const activations = []; api.run = async (...args) => {
    assert.equal(menu.events.at(-1)?.key, 'Escape', 'close native modal menu before starting rollback');
    assert.equal(menu.events.at(-1)?.bubbles, true);
    activations.push(args);
  };
  identity.turnId = 'fixture-new-target'; await button.click();
  assert.deepEqual(Array.from(activations[0]), ['fixture-chat', 'fixture-new-target']);

  identity.hostId = 'remote'; context.refreshTurnRewindMenus(); assert.equal(button.getAttribute('aria-disabled'), 'true');
  delete identity.hostId;
  state.threadRuntimeStatus.type = 'active'; context.refreshTurnRewindMenus(); assert.equal(button.getAttribute('aria-disabled'), 'true');
  state.threadRuntimeStatus.type = 'idle';
  branch.__reactFiber$fixture.return = { memoizedProps: { ...identity, turnId: 'conflicting-turn' } };
  context.refreshTurnRewindMenus(); assert.equal(button.getAttribute('aria-disabled'), 'true'); branch.__reactFiber$fixture.return = null;
  branch.__reactFiber$fixture.pendingProps = identity; branch.__reactFiber$fixture.memoizedProps = {};
  context.refreshTurnRewindMenus(); assert.equal(button.getAttribute('aria-disabled'), 'true');
  branch.__reactFiber$fixture.memoizedProps = identity;
  const nativeApply = manager.applyRevertResponseToConversation; delete manager.applyRevertResponseToConversation;
  context.refreshTurnRewindMenus(); assert.equal(button.getAttribute('aria-disabled'), 'true'); manager.applyRevertResponseToConversation = nativeApply;

  // 当前原生 hooks 只给出 public facade 和 scope；完整写能力不在 facade 上。
  await Promise.resolve(); await Promise.resolve();
  branch.__reactFiber$fixture.memoizedState.memoizedState = { current: { getConversation: manager.getConversation }, scope };
  context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'true', 'imported namespace may precede lazy class initialization');
  registryAvailable = true;
  context.refreshTurnRewindMenus();
  assert.equal(registryLoads, 1, 'retry live binding discovery without reloading app assets');
  assert.equal(button.getAttribute('aria-disabled'), 'false');
  assert.ok(scopeReads > 0, 'existing native registry accessor reads the React scope');
  await button.click();
  assert.equal(activations.length, 2);
  assert.deepEqual(Array.from(activations[1]), ['fixture-chat', 'fixture-new-target']);

  // 支持能力不可用时仍能点击并解释原因，不能无声吞掉，也不能启动回退。
  branch.__reactFiber$fixture.memoizedState.memoizedState = {};
  context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'true');
  assert.equal(Boolean(button.disabled), false);
  const previousEscapes = menu.events.length;
  await button.click();
  assert.equal(menu.events.length, previousEscapes, 'unavailable clicks keep the menu and explain the issue');
  assert.match(toasts.at(-1), /原生回退接口/);
  assert.equal(activations.length, 2);
  assert.equal(diagnostics.at(-1).detail.identityCount, 1);
  assert.equal(JSON.stringify(diagnostics).includes('fixture-chat'), false, 'diagnostics contain counts, not chat IDs or content');
  branch.__reactFiber$fixture.memoizedProps = {};
  await button.click();
  assert.match(toasts.at(-1), /唯一识别/);
  branch.__reactFiber$fixture.memoizedProps = identity;
  branch.__reactFiber$fixture.memoizedState.memoizedState = { registry: { getImplForHostId: () => manager } };

  // 原生弹出菜单可能隔着很深的 Radix 包装，或由独立 portal 子树承载。
  const messageFiber = branch.__reactFiber$fixture;
  let deepFiber = messageFiber;
  for (let depth = 0; depth < 90; depth++) deepFiber = { memoizedProps: {}, return: deepFiber };
  branch.__reactFiber$fixture = deepFiber;
  context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'false', 'message identity beyond 64 native wrappers is reachable');

  const trigger = body.appendChild(new Element());
  trigger.setAttribute('id', 'fixture-trigger'); trigger.setAttribute('aria-haspopup', 'menu');
  trigger.setAttribute('aria-expanded', 'true'); trigger.setAttribute('aria-controls', 'fixture-menu');
  menu.setAttribute('id', 'fixture-menu'); menu.setAttribute('aria-labelledby', 'fixture-trigger');
  identity.onFork = () => {};
  let applicationRoot = null;
  for (let depth = 0; depth < 230; depth++) applicationRoot = { memoizedProps: {}, return: applicationRoot };
  trigger.__reactFiber$fixture = { memoizedProps: {}, return: {
    memoizedProps: identity, dependencies: { firstContext: { memoizedValue: scope } }, return: applicationRoot
  } };
  branch.__reactFiber$fixture = { memoizedProps: {} };
  context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'false', 'resolve the native message action boundary without scanning the entire deep application tree');
  assert.equal(context.turnRewindAvailability(branch).details.messageBoundaryResolved, true);
  // 复现日志中的另一种 192 层来源：无消息身份的菜单 portal 自身很深。
  let detachedMenuTree = null;
  for (let depth = 0; depth < 230; depth++) detachedMenuTree = { memoizedProps: {}, return: detachedMenuTree };
  branch.__reactFiber$fixture = detachedMenuTree;
  context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'false', 'optional deep menu wrappers cannot invalidate a proven native trigger boundary');
  const proven = context.turnRewindAvailability(branch).details;
  assert.equal(proven.menuScanLimitReached, true); assert.equal(proven.scanLimitReached, false);
  branch.__reactFiber$fixture = { memoizedProps: {} };

  const beforeOwnerRun = activations.length;
  await button.click();
  assert.deepEqual(Array.from(activations.at(-1)), ['fixture-chat', 'fixture-new-target']);
  assert.equal(activations.length, beforeOwnerRun + 1);

  identity.turnId = 'fixture-owner-new-target'; await button.click();
  assert.deepEqual(Array.from(activations.at(-1)), ['fixture-chat', 'fixture-owner-new-target']);
  identity.turnId = 'fixture-new-target';

  const nativeTriggerFiber = trigger.__reactFiber$fixture;
  let inaccessibleTrigger = nativeTriggerFiber;
  for (let depth = 0; depth < 230; depth++) inaccessibleTrigger = { memoizedProps: {}, return: inaccessibleTrigger };
  trigger.__reactFiber$fixture = inaccessibleTrigger;
  branch.__reactFiber$fixture = messageFiber;
  context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'true', 'an unresolved required trigger boundary must still fail closed');
  await button.click(); assert.match(toasts.at(-1), /安全识别范围/);
  trigger.__reactFiber$fixture = nativeTriggerFiber; branch.__reactFiber$fixture = { memoizedProps: {} };

  trigger.setAttribute('aria-expanded', 'false'); context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'true', 'closed trigger must not identify a visible menu');
  trigger.setAttribute('aria-expanded', 'true');
  trigger.setAttribute('aria-controls', 'fixture-other-menu'); context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'true', 'contradictory native control/label relations are not trusted');
  trigger.setAttribute('aria-controls', 'fixture-other-menu'); menu.setAttribute('aria-labelledby', 'fixture-other-trigger');
  context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'true', 'do not use another menu or the last clicked message');
  trigger.setAttribute('aria-controls', 'fixture-menu'); menu.setAttribute('aria-labelledby', 'fixture-trigger');

  branch.__reactFiber$fixture = { memoizedProps: { threadId: 'other-chat', turnId: 'other-turn' } };
  context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'true', 'conflicting menu and trigger identities fail closed');
  branch.__reactFiber$fixture = { memoizedProps: {} };
  const duplicateTrigger = body.appendChild(new Element());
  duplicateTrigger.setAttribute('aria-haspopup', 'menu'); duplicateTrigger.setAttribute('aria-expanded', 'true');
  duplicateTrigger.setAttribute('aria-controls', 'fixture-menu'); duplicateTrigger.__reactFiber$fixture = messageFiber;
  context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'true', 'multiple explicit menu owners are ambiguous');
  duplicateTrigger.remove();
  // 一项自身没有 fiber 时，最近的原生父节点仍可提供身份；不读取 pendingProps。
  delete branch.__reactFiber$fixture; menu.__reactFiber$fixture = messageFiber;
  context.refreshTurnRewindMenus(); assert.equal(button.getAttribute('aria-disabled'), 'false');
  delete menu.__reactFiber$fixture;
  trigger.remove(); branch.__reactFiber$fixture = messageFiber;

  let excessiveFiber = messageFiber;
  for (let depth = 0; depth < 230; depth++) excessiveFiber = { memoizedProps: {}, return: excessiveFiber };
  branch.__reactFiber$fixture = excessiveFiber; context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'true', 'bounded scans never guess a target beyond the ancestor limit');
  await button.click(); assert.equal(diagnostics.at(-1).detail.scanLimitReached, true);
  branch.__reactFiber$fixture = messageFiber;

  const exported = await api.exportRecord({ id: 'fixture', text: '中文恢复记录' });
  assert.equal(exported.path, '/fixture/receipt.json'); assert.equal(disposed, 1);
  assert.equal(JSON.parse(Buffer.from(saveRequests[0].bytes).toString('utf8')).text, '中文恢复记录');

  // 新版宿主仅暴露异步 RPC facade。React 树里只有目标身份，没有旧版 manager。
  identity.turnId = 'desktop-selected';
  const original = ['desktop-baseline', identity.turnId].map(turnId => ({ turnId, status: 'completed', items: [] }));
  let serverTurns, loadedTurns, mode, notification, openCount = 0, managerDisposals = 0, subscriptionDisposals = 0;
  let report, panelResult, changeTargetOnOpen = false, subscriptions = 0;
  let resumeState, historyTruncated, hasUnreadTurn, historyComplete, activeDeferrals = 0;
  context.dispatchEvent = () => assert.fail('refresh the open chat without navigating');
  const desktopWrites = [];
  const rpc = {
    async getHostId() { return 'local'; },
    async getConversation(id) {
      return { ...state, id, resumeState, hasUnreadTurn,
        unconfirmedTurnSubmissions: historyTruncated && mode === 'pending-local-turn' ? [{ terminal: false }] : [] };
    },
    async hasLocalHistorySubscription() {
      if (mode === 'changed-during-role-check' && desktopWrites.includes('prompt')) {
        assert.equal(activeDeferrals, 1);
        serverTurns = serverTurns.concat({ turnId: 'independent-turn', status: 'completed' });
      }
      return mode !== 'follower';
    },
    async ensureConversationHistoryLoaded(id, parents, options) { assert.equal(options.force, true); },
    async getLoadedConversationHistory() { return { isComplete: historyComplete, turns: loadedTurns }; },
    subscribe(options) {
      assert.equal(options.key.threadId, identity.threadId);
      subscriptions++;
      notification = options.listener;
      return Promise.resolve({ [Symbol.dispose]() { subscriptionDisposals++; notification = null; } });
    },
    async sendFollowUpMessage(threadId, { prompt }) {
      desktopWrites.push('prompt');
      const turnId = 'desktop-rewind';
      const item = { type: 'userMessage', content: [{ type: 'text', text: prompt }] };
      const assistant = { type: 'agentMessage', text: 'CODEX_REWIND_RESULT_desktop={"status":"complete","undone":[],"unresolved":[],"verification":[]}' };
      loadedTurns = loadedTurns.concat({ turnId, status: 'completed', items: [item, assistant] });
      serverTurns = loadedTurns;
      if (mode === 'concurrent') serverTurns = serverTurns.concat({ turnId: 'new-independent-turn', status: 'completed' });
      notification({ method: 'item/started', params: { threadId, turnId, item } });
      notification({ method: 'turn/completed', params: { threadId, turn: { id: turnId } } });
    },
    async sendRequest(method, params) {
      if (method === 'thread/turns/list') {
        assert.equal(params.itemsView, 'notLoaded');
        if (params.sortDirection === 'desc') {
          assert.equal(params.limit, 1);
          const turn = serverTurns.at(-1);
          return { data: turn ? [{ id: turn.turnId, status: turn.status }] : [] };
        }
        const index = Number(params.cursor ?? 0);
        if (mode === 'changed-during-validation' && desktopWrites.includes('prompt') && index === serverTurns.length - 1) {
          loadedTurns.at(-1).items.push({ type: 'agentMessage', text: '更正：撤销验证失败。' });
        }
        return { data: serverTurns.slice(index, index + 1).map(turn => ({ id: turn.turnId, status: turn.status })),
          nextCursor: index + 1 < serverTurns.length ? String(index + 1) : null };
      }
      if (method === 'thread/read') {
        assert.equal(historyTruncated, true);
        assert.equal(params.includeTurns, false);
        return { thread: { id: params.threadId, status: { type: mode === 'active-after-revert' ? 'active' : 'idle' } } };
      }
      assert.equal(method, 'thread/revert');
      assert.equal(activeDeferrals, 1);
      assert.equal(params.beforeTurnId, mode === 'rewind-first' ? 'desktop-baseline' : 'desktop-selected');
      desktopWrites.push('revert');
      historyTruncated = true;
      serverTurns = serverTurns.slice(0, mode === 'rewind-first' ? 0 : 1);
      if (mode === 'ready') loadedTurns = serverTurns;
      if (mode === 'new-turn-after-revert') serverTurns = serverTurns.concat({ turnId: 'new-turn', status: 'completed' });
      return { thread: { id: params.threadId } };
    },
    async getTurnCoordinator() {
      return {
        async deferAutomaticTurns(id) {
          assert.equal(id, identity.threadId);
          activeDeferrals++;
          return { [Symbol.dispose]() { activeDeferrals--; } };
        },
      };
    },
    async discardConversationFromCache(id) {
      assert.equal(id, identity.threadId);
      assert.equal(historyTruncated, true);
      assert.equal(activeDeferrals, 1);
      desktopWrites.push('discard-cache');
      resumeState = 'needs_resume';
      loadedTurns = null;
      hasUnreadTurn = false;
    },
    async hydrateBackgroundThreads(ids, options) {
      assert.deepEqual(Array.from(ids), [identity.threadId]);
      assert.equal(options.includeTurns, true); assert.equal(options.refreshExisting, true);
      assert.equal(activeDeferrals, 1);
      assert.equal(loadedTurns, null);
      desktopWrites.push('reload-history');
      if (mode === 'hydrate-failed') throw Error('fixture hydration failed');
      loadedTurns = serverTurns;
      if (mode === 'rewind-first') {
        historyComplete = false;
        setTimeout(() => { historyComplete = true; }, 25);
      }
    },
    async markConversationAsUnread(id) {
      assert.equal(id, identity.threadId);
      desktopWrites.push('restore-unread');
      hasUnreadTurn = true;
    },
    [Symbol.dispose]() { managerDisposals++; },
  };
  context.codexHostServices = async () => ({
    appServerManagers: { async open(host) {
      assert.equal(host, 'local'); openCount++;
      if (changeTargetOnOpen) identity.turnId = 'reused-menu-target';
      return { status: 'ready', manager: rpc };
    } },
    workspaceFiles: { async saveCopy() { return { path: '/desktop/receipt.json' }; } },
  });
  let deepChatTree = null;
  for (let depth = 0; depth < 370; depth++) deepChatTree = { return: deepChatTree };
  const plainActionBar = { memoizedProps: identity, return: deepChatTree };
  trigger.__reactFiber$fixture = { memoizedProps: {}, return: plainActionBar };
  branch.__reactFiber$fixture = detachedMenuTree;
  body.appendChild(trigger);
  api.run = async (threadId, turnId, { manager }) => {
    report = await runRewind(threadId, turnId, { manager, token: 'desktop', timeoutMs: 100,
      saveRun: async () => {}, panel: { update: (...args) => { panelResult = args; } } });
  };
  await context.loadTurnRewindDesktopServices();
  context.refreshTurnRewindMenus();
  assert.equal(button.getAttribute('aria-disabled'), 'false');
  for (mode of ['ready', 'stale-ui', 'rewind-first', 'active-after-revert', 'new-turn-after-revert', 'pending-local-turn', 'hydrate-failed',
    'stale-history', 'concurrent', 'changed-during-role-check', 'changed-during-validation', 'follower', 'partial-history']) {
    identity.turnId = mode === 'rewind-first' ? 'desktop-baseline' : 'desktop-selected';
    loadedTurns = original;
    serverTurns = mode === 'stale-history' ? original.slice(0, 1) : original;
    resumeState = 'resumed';
    historyTruncated = false;
    historyComplete = mode !== 'partial-history';
    hasUnreadTurn = ['stale-ui', 'hydrate-failed'].includes(mode);
    desktopWrites.length = 0;
    await button.click();
    assert.equal(activeDeferrals, 0, 'release the target conversation queue deferral');
    if (['ready', 'stale-ui', 'rewind-first'].includes(mode)) {
      const expected = ['prompt', 'revert'];
      if (mode !== 'ready') expected.push('discard-cache', 'reload-history');
      if (mode === 'stale-ui') expected.push('restore-unread');
      assert.deepEqual(desktopWrites, expected);
      assert.equal(report.status, 'complete');
      assert.equal(report.historyTruncated, true);
      assert.deepEqual(loadedTurns.map(turn => turn.turnId), mode === 'rewind-first' ? [] : ['desktop-baseline']);
      assert.equal(historyComplete, true, 'a transient empty cache does not prove that first-turn rewind finished');
      assert.equal(hasUnreadTurn, mode === 'stale-ui');
      assert.equal(panelResult[2], true);
    } else if (['active-after-revert', 'new-turn-after-revert', 'pending-local-turn', 'hydrate-failed'].includes(mode)) {
      assert.deepEqual(desktopWrites, mode === 'hydrate-failed'
        ? ['prompt', 'revert', 'discard-cache', 'reload-history', 'restore-unread'] : ['prompt', 'revert']);
      if (mode === 'hydrate-failed') assert.equal(hasUnreadTurn, true);
      assert.equal(report.status, 'ui-refresh-required');
      assert.equal(report.historyTruncated, true);
      assert.equal(panelResult[2], true);
    } else {
      assert.equal(report.status, 'incomplete', mode);
      const stoppedAfterPrompt = ['concurrent', 'changed-during-role-check', 'changed-during-validation'].includes(mode);
      assert.deepEqual(desktopWrites, stoppedAfterPrompt ? ['prompt'] : [], mode);
    }
  }
  const writesBeforeReusedMenu = desktopWrites.length;
  changeTargetOnOpen = true;
  await button.click();
  assert.equal(desktopWrites.length, writesBeforeReusedMenu, 'menu changed while opening the RPC');
  assert.match(toasts.at(-1), /菜单已变化/);
  assert.equal(managerDisposals, openCount, 'release every opened manager, including a reused menu');
  assert.equal(subscriptionDisposals, subscriptions, 'release the notification subscription on completion and errors');
  assert.equal(notification, null);

  // 重注入保留控制器对象，不丢在途任务；旧观察器和菜单项被回收。
  vm.runInContext(`(() => {${shard('85-turn-rewind-controller.js') + shard('86-turn-rewind-menu.js')}
    window.fixtureSync = syncCodexPlusTurnRewind;
  })()`, context);
  assert.equal(context.__codexPlusTurnRewind, api); assert.equal(disconnects, 1);
  assert.equal((await api.exportRecord({ id: 'desktop' })).path, '/desktop/receipt.json');
  context.fixtureSync();
  settings.turnRewind = false; context.fixtureSync();
  assert.equal(menu.children.length, 2); assert.equal(disconnects, 2);
  assert.equal(api.canRun('fixture-chat', 'fixture-turn'), false);
  console.log('PASS: native trigger association, deep portal ancestry, lazy registry exports, current committed turn identity, opt-in lifecycle, busy/remote/conflicting-owner/unsupported guards, native JSON export and reinjection handoff.');
})().catch(error => { console.error(error); process.exitCode = 1; });
