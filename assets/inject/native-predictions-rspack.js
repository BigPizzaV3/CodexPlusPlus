(() => {
  // 26.1218 的编辑器和原子定位适配自 @Meteora1015 的 #3987。只读取已执行模块。
  const root = typeof window === "object" ? window : {};

  function bindings(runtime) {
    if (!runtime?.c || !runtime.m) return null;
    const found = {};
    for (const key of Object.keys(runtime.c)) {
      const factory = runtime.m[key];
      if (typeof factory !== "function") continue;
      const original = factory.__codexPlusNativeFastOriginal ?? factory;
      if (typeof original !== "function" || !runtime.c[key]?.exports) continue;
      const source = Function.prototype.toString.call(original);
      let kind;
      if (source.includes("composer.prediction.pressTabToAccept") && source.includes("cumberbatch-composition")) kind = "editor";
      else if (source.includes("cumberbatch-has-accepted-prediction") && source.includes("latestTurnId")) kind = "atoms";
      else if (source.includes("requestUserMessagePrediction") && source.includes("cacheTarget:")) kind = "query";
      else if (source.includes("AppServerRequestClient is missing a message dispatcher") &&
          source.includes("addRequestLifecycleListener")) kind = "requests";
      if (!kind) continue;
      if (found[kind]) return null;
      found[kind] = { source, key, exports: runtime.c[key].exports };
    }
    const { editor, atoms, query, requests } = found;
    if (!editor || !atoms || !query) return null;
    // manager 的跨进程代理不公开请求 ID，也不能传 AbortSignal。原生请求客户端
    // 与编辑器共用 AppScope，按主机读取，派发时会报告真正的 JSON-RPC ID。
    const requestAtoms = Object.values(requests?.exports ?? {}).filter(value => value && typeof value === "object");
    const values = Object.values(editor.exports);
    const one = pattern => {
      const fns = values.filter(v => typeof v === "function" && pattern.test(Function.prototype.toString.call(v)));
      return fns.length === 1 ? fns[0] : null;
    };
    const create = one(/inlineMentionIconRegistry[\s\S]*cumberbatch-content/);
    const mount = one(/\.reconfigure\(\{plugins:[\s\S]*\.isCurrent\(\)/);
    const show = one(/\.prediction===[\s\S]*\.parsePromptText\(/);
    const pluginKey = values.find(v => v?.key?.startsWith?.("cumberbatch$") && typeof v.get === "function");
    // 从已执行工厂的导入关系定位偏好、官方可用性和原生可预测回合，不依赖文件名或模块编号。
    const ref = (source, name) => {
      const match = new RegExp("(?:var |,)" + name.replaceAll("$", "\\$") + '=[\\w$]+\\("([\\w$]+)"\\)').exec(source);
      return match?.[1];
    };
    const pref = /[\w$]+\(([\w$]+)\.([\w$]+),"4290031608"\)&&([\w$]+)\.([\w$]+)\([\w$]+,([\w$]+)\.([\w$]+)\(\)\.enabled\)/.exec(atoms.source);
    const target = /,([\w$]+)=[\w$]+\.[\w$]+\(([\w$]+)\.([\w$]+)\),[\s\S]{0,1900}?cacheTarget:[\w$]+,target:\1,accountId:/.exec(query.source);
    if (!pref || !target || ref(query.source, target[2]) !== atoms.key) return null;
    const get = i => runtime.c[ref(atoms.source, pref[i])]?.exports?.[pref[i + 1]];
    const flag = get(1), read = get(3), setting = get(5), latest = atoms.exports[target[3]];
    if (!flag || !latest || typeof read !== "function" || typeof setting !== "function" ||
        !create || !mount || !show || !pluginKey) return null;
    // 新版 RPC 不一定经过旧的 dispatcher。只观察原生编辑器看到的末轮状态，
    // 不读聊天正文；首次打开已完成的旧对话不会自动采样。
    const turn = /([\w$]+)=[\w$]+\(([\w$]+)\.([\w$]+),[\w$]+\)\?\.at\(-1\)\?\?null,([\w$]+)=[\w$]+\(\2\.([\w$]+),\1\);if\(null==\4\|\|"inProgress"===\4\.status/.exec(atoms.source);
    const turns = turn && runtime.c[ref(atoms.source, turn[2])]?.exports;
    const keys = turns?.[turn?.[3]], byKey = turns?.[turn?.[5]];
    if (!keys || !byKey) return null;
    const lastTurn = (get, id) => {
      const key = get(keys, { hostId: "local", threadId: id })?.at(-1);
      const last = key == null ? null : get(byKey, key);
      return last && { id: last.turnId, status: last.status, started: last.turnStartedAtMs, automationKind: last.automationKind };
    };
    return {
      create, mount, show, pluginKey,
      requestClient(scope, fallback) {
        const client = requestAtoms.length === 1 ? scope.get(requestAtoms[0], "local") : fallback;
        return typeof client?.addRequestLifecycleListener === "function" ? client : null;
      },
      lastTurn: (scope, id) => lastTurn(scope.get.bind(scope), id),
      watch: (scope, id, emit) => scope.watch?.(({ get }) => emit(lastTurn(get, id))),
      enabled(scope) {
        return scope.get(flag, "4290031608") === false && read(scope.get.bind(scope), setting().enabled) === true;
      },
      target: scope => scope.get(latest),
    };
  }

  function context(editor, id) {
    let node = editor;
    while (node) {
      const key = Object.keys(node).find(k => k.startsWith("__reactFiber$"));
      if (!key) { node = node.parentElement; continue; }
      let controller, scope;
      for (let fiber = node[key]; fiber; fiber = fiber.return) {
        const props = fiber.memoizedProps;
        const candidate = props?.composerController ?? props?.editor;
        if (candidate?.view?.dom === editor && !candidate.view.isDestroyed) controller = candidate;
        // ComposerScope 由组件的 useMemo 持有，只查当前编辑器的祖先链。
        for (let h = fiber.memoizedState, i = 0; h && !scope && i < 120; h = h.next, i++) {
          const value = h.memoizedState?.[0];
          if (value?.scope?.__scopeBrand === "ComposerScope" && value.value?.kind === "local" &&
              value.value.conversationId === id && typeof value.get === "function") scope = value;
        }
        if (scope && controller) return { scope, controller };
      }
      break;
    }
    return null;
  }

  function surface() {
    const roots = [...document.querySelectorAll('[data-codex-composer-root][data-composer-placement="thread"]')]
      .filter(el => el.getClientRects().length && el.offsetWidth);
    if (roots.length !== 1) return null;
    const card = roots[0];
    const editor = card.querySelector('.ProseMirror[contenteditable="true"]');
    const id = card.querySelector("[data-above-composer-conversation-id]")?.dataset.aboveComposerConversationId;
    if (!editor || !id || !editor.offsetWidth) return null;
    return { id, editor };
  }

  function install(ctx, host) {
    const api = root.__codexPlusNativePredictions;
    if (!api) return;
    const current = host.surface ?? surface;
    const locate = host.context ?? context;
    let native = host.native;
    let loading = false;
    let attempts = 0;
    let active = null;
    let disposed = false;
    let profile, channel;
    let keep = false, listening = false;
    let cache;

    const profileKey = options => JSON.stringify([options?.source, api.state.settings?.nativePredictionsProvider]);

    function configure() {
      const options = host.options?.();
      const nextProfile = profileKey(options);
      const nextKeep = options?.cache === true && !!options.source;
      if (profile === nextProfile && keep === nextKeep) return;
      detach();
      keep = nextKeep;
      cache = keep ? root.__codexPlusCreatePredictionCache?.(root, nextProfile,
        () => api.diagnostic("cache_memory_only")) : null;
      if (keep && !listening) {
        listening = true;
        ctx.listen(root, "keydown", onKey, true);
        ctx.listen(root, "storage", event => {
          if (!cache || !active || (event.key !== null && cache.changed(event.key) !== active.id)) return;
          if (event.key !== null && event.newValue !== undefined && event.newValue !== cache.snapshot(active.id)) return;
          // 另一窗口清理上一轮时，本窗口可能已在生成下一轮。
          if (event.newValue === null && !active.revision && (active.pending || active.busy)) return;
          clear(active);
          scan();
        });
      }
      profile = nextProfile;
      channel?.close();
      channel = null;
      if (keep && root.BroadcastChannel) {
        try {
          channel = new root.BroadcastChannel("cpp:predictions:" + profile);
          channel.onmessage = ({ data }) => {
            if (active && data?.id === active.id && data.turn) active.requested = data.turn;
          };
        } catch { /* 仍可使用 Web Locks */ }
      }
    }

    function enabled() {
      return !disposed && api.runtime.relax("local") && !!api.state.settings?.nativePredictionsProvider
        && !api.state.marks.availability;
    }

    function clear(a) {
      a.abort?.abort();
      a.abort = null;
      a.busy = false;
      a.shown = null;
      a.checked = a.restoring = false;
      a.revision = null;
      a.pending = null;
      const unmount = a.unmount;
      a.plugin = a.unmount = null;
      try { unmount?.(); } catch { /* 编辑器已卸载 */ }
    }

    function detach() {
      const old = active;
      active = null;
      if (!old) return;
      try { old.off?.(); } catch { /* 旧 scope 已销毁 */ }
      clear(old);
    }

    function editorAvailable(a) {
      const view = a.controller.view;
      if (view.isDestroyed || view.composing || view.state.doc.textContent || view.state.doc.content.size !== 2) return false;
      const installed = native.pluginKey.get(view.state);
      return !installed || installed === a.plugin;
    }

    function valid(a, turn) {
      if (active !== a || !enabled() || !native.enabled(a.scope) || !editorAvailable(a) || !a.controller.view.editable) return false;
      // 设置可能先于下一次扫描或切换通知更新。发请求和显示结果都须确认仍属当前档案。
      const options = host.options?.();
      if (profileKey(options) !== profile || keep !== (options?.cache === true && !!options.source)) return false;
      const here = current();
      const target = native.target(a.scope);
      return here?.editor === a.editor && here.id === a.id && target?.hostId === "local"
        && target.threadId === a.id && target.latestTurnId === turn;
    }

    function paint(a, result) {
      const view = a.controller.view;
      if (!a.plugin) {
        if (native.pluginKey.get(view.state)) return;
        const plugin = native.create(a.scope, a.controller, { canRecord: () => false });
        a.plugin = plugin.plugin;
        a.unmount = native.mount(view, plugin);
      }
      if (!valid(a, result.sourceTurnId) || native.pluginKey.get(view.state) !== a.plugin) return clear(a);
      native.show(a.controller, result, "local");
      a.shown = result;
      api.diagnostic("painted");
    }

    async function restore(a, turn, revision) {
      const storage = cache;
      const abort = a.abort = new AbortController();
      const live = () => !abort.signal.aborted && storage === cache && valid(a, turn) && storage.snapshot(a.id) === revision;
      a.restoring = true;
      try {
        const text = await storage.read(a.id, turn, revision);
        if (!text || !live()) return;
        // 命中后只读取本机元数据，校验失败也不自动补发预测。
        a.pending = null;
        const client = await root.__codexPlusResolveLocalHostClient?.();
        if (!client || !live()) return;
        const target = { hostId: "local", threadId: a.id, latestTurnId: turn };
        const result = await api.sampleLocal(client, target, abort.signal, live, client, { restore: text });
        if (result && live()) {
          a.revision = revision;
          paint(a, result);
          api.diagnostic("cache_restored");
        }
      } catch {
        api.diagnostic("cache_read_failed");
      } finally {
        if (active === a && a.abort === abort) {
          a.restoring = false;
          if (!valid(a, turn)) a.checked = false;
          if (a.pending && !a.shown) scan();
        }
      }
    }

    async function predict(a, turn, abort) {
      const storage = cache;
      const revision = a.revision = storage?.snapshot(a.id);
      const live = () => !abort.signal.aborted && valid(a, turn);
      try {
        const client = await root.__codexPlusResolveLocalHostClient?.();
        if (!client || !live()) return;
        const requestClient = native.requestClient ? native.requestClient(a.scope, client) : client;
        if (!requestClient) return api.diagnostic("rspack_unavailable");
        const target = { hostId: "local", threadId: a.id, latestTurnId: turn, generationTrigger: "live" };
        const result = await api.sampleLocal(client, target, abort.signal, live, requestClient);
        if (!result?.text || !live() || result.sourceThreadId !== a.id || result.sourceTurnId !== turn) return;
        paint(a, result);
        if (storage && await storage.write(a.id, turn, result.text, revision, live)) {
          a.revision = storage.snapshot(a.id);
          api.diagnostic("cache_saved");
        }
      } catch {
        if (!abort.signal.aborted) {
          clear(a);
          api.diagnostic("renderer_failed");
        }
      }
    }

    // 跨窗口只通知已请求的回合，不传正文。已在生成时不排队补发。
    async function request(a, turn) {
      if (a.busy) return;
      const abort = a.abort = new AbortController();
      a.busy = true;
      const run = () => {
        if (abort.signal.aborted || !valid(a, turn) || a.requested === turn) return;
        a.requested = turn;
        channel?.postMessage({ id: a.id, turn });
        return predict(a, turn, abort);
      };
      try {
        if (keep && root.navigator?.locks?.request) {
          await root.navigator.locks.request("cpp:prediction:" + a.id + ":" + turn, { ifAvailable: true },
            lock => lock ? run() : api.diagnostic("prediction_busy"));
        } else await run();
      } catch {
        api.diagnostic("prediction_lock_failed");
      } finally {
        if (active === a && a.abort === abort) a.busy = false;
      }
    }

    // 只有当前编辑器观察到的新回合才有资格触发采样，浏览已完成的历史会话不花额度。
    function observe(a, last) {
      if (a !== active || !last?.id) return;
      const prior = a.last;
      if (prior?.id === last.id && prior.status === last.status) return;
      if (cache && prior?.status === "completed" && prior.id !== last.id) cache.dropTurn(a.id, prior.id);
      a.last = last;
      clear(a);
      if (last.status !== "completed" || last.automationKind != null || !prior || !editorAvailable(a)) return;
      const finished = prior.status === "inProgress" && (prior.id === last.id || (last.started > 0 && prior.started === last.started));
      // 极快的回合可能在两次扫描间完成，须同时验证开始时间和末轮变化。
      if (!finished && !(prior.id !== last.id && last.started >= a.since)) return;
      a.pending = last.id;
      // 编辑器目标可能稍晚于回合状态就绪。这里只等待本地 UI，不重复请求供应商。
      const check = () => { if (a === active && a.pending === last.id) scan(); };
      queueMicrotask(check);
      for (const delay of [120, 600, 1800, 4000]) ctx.setTimeout(check, delay);
      ctx.setTimeout(() => { if (a.pending === last.id) a.pending = null; }, 4500);
    }

    async function discover() {
      if (loading || attempts >= 4) return;
      loading = true;
      attempts += 1;
      try {
        native = bindings(await host.resolveRuntime());
      } catch { /* 懒加载模块尚未就绪 */ }
      if (disposed) return;
      if (native) return scan();
      if (attempts >= 4) return api.diagnostic("rspack_unavailable");
      // 冷启动时扫描很密集，给懒加载模块实际留出初始化时间。
      ctx.setTimeout(() => {
        loading = false;
        scan();
      }, 1500);
    }

    function scan() {
      try {
        if (!enabled()) return detach();
        configure();
        const here = current();
        if (!here) return detach();
        if (!native) return void discover();
        if (active && (active.id !== here.id || active.editor !== here.editor || active.controller.view.isDestroyed)) detach();
        const pair = active ?? locate(here.editor, here.id);
        if (!pair || !api.observePreference(native.enabled(pair.scope))) return detach();
        if (!active) {
          const a = active = { ...here, ...pair, since: Date.now() };
          a.off = native.watch(a.scope, a.id, last => observe(a, last));
        }
        const a = active;
        observe(a, native.lastTurn(a.scope, a.id));
        if (a.abort && !valid(a, a.last?.id)) clear(a);
        if (cache && !a.checked && !a.busy && !a.shown &&
            a.last?.status === "completed" && !a.last.automationKind && valid(a, a.last.id)) {
          a.checked = true;
          const revision = cache.snapshot(a.id);
          if (revision) void restore(a, a.last.id, revision);
        }
        if (a.restoring || a.shown) return;
        const turn = a.pending;
        if (!turn) return;
        // 只等原生目标就绪，已有草稿、正在组字或官方插件接管时放弃本轮。
        if (!editorAvailable(a)) return clear(a);
        if (!valid(a, turn)) return;
        a.pending = null;
        if (api.state.samples.has(a.id + "\u0000" + turn)) return;
        void request(a, turn);
      } catch {
        detach();
        api.diagnostic("scan_failed");
      }
    }

    api.state.detachComposer = detach;
    ctx.on("dispose", () => {
      disposed = true;
      channel?.close();
      detach();
      if (api.state.detachComposer === detach) delete api.state.detachComposer;
    });
    ctx.on("relayProfile/switched", detach);
    ctx.on("settings/changed", scan);
    ctx.on("settings/loaded", scan);
    ctx.on("codex/turn/started", scan);
    ctx.on("codex/turn/completed", scan);
    for (const event of ["beforeinput", "compositionstart"]) {
      ctx.listen(root, event, e => {
        if (active?.editor.contains(e.target)) clear(active);
      }, true);
    }
    function onKey(event) {
      const a = active;
      if (!a?.shown || event.defaultPrevented || event.isComposing || event.repeat ||
          event.ctrlKey || event.altKey || event.metaKey || event.shiftKey ||
          event.keyCode === 229 || !a.editor.contains(event.target) || !valid(a, a.last.id) ||
          a.editor.getAttribute?.("aria-expanded") === "true" ||
          document.querySelector?.('[role="dialog"][aria-modal="true"],[role="listbox"],[role="menu"]')) return;
      if (cache && ["Tab", "ArrowRight", "Enter"].includes(event.key)) {
        // 捕获阶段之后可能先执行微任务。等原生插件确实把这条建议写成草稿，再作废缓存。
        const shown = a.shown, storage = cache, revision = a.revision;
        ctx.setTimeout(() => {
          if (cache !== storage || !event.defaultPrevented || a.controller.view.isDestroyed ||
              a.controller.view.state.doc.textContent !== shown.text) return;
          storage.drop(a.id, a.shown === shown ? a.revision : revision);
          if (active === a && a.shown === shown) clear(a);
        }, 0);
      }
    }
    ctx.onScan(scan);
    ctx.on("ready", scan);
  }

  const adapter = { bindings, context, surface, install };
  if (typeof window === "object") window.__codexPlusNativePredictionsRspack = adapter;
  if (typeof module === "object" && module.exports) module.exports = adapter;
})();
