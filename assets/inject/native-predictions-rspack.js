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

  function render(el, busy, refresh, disabled) {
    const mode = busy ? "pending" : refresh ? "refresh" : "generate";
    if (el.dataset.prediction === mode && el.disabled === (disabled || busy)) return;
    el.disabled = disabled || busy;
    el.dataset.prediction = mode;
    const zh = (document.documentElement.lang || root.navigator?.language || "zh").startsWith("zh");
    el.title = zh ? busy ? "正在预测…" : (refresh ? "重新预测" : "预测下一句") + " · 消耗供应商额度"
      : busy ? "Predicting…" : (refresh ? "Refresh prediction" : "Predict next message") + " · Uses provider quota";
    el.setAttribute("aria-label", el.title);
    el.setAttribute("aria-busy", String(busy));
    el.querySelector("path").setAttribute("d", busy ? "M12 4a8 8 0 1 1-8 8" :
      refresh ? "M20 5v6h-6M4 19v-6h6M20 11a8 8 0 0 0-14-4M4 13a8 8 0 0 0 14 4" :
        "M10 3c.8 6.5 2.5 8.2 9 9-6.5.8-8.2 2.5-9 9-.8-6.5-2.5-8.2-8-9 5.5-.8 7.2-2.5 8-9ZM19 2v6m-3-3h6");
  }

  function install(ctx, host = {}) {
    const current = host.surface ?? surface;
    const locate = host.context ?? context;
    const client = host.client ?? (() => root.__codexPlusResolveLocalHostClient?.());
    const runtime = host.api ?? api();
    if (!runtime) return;
    const cache = host.cache;
    let native = host.native, loading = false, attempts = 0, active, watching, disposed = false;
    const pending = new Map();
    // 按对话保存观察到的进行中回合，切换编辑器时不丢事件。首次打开旧对话不算新完成。
    const observed = new Map();
    const keyOf = a => a.id + "\u0000" + a.turn;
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
    function valid(a) {
      if (active !== a || !enabled() || a.controller.view.isDestroyed ||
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
      if (!result?.text || !valid(a) || result.sourceThreadId !== a.id || result.sourceTurnId !== a.turn) return;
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
    async function restore(a, revision) {
      const start = Date.now();
      const live = () => valid(a) && !a.shown && cache.snapshot(a.id) === revision;
      try {
        const text = await cache.read(a.id, a.turn, revision);
        if (!text || !live()) return;
        const result = await runtime.restoreLocal(await client(), targetOf(a, true), text, live);
        if (result && live()) {
          a.revision = revision;
          paint(a, result);
          runtime.diagnostic("cache_restored", { durationMs: Date.now() - start });
        }
      } catch { runtime.diagnostic("cache_read_failed"); }
      finally {
        a.restoring = null;
        if (active === a) scan();
      }
    }
    async function run(a, manual) {
      if (a.busy || !valid(a)) return;
      const start = Date.now();
      a.busy = true;
      render(a.button, true, !!a.shown, false);
      const abort = new AbortController();
      pending.set(a.id, abort);
      try {
        if (a.restoring) await a.restoring;
        if (!valid(a) || abort.signal.aborted || (!manual && runtime.state.samples.has(keyOf(a)))) return;
        const revision = cache?.snapshot(a.id);
        const local = await client();
        if (!valid(a) || abort.signal.aborted) return;
        const target = targetOf(a, manual);
        const result = await runtime.sampleLocal(local, target, abort.signal, manual, () => valid(a));
        if (abort.signal.aborted || !enabled()) return;
        if (result?.text) {
          const currentResult = () => {
            const entry = runtime.state.samples.get(keyOf(a));
            return !abort.signal.aborted && enabled() && entry?.result === result && !entry.accepted;
          };
          if (!currentResult()) return;
          if (valid(a)) paint(a, result);
          runtime.diagnostic(a.shown === result ? "painted" : "deferred", { durationMs: Date.now() - start });
          if (cache && await cache.write(a.id, a.turn, result.text, revision, currentResult)) {
            a.revision = cache.snapshot(a.id);
            runtime.diagnostic("cache_saved");
          }
        } else if (manual && valid(a)) ctx.toast?.(document.documentElement.lang.startsWith("zh") ? "没有新预测，请稍后再试" : "No new prediction. Try again later.");
      } catch {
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
          a.button = button(a.anchor, () => run(a, true));
        }
        const a = active;
        if (!a.button.isConnected) a.anchor.after(a.button);
        if (!a.busy && !a.shown && !a.unmount && valid(a)) {
          const entry = runtime.state.samples.get(keyOf(a));
          if (entry?.result?.text && !entry.accepted) {
            a.revision = cache?.snapshot(a.id);
            paint(a, entry.result);
          } else if (cache && !entry && !a.checked) {
            a.checked = true;
            const revision = cache.snapshot(a.id);
            if (revision) a.restoring = restore(a, revision);
          }
        }
        const ready = valid(a);
        render(a.button, a.busy || !!a.restoring, !!a.shown, !ready);
        if (observed.has(a.id) && last?.status === "completed" && last.id === a.turn && ready && !a.busy) {
          completed({ threadId: a.id, turn: last });
        }
      } catch { runtime.diagnostic("scan_failed"); detach(); }
    }
    // 让原生插件处理 Tab，只有写入了对应草稿才标记已采纳。
    ctx.listen?.(root, "keydown", event => {
      const a = active;
      if (!a?.shown || !a.editor.contains(event.target) || event.isComposing ||
          !["Tab", "ArrowRight", "Enter"].includes(event.key) || !valid(a)) return;
      const previous = a.shown;
      queueMicrotask(() => {
        if (active === a && event.defaultPrevented && a.shown === previous &&
            a.controller.view.state.doc.textContent === previous.text) {
          accepted(a);
          scan();
        }
      });
    }, true);
    ctx.on("codex/turn/started", p => { if (watching?.id === p?.threadId) started(p); });
    if (cache) ctx.listen?.(root, "storage", event => {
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
        // 同源多窗口同时显示同一轮时，只让一个窗口自动请求。锁被占用时不排队补发。
        const locks = root.navigator?.locks;
        if (!locks?.request) return void run(a, false);
        void locks.request("codex-plus:prediction:" + a.id + ":" + a.turn, { ifAvailable: true },
          lock => lock ? run(a, false) : undefined).catch(() => runtime.diagnostic("auto_lock_failed"));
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
    ctx.on("relayProfile/switched", () => {
      for (const abort of pending.values()) abort.abort();
      runtime.state.samples.clear();
      observed.clear();
      detach();
    });
    ctx.on("dispose", () => {
      disposed = true;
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
