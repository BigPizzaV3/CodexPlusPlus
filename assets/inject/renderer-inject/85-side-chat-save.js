  // 只保存结构化缓存，不读取虚拟列表里的 DOM 文本。数据跨热重注入保留，DOM 每次现取。
  const sideChatSaveState = window.__codexPlusSideChatSaveState
    || (window.__codexPlusSideChatSaveState = { entries: new Map(), manager: null, resolving: null, scanning: false });
  const sideChatSaveSelector = '[data-codex-plus-ext="side-chat-save"]';
  const sideChatSaveActions = new WeakMap();
  registerCodexPlusExtensionSelector(sideChatSaveSelector);
  document.querySelectorAll(sideChatSaveSelector).forEach(button => button.remove());

  function sideChatSaveEnabled() {
    return codexPlusSettings().sideChatSave === true && !globalThis.__codexPlusBuiltinInactive?.has("side-chat-save");
  }

  const sideChatSourceForkTimeoutMs = 3000;

  async function sideChatSource(sourceId, boundary = {}, timeoutMs = 0) {
    const request = postJson("/side-chat/source", { host_id: "local", source_id: sourceId, ...boundary });
    let result;
    if (timeoutMs > 0 && typeof setTimeout === "function") {
      let timer = null;
      try {
        result = await Promise.race([
          request,
          new Promise((_, reject) => {
            timer = setTimeout(() => reject(Error("读取主会话历史超时")), timeoutMs);
          }),
        ]);
      } finally {
        if (timer !== null && typeof clearTimeout === "function") clearTimeout(timer);
      }
    } else {
      result = await request;
    }
    if (result?.status !== "ok" || (!result.source_ref && typeof result.content !== "string")) {
      throw Error(result?.message || "无法读取主会话历史");
    }
    return result;
  }

  /**
   * 内置拓展「侧聊保存」：经公开的 `codex/exchange` 中间件包住 app-server 请求，临时旁支分叉时记下主历史；
   * 保存按钮跟着页面扫描（ctx.onScan）维护。拓展卸下时中间件跟着撤掉，旁支请求原样发出，按钮撤下。
   */
  function codexPlusSideChatSaveExtension(ctx) {
    ctx.intercept("codex/exchange", (exchange, next) => next({
      ...exchange,
      send: () => sendCodexSideChatNativeRequest(exchange, exchange.method, exchange.params, exchange.send),
    }));
    codexPlusAlignWith(ctx, refreshSideChatSaveButtons, { scan: "deferred", settings: true });
  }

  // client 只用到 hostId（中间件传的是 exchange 本身）。
  async function sendCodexSideChatNativeRequest(client, method, params, send) {
    if (client.hostId !== "local") return send();
    if (method === "thread/stop" || method === "thread/unsubscribe") {
      const result = await send();
      sideChatSaveState.entries.delete(params?.threadId);
      return result;
    }
    if (!sideChatSaveEnabled() || method !== "thread/fork" || params?.ephemeral !== true) return send();
    let source, error;
    try {
      // 给分叉前的采源加时间上限：主会话极大或磁盘繁忙时不能卡住原生 thread/fork（#3615）。
      source = await sideChatSource(params.threadId, {
        last_turn_id: params.lastTurnId, before_turn_id: params.beforeTurnId,
      }, sideChatSourceForkTimeoutMs);
    } catch (reason) {
      // 采集失败不阻止原生旁支创建；保存时明确报错，不用最新主历史冒充原副本。
      error = reason.message;
    }
    const result = await send();
    const id = result?.thread?.id;
    if (id) sideChatSaveState.entries.set(id, { source, error });
    return result;
  }

  function sideChatTurns(conversation) {
    const history = conversation.turnHistory;
    // 旧版包一层 { kind: "canonical", history }；26.1201 起 RPC 快照里 turnHistory 直接就是历史对象。
    const canonical = history?.kind === "canonical" ? history.history
      : Array.isArray(history?.islands) && history.entitiesByKey ? history : null;
    if (canonical && canonical.isComplete !== true) {
      throw Error("旁支历史尚未完整加载，暂不能保存");
    }
    if (conversation.turnsPagination?.hasLoadedOldest === false) {
      throw Error("旁支历史尚未完整加载，暂不能保存");
    }
    const cached = canonical
      ? canonical.islands.flatMap(island => island.entries.map(entry => canonical.entitiesByKey[entry.value]))
      : [];
    const turns = [...cached, ...(conversation.turns || [])];
    if (turns.some(turn => !turn || (!turn.turnId && (turn.items?.length || sideChatRunning(turn))))) {
      throw Error("旁支历史尚未完整加载，暂不能保存");
    }
    return [...new Map(turns.filter(turn => turn.turnId).map(turn => [turn.turnId, turn])).values()];
  }

  function sideChatRunning(record) {
    return record.status === "inProgress" || record.status === "in_progress";
  }

  function sideChatSaveReady(conversation, boundary) {
    if (conversation?.ephemeral !== true || conversation.sideConversation !== true || conversation.hostId !== "local") {
      throw Error("目前只支持保存本地临时旁支");
    }
    const history = sideChatTurns(conversation);
    if (!history.length) throw Error("旁支还没有可保存的对话");
    if (boundary?.some((id, index) => history[index]?.turnId !== id)) {
      throw Error("旁支历史尚未完整加载，暂不能保存");
    }
    // 预约之后可能已经发了下一轮。只等待、导出预约时的前缀，审批归属不明时继续等待。
    const turns = boundary ? history.slice(0, boundary.length) : history;
    return {
      active: (history.length === turns.length && conversation.threadRuntimeStatus?.type === "active") || !!conversation.requests?.length
        || turns.some(turn => sideChatRunning(turn) || turn.items.some(sideChatRunning)),
      turns: turns.map(({ turnId, status, error, items }) => ({ turnId, status, error, items })),
    };
  }

  // Codex 26.1201 起（rspack）会话管理器挪到 RPC 另一侧：没有 getForHostId 注册表，渲染进程里拿不到本地 manager。
  // 改用原生取管理器的入口 V(scope, hostId)（与原生 setThreadGoal 等调用同一个），返回跨进程 RPC stub，
  // 方法都要 await，hostId 也不是字符串。这里包成一个和旧 manager 同名方法的适配器，保存流程两边共用。
  function sideChatRpcGetter(runtime) {
    if (sideChatSaveState.rpcGetter) return sideChatSaveState.rpcGetter;
    const marker = "AppServerManager RPC is unavailable for hostId:";
    const candidates = new Set();
    for (const { exports } of codexRspackModulesWithSource(runtime, source => source.includes(marker))) {
      let keys = [];
      try { keys = Object.keys(exports); } catch { continue; }
      for (const key of keys) {
        let value, text = "";
        try { value = exports[key]; } catch { continue; }
        if (typeof value !== "function") continue;
        try { text = Function.prototype.toString.call(value); } catch { continue; }
        // 原生 getter 是千把字的小函数；同模块里的 manager 工厂、类定义体量大得多。
        if (text.length < 4000 && text.includes(".forHost(") && text.includes(marker)) candidates.add(value);
      }
    }
    if (candidates.size !== 1) return null;
    sideChatSaveState.rpcGetter = candidates.values().next().value;
    return sideChatSaveState.rpcGetter;
  }

  function sideChatAppScope() {
    const cached = sideChatSaveState.scope?.deref();
    if (cached) return cached;
    const stack = [window.__codexRoot?._internalRoot?.current], seen = new Set();
    while (stack.length && seen.size < 50000) {
      const fiber = stack.pop();
      if (!fiber || seen.has(fiber)) continue;
      seen.add(fiber);
      if (fiber.sibling) stack.push(fiber.sibling);
      if (fiber.child) stack.push(fiber.child);
      for (let hook = fiber.memoizedState, count = 0; hook && count++ < 2000; hook = hook.next) {
        const scope = Array.isArray(hook.memoizedState) ? hook.memoizedState[0] : hook.memoizedState?.current;
        if (typeof scope?.get === "function" && scope.scope?.__scopeBrand === "AppScope") {
          sideChatSaveState.scope = new WeakRef(scope);
          return scope;
        }
      }
    }
    return null;
  }

  function sideChatRpcManager(stub) {
    // 项目归属走宿主服务 threadProjectAssignments（原生 fork 登记归属用的同一个）；
    // 归属是 { assignment, projectless } 成员关系，项目会话和「此计算机」会话都要照搬。
    const memberships = async () => {
      const host = await codexHostServices();
      const store = Object.hasOwn(host, "threadProjectAssignments") ? host.threadProjectAssignments : null;
      if (!store) throw Error("当前 Codex 版本无法登记项目归属，原旁支已保留");
      return store;
    };
    const readMembership = async (store, id) => {
      const value = await store.readMemberships();
      if (!value || typeof value.assignments !== "object" || !Array.isArray(value.projectlessThreadIds)) {
        throw Error("当前 Codex 版本无法读取项目归属，原旁支已保留");
      }
      return { assignment: value.assignments[id] ?? null, projectless: value.projectlessThreadIds.includes(id) };
    };
    return {
      rpc: true,
      getConversation: id => stub.getConversation(id),
      getThreadExecutionState: id => stub.getThreadExecutionState(id),
      sendRequest: (method, params) => stub.sendRequest(method, params),
      setThreadTitle: (id, title) => stub.setThreadTitle(id, title),
      refreshRecentConversations: () => stub.refreshRecentConversations(),
      // 分叉命名只用到 id / forkedFromId / title；原生也是用这份清单给分叉编号。
      async getRecentConversations() {
        const entries = await stub.getForkTitleEntries();
        return [...new Map((Array.isArray(entries) ? entries : [])
          .map(entry => [entry.conversationId, { id: entry.conversationId, forkedFromId: entry.forkedFromId, title: entry.title }]))
          .values()];
      },
      getThreadProjectAssignment: async id => readMembership(await memberships(), id),
      async saveThreadMembership(id, membership) {
        const store = await memberships();
        if (membership.assignment) await store.setAssignment({ threadId: id, assignment: membership.assignment });
        if (membership.projectless) await store.setProjectless({ threadId: id, projectless: true });
        const actual = await readMembership(store, id);
        if (actual.projectless !== membership.projectless
          || actual.assignment?.projectKind !== membership.assignment?.projectKind
          || actual.assignment?.projectId !== membership.assignment?.projectId) {
          throw Error("新会话的项目归属校验失败，原旁支已保留");
        }
      },
    };
  }

  async function sideChatManager() {
    const cached = sideChatSaveState.manager?.deref();
    if (cached && cached.requestClient?.disposed !== true) return cached;
    const runtime = typeof codexRspackRuntime === "function" ? await codexRspackRuntime() : null;
    if (runtime) {
      const getter = sideChatRpcGetter(runtime), scope = getter && sideChatAppScope();
      if (!scope) throw Error("当前 Codex 版本的旁支接口尚未就绪");
      // stub 断线后会换新的，每次现取；V 和 scope 可以缓存。
      return sideChatRpcManager(getter(scope, "local"));
    }
    if (sideChatSaveState.resolving) return sideChatSaveState.resolving;
    sideChatSaveState.resolving = (async () => {
      const module = await loadOptionalCodexAppModule("app-shared-");
      const registries = Object.values(module || {}).filter(value =>
        typeof value === "function" && typeof value.prototype?.getForHostId === "function");
      const stack = [window.__codexRoot?._internalRoot?.current], seen = new Set();
      while (stack.length && seen.size < 50000) {
        const fiber = stack.pop();
        if (!fiber || seen.has(fiber)) continue;
        seen.add(fiber);
        if (fiber.sibling) stack.push(fiber.sibling);
        if (fiber.tag === 22 && fiber.memoizedState !== null) continue;
        if (fiber.child) stack.push(fiber.child);
        for (let hook = fiber.memoizedState, count = 0; hook && count++ < 2000; hook = hook.next) {
          const scope = Array.isArray(hook.memoizedState) ? hook.memoizedState[0] : hook.memoizedState?.current;
          if (typeof scope?.get !== "function" || !scope.scope) continue;
          for (const Registry of registries) {
            try {
              const manager = new Registry(scope).getForHostId("local");
              if (typeof manager?.getConversation === "function" && manager.getHostId() === "local") {
                sideChatSaveState.manager = new WeakRef(manager);
                return manager;
              }
            } catch {}
          }
        }
      }
      throw Error("当前 Codex 版本的旁支接口尚未就绪");
    })().finally(() => { sideChatSaveState.resolving = null; });
    return sideChatSaveState.resolving;
  }

  // 26.1201 起请求不再经过渲染进程，codex/exchange 看不到原生 thread/fork，只能在旁支标签出现时补采。
  // 原生旁支分叉不带轮次边界（复制分叉那一刻的整份主历史），所以这里不截轮次，固定此刻的主历史长度和校验值，
  // 再要求每一行都不晚于旁支创建时间（createdAt 按秒取整，放宽到同一秒内）：主会话之后的新内容会让采集失败，
  // 保存时明确报错，不用更新过的主历史冒充原副本。
  function captureSideChatSource(conversation) {
    const id = conversation.id;
    if (sideChatSaveState.entries.has(id)) return;
    const entry = {};
    sideChatSaveState.entries.set(id, entry);
    // 旁支关闭的通知同样看不到，只按数量淘汰最早且不在保存中的记录。
    for (const [key, value] of sideChatSaveState.entries) {
      if (sideChatSaveState.entries.size <= 64) break;
      if (key !== id && !value.busy) sideChatSaveState.entries.delete(key);
    }
    entry.capture = (async () => {
      try {
        if (!conversation.forkedFromId || !Number.isFinite(conversation.createdAt)) {
          throw Error("这条旁支缺少主会话信息，无法保存");
        }
        const source = await sideChatSource(conversation.forkedFromId, { latest_timestamp: true });
        const latest = source.latest_timestamp_ms;
        if (!Number.isFinite(latest) || latest >= conversation.createdAt + 1000) {
          throw Error("旁支创建后主历史已有变化，无法准确恢复原分叉位置；原旁支未改动");
        }
        delete source.latest_timestamp_ms;
        entry.source = source;
      } catch (error) {
        entry.error = error.message || "无法读取主会话历史";
      } finally {
        delete entry.capture;
      }
    })();
  }

  async function sideChatSavedSource(conversation, entry) {
    if (entry.capture) await entry.capture;
    // 旧版大小限制导致的采集失败，可以按旧旁支的时间校验重新读取。
    if (/^(会话文件超过分享大小限制|主会话历史超过 16 MiB 上限)$/.test(entry.error || "")) delete entry.error;
    if (entry.error) throw Error(entry.error);
    if (entry.source) {
      if (conversation.forkedFromId && conversation.forkedFromId !== entry.source.source_id) {
        throw Error("主会话与创建旁支时的来源不符，原旁支已保留");
      }
      return entry.source;
    }
    // 安装功能之前已存在的旁支，只在父历史没有后续变化时恢复。
    if (!conversation.forkedFromId || !Number.isFinite(conversation.createdAt)) {
      throw Error("这条旁支没有创建时的主历史副本，请开启功能后新建旁支");
    }
    const source = await sideChatSource(conversation.forkedFromId, { check_timestamps: true });
    const timestamps = source.timestamps || source.content?.trim().split("\n").map(line => JSON.parse(line).timestamp);
    const unchanged = timestamps?.every(timestamp => {
      const at = Date.parse(timestamp);
      return Number.isFinite(at) && at <= conversation.createdAt;
    });
    if (!unchanged) throw Error("这条旧旁支创建后主历史已有变化，无法准确恢复原分叉位置；原旁支未改动");
    entry.source = source;
    return source;
  }

  function verifySavedSideChat(thread, expectedId, turns, parentTurnId) {
    if (thread?.id !== expectedId || thread.ephemeral !== false || !thread.path) {
      throw Error("新会话恢复校验失败，原旁支已保留");
    }
    if (parentTurnId) {
      const first = thread.turns?.findIndex(value => value.id === turns[0]?.turnId);
      if (!(first > 0) || thread.turns[first - 1]?.id !== parentTurnId) {
        throw Error("新会话缺少分叉前的主会话历史，原旁支已保留");
      }
    }
    for (const turn of turns) {
      const actual = thread.turns?.find(value => value.id === turn.turnId);
      if (!actual || actual.status !== turn.status) {
        throw Error("新会话历史不完整，原旁支已保留");
      }
      for (const item of turn.items) {
        const saved = actual.items.find(value => value.id === item.id);
        if (!saved || sideChatRunning(saved) || (item.type === "agentMessage" && saved.text !== item.text)) {
          throw Error("新会话历史不完整，原旁支已保留");
        }
        if (item.type !== "userMessage") continue;
        for (const [index, input] of item.content.entries()) {
          const part = saved.content?.[index];
          if (input.type === "text" && part?.text !== input.text) {
            throw Error("新会话历史不完整，原旁支已保留");
          }
          if (!["image", "localImage", "local_image"].includes(input.type)) continue;
          if (part?.type !== "image" || !part.url || (input.type === "image" && part.url !== input.url)) {
            throw Error("新会话图片不完整，原旁支已保留");
          }
        }
      }
    }
  }

  function sideChatActiveThread() {
    const ref = typeof currentSessionRef === "function" ? currentSessionRef() : null;
    if (ref?.host_id && ref.host_id !== "local") return "";
    const path = window.location?.pathname || window.location?.href?.replace(/^[^/]+\/\/[^/]+/, "");
    const route = path?.match(/^\/local\/([a-zA-Z0-9_-]+)(?:[/?#]|$)/)?.[1];
    if (route && ref?.session_id && route !== ref.session_id) return "";
    const id = route || (ref?.host_id === "local" ? ref.session_id : "");
    // 路由可能先于主输入框更新。此时不能据新地址关闭仍在原页上的旁支标签。
    for (const marker of document.querySelectorAll("[data-above-composer-conversation-id]")) {
      const root = marker.closest?.("[data-codex-composer-root]");
      if (!root?.getBoundingClientRect?.().width || root.closest(
        '[data-tab-id^="sidechat:"],[data-app-shell-active-page=false],[data-codex-inactive-chat-pane],[hidden],[inert],[aria-hidden=true]')) continue;
      const mounted = marker.getAttribute("data-above-composer-conversation-id");
      if (mounted && mounted !== id && mounted !== `local:${id}`) return "";
    }
    return id;
  }

  async function openSavedSideChat(id, stillHere) {
    try {
      if (!stillHere()) return false;
      const row = document.querySelector?.(`[data-app-action-sidebar-thread-id="local:${id}"]`);
      const open = row?.querySelector('button[data-interactive-row-button="true"]');
      const ref = open?.offsetWidth ? sessionRefFromRow(row) : null;
      if (ref?.host_id === "local" && ref.session_id === id && !open.disabled
          && !open.closest?.('[inert],[aria-hidden=true],[data-app-shell-active-page=false],[aria-disabled=true]')) {
        open.click();
      } else {
        const module = await loadOptionalCodexAppModule("app-shared-");
        const dispatcher = codexServiceTierDispatcherFromModule(module);
        if (typeof dispatcher?.dispatchHostMessage !== "function" || !stillHere()) return false;
        const result = dispatcher.dispatchHostMessage({ type: "navigate-to-route", path: `/local/${id}` });
        Promise.resolve(result).catch(() => {});
      }
      // 部分版本仍暴露旧 dispatcher，但已经不再响应这条消息。
      for (const delay of [0, 100, 250, 500, 1000]) {
        if (delay) await new Promise(resolve => setTimeout(resolve, delay));
        const current = sideChatActiveThread();
        if (current === id) return true;
        if (current && !stillHere()) return false;
      }
    } catch {}
    return false;
  }

  async function assignSavedSideChat(manager, id, assignment) {
    if (assignment == null) return;
    if (manager.rpc) return manager.saveThreadMembership(id, assignment);
    // 原生 fork 同时登记项目归属；cwd 和显示名称都不能替代项目 ID。
    if (typeof manager.runtimeSettings?.saveThreadProjectAssignment === "function") {
      await manager.runtimeSettings.saveThreadProjectAssignment({ threadId: id, assignment });
    } else if (typeof manager.threadWorkspaceStorage?.setProjectAssignment === "function") {
      await manager.threadWorkspaceStorage.setProjectAssignment(id, assignment);
    } else {
      throw Error("当前 Codex 版本无法登记项目归属，原旁支已保留");
    }
    const actual = await manager.getThreadProjectAssignment(id);
    if (actual?.projectKind !== assignment.projectKind || actual?.projectId !== assignment.projectId) {
      throw Error("新会话的项目归属校验失败，原旁支已保留");
    }
  }

  function sideChatTabs() {
    // 标签头、外层 controller 和内容区都可能有 data-tab-id，只认标签头直属的原生关闭按钮。
    return [...document.querySelectorAll('[data-tab-id^="sidechat:"]')]
      .filter(tab => tab.querySelector(':scope > [data-app-shell-tab-close-button]'));
  }

  function sideChatForkTitle(source, conversations) {
    const title = source?.title?.trim();
    if (!title) return null;
    // 与原生分叉一致：同一分叉链递增编号，标题连同后缀最多 60 字符。
    const threads = new Map([...conversations, source].map(thread => [thread.id, thread]));
    const parse = value => {
      const match = value?.trim().match(/^(.*) \((\d+)\)$/u);
      return match && Number(match[2]) >= 2 ? { base: match[1], number: Number(match[2]) } : null;
    };
    const numbered = (base, number) => {
      const suffix = ` (${number})`, limit = 60 - suffix.length;
      return `${base.length > limit ? `${base.slice(0, limit - 1).trimEnd()}…` : base}${suffix}`;
    };
    const ordinal = (value, base) => {
      const clean = value?.trim() || "", parsed = parse(clean);
      return clean === base ? 1 : parsed && numbered(base, parsed.number) === clean ? parsed.number : null;
    };
    const lineage = id => {
      const result = [], seen = new Set();
      for (let thread = threads.get(id); thread && !seen.has(thread.id); thread = threads.get(thread.forkedFromId)) {
        seen.add(thread.id); result.push(thread);
      }
      return result;
    };
    let base = title, root = source.id;
    const parsed = parse(title);
    if (parsed && source.forkedFromId) {
      const parents = lineage(source.forkedFromId);
      if (!parents.length) base = parsed.base;
      findRoot: for (const parent of parents) {
        for (const candidate of [parent.title?.trim() || "", parse(parent.title)?.base || ""]) {
          if (!candidate || numbered(candidate, parsed.number) !== title) continue;
          base = candidate; root = parent.id;
          for (const ancestor of lineage(parent.forkedFromId)) {
            if (ordinal(ancestor.title, base) == null) break;
            root = ancestor.id;
          }
          break findRoot;
        }
      }
    }
    let highest = 1;
    for (const thread of threads.values()) {
      if (lineage(thread.id).some(ancestor => ancestor.id === root)) {
        highest = Math.max(highest, ordinal(thread.title, base) || 0);
      }
    }
    return numbered(base, highest + 1);
  }

  function cancelPendingSideChatSave(entry) {
    if (entry.operation?.submitted) return;
    entry.operation = null;
    entry.waiting = false;
    entry.busy = false;
  }

  async function saveSideChat(id, originTab, displayed) {
    let entry = sideChatSaveState.entries.get(id);
    if (!entry) { entry = {}; sideChatSaveState.entries.set(id, entry); }
    if (entry.waiting) {
      cancelPendingSideChatSave(entry);
      showToast("已取消自动保存，原旁支未改动");
      refreshSideChatSaveButtons();
      return;
    }
    if (entry.busy) return;
    const origin = sideChatActiveThread();
    const href = window.location?.href;
    const operation = { submitted: false };
    entry.operation = operation;
    const current = () => entry.operation === operation && sideChatSaveState.entries.get(id) === entry
      && sideChatSaveEnabled() && (!originTab || (originTab.isConnected !== false
        && originTab.getAttribute("data-tab-id") === `sidechat:${id}`));
    entry.busy = true;
    refreshSideChatSaveButtons();
    try {
      if (!sideChatSaveEnabled()) throw Error("旁支保存功能已关闭");
      const manager = await sideChatManager();
      if (!current()) return;
      // 旧版 manager 同步返回；26.1201 的 RPC 适配器返回 Promise，统一 await。
      let conversation = await manager.getConversation(id);
      if (!current() || conversation?.id !== id) return;
      let snapshot = sideChatSaveReady(conversation, displayed?.turnIds);
      const boundary = displayed?.turnIds || snapshot.turns.map(turn => turn.turnId);
      const deferred = displayed?.active || snapshot.active;
      if (deferred) {
        if (snapshot.active && !conversation.requests?.length
          && !snapshot.turns.some(turn => sideChatRunning(turn) || turn.items.some(sideChatRunning))) {
          throw Error("尚未确认旁支本轮的消息，请稍后重试");
        }
        entry.waiting = true;
        showToast("本轮结束后将自动保存，请保留旁支标签");
        refreshSideChatSaveButtons();
        // 原生 RPC 不一定转发完成事件。只在用户预约后等候，不采集或写入半轮消息。
        while (snapshot.active) {
          await new Promise(resolve => setTimeout(resolve, 1500));
          if (!current()) return;
          conversation = await manager.getConversation(id);
          if (!current() || conversation?.id !== id) return;
          snapshot = sideChatSaveReady(conversation, boundary);
        }
      }
      const fingerprint = JSON.stringify(snapshot.turns);
      const turns = JSON.parse(fingerprint);
      const source = await sideChatSavedSource(conversation, entry);
      if (!current()) return;
      const assignment = await manager.getThreadProjectAssignment(source.source_id);
      if (!current()) return;
      let prepared;
      if (entry.fingerprint !== fingerprint) {
        // 初始化全部成功后再提交本次保存缓存，避免 randomUUID 或标题拉取失败后重试跳过初始化。
        const saveId = crypto.randomUUID();
        const savedAt = new Date().toISOString();
        const savedName = sideChatForkTitle(await manager.getConversation(source.source_id),
          await manager.getRecentConversations());
        if (!current()) return;
        prepared = { fingerprint, saveId, savedAt, savedName, written: null };
      }
      const latest = await manager.getConversation(id);
      if (!current() || latest?.id !== id) return;
      const checked = sideChatSaveReady(latest, boundary);
      if (checked.active || JSON.stringify(checked.turns) !== fingerprint || latest.forkedFromId !== conversation.forkedFromId) {
        throw Error("旁支历史已变化，请重新确认保存");
      }
      if (prepared) Object.assign(entry, prepared);
      // 取消入口一直保留到最后一次异步读取结束，提交前同步切入不可取消状态。
      operation.submitted = true;
      entry.waiting = false;
      for (const tab of sideChatTabs()) {
        if (tab.getAttribute("data-tab-id") !== `sidechat:${id}`) continue;
        const button = tab.querySelector(sideChatSaveSelector);
        if (button?.dataset?.codexSideChatId === id) renderSideChatSaveButton(button, entry, latest);
      }
      if (!entry.written) {
        const result = await postJson("/side-chat/save", {
          host_id: "local", side_id: id, source_id: source.source_id,
          ...(source.source_ref ? { source_ref: source.source_ref } : { source_content: source.content }),
          save_id: entry.saveId, saved_at: entry.savedAt, turns,
        });
        if (result?.status !== "ok") throw Error(result?.message || "保存失败，原旁支已保留");
        entry.written = result;
      }
      const target = entry.written;
      await manager.sendRequest("thread/resume", { threadId: target.session_id, path: target.path, excludeTurns: true,
        ...(conversation.latestModel ? { model: conversation.latestModel } : {}),
      });
      const read = await manager.sendRequest("thread/read", { threadId: target.session_id, includeTurns: true });
      verifySavedSideChat(read.thread, target.session_id, turns, target.parent_turn_id);
      await assignSavedSideChat(manager, target.session_id, assignment);
      const savedName = entry.savedName;
      if (savedName) await manager.setThreadTitle(target.session_id, savedName);
      if (manager.rpc) await manager.refreshRecentConversations();
      else await refreshRecentConversationsForHost();
      // 自动保存不抢焦点；保存期间新来的消息或审批也不能随标签一起关闭。
      const unchanged = async () => {
        try {
          const conversation = await manager.getConversation(id);
          if (conversation?.id !== id || !current()) return false;
          const latest = sideChatSaveReady(conversation);
          return !latest.active && JSON.stringify(latest.turns) === fingerprint;
        } catch { return false; }
      };
      const stillHere = () => current() && (origin === id || origin === source.source_id)
        && window.location?.href === href && sideChatActiveThread() === origin;
      const opened = !deferred && stillHere() && await unchanged() && await openSavedSideChat(target.session_id, stillHere);
      // 26.1201 起旁支标签属于主会话页面，打开新会话后标签已不在 DOM 里，这里找不到也就不关：
      // 原旁支留在主会话里，由用户自己关（原生关闭会先弹「将被删除」确认）。
      if (opened && await unchanged() && sideChatActiveThread() === target.session_id) {
        const tab = sideChatTabs().find(tab => tab.getAttribute("data-tab-id") === `sidechat:${id}`);
        tab?.querySelector(':scope > [data-app-shell-tab-close-button]')?.click?.();
      }
      const message = `已保存为普通会话${savedName ? `「${savedName}」` : ""}${opened ? "" : "，可从聊天列表打开"}`;
      if (!deferred && !opened) {
        showToast(message, { actionLabel: "打开", onAction: async () => {
          const from = sideChatActiveThread();
          const here = window.location?.href;
          const samePage = () => window.location?.href === here && sideChatActiveThread() === from;
          if (!await openSavedSideChat(target.session_id, samePage)) throw Error("请从聊天列表打开已保存的会话");
        } });
      } else {
        showToast(message);
      }
    } catch (error) {
      if (entry.operation === operation) showToast(error.message || "保存失败，原旁支已保留");
    } finally {
      if (entry.operation === operation) {
        entry.operation = null;
        entry.waiting = false;
        entry.busy = false;
        refreshSideChatSaveButtons();
      }
    }
  }

  function renderSideChatSaveButton(button, entry, conversation) {
    const waiting = entry?.waiting === true;
    const busy = entry?.busy === true && !waiting;
    let reason = busy ? "正在保存…" : "保存为普通会话";
    try {
      if (waiting) {
        reason = "取消本轮结束后的自动保存";
        sideChatSaveActions.set(button, { cancel: entry.operation });
      } else if (!busy) {
        const snapshot = sideChatSaveReady(conversation);
        sideChatSaveActions.set(button, { active: snapshot.active, turnIds: snapshot.turns.map(turn => turn.turnId) });
        if (snapshot.active) reason = "本轮结束后自动保存为普通会话";
      }
      button.disabled = busy;
    } catch (error) { button.disabled = true; reason = error.message; }
    const label = waiting ? "取消保存" : busy ? "保存中" : "保存";
    if (button.textContent !== label) {
      button.textContent = label;
      if (busy) {
        const spinner = document.createElement("span");
        spinner.className = "codex-plus-side-chat-save-spinner";
        spinner.setAttribute("aria-hidden", "true");
        button.appendChild(spinner);
      }
    }
    if (button.getAttribute("aria-busy") !== String(busy)) button.setAttribute("aria-busy", String(busy));
    if (button.getAttribute("aria-label") !== reason) button.setAttribute("aria-label", reason);
    button.removeAttribute("title");
    if (button.dataset.codexActionLabel !== reason) button.dataset.codexActionLabel = reason;
  }

  function refreshSideChatSaveButtons() {
    const tabs = sideChatTabs();
    if (!sideChatSaveEnabled()) {
      for (const entry of sideChatSaveState.entries.values()) cancelPendingSideChatSave(entry);
      document.querySelectorAll(sideChatSaveSelector).forEach(button => button.remove());
      return;
    }
    for (const button of document.querySelectorAll(sideChatSaveSelector)) {
      const tab = button.closest?.("[data-tab-id]");
      if (tab && tab.getAttribute("data-tab-id") !== `sidechat:${button.dataset.codexSideChatId}`) button.remove();
    }
    if (!tabs.length) return;
    if (sideChatSaveState.scanning) {
      sideChatSaveState.rescan = true;
      return;
    }
    // RPC 版每读一次会话都要跨进程，流式回复期间页面扫描很密：同一时间只跑一轮，至少隔 500ms，
    // 期间来的扫描合并成结束后的一轮补扫，保证最后一次状态变化之后一定会再刷新一次。
    // 旧版 manager 是本地对象，不限速。
    const wait = sideChatSaveState.lastScanRpc ? Math.max(0, sideChatSaveState.lastScanAt + 500 - Date.now()) : 0;
    sideChatSaveState.scanning = true;
    sideChatSaveState.rescan = false;
    const delay = wait ? new Promise(resolve => setTimeout(resolve, wait)) : Promise.resolve();
    void delay.then(sideChatManager).then(async manager => {
      sideChatSaveState.lastScanAt = Date.now();
      sideChatSaveState.lastScanRpc = manager.rpc === true;
      if (!sideChatSaveEnabled()) return;
      for (const tab of sideChatTabs()) {
        const tabId = tab.getAttribute("data-tab-id");
        if (!tabId?.startsWith("sidechat:")) continue;
        const id = tabId.slice(9);
        let conversation = null;
        try { conversation = await manager.getConversation(id); } catch {}
        if (!sideChatSaveEnabled() || tab.isConnected === false || tab.getAttribute("data-tab-id") !== tabId) continue;
        if (conversation?.id !== id || conversation.sideConversation !== true || conversation.hostId !== "local") {
          tab.querySelector(sideChatSaveSelector)?.remove();
          continue;
        }
        if (manager.rpc && conversation.ephemeral === true) captureSideChatSource(conversation);
        let button = tab.querySelector(sideChatSaveSelector);
        if (!button) {
          button = document.createElement("button");
          button.type = "button";
          button.className = "shrink-0 rounded px-1.5 text-xs text-token-text-secondary hover:text-token-text-primary";
          button.setAttribute("data-codex-plus-ext", "side-chat-save");
          button.setAttribute("aria-label", "保存为普通会话");
          // 原生关闭按钮绝对定位在右侧并使用 z-30，必须留出它的点击区域。
          button.style.cssText = "-webkit-app-region:no-drag;cursor:pointer;min-width:32px;position:relative;z-index:40;margin-inline-end:28px";
          installActionButtonEvents(tab, button, event => {
            event.preventDefault();
            event.stopPropagation();
            const currentId = tab.getAttribute("data-tab-id");
            if (button.disabled || !sideChatSaveEnabled() || tab.isConnected === false || tab.querySelector(sideChatSaveSelector) !== button
                || currentId !== `sidechat:${button.dataset.codexSideChatId}`) return;
            const action = sideChatSaveActions.get(button);
            const entry = sideChatSaveState.entries.get(currentId.slice(9));
            if (!action || action.cancel !== (entry?.waiting ? entry.operation : undefined)) return;
            button.disabled = true;
            void saveSideChat(currentId.slice(9), tab, action);
          });
          tab.insertBefore(button, tab.lastElementChild);
        }
        button.dataset.codexSideChatId = id;
        renderSideChatSaveButton(button, sideChatSaveState.entries.get(id), conversation);
      }
    }).catch(() => {}).finally(() => {
      sideChatSaveState.scanning = false;
      if (sideChatSaveState.rescan) refreshSideChatSaveButtons();
    });
  }

  if (window.__CODEX_PLUS_TEST_SIDE_CHAT__) {
    window.__codexPlusSideChatTest = { send: sendCodexSideChatNativeRequest, turns: sideChatTurns,
      ready: sideChatSaveReady, source: sideChatSavedSource, verify: verifySavedSideChat, title: sideChatForkTitle,
      save: saveSideChat, refresh: refreshSideChatSaveButtons, tabs: sideChatTabs, state: sideChatSaveState,
      capture: captureSideChatSource, rpcManager: sideChatRpcManager, rpcGetter: sideChatRpcGetter };
  }
