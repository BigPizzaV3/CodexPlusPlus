  const dailyUiBookmarkPrefix = "bookmark:";
  const dailyUiSections = {
    projects: ["Projects", "项目", "專案"],
    recents: ["Recents", "Chats", "最近", "最近使用", "聊天"],
  };

  function dailyUiElement(tag, className, text) {
    const element = document.createElement(tag);
    element.setAttribute("data-codex-plus-ext", "builtin:daily-ui");
    if (className) element.className = className;
    if (text !== undefined) element.textContent = text;
    return element;
  }

  function dailyUiRow(container, title, detail, ...controls) {
    const row = dailyUiElement("div", "codex-plus-row");
    const copy = dailyUiElement("div");
    copy.appendChild(dailyUiElement("div", "codex-plus-row-title", title));
    if (detail) copy.appendChild(dailyUiElement("div", "codex-plus-row-description", detail));
    row.append(copy, ...controls);
    container.appendChild(row);
  }

  function dailyUiButton(label, activate) {
    const button = dailyUiElement("button", "codex-plus-action-button", label);
    button.type = "button";
    button.addEventListener("click", activate);
    return button;
  }

  function dailyUiSwitch(label, initial, change) {
    const button = dailyUiElement("button", "codex-plus-toggle");
    button.type = "button";
    button.setAttribute("role", "switch");
    button.setAttribute("aria-label", label);
    button.appendChild(dailyUiElement("span"));
    const set = (enabled) => {
      button.dataset.enabled = String(enabled);
      button.setAttribute("aria-checked", String(enabled));
    };
    set(initial);
    button.addEventListener("click", () => {
      const enabled = button.dataset.enabled !== "true";
      try { change(enabled); set(enabled); }
      catch { showToast("保存设置失败，请重试", { type: "error" }); }
    });
    return button;
  }

  const dailyUiPlanLabelPattern = /^(?:Plan|Plan mode|计划|计划模式|规划|方案|計劃|計畫|規劃)$/i;
  const dailyUiPlanRetryDelaysMs = [350, 500, 800, 1200, 1800];
  const dailyUiPlanPending = new WeakMap();

  function dailyUiDispatchHostMessage(data) {
    // Codex 宿主消息桥校验 source === window 与同源 origin，缺少时会被静默丢弃。
    window.dispatchEvent(new MessageEvent("message", {
      data,
      source: window,
      origin: window.location?.origin || "",
    }));
  }

  function dailyUiHasActivePlan(root) {
    return [...root.querySelectorAll("button[aria-label]")].some((button) =>
      dailyUiPlanLabelPattern.test((button.getAttribute("aria-label") || "").trim()));
  }

  function dailyUiClearPendingPlan(root, markSeen = false) {
    const state = dailyUiPlanPending.get(root);
    if (state) {
      if (state.timer) clearTimeout(state.timer);
      state.cleanup?.();
      dailyUiPlanPending.delete(root);
    }
    if (markSeen && root) root.dataset.codexPlusDailyDraftSeen = "true";
  }

  function dailyUiApplyPlan(root, isEnabled) {
    if (!root || root.dataset.codexPlusDailyDraftSeen === "true") return;
    if (typeof isEnabled === "function" && !isEnabled()) {
      dailyUiClearPendingPlan(root, false);
      return;
    }
    const editor = root.querySelector('[data-codex-composer][contenteditable="true"]');
    const controls = root.querySelector('[data-composer-leading-controls], button[aria-label]');
    if (!editor || !controls || root.closest('[data-app-shell-active-page="false"], [data-codex-inactive-chat-pane], [inert]') || !root.getClientRects().length) {
      dailyUiClearPendingPlan(root, false);
      return;
    }
    const locale = String(document.documentElement.lang || navigator.language || "");
    if (!/^(?:en|zh)(?:-|$)/i.test(locale)) {
      dailyUiClearPendingPlan(root, true);
      return;
    }
    if (dailyUiHasActivePlan(root) || editor.textContent.trim() || root.querySelector('[data-above-composer-conversation-id]')) {
      dailyUiClearPendingPlan(root, true);
      return;
    }
    let state = dailyUiPlanPending.get(root);
    // 等待上一轮切换提交生效期间不重复派发 toggle，防止连续触发把刚开启的 Plan 切回关闭。
    if (state?.timer) return;
    if (!state) {
      const cancelOnUserIntent = (event) => {
        if (event && event.isTrusted === false) return;
        dailyUiClearPendingPlan(root, true);
      };
      const cancelOnPlanShortcut = (event) => {
        if (event && event.isTrusted === false) return;
        if (event?.key === "Tab" && event.shiftKey) dailyUiClearPendingPlan(root, true);
      };
      root.addEventListener?.("pointerdown", cancelOnUserIntent, { capture: true, once: true });
      root.addEventListener?.("keydown", cancelOnUserIntent, { capture: true, once: true });
      window.addEventListener?.("keydown", cancelOnPlanShortcut, { capture: true });
      state = {
        attempts: 0,
        timer: 0,
        cleanup: () => {
          root.removeEventListener?.("pointerdown", cancelOnUserIntent, { capture: true });
          root.removeEventListener?.("keydown", cancelOnUserIntent, { capture: true });
          window.removeEventListener?.("keydown", cancelOnPlanShortcut, { capture: true });
        },
      };
      dailyUiPlanPending.set(root, state);
    }
    // 启动初期模式列表尚未返回时 composer.togglePlanMode 还未注册，需要按冷却退避重试直到徽章生效或达到上限。
    dailyUiDispatchHostMessage({ type: "run-command", id: "composer.togglePlanMode" });
    if (dailyUiPlanPending.get(root) !== state) return;
    if (dailyUiHasActivePlan(root) || editor.textContent.trim() || root.querySelector('[data-above-composer-conversation-id]')) {
      dailyUiClearPendingPlan(root, true);
      return;
    }
    const delay = dailyUiPlanRetryDelaysMs[state.attempts];
    state.attempts += 1;
    if (delay === undefined) {
      dailyUiClearPendingPlan(root, true);
      return;
    }
    state.timer = setTimeout(() => {
      state.timer = 0;
      if (!root.isConnected) {
        dailyUiClearPendingPlan(root, false);
        return;
      }
      dailyUiApplyPlan(root, isEnabled);
    }, delay);
  }

  function dailyUiSidebarSelector(id) {
    if (id.startsWith("section:")) {
      const headings = dailyUiSections[id.slice(8)];
      return Array.isArray(headings) ? headings.map((heading) => `[data-app-action-sidebar-scroll] [data-app-action-sidebar-section-heading="${heading}"]`).join(",") : "";
    }
    if (!/^builtin:[a-z][a-z0-9-]{0,63}$/.test(id) || /:(?:home|new-chat|settings|search)$/.test(id)) return "";
    return `:is([data-app-action-sidebar-scroll],nav[data-app-navigation-rail]) [data-sidebar-destination="${id}"]:not([data-codex-plus-sidebar-nav] *)`;
  }

  function dailyUiSidebarChoices() {
    const choices = new Map();
    for (const node of document.querySelectorAll(':is([data-app-action-sidebar-scroll],nav[data-app-navigation-rail]) [data-sidebar-destination^="builtin:"]')) {
      const id = node.dataset.sidebarDestination;
      const label = (node.getAttribute("aria-label") || node.textContent || "").trim();
      if (!node.closest('[data-codex-plus-sidebar-nav]') && dailyUiSidebarSelector(id) && label) choices.set(id, label);
    }
    choices.set("section:projects", "项目列表");
    choices.set("section:recents", "最近会话");
    return choices;
  }

  function dailyUiProjectPath(raw) {
    const value = String(raw ?? "").trim();
    if (!value) return null;
    const valid = isWindowsPlatformForDailyUi() ? /^[A-Za-z]:[\\/]/.test(value) || /^\\\\[^\\]+\\[^\\]+/.test(value) : value.startsWith("/");
    if (!valid || /[\x00-\x1f]/.test(value)) throw new Error("请输入本机目录的绝对路径");
    return value;
  }

  function isWindowsPlatformForDailyUi() {
    return /win/i.test(navigator.userAgentData?.platform || navigator.platform || "");
  }

  async function dailyUiProjectControl(container) {
    const input = dailyUiElement("input", "codex-plus-width-input codex-plus-daily-project-path");
    input.type = "text";
    input.placeholder = "桌面默认目录";
    input.setAttribute("aria-label", "新建项目默认目录");
    const status = dailyUiElement("div", "codex-plus-row-description codex-plus-daily-status");
    status.setAttribute("role", "status");
    let previous;
    const settingKey = "defaultProjectParent";
    let busy = true;
    let loaded = false;
    const update = () => {
      input.disabled = busy || !loaded;
      save.disabled = busy || !loaded || input.value.trim() === (previous || "");
      retry.disabled = busy;
      retry.hidden = loaded;
    };
    const save = dailyUiButton("保存目录", async () => {
      if (busy || !loaded) return;
      busy = true;
      update();
      try {
        const value = dailyUiProjectPath(input.value);
        if ((await readCodexAppSetting(settingKey) ?? null) !== previous) throw new Error("目录已被更改，请重新打开设置");
        await writeCodexAppSetting(settingKey, value);
        if ((await readCodexAppSetting(settingKey) ?? null) !== value) throw new Error("桌面返回的目录与所选值不同");
        previous = value;
        input.value = value || "";
        status.textContent = "已保存，新建本地项目会使用此目录。";
      } catch (error) { status.textContent = error?.message || "保存目录失败"; }
      finally { busy = false; update(); }
    });
    const load = async () => {
      busy = true;
      status.textContent = "";
      update();
      try {
        previous = await readCodexAppSetting(settingKey) ?? null;
        input.value = previous || "";
        loaded = true;
        status.textContent = "";
      } catch {
        loaded = false;
        status.textContent = "读取本地桌面设置失败，请重试。";
      } finally {
        busy = false;
        update();
      }
    };
    const retry = dailyUiButton("重试", () => void load());
    retry.hidden = true;
    input.addEventListener("input", update);
    const controls = dailyUiElement("div", "codex-plus-daily-project-controls");
    controls.append(input, save, retry);
    dailyUiRow(container, "新建项目默认目录", "用于从头创建本地项目。清空并保存可恢复桌面默认目录。", controls);
    container.appendChild(status);
    await load();
  }

  function dailyUiBookmark(message) {
    const scroller = message?.element?.closest(".thread-scroll-container");
    if (!scroller || scroller.closest('[data-app-shell-active-page="false"]')) return null;
    const ref = currentSessionRef();
    const thread = normalizedCodexThreadUuid(message.conversationId || dailyUiMountedThread(scroller));
    const anchor = message.id;
    if (!thread || typeof anchor !== "string" || !anchor || anchor.length > 512 || !["assistant", "user"].includes(message.role)) return null;
    const host = ref.session_id === thread ? ref.host_id || null : null;
    const turn = normalizedCodexThreadUuid(message.turnId);
    const offset = Math.abs(scroller.scrollTop);
    const position = offset / Math.max(1, scroller.scrollHeight - scroller.clientHeight);
    return { thread, host, turn, anchor, role: message.role, title: Array.from(String(message.text || "").trim()).slice(0, 96).join(""), offset, position: Math.min(1, position), date: Date.now() };
  }

  function dailyUiMountedThread(scroller) {
    return normalizedCodexThreadUuid(scroller?.querySelector('[data-above-composer-conversation-id]')?.getAttribute('data-above-composer-conversation-id')
      || scroller?.querySelector('[data-response-annotation-conversation]')?.getAttribute('data-response-annotation-conversation'));
  }

  function dailyUiNavigateToMark(mark) {
    const scroller = currentThreadScroller();
    if (dailyUiMountedThread(scroller) === mark.thread && !scroller.closest('[data-app-shell-active-page="false"]')) return true;
    if (mark.host === "local") {
      dailyUiDispatchHostMessage({ type: "navigate-to-route", path: `/local/${mark.thread}` });
      return true;
    }
    for (const row of sessionRows()) {
      const ref = sessionRefFromRow(row);
      if (ref.session_id === mark.thread && (!mark.host || ref.host_id === mark.host)) { row.click(); return true; }
    }
    showToast("请从原主机打开此会话，再打开书签以定位消息", { type: "warn" });
    return false;
  }

  function dailyUiBookmarkKey(mark) {
    return `${dailyUiBookmarkPrefix}${mark.thread}:${mark.role}:${encodeURIComponent(mark.anchor)}`;
  }

  function dailyUiPageDirection(scroller, turn) {
    if (!turn) return 0;
    const railItems = scroller.closest("main")?.querySelectorAll('button[data-thread-user-message-navigation-item-id]');
    if (!railItems?.length) return 0;
    const order = new Map(Array.from(railItems, (item, index) => [item.dataset.threadUserMessageNavigationItemId.split(":")[0], index]));
    const wanted = order.get(turn);
    if (wanted === undefined) return 0;
    const mounted = Array.from(scroller.querySelectorAll('[data-content-search-unit-key]'), (item) => order.get(item.dataset.contentSearchUnitKey.split(":")[0])).filter(Number.isFinite);
    if (!mounted.length) return 0;
    if (wanted < Math.min(...mounted)) return -1;
    if (wanted > Math.max(...mounted)) return 1;
    return 0;
  }

  function dailyUiScrollToMark(mark, done) {
    const deadline = Date.now() + 20000;
    let attempts = 0;
    let lastPositionAt = 0;
    let usedNavigationRail = false;
    let timer = 0;
    const cancel = () => { clearTimeout(timer); done(); };
    const locate = () => {
      const scroller = currentThreadScroller();
      if (scroller && dailyUiMountedThread(scroller) === mark.thread) {
        cancelThreadScrollRestoreForUserIntent(mark.thread);
        const attribute = mark.role === "assistant" ? "data-response-annotation-target" : "data-content-search-unit-key";
        const target = scroller.querySelector(`[${attribute}="${CSS.escape(mark.anchor)}"]`);
        if (target) { target.scrollIntoView({ block: "center", behavior: "instant" }); cancel(); return; }
        if (!usedNavigationRail && normalizedCodexThreadUuid(mark.turn)) {
          const rail = scroller.closest("main")?.querySelector(`button[data-thread-user-message-navigation-item-id^="${CSS.escape(mark.turn)}:"]`);
          if (rail) { usedNavigationRail = true; lastPositionAt = Date.now() + 800; rail.click(); }
        }
        if (Date.now() - lastPositionAt > 320 && scroller.scrollHeight > scroller.clientHeight) {
          const distance = scroller.scrollHeight - scroller.clientHeight;
          const direction = dailyUiPageDirection(scroller, mark.turn);
          const reversed = threadScrollIsReversed(scroller);
          const fraction = Math.min(1, Math.max(0, Number(mark.position) || 0));
          const stride = Math.ceil(Math.max(0, attempts - 1) / 2) * scroller.clientHeight * .85;
          const position = attempts === 1 && Number.isFinite(mark.offset) ? mark.offset
            : fraction * distance + (attempts % 2 === 0 ? stride : -stride);
          if (direction < 0) scroller.scrollTop = reversed ? -distance : 0;
          else if (direction > 0) scroller.scrollTop = reversed ? 0 : distance;
          else scroller.scrollTop = (reversed ? -1 : 1) * Math.min(distance, Math.max(0, position));
          attempts += 1;
          lastPositionAt = Date.now();
        }
      }
      if (Date.now() >= deadline) { showToast("未找到书签对应的消息，请确认原会话仍可用", { type: "warn" }); cancel(); return; }
      timer = setTimeout(locate, 90);
    };
    timer = setTimeout(locate, 50);
    return cancel;
  }

  function codexPlusDailyUiExtension(ctx) {
    let hidden = ctx.storage.get("hiddenSidebar", {});
    const sidebarStyle = dailyUiElement("style");
    function syncSidebar() {
      hidden = ctx.storage.get("hiddenSidebar", {});
      const selectors = Object.keys(hidden || {}).map(dailyUiSidebarSelector).filter(Boolean);
      const content = selectors.length ? `${selectors.join(",")} { display: none !important; }` : "";
      if (sidebarStyle.textContent !== content) sidebarStyle.textContent = content;
      if (content && !sidebarStyle.isConnected) document.head.appendChild(sidebarStyle);
      if (!content && sidebarStyle.isConnected) sidebarStyle.remove();
    }
    const pendingPlanRoots = new Set();
    const clearAllPendingPlans = () => {
      for (const root of pendingPlanRoots) dailyUiClearPendingPlan(root, false);
      pendingPlanRoots.clear();
    };
    const isPlanEnabled = () => ctx.storage.get("defaultPlan", false) === true;
    const plan = () => {
      if (!isPlanEnabled()) {
        clearAllPendingPlans();
        return;
      }
      for (const root of pendingPlanRoots) {
        if (!root.isConnected || !dailyUiPlanPending.has(root)) pendingPlanRoots.delete(root);
      }
      for (const root of document.querySelectorAll('main [data-codex-composer-root][data-composer-placement="home"]')) {
        dailyUiApplyPlan(root, isPlanEnabled);
        if (dailyUiPlanPending.has(root)) pendingPlanRoots.add(root);
        else pendingPlanRoots.delete(root);
      }
    };
    let pendingJump;
    let unregisterAction;
    function syncActions() {
      if (ctx.storage.get("bookmarksEnabled", false) !== true) { unregisterAction?.(); unregisterAction = null; return; }
      if (unregisterAction) return;
      unregisterAction = ctx.registerMessageAction({ id: "toggle-bookmark", label: "添加或移除消息书签",
        icon: '<svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"><path d="M4 3.4c0-.8.5-1.2 1.2-1.2h5.6c.7 0 1.2.4 1.2 1.2v10.3L8 11l-4 2.7z"/></svg>', roles: ["user","assistant"],
        onActivate({ message }) {
          const mark = dailyUiBookmark(message);
          if (!mark) { showToast("这条消息尚无可定位的会话或消息编号", { type: "warn" }); return; }
          const key = dailyUiBookmarkKey(mark);
          try {
            const exists = ctx.storage.get(key) !== null;
            if (exists) ctx.storage.remove(key); else ctx.storage.set(key, mark);
            showToast(exists ? "已移除书签" : "已添加消息书签");
          } catch { showToast("无法保存书签", { type: "error" }); }
        },
      });
    }
    function bookmarks(container) {
      container.replaceChildren();
      const list = ctx.storage.keys().filter((key) => key.startsWith(dailyUiBookmarkPrefix)).map((key) => [key, ctx.storage.get(key)])
        .filter(([,mark]) => mark && normalizedCodexThreadUuid(mark.thread) === mark.thread && typeof mark.anchor === "string" && mark.anchor.length <= 512)
        .sort((left,right) => right[1].date - left[1].date);
      if (!list.length) {
        const emptyRow = dailyUiElement("div", "codex-plus-row");
        emptyRow.appendChild(dailyUiElement("div", "codex-plus-row-description", "在消息操作栏点击书签即可收藏。"));
        container.appendChild(emptyRow);
      }
      for (const [key,mark] of list) {
        const actions = dailyUiElement("div", "codex-plus-daily-project-controls");
        actions.append(
          dailyUiButton("打开", () => {
            pendingJump?.();
            if (!dailyUiNavigateToMark(mark)) {
              returnFromCodexPlusPage();
              return;
            }
            closeCodexPlusPageAfterNativeNavigation();
            pendingJump = dailyUiScrollToMark(mark, () => { pendingJump = null; });
          }),
          dailyUiButton("移除", () => { ctx.storage.remove(key); bookmarks(container); }),
        );
        dailyUiRow(container, mark.title || (mark.role === "user" ? "用户消息" : "助手消息"), `会话 ${mark.thread.slice(0,8)}`, actions);
      }
    }
    ctx.registerSettingsSection({ id: "daily-ui", title: "界面与日常操作", order: 45, render({ container }) {
      container.replaceChildren();
      const root = dailyUiElement("div", "codex-plus-daily-ui");
      container.appendChild(root);

      const generalCard = dailyUiElement("div", "codex-plus-settings-card");
      root.appendChild(generalCard);
      dailyUiRow(generalCard, "新任务默认 Plan 模式", "在空白的新任务中开启计划模式，可在输入框里随时切换。",
        dailyUiSwitch("新任务默认 Plan 模式", ctx.storage.get("defaultPlan", false) === true, (enabled) => { ctx.storage.set("defaultPlan", enabled); plan(); }));
      void dailyUiProjectControl(generalCard);

      const navSection = dailyUiElement("section", "codex-plus-daily-section");
      root.appendChild(navSection);
      const renderSidebar = () => {
        navSection.replaceChildren(dailyUiElement("h3", "codex-plus-daily-heading", "侧栏显示项目"));
        const navCard = dailyUiElement("div", "codex-plus-settings-card");
        navSection.appendChild(navCard);
        const choices = dailyUiSidebarChoices();
        for (const [id,label] of Object.entries(hidden || {})) if (dailyUiSidebarSelector(id) && !choices.has(id)) choices.set(id, String(label));
        for (const [id,label] of choices) dailyUiRow(navCard, label, "", dailyUiSwitch(label, !Object.hasOwn(hidden || {}, id), (visible) => {
          const next = { ...ctx.storage.get("hiddenSidebar", {}) };
          if (visible) delete next[id]; else next[id] = label;
          ctx.storage.set("hiddenSidebar", next);
          syncSidebar();
        }));
        dailyUiRow(navCard, "恢复默认侧栏", "重新显示所有被隐藏的侧栏项目。",
          dailyUiButton("恢复全部侧栏项目", () => { ctx.storage.remove("hiddenSidebar"); syncSidebar(); renderSidebar(); }));
      };
      renderSidebar();

      const bookmarkSection = dailyUiElement("section", "codex-plus-daily-section");
      bookmarkSection.appendChild(dailyUiElement("h3", "codex-plus-daily-heading", "消息书签"));
      const bookmarkCard = dailyUiElement("div", "codex-plus-settings-card");
      bookmarkSection.appendChild(bookmarkCard);
      const saved = dailyUiElement("div", "codex-plus-daily-bookmarks");
      dailyUiRow(bookmarkCard, "启用消息书签", "将消息位置和简短摘录保存在本机。", dailyUiSwitch("消息书签", ctx.storage.get("bookmarksEnabled",false) === true,
        (enabled) => { ctx.storage.set("bookmarksEnabled", enabled); syncActions(); bookmarks(saved); }));
      bookmarkCard.appendChild(saved);
      root.appendChild(bookmarkSection);
      bookmarks(saved);
    } });
    ctx.onScan(plan, { phase: "light" });
    ctx.listen(window, "storage", () => { syncSidebar(); syncActions(); plan(); });
    ctx.listen(window, "wheel", () => pendingJump?.(), { capture: true, passive: true });
    ctx.listen(window, "touchstart", () => pendingJump?.(), { capture: true, passive: true });
    ctx.listen(window, "keydown", () => pendingJump?.(), { capture: true });
    ctx.effect(() => { syncSidebar(); syncActions(); plan(); return () => { sidebarStyle.remove(); pendingJump?.(); clearAllPendingPlans(); }; });
  }
