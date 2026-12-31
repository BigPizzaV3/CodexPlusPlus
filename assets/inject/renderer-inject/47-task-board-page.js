  /**
   * Codex 左侧图标栏的「任务面板」：记下要做什么，看清每件事走到了哪一步。
   *
   * 三栏布局（像 macOS 邮件 / 提醒事项）：左边状态侧栏带计数，中间是当前分类的任务列表，右边是详情。
   * 改状态：详情里的状态菜单，或者把列表里的任务拖到侧栏的某个状态上。
   *
   * 分工：
   *   - 存储在 core `task_board`：每个任务一个 Markdown 文件（<状态目录>/tasks/N.md），编号对外写作 T-N。
   *     本页经 bridge 路由 `/task-board` `{ action, ...args }` 调用，写操作返回整个面板。
   *   - 路由不在拓展白名单里（能新建、改、删任务文件）。
   *   - 任务文件可能被编辑器或 Agent 直接改：页面开着时定时重读，有变化才重画。
   *   - 「在 Codex 中开始」由 core 准备草稿，在发起操作的窗口打开：新对话预填 `[T-N] 标题`，用户自己发送。
   *     core 按手动关联和首条消息里的 `[T-N]` 把对话认回任务（返回里的 runs），并按对话进展推状态：
   *     开始跑 → 进行中，跑完 → 待验收。点对话行跳到那条对话。
   *
   * 页面 DOM 每次打开重建，状态只放在 codexPlusTaskBoardState 里（见 01-registry 的生命周期约定）。
   * 只重画变化的区域（侧栏 / 列表 / 详情 / 状态栏），搜索框和正在编辑的输入框不被打断。
   */
  const codexPlusTaskStatuses = [
    { id: "backlog", label: "收集", hint: "刚记下，还没决定要不要做" },
    { id: "todo", label: "待办", hint: "要做，还没开始" },
    { id: "in_progress", label: "进行中", hint: "正在做" },
    { id: "in_review", label: "待验收", hint: "做完了，等你确认" },
    { id: "blocked", label: "卡住", hint: "暂时没法继续" },
    { id: "done", label: "完成", hint: "已确认完成" },
    { id: "cancelled", label: "已取消", hint: "不做了，记录保留" },
  ];
  /** 侧栏最上面的汇总分类：除完成、已取消以外的全部任务，按状态分组。 */
  const codexPlusTaskOpenFilter = { id: "open", label: "未了结", hint: "除完成和已取消以外的全部任务" };
  /** 列表先画这么多条（「完成」会越积越多），其余点「显示全部」。 */
  const codexPlusTaskListLimit = 200;
  const codexPlusTaskDragType = "application/x-codex-plus-task";
  const codexPlusTaskBoardState = {
    data: null,
    error: "",
    query: "",
    // 侧栏选中的分类：open 或某个状态 id。
    filter: "open",
    selectedId: null,
    // 详情里的状态菜单、项目菜单是否展开。
    statusMenu: false,
    projectMenu: false,
    showAll: false,
    quickDrafts: new Map(),
    refocusQuickAdd: null,
    // 鼠标按下期间不重画：失焦保存触发的重画会把正要点的按钮换掉，这一下点击就丢了。
    pointerDown: false,
    renderPending: false,
    lastWrite: null,
    lastWriteId: null,
    fieldInputs: new WeakMap(),
    drafts: new Map(),
    revealId: null,
    picker: null,
    navigation: 0,
    starting: false,
    polling: false,
    pollTimer: null,
    mount: 0,
    readVersion: 0,
    writeVersion: 0,
    onFocus: null,
    onRelease: null,
  };

  /** 页面里用到的小图标（线框，跟随文字颜色）。 */
  const codexPlusTaskIcon = (paths, extra = "") => `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"${extra}>${paths}</svg>`;
  const codexPlusTaskIcons = {
    search: codexPlusTaskIcon('<circle cx="11" cy="11" r="6.5"/><path d="m20 20-4.2-4.2"/>'),
    plus: codexPlusTaskIcon('<path d="M12 5v14M5 12h14"/>'),
    tray: codexPlusTaskIcon('<path d="M4 13.5 6.2 5.8A1.5 1.5 0 0 1 7.6 4.8h8.8a1.5 1.5 0 0 1 1.4 1L20 13.5V18a1.5 1.5 0 0 1-1.5 1.5h-13A1.5 1.5 0 0 1 4 18z"/><path d="M4 13.5h4.5l1.5 2.5h4l1.5-2.5H20"/>'),
    folder: codexPlusTaskIcon('<path d="M3.5 7.5a2 2 0 0 1 2-2h3.6l2 2.2h7.4a2 2 0 0 1 2 2v7.8a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2z"/>'),
    check: codexPlusTaskIcon('<rect x="4" y="4" width="16" height="16" rx="3.5"/><path d="m8.5 12.2 2.4 2.4 4.8-5"/>'),
    play: codexPlusTaskIcon('<path d="M8 5.5v13l10.5-6.5z"/>', ' data-fill="true"'),
    chevron: codexPlusTaskIcon('<path d="m7 10 5 5 5-5"/>'),
    trash: codexPlusTaskIcon('<path d="M4 7h16M9.5 7V4.5h5V7M6.5 7l.9 12.5h9.2l.9-12.5"/>'),
    close: codexPlusTaskIcon('<path d="M6 6l12 12M18 6 6 18"/>'),
    chat: codexPlusTaskIcon('<path d="M5 5.5h14a1.5 1.5 0 0 1 1.5 1.5v8.5A1.5 1.5 0 0 1 19 17h-8l-4.5 3.5V17H5a1.5 1.5 0 0 1-1.5-1.5V7A1.5 1.5 0 0 1 5 5.5z"/>'),
    note: codexPlusTaskIcon('<rect x="5" y="3.5" width="14" height="17" rx="2"/><path d="M8.5 8h7M8.5 12h7M8.5 16h4"/>'),
  };

  const codexPlusTaskKey = (id) => `T-${id}`;
  const codexPlusTaskStatusLabel = (status) => codexPlusTaskStatuses.find((entry) => entry.id === status)?.label || status;
  const codexPlusTaskIsOpen = (task) => task.status !== "done" && task.status !== "cancelled";

  function codexPlusTaskProjectName(project) {
    if (!project) return "";
    const parts = String(project).split(/[\\/]+/).filter(Boolean);
    return parts[parts.length - 1] || String(project);
  }

  function codexPlusTaskAgo(ms) {
    const diff = Math.max(0, Date.now() - Number(ms || 0));
    if (diff < 60_000) return "刚刚";
    if (diff < 3_600_000) return `${Math.floor(diff / 60_000)} 分钟前`;
    if (diff < 86_400_000) return `${Math.floor(diff / 3_600_000)} 小时前`;
    if (diff < 30 * 86_400_000) return `${Math.floor(diff / 86_400_000)} 天前`;
    return new Date(Number(ms)).toLocaleDateString();
  }

  const codexPlusTaskFullTime = (ms) => new Date(Number(ms || 0)).toLocaleString();

  /** 搜索：编号（T-12 / 12）、标题、正文、项目，忽略大小写，空格分开的词都要命中。 */
  function codexPlusTaskMatches(task, query) {
    const words = String(query || "").trim().toLowerCase().split(/\s+/).filter(Boolean);
    if (!words.length) return true;
    const haystack = [codexPlusTaskKey(task.id), String(task.id), task.title, task.body, task.project || ""].join("\n").toLowerCase();
    return words.every((word) => haystack.includes(word));
  }

  /** 列表里的正文摘要：去掉 Markdown 标记，几行拼成一句。 */
  function codexPlusTaskExcerpt(body) {
    return String(body || "")
      .split(/\r?\n/)
      .map((line) => line
        .replace(/^\s*(?:#{1,6}\s+|>\s?|[-*+]\s+(?:\[[ xX]\]\s+)?|\d+[.)]\s+)/, "")
        .replace(/!?\[([^\]]*)\]\([^)]*\)/g, "$1")
        .replace(/[*_`~]+/g, "")
        .trim())
      .filter(Boolean)
      .join(" ")
      .slice(0, 200);
  }

  /** 正文里 `- [ ]` / `- [x]` 清单的完成数。 */
  function codexPlusTaskChecklist(body) {
    const items = String(body || "").match(/^[ \t]*[-*+][ \t]+\[[ xX]\]/gm) || [];
    return { done: items.filter((item) => /\[[xX]\]$/.test(item)).length, total: items.length };
  }

  /** 按状态分组；每组里最近改过状态的在前（刚改过来的在最上面）。 */
  function codexPlusTaskGroups(tasks) {
    const groups = Object.fromEntries(codexPlusTaskStatuses.map((entry) => [entry.id, []]));
    for (const task of tasks) (groups[task.status] || groups.backlog).push(task);
    for (const list of Object.values(groups)) list.sort((a, b) => (b.statusAt - a.statusAt) || (b.id - a.id));
    return groups;
  }

  /**
   * 某个分类下、命中搜索的任务，按列表显示顺序排好：`[{ status, tasks }]`，空组不出现。
   * 「未了结」按状态分组（收集 → 卡住）；单个状态只有一组。
   */
  function codexPlusTaskSections(tasks, filter, query) {
    const groups = codexPlusTaskGroups(tasks.filter((task) => codexPlusTaskMatches(task, query)));
    const statuses = filter === "open"
      ? codexPlusTaskStatuses.filter((entry) => entry.id !== "done" && entry.id !== "cancelled")
      : codexPlusTaskStatuses.filter((entry) => entry.id === filter);
    return statuses.map((entry) => ({ status: entry.id, tasks: groups[entry.id] })).filter((section) => section.tasks.length);
  }

  const codexPlusTasks = () => (Array.isArray(codexPlusTaskBoardState.data?.tasks) ? codexPlusTaskBoardState.data.tasks : []);
  const codexPlusTaskFilterEntry = (filter) => (filter === "open" ? codexPlusTaskOpenFilter : codexPlusTaskStatuses.find((entry) => entry.id === filter)) || codexPlusTaskOpenFilter;
  /** 当前列表里按显示顺序排的任务（键盘上下切换用）。 */
  const codexPlusTaskVisible = () => {
    const state = codexPlusTaskBoardState;
    const all = codexPlusTaskSections(codexPlusTasks(), state.filter, state.query).flatMap((section) => section.tasks);
    return state.showAll ? all : all.slice(0, codexPlusTaskListLimit);
  };
  const codexPlusTaskRunStates = {
    running: { label: "运行中", tone: "running" },
    finished: { label: "已跑完", tone: "done" },
    aborted: { label: "已中断", tone: "warn" },
    failed: { label: "失败", tone: "warn" },
    unverified: { label: "无法确认会话", tone: "warn" },
    idle: { label: "未开始", tone: "idle" },
  };

  /** 认回这个任务的 Codex 对话，最近有动静的在前。 */
  function codexPlusTaskRunsFor(id, runs = codexPlusTaskBoardState.data?.runs) {
    const list = Array.isArray(runs) ? runs.filter((run) => run.taskId === id) : [];
    const at = (run) => Math.max(Number(run.finishedAt || 0), Number(run.startedAt || 0), Number(run.updatedAt || 0));
    return list.sort((a, b) => at(b) - at(a));
  }

  /** 用当前窗口的原生入口打开；收起侧栏或目标不可见时，发同窗口路由消息。 */
  async function codexPlusTaskOpenThread(threadId, page) {
    if (!threadId || !/^[a-zA-Z0-9_-]+$/.test(threadId)) return;
    const state = codexPlusTaskBoardState;
    const taskId = state.selectedId;
    const request = ++state.navigation;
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
      return codexPlusCurrentSessionId();
    }
    const before = activeThread();
    const route = () => window.dispatchEvent(new MessageEvent("message", {
      data: { type: "navigate-to-route", path: `/local/${threadId}` },
      source: window, origin: window.location.origin,
    }));
    const target = sidebarTarget(threadId);
    if (before !== threadId) {
      if (target) target.click();
      else route();
    }
    for (let attempt = 0; attempt < 60; attempt++) {
      if (state.navigation !== request || !page.isConnected || taskId !== state.selectedId) return;
      const current = activeThread();
      if (current === threadId) {
        closeCodexPlusPage();
        return;
      }
      if (current && current !== before) return;
      if (target && attempt === 10) route();
      await new Promise(resolve => setTimeout(resolve, 60));
    }
    if (page.isConnected) showToast("未能打开关联会话，请从当前窗口的侧栏搜索该会话后重试。", { type: "warn" });
  }

  async function codexPlusTaskStartHere(task, page) {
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
      const visible = [...editors].filter(n => n.getClientRects().length &&
        !n.closest('[inert],[aria-hidden=true],[data-app-shell-active-page=false],[data-codex-inactive-chat-pane],.codex-plus-task-page'));
      return visible.length === 1 ? visible[0] : null;
    }
    // 导航消息里的 project 只是请求。以当前首页输入框实际绑定的本机项目和工作目录为准。
    function projectMatches(editor, draft) {
      if (!draft.project) return true;
      const root = editor.closest('[data-composer-placement="home"]');
      if (!root) return false;
      const owner = matches => typeof codexPlusReactOwnerProps === "function" ? codexPlusReactOwnerProps(root, 24, matches) : null;
      const props = owner(p => typeof p.cwd === "string" || Array.isArray(p.workspaceRoots));
      const selected = owner(p => p.projectId || p.projectAssignment?.projectId || p.project?.projectId);
      const assignment = selected?.projectAssignment || selected?.project;
      const hosts = [root.dataset.composerHostId, root.dataset.hostId, props?.executionHostId, props?.hostId,
        selected?.executionHostId, selected?.hostId, assignment?.projectKind, assignment?.type].filter(Boolean);
      if (!hosts.length || hosts.some(host => host !== "local") || props?.workspaceKind === "projectless") return false;
      const ids = [root.dataset.composerProjectId, props?.projectId, selected?.projectId, assignment?.projectId].filter(Boolean);
      if (draft.projectId && (!ids.length || ids.some(id => id !== draft.projectId))) return false;
      const paths = [root.dataset.composerCwd, props?.cwd, selected?.cwd].filter(Boolean);
      const roots = Array.isArray(props?.workspaceRoots) ? props.workspaceRoots : [];
      if (roots.length && !roots.some(path => sameWorkspacePath(path, draft.project))) return false;
      if (!paths.length && roots.length === 1) paths.push(roots[0]);
      return paths.length > 0 && paths.every(path => sameWorkspacePath(path, draft.project));
    }
    const state = codexPlusTaskBoardState;
    const write = state.lastWrite;
    const version = state.writeVersion;
    const changed = () => write !== state.lastWrite || version !== state.writeVersion || codexPlusTaskUnsaved(task.id);
    const draft = await codexPlusTaskRequest("prepareDraft", { id: task.id });
    if (!page.isConnected || state.selectedId !== task.id || changed()) return;
    const before = codexPlusTaskRunsFor(task.id).map(run => run.threadId);
    const navigation = { codexAppMode: "codex", prefillComposerMode: "local", focusComposerNonce: Date.now() };
    if (draft.project) {
      navigation.project = draft.projectId ? { type: "local", projectId: draft.projectId } : null;
    }
    const reviewFilter = state.filter === "in_review";
    const route = () => window.dispatchEvent(new MessageEvent("message", {
      data: { type: "navigate-to-route", path: "/", state: navigation },
      source: window, origin: window.location.origin,
    }));
    const native = newChatButton();
    if (native) native.click();
    else route();
    const normalize = text => text.replace(/\r\n?/g, "\n").replace(/\u00a0/g, " ").trim();
    const editorText = editor => normalize(editor instanceof HTMLTextAreaElement ? editor.value : editor.innerText);
    let inserted = false;
    let waitingForProject = false;
    for (let attempt = 0; attempt < 60; attempt++) {
      await new Promise(resolve => setTimeout(resolve, 70));
      if (changed() || (document.querySelector(".codex-plus-task-page") && !page.isConnected)) return;
      if (native && draft.project && attempt === 1) route();
      if (attempt < (draft.project ? 4 : 2)) continue;
      const editor = homeEditor();
      if (!editor) continue;
      if (page.isConnected) {
        if (state.selectedId !== task.id) return;
        closeCodexPlusPage();
        continue;
      }
      if (getComputedStyle(editor).visibility !== "visible") continue;
      waitingForProject = !projectMatches(editor, draft);
      if (waitingForProject) continue;
      const value = editorText(editor);
      if (value && value !== normalize(draft.prompt)) {
        showToast("新聊天中已有其他草稿，未覆盖。请先保存或清空后重试。", { type: "warn" });
        return;
      }
      // 聚焦会同步切换原生项目或重新挂载编辑器。插入和确认前都再核对一次。
      editor.focus();
      if (homeEditor() !== editor || (document.activeElement && document.activeElement !== editor)
          || !projectMatches(editor, draft) || editorText(editor) !== value || changed()) continue;
      if (value) {
        if (["in_progress", "in_review"].includes(draft.statusFrom)) {
          const data = await codexPlusTaskRequest("draftReady", {
            id: task.id, statusAt: draft.statusAt, project: draft.project, updatedAt: draft.updatedAt, before,
          });
          if (reviewFilter && data.tasks.some(t => t.id === task.id && t.status === "in_progress")) {
            try { localStorage.setItem("codex-plus-task-board-filter", "in_progress"); } catch {}
          }
        }
        return;
      }
      if (!inserted) {
        codexPlusInsertComposerText(editor, draft.prompt);
        inserted = true;
      }
    }
    if (waitingForProject) {
      showToast("未能确认新聊天的工作目录，请先选择项目再重试：" + draft.project, { type: "warn" });
      return;
    }
    showToast("未能确认新聊天草稿，任务状态未改动。请展开侧栏后重试。", { type: "warn" });
  }

  function codexPlusTaskChooseThreads(task, page) {
    const state = codexPlusTaskBoardState;
    if (state.picker || !page.isConnected || task.id !== state.selectedId) return;
    const el = (tag, cls, text) => {
      const node = document.createElement(tag);
      markCodexPlusExtensionNode(node, "builtin-task-board");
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
    const valid = id => typeof id === "string" && /^[a-zA-Z0-9_-]+$/.test(id);
    const title = s => s.title?.trim() || s.preview?.trim() || s.id;
    function describe(row, s) {
      const text = title(s);
      const time = Number(s.updatedAt);
      const date = time ? new Date(time < 1e11 ? time * 1000 : time).toLocaleDateString() : "";
      const project = s.cwd?.split(/[\\/]/).filter(Boolean).pop();
      const meta = [project, date, s.id.slice(-7)].filter(Boolean).join("  ·  ");
      row.title = [text, s.cwd, s.id].filter(Boolean).join("\n");
      row.replaceChildren(el("span", "codex-plus-task-link-title", text), el("span", "codex-plus-task-link-meta", meta));
    }
    const dialog = el("dialog", "codex-plus-task-link-dialog");
    const heading = el("div", "codex-plus-task-link-head", "关联已有会话 · T-" + task.id + "  " + task.title);
    dialog.setAttribute("aria-label", heading.textContent);
    const search = el("label", "codex-plus-task-search");
    const input = el("input", "");
    input.placeholder = "模糊搜索名称、首条消息或路径，空格分词";
    input.setAttribute("aria-label", input.placeholder);
    input.autofocus = true;
    input.maxLength = 256;
    search.append(input);
    const list = el("div", "codex-plus-task-link-results");
    const pager = el("nav", "codex-plus-task-link-pager");
    pager.setAttribute("aria-label", "会话翻页");
    const summary = el("span", "codex-plus-task-link-meta");
    summary.setAttribute("aria-live", "polite");
    let current = 1, snapshot;
    const prev = button("codex-plus-task-select codex-plus-task-link-prev", "上一页", () => load(current - 1));
    const next = button("codex-plus-task-select codex-plus-task-link-next", "下一页", () => load(current + 1));
    pager.append(summary, prev, next);
    const footer = el("div", "codex-plus-task-link-foot");
    const status = el("span", "codex-plus-task-link-meta");
    status.setAttribute("aria-live", "polite");
    const pending = new Set();
    const existing = new Set(codexPlusTaskRunsFor(task.id).map(run => run.threadId));
    let serial = 0, timer;
    function close() {
      clearTimeout(timer);
      serial++;
      dialog.close();
      dialog.remove();
      state.picker = null;
      page.querySelector('[data-codex-task-action="link"]')?.focus({ preventScroll: true });
    }
    state.picker = { dialog, close };
    const commit = button("codex-plus-task-primary", "关联", async () => {
      if (state.selectedId !== task.id || !page.isConnected) return close();
      commit.disabled = true;
      await state.lastWrite;
      if (!dialog.isConnected || state.selectedId !== task.id) return;
      const result = await codexPlusTaskRun("linkThreads", { id: task.id, threadIds: [...pending] });
      if (!dialog.isConnected) return;
      if (result) close();
      else {
        status.textContent = state.error;
        commit.disabled = false;
      }
    });
    function count() {
      status.textContent = pending.size ? "已选 " + pending.size + " 个会话" : "本地未归档会话 · 可多选";
      commit.disabled = !pending.size;
    }
    footer.append(status, button("codex-plus-task-primary codex-plus-task-link-cancel", "取消", close), commit);
    dialog.append(heading, search, list, pager, footer);
    dialog.oncancel = event => { event.preventDefault(); close(); };
    page.querySelector("[data-codex-task-shell]").append(dialog);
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
        const page = await codexPlusTaskRequest("searchThreads", { query, page: number, token: snapshot });
        if (token !== serial || !dialog.isConnected) return;
        snapshot = page.token;
        current = page.page;
        prev.disabled = current <= 1;
        next.disabled = current >= page.pages;
        summary.textContent = page.total ? "共 " + page.total + " 条 · 第 " + current + " / " + page.pages + " 页" : "共 0 条";
        for (const s of page.items) {
          if (!valid(s.id)) continue;
          const row = button("codex-plus-task-run codex-plus-task-link-choice", "");
          const mark = el("span", "");
          const info = el("span", "codex-plus-task-link-title");
          const note = el("span", "codex-plus-task-link-meta");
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
        if (!page.total) list.append(el("div", "codex-plus-task-link-info", "没有匹配的会话"));
      } catch {
        if (token !== serial || !dialog.isConnected) return;
        summary.textContent = "读取失败";
        list.replaceChildren(button("codex-plus-task-select", "点击重试", () => load(number)));
      }
    }
    // 部分中文输入法确认候选后只发 compositionend，没有额外的 input。
    input.oninput = event => {
      serial++;
      snapshot = undefined;
      clearTimeout(timer);
      prev.disabled = next.disabled = true;
      summary.textContent = "正在查找会话…";
      list.replaceChildren();
      if (!event.isComposing) timer = setTimeout(() => load(), 180);
    };
    input.addEventListener("compositionend", input.oninput);
    void load();
  }

  async function codexPlusTaskRequest(action, args = {}) {
    const result = await postJson("/task-board", { action, ...args });
    if (result?.status !== "ok") throw new Error(result?.message || "任务面板操作失败");
    return result;
  }

  // 开页、手动刷新、失败重读和轮询共享顺序。已排队的编辑和已确认的写入都会使旧快照失效。
  function codexPlusTaskBeginRead() {
    const state = codexPlusTaskBoardState;
    const { mount, writeVersion, lastWrite } = state;
    const version = ++state.readVersion;
    return () => mount === state.mount && version === state.readVersion
      && writeVersion === state.writeVersion && lastWrite === state.lastWrite;
  }

  /** 执行一个动作并刷新；失败时显示原因并重读一次，免得本地乐观改动和文件对不上。 */
  async function codexPlusTaskRun(action, args = {}) {
    const state = codexPlusTaskBoardState;
    const mount = state.mount;
    const reading = action === "list";
    const write = reading ? null : ++state.writeVersion;
    const current = reading ? codexPlusTaskBeginRead() : () => mount === state.mount && write === state.writeVersion;
    let refresh = false;
    try {
      const data = await codexPlusTaskRequest(action, args);
      if (!current()) {
        // 迟到的写回执仍归原调用方；当前页面只采纳重新读取的磁盘状态。
        if (!reading && state.pollTimer) void codexPlusTaskPoll();
        return reading ? null : data;
      }
      if (!reading) state.readVersion++;
      state.data = data;
      state.error = "";
      refresh = true;
      return data;
    } catch (error) {
      if (!current()) return null;
      state.error = error?.message || String(error);
      const valid = codexPlusTaskBeginRead();
      try {
        const data = await codexPlusTaskRequest("list");
        if (valid()) state.data = data;
      } catch {}
      refresh = valid();
      return null;
    } finally {
      // 编辑和新建还要推进各自草稿的保存基线，完成后统一重画。
      if (refresh && action !== "update" && action !== "create") renderCodexPlusTaskBoard();
    }
  }

  // ---------- 渲染 ----------

  /** 左侧栏：「未了结」汇总 + 七个状态，各带计数；状态项也是拖放目标。 */
  function renderCodexPlusTaskSidebar() {
    const nav = document.querySelector("[data-codex-task-sidebar]");
    if (!nav) return;
    const state = codexPlusTaskBoardState;
    const tasks = codexPlusTasks();
    const count = (status) => tasks.filter((task) => task.status === status).length;
    const item = (entry, icon, total, drop) => `<button type="button" class="codex-plus-task-nav" data-codex-task-filter="${entry.id}"${drop ? ` data-codex-task-drop="${entry.id}"` : ""} aria-current="${String(state.filter === entry.id)}" title="${escapeHtml(entry.hint)}">
        ${icon}<span class="codex-plus-task-nav-label">${escapeHtml(entry.label)}</span><span class="codex-plus-task-nav-count">${total || ""}</span></button>`;
    nav.innerHTML = `<div class="codex-plus-task-sidebar-title">任务</div>
      ${item(codexPlusTaskOpenFilter, codexPlusTaskIcons.tray, tasks.filter(codexPlusTaskIsOpen).length, false)}
      <div class="codex-plus-task-sidebar-section">状态</div>
      ${codexPlusTaskStatuses.map((entry) => item(entry, `<span class="codex-plus-task-dot" data-status="${entry.id}"></span>`, count(entry.id), true)).join("")}
      <p class="codex-plus-task-sidebar-tip">把任务拖到状态上即可改状态</p>`;
  }

  /** 列表行：第一行标题和时间，第二行编号、项目、清单、对话，有正文时第三行是摘要。 */
  function codexPlusTaskRow(task) {
    const selected = task.id === codexPlusTaskBoardState.selectedId;
    const runs = codexPlusTaskRunsFor(task.id);
    const running = runs.filter((run) => run.state === "running").length;
    const checklist = codexPlusTaskChecklist(task.body);
    const excerpt = codexPlusTaskExcerpt(task.body);
    const meta = [
      `<code>${codexPlusTaskKey(task.id)}</code>`,
      `<span data-queue-status="${task.id}"></span>`,
      task.project ? `<span class="codex-plus-task-meta-item" title="${escapeHtml(task.project)}">${codexPlusTaskIcons.folder}<span>${escapeHtml(codexPlusTaskProjectName(task.project))}</span></span>` : "",
      checklist.total ? `<span class="codex-plus-task-meta-item" data-complete="${String(checklist.done === checklist.total)}" title="清单完成 ${checklist.done} / ${checklist.total}">${codexPlusTaskIcons.check}<span>${checklist.done}/${checklist.total}</span></span>` : "",
      running
        ? `<span class="codex-plus-task-meta-item" data-tone="running" title="${running} 个 Codex 对话正在跑"><i aria-hidden="true"></i><span>运行中</span></span>`
        : runs.length ? `<span class="codex-plus-task-meta-item" title="${runs.length} 个 Codex 对话">${codexPlusTaskIcons.chat}<span>${runs.length}</span></span>` : "",
    ].filter(Boolean).join("");
    return `<button type="button" class="codex-plus-task-row" draggable="true" data-codex-task-open="${task.id}" data-selected="${String(selected)}" data-status="${escapeHtml(task.status)}">
      <span class="codex-plus-task-dot" data-status="${escapeHtml(task.status)}" title="${escapeHtml(codexPlusTaskStatusLabel(task.status))}"></span>
      <span class="codex-plus-task-row-title">${escapeHtml(task.title)}</span>
      <span class="codex-plus-task-row-time" title="进入「${escapeHtml(codexPlusTaskStatusLabel(task.status))}」：${escapeHtml(codexPlusTaskFullTime(task.statusAt))}">${codexPlusTaskAgo(task.statusAt)}</span>
      <span class="codex-plus-task-row-meta">${meta}</span>
      ${excerpt ? `<span class="codex-plus-task-row-excerpt">${escapeHtml(excerpt)}</span>` : ""}
    </button>`;
  }

  function renderCodexPlusTaskMain() {
    const main = document.querySelector("[data-codex-task-main]");
    if (!main) return;
    const state = codexPlusTaskBoardState;
    const entry = codexPlusTaskFilterEntry(state.filter);
    const heading = document.querySelector("[data-codex-task-heading]");
    if (heading) heading.textContent = entry.label;
    if (!state.data) {
      main.innerHTML = `<div class="codex-plus-task-empty">${state.error ? '<button type="button" class="codex-plus-task-plain-button" data-codex-task-action="reload">重试</button>' : "正在读取…"}</div>`;
      return;
    }
    const sections = codexPlusTaskSections(codexPlusTasks(), state.filter, state.query);
    const total = sections.reduce((sum, section) => sum + section.tasks.length, 0);
    const countNode = document.querySelector("[data-codex-task-list-count]");
    if (countNode) countNode.textContent = total ? `${total} 个${state.query.trim() ? "匹配" : ""}` : "";
    // 快速新建只在能「新建到这里」的分类出现：未了结（进收集）和未了结的各状态。
    const target = state.filter === "open" ? "backlog" : state.filter;
    const canAdd = target !== "done" && target !== "cancelled";
    const quickAdd = canAdd ? `<label class="codex-plus-task-quick-add">${codexPlusTaskIcons.plus}
        <input type="text" data-codex-task-quick-add="${target}" placeholder="新建任务到「${escapeHtml(codexPlusTaskStatusLabel(target))}」，回车保存" title="回车保存；⌘/Ctrl+回车保存并打开详情" aria-label="新建任务"></label>` : "";
    let budget = state.showAll ? Infinity : codexPlusTaskListLimit;
    const body = sections.map((section) => {
      const shown = section.tasks.slice(0, Math.max(0, budget));
      budget -= shown.length;
      if (!shown.length) return "";
      const header = state.filter === "open"
        ? `<header class="codex-plus-task-group-head"><span class="codex-plus-task-dot" data-status="${section.status}"></span><span>${escapeHtml(codexPlusTaskStatusLabel(section.status))}</span><span class="codex-plus-task-count">${section.tasks.length}</span></header>`
        : "";
      return `<section class="codex-plus-task-group">${header}${shown.map(codexPlusTaskRow).join("")}</section>`;
    }).join("");
    const more = !state.showAll && total > codexPlusTaskListLimit
      ? `<button type="button" class="codex-plus-task-plain-button codex-plus-task-more" data-codex-task-action="showAll">显示全部 ${total} 个</button>` : "";
    const empty = state.query.trim()
      ? `<div class="codex-plus-task-empty">${codexPlusTaskIcons.search}<strong>没有匹配的任务</strong><span>换个关键词试试，编号写 T-12 或 12 都行。</span></div>`
      : `<div class="codex-plus-task-empty">${codexPlusTaskIcons.note}<strong>「${escapeHtml(entry.label)}」里没有任务</strong><span>${escapeHtml(entry.hint)}</span></div>`;
    const scrollTop = main.scrollTop;
    const previous = main.querySelector("[data-codex-task-quick-add]");
    if (previous && !previous.disabled) codexPlusTaskRememberQuickAdd(previous);
    const active = document.activeElement;
    const typing = active && active === previous && active.dataset.codexTaskQuickFilter === state.filter
      ? { start: active.selectionStart, end: active.selectionEnd }
      : null;
    main.innerHTML = `${quickAdd}${total ? body + more : empty}`;
    main.scrollTop = scrollTop;
    const input = main.querySelector("[data-codex-task-quick-add]");
    if (input) {
      const draft = state.quickDrafts.get(state.filter);
      input.dataset.codexTaskQuickFilter = state.filter;
      input.value = draft?.value || "";
      input.disabled = !!draft?.pending;
      if (typing || state.refocusQuickAdd === state.filter) input.focus();
      if (typing) input.setSelectionRange(typing.start, typing.end);
    }
    state.refocusQuickAdd = null;
  }

  function renderCodexPlusTaskDetail() {
    const aside = document.querySelector("[data-codex-task-detail]");
    if (!aside) return;
    const state = codexPlusTaskBoardState;
    const task = codexPlusTasks().find((item) => item.id === state.selectedId);
    if (!task) {
      state.selectedId = null;
      aside.dataset.taskId = "";
      aside.innerHTML = `<div class="codex-plus-task-empty">${codexPlusTaskIcons.note}<strong>没有选中任务</strong><span>在左边列表里点一个任务，或用 ↑ ↓ 切换。</span></div>`;
      return;
    }
    aside.dataset.taskId = String(task.id);
    const runs = codexPlusTaskRunsFor(task.id);
    const current = codexPlusTaskStatuses.find((entry) => entry.id === task.status) || codexPlusTaskStatuses[0];
    const checklist = codexPlusTaskChecklist(task.body);
    aside.innerHTML = `<header class="codex-plus-task-pane-bar">
        <code>${codexPlusTaskKey(task.id)}</code><span class="codex-plus-task-spacer"></span>
        <button type="button" class="codex-plus-task-icon-button" data-codex-task-action="delete" title="删除任务" aria-label="删除任务">${codexPlusTaskIcons.trash}</button>
        <button type="button" class="codex-plus-task-icon-button" data-codex-task-action="closeDetail" title="取消选中（Esc）" aria-label="取消选中（Esc）">${codexPlusTaskIcons.close}</button>
      </header>
      <div class="codex-plus-task-detail-body">
        <textarea class="codex-plus-task-title-input" data-codex-task-field="title" rows="1" aria-label="标题" placeholder="标题"></textarea>
        <div class="codex-plus-task-props">
          <span class="codex-plus-task-prop-label">状态</span>
          <div class="codex-plus-task-prop-value">
            <button type="button" class="codex-plus-task-select" data-codex-task-action="statusMenu" aria-haspopup="menu" aria-expanded="${String(state.statusMenu)}" title="${escapeHtml(current.hint)}">
              <span class="codex-plus-task-dot" data-status="${current.id}"></span><span>${escapeHtml(current.label)}</span>${codexPlusTaskIcons.chevron}</button>
            <span class="codex-plus-task-prop-note" title="${escapeHtml(codexPlusTaskFullTime(task.statusAt))}">${codexPlusTaskAgo(task.statusAt)}进入</span>
            ${state.statusMenu ? codexPlusTaskStatusMenu(task) : ""}
          </div>
          <span class="codex-plus-task-prop-label">项目</span>
          <div class="codex-plus-task-prop-value">
            <button type="button" class="codex-plus-task-select" data-codex-task-action="projectMenu" aria-haspopup="menu" aria-expanded="${String(state.projectMenu)}" title="${escapeHtml(task.project || "没填项目时，用 Codex 当前选中的项目")}">
              ${codexPlusTaskIcons.folder}<span${task.project ? "" : ' class="codex-plus-task-placeholder"'}>${escapeHtml(task.project ? codexPlusTaskProjectName(task.project) : "不指定")}</span>${codexPlusTaskIcons.chevron}</button>
            ${state.projectMenu ? codexPlusTaskProjectMenu(task) : ""}
          </div>
          <span class="codex-plus-task-prop-label">时间</span>
          <div class="codex-plus-task-prop-value codex-plus-task-prop-note">
            <span title="${escapeHtml(codexPlusTaskFullTime(task.createdAt))}">${codexPlusTaskAgo(task.createdAt)}创建</span><span aria-hidden="true">·</span><span title="${escapeHtml(codexPlusTaskFullTime(task.updatedAt))}">${codexPlusTaskAgo(task.updatedAt)}更新</span>
          </div>
        </div>
        ${codexPlusTaskStartSection(task, runs)}
        ${typeof verifiedQueuePanel === "function" ? verifiedQueuePanel(task, runs) : ""}
        ${codexPlusTaskRunList(runs, task)}
        <div class="codex-plus-task-section-head"><label for="codex-plus-task-body">描述</label>${checklist.total ? `<span title="正文里的 - [ ] 清单">清单 ${checklist.done}/${checklist.total}</span>` : ""}</div>
        <textarea id="codex-plus-task-body" class="codex-plus-task-body-input" data-codex-task-field="body" placeholder="要做什么、为什么、做到什么程度算完。支持 Markdown，- [ ] 写清单。"></textarea>
      </div>`;
    // 输入框显示的原文可能早于轮询得到的 task。基线跟着输入框走，失败草稿跟着任务走。
    for (const input of aside.querySelectorAll("[data-codex-task-field]")) {
      const field = input.dataset.codexTaskField;
      const key = `${task.id}:${field}`;
      const draft = state.drafts.get(key) || {
        key, id: task.id, field, base: task[field], value: task[field], dirty: false, revision: 0, pending: 0, error: "",
      };
      input.value = draft.value;
      state.fieldInputs.set(input, draft);
    }
  }

  /** 详情里的状态菜单：每项一个状态，带说明；当前状态高亮。 */
  function codexPlusTaskStatusMenu(task) {
    return `<div class="codex-plus-task-menu" role="menu" aria-label="改状态">${codexPlusTaskStatuses.map((entry) => `<button type="button" role="menuitemradio" aria-checked="${String(entry.id === task.status)}" data-codex-task-status="${entry.id}">
        <span class="codex-plus-task-dot" data-status="${entry.id}"></span><span class="codex-plus-task-menu-label">${escapeHtml(entry.label)}</span><span class="codex-plus-task-menu-hint">${escapeHtml(entry.hint)}</span></button>`).join("")}</div>`;
  }

  /**
   * 项目候选：本任务当前的项目、其它任务用过的项目、core 给的最近在 Codex 里用过的项目（`projects`），去重。
   * 已经选中的排最前；其余按「任务里用过的」在前、最近对话的在后。
   */
  function codexPlusTaskProjectChoices(task, data = codexPlusTaskBoardState.data) {
    const key = (path) => String(path).replace(/[\\/]+$/, "");
    const seen = new Set();
    const list = [];
    const add = (path) => {
      if (!path || typeof path !== "string" || seen.has(key(path))) return;
      seen.add(key(path));
      list.push(path);
    };
    add(task?.project);
    const tasks = Array.isArray(data?.tasks) ? [...data.tasks].sort((a, b) => b.updatedAt - a.updatedAt) : [];
    tasks.forEach((item) => add(item.project));
    (Array.isArray(data?.projects) ? data.projects : []).forEach(add);
    return list;
  }

  /** 详情里的项目菜单：候选项目、「不指定」、「选择其他文件夹…」。 */
  function codexPlusTaskProjectMenu(task) {
    const choices = codexPlusTaskProjectChoices(task);
    const current = task.project ? String(task.project).replace(/[\\/]+$/, "") : "";
    const rows = choices.map((path) => `<button type="button" role="menuitemradio" aria-checked="${String(path.replace(/[\\/]+$/, "") === current)}" data-codex-task-project="${escapeHtml(path)}" title="${escapeHtml(path)}">
        ${codexPlusTaskIcons.folder}<span class="codex-plus-task-menu-label">${escapeHtml(codexPlusTaskProjectName(path))}</span><span class="codex-plus-task-menu-hint">${escapeHtml(path)}</span></button>`).join("");
    return `<div class="codex-plus-task-menu codex-plus-task-project-menu" role="menu" aria-label="选择项目">
        ${rows || '<p class="codex-plus-task-menu-empty">还没有在 Codex 里用过的项目</p>'}
        <div class="codex-plus-task-menu-separator" role="separator"></div>
        <button type="button" role="menuitemradio" aria-checked="${String(!current)}" data-codex-task-project="">${codexPlusTaskIcons.close}<span class="codex-plus-task-menu-label">不指定</span><span class="codex-plus-task-menu-hint">用 Codex 当前选中的项目</span></button>
        <button type="button" role="menuitem" data-codex-task-action="pickProject">${codexPlusTaskIcons.plus}<span class="codex-plus-task-menu-label">选择其他文件夹…</span><span class="codex-plus-task-menu-hint"></span></button>
      </div>`;
  }

  /** 收起状态 / 项目菜单：只摘掉菜单节点，不重画详情（正在编辑的输入框不被打断）。 */
  function codexPlusTaskCloseMenu() {
    codexPlusTaskBoardState.statusMenu = false;
    codexPlusTaskBoardState.projectMenu = false;
    document.querySelectorAll(".codex-plus-task-menu").forEach((node) => node.remove());
    document.querySelectorAll('[data-codex-task-action="statusMenu"], [data-codex-task-action="projectMenu"]').forEach((node) => node.setAttribute("aria-expanded", "false"));
  }

  /** 「在 Codex 中开始」：新开一个对话，输入框里填好 `[T-N] 标题` 和正文，由用户确认后发送。 */
  function codexPlusTaskStartSection(task, runs) {
    const where = task.project
      ? `在「${escapeHtml(codexPlusTaskProjectName(task.project))}」里新开对话`
      : "没填项目，用 Codex 当前选中的项目";
    const label = runs.length ? "再开一个 Codex 对话" : "在 Codex 中开始";
    return `<div class="codex-plus-task-start">
        <button type="button" class="codex-plus-task-primary" data-codex-task-action="start">${codexPlusTaskIcons.play}${label}</button>
        <button type="button" class="codex-plus-task-primary codex-plus-task-link-add" data-codex-task-action="link">关联已有会话</button>
        ${task.pendingDraft ? '<span class="codex-plus-task-start-hint">等待新会话发送 <button type="button" class="codex-plus-task-select" data-codex-task-action="cancelDraft">取消等待</button></span>' : ""}
        <span class="codex-plus-task-start-hint" title="新对话的输入框里会填好任务内容，你确认后发送。对话开始跑，任务进「进行中」；全部正常跑完后进「待验收」。">${where}，发送后自动跟进状态</span>
      </div>`;
  }

  /** 认回这个任务的 Codex 对话：点一行跳过去。 */
  function codexPlusTaskRunList(runs, task) {
    if (!runs.length) return "";
    const rows = runs.map((run) => {
      const state = codexPlusTaskRunStates[run.state] || codexPlusTaskRunStates.idle;
      const at = run.state === "running" ? run.startedAt : (run.finishedAt || run.updatedAt);
      const when = at ? `<span class="codex-plus-task-run-time" title="${escapeHtml(codexPlusTaskFullTime(at))}">${codexPlusTaskAgo(at)}</span>` : "";
      const last = run.lastMessage ? `<span class="codex-plus-task-run-last">${escapeHtml(run.lastMessage)}</span>` : "";
      const linked = Object.hasOwn(task.linkedThreads || {}, run.threadId);
      const unlink = linked ? `<button type="button" class="codex-plus-task-link-remove" data-codex-task-action="unlink" data-thread="${escapeHtml(run.threadId)}" aria-label="解除关联：${escapeHtml(run.title || run.threadId)}">解除</button>` : "";
      return `<div class="codex-plus-task-link-row"><button type="button" class="codex-plus-task-run" data-codex-task-thread="${escapeHtml(run.threadId)}" title="打开这个对话${run.cwd ? `（${escapeHtml(run.cwd)}）` : ""}">
          <span class="codex-plus-task-run-badge" data-tone="${state.tone}">${state.label}</span>
          <span class="codex-plus-task-run-title">${escapeHtml(run.title || run.threadId)}</span>${when}${last}
        </button>${unlink}</div>`;
    }).join("");
    return `<div class="codex-plus-task-section-head"><span>Codex 对话</span><span>${runs.length}</span></div><div class="codex-plus-task-runs">${rows}</div>`;
  }

  function renderCodexPlusTaskStatus() {
    const bar = document.querySelector("[data-codex-task-summary]");
    if (!bar) return;
    const tasks = codexPlusTasks();
    const count = (status) => tasks.filter((task) => task.status === status).length;
    const review = count("in_review");
    const blocked = count("blocked");
    const dir = codexPlusTaskBoardState.data?.dir || "";
    const shortDir = dir.replace(/^\/Users\/[^/]+(?=\/)/, "~").replace(/^[A-Za-z]:\\Users\\[^\\]+(?=\\)/, "~");
    bar.innerHTML = `<span>未了结 ${tasks.filter(codexPlusTaskIsOpen).length}</span><span>进行中 ${count("in_progress")}</span>
      <span${review ? ' data-tone="warn"' : ""}>待验收 ${review}</span><span${blocked ? ' data-tone="danger"' : ""}>卡住 ${blocked}</span>
      ${dir ? `<span class="codex-plus-task-dir" title="${escapeHtml(dir)}">保存在 ${escapeHtml(shortDir)}</span>` : ""}`;
  }

  function renderCodexPlusTaskBanner() {
    const banner = document.querySelector("[data-codex-task-banner]");
    if (!banner) return;
    const state = codexPlusTaskBoardState;
    const failed = [...state.drafts.values()].find(draft => draft.id === state.selectedId && draft.error);
    const oversized = state.data?.oversizedFiles || [];
    banner.hidden = !failed && !state.error && !oversized.length;
    banner.textContent = failed?.error || state.error;
    const actionButton = (action, label) => {
      const button = markCodexPlusExtensionNode(document.createElement("button"), "builtin-task-board");
      button.type = "button";
      button.className = "codex-plus-task-plain-button";
      button.dataset.codexTaskAction = action;
      button.textContent = label;
      return button;
    };
    if (failed) {
      const retry = actionButton("retryEdit", "处理草稿");
      retry.dataset.draft = failed.key;
      banner.append(" ", retry);
    }
    if (oversized.length) {
      const copy = actionButton("copyOversizedPaths", "复制文件路径");
      copy.title = oversized.join("\n");
      banner.append(` ${oversized.length} 个任务文件超过 1 MiB，请在编辑器中缩短后刷新。 `, copy);
    }
  }

  /** 详情里有输入框正在编辑时不重画详情，免得打断输入；失焦保存后会再画。 */
  function renderCodexPlusTaskBoard({ detail = true } = {}) {
    if (codexPlusTaskBoardState.pointerDown) {
      codexPlusTaskBoardState.renderPending = true;
      return;
    }
    renderCodexPlusTaskBanner();
    renderCodexPlusTaskSidebar();
    renderCodexPlusTaskMain();
    if (typeof verifiedQueueBadges === "function") verifiedQueueBadges();
    const aside = document.querySelector("[data-codex-task-detail]");
    const editing = aside?.contains(document.activeElement) && document.activeElement?.matches("input, textarea");
    const switched = aside && aside.dataset.taskId !== String(codexPlusTaskBoardState.selectedId ?? "");
    if (detail && (!editing || switched)) renderCodexPlusTaskDetail();
    renderCodexPlusTaskStatus();
    const reveal = codexPlusTaskBoardState.revealId;
    codexPlusTaskBoardState.revealId = null;
    if (reveal != null) document.querySelector(`[data-codex-task-main] [data-codex-task-open="${reveal}"]`)?.scrollIntoView({ block: "nearest" });
  }

  // ---------- 操作 ----------

  /** 先在本地改掉再写文件：拖任务改状态时不用等写完才挪过去。 */
  function codexPlusTaskUpdate(id, patch, draft = null) {
    const state = codexPlusTaskBoardState;
    const task = codexPlusTasks().find((item) => item.id === id);
    if (!task) return;
    const revision = draft?.revision;
    if (draft) {
      draft.pending++;
    } else {
      Object.assign(task, patch);
      if (patch.status) task.statusAt = Date.now();
      renderCodexPlusTaskBoard();
    }
    // 串行提交，后一笔在前一笔成功后才取基线。失败的草稿不会被其它字段的响应清掉。
    state.lastWriteId = id;
    const write = Promise.resolve(state.lastWrite).then(async () => {
      if (draft) patch[draft.field === "title" ? "expectedTitle" : "expectedBody"] = draft.base;
      const data = await codexPlusTaskRun("update", { id, patch });
      if (draft) {
        draft.pending--;
        const saved = data?.tasks?.find(item => item.id === id);
        if (saved) {
          draft.base = data.savedFields?.[draft.field] ?? patch[draft.field];
          draft.error = "";
          if (revision === draft.revision) {
            draft.value = draft.base;
            state.drafts.delete(draft.key);
          }
        } else {
          draft.error = state.error || "任务保存失败，已保留草稿";
        }
      }
      if (state.lastWrite === write) state.lastWriteId = null;
      renderCodexPlusTaskBoard();
      return Boolean(data);
    });
    state.lastWrite = write;
  }

  function codexPlusTaskRememberQuickAdd(input) {
    const state = codexPlusTaskBoardState;
    const filter = input.dataset.codexTaskQuickFilter;
    if (!filter || input.disabled) return;
    if (input.value) state.quickDrafts.set(filter, { value: input.value });
    else state.quickDrafts.delete(filter);
  }

  async function codexPlusTaskCreate(input, openAfter) {
    const state = codexPlusTaskBoardState;
    const title = input.value.trim();
    const status = input.getAttribute("data-codex-task-quick-add");
    const filter = input.dataset.codexTaskQuickFilter;
    if (!title || input.disabled || filter !== state.filter) return;
    const { mount, selectedId } = state;
    const submitted = { value: input.value, pending: true };
    state.quickDrafts.set(filter, submitted);
    input.disabled = true;
    const data = await codexPlusTaskRun("create", { task: { title, status } });
    const ownDraft = state.quickDrafts.get(filter) === submitted;
    if (ownDraft) {
      if (data) state.quickDrafts.delete(filter);
      else submitted.pending = false;
    }
    const active = document.activeElement;
    const refocus = ownDraft && mount === state.mount && filter === state.filter && selectedId === state.selectedId
      && (!active || active === document.body || active.dataset?.codexTaskQuickFilter === filter);
    if (data && openAfter && refocus) {
      codexPlusTaskSelect(data.created);
      document.querySelector('[data-codex-task-field="body"]')?.focus();
    } else {
      if (refocus) {
        state.refocusQuickAdd = filter;
        if (data) state.revealId = data.created;
      }
      renderCodexPlusTaskBoard();
    }
  }

  function codexPlusTaskUnsaved(id) {
    return [...codexPlusTaskBoardState.drafts.values()].some(draft => draft.id === id);
  }

  function codexPlusTaskEditField(input) {
    const state = codexPlusTaskBoardState;
    const draft = state.fieldInputs.get(input);
    if (!draft) return;
    draft.value = input.value;
    draft.dirty = true;
    draft.revision++;
    state.drafts.set(draft.key, draft);
  }

  function codexPlusTaskCommitField(input) {
    const state = codexPlusTaskBoardState;
    const draft = state.fieldInputs.get(input);
    if (!draft) return;
    const { id, field } = draft;
    const task = codexPlusTasks().find(item => item.id === id);
    if (!task) return;
    if (!draft.dirty) {
      if (!state.drafts.has(draft.key)) input.value = draft.value = draft.base = task[field];
      return;
    }
    draft.dirty = false;
    const value = field === "title" ? draft.value.trim() : draft.value.trimEnd();
    if (!draft.pending && (value === draft.base || (field === "title" && !value))) {
      state.drafts.delete(draft.key);
      input.value = draft.value = draft.base = task[field];
      if (draft.error) {
        state.error = draft.error = "";
        renderCodexPlusTaskBanner();
      }
      return;
    }
    codexPlusTaskUpdate(id, { [field]: value }, draft);
  }

  async function codexPlusTaskRetryEdit(key) {
    const state = codexPlusTaskBoardState;
    const draft = state.drafts.get(key);
    if (!draft?.error || draft.pending || draft.dirty) return;
    const task = codexPlusTasks().find(item => item.id === draft.id);
    if (!task) return;
    const disk = task[draft.field];
    if (draft.base !== disk) {
      const revision = draft.revision;
      const answer = await codexPlusAsk({
        title: `T-${task.id} 的${draft.field === "title" ? "标题" : "正文"}已在其他窗口修改`,
        message: "输入框中保留了你的草稿。可以复制草稿后取消，或选择要保留的版本。",
        input: { multiline: true, default: draft.value },
        options: [{ value: "file", label: "使用文件内容" }, { value: "save", label: "保存我的修改" }],
      });
      if (!answer || revision !== draft.revision || state.drafts.get(key) !== draft || state.selectedId !== draft.id) return;
      if (answer.value === "file") {
        state.drafts.delete(key);
        state.error = "";
        renderCodexPlusTaskBoard();
        return;
      }
      draft.base = disk;
      draft.value = answer.text;
      draft.revision++;
    }
    codexPlusTaskUpdate(draft.id, { [draft.field]: draft.value }, draft);
  }

  function codexPlusTaskSelect(id) {
    codexPlusTaskBoardState.selectedId = id;
    codexPlusTaskBoardState.statusMenu = false;
    codexPlusTaskBoardState.projectMenu = false;
    codexPlusTaskBoardState.revealId = id;
    renderCodexPlusTaskBoard();
  }

  /** 切换侧栏分类。选中的任务不在新分类里时取消选中。 */
  function codexPlusTaskSetFilter(filter) {
    const state = codexPlusTaskBoardState;
    state.filter = filter === "open" || codexPlusTaskStatuses.some((entry) => entry.id === filter) ? filter : "open";
    state.showAll = false;
    try { localStorage.setItem("codex-plus-task-board-filter", state.filter); } catch {}
    const selected = codexPlusTasks().find((task) => task.id === state.selectedId);
    const visible = selected && (state.filter === "open" ? codexPlusTaskIsOpen(selected) : selected.status === state.filter);
    if (!visible) state.selectedId = null;
    state.statusMenu = false;
    state.projectMenu = false;
    document.querySelector("[data-codex-task-main]")?.scrollTo({ top: 0 });
    renderCodexPlusTaskBoard();
  }

  /** ↑ ↓ 在列表里换选中的任务，并把焦点留在那一行上。 */
  function codexPlusTaskStep(delta) {
    const list = codexPlusTaskVisible();
    if (!list.length) return;
    const index = list.findIndex((task) => task.id === codexPlusTaskBoardState.selectedId);
    const next = index < 0 ? (delta > 0 ? list[0] : list[list.length - 1]) : list[Math.min(list.length - 1, Math.max(0, index + delta))];
    if (next.id !== codexPlusTaskBoardState.selectedId) codexPlusTaskSelect(next.id);
    document.querySelector(`[data-codex-task-main] [data-codex-task-open="${next.id}"]`)?.focus({ preventScroll: true });
  }

  async function codexPlusTaskHandleClick(event) {
    const target = event.target instanceof Element ? event.target : event.target?.parentElement;
    const state = codexPlusTaskBoardState;
    // 菜单开着时，点菜单和触发按钮以外的地方先收起菜单，这一下点击照常生效。
    if ((state.statusMenu || state.projectMenu) && !target?.closest('.codex-plus-task-menu, [data-codex-task-action="statusMenu"], [data-codex-task-action="projectMenu"]')) codexPlusTaskCloseMenu();
    const open = target?.closest("[data-codex-task-open]");
    if (open) {
      codexPlusTaskSelect(Number(open.getAttribute("data-codex-task-open")));
      return;
    }
    const filter = target?.closest("[data-codex-task-filter]");
    if (filter) {
      codexPlusTaskSetFilter(filter.getAttribute("data-codex-task-filter"));
      return;
    }
    const thread = target?.closest("[data-codex-task-thread]");
    if (thread) {
      await codexPlusTaskOpenThread(thread.getAttribute("data-codex-task-thread"), event.currentTarget);
      return;
    }
    const statusButton = target?.closest("[data-codex-task-status]");
    if (statusButton && state.selectedId != null) {
      const status = statusButton.getAttribute("data-codex-task-status");
      const task = codexPlusTasks().find((item) => item.id === state.selectedId);
      codexPlusTaskCloseMenu();
      if (task && task.status !== status) codexPlusTaskUpdate(task.id, { status });
      document.querySelector('[data-codex-task-action="statusMenu"]')?.focus({ preventScroll: true });
      return;
    }
    const projectButton = target?.closest("[data-codex-task-project]");
    if (projectButton && state.selectedId != null) {
      const project = projectButton.getAttribute("data-codex-task-project") || "";
      const task = codexPlusTasks().find((item) => item.id === state.selectedId);
      codexPlusTaskCloseMenu();
      if (task && project !== (task.project || "")) codexPlusTaskUpdate(task.id, { project });
      document.querySelector('[data-codex-task-action="projectMenu"]')?.focus({ preventScroll: true });
      return;
    }
    const button = target?.closest("[data-codex-task-action]");
    if (!button) return;
    switch (button.getAttribute("data-codex-task-action")) {
      case "verifiedQueue":
        await verifiedQueueAction(button);
        return;
      case "retryEdit":
        await codexPlusTaskRetryEdit(button.dataset.draft);
        return;
      case "copyOversizedPaths":
        try {
          await navigator.clipboard.writeText(button.title);
          showToast("已复制文件路径");
        } catch {
          showToast(button.title, { type: "warn" });
        }
        return;
      case "reload":
        await codexPlusTaskRun("list");
        return;
      case "showAll":
        state.showAll = true;
        renderCodexPlusTaskMain();
        return;
      case "new":
        // 已完成 / 已取消下面不能新建：回到「未了结」，新建进收集。
        if (state.filter === "done" || state.filter === "cancelled") codexPlusTaskSetFilter("open");
        document.querySelector("[data-codex-task-quick-add]")?.focus();
        return;
      case "closeDetail":
        codexPlusTaskSelect(null);
        return;
      case "statusMenu":
      case "projectMenu": {
        const key = button.getAttribute("data-codex-task-action");
        const wasOpen = state[key];
        codexPlusTaskCloseMenu();
        if (wasOpen) return;
        state[key] = true;
        renderCodexPlusTaskDetail();
        const menu = document.querySelector(".codex-plus-task-menu");
        if (typeof codexPlusPositionMenuPopover === "function") {
          codexPlusPositionMenuPopover(document.querySelector(`[data-codex-task-action="${key}"]`), menu);
        }
        (menu?.querySelector('[aria-checked="true"]') || menu?.querySelector("button"))?.focus({ preventScroll: true });
        return;
      }
      case "pickProject": {
        const task = codexPlusTasks().find((item) => item.id === state.selectedId);
        codexPlusTaskCloseMenu();
        if (!task) return;
        // 系统窗口开着期间别的操作照常；选好后 core 直接写进任务，返回整个面板。
        await state.lastWrite;
        await codexPlusTaskRun("pickProject", { id: task.id });
        return;
      }
      case "link":
      case "unlink":
      case "cancelDraft": {
        const task = codexPlusTasks().find(item => item.id === state.selectedId);
        if (!task || button.disabled) return;
        const page = event.currentTarget;
        await state.lastWrite;
        if (!page.isConnected || state.selectedId !== task.id) return;
        if (button.dataset.codexTaskAction === "link") codexPlusTaskChooseThreads(task, page);
        else if (button.dataset.codexTaskAction === "unlink") {
          await codexPlusTaskRun("unlinkThreads", { id: task.id, threadIds: [button.dataset.thread] });
        } else await codexPlusTaskRun("cancelDraft", { id: task.id, statusAt: task.statusAt });
        return;
      }
      case "start": {
        const task = codexPlusTasks().find((item) => item.id === state.selectedId);
        if (!task || button.disabled) return;
        const page = event.currentTarget;
        // 点按钮时编辑框已失焦保存（或用键盘触发时还在编辑）：等写完，新对话里填的才是最新的标题和正文。
        const editing = document.activeElement;
        if (editing instanceof Element && editing.matches("[data-codex-task-field]")) codexPlusTaskCommitField(editing);
        if (state.starting) return;
        state.starting = true;
        button.disabled = true;
        try {
          const pending = state.lastWrite;
          const pendingId = state.lastWriteId;
          const saved = await pending;
          if (!page.isConnected || task.id !== state.selectedId || pending !== state.lastWrite) return;
          if ((pendingId === task.id && !saved) || codexPlusTaskUnsaved(task.id)) {
            showToast(state.error || "请先处理未保存的任务修改", { type: "warn" });
            return;
          }
          await codexPlusTaskStartHere(task, page);
        } catch (error) {
          showToast(error.message || "创建任务草稿失败", { type: "warn" });
        } finally {
          state.starting = false;
          button.disabled = false;
        }
        return;
      }
      case "delete": {
        const task = codexPlusTasks().find((item) => item.id === state.selectedId);
        if (!task) return;
        if (typeof verifiedQueueRead === "function" && verifiedQueueRead().some(job => job.id === task.id)) {
          showToast("请先移出自动队列或清除验收记录，再删除任务");
          return;
        }
        const answer = await codexPlusAsk({
          title: `删除 ${codexPlusTaskKey(task.id)}「${task.title}」？`,
          message: "任务文件会被删掉，编号不会再用。不想做了可以改成「已取消」，记录会保留。",
          options: [{ value: "delete", label: "删除" }],
        });
        if (answer && await codexPlusTaskRun("delete", { id: task.id })) {
          for (const [key, draft] of state.drafts) if (draft.id === task.id) state.drafts.delete(key);
          codexPlusTaskSelect(null);
        }
        return;
      }
      default:
    }
  }

  /**
   * Codex 自己的 Esc 处理会把焦点塞回它的输入框（就在本页下面，看不见），之后打的字会落进去。
   * 处理完 Esc 后下一拍把焦点放回本页的一个可聚焦容器（tabindex=-1，不进 Tab 顺序）。
   */
  function codexPlusTaskParkFocus(selector) {
    setTimeout(() => {
      const node = document.querySelector(selector) || document.querySelector("[data-codex-task-shell]");
      if (node?.isConnected) node.focus({ preventScroll: true });
    }, 0);
  }

  function codexPlusTaskHandleKeydown(event) {
    const target = event.target instanceof Element ? event.target : null;
    if (event.isComposing) return;
    const quickAdd = target?.closest("[data-codex-task-quick-add]");
    if (quickAdd) {
      if (event.key === "Enter") {
        event.preventDefault();
        void codexPlusTaskCreate(quickAdd, event.metaKey || event.ctrlKey);
      } else if (event.key === "Escape") {
        quickAdd.value = "";
        codexPlusTaskRememberQuickAdd(quickAdd);
        quickAdd.blur();
        codexPlusTaskParkFocus("[data-codex-task-shell]");
      }
      return;
    }
    if (target?.matches('[data-codex-task-field="title"]') && event.key === "Enter") {
      event.preventDefault();
      target.blur();
      return;
    }
    // 状态菜单里上下键换项。
    const menu = target?.closest(".codex-plus-task-menu");
    if (menu && (event.key === "ArrowDown" || event.key === "ArrowUp")) {
      event.preventDefault();
      const items = Array.from(menu.querySelectorAll("button"));
      const index = items.indexOf(target.closest("button"));
      items[(index + (event.key === "ArrowDown" ? 1 : -1) + items.length) % items.length]?.focus();
      return;
    }
    // 不在输入框里时，上下键在列表里换任务。
    if ((event.key === "ArrowDown" || event.key === "ArrowUp") && !target?.matches("input, textarea") && !event.metaKey && !event.ctrlKey && !event.altKey) {
      event.preventDefault();
      codexPlusTaskStep(event.key === "ArrowDown" ? 1 : -1);
      return;
    }
    if (event.key !== "Escape") return;
    // Esc：先收起状态 / 项目菜单，焦点回到打开它的按钮。
    if (codexPlusTaskBoardState.statusMenu || codexPlusTaskBoardState.projectMenu) {
      const trigger = codexPlusTaskBoardState.projectMenu ? "projectMenu" : "statusMenu";
      codexPlusTaskCloseMenu();
      codexPlusTaskParkFocus(`[data-codex-task-action="${trigger}"]`);
      return;
    }
    // Esc：详情里正在打字时先离开输入框（失焦即保存），再按一次才取消选中。
    if (target?.closest("[data-codex-task-detail]") && target.matches("input, textarea")) {
      target.blur();
      codexPlusTaskParkFocus("[data-codex-task-detail]");
      return;
    }
    if (codexPlusTaskBoardState.selectedId != null) codexPlusTaskSelect(null);
    codexPlusTaskParkFocus("[data-codex-task-shell]");
  }

  /**
   * 页面开着时在 window 捕获阶段接管按键。Codex 在 document 捕获阶段有「随处打字就聚焦输入框」和 Esc 处理，
   * 挂在 overlay 上的监听排在它后面，拦不住：焦点在列表行、按钮或 body 上时，一打字就跳进本页下面看不见的输入框。
   * 只管来自本页（或焦点停在 body）的按键；弹窗、菜单等别处的按键不碰。带 ⌘/Ctrl/Alt 的组合键照常交给 Codex。
   */
  function codexPlusTaskCaptureKeydown(event) {
    const overlay = document.querySelector(".codex-plus-task-page");
    if (!overlay) return;
    const target = event.target instanceof Element ? event.target : null;
    if (codexPlusTaskBoardState.picker) {
      event.stopPropagation();
      if (event.key === "Escape" && !event.isComposing) {
        event.preventDefault();
        codexPlusTaskBoardState.picker.close();
      }
      return;
    }
    const inside = Boolean(target && overlay.contains(target));
    const idle = event.target === document.body || event.target === document.documentElement;
    if (!inside && !idle) return;
    const typing = Boolean(target?.matches("input, textarea"));
    if (typing || !(event.metaKey || event.ctrlKey || event.altKey)) event.stopPropagation();
    codexPlusTaskHandleKeydown(event);
  }

  /** 拖列表里的任务到侧栏的某个状态上：改成那个状态。 */
  function codexPlusTaskInstallDrag(overlay) {
    let over = null;
    const setOver = (node) => {
      if (over === node) return;
      over?.removeAttribute("data-over");
      over = node;
      over?.setAttribute("data-over", "true");
    };
    overlay.addEventListener("dragstart", (event) => {
      const row = event.target instanceof Element ? event.target.closest("[data-codex-task-open]") : null;
      if (!row || !event.dataTransfer) return;
      event.dataTransfer.setData(codexPlusTaskDragType, row.getAttribute("data-codex-task-open"));
      event.dataTransfer.effectAllowed = "move";
      row.setAttribute("data-dragging", "true");
      overlay.setAttribute("data-dragging", "true");
    });
    overlay.addEventListener("dragover", (event) => {
      const drop = event.target instanceof Element ? event.target.closest("[data-codex-task-drop]") : null;
      if (!drop || !event.dataTransfer?.types.includes(codexPlusTaskDragType)) return setOver(null);
      event.preventDefault();
      setOver(drop);
    });
    overlay.addEventListener("dragleave", (event) => {
      if (!overlay.contains(event.relatedTarget)) setOver(null);
    });
    overlay.addEventListener("dragend", () => {
      setOver(null);
      overlay.removeAttribute("data-dragging");
      overlay.querySelectorAll("[data-dragging]").forEach((node) => node.removeAttribute("data-dragging"));
    });
    overlay.addEventListener("drop", (event) => {
      const drop = event.target instanceof Element ? event.target.closest("[data-codex-task-drop]") : null;
      setOver(null);
      if (!drop) return;
      event.preventDefault();
      const id = Number(event.dataTransfer?.getData(codexPlusTaskDragType));
      const status = drop.getAttribute("data-codex-task-drop");
      const task = codexPlusTasks().find((item) => item.id === id);
      if (task && task.status !== status) codexPlusTaskUpdate(id, { status });
    });
  }

  /** 编辑器或 Agent 改过任务文件：静默重读，内容变了才重画。 */
  async function codexPlusTaskPoll() {
    const state = codexPlusTaskBoardState;
    if (state.polling || !document.querySelector("[data-codex-task-main]") || document.hidden) return;
    const previous = state.data;
    const current = codexPlusTaskBeginRead();
    const stale = () => state.data !== previous || !current();
    state.polling = current;
    try {
      if (previous?.tasks?.every(task => ["done", "cancelled", "blocked"].includes(task.status))) {
        const files = await codexPlusTaskRequest("taskFiles");
        if (stale() || (JSON.stringify(files.tasks) === JSON.stringify(previous.tasks)
          && JSON.stringify(files.oversizedFiles) === JSON.stringify(previous.oversizedFiles))) return;
      }
      const data = await codexPlusTaskRequest("list");
      if (stale() || (JSON.stringify([data.tasks, data.runs]) === JSON.stringify([previous?.tasks, previous?.runs])
        && JSON.stringify(data.oversizedFiles) === JSON.stringify(previous?.oversizedFiles))) return;
      state.data = data;
      state.error = "";
      renderCodexPlusTaskBoard();
    } catch {
      // 定时读取失败时保留当前面板，下次刷新再试。
    } finally {
      if (state.polling === current) state.polling = false;
    }
  }

  function openCodexPlusTaskBoardPage() {
    if (navigateCodexPlusPage("tasks")) return;
    closeCodexPlusPage();
    document.querySelectorAll('.codex-plus-modal-overlay, [data-codex-plus-dialog="true"]').forEach((node) => node.remove());
    const state = codexPlusTaskBoardState;
    state.mount++;
    try {
      const saved = localStorage.getItem("codex-plus-task-board-filter");
      state.filter = saved && (saved === "open" || codexPlusTaskStatuses.some((entry) => entry.id === saved)) ? saved : "open";
    } catch {}
    const overlay = document.createElement("div");
    overlay.className = `${codexPlusPageClass} codex-plus-task-page`;
    overlay.dataset.codexPlusPage = "true";
    markCodexPlusExtensionNode(overlay, "builtin-task-board");
    applyCodexPlusTheme(overlay);
    applyCodexPlusZoom(overlay);
    overlay.innerHTML = `<div class="codex-plus-modal-content" role="region" aria-label="任务面板" data-codex-plus-active-tab="${codexPlusTaskBoardTab}">
      <div class="codex-plus-task-shell" data-codex-task-shell="true" tabindex="-1">
        <div class="codex-plus-task-panes">
          <nav class="codex-plus-task-sidebar" data-codex-task-sidebar="true" aria-label="任务分类"></nav>
          <section class="codex-plus-task-list-pane" aria-label="任务列表">
            <div class="codex-plus-task-pane-bar">
              <h2 class="codex-plus-task-heading" data-codex-task-heading="true"></h2>
              <span class="codex-plus-task-count" data-codex-task-list-count="true"></span>
              <span class="codex-plus-task-spacer"></span>
              <label class="codex-plus-task-search">${codexPlusTaskIcons.search}<input type="search" data-codex-task-search="true" placeholder="搜索" title="搜索编号、标题、内容、项目" aria-label="搜索任务" value="${escapeHtml(state.query)}" spellcheck="false"></label>
              <button type="button" class="codex-plus-task-icon-button" data-codex-task-action="new" title="新建任务" aria-label="新建任务">${codexPlusTaskIcons.plus}</button>
            </div>
            <div class="codex-plus-remote-banner" data-tone="warn" role="alert" data-codex-task-banner="true" hidden></div>
            <div class="codex-plus-task-main" data-codex-task-main="true"></div>
          </section>
          <aside class="codex-plus-task-detail" data-codex-task-detail="true" aria-label="任务详情" tabindex="-1"></aside>
        </div>
        <footer class="codex-plus-task-status" data-codex-task-summary="true"></footer>
      </div></div>`;
    overlay.addEventListener("click", (event) => { void codexPlusTaskHandleClick(event); });
    overlay.addEventListener("focusout", (event) => {
      if (event.target instanceof Element && event.target.matches("[data-codex-task-field]")) codexPlusTaskCommitField(event.target);
    });
    overlay.addEventListener("input", (event) => {
      if (!(event.target instanceof Element)) return;
      if (event.target.matches("[data-codex-task-quick-add]")) return codexPlusTaskRememberQuickAdd(event.target);
      if (event.target.matches("[data-codex-task-field]")) return codexPlusTaskEditField(event.target);
      if (!event.target.matches("[data-codex-task-search]")) return;
      state.query = event.target.value;
      state.showAll = false;
      renderCodexPlusTaskMain();
    });
    codexPlusTaskInstallDrag(overlay);
    overlay.addEventListener("pointerdown", () => { state.pointerDown = true; }, true);
    mountCodexPlusPage(overlay, "tasks");
    setCodexPlusSidebarNavActive(true, "tasks");
    // 松开（或拖拽结束、被取消）之后再补画：放到 setTimeout 里，排在这次 click 之后。
    window.removeEventListener("pointerup", state.onRelease, true);
    window.removeEventListener("pointercancel", state.onRelease, true);
    window.removeEventListener("dragend", state.onRelease, true);
    state.onRelease = () => setTimeout(() => {
      if (!state.pointerDown) return;
      state.pointerDown = false;
      if (state.renderPending) {
        state.renderPending = false;
        renderCodexPlusTaskBoard();
      }
    }, 0);
    window.addEventListener("pointerup", state.onRelease, true);
    window.addEventListener("pointercancel", state.onRelease, true);
    window.addEventListener("dragend", state.onRelease, true);
    clearInterval(state.pollTimer);
    state.pollTimer = setInterval(codexPlusTaskPoll, 5000);
    window.removeEventListener("focus", state.onFocus);
    state.onFocus = codexPlusTaskPoll;
    window.addEventListener("focus", state.onFocus);
    window.removeEventListener("keydown", codexPlusTaskCaptureKeydown, true);
    window.addEventListener("keydown", codexPlusTaskCaptureKeydown, true);
    // 关页时由 closeCodexPlusPage 调用（92-extension-host.js）。
    window.__codexPlusExtensionPageCleanup = () => {
      clearInterval(state.pollTimer);
      state.pollTimer = null;
      state.mount++;
      state.polling = false;
      state.picker?.close();
      window.removeEventListener("focus", state.onFocus);
      state.onFocus = null;
      window.removeEventListener("keydown", codexPlusTaskCaptureKeydown, true);
      window.removeEventListener("pointerup", state.onRelease, true);
      window.removeEventListener("pointercancel", state.onRelease, true);
      window.removeEventListener("dragend", state.onRelease, true);
      state.onRelease = null;
      // 关页前把正在编辑的字段存掉（节点马上被移除，不会再有 focusout）。
      const editing = document.activeElement;
      if (editing instanceof Element && editing.matches("[data-codex-task-field]")) codexPlusTaskCommitField(editing);
    };
    Object.assign(state, { error: "", statusMenu: false, projectMenu: false, showAll: false, refocusQuickAdd: null, pointerDown: false, renderPending: false });
    renderCodexPlusTaskBoard();
    void codexPlusTaskRun("list");
  }
