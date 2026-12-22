  function codexPlusRemoteUuid() {
    if (typeof globalThis !== "undefined" && globalThis.crypto && typeof globalThis.crypto.randomUUID === "function") {
      return globalThis.crypto.randomUUID();
    }
    return `fallback-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
  }

  // 同一管理器只保留一个索引订阅。最后一次等待结束后限时释放，页面重注入后不再续租。
  const codexPlusRemoteIndex = {
    version: 0, epoch: codexPlusRemoteUuid(), ids: new Set(), listeners: new Set(),
    lease: null, pending: null, timer: null,
  };

  function codexPlusReleaseRemoteIndex() {
    const state = codexPlusRemoteIndex;
    clearTimeout(state.timer);
    const lease = state.lease;
    state.lease = null;
    state.pending = null;
    lease?.[Symbol.dispose]?.();
    state.version++;
    for (const wake of state.listeners) wake();
  }

  function codexPlusTouchRemoteIndexLease() {
    const state = codexPlusRemoteIndex;
    clearTimeout(state.timer);
    state.timer = setTimeout(codexPlusReleaseRemoteIndex, 30000);
    state.timer?.unref?.();
  }

  async function codexPlusIndexChanges(client, since) {
    const state = codexPlusRemoteIndex;
    const cursor = () => `${state.epoch}:${state.version}`;
    codexPlusTouchRemoteIndexLease();
    if (!state.pending) {
      state.pending = (async () => {
        const lease = await client.subscribe({ type: "notification", key: { hostId: "local" },
          methods: ["thread/started", "thread/archived", "thread/unarchived", "thread/deleted", "thread/reverted",
            "thread/name/updated", "thread/status/changed", "thread/readState/changed", "thread/queue/changed",
            "thread/project/updated", "turn/started", "turn/completed", "serverRequest/resolved"],
          listener: ({ params }) => {
            if (!codexPlusInjectionStillCurrent()) return;
            const id = params?.threadId ?? params?.thread?.id;
            if (typeof id === "string" && state.ids.size < 256) state.ids.add(id);
            state.version++;
            for (const wake of state.listeners) wake();
          },
        });
        state.lease = lease;
        lease.onRpcBroken?.(() => { if (state.lease === lease) codexPlusReleaseRemoteIndex(); });
      })().catch(error => { state.pending = null; throw error; });
    }
    await state.pending;
    if (since === cursor()) {
      const event = Promise.withResolvers();
      const timer = setTimeout(event.resolve, 10000);
      timer?.unref?.();
      state.listeners.add(event.resolve);
      try { await event.promise; } finally { clearTimeout(timer); state.listeners.delete(event.resolve); }
    }
    codexPlusTouchRemoteIndexLease();
    const ids = Array.from(state.ids);
    state.ids.clear();
    return { cursor: cursor(), ids };
  }

  // 返回给旧客户端的截断数量按轻量的轮次 ID 页统计，不读取整份正文。
  const codexPlusEarlierCounts = new Map();
  async function codexPlusCountEarlier(client, threadId, cursor) {
    if (!cursor) return 0;
    const key = JSON.stringify([threadId, cursor]);
    if (codexPlusEarlierCounts.has(key)) return codexPlusEarlierCounts.get(key);
    let remaining = 0;
    for (let i = 0; cursor && i < 100; i++) {
      const page = await client.sendRequest("thread/turns/list", { threadId, cursor, sortDirection: "desc", limit: 500, itemsView: "notLoaded" });
      if (!page.data?.length || page.nextCursor === cursor) break;
      remaining += page.data.length;
      cursor = page.nextCursor;
    }
    if (codexPlusEarlierCounts.size >= 128) codexPlusEarlierCounts.delete(codexPlusEarlierCounts.keys().next().value);
    codexPlusEarlierCounts.set(key, remaining);
    return remaining;
  }

  async function codexPlusRemoteTurns(client, threadId, before, cursor, limit) {
    let token = null;
    if (cursor) {
      const bound = JSON.parse(cursor);
      if (bound.threadId !== threadId || bound.before !== before || typeof bound.token !== "string") throw Error("历史游标与当前会话不匹配");
      token = bound.token;
    }
    let page;
    try {
      page = await client.sendRequest("thread/turns/list", { threadId, cursor: token, limit, sortDirection: "desc", itemsView: "full" });
    } catch (error) {
      if (!token && /unavailable before first user message/.test(String(error))) return { turns: [], truncatedTurns: 0, earlierCursor: null };
      throw error;
    }
    if (!Array.isArray(page?.data) || (token && token === page.nextCursor)) throw Error("无效的会话历史页");
    const turns = page.data.slice().reverse();
    const earlierCursor = page.nextCursor && turns.length ? JSON.stringify({ threadId, before: turns[0].id, token: page.nextCursor }) : null;
    const truncatedTurns = await codexPlusCountEarlier(client, threadId, page.nextCursor);
    return { turns, truncatedTurns, earlierCursor };
  }

  // 此处是进程内部动作表，业务入参由 Rust 逐字段构造。手机不能传入方法名、启动参数或脚本。
  const codexPlusRemoteMethods = new Set([
    "thread/name/set", "thread/fork", "thread/compact/start", "thread/archive", "thread/unarchive", "thread/revert",
    "thread/readState/update", "thread/read", "thread/resume", "thread/turns/list",
    "thread/queue/add", "thread/queue/update", "thread/queue/delete", "thread/queue/start", "thread/queue/list", "thread/queue/reorder",
    "fs/getMetadata", "fs/readFile", "fs/readDirectory",
  ]);

  async function codexPlusRemoteOperation(client, { method, args }) {
    if (!codexPlusRemoteMethods.has(method)) throw Error("不支持的会话操作");
    if (method.startsWith("thread/")) {
      if (!args?.threadId) throw Error("没有会话 ID");
      await codexPlusRemoteConversation(client, args.threadId);
    }
    const result = await client.sendRequest(method, args);
    if (method === "thread/revert") codexPlusEarlierCounts.clear();
    return result;
  }
