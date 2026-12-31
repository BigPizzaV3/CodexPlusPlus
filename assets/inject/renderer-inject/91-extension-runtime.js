  // 注入代际（00-prelude 在每个实例启动时写入）。重新注入后旧实例留下的常驻循环
  // 靠它自检并退出，否则每注入一次就多叠一套轮询。测试片段可能只抽这个文件，
  // 所以对「变量不存在」做一次兜底。
  const codexPlusInjectionGeneration = typeof codexPlusRuntimeGeneration === "undefined"
    ? (window.__codexPlusRuntimeGeneration || 0)
    : codexPlusRuntimeGeneration;
  const codexPlusInjectionStillCurrent = () =>
    (window.__codexPlusRuntimeGeneration || 0) === codexPlusInjectionGeneration;

  /**
   * 拓展运行时内核：codexPlus.extension(apply)
   *
   * 在 register* 之上加一层「拓展实例」：ctx 上的每一次注册（UI 项、事件监听、
   * 中间件、DOM 监听、定时器、自定义副作用）都绑定到实例的寿命上，卸载时按注册
   * 逆序自动撤销。拓展作者不必再自己维护 dispose 列表，热重载也不会残留旧实例。
   *
   * 两种拓展间耦合方式：
   *   - 事件：ctx.on / ctx.emit，一对多通知，处理器抛错互不影响
   *   - waterfall：ctx.intercept / ctx.waterfall，中间件链，handler(value, next)
   *     调 next(v) 交给下一个，不调即短路；调了 next 却没 return 时沿用 next 的结果；
   *     没有中间件时原样返回
   *
   * 宿主后续会在协议层、界面层的关键点调用 codexPlusRunWaterfall /
   * codexPlusEmitExtensionEvent，拓展用同一套 ctx 接口挂上去。设计见
   * docs/plans/2026-10-30-codexpp-extension-system-design.md。
   *
   * 和 91-extension-api.js 一样只做定义、不读 DOM，挂载在 99-startup。
   */

  /** 事件名 → 监听者集合。监听者带 scriptKey，出错时记到对应脚本。 */
  const codexPlusExtensionListeners = new Map();
  /** 中间件链名 → 中间件数组，按 order、再按注册先后排序。 */
  const codexPlusExtensionInterceptors = new Map();
  let codexPlusExtensionInterceptorSeq = 0;

  /**
   * `codex/exchange` 挂在页面里 app-server 请求客户端的 sendRequest 补丁上。Codex 26.1201 起（rspack 分块）
   * 请求在宿主进程里发出、不经过页面，这条链不会再被调用；只有 RPC 层的 `codex/request` 还拦得到。
   * 在新版上注册时给第三方拓展记一条错误，免得作者以为挂上了。内置的侧聊保存在新版另有补采路径，不提示。
   */
  function codexPlusWarnRetiredExchange(scriptKey) {
    if (!scriptKey || String(scriptKey).startsWith("builtin:") || typeof codexRspackRuntime !== "function") return;
    const script = window.__codexPlusUserScripts?.scripts?.[scriptKey];
    void Promise.resolve().then(() => codexRspackRuntime()).then((runtime) => {
      if (!runtime || script !== window.__codexPlusUserScripts?.scripts?.[scriptKey]) return;
      codexPlusMarkExtensionFailure(scriptKey,
        "codex/exchange 在 Codex 26.1201 及更新版本上不再生效（请求不经过页面），请改用 codex/request");
    }).catch(() => {});
  }
  /** 存活的拓展实例，供诊断查看。 */
  const codexPlusExtensionInstances = new Set();
  /** 同一脚本的多个实例和 inject 子作用域共用一个后台，最后一个作用域和在途调用都结束后再停。 */
  const codexPlusBackendLeases = new Map();

  /**
   * 拓展间服务。名字是一个扁平命名空间：ctx.provide(name, value) 提供，声明了 inject 的拓展
   * 在依赖齐全时才应用；提供者卸载或被替换时，依赖方先卸载、回到挂起，提供者回来后自动
   * 重新应用。内置服务（如 sessionQuery）由 Codex++ 提供，归属为 "builtin"。
   */
  const codexPlusServices = new Map();
  let codexPlusServiceSeq = 0;
  /** 等待依赖或依赖服务的拓展（生命周期句柄），服务变化时逐个复查。 */
  const codexPlusServiceFibers = new Set();
  const codexPlusServiceNamePattern = /^[A-Za-z][\w.-]{0,63}$/;

  function codexPlusNormalizeInject(inject) {
    if (!inject) return [];
    const names = Array.isArray(inject) ? inject : typeof inject === "object" ? Object.keys(inject) : [inject];
    return [...new Set(names.map(String).filter((name) => codexPlusServiceNamePattern.test(name)))];
  }

  /** 必需依赖：对象写法里 { name: { required: false } } 是可选依赖，缺了也应用，变了照样重载。 */
  function codexPlusRequiredInject(inject) {
    if (!inject || Array.isArray(inject) || typeof inject !== "object") return codexPlusNormalizeInject(inject);
    return codexPlusNormalizeInject(Object.keys(inject).filter((name) => inject[name]?.required !== false));
  }

  /**
   * 管理器保存拓展配置后先调这里：这个拓展的所有实例都接住新配置时返回 "applied"，否则 "reload"（由管理器整体热重载）。
   * 多实例时每份叠上自己实例的配置。
   */
  function codexPlusUpdateExtensionConfig(scriptKey, nextConfig) {
    const instances = [...codexPlusExtensionInstances].filter((ctx) => ctx.scriptKey === scriptKey && !ctx.disposed);
    if (!instances.length) return "reload";
    for (const ctx of instances) {
      if (!ctx.__tryConfigUpdate(nextConfig)) return "reload";
    }
    const script = window.__codexPlusUserScripts?.scripts?.[scriptKey];
    if (script?.manifest) script.manifest = { ...script.manifest, config: nextConfig };
    window.__codexPlusUserScripts.inventoryChanged?.(scriptKey, nextConfig);
    return "applied";
  }
  if (typeof window !== "undefined") {
    window.__codexPlusUserScripts ||= { scripts: {} };
    window.__codexPlusUserScripts.updateConfig = codexPlusUpdateExtensionConfig;
  }

  function codexPlusServiceChanged() {
    for (const fiber of [...codexPlusServiceFibers]) {
      try {
        fiber.check();
      } catch {}
    }
  }

  function codexPlusProvideService(name, value, owner) {
    if (!codexPlusServiceNamePattern.test(String(name))) throw new Error(`服务名不合法：${name}`);
    const existing = codexPlusServices.get(name);
    if (existing) throw new Error(`服务 ${name} 已由 ${existing.owner || "其它拓展"} 提供`);
    const entry = { value, owner, token: ++codexPlusServiceSeq };
    codexPlusServices.set(name, entry);
    codexPlusServiceChanged();
    return () => {
      if (codexPlusServices.get(name) !== entry) return;
      codexPlusServices.delete(name);
      codexPlusServiceChanged();
    };
  }

  /**
   * `/extensions/history` 只读查询的短窗口合并缓存（不进外部路由白名单，仅服务内置 sessionQuery）。
   * 列表与标题类变化较慢用 1500ms 窗口，事件增量类用 400ms 窗口（低于 observeSession 最小 500ms 节拍），
   * 失败立即移出缓存，返回结果拷贝隔离调用方修改。
   */
  const codexPlusHistoryCoalesceWindowMs = new Map([
    ["listSessions", 1500],
    ["filterSessions", 1500],
    ["searchSessions", 1500],
    ["readTitle", 1500],
    ["readEventsSince", 400],
    ["listEvents", 400],
    ["filterEvents", 400],
    ["readEvent", 400],
    ["readSession", 400],
    ["searchEvents", 400],
  ]);
  const codexPlusHistoryCallCache = new Map();
  const codexPlusHistoryCallCacheLimit = 64;

  function codexPlusHistoryCacheKey(method, params) {
    try {
      return `${method}\u0000${JSON.stringify(params ?? null)}`;
    } catch {
      return "";
    }
  }

  function codexPlusHistoryCacheDrop(cacheKey, entry) {
    if (codexPlusHistoryCallCache.get(cacheKey) === entry) codexPlusHistoryCallCache.delete(cacheKey);
  }

  function codexPlusHistoryCacheStore(cacheKey, entry) {
    for (const [key, cached] of codexPlusHistoryCallCache) {
      if (entry.at - cached.at >= cached.windowMs) codexPlusHistoryCallCache.delete(key);
    }
    codexPlusHistoryCallCache.delete(cacheKey);
    codexPlusHistoryCallCache.set(cacheKey, entry);
    while (codexPlusHistoryCallCache.size > codexPlusHistoryCallCacheLimit) {
      codexPlusHistoryCallCache.delete(codexPlusHistoryCallCache.keys().next().value);
    }
    const timer = setTimeout(() => codexPlusHistoryCacheDrop(cacheKey, entry), entry.windowMs);
    if (typeof timer?.unref === "function") timer.unref();
  }

  function codexPlusHistoryCopyResult(value) {
    if (!value || typeof value !== "object") return value;
    if (typeof codexPlusExtensionCopyResult === "function") return codexPlusExtensionCopyResult(value);
    try {
      return typeof structuredClone === "function" ? structuredClone(value) : JSON.parse(JSON.stringify(value));
    } catch {
      return value;
    }
  }

  /** 内置的只读会话查询服务：方法名与参数对齐会话查询接口，经桥接转到 Codex++。 */
  function codexPlusSessionQueryService(scriptKey = "builtin:sessionQuery") {
    const invoke = (method, params) => {
      const bridge = typeof codexPlusHostBridge === "function" ? codexPlusHostBridge : null;
      if (typeof bridge !== "function") return Promise.reject(new Error("Codex 页面尚未连接，请稍后重试"));
      const normalized = params ?? null;
      const send = () =>
        Promise.resolve(bridge("/extensions/history", { method, params: normalized })).then((result) => {
          if (result?.status === "failed" || result?.error) throw new Error(result.message || result.error || `${method} 调用失败`);
          return result?.result;
        });
      const windowMs = codexPlusHistoryCoalesceWindowMs.get(method);
      const cacheKey = windowMs ? codexPlusHistoryCacheKey(method, normalized) : "";
      if (!windowMs || !cacheKey) return send();
      const now = Date.now();
      let entry = codexPlusHistoryCallCache.get(cacheKey);
      if (!entry || now - entry.at >= windowMs) {
        const fresh = { at: now, windowMs, request: send() };
        entry = fresh;
        codexPlusHistoryCacheStore(cacheKey, fresh);
        fresh.request.catch(() => codexPlusHistoryCacheDrop(cacheKey, fresh));
      }
      return entry.request.then((value) => codexPlusHistoryCopyResult(value));
    };
    const withId = (method) => (id, options) => invoke(method, { id, options: options ?? {} });
    const readSession = (id) => invoke("readSession", { id });
    const listEvents = withId("listEvents");
    const readEventsSince = (query) => invoke("readEventsSince", query ?? {});
    return Object.freeze({
      listSessions: (options) => invoke("listSessions", options ?? {}),
      filterSessions: (filters) => invoke("filterSessions", filters ?? {}),
      readSession,
      readTitle: (id) => invoke("readTitle", { id }),
      listEvents,
      filterEvents: withId("filterEvents"),
      readEvent: (query) => invoke("readEvent", query ?? {}),
      readEventsSince,
      searchSessions: (query) => invoke("searchSessions", query ?? {}),
      searchEvents: (query) => invoke("searchEvents", query ?? {}),
      /** 把会话事件日志折叠成状态：apply(state, event) 返回新状态（返回 undefined 视为不变）。 */
      async project(id, { init, apply } = {}) {
        if (typeof apply !== "function") throw new Error("project 需要 apply(state, event)");
        const { events } = await readSession(id);
        let state = typeof init === "function" ? init() : init;
        for (const event of events) {
          const next = apply(state, event);
          if (next !== undefined) state = next;
        }
        return state;
      },
      /** 订阅全部会话的新事件：handler(event, { sessionId })，返回撤销函数。等同 ctx.on("session/event")。 */
      observeAll(handler) {
        if (typeof handler !== "function") throw new Error("observeAll 需要 handler(event, { sessionId })");
        const listener = { handler, scriptKey };
        if (!codexPlusExtensionListeners.has("session/event")) codexPlusExtensionListeners.set("session/event", new Set());
        codexPlusExtensionListeners.get("session/event").add(listener);
        codexPlusEnsureSessionWatcher();
        return () => {
          const listeners = codexPlusExtensionListeners.get("session/event");
          listeners?.delete(listener);
          if (listeners && !listeners.size) codexPlusExtensionListeners.delete("session/event");
          codexPlusStopUnusedSessionWatcher();
        };
      },
      /** 默认从末尾开始；显式 fromSeq 在首次读到该位置前不因日志较短而回退。 */
      observeSession(id, handler, options = {}) {
        if (typeof handler !== "function") throw new Error("observeSession 需要 handler(event)");
        let stopped = false;
        let cursor = Number.isFinite(options.fromSeq) ? { next: Number(options.fromSeq), explicit: true } : null;
        let since = Date.now();
        let timer = null;
        const interval = Math.max(500, Number(options.intervalMs) || 2000);
        const current = () => !stopped && codexPlusInjectionStillCurrent();
        const tick = async () => {
          if (!current()) return;
          let delay = interval;
          try {
            if (!cursor) {
              cursor = await codexPlusSessionCursorFromTail(listEvents, id, Infinity, current);
            } else {
              const page = await readEventsSince({ sessionId: id, seq: cursor.next, limit: 200, withCursor: true, anchor: cursor.anchor });
              if (!current()) return;
              // 旧宿主仅返回数组，空页时再查尾部；新宿主同一次读取就能核对序号和前一条事件。
              const events = Array.isArray(page) ? page : page.events;
              const checkTail = Array.isArray(page) ? !events.length && cursor.next > 0 : page.tail < cursor.next;
              if (!cursor.explicit && (page.reset || checkTail)) {
                const previous = cursor;
                cursor = await codexPlusSessionCursorFromTail(listEvents, id, since, current, page.reset ? null : previous);
                if (cursor !== previous && current()) {
                  if (cursor.next < cursor.end) delay = 0;
                  if (typeof options.onReset === "function") {
                    const reset = { sessionId: id, fromSeq: previous.next, nextSeq: cursor.next };
                    runCodexPlusExtensionCallback(scriptKey, "observeSession.onReset", () => options.onReset(reset));
                  }
                }
              } else {
                for (const event of events) {
                  if (!current()) return;
                  cursor.next = event.seq + 1;
                  const time = Date.parse(event.time);
                  if (Number.isFinite(time)) since = Math.max(since, time + 1);
                  runCodexPlusExtensionCallback(scriptKey, "observeSession", () => handler(event));
                }
                if (events.length || page.tail >= cursor.next) cursor.explicit = false;
                cursor.anchor = page.anchor;
              }
            }
          } catch {}
          if (current()) timer = setTimeout(tick, delay);
        };
        void tick();
        return () => {
          stopped = true;
          clearTimeout(timer);
        };
      },
    });
  }

  /**
   * 会话写入：经 Codex 自己的 AppServerManager 调 app-server。
   *
   * 新版 Codex 在页面里用 `scope.get(管理器原子).forHost(hostId).sendRequest(method, params)` 发请求；原子是入口
   * 模块的一个导出（名字随构建变），这里按「scope.get 出来的值带 forHost」把它找出来并缓存。scope 取自任意
   * 带 React fiber 的界面节点，每次调用现取（界面重建后旧 scope 会失效）。只开放下面几个方法，不开放删除等。
   */
  const codexPlusSessionMethods = {
    list: "thread/list",
    create: "thread/start",
    fork: "thread/fork",
    rename: "thread/name/set",
    append: "thread/inject_items",
    startTurn: "turn/start",
    steer: "turn/steer",
    interrupt: "turn/interrupt",
    compact: "thread/compact/start",
  };
  let codexPlusManagerAtom = null;
  // issue #3480：切换会话时 React 会重建界面 fiber，现取 scope 可能瞬间失败；
  // 记住上一次成功的 scope 作回退（app 本身没重建时它仍然有效）。

  function codexPlusFindAppScope() {
    const isAppScope = (value) => value && typeof value === "object" && typeof value.get === "function"
      && (value.scope?.__scopeBrand === "AppScope" || (!value.scope?.__scopeBrand && value.node));
    const scopeFromFiber = (fiber) => {
      // 首屏和侧栏重建时，Provider 及 useContext 依赖可能已就绪，消费它们的 useMemo 还没挂上。
      const provided = fiber.memoizedProps?.value;
      if (provided?.scope?.__scopeBrand === "AppScope" && isAppScope(provided)) return provided;
      let context = fiber.dependencies?.firstContext;
      for (let index = 0; context && index < 64; index += 1, context = context.next) {
        const value = context.memoizedValue;
        if (value?.scope?.__scopeBrand === "AppScope" && isAppScope(value)) return value;
      }
      let hook = fiber?.memoizedState;
      for (let index = 0; hook && index < 96; index += 1, hook = hook.next) {
        const state = hook.memoizedState;
        const scope = Array.isArray(state) ? state[0] : (state?.current ?? state);
        if (isAppScope(scope)) return scope;
      }
      return null;
    };
    const seen = new Set();
    const roots = [];
    const candidates = document.querySelectorAll("[data-app-action-sidebar-thread-id], [data-codex-composer-root], main, aside");
    for (const node of candidates) {
      const key = Object.getOwnPropertyNames(node).find((name) => name.startsWith("__reactFiber$"));
      let fiber = key ? node[key] : null;
      let top = null;
      for (let depth = 0; fiber && depth < 128; depth += 1, fiber = fiber.return) {
        top = fiber;
        if (seen.has(fiber)) continue;
        seen.add(fiber);
        const scope = scopeFromFiber(fiber);
        if (scope) return scope;
      }
      if (top) {
        while (top.return) top = top.return;
        roots.push(top);
      }
    }
    if (typeof window !== "undefined" && window.__codexRoot?._internalRoot?.current) {
      roots.push(window.__codexRoot._internalRoot.current);
    }
    for (const node of [document.getElementById?.("root"), document.body, document.documentElement]) {
      if (!node) continue;
      const key = Object.getOwnPropertyNames(node).find((name) => name.startsWith("__reactContainer$") || name.startsWith("__reactFiber$"));
      const fiber = key ? node[key] : null;
      if (fiber) roots.push(fiber.stateNode?.current || fiber);
    }
    const visited = new Set();
    const stack = roots.filter(Boolean);
    for (let count = 0; stack.length && count < 4096; count += 1) {
      const fiber = stack.pop();
      if (!fiber || typeof fiber !== "object" || visited.has(fiber)) continue;
      visited.add(fiber);
      if (!seen.has(fiber)) {
        const scope = scopeFromFiber(fiber);
        if (scope) return scope;
      }
      if (fiber.sibling) stack.push(fiber.sibling);
      if (fiber.child) stack.push(fiber.child);
    }
    return null;
  }

  // issue #3044：新版 Codex（rolldown + ESM 分块）把管理器原子从 app-initial-* 搬到
  // app-shared-*，导出名每次构建都变。旧逻辑只按块名和数字分块找，全部落空后报
  // 「版本不兼容」。改为按能力识别：遍历候选 ESM 块的全部导出，认「scope.get 出来的
  // 值带 forHost」的那一个。块名只做排序提示，不影响正确性。
  const codexPlusAppServerModuleHints = ["app-shared-", "app-initial-", "app-main-", "app-primary-", "index.client-", "index-", "main-", "chatg"];
  const codexPlusAppServerModuleScanLimit = 32;

  function codexPlusFallbackNativeHostClient(hostId) {
    if (typeof window === "undefined") return null;
    const registry = window.__codexPlusNativeHostClients;
    if (!(registry instanceof Map)) return null;
    const entry = registry.get(hostId);
    if (!entry || entry.getterBound) return null;
    const client = entry.ref?.deref?.();
    if (!client || client.disposed === true || typeof client.sendRequest !== "function") {
      registry.delete(hostId);
      return null;
    }
    if (typeof client.hostId === "string" && client.hostId !== hostId) return null;
    return client;
  }

  function codexPlusAppServerModuleRank(url) {
    const name = (url.split("/").pop() || "").toLowerCase();
    const hint = codexPlusAppServerModuleHints.findIndex((part) => name.includes(part));
    return hint < 0 ? codexPlusAppServerModuleHints.length : hint;
  }

  async function codexPlusFindManagerByCapability(scope, managerFrom) {
    const urls = codexAppAssetCandidateUrls()
      .filter((url) => !url.includes("__codexPlusNativeFastCompiled"))
      .sort((left, right) => codexPlusAppServerModuleRank(left) - codexPlusAppServerModuleRank(right));
    let scanned = 0;
    for (const url of urls) {
      if (scanned >= codexPlusAppServerModuleScanLimit) break;
      let module;
      try {
        module = await import(url);
      } catch {
        continue; // 块还没落地或已失效，跳过不标记
      }
      scanned += 1;
      for (const value of Object.values(module || {})) {
        if (!value || (typeof value !== "object" && typeof value !== "function")) continue;
        const manager = managerFrom(value);
        if (manager) return { manager, atom: value, url };
      }
    }
    return { manager: null, scanned };
  }

  async function codexPlusAppServerClient(hostId = "local") {
    let scope = codexPlusFindAppScope();
    if (!scope && codexPlusLastAppScope) {
      // 界面重建后旧 scope 可能已失效：先用缓存的 manager atom 快速校验（不做全量 ESM 扫描），
      // 校验失败立即清零缓存并走短退避重试现取新 scope，避免拿着坏缓存永久卡死（#3483 复审）。
      try {
        const manager = codexPlusManagerAtom ? codexPlusLastAppScope.get(codexPlusManagerAtom) : null;
        if (manager && typeof manager.forHost === "function") scope = codexPlusLastAppScope;
      } catch {
        // 旧 scope 已失效，走重试。
      }
      if (!scope) codexPlusLastAppScope = null;
    }
    if (!scope) {
      // 冷启动常超过原先的 2 秒。保持扫描次数有界，后段拉开间隔；已捕获客户端时直接复用。
      for (const delay of [250, 250, 500, 1000, 1000, 1500, 2000, 2000]) {
        if (!codexPlusInjectionStillCurrent()) break;
        const fallback = codexPlusFallbackNativeHostClient(hostId);
        if (fallback) return fallback;
        await new Promise((resolve) => setTimeout(resolve, delay));
        if (!codexPlusInjectionStillCurrent()) break;
        scope = codexPlusFindAppScope();
        if (scope) break;
      }
    }
    if (!scope) {
      const fallback = codexPlusFallbackNativeHostClient(hostId);
      if (fallback) return fallback;
      throw new Error("Codex 界面还没准备好，稍后再试");
    }
    const managerFrom = (atom) => {
      try {
        const manager = scope.get(atom);
        return manager && typeof manager.forHost === "function" ? manager : null;
      } catch {
        return null;
      }
    };
    let manager = codexPlusManagerAtom ? managerFrom(codexPlusManagerAtom) : null;
    if (!manager) {
      // rspack 版（26.1201+）和旧版 webpack 数字分块（2.6.2 及更早）：从运行时的已初始化模块缓存里，
      // 只在工厂源码带 manager 报错文案的模块中找原子（不对任意导出盲调 scope.get）。
      // 26.1201 的 manager 是跨进程 RPC stub，forHost 返回的客户端同样是 stub，下游按 stub 使用。
      const runtime = await codexRspackRuntime();
      const modules = runtime ? codexRspackModulesWithSource(runtime, (source) =>
        source.includes("AppServerManager RPC is unavailable for hostId:") && source.includes(".forHost(")) : [];
      for (const { exports } of modules) {
        let values = [];
        try {
          values = Object.values(exports);
        } catch {
          continue;
        }
        for (const value of values) {
          // 原子是对象；函数导出（如 V(scope, hostId)）交给 scope.get 可能被当成派生计算执行，跳过。
          if (!value || typeof value !== "object") continue;
          manager = managerFrom(value);
          if (manager) {
            codexPlusManagerAtom = value;
            break;
          }
        }
        if (manager) break;
      }
    }
    if (!manager) {
      // 旧版 ESM 分块：按能力识别，遍历候选块的导出，认 scope.get 出来带 forHost 的值。
      const found = await codexPlusFindManagerByCapability(scope, managerFrom);
      if (found.manager) {
        manager = found.manager;
        codexPlusManagerAtom = found.atom;
      } else {
        sendCodexPlusDiagnostic("app_server_client_atom_missing", {
          scannedModules: found.scanned,
          candidateUrls: codexAppAssetCandidateUrls().length,
        });
      }
    }
    if (!manager && !(await codexRspackRuntime())) {
      // 最后回退：只试 app-initial-（旧版 ESM 布局）。rspack 版拿到的是整袋导出，不能逐个 scope.get。
      const module = await loadOptionalCodexAppModule("app-initial-");
      for (const value of Object.values(module || {})) {
        if (!value || (typeof value !== "object" && typeof value !== "function")) continue;
        manager = managerFrom(value);
        if (manager) {
          codexPlusManagerAtom = value;
          break;
        }
      }
    }
    if (!manager) {
      // 原型补丁（70-model-catalog）已在首次请求时把存活的原生 AppServerClient 记入注册表：
      // 旧版 Codex 若分块命名/数量变化导致扫不到 manager 原子，直接复用已捕获的原生客户端（issue #3577）。
      const fallback = codexPlusFallbackNativeHostClient(hostId);
      if (fallback) return fallback;
      throw new Error("没有找到 Codex 的 app-server 连接（Codex 版本不兼容）");
    }
    // 只有真正拿到有效 manager 的 scope 才写入缓存，坏 scope 不会污染后续请求。
    codexPlusLastAppScope = scope;
    const client = manager.forHost(hostId);
    // 顺手把解析到的本机有效客户端补录到原生 host client 注册表，避免断点捕获失败时
    // 协作刷新等读注册表的脚本找不到本机运行时（#3520）。
    if (
      hostId === "local"
      && client
      && client.hostId === "local"
      && client.disposed !== true
      && typeof client.sendRequest === "function"
    ) {
      const registry = window.__codexPlusNativeHostClients instanceof Map
        ? window.__codexPlusNativeHostClients
        : (window.__codexPlusNativeHostClients = new Map());
      if (!registry.has("local")) {
        const ref = typeof WeakRef === "function" ? new WeakRef(client) : { deref: () => client };
        registry.set("local", { hostId: "local", getterBound: false, ref });
      }
    }
    return client;
  }

  function installCodexThreadContextObserver() {
    if (!codexPerModelContextEnabled()) return;
    const state = window.__codexPlusThreadContextObserver
      ||= { pending: null, subscription: null, handle: null, retryAt: 0 };
    if (state.pending || state.handle || Date.now() < state.retryAt) return state.pending;
    state.pending = (async () => {
      const client = await codexPlusAppServerClient("local");
      if (!codexPerModelContextEnabled() || typeof client?.subscribe !== "function") return;
      const subscription = client.subscribe({
        type: "notification",
        key: { hostId: "local" },
        methods: ["thread/tokenUsage/updated"],
        listener: ({ params }) => {
          const size = params?.tokenUsage?.modelContextWindow;
          if (typeof params?.threadId !== "string" || !Number.isSafeInteger(size) || size <= 0) return;
          const observed = window.__codexPlusObservedContextWindows ||= new Map();
          observed.set(params.threadId, size);
          if (observed.size > 256) observed.delete(observed.keys().next().value);
        },
      });
      state.subscription = subscription;
      const handle = await subscription;
      state.handle = handle;
      handle.onRpcBroken(() => {
        if (state.handle !== handle) return;
        state.handle = null;
        state.subscription = null;
        state.retryAt = Date.now() + 5000;
        handle[Symbol.dispose]();
        subscription[Symbol.dispose]();
        sendCodexPlusDiagnostic("thread_context_observer_disconnected", {});
      });
    })().catch((error) => {
      state.retryAt = Date.now() + 5000;
      state.subscription?.[Symbol.dispose]();
      state.subscription = null;
      state.handle = null;
      sendCodexPlusDiagnostic("thread_context_observer_failed", {
        errorMessage: String(error?.message || error),
      });
    }).finally(() => {
      state.pending = null;
    });
    return state.pending;
  }

  /** 把 append 的条目整理成 app-server 的 ResponseItem：字符串当作用户消息，{ role, text } 按角色转成消息。 */
  function codexPlusSessionItem(entry) {
    if (typeof entry === "string") return { type: "message", role: "user", content: [{ type: "input_text", text: entry }] };
    if (entry && typeof entry === "object" && typeof entry.type === "string") return entry;
    const role = entry?.role === "assistant" || entry?.role === "developer" ? entry.role : "user";
    return { type: "message", role, content: [{ type: role === "assistant" ? "output_text" : "input_text", text: String(entry?.text ?? "") }] };
  }

  /** 按方法名调用会话写入；params 形状见 codexPlusSessionsService。也给 Codex++ 进程经 CDP 调（后台、工具）。 */
  async function codexPlusSessionsCall(name, params = {}) {
    const method = codexPlusSessionMethods[name];
    if (!method) throw new Error(`会话服务没有方法 ${name}`);
    const client = await codexPlusAppServerClient(params.hostId || "local");
    switch (name) {
      case "list":
        return client.sendRequest(method, { limit: params.limit ?? 50, ...(params.cursor ? { cursor: params.cursor } : {}), ...(params.archived ? { archived: true } : {}) });
      case "fork":
        return (await client.sendRequest(method, { threadId: String(params.id), ...(params.options || {}) }))?.thread ?? null;
      case "append": {
        const items = (Array.isArray(params.items) ? params.items : [params.items]).map(codexPlusSessionItem);
        await client.sendRequest(method, { threadId: String(params.id), items });
        return { appended: items.length };
      }
      case "startTurn": {
        const input = typeof params.input === "string" ? [{ type: "text", text: params.input }] : params.input;
        if (!Array.isArray(input) || !input.length) throw new Error("startTurn 需要输入文字");
        return (await client.sendRequest(method, { threadId: String(params.id), input, ...(params.options || {}) }))?.turn ?? null;
      }
      case "interrupt": {
        // 没给 turnId 时取会话里正在跑的那一轮（dsh 的 agent.cancel 只知道会话）。
        let turnId = String(params.turnId || "");
        if (!turnId) {
          const read = await client.sendRequest("thread/read", { threadId: String(params.id), includeTurns: true });
          const turns = Array.isArray(read?.thread?.turns) ? read.thread.turns : [];
          const running = [...turns].reverse().find((turn) => /^in[_-]?progress$/i.test(String(turn?.status?.type ?? turn?.status ?? "")));
          turnId = String(running?.id ?? "");
          if (!turnId) return { interrupted: false, reason: "会话里没有正在进行的一轮" };
        }
        return client.sendRequest(method, { threadId: String(params.id), turnId });
      }
      case "create":
        // 新建会话；给了 input 时紧接着发起第一轮。
        {
          const thread = (await client.sendRequest(method, { ...(params.options || {}) }))?.thread ?? null;
          if (thread?.id && params.input) {
            const turn = await codexPlusSessionsCall("startTurn", { id: thread.id, input: params.input, hostId: params.hostId });
            return { thread, turn };
          }
          return { thread, turn: null };
        }
      case "rename":
        if (!String(params.name || "").trim()) throw new Error("rename 需要新名字");
        return client.sendRequest(method, { threadId: String(params.id), name: String(params.name).trim() });
      case "steer": {
        // 会话正忙时往当前这一轮插话。
        const input = typeof params.input === "string" ? [{ type: "text", text: params.input }] : params.input;
        if (!Array.isArray(input) || !input.length) throw new Error("steer 需要输入文字");
        return client.sendRequest(method, { threadId: String(params.id), input, ...(params.turnId ? { expectedTurnId: String(params.turnId) } : {}) });
      }
      case "compact":
        return client.sendRequest(method, { threadId: String(params.id) });
      default:
        throw new Error(`会话服务没有方法 ${name}`);
    }
  }

  /** 内置的会话写入服务（inject: ["sessions"]）：新建、分叉、改名、追加条目、发起 / 插话 / 中断一轮、压缩。读请用 sessionQuery。 */
  function codexPlusSessionsService() {
    return Object.freeze({
      list: (options = {}) => codexPlusSessionsCall("list", options),
      create: (input, options) => codexPlusSessionsCall("create", { input, options }),
      fork: (id, options) => codexPlusSessionsCall("fork", { id, options }),
      rename: (id, name) => codexPlusSessionsCall("rename", { id, name }),
      append: (id, items) => codexPlusSessionsCall("append", { id, items }),
      startTurn: (id, input, options) => codexPlusSessionsCall("startTurn", { id, input, options }),
      steer: (id, input, turnId) => codexPlusSessionsCall("steer", { id, input, turnId }),
      interrupt: (id, turnId) => codexPlusSessionsCall("interrupt", { id, turnId }),
      compact: (id) => codexPlusSessionsCall("compact", { id }),
    });
  }

  function installCodexPlusBuiltinServices() {
    window.__codexPlusSessionsCall = codexPlusSessionsCall;
    // 同进程的注入脚本（协作页 MCP 刷新）在断点捕获失败时回退解析本机运行时（issue #3520）：
    // 严格锁死仅解析 "local"（不接收外部 hostId 参数），只校验并返回有效本机客户端。
    window.__codexPlusResolveLocalHostClient = async () => {
      const client = await codexPlusAppServerClient("local");
      if (!client || client.disposed === true || typeof client.sendRequest !== "function") return null;
      if (typeof client.hostId === "string") return client.hostId === "local" ? client : null;
      // 新版跨进程代理的属性也是代理。只暴露已核实归属的请求入口，保留原方法的接收者。
      if (typeof client.getHostId !== "function" ||
          await client.getHostId() !== "local") return null;
      return { hostId: "local", sendRequest: (...args) => client.sendRequest(...args) };
    };
    // 后台、工具、钩子经 CDP 调：window.__codexPlusUiCall("ask", 参数)。
    window.__codexPlusUiCall = (name, params) => {
      if (name === "ask") return codexPlusAsk(params || {});
      if (name === "toast") return showToast(String(params?.message ?? ""), params?.options || {}), true;
      throw new Error(`界面服务没有方法 ${name}`);
    };
    if (!codexPlusServices.has("themes") && typeof codexPlusThemesService === "function") codexPlusProvideService("themes", codexPlusThemesService(), "builtin");
    if (!codexPlusServices.has("sessions")) codexPlusProvideService("sessions", codexPlusSessionsService(), "builtin");
    if (!codexPlusServices.has("sessionQuery")) codexPlusProvideService("sessionQuery", codexPlusSessionQueryService(), "builtin");
    if (!codexPlusServices.has("sessionContext")) {
      codexPlusProvideService("sessionContext", codexSessionContextService(), "builtin");
    }
    // 全局的多语言服务：写成 inject: ["locale"] 的拓展也能用（ctx.locale 是按实例自动撤销的同一套接口）。
    if (!codexPlusServices.has("locale")) {
      codexPlusProvideService("locale", Object.freeze({
        get current() {
          return codexPlusCurrentLocale();
        },
        register(ns, langOrDicts, dict) {
          if (typeof langOrDicts === "string") return codexPlusRegisterLocale(String(ns), langOrDicts, dict);
          const disposers = Object.entries(langOrDicts || {}).map(([lang, value]) => codexPlusRegisterLocale(String(ns), lang, value));
          return () => disposers.forEach((dispose) => dispose());
        },
        bind: (ns) => (key, params) => codexPlusTranslate(String(ns), key, params),
        resolve: codexPlusResolveText,
      }), "builtin");
    }
    installCodexPlusLocaleWatcher();
    window.__codexPlusSyncBackendServices = syncCodexPlusBackendServices;
    syncCodexPlusBackendServices();
  }

  /**
   * 交给某个拓展实例的内置服务：建立订阅的那几个方法（返回撤销函数的 observeAll / observeSession / register）
   * 包一层，把撤销函数登记进该实例的副作用表（track），实例卸载、热重载时自动撤销；拓展没把订阅包进
   * ctx.effect 也不会留下监听和会话轮询。返回的撤销函数照旧可以提前调，重复调无害。
   * 只认 Codex++ 自己提供的 sessionQuery / locale；其它拓展 ctx.provide 的服务原样交出去。
   */
  function codexPlusScopeServiceToInstance(name, entry, track, scriptKey) {
    let methods = null;
    if (entry.owner === "builtin" && name === "sessionQuery") methods = ["observeAll", "observeSession"];
    else if (entry.owner === "builtin" && name === "locale") methods = ["register"];
    if (!methods || !entry.value || typeof entry.value !== "object") return entry.value;
    // 服务对象是冻结的：按属性描述符抄一份（current 这类 getter 原样保留），只换掉订阅方法。
    // 订阅回调的错误归使用服务的脚本，查询仍共享内核缓存。
    const service = name === "sessionQuery" ? codexPlusSessionQueryService(scriptKey) : entry.value;
    const descriptors = Object.getOwnPropertyDescriptors(service);
    for (const method of methods) {
      const subscribe = service[method];
      if (typeof subscribe !== "function") continue;
      descriptors[method] = { ...descriptors[method], value: (...args) => track(subscribe.apply(service, args)) };
    }
    return Object.freeze(Object.defineProperties({}, descriptors));
  }

  /**
   * 拓展后台声明的服务（codexpp.json 的 backend.provides）：登记成页面服务，值是一个代理，
   * 调用任意方法都经桥接转给提供方后台（没起就先起）。清单随注入包下发，热重载时增删。
   * 页面里已有同名服务时以页面的为准。
   */
  const codexPlusBackendServiceEntries = new Map();

  function codexPlusBackendServiceProxy(name) {
    return new Proxy({}, {
      get: (_, method) => (typeof method !== "string" || method === "then") ? undefined : (...args) => {
        const bridge = typeof codexPlusHostBridge === "function" ? codexPlusHostBridge : null;
        if (typeof bridge !== "function") return Promise.reject(new Error("Codex 页面尚未连接，请稍后重试"));
        return Promise.resolve(bridge("/extensions/services/call", { name, method, args })).then((result) => {
          if (result?.status === "failed" || result?.error) throw new Error(result.message || result.error || `${name}.${method} 调用失败`);
          return result?.result;
        });
      },
    });
  }

  function syncCodexPlusBackendServices() {
    const list = Array.isArray(window.__codexPlusBackendServices) ? window.__codexPlusBackendServices : [];
    const wanted = new Map(
      list
        .filter((item) => item && codexPlusServiceNamePattern.test(String(item.name)))
        .map((item) => [String(item.name), String(item.key || "")]),
    );
    for (const [name, entry] of [...codexPlusBackendServiceEntries]) {
      if (wanted.get(name) === entry.key) continue;
      codexPlusBackendServiceEntries.delete(name);
      entry.dispose();
    }
    for (const [name, key] of wanted) {
      if (codexPlusBackendServiceEntries.has(name) || codexPlusServices.has(name)) continue;
      try {
        const dispose = codexPlusProvideService(name, codexPlusBackendServiceProxy(name), `backend:${key}`);
        codexPlusBackendServiceEntries.set(name, { key, dispose });
      } catch {}
    }
  }

  /**
   * 多语言：词条按命名空间登记（同一命名空间可多次登记，后登记的优先）。查找顺序：当前语言 →
   * 主语言（zh-CN → zh）→ en，先在指定命名空间，再在 common；都没有就返回 key 本身。
   * 占位符写成 {name}。拓展包 locale/<语言>.json 自动登记到「拓展 id」命名空间。
   */
  const codexPlusLocaleEntries = new Map();
  const codexPlusFallbackLocale = "en";

  function codexPlusCurrentLocale() {
    const pref = typeof codexPlusBackendSettings === "object" && codexPlusBackendSettings
      ? String(codexPlusBackendSettings.uiLanguage || "").trim().toLowerCase()
      : "";
    if (pref === "en") return "en-US";
    // 管理器显式选了繁中就固定 zh-TW，不再看宿主 lang / 系统语言（拓展词条按 zh-TW → zh → en 链回退）。
    if (pref === "zh-tw" || pref === "zh-hant") return "zh-TW";
    const raw = (typeof document !== "undefined" && document.documentElement?.lang) || globalThis.navigator?.language || codexPlusFallbackLocale;
    return String(raw).trim() || codexPlusFallbackLocale;
  }

  function codexPlusLocaleChain(locale = codexPlusCurrentLocale()) {
    const exact = String(locale);
    const primary = exact.split(/[-_]/)[0].toLowerCase();
    return [...new Set([exact, exact.toLowerCase(), primary, codexPlusFallbackLocale])];
  }

  function codexPlusRegisterLocale(ns, lang, dict) {
    if (!dict || typeof dict !== "object") throw new Error(`词条必须是对象：${ns}/${lang}`);
    const entry = { lang: String(lang), dict };
    if (!codexPlusLocaleEntries.has(ns)) codexPlusLocaleEntries.set(ns, []);
    codexPlusLocaleEntries.get(ns).unshift(entry);
    return () => {
      const list = codexPlusLocaleEntries.get(ns) || [];
      const index = list.indexOf(entry);
      if (index >= 0) list.splice(index, 1);
      if (!list.length) codexPlusLocaleEntries.delete(ns);
    };
  }

  function codexPlusLocaleLookup(dict, key) {
    if (typeof dict[key] === "string") return dict[key];
    let node = dict;
    for (const part of String(key).split(".")) {
      if (!node || typeof node !== "object") return undefined;
      node = node[part];
    }
    return typeof node === "string" ? node : undefined;
  }

  function codexPlusTranslate(ns, key, params) {
    const chain = codexPlusLocaleChain();
    let text;
    for (const space of [ns, "common"]) {
      const list = codexPlusLocaleEntries.get(space);
      if (!list) continue;
      for (const lang of chain) {
        for (const entry of list) {
          if (entry.lang.toLowerCase() !== lang.toLowerCase()) continue;
          text = codexPlusLocaleLookup(entry.dict, key);
          if (text !== undefined) break;
        }
        if (text !== undefined) break;
      }
      if (text !== undefined) break;
    }
    if (text === undefined) text = String(key);
    if (!params || typeof params !== "object") return text;
    return text.replace(/\{(\w+)\}/g, (match, name) => (params[name] === undefined ? match : String(params[name])));
  }

  /** 解析 { en, zh, ... } 形式的多语言文本；本身是字符串就原样返回。 */
  function codexPlusResolveText(value) {
    if (value === null || value === undefined) return "";
    if (typeof value !== "object") return String(value);
    for (const lang of codexPlusLocaleChain()) {
      const hit = Object.keys(value).find((key) => key.toLowerCase() === lang.toLowerCase());
      if (hit && typeof value[hit] === "string") return value[hit];
    }
    const first = Object.values(value).find((item) => typeof item === "string");
    return first ?? "";
  }

  /** 页面语言变化时广播 locale/change（参数 { locale }）。 */
  let codexPlusLocaleWatcherInstalled = false;
  function installCodexPlusLocaleWatcher() {
    if (codexPlusLocaleWatcherInstalled || typeof MutationObserver !== "function" || !document?.documentElement) return;
    codexPlusLocaleWatcherInstalled = true;
    try {
      window.__codexPlusLocaleWatcherCleanup?.();
    } catch {}
    let last = codexPlusCurrentLocale();
    const observer = new MutationObserver(() => {
      if (!codexPlusInjectionStillCurrent()) {
        observer.disconnect();
        return;
      }
      const next = codexPlusCurrentLocale();
      if (next === last) return;
      last = next;
      if (typeof refreshCodexPlusSettingsCatalogView === "function") {
        refreshCodexPlusSettingsCatalogView();
      }
      if (typeof codexPlusRefreshInjectedLocale === "function") {
        codexPlusRefreshInjectedLocale();
      } else if (typeof codexPlusTranslateInjectedSubtree === "function") {
        document.querySelectorAll(`.${codexPlusPageClass}, .codex-plus-modal-overlay`).forEach((node) => {
          codexPlusTranslateInjectedSubtree(node);
        });
      }
      codexPlusEmitExtensionEvent("locale/change", [{ locale: next }]);
    });
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ["lang"] });
    const cleanup = () => {
      observer.disconnect();
      codexPlusLocaleWatcherInstalled = false;
      if (window.__codexPlusLocaleWatcherCleanup === cleanup) {
        window.__codexPlusLocaleWatcherCleanup = null;
      }
    };
    window.__codexPlusLocaleWatcherCleanup = cleanup;
  }

  /** 拓展包的清单（Rust 侧写进脚本状态记录）；单文件脚本没有清单。 */
  function codexPlusExtensionManifest(scriptKey) {
    const manifest = window.__codexPlusUserScripts?.scripts?.[scriptKey]?.manifest;
    if (!manifest || typeof manifest !== "object") return null;
    // 给拓展一份副本，避免它改到状态记录里的原件。
    try {
      return JSON.parse(JSON.stringify(manifest));
    } catch {
      return null;
    }
  }

  function codexPlusIsThenable(value) {
    return !!value && typeof value.then === "function";
  }

  /**
   * 全部会话的事件流：有拓展监听 `session/event` / `agent/status` 时，按会话更新时间增量读 rollout，
   * 把新事件逐条发出去。新版 Codex 的通知不经过页面，rollout 是页面能拿到的唯一完整来源。
   *   - `session/event`：(event, { sessionId })，event 形状同 sessionQuery 的事件日志
   *   - `agent/status`：({ sessionId, status: "running" | "idle" | "aborted", turn, reason? })
   *   - 更细的通知（agent 只是 { id, session: { id } } 描述，没有 steer / inject）：
   *     `tools/result`：(exec { callId, name, arguments }, result { isError: false, content })，工具结果写进会话时；
   *     `agent/created`：({ agent, source: "startup" })，观察开始后新出现的会话；
   *     `agent/error`：({ agent, turn, error })，一轮被中止（turn/aborted）时
   * 没人监听时自动停；监听开始前已有的事件不重放，之后新建的会话从头发。
   */
  const codexPlusSessionWatchEvents = ["session/event", "agent/status", "tools/result", "agent/created", "agent/error"];
  let codexPlusSessionWatcher = null;
  let cancelCodexPlusSessionWatcher = null;

  function codexPlusStopUnusedSessionWatcher() {
    if (!codexPlusWantsSessionWatch()) cancelCodexPlusSessionWatcher?.();
  }

  function codexPlusWantsSessionWatch() {
    return codexPlusSessionWatchEvents.some((event) => codexPlusExtensionListeners.get(event)?.size);
  }

  function codexPlusSessionStatusOf(event) {
    if (event.type === "turn/start") return { status: "running", turn: event.data?.turn };
    if (event.type === "turn/complete") return { status: "idle", turn: event.data?.turn };
    if (event.type === "turn/aborted") return { status: "aborted", turn: event.data?.turn, reason: event.data?.reason ?? null };
    return null;
  }

  function codexPlusEnsureSessionWatcher() {
    if (codexPlusSessionWatcher || !codexPlusWantsSessionWatch()) return;
    // 重新注入会带来一整套新的闭包，而旧的 tick 循环还活着、只认自己闭包里的变量，
    // 于是每注入一次就多叠一套轮询。用注入代际让旧循环发现「已经被接管」后自己收摊。
    const stillCurrent = codexPlusInjectionStillCurrent;
    const query = codexPlusSessionQueryService();
    const cursors = new Map();
    // 跨会话的 callId 可以重复，按会话配对。
    const calls = new Map();
    // 旧会话被新消息推入最近 20 条时，仍需从同一个订阅边界预热。
    const initial = new Map();
    const subscribedAt = Date.now();
    const cursorFromTail = async (id, updatedAt, previous) => {
      const since = previous?.since ?? subscribedAt;
      const tail = await codexPlusSessionCursorFromTail(query.listEvents, id, since, () => !stopped && stillCurrent(), previous);
      if (tail === previous) return previous;
      const { next, end } = tail;
      return next === end ? { updatedAt, next, since, checkedAt: Date.now() } : { updatedAt: null, next, since };
    };
    // 会话列表的变化比会话内容慢一个量级：每轮都拉一次 listSessions 等于两秒一次全量，
    // 实测把 /extensions/history 顶到 137 次/分钟。活跃时每 6 秒刷新，空闲时再降频。
    let cachedSessions = null;
    let round = 0;
    const scheduler = window.__codexPlusReadScheduler;
    let job = null;
    let idleRounds = 0;
    let lastListAt = 0;
    let stopped = false;
    const stop = () => {
      if (stopped) return;
      stopped = true;
      if (job) job.stop();
      else clearTimeout(codexPlusSessionWatcher);
      codexPlusSessionWatcher = null;
      cancelCodexPlusSessionWatcher = null;
    };
    cancelCodexPlusSessionWatcher = stop;
    const tick = async () => {
      if (stopped || !stillCurrent() || !codexPlusWantsSessionWatch()) return stop();
      let changed = false;
      let failed = false;
      let warmed = false;
      let deferred = false;
      try {
        const refreshList = scheduler
          ? Date.now() - lastListAt >= (idleRounds >= 4 && !scheduler.active() ? 15000 : 6000)
          : round % 4 === 0;
        if (!cachedSessions || refreshList) {
          cachedSessions = await query.listSessions({ limit: 20 });
          lastListAt = Date.now();
          for (const session of cachedSessions || []) {
            if (cursors.has(session.id) || initial.has(session.id)) continue;
            if (!Number.isFinite(session.createdAt) || session.createdAt * 1000 < subscribedAt) initial.set(session.id, 0);
          }
        }
        round += 1;
        // 后台会话只有在两次更新时间均可用且相同时才跳过，旧库可能没有更新时间。
        const activeId = codexPlusCurrentSessionId();
        // 活跃会话优先。其余旧会话每拍只建立一个游标，避免首次加载连读二十份长日志。
        const sessions = cachedSessions || [];
        const ordered = scheduler && initial.size && activeId
          ? [...sessions].sort((a, b) => Number(b.id === activeId) - Number(a.id === activeId))
          : sessions;
        for (const session of ordered) {
          if (stopped || !stillCurrent()) return stop();
          let cursor = cursors.get(session.id);
          if (!cursor && initial.has(session.id)) {
            if (Date.now() < initial.get(session.id)) continue;
            if (scheduler && warmed) {
              deferred = true;
              continue;
            }
            warmed = true;
            try {
              cursor = await cursorFromTail(session.id, session.updatedAt);
            } catch {
              initial.set(session.id, Date.now() + 15000);
              continue;
            }
            if (stopped || !stillCurrent() || !codexPlusWantsSessionWatch()) return stop();
            initial.delete(session.id);
            cursors.set(session.id, cursor);
            if (cursor.checkedAt != null) continue;
          }
          if (!cursor) {
            codexPlusEmitExtensionEvent("agent/created", [{ agent: codexPlusAgentDescriptor(session.id), source: "startup" }]);
            cursor = { updatedAt: null, next: 0 };
            cursors.set(session.id, cursor);
          }
          const isActive = Boolean(activeId) && session.id === activeId;
          if (!isActive && cursor.updatedAt != null && cursor.updatedAt === session.updatedAt) continue;
          if (scheduler && initial.size && cursor.checkedAt != null
              && Date.now() - cursor.checkedAt < 1500) continue;
          let events;
          try {
            const read = () => query.readEventsSince({ sessionId: session.id, seq: cursor.next, limit: 200 });
            events = await read();
            // 仅当会话更新却读不到增量时检查轮转，避免截短后一直等待旧序号。
            if (!events?.length && cursor.next > 0 && cursor.updatedAt != null && cursor.updatedAt !== session.updatedAt) {
              const reset = await cursorFromTail(session.id, session.updatedAt, cursor);
              if (reset !== cursor) {
                codexPlusClearSessionCalls(calls, session.id);
                cursor = reset;
                cursors.set(session.id, cursor);
                if (cursor.checkedAt == null) events = await read();
              }
            }
          } catch {
            failed = true;
            continue;
          }
          if (stopped || !stillCurrent() || !codexPlusWantsSessionWatch()) return stop();
          // 读失败或还有下一页时不推进非活跃会话的时间戳，否则会漏掉剩余事件。
          cursor.checkedAt = Date.now();
          cursor.updatedAt = events?.length >= 200 ? null : session.updatedAt;
          for (const event of events || []) {
            if (stopped || !stillCurrent()) return stop();
            if (isActive || !activeId) changed = true;
            cursor.next = event.seq + 1;
            const time = Date.parse(event.time);
            if (Number.isFinite(time)) cursor.since = Math.max(cursor.since ?? subscribedAt, time + 1);
            codexPlusEmitExtensionEvent("session/event", [event, { sessionId: session.id }]);
            const status = codexPlusSessionStatusOf(event);
            if (status) codexPlusEmitExtensionEvent("agent/status", [{ sessionId: session.id, ...status }]);
            codexPlusEmitSessionNotices(session.id, event, calls);
          }
        }
      } catch { failed = true; }
      if (stopped || !stillCurrent() || !codexPlusWantsSessionWatch()) return stop();
      if (scheduler) {
        if (changed) scheduler.noteTurn();
        if (deferred && !failed) return 150;
        idleRounds = changed || scheduler.active() ? 0 : idleRounds + 1;
        return failed ? { retryMs: 15000 } : idleRounds >= 4 ? 10000 : 1500;
      }
      codexPlusSessionWatcher = setTimeout(tick, document.hidden ? 30000 : 1500);
    };
    if (scheduler) job = scheduler.watch(tick, { hiddenMs: 30000 });
    codexPlusSessionWatcher = job || setTimeout(tick, 0);
  }

  /** 从末尾按绝对序号向前寻找订阅边界。预热期间继续追加不会推动已读页的位置。 */
  async function codexPlusSessionCursorFromTail(listEvents, id, since, current, previous) {
    const tail = await listEvents(id, { fromEnd: true, limit: 1, withCursor: true });
    let page = Array.isArray(tail) ? tail : tail?.events;
    if (!Array.isArray(page)) throw new Error("invalid event tail");
    const end = page.length ? page[0].seq + 1 : 0;
    if (previous && end >= previous.next) return previous;
    let next = end;
    while (next > 0 && current()) {
      for (let i = page.length - 1; i >= 0; i--) {
        const event = page[i];
        if (event.seq !== next - 1) throw new Error("event sequence changed");
        if (!(Date.parse(event.time) >= since)) break;
        next--;
      }
      if (!next || next !== page[0].seq) break;
      const limit = Math.min(next, 32);
      page = await listEvents(id, { offset: next - limit, limit });
      if (!Array.isArray(page) || page.length !== limit) throw new Error("event page changed");
    }
    return { next, end, anchor: next === end ? tail.anchor : undefined };
  }

  function codexPlusClearSessionCalls(calls, sessionId) {
    for (const [key, call] of calls) {
      if (call.sessionId === sessionId) calls.delete(key);
    }
  }

  /** 页面通知里的 agent 描述：只有会话 id，不能往会话里插话。 */
  function codexPlusAgentDescriptor(sessionId) {
    return Object.freeze({ id: sessionId, session: Object.freeze({ id: sessionId }) });
  }

  /** 会话事件 → tools/result、agent/error 通知。calls 记着工具调用，工具结果到了再配对。 */
  function codexPlusEmitSessionNotices(sessionId, event, calls) {
    const callId = event.data?.callId;
    const key = typeof callId === "string" && callId.trim() ? JSON.stringify([sessionId, callId]) : null;
    if (event.type === "tool/call") {
      if (!key) return;
      calls.set(key, { sessionId, name: event.data?.name ?? "", arguments: event.data?.input ?? "" });
      if (calls.size > 500) calls.delete(calls.keys().next().value);
      return;
    }
    if (event.type === "tool/result") {
      const call = calls.get(key) || {};
      calls.delete(key);
      if (!codexPlusExtensionListeners.get("tools/result")?.size) return;
      let parsed = call.arguments;
      try { parsed = typeof call.arguments === "string" ? JSON.parse(call.arguments) : call.arguments; } catch {}
      const agent = codexPlusAgentDescriptor(sessionId);
      codexPlusEmitExtensionEvent("tools/result", [
        { callId: event.data?.callId ?? "", name: call.name ?? "", arguments: parsed, agent },
        { isError: false, value: event.data?.output ?? "", content: [{ type: "text", text: String(event.data?.output ?? "") }] },
      ]);
      return;
    }
    if (event.type === "turn/complete" || event.type === "turn/aborted") codexPlusClearSessionCalls(calls, sessionId);
    if (event.type === "turn/aborted") {
      codexPlusEmitExtensionEvent("agent/error", [{ agent: codexPlusAgentDescriptor(sessionId), turn: event.data?.turn, error: new Error(String(event.data?.reason ?? "aborted")) }]);
    }
  }

  /**
   * Codex++ 后台经 CDP 发给拓展的公开事件（只认 codexpp/ 前缀），例如会话索引修复结束的
   * `codexpp/session-index-repaired`。拓展用 ctx.on 订阅。
   */
  window.__codexPlusEmitHostEvent = (event, payload) => {
    if (typeof event !== "string" || !event.startsWith("codexpp/")) return false;
    codexPlusEmitExtensionEvent(event, [payload]);
    return true;
  };
  /** 通知所有监听者。逐个隔离：一个处理器抛错不影响其余。 */
  function codexPlusEmitExtensionEvent(event, args = []) {
    const listeners = codexPlusExtensionListeners.get(event);
    if (!listeners) return;
    for (const listener of [...listeners]) {
      if (!listeners.has(listener)) continue;
      runCodexPlusExtensionCallback(listener.scriptKey, `on:${event}`, () => listener.handler(...args));
    }
  }

  /**
   * 跑一条中间件链。
   *
   * 中间件可以是异步的：返回 Promise 时整条链的结果也是 Promise。中间件抛错（或
   * reject）时跳过它——若它已经调过 next，沿用下游的结果，避免下游被执行两次。
   *
   * 调过 next 却没有 return（`(v, next) => { next(v); }`，同步、异步都算）时沿用 next 的结果：
   * 否则这一层交出去的是 undefined，上游的改写和下游的结果一起丢。没调 next 的仍是短路，
   * 返回什么就是什么（包括 undefined）。
   */
  function codexPlusRunWaterfall(name, value) {
    const chain = [...(codexPlusExtensionInterceptors.get(name) || [])];
    const step = (index, current) => {
      if (index >= chain.length) return current;
      const item = chain[index];
      let called = false;
      let downstream;
      const next = (nextValue = current) => {
        called = true;
        downstream = step(index + 1, nextValue);
        return downstream;
      };
      const recover = () => (called ? downstream : step(index + 1, current));
      // 到这一层给出结果的那一刻再看 called：异步中间件可能 await 之后才调 next。
      const settle = (result) => (result === undefined && called ? downstream : result);
      const outcome = runCodexPlusExtensionCallback(item.scriptKey, `intercept:${name}`, () => item.handler(current, next));
      if (!outcome.ok) return recover();
      if (codexPlusIsThenable(outcome.value)) {
        return Promise.resolve(outcome.value).then(settle, recover);
      }
      return settle(outcome.value);
    };
    return step(0, value);
  }

  /**
   * Codex 会话事件：把 app-server 推给页面的通知转成拓展事件 `codex/<method>`。
   *
   * 复用 30-service-tier 找到的通知分发器（dispatcher.subscribe），只订阅一组固定的通知；
   * 没有拓展监听时 emit 只是一次 Map 查找。分发器换了（Codex 重建客户端）就重新订阅。
   */
  function installCodexExtensionEventBridge(dispatcher) {
    if (!dispatcher || typeof dispatcher.subscribe !== "function") return false;
    // 列表放在函数里：本函数可能在内核分片的常量初始化之前被调用（测试单独执行前面的分片），
    // 顶层 const 会落进暂时性死区。
    const events = [
      "thread/started",
      "turn/started",
      "turn/completed",
      "item/started",
      "item/completed",
      "item/agentMessage/delta",
      "error",
      // 用量与等待用户的通知（Agent 桌宠拓展的大肥鱼用它显示本轮用量、等待审批 / 提问）。
      "thread/tokenUsage/updated",
      "item/tool/requestUserInput",
      "item/commandExecution/requestApproval",
      "item/fileChange/requestApproval",
      "item/permissions/requestApproval",
      "mcpServer/elicitation/request",
      "serverRequest/resolved",
      "item/tool/userInputAnswered",
      "item/approval/responded",
    ];
    try {
      const current = window.__codexPlusExtensionEventBridge;
      if (current?.dispatcher === dispatcher) return true;
      try {
        current?.unsubscribe?.();
      } catch {}
      const unsubscribers = events.map((method) => {
        try {
          return dispatcher.subscribe(method, (params) => {
            // 转发失败（例如内核尚未初始化）不能影响 Codex 自己的通知处理。
            try {
              if (method === "turn/started" || method === "turn/completed" || method === "item/started") {
                window.__codexPlusReadScheduler?.noteTurn(method);
              }
              codexPlusEmitExtensionEvent(`codex/${method}`, [params, { method }]);
            } catch {}
          });
        } catch {
          return null;
        }
      });
      window.__codexPlusExtensionEventBridge = {
        dispatcher,
        unsubscribe: () => unsubscribers.forEach((unsubscribe) => {
          try {
            if (typeof unsubscribe === "function") unsubscribe();
          } catch {}
        }),
      };
      return true;
    } catch {
      return false;
    }
  }

  /**
   * 发往 Codex app-server 的请求中间件：`codex/request` 链，值为 `{ method, params }`。
   *
   * 两个接入点：新版 Codex 的请求走 app-server 客户端 sendRequest（异步，见
   * codexPlusApplyExtensionRequestMiddlewareAsync）；旧的消息分发路径走这里，是同步的，
   * 中间件返回 Promise 时视为出错并原样放行。没有中间件时原样返回同一个对象，
   * 调用方靠对象身份判断「是否改过」。method 不允许改。
   */
  function codexPlusApplyExtensionRequestMiddleware(method, params) {
    try {
      if (!codexPlusExtensionInterceptors.has("codex/request")) return params;
      const result = codexPlusRunWaterfall("codex/request", { method, params });
      if (codexPlusIsThenable(result)) {
        Promise.resolve(result).catch(() => {});
        codexPlusMarkExtensionFailure("", "codex/request 中间件必须同步返回，本次请求已原样发出");
        return params;
      }
      return result && typeof result === "object" && result.params !== undefined ? result.params : params;
    } catch {
      // 页面早期（内核尚未初始化）或中间件整体失败时，绝不能挡住 Codex 自己的请求。
      return params;
    }
  }

  /** 有拓展挂了 codex/request 中间件：需要 app-server 客户端补丁（以及它依赖的类捕获）。 */
  function codexPlusExtensionWantsRequestMiddleware() {
    try {
      return codexPlusExtensionInterceptors.has("codex/request");
    } catch {
      return false;
    }
  }

  /**
   * 异步版：app-server 客户端的 sendRequest 本身是异步的，这里允许中间件返回 Promise。
   * 出错或超时（5 秒）一律原样放行，绝不能让 Codex 自己的请求卡住。
   */
  async function codexPlusApplyExtensionRequestMiddlewareAsync(method, params) {
    if (!codexPlusExtensionWantsRequestMiddleware()) return params;
    try {
      const result = await Promise.race([
        Promise.resolve(codexPlusRunWaterfall("codex/request", { method, params })),
        new Promise((resolve) => setTimeout(() => resolve(null), 5000)),
      ]);
      return result && typeof result === "object" && result.params !== undefined ? result.params : params;
    } catch {
      return params;
    }
  }

  /**
   * 创建一个拓展实例并执行 apply(ctx)。
   *
   * definition 可以是 apply 函数本身，也可以是 { id, apply }。apply 同步抛错时
   * 先回滚它已经做过的注册，再把错误抛给调用方——脚本初始化期间调用的话，
   * wrap_script 会把该脚本标成 failed。异步 apply reject 时同样回滚并上报。
   *
   * 必须在脚本同步初始化期间调用才能接上热重载：此时内核向用户脚本运行时登记
   * 一个清理函数，重载前整体卸载。之后（await 之后）创建的实例只能靠 ctx.dispose()。
   */
  function codexPlusCreateExtension(definition, options = {}) {
    const apply = typeof definition === "function" ? definition : definition?.apply;
    if (typeof apply !== "function") throw new Error("拓展必须提供 apply(ctx) 函数");
    const scriptKey = codexPlusCurrentExtensionScriptKey(options);
    const packageManifest = codexPlusExtensionManifest(scriptKey);
    // 清单声明了 instances：同一个拓展按实例各应用一次（同 dsh 同一插件开多份），配置是包配置叠上实例配置。
    const instances = Array.isArray(packageManifest?.instances) ? packageManifest.instances : [];
    if (instances.length && !options.instance) {
      const handles = instances.map((instance) => codexPlusCreateExtension(definition, { ...options, scriptKey, instance }));
      return handles[0];
    }
    const instance = options.instance ?? null;
    const baseId = String(
      (typeof definition === "object" && definition?.id) || options.id || packageManifest?.id || scriptKey || "anonymous",
    );
    const extensionId = instance ? `${baseId}#${instance.id}` : baseId;
    const rawInject = (typeof definition === "object" && definition?.inject) || options.inject;
    const inject = codexPlusNormalizeInject(rawInject);
    const required = codexPlusRequiredInject(rawInject);
    const runtime = window.__codexPlusUserScripts;
    const reloadable = !!scriptKey && runtime?.currentKey === scriptKey && typeof runtime.registerCleanup === "function";
    if (!inject.length) {
      const ctx = codexPlusInstantiateExtension({ apply, scriptKey, instance, extensionId, inject, packageManifest });
      if (reloadable) runtime.registerCleanup(() => ctx.dispose());
      return ctx;
    }
    const fiber = codexPlusCreateExtensionFiber({ apply, scriptKey, instance, extensionId, inject, required });
    if (reloadable) runtime.registerCleanup(() => fiber.dispose());
    fiber.check();
    return fiber;
  }

  /**
   * 声明了 inject 的拓展：依赖齐全才创建实例；依赖消失或换了提供者就卸载实例、回到挂起，
   * 提供者回来再重新应用。返回的句柄可以随时 dispose。
   */
  function codexPlusCreateExtensionFiber({ apply, scriptKey, instance, extensionId, inject, required = inject }) {
    let tokens = "";
    let retiring;
    const retire = (ctx = fiber.ctx) => {
      fiber.ctx = null;
      const pending = ctx?.dispose();
      if (codexPlusIsThenable(pending)) {
        retiring = pending.then(() => {
          retiring = undefined;
          fiber.check();
        });
      }
    };
    // apply 里提供服务会触发全体复查，又回到这个句柄：正在检查时只记下「需要再查一次」。
    let checking = false;
    let recheck = false;
    // apply 抛错那一次的依赖 token 串。依赖没变就不重试：apply 里先 provide 再抛错时，provide 和回滚时的
    // 撤销各触发一次复查，照旧重试会同步地一直 apply 到栈溢出。提供方重载或消失后回来（token 变了）再试。
    let failedTokens = null;
    const fail = (error) => {
      if (fiber.state === "disposed") return;
      fiber.state = "failed";
      failedTokens = tokens;
      codexPlusMarkExtensionFailure(scriptKey, `${extensionId}: ${String(error?.stack || error?.message || error)}`);
      retire();
    };
    const fiber = {
      id: extensionId,
      scriptKey,
      inject: [...inject],
      state: "pending",
      ctx: null,
      check() {
        if (fiber.state === "disposed") return;
        if (checking) {
          recheck = true;
          return;
        }
        checking = true;
        try {
          fiber.update();
        } finally {
          checking = false;
        }
        if (recheck) {
          recheck = false;
          fiber.check();
        }
      },
      update() {
        if (retiring) return;
        const ready = required.every((name) => codexPlusServices.has(name));
        const current = inject.map((name) => codexPlusServices.get(name)?.token ?? "").join("|");
        if (fiber.ctx && (!ready || current !== tokens)) {
          fiber.state = "pending";
          retire();
          if (retiring) return;
        }
        if (!fiber.ctx && ready && fiber.state !== "disposed") {
          if (fiber.state === "failed" && current === failedTokens) return;
          tokens = current;
          failedTokens = null;
          fiber.state = "active";
          try {
            codexPlusInstantiateExtension({ apply, scriptKey, instance, extensionId, inject, fiber, fail });
          } catch (error) {
            fail(error);
          }
        }
      },
      dispose() {
        if (fiber.state === "disposed") return retiring;
        fiber.state = "disposed";
        codexPlusServiceFibers.delete(fiber);
        retire();
        return retiring;
      },
    };
    codexPlusServiceFibers.add(fiber);
    return fiber;
  }

  /** 创建并应用一个拓展实例。inject 里的服务挂到 ctx 上；fiber 是它所属的生命周期句柄（可无）。 */
  function codexPlusInstantiateExtension({
    apply, scriptKey, instance, extensionId, inject = [], fiber = null,
    packageManifest = codexPlusExtensionManifest(scriptKey), fail,
  }) {
    // 依赖恢复时重新取包配置，避免 fiber 带回 onConfigUpdate 之前的快照。
    const manifest = instance
      ? { ...packageManifest, instance: { id: String(instance.id), name: instance.name ?? String(instance.id) }, config: { ...(packageManifest?.config ?? {}), ...(instance.config ?? {}) } }
      : packageManifest;
    const disposers = [];
    const pendingDisposals = new Set();
    const script = window.__codexPlusUserScripts?.scripts?.[scriptKey];
    const reportError = (error) => {
      if (script !== window.__codexPlusUserScripts?.scripts?.[scriptKey]) return;
      codexPlusMarkExtensionFailure(scriptKey, `${extensionId}: ${String(error?.stack || error?.message || error)}`);
    };
    let disposed = false;
    let disposal;

    /** 登记一个撤销函数，返回「提前撤销」。实例已卸载时立刻执行。 */
    const track = (dispose) => {
      if (typeof dispose !== "function") return () => {};
      let active = true;
      const entry = () => {
        if (!active) return;
        active = false;
        // 迟到的清理仍要执行，但错误只归创建资源的原脚本。回调层负责上报，这里只等清理完成。
        const { value } = runCodexPlusExtensionCallback(scriptKey, `${extensionId}.dispose`, dispose, script);
        if (!codexPlusIsThenable(value)) return;
        const pending = Promise.resolve(value).catch(() => {}).finally(() => pendingDisposals.delete(pending));
        pendingDisposals.add(pending);
        return pending;
      };
      if (disposed) {
        entry();
        return () => {};
      }
      disposers.push(entry);
      return () => {
        const index = disposers.indexOf(entry);
        if (index >= 0) disposers.splice(index, 1);
        return entry();
      };
    };

    // 本实例拿到的服务（ctx.<服务名>、ctx.get）：内置的 sessionQuery / locale 按实例包一层，经它建立的订阅
    // 随本实例卸载撤销（见 codexPlusScopeServiceToInstance）。同一个提供者只包一次，反复读到的是同一个对象。
    const scopedServices = new Map();
    const serviceFor = (name) => {
      const entry = codexPlusServices.get(name);
      if (!entry) return undefined;
      const cached = scopedServices.get(name);
      if (cached?.token === entry.token) return cached.value;
      const value = codexPlusScopeServiceToInstance(name, entry, track, scriptKey);
      if (value !== entry.value) scopedServices.set(name, { token: entry.token, value });
      return value;
    };

    // 多实例时注册项的 id 带上实例 id，同一个拓展的几份不会互相顶掉。拓展没给 id、由注册函数按名字起默认 id 的
    // 几类（命令 cmd-<名字>、主题 theme-<id>、带 definition.id 的设置分区）靠 instanceId 在那边补同样的后缀；
    // 「每个拓展一个」的设置面板靠它认出多实例。单实例时不带 instanceId，id 与以前完全一样。
    const instanceId = manifest?.instance?.id;
    const isBuiltinOwner = typeof scriptKey === "string" && scriptKey.startsWith("builtin:");
    const registerOptions = (itemOptions) => ({
      ...(itemOptions || {}),
      ...(instanceId && itemOptions?.id ? { id: `${itemOptions.id}@${instanceId}` } : {}),
      ...(instanceId ? { instanceId } : {}),
      scriptKey,
      ...(isBuiltinOwner && typeof codexPlusBuiltinContextToken !== "undefined" ? { [codexPlusBuiltinContextToken]: true } : {}),
    });
    // 按拓展隔离的本地存储：键名自动带拓展 id 前缀，值按 JSON 存取。
    const storagePrefix = `codexpp:ext:${extensionId}:`;
    const storage = {
      get(key, fallback = null) {
        try {
          const raw = localStorage.getItem(storagePrefix + key);
          return raw === null ? fallback : JSON.parse(raw);
        } catch {
          return fallback;
        }
      },
      set(key, value) {
        localStorage.setItem(storagePrefix + key, JSON.stringify(value));
      },
      remove(key) {
        localStorage.removeItem(storagePrefix + key);
      },
      keys() {
        const out = [];
        for (let index = 0; index < localStorage.length; index += 1) {
          const key = localStorage.key(index);
          if (key?.startsWith(storagePrefix)) out.push(key.slice(storagePrefix.length));
        }
        return out;
      },
    };
    const info = { id: extensionId, scriptKey };
    const readyHandlers = new Set();
    const domListeners = new WeakMap();
    let applied = false;
    const locale = Object.freeze({
      /** 当前语言 id（取 Codex 页面的 lang，如 zh-CN）。 */
      get current() {
        return codexPlusCurrentLocale();
      },
      /** register(ns, { zh: {...}, en: {...} }) 或 register(ns, "zh", {...})；随实例卸载撤销。 */
      register(ns, langOrDicts, dict) {
        if (disposed) return () => {};
        const space = String(ns || extensionId);
        if (typeof langOrDicts === "string") return track(codexPlusRegisterLocale(space, langOrDicts, dict));
        const disposers = Object.entries(langOrDicts || {}).map(([lang, value]) => codexPlusRegisterLocale(space, lang, value));
        return track(() => disposers.forEach((dispose) => dispose()));
      },
      /** 绑定命名空间，返回 t(key, params)。 */
      bind(ns) {
        const space = String(ns || extensionId);
        return (key, params) => codexPlusTranslate(space, key, params);
      },
      /** 在本拓展的命名空间里翻译（包内 locale/*.json 已自动登记在这里）。 */
      t(key, params) {
        return codexPlusTranslate(extensionId, key, params);
      },
      /** 解析 { en, zh, ... } 形式的多语言文本。 */
      resolve: codexPlusResolveText,
    });

    // 生效配置（清单 config 默认值叠加用户在管理器 / 对话里设置的值）。改配置会热重载拓展，这里是只读快照。
    let config = Object.freeze({ ...(manifest?.config && typeof manifest.config === "object" ? manifest.config : {}) });
    const configHandlers = new Set();
    // 常驻后台：call 调方法（首次调用时 Codex++ 启动后台进程），on 订阅后台 emit 的事件（长轮询，
    // 随实例卸载停止；on 本身不启动后台）。走内部桥接路由，不经拓展路由白名单，key 固定为本脚本。
    // 同一脚本在这一代内核共用实例标识；旧代的 stop 不会命中新代拉起的后台。
    const backendHandlers = new Map();
    const leaseKey = scriptKey || extensionId;
    const lease = codexPlusBackendLeases.get(leaseKey) || {
      instance: `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`,
      owners: 0, pending: 0, used: false,
    };
    codexPlusBackendLeases.set(leaseKey, lease);
    lease.owners += 1;
    let backendPoll = null;
    let backendReleased = false;
    const stopBackendIfUnused = () => {
      if (lease.owners || lease.pending || codexPlusBackendLeases.get(leaseKey) !== lease) return;
      codexPlusBackendLeases.delete(leaseKey);
      if (lease.used) void backendBridge("/extensions/backend/stop", {}).catch(() => {});
    };
    const releaseBackend = () => {
      backendReleased = true;
      lease.owners -= 1;
      stopBackendIfUnused();
    };
    const backendBridge = async (path, payload) => {
      const bridge = typeof codexPlusHostBridge === "function" && typeof codexPlusHostToken !== "undefined"
        ? codexPlusHostBridge
        : typeof window.__codexSessionDeleteBridge === "function"
          ? (bridgePath, bridgePayload) => window.__codexSessionDeleteBridge(bridgePath, bridgePayload)
          : null;
      if (typeof bridge !== "function") throw new Error("Codex 页面尚未连接，请稍后重试");
      const result = await bridge(path, { key: scriptKey, instance: lease.instance, ...payload });
      if (result?.status === "failed" || result?.error) throw new Error(result.message || result.error || `${path} 调用失败`);
      return result;
    };
    const pollBackendEvents = async () => {
      if (backendPoll || disposed) return;
      const poll = Symbol("backendPoll");
      backendPoll = poll;
      const current = () => !disposed && backendPoll === poll;
      // 首次订阅从队尾开始：后台已在跑时，订阅前的旧事件不重放给这个页面实例。
      let since = "latest";
      try {
        while (current()) {
          let result;
          try {
            result = await backendBridge("/extensions/backend/events", { since, waitMs: since === "latest" ? 0 : 20000 });
          } catch {
            if (!current()) return;
            await new Promise((resolve) => setTimeout(resolve, 2000));
            continue;
          }
          if (!current()) return;
          for (const item of result.events || []) {
            for (const name of [item.event, "*"]) {
              for (const handler of [...(backendHandlers.get(name) || [])]) {
                if (!current()) return;
                if (!backendHandlers.get(name)?.has(handler)) continue;
                runCodexPlusExtensionCallback(scriptKey, `backend.on:${item.event}`, () => handler(item.payload, { event: item.event }));
              }
            }
          }
          since = Number(result.next) || (since === "latest" ? 0 : since);
          // 后台还没起：稍后再看，不空转。
          if (!result.running) await new Promise((resolve) => setTimeout(resolve, 3000));
        }
      } finally {
        if (backendPoll === poll) backendPoll = null;
      }
    };
    // 调模型：经 Codex++ 协议代理用当前供应商（不跑拓展网关中间件）。
    const llm = Object.freeze({
      complete(options) {
        const payload = typeof options === "string" ? { input: options } : options ?? {};
        return backendBridge("/extensions/llm/complete", payload).then((result) => result.result);
      },
      listModels: () => backendBridge("/extensions/llm/models", {}).then((result) => result.result),
    });
    const backend = {
      async call(method, params = null, callOptions = {}) {
        if (backendReleased) throw new Error("拓展实例已卸载");
        const timeoutMs = Number.isFinite(callOptions.timeout) ? Number(callOptions.timeout) : undefined;
        lease.used = true;
        lease.pending += 1;
        try {
          return (await backendBridge("/extensions/backend/call", { method: String(method), params, timeoutMs })).result;
        } finally {
          lease.pending -= 1;
          stopBackendIfUnused();
        }
      },
      on(event, handler) {
        if (typeof handler !== "function") throw new Error("后台事件处理器必须是函数");
        if (disposed) return () => {};
        const name = String(event);
        if (!backendHandlers.has(name)) backendHandlers.set(name, new Set());
        backendHandlers.get(name).add(handler);
        void pollBackendEvents();
        return track(() => {
          const set = backendHandlers.get(name);
          set?.delete(handler);
          if (set && !set.size) backendHandlers.delete(name);
          // 旧长轮询可能还在桥上等待。重订从新的 latest 开始。
          if (!backendHandlers.size) backendPoll = null;
        });
      },
    };
    const ctx = {
      id: extensionId,
      scriptKey,
      manifest,
      /** 清单 instances 里的哪一份（{ id, name }）；没声明实例时为 null。 */
      instance: manifest?.instance ?? null,
      get config() {
        return config;
      },
      /**
       * 配置原地更新：handler(新配置, 旧配置) 返回 true 表示接住了（ctx.config 换成新值，不重载）；
       * 这个拓展只要有一个实例没接，就照常整体热重载（同 Cordis 的 internal/update 否决重启）。
       */
      onConfigUpdate(handler) {
        if (typeof handler !== "function") throw new Error("onConfigUpdate 需要一个函数");
        configHandlers.add(handler);
        return track(() => configHandlers.delete(handler));
      },
      /** 内核用：问本实例能否原地接住新配置。 */
      __tryConfigUpdate(next) {
        if (!configHandlers.size) return false;
        const frozen = Object.freeze({ ...(next && typeof next === "object" ? next : {}), ...(instance?.config ?? {}) });
        for (const handler of [...configHandlers]) {
          const result = runCodexPlusExtensionCallback(scriptKey, `${extensionId}.onConfigUpdate`, () => handler(frozen, config));
          if (!result.ok || result.value !== true) return false;
        }
        config = frozen;
        return true;
      },
      backend,
      llm,
      get themes() {
        return codexPlusServices.get("themes")?.value;
      },
      get disposed() {
        return disposed;
      },
      storage,

      locale,

      /**
       * 包内资源的地址（data URL），可直接给 img.src / audio.src / CSS url()。资源放在包的 assets/ 下，
       * 例如 ctx.asset("assets/pet.png")；找不到时返回空串（单文件脚本没有资源）。
       */
      asset(path) {
        const key = String(path || "").replace(/^\.?\//, "");
        const assets = manifest?.assets && typeof manifest.assets === "object" ? manifest.assets : {};
        return assets[key] || assets[`assets/${key}`] || "";
      },

      /** 提供一个服务（扁平命名空间，重名抛错）；随实例卸载撤销，依赖它的拓展随之卸载。 */
      provide(name, value) {
        if (disposed) return () => {};
        return track(codexPlusProvideService(String(name), value, scriptKey || extensionId));
      },
      /** 取一个服务，不存在时返回 undefined（可选依赖用这个；必需依赖请在 inject 里声明）。 */
      get(name) {
        return serviceFor(String(name));
      },
      /** 子作用域：deps 里的服务齐全时以子 ctx 调用 apply，服务消失时卸载、回来时重新应用。 */
      inject(deps, apply) {
        if (typeof apply !== "function") throw new Error("inject 需要 apply(ctx) 函数");
        const child = codexPlusCreateExtensionFiber({
          apply, scriptKey, instance, extensionId, inject: codexPlusNormalizeInject(deps), required: codexPlusRequiredInject(deps),
        });
        track(() => child.dispose());
        child.check();
        return child;
      },

      /** 立即执行 fn；它返回的函数在卸载时调用。 */
      effect(fn) {
        if (typeof fn !== "function") throw new Error("effect 需要一个函数");
        const result = fn();
        if (!codexPlusIsThenable(result)) return track(result);
        // 异步 effect：等它给出撤销函数；实例先卸载了就在拿到时立刻撤销。
        let dispose = null;
        let pending = Promise.resolve(result).then((value) => {
          if (typeof value === "function") dispose = value;
          pending = null;
        }, (error) => {
          pending = null;
          ctx.fail(error);
        });
        return track(() => pending ? pending.then(() => dispose?.()) : dispose?.());
      },

      registerRowAction(definition, itemOptions) {
        return track(codexPlusRegisterExtensionItem("rowAction", codexPlusRegistry.rowActions, definition, registerOptions(itemOptions)));
      },
      registerNavEntry(definition, itemOptions) {
        return track(codexPlusRegisterExtensionItem("navEntry", codexPlusRegistry.navEntries, definition, registerOptions(itemOptions)));
      },
      registerMenuItem(definition, itemOptions) {
        return track(codexPlusRegisterExtensionItem("menuItem", codexPlusRegistry.menuItems, definition, registerOptions(itemOptions)));
      },
      registerPage(definition, itemOptions) {
        return track(codexPlusRegisterExtensionPage(definition, registerOptions(itemOptions)));
      },
      registerCommand(definition, itemOptions) {
        return track(codexPlusRegisterExtensionCommand(definition, registerOptions(itemOptions)));
      },
      registerComposerAction(definition, itemOptions) {
        return track(codexPlusRegisterExtensionItem("composerAction", codexPlusRegistry.composerActions, definition, registerOptions(itemOptions)));
      },
      registerMessageAction(definition, itemOptions) {
        return track(codexPlusRegisterExtensionItem("messageAction", codexPlusRegistry.messageActions, definition, registerOptions(itemOptions)));
      },
      registerMessageDecoration(definition, itemOptions) {
        return track(codexPlusRegisterExtensionItem("messageDecoration", codexPlusRegistry.messageDecorations, definition, registerOptions(itemOptions)));
      },
      registerSlot(definition, itemOptions) {
        const slot = codexPlusRegisterExtensionSlot(definition, registerOptions(itemOptions));
        const handle = track(slot);
        handle.refresh = slot.refresh;
        return handle;
      },
      registerFloatingTab(definition, itemOptions) {
        return track(codexPlusRegisterFloatingTab(definition, registerOptions(itemOptions)));
      },
      registerSettingsPanel(definition, itemOptions) {
        return track(codexPlusRegisterSettingsPanel(definition, registerOptions(itemOptions)));
      },
      registerToolView(definition, itemOptions) {
        const view = codexPlusRegisterToolView(definition, registerOptions(itemOptions));
        const handle = track(view);
        handle.refresh = view.refresh;
        return handle;
      },
      registerSettingsSection(definition, itemOptions) {
        return track(codexPlusRegisterSettingsSection(definition, registerOptions(itemOptions)));
      },
      registerInputTrigger(definition, itemOptions) {
        return track(codexPlusRegisterInputTrigger(definition, registerOptions(itemOptions)));
      },
      registerShortcut(definition, itemOptions) {
        return track(codexPlusRegisterShortcut(definition, registerOptions(itemOptions)));
      },
      registerTheme(definition, itemOptions) {
        return track(codexPlusRegisterTheme(definition, registerOptions(itemOptions)));
      },
      /** 当前打开的 Codex 会话 id；首页、新对话还没有 id 时为空串。 */
      currentSessionId() {
        return codexPlusCurrentSessionId();
      },
      /** 弹对话框问用户，返回 { value, text }；取消为 null。 */
      ask(question) {
        return codexPlusAsk(question);
      },
      registerSidePanel(definition, itemOptions) {
        const panel = codexPlusRegisterExtensionSidePanel(definition, registerOptions(itemOptions));
        const handle = track(panel);
        handle.open = panel.open;
        handle.close = panel.close;
        handle.toggle = panel.toggle;
        return handle;
      },

      on(event, handler) {
        if (typeof event !== "string" || !event) throw new Error("事件名不能为空");
        if (typeof handler !== "function") throw new Error("事件处理器必须是函数");
        // ready / dispose 只属于本实例（同 Cordis）：ready 在 apply（含异步部分）完成后触发，dispose 随卸载。
        if (event === "ready") {
          if (disposed) return () => {};
          const notify = () => {
            if (!disposed && readyHandlers.delete(notify)) runCodexPlusExtensionCallback(scriptKey, `${extensionId}.ready`, handler);
          };
          readyHandlers.add(notify);
          if (applied) queueMicrotask(notify);
          return () => readyHandlers.delete(notify);
        }
        if (event === "dispose") return track(handler);
        if (disposed) return () => {};
        const listener = { handler, scriptKey };
        if (!codexPlusExtensionListeners.has(event)) codexPlusExtensionListeners.set(event, new Set());
        codexPlusExtensionListeners.get(event).add(listener);
        if (codexPlusSessionWatchEvents.includes(event)) codexPlusEnsureSessionWatcher();
        return track(() => {
          const listeners = codexPlusExtensionListeners.get(event);
          listeners?.delete(listener);
          if (listeners && !listeners.size) codexPlusExtensionListeners.delete(event);
          if (codexPlusSessionWatchEvents.includes(event)) codexPlusStopUnusedSessionWatcher();
        });
      },
      emit(event, ...args) {
        codexPlusEmitExtensionEvent(event, args);
      },

      intercept(name, handler, interceptOptions = {}) {
        if (typeof name !== "string" || !name) throw new Error("中间件链名不能为空");
        if (typeof handler !== "function") throw new Error("中间件必须是函数");
        const item = {
          handler,
          scriptKey,
          order: Number.isFinite(interceptOptions.order) ? Number(interceptOptions.order) : 0,
          seq: ++codexPlusExtensionInterceptorSeq,
        };
        const chain = [...(codexPlusExtensionInterceptors.get(name) || []), item];
        chain.sort((left, right) => left.order - right.order || left.seq - right.seq);
        codexPlusExtensionInterceptors.set(name, chain);
        if (name === "codex/exchange") codexPlusWarnRetiredExchange(scriptKey);
        return track(() => {
          const rest = (codexPlusExtensionInterceptors.get(name) || []).filter((entry) => entry !== item);
          if (rest.length) codexPlusExtensionInterceptors.set(name, rest);
          else codexPlusExtensionInterceptors.delete(name);
        });
      },
      waterfall(name, value) {
        return codexPlusRunWaterfall(name, value);
      },

      listen(target, type, handler, listenOptions) {
        if (!target || typeof target.addEventListener !== "function") throw new Error("listen 的目标必须支持 addEventListener");
        if (disposed || handler == null) return () => {};
        // 复用同一个包装函数，让 EventTarget 仍按 handler 和 capture 去重。
        let listener = domListeners.get(handler);
        if (!listener) {
          listener = function (event) {
            if (disposed) return;
            runCodexPlusExtensionCallback(scriptKey, `${extensionId}.listen:${event?.type || type}`, () =>
              typeof handler === "function" ? handler.call(this, event) : handler.handleEvent(event));
          };
          domListeners.set(handler, listener);
        }
        target.addEventListener(type, listener, listenOptions);
        return track(() => target.removeEventListener(type, listener, listenOptions));
      },
      setTimeout(handler, delay, ...args) {
        if (disposed) return () => {};
        let timer = null;
        const revoke = track(() => window.clearTimeout(timer));
        timer = window.setTimeout(() => {
          revoke();
          if (!disposed) runCodexPlusExtensionCallback(scriptKey, `${extensionId}.setTimeout`, () => handler(...args));
        }, delay);
        return revoke;
      },
      setInterval(handler, delay, ...args) {
        if (disposed) return () => {};
        const timer = window.setInterval(() => {
          if (!disposed) runCodexPlusExtensionCallback(scriptKey, `${extensionId}.setInterval`, () => handler(...args));
        }, delay);
        return track(() => window.clearInterval(timer));
      },
      /**
       * 跟着 Codex++ 的页面扫描跑：Codex 的界面变了（会话切换、侧栏重建、输入框重建……）时调用 handler，
       * 按帧合并、页面隐藏时不跑。phase：deferred（默认，完整扫描）或 light（每次变化都跑的轻量扫描，handler 要便宜）。
       * handler 插进页面的节点必须带 data-codex-plus-ext 属性，否则会触发自喂扫描循环。返回的撤销函数带 run()：立即跑一次。
       */
      onScan(handler, scanOptions = {}) {
        if (typeof handler !== "function") throw new Error("onScan 需要一个函数");
        const step = () => runCodexPlusExtensionCallback(scriptKey, `${extensionId}.onScan`, handler);
        const revoke = track(registerCodexPlusScanStep(scriptKey, step, scanOptions?.phase));
        revoke.run = () => {
          if (!disposed) step();
        };
        return revoke;
      },

      /**
       * 调后端路由。拓展包只能调清单 permissions.routes 声明过的路由；单文件脚本
       * 没有清单，沿用全局白名单，Rust 宿主会再次核对公开路由和清单状态。
       */
      call(route, payload, callOptions) {
        if (manifest) {
          const routes = Array.isArray(manifest.permissions?.routes) ? manifest.permissions.routes : [];
          if (!routes.includes(route)) {
            return Promise.reject(new Error(`拓展 ${extensionId} 未在 codexpp.json 声明路由权限：${route}`));
          }
        }
        const options = {
          ...(callOptions && typeof callOptions === "object" ? callOptions : {}),
          __codexPlusExtensionContext: {
            scriptKey,
            extensionId: packageManifest?.id || extensionId,
            manifest,
            hasManifest: Boolean(packageManifest),
          },
        };
        return codexPlusExtensionCall(route, payload, options);
      },
      toast(message, toastOptions) {
        return runCodexPlusExtensionCallback(scriptKey, `${extensionId}.toast`, () => showToast(String(message ?? ""), toastOptions || {}));
      },
      fail(error) {
        if (!disposed) reportError(error);
      },

      /** 卸载：按注册逆序撤销，单项撤销抛错只记录、不中断其余撤销。 */
      dispose() {
        if (disposed) return disposal;
        disposed = true;
        readyHandlers.clear();
        for (const entry of disposers.splice(0).reverse()) entry();
        codexPlusExtensionInstances.delete(ctx);
        codexPlusEmitExtensionEvent("extension/dispose", [info]);
        if (typeof scheduleCodexPlusExtensionsChanged === "function") scheduleCodexPlusExtensionsChanged();
        // prepareReload 靠返回的 Promise 判断是否需要整页刷新。同步清理仍允许直接重载脚本。
        if (pendingDisposals.size) {
          disposal = Promise.all([...pendingDisposals]).then(() => {
            releaseBackend();
            disposal = undefined;
          });
        } else releaseBackend();
        return disposal;
      },
    };

    // 拓展包自带的 locale/<语言>.json 登记到本拓展的命名空间。
    if (manifest?.locales && typeof manifest.locales === "object") {
      for (const [lang, dict] of Object.entries(manifest.locales)) {
        if (dict && typeof dict === "object") track(codexPlusRegisterLocale(extensionId, lang, dict));
      }
    }
    // 声明过的服务挂到 ctx 上（读的是当前提供者的值；换了提供者时整个实例会被重建）。
    for (const name of inject) {
      if (Object.prototype.hasOwnProperty.call(ctx, name)) continue;
      Object.defineProperty(ctx, name, { enumerable: true, get: () => serviceFor(name) });
    }
    if (fiber) {
      // apply 可能同步触发卸载；先绑定上下文，失败和卸载都走同一条清理链。
      fiber.ctx = ctx;
      Object.defineProperty(ctx, "fiber", { value: fiber });
    }
    codexPlusExtensionInstances.add(ctx);

    let result;
    try {
      result = apply(ctx);
    } catch (error) {
      if (!fiber) ctx.dispose();
      throw error;
    }
    // apply 完成（异步 apply 等它 resolve）后才算应用好：发 extension/apply，再调本实例的 ready 监听器。
    const settle = () => {
      if (disposed) return;
      applied = true;
      const pendingReady = [...readyHandlers];
      codexPlusEmitExtensionEvent("extension/apply", [info]);
      if (typeof scheduleCodexPlusExtensionsChanged === "function") scheduleCodexPlusExtensionsChanged();
      for (const notify of pendingReady) notify();
    };
    if (codexPlusIsThenable(result)) {
      Promise.resolve(result).then(settle, (error) => {
        if (disposed || (fiber && fiber.ctx !== ctx)) return;
        if (fiber) return fail(error);
        ctx.fail(error);
        ctx.dispose();
      });
    } else {
      settle();
    }
    return ctx;
  }

  /**
   * 同一个文档里重复注入之后，把用户脚本搬到这一代内核上。99-startup 在 window.codexPlus 挂好后调一次。
   *
   * Codex++ 重启 / 升级而 Codex 没重启、或看门狗补注入时，注入脚本在同一个页面里再执行一遍：注册表、监听表、
   * 中间件表都是新闭包，用户脚本（含随包发布的官方拓展）却不会重跑——页面已经初始化过，/user-scripts/load
   * 对它什么都不执行。它们的实例还挂在上一代内核上：codex/request、agent/pre-step 这类拦截静默失效，
   * 定时器、监听、扫描步骤却还在跑。这里请求一次显式重载：后端让页面先跑各脚本登记的清理函数
   * （codexPlus.extension 创建的实例自动登记了，会从旧内核上卸掉），再把脚本在这一代内核上重跑一遍。
   *
   * 只在不会整页刷新时才请求：prepareReload（assets/inject/user-scripts-runtime.js）遇到没登记清理函数的脚本
   * 会退回 window.location.reload()，那会打断用户正在进行的对话。所以按它的同一个条件先查一遍——每个脚本
   * 都登记了清理函数、且没有等着执行的整页刷新——不满足就保持现状，只记一条诊断。
   * （清理函数执行时才抛错、或普通函数返回了 Promise，prepareReload 仍会整页刷新，这两种事先看不出来。）
   * 请求放在微任务里发，不占注入脚本的同步执行；失败只记诊断、不抛错。
   * 不会循环：重载执行的是用户脚本包，不会重跑注入脚本，注入代际不再涨，本函数每次注入只跑这一回。
   *
   * 返回是否发起了重载请求。
   */
  /**
   * 重载请求晚这么久再发。重新注入时新旧两条桥接连接会并存一小会儿，立刻发的话两条连接都会收到并各处理一遍，
   * 用户脚本就被连着重载两次（在真实的 Codex 上测到过）。等旧连接让位之后再发，只重载一次。
   */
  const codexPlusRehomeDelayMs = 1000;

  function codexPlusRehomeUserScriptsAfterReinjection(delayMs = codexPlusRehomeDelayMs) {
    const note = (message) => codexPlusMarkExtensionFailure("", message);
    try {
      // 首次注入：用户脚本还没加载，稍后由 /user-scripts/load 直接跑在这一代内核上。
      if (codexPlusInjectionGeneration <= 1) return false;
      const runtime = window.__codexPlusUserScripts;
      const scripts = Object.values(runtime?.scripts || {});
      // 没有用户脚本（总开关关着、这次启动跳过了拓展、还没加载）就没有要搬的东西；整页刷新已经排上的也不用管。
      if (!scripts.length || runtime.refreshPending) return false;
      // 异步的清理函数 prepareReload 也等不了，同样退回整页刷新：async 函数一眼认得出，一并算进去。
      const isAsync = (cleanup) => Object.prototype.toString.call(cleanup) === "[object AsyncFunction]";
      const unsafe = scripts.filter((script) => !script?.cleanups?.length || script.cleanups.some(isAsync));
      if (unsafe.length) {
        note(`重复注入后没有重载用户脚本：${unsafe.map((script) => script?.key || script?.name || "?").join("、")} 没有登记清理函数（或登记的是异步清理函数），重载会刷新整个页面；用户脚本留在上一代内核上，重启 Codex 后恢复`);
        return false;
      }
      new Promise((resolve) => setTimeout(resolve, delayMs)).then(() => {
        // 等的这段时间里又注入了一次：交给更新的那一代去搬。
        if (window.__codexPlusRuntimeGeneration !== codexPlusInjectionGeneration) return null;
        const bridge = typeof codexPlusHostBridge === "function" ? codexPlusHostBridge : null;
        if (typeof bridge !== "function") throw new Error("Codex 页面尚未连接");
        return bridge("/user-scripts/reload", {});
      }).then((result) => {
        if (result?.status === "failed" || result?.status === "unknown" || result?.error) {
          note(`重复注入后重载用户脚本失败：${result.message || result.error || result.status}`);
        }
      }, (error) => note(`重复注入后重载用户脚本失败：${String(error?.message || error)}`));
      return true;
    } catch (error) {
      note(`重复注入后重载用户脚本失败：${String(error?.message || error)}`);
      return false;
    }
  }
