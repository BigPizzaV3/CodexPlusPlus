(() => {
  // Rspack 版直接复用已加载的编辑器插件。不改模块工厂、官方开关或服务端配置。
  const root = typeof window === "object" ? window : {};
  const api = () => root.__codexPlusNativePredictions;

  function bindings(runtime) {
    if (!runtime?.c || !runtime.m) return null;
    const found = {};
    for (const key of Object.keys(runtime.c)) {
      const factory = runtime.m[key];
      if (typeof factory !== "function") continue;
      const original = factory.__codexPlusNativeFastOriginal ?? factory;
      if (typeof original !== "function" || !runtime.c[key]?.exports) continue;
      const source = Function.prototype.toString.call(original);
      const kind = source.includes("composer.prediction.pressTabToAccept") && source.includes("cumberbatch-composition")
        ? "editor" : source.includes("cumberbatch-has-accepted-prediction") && source.includes("latestTurnId")
          ? "atoms" : source.includes("requestUserMessagePrediction") && source.includes("cacheTarget:")
            ? "query" : null;
      if (!kind) continue;
      if (found[kind]) return null;
      found[kind] = { source, key, exports: runtime.c[key].exports };
    }
    const { editor, atoms, query } = found;
    if (!editor || !atoms || !query) return null;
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
    const latestState = keys && byKey ? (get, address) => {
      const key = get(keys, address)?.at(-1);
      const last = key == null ? null : get(byKey, key);
      return last && { id: last.turnId, status: last.status, started: last.turnStartedAtMs,
        automationKind: last.automationKind };
    } : null;
    return {
      create, mount, show, pluginKey,
      lastTurn: latestState && ((scope, threadId) => latestState(scope.get.bind(scope), { hostId: "local", threadId })),
      watch: latestState ? (scope, threadId, emit, start) => {
        const address = { hostId: "local", threadId };
        let running;
        return scope.watch?.(({ get }) => {
          const last = latestState(get, address);
          if (last?.status === "inProgress" && last.id) {
            if (running !== last.id) start?.({ threadId, turn: last });
            running = last.id;
          } else if (last?.status === "completed" && last.id && running === last.id) {
            running = null;
            queueMicrotask(() => emit({ threadId, turn: last }));
          } else if (last) running = null;
        });
      } : null,
      enabled(scope) {
        return scope.get(flag, "4290031608") === false &&
          read(scope.get.bind(scope), setting().enabled) === true;
      },
      target: scope => scope.get(latest),
    };
  }

  async function discover() {
    for (const { src } of document.querySelectorAll('script[type="module"][src]')) {
      if (!/^app:\/\/-\/assets\/\d+\.[a-f\d]+\.js$/.test(src)) continue;
      try {
        const runtime = (await import(src)).__webpack_require__;
        if (runtime?.c && runtime.m) return bindings(runtime);
      } catch { /* 尚未就绪的模块由调用方延迟再检查 */ }
    }
    return null;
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
    const anchor = card.querySelector('[data-composer-navigation-target="add-context"]');
    const id = card.querySelector("[data-above-composer-conversation-id]")?.dataset.aboveComposerConversationId;
    if (!editor || !anchor || !id || !editor.offsetWidth) return null;
    return { id, editor, anchor };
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

  function install(ctx, host = {}) {
    const current = host.surface ?? surface;
    const locate = host.context ?? context;
    const client = host.client ?? (() => root.__codexPlusResolveLocalHostClient?.());
    const runtime = host.api ?? api();
    if (!runtime) return;
    let cache = host.cache, options, channel;
    let native = host.native, loading = false, attempts = 0, active, watching, disposed = false;
    const pending = new Map();
    // 按对话保存观察到的进行中回合，切换编辑器时不丢事件。首次打开旧对话不算新完成。
    const observed = new Map();
    const keyOf = a => a.id + "\u0000" + a.turn;
    const cached = a => runtime.state.samples.get(keyOf(a));
    const targetOf = (a, manual) => ({ hostId: "local", threadId: a.id, latestTurnId: a.turn,
      generationTrigger: manual ? "catch_up" : "live" });
    const accepted = a => {
      const entry = runtime.state.samples.get(keyOf(a));
      if (entry) {
        entry.accepted = true;
        if (entry.previous) entry.previous.accepted = true;
      }
      pending.get(a.id)?.abort();
      cache?.drop(a.id, a.revision);
      observed.delete(a.id);
      runtime.diagnostic("accepted");
      a.shown = null;
      native.show(a.controller, null, "local");
    };
    const reset = () => {
      const old = active;
      active = null;
      old?.button?.remove();
      try { old?.unmount?.(); } catch { /* 编辑器已卸载 */ }
    };
    const detach = () => {
      reset();
      const old = watching;
      watching = null;
      try { old?.off?.(); } catch { /* 旧 scope 已销毁 */ }
    };
    const enabled = () => !disposed && runtime.runtime.relax("local") && !runtime.state.marks.availability;
    const readOptions = () => host.options ? host.options() : {};
    const identity = o => o && JSON.stringify([o.provider, o.source, o.compact, o.cache, o.managed]);
    const same = () => !host.options || (options && identity(options) === identity(readOptions()));
    function clear() {
      for (const abort of pending.values()) abort.abort();
      runtime.state.samples.clear();
      observed.clear();
      detach();
    }
    function configure() {
      const next = readOptions();
      if (identity(options) !== identity(next)) {
        // 重注入会保留运行时的内存缓存，不能把旧档案的建议交给新实例。
        const last = runtime.state.rspackProfile;
        if (options || (last && last !== identity(next))) clear();
        runtime.state.rspackProfile = identity(next);
        options = next && { ...next };
        channel?.close();
        channel = null;
        if (host.options) {
          cache = null;
          if (!options?.provider || !options.source) return false;
          const profile = JSON.stringify([options.source, options.provider]);
          if (options.cache) cache = root.__codexPlusCreatePredictionCache?.(root, profile,
            () => runtime.diagnostic("cache_memory_only"));
          // 不广播正文。另一个窗口即使稍后才收到 completed，也不能再自动发一次。
          if (root.BroadcastChannel) {
            try {
              channel = new root.BroadcastChannel("cpp:predictions:" + profile);
              channel.onmessage = ({ data }) => {
                if (data?.id && data.turn) markRequested(data.id, data.turn);
              };
            } catch { /* 不支持时仍由 Web Locks 互斥 */ }
          }
        }
      }
      return !!options && (!host.options || (!!options.provider && !!options.source));
    }
    const requested = new Map();
    function markRequested(id, turn) {
      requested.set(id, turn);
      if (requested.size > 128) requested.delete(requested.keys().next().value);
    }
    function valid(a) {
      if (active !== a || !enabled() || !same() || a.controller.view.isDestroyed ||
          !native.enabled(a.scope) || a.controller.view.composing || !a.controller.view.editable ||
          a.controller.view.state.doc.textContent || a.controller.view.state.doc.content.size !== 2) return false;
      const installed = native.pluginKey.get(a.controller.view.state);
      if (installed && installed !== a.plugin) return false;
      const here = current();
      const t = native.target(a.scope);
      return here?.editor === a.editor && here.id === a.id && t?.hostId === "local" &&
        t.threadId === a.id && t.latestTurnId === a.turn;
    }
    function paint(a, result) {
      if (!result?.text || a.hidden || !valid(a) || result.sourceThreadId !== a.id || result.sourceTurnId !== a.turn) return;
      const view = a.controller.view;
      if (!a.unmount) {
        if (native.pluginKey.get(view.state)) return;
        const plugin = native.create(a.scope, a.controller, { canRecord: () => false });
        a.unmount = native.mount(view, plugin);
        a.plugin = plugin.plugin;
      }
      if (native.pluginKey.get(view.state) !== a.plugin) return;
      native.show(a.controller, result, "local");
      a.shown = result;
    }
    async function restore(a, revision, storage) {
      const start = Date.now();
      const live = () => valid(a) && !a.shown && storage.snapshot(a.id) === revision;
      let text;
      // 已有本轮的本机记录时，宿主暂不可用只提供免费重读，不切换成付费生成。
      const retryLocal = () => { if (text && live()) a.hidden = true; };
      try {
        text = await storage.read(a.id, a.turn, revision);
        if (!text || !live()) return;
        const local = await client();
        if (!local) return retryLocal();
        const result = await runtime.restoreLocal(local, targetOf(a, true), text, live, options.provider, retryLocal);
        if (result && live()) {
          a.revision = revision;
          paint(a, result);
          runtime.diagnostic("cache_restored", { durationMs: Date.now() - start });
        }
      } catch {
        retryLocal();
        runtime.diagnostic("cache_read_failed");
      } finally {
        a.restoring = null;
        if (active === a) {
          // 恢复期间输入或组字，会临时中断读取。输入框重新空闲时再检查同一条记录。
          if (!valid(a)) a.checked = false;
          scan();
        }
      }
    }
    function requestPrediction(a, manual) {
      // 手动与自动共用同一把锁。时钟只恢复，不需要等另一个窗口。
      const locks = root.navigator?.locks;
      if (!locks?.request || (manual && a.hidden)) return run(a, manual);
      return locks.request("codex-plus:prediction:" + a.id + ":" + a.turn, { ifAvailable: true }, lock => {
        if (lock) return run(a, manual);
        if (manual && active === a) ctx.toast?.(document.documentElement.lang.startsWith("zh")
          ? "本对话正在另一个窗口预测" : "Another window is already predicting for this thread.");
      }).catch(() => runtime.diagnostic("prediction_lock_failed"));
    }
    async function run(a, manual) {
      if (a.busy || pending.has(a.id) || !valid(a)) return;
      if (manual && a.hidden) {
        const entry = cached(a);
        if (entry?.result?.text && !entry.accepted) {
          a.hidden = entry.hidden = false;
          paint(a, entry.result);
          scan();
        } else {
          a.hidden = false;
          a.checked = false;
          scan();
        }
        return;
      }
      const start = Date.now();
      a.failed = false;
      a.busy = true;
      render(a.button, true, !!a.shown, false);
      const abort = new AbortController();
      pending.set(a.id, abort);
      try {
        if (a.restoring) await a.restoring;
        if (a.hidden || !valid(a) || abort.signal.aborted || (!manual && (runtime.state.samples.has(keyOf(a)) ||
            requested.get(a.id) === a.turn))) return;
        const revision = cache?.snapshot(a.id);
        const local = await client();
        if (!valid(a) || abort.signal.aborted) return;
        const target = targetOf(a, manual);
        const route = options;
        if (route.compact && (!route.managed || !ctx.llm?.complete)) {
          a.failed = true;
          runtime.diagnostic("compact_unavailable");
          return;
        }
        if (!manual && requested.get(a.id) === a.turn) return;
        markRequested(a.id, a.turn);
        channel?.postMessage({ id: a.id, turn: a.turn });
        const complete = params => {
          if (!valid(a) || abort.signal.aborted || options !== route) return null;
          return ctx.llm.complete({ ...params, nativePredictionRoute: {
            source: route.source, provider: route.provider, model: params.model,
          } });
        };
        const result = await runtime.sampleLocal(local, target, abort.signal, manual, () => valid(a),
          { provider: route.provider, compact: route.compact, complete });
        if (abort.signal.aborted || !enabled() || !same() || options !== route) return;
        if (result?.text) {
          const currentResult = () => {
            const entry = runtime.state.samples.get(keyOf(a));
            return !abort.signal.aborted && enabled() && same() && options === route && entry?.result === result && !entry.accepted;
          };
          if (!currentResult()) return;
          if (a.hidden) cached(a).hidden = true;
          if (valid(a)) paint(a, result);
          runtime.diagnostic(a.shown === result ? "painted" : "deferred", { durationMs: Date.now() - start });
          if (cache && await cache.write(a.id, a.turn, result.text, revision, currentResult)) {
            a.revision = cache.snapshot(a.id);
            runtime.diagnostic("cache_saved");
          }
        } else if (valid(a)) {
          a.failed = true;
          if (manual) ctx.toast?.(document.documentElement.lang.startsWith("zh") ? "没有新预测，请稍后再试" : "No new prediction. Try again later.");
        }
      } catch {
        a.failed = true;
        runtime.diagnostic("renderer_failed");
        if (manual && active === a) ctx.toast?.(document.documentElement.lang.startsWith("zh") ? "暂时无法预测，请稍后再试" : "Prediction unavailable. Try again later.");
      } finally {
        if (pending.get(a.id) === abort) pending.delete(a.id);
        a.busy = false;
        if (active?.id === a.id) scan();
      }
    }
    function started(p) {
      const id = p?.threadId, turn = p?.turn;
      if (!id || !enabled()) return;
      if (turn?.id && observed.get(id)?.id === turn.id) return;
      // dispatcher 有时晚于编辑器送达，不能把已完成回合当作下一轮。
      if (turn?.id && (requested.get(id) === turn.id || runtime.state.samples.has(id + "\u0000" + turn.id))) return;
      if (turn?.id && turn.automationKind == null) {
        observed.set(id, turn);
        runtime.diagnostic("turn_observed");
        if (observed.size > 64) observed.delete(observed.keys().next().value);
      } else observed.delete(id);
      pending.get(id)?.abort();
      if (active?.id === id) reset();
      cache?.drop(id);
      for (const [key, entry] of runtime.state.samples) {
        if (entry.threadId === id && entry.done) runtime.state.samples.delete(key);
      }
    }
    function scan() {
      try {
        if (!enabled()) { observed.clear(); return detach(); }
        if (!configure()) return detach();
        const here = current();
        if (!here) return detach();
        if (!native) {
          if (!loading && attempts < 4) {
            loading = true;
            attempts++;
            discover().then(value => {
              native = value;
              loading = false;
              if (native) scan();
              else if (attempts < 4) ctx.setTimeout(scan, 1500);
              else runtime.diagnostic("rspack_unavailable");
            }).catch(() => { loading = false; });
          }
          return;
        }
        if (watching && (watching.id !== here.id || watching.editor !== here.editor ||
            watching.controller.view.isDestroyed)) detach();
        if (active && active.anchor !== here.anchor) reset();
        const pair = watching ?? locate(here.editor, here.id);
        if (!pair || !runtime.observePreference(native.enabled(pair.scope))) return detach();
        if (!watching) {
          const w = watching = { ...here, scope: pair.scope, controller: pair.controller, since: Date.now() };
          w.off = native.watch?.(w.scope, w.id, event => {
            if (watching === w) completed(event);
          }, event => { if (watching === w) started(event); });
        }
        // 事件与扫描互补。标签页切换、重建和临时回合 ID 替换都可能跳过 watch 回调。
        const last = native.lastTurn?.(pair.scope, here.id);
        const prior = watching.lastId;
        if (last?.id) watching.lastId = last.id;
        // 同一个编辑器一直在场，但首尾两次扫描之间已经完成一轮。
        // 只接受挂载后开始、且确实替换过末轮的新消息，不给初次打开的旧聊天补发。
        if (last?.status === "completed" && prior && prior !== last.id && last.id && last.started >= watching.since &&
            last.automationKind == null && !observed.has(here.id) && !runtime.state.samples.has(here.id + "\u0000" + last.id)) {
          observed.set(here.id, last);
        }
        const seen = observed.get(here.id);
        if (last?.status === "inProgress") {
          if (last.id) started({ threadId: here.id, turn: last });
          return reset();
        }
        if (last && seen && (last.status !== "completed" || (last.id !== seen.id &&
            !(last.started > 0 && last.started === seen.started)))) observed.delete(here.id);
        const t = native.target(pair.scope);
        if (!t?.latestTurnId || t.threadId !== here.id || t.hostId !== "local") return reset();
        if (active && t.latestTurnId !== active.turn) reset();
        const installed = native.pluginKey.get(pair.controller.view.state);
        if (installed && installed !== active?.plugin) return reset();
        if (active?.plugin && !installed) reset();
        if (!active) {
          const a = active = { ...here, scope: pair.scope, controller: pair.controller, turn: t.latestTurnId, busy: false };
          a.button = button(a.anchor, () => requestPrediction(a, true));
        }
        const a = active;
        if (!a.button.isConnected) a.anchor.after(a.button);
        if (a.shown && a.controller.view.state.doc.textContent) a.shown = null;
        if (!a.busy && !a.shown && !a.hidden && valid(a)) {
          const entry = runtime.state.samples.get(keyOf(a));
          if (entry?.result?.text && !entry.accepted) {
            a.revision = cache?.snapshot(a.id);
            a.hidden = !!entry.hidden;
            paint(a, entry.result);
          } else if (cache && !entry && !a.checked) {
            a.checked = true;
            const revision = cache.snapshot(a.id);
            if (revision) a.restoring = restore(a, revision, cache);
          }
        }
        const ready = valid(a);
        render(a.button, a.busy || !!a.restoring || pending.has(a.id), !!a.shown, !ready, a.hidden, a.failed);
        if (observed.has(a.id) && last?.status === "completed" && last.id === a.turn && ready && !a.busy) {
          completed({ threadId: a.id, turn: last });
        }
      } catch { runtime.diagnostic("scan_failed"); detach(); }
    }
    // 让原生插件处理 Tab，只有写入了对应草稿才标记已采纳。
    ctx.listen?.(root, "keydown", event => {
      const a = active;
      if (!a?.shown || !a.editor.contains(event.target) || event.isComposing || event.keyCode === 229 ||
          event.repeat || event.ctrlKey || event.altKey || event.metaKey || event.shiftKey ||
          !["Escape", "Tab", "ArrowRight", "Enter"].includes(event.key) || !valid(a)) return;
      if (event.key === "Escape") {
        if (event.defaultPrevented || a.editor.getAttribute?.("aria-expanded") === "true" ||
            document.querySelector?.('[role="dialog"][aria-modal="true"],[role="listbox"],[role="menu"]')) return;
        event.preventDefault();
        event.stopPropagation();
        a.hidden = true;
        const entry = cached(a);
        if (entry) (entry.previous ?? entry).hidden = true;
        a.shown = null;
        native.show(a.controller, null, "local");
        scan();
        return;
      }
      const previous = a.shown;
      // 真实按键的捕获回调与编辑器回调之间可能先执行微任务。等本次按键分发结束，
      // 此时扫描器也可能已经看见草稿并清空了 shown。
      ctx.setTimeout(() => {
        if (active === a && event.defaultPrevented && (!a.shown || a.shown === previous) &&
            !a.controller.view.isDestroyed &&
            a.controller.view.state.doc.textContent === previous.text) {
          accepted(a);
          scan();
        }
      }, 0);
    }, true);
    ctx.on("codex/turn/started", p => { if (watching?.id === p?.threadId) started(p); });
    ctx.listen?.(root, "storage", event => {
      if (!cache) return;
      const id = cache.changed(event.key);
      if (!id && event.key !== null) return;
      for (const [key, entry] of runtime.state.samples) {
        if (!id || entry.threadId === id) {
          pending.get(entry.threadId)?.abort();
          runtime.state.samples.delete(key);
        }
      }
      if (active && (!id || active.id === id)) { reset(); scan(); }
    });
    function completed(p) {
      if (!p?.threadId || !p.turn?.id || p.turn.status !== "completed" || p.turn.automationKind != null ||
          current()?.id !== p.threadId || !enabled()) return;
      const w = watching;
      if (w && w.scheduled === p.turn.id) return;
      if (w) w.scheduled = p.turn.id;
      let handled = false;
      const check = () => {
        if (disposed || handled || (w && watching !== w)) return;
        scan();
        if (active?.id !== p.threadId || active.turn !== p.turn.id) return;
        const a = active;
        if (!valid(a)) return;
        handled = true;
        observed.delete(a.id);
        if (a.busy || runtime.state.samples.has(keyOf(a))) return;
        void requestPrediction(a, false);
      };
      queueMicrotask(check);
      for (const delay of [120, 600, 1800, 4000]) ctx.setTimeout(check, delay);
      ctx.setTimeout(() => {
        if (!handled && w && watching === w && w.scheduled === p.turn.id) {
          observed.delete(p.threadId);
          runtime.diagnostic("composer_unavailable");
        }
      }, 4500);
    }
    ctx.on("codex/turn/completed", completed);
    ctx.on("relayProfile/switched", clear);
    ctx.on("dispose", () => {
      disposed = true;
      channel?.close();
      for (const abort of pending.values()) abort.abort();
      detach();
    });
    ctx.onScan(scan);
    // 某些版本的编辑器完成状态没有传到 dispatcher。仅本地检查正在观察的会话。
    ctx.setInterval?.(() => { if (watching && observed.has(watching.id)) scan(); }, 900);
    ctx.on("ready", scan);
    scan();
  }

  const adapter = { bindings, discover, context, surface, install };
  if (typeof window === "object") window.__codexPlusNativePredictionsRspack = adapter;
  if (typeof module === "object" && module.exports) module.exports = adapter;
})();
