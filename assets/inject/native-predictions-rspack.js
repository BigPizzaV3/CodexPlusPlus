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
    return { id, editor, anchor: card.querySelector('[data-composer-navigation-target="add-context"]') };
  }

  function button(anchor, run) {
    const el = document.createElement("button");
    el.type = "button";
    el.className = anchor.className;
    el.dataset.codexPlusExt = "native-predictions";
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", "17");
    svg.setAttribute("height", "17");
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "1.7");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("aria-hidden", "true");
    svg.append(document.createElementNS(svg.namespaceURI, "path"));
    el.append(svg);
    el.onmousedown = e => e.preventDefault();
    el.onclick = e => {
      e.preventDefault();
      e.stopPropagation();
      if (!el.disabled && e.detail < 2) run();
    };
    anchor.after(el);
    return el;
  }

  function render(el, busy, refresh, disabled, restore = false, failed = false) {
    const mode = busy ? "pending" : restore ? "restore" : failed ? "retry" : refresh ? "refresh" : "generate";
    if (el.dataset.prediction === mode && el.disabled === (disabled || busy)) return;
    el.disabled = disabled || busy;
    el.dataset.prediction = mode;
    const zh = (document.documentElement.lang || root.navigator?.language || "zh").startsWith("zh");
    el.title = zh ? busy ? "正在预测…" : restore ? "恢复上次预测 · 不消耗额度" :
      (failed ? "上次没有新预测，点击重试" : refresh ? "重新预测" : "预测下一句") + " · 消耗供应商额度"
      : busy ? "Predicting…" : restore ? "Restore prediction · No extra request" :
        (failed ? "No new prediction. Retry" : refresh ? "Refresh prediction" : "Predict next message") + " · Uses provider quota";
    el.setAttribute("aria-label", el.title);
    el.setAttribute("aria-busy", String(busy));
    if (busy && !root.matchMedia?.("(prefers-reduced-motion: reduce)").matches) {
      el.querySelector("svg")?.animate?.([{ transform: "rotate(0deg)" }, { transform: "rotate(360deg)" }],
        { duration: 950, iterations: Infinity });
    } else {
      el.querySelector("svg")?.getAnimations?.().forEach(animation => animation.cancel());
    }
    el.querySelector("path").setAttribute("d", busy ? "M12 4a8 8 0 1 1-8 8" :
      restore ? "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0M12 7v5l3 2" :
      failed || refresh ? "M20 5v6h-6M4 19v-6h6M20 11a8 8 0 0 0-14-4M4 13a8 8 0 0 0 14 4" :
        "M10 3c.8 6.5 2.5 8.2 9 9-6.5.8-8.2 2.5-9 9-.8-6.5-2.5-8.2-8-9 5.5-.8 7.2-2.5 8-9ZM19 2v6m-3-3h6");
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
    let manual = false, keep = false, compact = false, listening = false;
    let cache;

    const profileKey = options => JSON.stringify([options?.source, api.state.settings?.nativePredictionsProvider]);

    function configure() {
      const options = host.options?.();
      const nextProfile = profileKey(options);
      const nextManual = options?.manual === true;
      const nextKeep = options?.cache === true && !!options.source;
      const nextCompact = options?.compact === true;
      if (profile === nextProfile && manual === nextManual && keep === nextKeep && compact === nextCompact) return;
      detach();
      manual = nextManual;
      keep = nextKeep;
      compact = nextCompact;
      cache = keep ? root.__codexPlusCreatePredictionCache?.(root, nextProfile,
        () => api.diagnostic("cache_memory_only")) : null;
      if ((manual || keep) && !listening) {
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
      if ((manual || keep || compact) && root.BroadcastChannel) {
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
      a.button?.remove();
      a.button = a.shown = a.hiddenResult = null;
      a.hidden = a.busy = a.failed = false;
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
      if (profileKey(options) !== profile || manual !== (options?.manual === true) ||
          keep !== (options?.cache === true && !!options.source) ||
          compact !== (options?.compact === true)) return false;
      const here = current();
      const target = native.target(a.scope);
      return here?.editor === a.editor && here.id === a.id && target?.hostId === "local"
        && target.threadId === a.id && target.latestTurnId === turn;
    }

    function paint(a, result) {
      // 原生插件持有灰字和 Tab 行为。已有原生插件时不接管，也不直接写入文档或发送消息。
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

    function controls(a) {
      const anchor = a.anchor;
      const turn = a.last;
      if (!manual || !anchor || turn?.status !== "completed" || turn.automationKind != null || !valid(a, turn.id)) {
        a.button?.remove();
        a.button = null;
        return;
      }
      if (!a.button?.isConnected) {
        a.button = button(anchor, () => {
          if (!manual || a.last !== turn || !valid(a, turn.id) || a.busy || a.pending || a.restoring) return;
          if (a.hidden) {
            a.hidden = false;
            paint(a, a.hiddenResult);
            a.hiddenResult = null;
            controls(a);
          } else request(a, turn.id, true);
        });
      }
      render(a.button, a.busy, !!a.shown, !!a.pending || a.restoring, a.hidden, a.failed);
    }

    async function restore(a, turn, revision) {
      const storage = cache;
      const abort = a.abort = new AbortController();
      const live = () => !abort.signal.aborted && storage === cache && valid(a, turn) && storage.snapshot(a.id) === revision;
      a.restoring = true;
      controls(a);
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
          controls(a);
          if (a.pending && !a.shown) scan();
        }
      }
    }

    async function predict(a, turn, refresh, abort) {
      const storage = cache;
      const revision = a.revision = storage?.snapshot(a.id);
      const live = () => !abort.signal.aborted && valid(a, turn);
      try {
        const client = await root.__codexPlusResolveLocalHostClient?.();
        if (!client || !live()) return;
        const requestClient = native.requestClient ? native.requestClient(a.scope, client) : client;
        if (!requestClient) return api.diagnostic("rspack_unavailable");
        const target = { hostId: "local", threadId: a.id, latestTurnId: turn, generationTrigger: refresh ? "catch_up" : "live" };
        const opts = { refresh };
        if (compact) {
          const route = { ...host.options() };
          const provider = api.state.settings.nativePredictionsProvider;
          if (!route.managed || !route.source || !route.compact || !ctx.llm?.complete ||
              !root.__codexPlusCompactPrediction) {
            a.failed = refresh;
            return api.diagnostic("compact_unavailable");
          }
          opts.compact = ({ thread, current }) => root.__codexPlusCompactPrediction({
            thread, target, client, current: () => current() && live(),
            complete(params) {
              const next = host.options();
              if (!current() || !next?.compact || !next.managed || next.source !== route.source) return null;
              return ctx.llm.complete({ ...params, nativePredictionRoute: {
                source: route.source, provider, model: thread.model,
              } });
            },
          });
        }
        const result = await api.sampleLocal(client, target, abort.signal, live, requestClient, opts);
        if (!live()) return;
        if (!result?.text || result.sourceThreadId !== a.id || result.sourceTurnId !== turn ||
            result.text === (a.shown ?? a.hiddenResult)?.text) {
          a.failed = true;
          return;
        }
        if (a.hidden) a.hiddenResult = result;
        else paint(a, result);
        if (storage && await storage.write(a.id, turn, result.text, revision, live)) {
          a.revision = storage.snapshot(a.id);
          api.diagnostic("cache_saved");
        }
      } catch {
        if (!abort.signal.aborted) {
          if (!refresh) clear(a);
          else a.failed = true;
          api.diagnostic("renderer_failed");
        }
      }
    }

    // 手动和自动共用互斥锁，不排队补发。跨窗口只通知已请求的回合，不传正文。
    async function request(a, turn, refresh = false) {
      if (a.busy) return;
      const abort = a.abort = new AbortController();
      a.busy = true;
      a.failed = false;
      controls(a);
      const run = () => {
        if (abort.signal.aborted || !valid(a, turn) || (!refresh && a.requested === turn)) return;
        a.requested = turn;
        channel?.postMessage({ id: a.id, turn });
        return predict(a, turn, refresh, abort);
      };
      try {
        if ((manual || keep || compact) && root.navigator?.locks?.request) {
          await root.navigator.locks.request("cpp:prediction:" + a.id + ":" + turn, { ifAvailable: true },
            lock => lock ? run() : api.diagnostic("prediction_busy"));
        } else await run();
      } catch {
        api.diagnostic("prediction_lock_failed");
      } finally {
        if (active === a && a.abort === abort) {
          a.busy = false;
          controls(a);
        }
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
        if (a.anchor !== here.anchor) {
          a.button?.remove();
          a.button = null;
          a.anchor = here.anchor;
        }
        controls(a);
        if (cache && !a.checked && !a.busy && !a.shown && !a.hidden &&
            a.last?.status === "completed" && !a.last.automationKind && valid(a, a.last.id)) {
          a.checked = true;
          const revision = cache.snapshot(a.id);
          if (revision) void restore(a, a.last.id, revision);
        }
        if (a.restoring || a.shown || a.hidden) return;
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
      if (manual && event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        a.hidden = true;
        a.hiddenResult = a.shown;
        a.shown = null;
        native.show(a.controller, null, "local");
        controls(a);
        return;
      }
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
