// Codex++ 任务面板拓展。在当前窗口创建草稿，按实例跟踪关联。
window.codexPlus.extension({
  apply(ctx) {
    const owner = "task-session-links";
    const el = (tag, cls, text) => {
      const node = document.createElement(tag);
      node.dataset.codexPlusExt = owner;
      node.className = cls;
      if (text != null) node.textContent = text;
      return node;
    };
    function button(cls, label, click) {
      const node = el("button", cls, label);
      node.type = "button";
      if (click) node.addEventListener("click", click);
      return node;
    }
    const style = el("style", "tsl-style", `
      .codex-plus-task-start:has(.tsl-link) { flex-flow:row wrap; flex:none }
      .codex-plus-task-start:has(.tsl-link) > button { flex:1 0 auto }
      .codex-plus-task-start:has(.tsl-link) > span { flex-basis:100% }
      .tsl-link.codex-plus-task-primary, .tsl-dialog .tsl-cancel {
        color:var(--codex-plus-text); background:transparent; border:1px solid var(--codex-plus-task-line-strong)
      }
      .tsl-link.codex-plus-task-primary:hover, .tsl-dialog .tsl-cancel:hover, .tsl-remove:hover {
        background:var(--codex-plus-bg-hover)
      }
      .tsl-group { display:flex; flex-direction:column; gap:8px; flex:none }
      .tsl-group:empty { display:none }
      .tsl-row { display:flex; align-items:center; border-bottom:1px solid var(--codex-plus-task-line) }
      .tsl-row:last-child { border:none }
      .tsl-row .codex-plus-task-run { flex:1; min-width:0; display:block; border:none }
      .tsl-row .tsl-remove { flex:none }
      .tsl-state { margin-right:4px }
      .tsl-remove { flex:none; padding:5px 8px; margin-right:4px; background:none; border:0; border-radius:6px; color:var(--codex-plus-text-secondary); cursor:pointer; font:inherit; font-size:12px }
      .tsl-dialog {
        box-sizing:border-box; margin:auto; width:min(488px,94vw); max-height:85vh; padding:16px; border:0;
        color:var(--codex-plus-text); background:var(--codex-plus-bg-elevated,var(--codex-plus-bg-primary));
        font:inherit; font-size:13px; border-radius:14px; box-shadow:var(--shadow-dropdown-overlay,0 12px 48px #0003)
      }
      .tsl-dialog[open] { display:flex; flex-direction:column; gap:12px }
      .tsl-dialog::backdrop { background:rgba(0,0,0,.25) }
      .tsl-dialog .codex-plus-task-search { width:100%; flex:none; height:32px }
      .tsl-dialog .tsl-head { font-size:15px; font-weight:600 }
      .tsl-title,.tsl-meta,.tsl-head { display:block; white-space:nowrap; text-overflow:ellipsis; overflow:hidden; flex:none }
      .tsl-meta { color:var(--codex-plus-text-tertiary); font-size:11.5px; line-height:17px }
      .tsl-results { height:min(360px,48vh); min-height:60px; overflow:auto; overscroll-behavior:contain; scrollbar-width:thin }
      .tsl-choice { width:100%; border:none; border-radius:7px; grid-template-columns:18px minmax(0,1fr) auto }
      .tsl-choice[aria-pressed=true] { background:var(--codex-plus-task-selected) }
      .tsl-choice:disabled { cursor:default; color:var(--codex-plus-text-tertiary) }
      .tsl-choice:focus-visible { outline:2px solid var(--codex-plus-task-accent); outline-offset:-2px }
      .tsl-pager { display:flex; align-items:center; gap:8px; flex:none; font-variant-numeric:tabular-nums }
      .tsl-pager > .tsl-meta { margin-right:auto; min-width:0 }
      .tsl-pager button { margin:0; white-space:nowrap }
      .tsl-pager button:disabled { opacity:.42; background:none; cursor:default }
      .tsl-foot { display:flex; gap:8px; align-items:center; border-top:1px solid var(--codex-plus-task-line); padding-top:12px }
      .tsl-foot .tsl-meta { margin-right:auto }
      .tsl-info { text-align:center; padding:14px 0; color:var(--codex-plus-text-secondary) }
    `);
    document.head.append(style);
    const valid = id => typeof id === "string" && /^[a-zA-Z0-9_-]+$/.test(id);
    const title = s => s.title?.trim() || s.preview?.trim() || s.id;
    const read = key => {
      const ids = ctx.storage.get(key, []);
      return new Set(Array.isArray(ids) ? ids.filter(valid) : []);
    };
    function save(key, ids) {
      try {
        if (ids.size) ctx.storage.set(key, [...ids]);
        else ctx.storage.remove(key);
        void sync();
        return true;
      } catch {
        ctx.toast("关联保存失败，请检查本地存储空间。", { type: "error" });
        return false;
      }
    }
    function describe(row, s) {
      const text = title(s);
      const time = Number(s.updatedAt);
      const date = time ? new Date(time < 1e11 ? time * 1000 : time).toLocaleDateString() : "";
      const project = s.cwd?.split(/[\\/]/).filter(Boolean).pop();
      const meta = [project, date, s.id.slice(-7)].filter(Boolean).join("  ·  ");
      row.title = [text, s.cwd, s.id].filter(Boolean).join("\n");
      row.replaceChildren(el("span", "tsl-title", text), el("span", "tsl-meta", meta));
    }
    let picker;
    const automatic = aside => new Set(Array.from(aside.querySelectorAll(".codex-plus-task-detail-body > .codex-plus-task-runs [data-codex-task-thread]"), n => n.dataset.codexTaskThread));
    const taskKey = aside => {
      const dir = aside.closest(".codex-plus-task-page")?.querySelector(".codex-plus-task-dir")?.title;
      return dir && aside.dataset.taskId ? JSON.stringify([dir, aside.dataset.taskId]) : null;
    };


    // 与 1.0 共用原有的 [任务目录,任务编号] 键。每个实例只提交自己的关联。
    const pendingKey = key => "pending:" + key;
    let scope, syncing = false, again = false, states = {}, failed = false;
    const labels = { running: "运行中", finished: "已跑完", aborted: "已中断", idle: "未开始", unknown: "状态未知" };
    function badge(node, id) {
      const state = states[id];
      const label = failed ? "跟踪不可用" : labels[state] || "读取中";
      if (node.textContent !== label) node.textContent = label;
      node.dataset.tone = !failed && state === "running" ? "running" : !failed && state === "finished" ? "done" : "idle";
    }
    async function sync() {
      if (syncing) { again = true; return; }
      syncing = true;
      try {
        const keys = ctx.storage.keys();
        const board = document.querySelector(".codex-plus-task-page");
        if (!board && !keys.length) return;
        scope ||= await ctx.backend.call("scope");
        if (ctx.disposed) return;
        const links = {}, pending = {};
        for (const key of keys) {
          let tuple;
          const draft = key.startsWith("pending:");
          try { tuple = JSON.parse(draft ? key.slice(8) : key); } catch { continue; }
          if (Array.isArray(tuple) && tuple[0] === scope && /^[1-9]\d*$/.test(tuple[1])) {
            if (draft) {
              const entry = ctx.storage.get(key);
              if (entry?.token && Array.isArray(entry.before)) pending[tuple[1]] = entry;
            } else links[tuple[1]] = [...read(key)];
          }
        }
        if (!board && !Object.keys(links).length && !Object.keys(pending).length) return;
        const result = await ctx.backend.call("sync", { dir: scope, links, pending });
        if (ctx.disposed) return;
        states = result.states;
        for (const { id, token } of result.released || []) {
          const key = JSON.stringify([scope, id]);
          if (ctx.storage.get(pendingKey(key))?.token !== token) continue;
          ctx.storage.remove(pendingKey(key));
          if (detail && currentKey === key) showLinks(detail, key);
        }
        failed = false;
        // 面板本身每 5 秒也会读盘。状态变更后让原生的 reload 动作提前刷新。
        if (result.changed.length && board?.isConnected && !picker && !board.querySelector("input:focus, textarea:focus")) {
          const reload = button("", "");
          reload.hidden = true;
          reload.dataset.codexTaskAction = "reload";
          board.append(reload);
          reload.click();
          reload.remove();
        }
      } catch {
        if (ctx.disposed) return;
        if (!failed) ctx.toast("任务状态跟踪暂不可用，稍后自动重试。", { type: "error" });
        failed = true;
      } finally {
        syncing = false;
        if (!ctx.disposed) {
          for (const node of document.querySelectorAll(".tsl-state")) badge(node, node.dataset.threadId);
          if (again) { again = false; void sync(); }
        }
      }
    }

    // 不按标题猜测：同名会话、不同主机以及侧栏里的菜单按钮都可能同时存在。
    function sidebarTarget(id) {
      const rows = document.querySelectorAll(`[data-app-action-sidebar-thread-id="local:${id}"], [data-app-action-sidebar-thread-id="${id}"]`);
      for (const row of rows) {
        const host = row.dataset.appActionSidebarThreadHostId;
        if (host && host !== "local") continue;
        const selector = `button[data-interactive-row-button], a[data-interactive-row-link][href="/local/${id}"]`;
        const target = row.matches(selector) ? row : row.querySelector(selector);
        if (target?.getClientRects().length && !target.matches(':disabled,[aria-disabled=true]') &&
            !target.closest('[inert],[aria-hidden=true],[data-app-shell-active-page=false]')) return target;
      }
    }

    function activeThread() {
      // 同一窗口会保留后台标签页，优先核对当前页已挂载的会话。
      for (const marker of document.querySelectorAll("[data-above-composer-conversation-id]")) {
        if (marker.closest('[data-app-shell-active-page=false],[data-codex-inactive-chat-pane],[hidden],[inert],[aria-hidden=true]')) continue;
        const pane = marker.closest('[data-codex-composer-root],[data-app-shell-active-page=true]');
        if (pane?.getClientRects().length && marker.dataset.aboveComposerConversationId) {
          return marker.dataset.aboveComposerConversationId;
        }
      }
      return ctx.currentSessionId?.() || "";
    }

    // 旧会话可能不在侧栏。只使用本窗口当前工作区的内存路由，不打开系统深链。
    function workspaceRouter() {
      const root = document.querySelector('[data-app-shell-active-page=true]') || document.querySelector('[data-app-shell-workspace]');
      if (!root) return;
      const key = Object.keys(root).find(k => k.startsWith("__reactFiber$"));
      for (let fiber = root[key]; fiber; fiber = fiber.return) {
        const props = fiber.memoizedProps;
        const router = props?.value?.router ?? props?.router;
        if (typeof router?.navigate === "function" && router.state?.location) return router;
      }
    }

    let opening = 0;
    async function openLinked(event) {
      const button = event.currentTarget;
      const board = button.closest(".codex-plus-task-page");
      const id = button.dataset.codexTaskThread;
      event.preventDefault();
      event.stopPropagation();
      if (!board || !valid(id)) return;
      const request = ++opening;
      const before = activeThread();
      const path = "/local/" + id;
      const target = before !== id && sidebarTarget(id);
      const aside = button.closest("[data-codex-task-detail]");
      const key = taskKey(aside);
      const stillHere = () => !ctx.disposed && request === opening && aside.isConnected && taskKey(aside) === key;
      const message = () => {
        const current = activeThread();
        if (!stillHere() || (current && current !== before)) return;
        window.dispatchEvent(new MessageEvent("message", {
          data: { type: "navigate-to-route", path }, source: window, origin: window.location.origin,
        }));
      };
      const route = () => {
        const router = workspaceRouter();
        if (!router) return message();
        if (router.state.location.pathname === path || router.state.navigation?.location?.pathname === path) return;
        try { Promise.resolve(router.navigate(path)).catch(message); }
        catch { message(); }
      };
      if (target) target.click();
      else if (before !== id) route();
      for (let attempt = 0; attempt < 60; attempt++) {
        if (ctx.disposed || request !== opening || (board.isConnected && !stillHere())) return;
        const current = activeThread();
        if (current === id) {
          // 部分宿主会自行收起覆盖页；否则复用与新建草稿相同的页面清理机制。
          if (board.isConnected && window.__codexPlusPageLayoutTargets?.overlay === board) board.remove();
          return;
        }
        if (current && current !== before) return;
        // 侧栏可能还在渲染或已失效。只在用户仍停留在同一任务时补一次路由。
        if (target && attempt === 10 && stillHere()) route();
        await new Promise(resolve => setTimeout(resolve, 60));
      }
      if (!ctx.disposed && request === opening) {
        ctx.toast("未能打开关联会话，请从当前窗口的侧栏搜索该会话后重试。", { type: "warn" });
      }
    }

    function newChatButton() {
      const area = ":is(aside.app-shell-left-panel, nav[data-app-navigation-rail], [data-sidebar-navigation-root])";
      const candidates = [...document.querySelectorAll(area + " :is(button,a,[role=button])")].filter(node => {
        if (node.disabled || node.closest("[data-codex-plus-ext], [data-thread-id], [data-sidebar-thread-id], [data-app-action-sidebar-thread-id]")) return false;
        return [node.getAttribute("aria-label"), node.title, node.textContent].some(s =>
          /^(新聊天|新对话|新建聊天|新建对话|新会话|New chat|New thread|New conversation)(?:\s*(?:⌘|Ctrl|[（(]).*)?$/i.test(s?.trim()));
      });
      return candidates.find(n => n.getClientRects().length) || candidates[0];
    }

    function homeEditor() {
      const editors = document.querySelectorAll('[data-composer-placement="home"] :is([data-codex-composer][contenteditable=true], .ProseMirror[contenteditable=true], textarea:not([disabled]))');
      return [...editors].find(n => n.getClientRects().length &&
        !n.closest('[inert],[aria-hidden=true],[data-app-shell-active-page=false],[data-codex-inactive-chat-pane],.codex-plus-task-page'));
    }

    // 使用编辑器事务写入纯文本；不改其他会话或用户已经输入的草稿。
    function fillEmpty(editor, prompt) {
      editor.focus();
      if (editor instanceof HTMLTextAreaElement) {
        Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value").set.call(editor, prompt);
        editor.dispatchEvent(new Event("input", { bubbles: true }));
        return;
      }
      for (let host = editor; host; host = host.parentElement) {
        const key = Object.keys(host).find(k => k.startsWith("__reactFiber$"));
        if (!key) continue;
        for (let f = host[key]; f; f = f.return) {
          const c = f.memoizedProps?.composerController ?? f.memoizedProps?.editor;
          if (c?.view?.dom === editor && !c.view.isDestroyed && c.view.editable && !c.view.composing && c.insertTextAtSelection) {
            c.insertTextAtSelection(prompt);
            return;
          }
        }
        break;
      }
      if (document.activeElement === editor) document.execCommand("insertText", false, prompt);
    }

    async function openDraft(board, state) {
      const native = newChatButton();
      // 路由只选择首页和项目，检查现有草稿后才写入任务文本。
      const { prefillPrompt, ...navigation } = state;
      const route = () => window.dispatchEvent(new MessageEvent("message", {
        data: { type: "navigate-to-route", path: "/", state: navigation },
        source: window, origin: window.location.origin,
      }));
      // 旧版只切换了首页路由。无路由标记时，Codex++ 依靠原生侧栏点击关闭覆盖页。
      if (native) native.click();
      else route();
      const usedRoute = !native || "project" in state;
      let inserted = false;
      for (let attempt = 0; attempt < 60; attempt++) {
        await new Promise(resolve => setTimeout(resolve, 70));
        if (ctx.disposed) return false;
        if (native && usedRoute && attempt === 1) route();
        if (attempt < (usedRoute ? 4 : 2)) continue;
        const editor = homeEditor();
        if (!editor) continue;
        if (board.isConnected) {
          // 只有新聊天首页已挂载时才收起本次面板。宿主观察器负责运行完整的页面清理。
          if (window.__codexPlusPageLayoutTargets?.overlay !== board) continue;
          board.remove();
          continue;
        }
        if (getComputedStyle(editor).visibility !== "visible") continue;
        const value = editor instanceof HTMLTextAreaElement ? editor.value : editor.innerText;
        const normalize = text => text.replace(/\s+/g, " ").trim();
        if (normalize(value) === normalize(prefillPrompt)) {
          editor.focus();
          return true;
        }
        if (normalize(value)) {
          ctx.toast("新聊天中已有其他草稿，未覆盖。请先保存或清空后重试。", { type: "warn" });
          return false;
        }
        if (!inserted) {
          fillEmpty(editor, prefillPrompt);
          inserted = true;
        }
      }
      ctx.toast("未能确认新聊天草稿，任务状态未改动。请展开侧栏后重试。", { type: "error" });
      return false;
    }


    // 系统 codex:// 链接会跑到默认窗口。直接把草稿交给发起点击的渲染进程。
    let starting = false;
    async function startHere(event) {
      const start = event.target?.closest?.('.codex-plus-task-page [data-codex-task-action="start"]');
      if (!start) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      const aside = start.closest("[data-codex-task-detail]");
      if (starting || !aside || !aside.dataset.taskId) return;
      const id = aside.dataset.taskId;
      const board = aside.closest(".codex-plus-task-page");
      const key = taskKey(aside);
      if (!key) return ctx.toast("任务仍在加载，请稍后重试。", { type: "info" });
      const reviewFilter = board.querySelector('[data-codex-task-filter="in_review"][aria-current="true"]');
      const title = aside.querySelector('[data-codex-task-field="title"]')?.value.trim();
      const body = aside.querySelector('[data-codex-task-field="body"]')?.value.trim();
      const project = aside.querySelector('[data-codex-task-action="projectMenu"]');
      const root = project?.querySelector(".codex-plus-task-placeholder") ? null : project?.title;
      if (!title) return ctx.toast("请先填写任务标题。", { type: "error" });
      starting = true;
      start.disabled = true;
      try {
        const state = {
          codexAppMode: "codex",
          prefillComposerMode: "local",
          prefillPrompt: "[T-" + id + "] " + title + (body ? "\n\n" + body : ""),
          focusComposerNonce: Date.now(),
        };
        if (root) {
          const projectId = await ctx.backend.call("project", { root: root.replace(/[/\\]+$/, "") || root });
          if (ctx.disposed || !aside.isConnected || aside.dataset.taskId !== id) return;
          if (projectId) state.project = { type: "local", projectId };
          else {
            state.project = null;
            ctx.toast("当前窗口未找到唯一匹配的项目，发送前请选择：" + root, { type: "info" });
          }
        }
        const draft = await ctx.backend.call("prepare", { dir: JSON.parse(key)[0], id });
        if (ctx.disposed || !aside.isConnected || taskKey(aside) !== key) return;
        if (!await openDraft(board, state) || !draft) return;
        ctx.storage.set(pendingKey(key), draft);
        if (reviewFilter) {
          try { localStorage.setItem("codex-plus-task-board-filter", "in_progress"); } catch {}
        }
        await sync();
      } catch {
        ctx.toast("创建任务草稿或跟踪失败，请检查当前窗口的拓展和任务状态。", { type: "error" });
      } finally {
        starting = false;
        start.disabled = false;
      }
    }
    ctx.listen(window, "click", startHere, true);
    ctx.setInterval(sync, 3000);

    function choose(aside, key) {
      if (picker || key !== taskKey(aside)) return;
      const dialog = el("dialog", "tsl-dialog");
      const heading = el("div", "tsl-head", "关联已有会话 · T-" + aside.dataset.taskId + "  " + aside.querySelector('[data-codex-task-field="title"]').value);
      dialog.setAttribute("aria-label", heading.textContent);
      const search = el("label", "codex-plus-task-search");
      const input = el("input", "");
      input.placeholder = "模糊搜索名称、首条消息或路径，空格分词";
      input.setAttribute("aria-label", input.placeholder);
      input.autofocus = true;
      search.append(input);
      const list = el("div", "tsl-results");
      const pager = el("nav", "tsl-pager");
      pager.setAttribute("aria-label", "会话翻页");
      const summary = el("span", "tsl-meta");
      summary.setAttribute("aria-live", "polite");
      let current = 1, snapshot;
      const prev = button("codex-plus-task-select tsl-prev", "上一页", () => load(current - 1));
      const next = button("codex-plus-task-select tsl-next", "下一页", () => load(current + 1));
      pager.append(summary, prev, next);
      const footer = el("div", "tsl-foot");
      const status = el("span", "tsl-meta");
      status.setAttribute("aria-live", "polite");
      const pending = new Set();
      const existing = new Set([...automatic(aside), ...read(key)]);
      let serial = 0, timer;
      function close() {
        clearTimeout(timer);
        serial++;
        dialog.close();
        dialog.remove();
        picker = null;
      }
      picker = { key, close, dialog };
      const commit = button("codex-plus-task-primary", "关联", () => {
        if (taskKey(aside) !== key || !aside.isConnected) return close();
        const ids = read(key);
        const auto = automatic(aside);
        for (const id of pending) if (!auto.has(id)) ids.add(id);
        if (save(key, ids)) {
          close();
          showLinks(aside, key);
        }
      });
      function count() {
        status.textContent = pending.size ? "已选 " + pending.size + " 个会话" : "本地未归档会话 · 可多选";
        commit.disabled = !pending.size;
      }
      footer.append(status, button("codex-plus-task-primary tsl-cancel", "取消", close), commit);
      dialog.append(heading, search, list, pager, footer);
      dialog.oncancel = event => { event.preventDefault(); close(); };
      // 独立于面板：热重载时原面板可能更早在 window 捕获 Esc 和方向键。
      // 继承任务页主题，避免轮询重画详情时丢失搜索和选择。
      const theme = getComputedStyle(aside);
      for (const name of ["text", "text-secondary", "text-tertiary", "bg-elevated", "bg-primary", "bg-hover",
        "task-line", "task-line-strong", "task-accent", "task-selected", "task-tint"]) {
        const prop = "--codex-plus-" + name;
        dialog.style.setProperty(prop, theme.getPropertyValue(prop));
      }
      dialog.style.fontFamily = theme.fontFamily;
      document.body.append(dialog);
      dialog.showModal();
      count();
      async function load(number = 1) {
        const token = ++serial;
        prev.disabled = next.disabled = true;
        summary.textContent = "正在查找会话…";
        list.replaceChildren();
        list.scrollTop = 0;
        try {
          const query = input.value.trim();
          const page = await ctx.backend.call("search", { query, page: number, token: snapshot });
          if (token !== serial || !dialog.isConnected) return;
          current = page.page;
          snapshot = page.token;
          prev.disabled = current <= 1;
          next.disabled = current >= page.pages;
          summary.textContent = page.total ? "共 " + page.total + " 条 · 第 " + current + " / " + page.pages + " 页" : "共 0 条";
          for (const s of page.items) {
            if (!valid(s.id)) continue;
            const row = button("codex-plus-task-run tsl-choice", "");
            const mark = el("span", "");
            const info = el("span", "tsl-title");
            const note = el("span", "tsl-meta");
            row.disabled = existing.has(s.id);
            if (row.disabled) note.textContent = "已关联";
            describe(info, s);
            row.append(mark, info, note);
            const sync = () => {
              const checked = row.disabled || pending.has(s.id);
              mark.textContent = checked ? "✓" : "○";
              row.setAttribute("aria-pressed", String(checked && !row.disabled));
            };
            row.onclick = () => {
              if (pending.has(s.id)) pending.delete(s.id);
              else pending.add(s.id);
              sync();
              count();
            };
            sync();
            list.append(row);
          }
          if (!page.total) list.append(el("div", "tsl-info", "没有匹配的会话"));
        } catch {
          if (token !== serial || !dialog.isConnected) return;
          summary.textContent = "读取失败";
          list.replaceChildren(button("codex-plus-task-select", "点击重试", () => load(number)));
        }
      }
      // 部分中文输入法确认候选后只发 compositionend，没有额外的 input。
      input.oninput = event => {
        serial++;
        clearTimeout(timer);
        snapshot = undefined;
        prev.disabled = next.disabled = true;
        summary.textContent = "正在查找会话…";
        list.replaceChildren();
        if (!event.isComposing) timer = setTimeout(() => load(), 180);
      };
      input.addEventListener("compositionend", input.oninput);
      void load();
    }

    // 仅存 ID。重新选择任务时读取最新标题，避免把对话内容复制到拓展存储。
    let cache = new Map(), currentKey;
    async function showLinks(aside, key) {
      const group = aside.querySelector(".tsl-group");
      if (!group || key !== taskKey(aside)) return;
      group.replaceChildren();
      const draft = ctx.storage.get(pendingKey(key));
      if (draft?.token && !draft.cancel) {
        const waiting = el("div", "tsl-row tsl-waiting");
        waiting.append(el("span", "tsl-meta", "等待新会话发送"), button("tsl-remove", "取消等待", () => {
          if (ctx.storage.get(pendingKey(key))?.token !== draft.token) return;
          ctx.storage.set(pendingKey(key), { ...draft, cancel: true });
          void sync();
        }));
        group.append(waiting);
      }
      const auto = automatic(aside);
      const ids = [...read(key)].filter(id => !auto.has(id));
      if (!ids.length) return;
      const rows = el("div", "codex-plus-task-runs");
      group.append(el("span", "tsl-meta", "手动关联 · " + ids.length), rows);
      for (const id of ids) {
        if (!rows.isConnected) break;
        const row = el("div", "tsl-row");
        const open = button("codex-plus-task-run", "读取中…", openLinked);
        open.disabled = true;
        const unlink = button("tsl-remove", "解除", () => {
          if (taskKey(aside) !== key) return;
          const ids = read(key);
          ids.delete(id);
          if (save(key, ids)) showLinks(aside, key);
        });
        unlink.title = "只解除关联，保留原会话";
        row.append(open, unlink);
        const indicator = el("span", "codex-plus-task-run-badge tsl-state");
        indicator.dataset.threadId = id;
        badge(indicator, id);
        row.insertBefore(indicator, unlink);
        rows.append(row);
        try {
          if (!cache.has(id)) cache.set(id, ctx.backend.call("session", { id }));
          const session = await cache.get(id);
          if (!rows.isConnected) break;
          if (!session || session.id !== id) {
            open.textContent = "会话已不可用 · " + id.slice(-7);
            continue;
          }
          describe(open, session);
          unlink.setAttribute("aria-label", "解除关联：" + title(session));
          open.dataset.codexTaskThread = id;
          open.disabled = false;
        } catch {
          cache.delete(id);
          open.textContent = "会话读取失败 · " + id.slice(-7);
        }
      }
    }

    // 内置页的 DOM 变化会被全局扫描忽略。只监听页面挂载和详情整块替换。
    let workspace, detail;
    function update() {
      const key = detail && taskKey(detail);
      if (picker && (picker.key !== key || !picker.dialog.isConnected)) picker.close();
      if (key !== currentKey) {
        currentKey = key;
        cache = new Map();
      }
      if (!key) return;
      const start = detail.querySelector('[data-codex-task-action="start"]');
      if (!start || detail.querySelector(".tsl-link")) return;
      const aside = detail;
      const link = button("codex-plus-task-primary tsl-link", "关联已有会话", () => choose(aside, key));
      const hint = start.parentElement.querySelector(".codex-plus-task-start-hint");
      if (hint && aside.querySelector('[data-codex-task-action="statusMenu"]')?.textContent.includes("待验收")) {
        hint.textContent = "新草稿填好后回到「进行中」，全部会话跑完后再验收";
      }
      start.after(link);
      start.parentElement.after(el("div", "tsl-group"));
      showLinks(aside, key);
      void sync();
    }
    const redraw = new MutationObserver(update);
    const mounted = new MutationObserver(connect);
    function connect() {
      const root = document.querySelector("[data-app-shell-workspace]") || document.body;
      if (workspace !== root) {
        mounted.disconnect();
        workspace = root;
        mounted.observe(root, { childList: true });
        if (root !== document.body) mounted.observe(document.body, { childList: true });
      }
      const aside = document.querySelector(".codex-plus-task-page [data-codex-task-detail]");
      if (aside === detail) return;
      redraw.disconnect();
      detail = aside;
      if (detail) redraw.observe(detail, { childList: true });
      update();
    }
    ctx.onScan(connect);
    ctx.listen(window, "storage", event => {
      if (currentKey && detail && event.key?.endsWith(currentKey)) showLinks(detail, currentKey);
    });
    ctx.listen(window, "keydown", event => {
      if (!picker?.dialog.contains(event.target)) return;
      event.stopImmediatePropagation();
      if (event.key === "Escape" && !event.isComposing) {
        event.preventDefault();
        picker.close();
      }
    }, true);
    ctx.on("dispose", () => {
      mounted.disconnect();
      redraw.disconnect();
      picker?.close();
      document.querySelectorAll(".tsl-link, .tsl-group").forEach(node => node.remove());
      style.remove();
    });
    connect();
    if (!currentKey) void sync();
  },
});
