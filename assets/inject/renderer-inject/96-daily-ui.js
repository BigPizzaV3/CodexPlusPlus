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

  // 只采用客户端正在订阅的账号与主额度查询，不读取供应商池、图片额度或账号凭据。
  function dailyUiCurrentAccount(cache) {
    const ids = new Set();
    for (const q of cache?.findAll?.({ queryKey: ["accounts"] }) || []) {
      const [scope, kind, id] = q.queryKey || [];
      if (scope === "accounts" && (kind === "optimized" || kind === "settings") && q.isActive?.()
          && typeof id === "string" && id && id !== "acc-local") ids.add(id);
    }
    return ids.size === 1 ? [...ids][0] : "";
  }

  function dailyUiQuotaReading(query, account, now) {
    const state = query?.state;
    if (!account || state?.status !== "success" || !query.isActive?.() || query.queryKey?.length !== 1
        || query.queryKey[0] !== "rate-limit-status" || !Number.isFinite(state.dataUpdatedAt)
        || state.dataUpdatedAt > now || now - state.dataUpdatedAt > 600000) return [];
    const data = state.data?.data ?? state.data;
    if (data?.account_id !== account) return [];
    const windows = new Map();
    for (const key of ["primary_window", "secondary_window"]) {
      const w = data.rate_limit?.[key];
      const seconds = w?.limit_window_seconds;
      if (![18000, 604800].includes(seconds) || !Number.isFinite(w.used_percent) || w.used_percent < 0 || w.used_percent > 100) continue;
      const reset = Number.isSafeInteger(w.reset_at) ? w.reset_at * 1000
        : Number.isSafeInteger(w.reset_after_seconds) ? state.dataUpdatedAt + w.reset_after_seconds * 1000 : null;
      if (reset !== null && (!Number.isSafeInteger(reset) || reset <= now)) continue;
      windows.set(seconds, { seconds, left: Math.round((100 - w.used_percent) * 10) / 10, reset });
    }
    return [...windows.values()].sort((a,b) => a.seconds - b.seconds);
  }

  function dailyUiQuotaPanel(ctx) {
    let cache, release, clock, cooldown = 0, lastAccount = "", disposed = false;
    const clear = () => document.querySelector?.("[data-codex-plus-quota]")?.remove();
    const stop = () => {
      release?.(); release = cache = undefined;
      if (clock) clearInterval(clock);
      clock = undefined; clear();
    };
    const query = () => cache?.find?.({ queryKey: ["rate-limit-status"], exact: true });
    const refresh = () => {
      const q = query();
      if (disposed || document.hidden || !dailyUiCurrentAccount(cache) || !q?.isActive?.() || q.state.fetchStatus === "fetching"
          || typeof q.fetch !== "function" || cooldown > Date.now()) return;
      cooldown = Date.now() + 15000;
      try { void Promise.resolve(q.fetch()).catch(() => {}); } catch {}
    };
    const draw = () => {
      if (disposed) return;
      const account = dailyUiCurrentAccount(cache);
      const position = ctx.storage.get("quotaPosition", "sidebar");
      const top = position === "toolbar" && innerWidth >= 700 ? codexPlusSidePanelToolbar() : null;
      const composer = position === "composer" ? [...document.querySelectorAll("[data-codex-composer-root]")]
        .find(node => node.offsetWidth >= 220 && !node.closest('[data-app-shell-active-page="false"]')) : null;
      const nav = document.querySelector?.('nav[aria-label="聊天历史记录"], nav[aria-label="Chat history"], aside.app-shell-left-panel nav:not([data-app-navigation-rail])');
      const sidebar = nav?.parentElement?.classList.contains("sidebar-navigation") && nav.getBoundingClientRect().width >= 190 ? nav : null;
      const host = top?.host || composer || sidebar?.parentElement;
      if (!account || !host) return clear();
      const slot = top?.host ? "toolbar" : composer ? "composer" : "sidebar";
      const compact = slot === "toolbar" || ctx.storage.get("quotaCompact", false) === true;
      const warn = ctx.storage.get("quotaWarning", true) === true;
      if (account !== lastAccount) { lastAccount = account; cooldown = 0; clear(); }
      const now = Date.now(), items = dailyUiQuotaReading(query(), account, now);
      // 轻量双语入口：英文界面用英文，繁中按词典转换（未命中回退简中），简中用原文。
      const l = typeof codexPlusL === "function" ? codexPlusL : (zh) => zh;
      const lang = typeof codexPlusUiLanguage === "function" ? codexPlusUiLanguage() : "";
      const rows = items.map(w => {
        const duration = w.seconds === 18000 ? l("5 小时", "5h") : l("每周", "Week");
        const minutes = w.reset == null ? null : Math.ceil((w.reset - now) / 60000);
        const remaining = minutes == null ? "" : minutes >= 1440 ? `${Math.floor(minutes/1440)}d ${Math.floor(minutes%1440/60)}h`
          : minutes >= 60 ? `${Math.floor(minutes/60)}h ${minutes%60}m` : `${minutes}m`;
        return { ...w, duration, remaining };
      });
      const key = JSON.stringify([rows, lang, slot, compact, warn]);
      let panel = document.querySelector("[data-codex-plus-quota]");
      if (panel && panel.parentElement !== host) { panel.remove(); panel = null; }
      if (panel?.__quotaKey === key) return;
      if (!panel) {
        panel = dailyUiElement("button", "codex-plus-quota");
        panel.type = "button";
        panel.dataset.codexPlusQuota = "true";
        panel.addEventListener("click", refresh);
        const before = top?.before || (slot === "sidebar" ? sidebar.nextElementSibling : null);
        host.insertBefore(panel, before?.parentNode === host ? before : null);
      }
      panel.__quotaKey = key;
      panel.dataset.slot = slot;
      panel.dataset.compact = String(compact || !rows.length);
      const label = l("ChatGPT 剩余额度 · 点击刷新", "ChatGPT remaining · Click to refresh");
      panel.title = [label, ...rows.map(row => `${row.duration} ${row.left}%${row.reset ? ` · ${l("重置", "Resets")} ${new Date(row.reset).toLocaleString()}` : ""}`)].join("\n");
      panel.setAttribute("aria-label", panel.title);
      panel.replaceChildren();
      if (!rows.length) panel.textContent = l("额度暂不可用 · 刷新", "Quota unavailable · Refresh");
      for (const { duration, remaining, left } of rows) {
        const meter = dailyUiElement("span", "codex-plus-quota-track");
        const fill = dailyUiElement("span");
        fill.style.width = `${left}%`;
        meter.appendChild(fill);
        const value = dailyUiElement("span", "", `${left}%`);
        if (warn && left <= 10) {
          value.dataset.low = "true";
          value.textContent = `! ${left}%`;
        }
        panel.append(dailyUiElement("span", "", duration));
        if (!compact) panel.append(meter);
        panel.append(value);
        if (!compact) panel.append(dailyUiElement("span", "", remaining));
      }
    };
    const sync = () => {
      if (disposed || !ctx.storage.get("quotaPanel", false)) { if (cache) stop(); return; }
      const next = findCodexQueryClient()?.getQueryCache?.();
      if (next !== cache) {
        stop(); cache = next;
        release = cache?.subscribe?.(({ query }) => {
          if (["rate-limit-status", "accounts"].includes(query?.queryKey?.[0])) draw();
        });
        if (next) clock = setInterval(() => {
          if (document.hidden) return;
          draw();
          const minutes = Number(ctx.storage.get("quotaRefresh", "5"));
          const interval = [1, 5, 10].includes(minutes) ? minutes : 5;
          if (Date.now() - (query()?.state?.dataUpdatedAt || 0) >= interval * 60000) refresh();
        }, 60000);
      }
      draw();
    };
    ctx.on?.("codex/turn/completed", () => { if (cache) refresh(); });
    return { sync, dispose() { disposed = true; stop(); } };
  }

  // 项目索引独立于原生项目注册表。仅读取本机项目及会话元信息，不创建、移动或信任目录。
  function dailyUiIndexProjects(projects, threads) {
    const result = new Map(), roots = new Map(), seen = new Set();
    const normalize = raw => {
      if (typeof raw !== "string" || !/^(?:\/|[A-Za-z]:[\\/])/.test(raw) || /[\x00-\x1f]/.test(raw)) return "";
      // 去掉末尾斜杠后盘符根目录只剩 `C:`，大小写折叠也依赖盘符后的斜杠。
      let path = raw.replace(/\\/g, "/");
      if (path !== "/") path = path.replace(/\/+$/, "");
      if (/^[A-Za-z]:$/.test(path)) path += "/";
      if (!path || path.startsWith("//") || path.split("/").some(p => p === ".." || p === ".")) return "";
      return /^[A-Za-z]:\//.test(path) ? path.toLowerCase() : path;
    };
    const folderName = path => path === "/" ? "/" : (path.split("/").filter(Boolean).at(-1) || path);
    for (const p of projects) {
      const id = p?.projectId || p?.id;
      if (typeof id !== "string" || !id || p.archived || (p.hostId && p.hostId !== "local")) continue;
      const paths = (Array.isArray(p.rootPaths) ? p.rootPaths : [p.cwd]).map(normalize).filter(Boolean);
      if (!paths.length) continue;
      const key = "p:" + id;
      for (const path of paths) roots.set(path, roots.has(path) && roots.get(path) !== key ? null : key);
      result.set(key, { key, label: String(p.name || p.label || folderName(paths[0])), path: paths[0], threads: [] });
    }
    for (const t of threads) {
      const thread = normalizedCodexThreadUuid(t?.id);
      if (!thread || seen.has(thread) || t.ephemeral || t.parentThreadId || t.attachedToThreadId || t.archived
          || (t.hostId && t.hostId !== "local") || typeof t.source === "object") continue;
      const path = normalize(t.cwd);
      if (!path) continue;
      const known = result.has("p:" + t.projectId) ? "p:" + t.projectId : roots.get(path);
      // 原生无项目会话可能各有一个自动生成的工作目录，不将它们变成几百个空项目。
      if (!known && (known === null || (t.source === "vscode" && t.originator === "Codex Desktop"))) continue;
      const key = known || "d:" + path;
      if (!result.has(key)) result.set(key, { key, label: folderName(path), path, threads: [] });
      const title = String(t.name || t.preview || "").trim().split(/\r?\n/)[0].slice(0, 100);
      result.get(key).threads.push({ thread, title: title || thread.slice(0, 8) });
      seen.add(thread);
    }
    return [...result.values()];
  }

  function dailyUiMoveEntry(ids, id, target) {
    const next = ids.filter(value => value !== id);
    const index = next.indexOf(target);
    next.splice(index < 0 ? next.length : index, 0, id);
    return next;
  }

  function dailyUiProjectIndex(ctx) {
    let open = false, generation = 0, loaded = false, busy = false, partial = false;
    let items = [], owner = "", storageKey = "", query = "", dragged, error = "";
    const expanded = new Set();
    const empty = () => ({ groups: [], assignments: {}, order: [], folded: [], marked: [] });
    let prefs = empty();
    const account = () => dailyUiCurrentAccount(findCodexQueryClient()?.getQueryCache?.());
    const digest = async text => Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text))))
      .map(byte => byte.toString(16).padStart(2, "0")).join("");
    const panel = () => document.querySelector?.("[data-codex-plus-project-index]");
    const button = (text, title, action) => {
      const el = dailyUiElement("button", "", text);
      el.type = "button"; el.title = title; el.setAttribute("aria-label", title);
      el.addEventListener("click", e => { e.stopPropagation(); action(); });
      return el;
    };
    const save = next => {
      if (owner !== account()) return reset();
      try { if (storageKey) ctx.storage.set(storageKey, next); prefs = next; render(); }
      catch { showToast("保存设置失败，请重试", { type: "error" }); }
    };
    const toggle = (key, id) => save({ ...prefs, [key]: prefs[key].includes(id) ? prefs[key].filter(v => v !== id) : [...prefs[key], id] });
    const movable = (el, key, group) => {
      el.draggable = Boolean(key);
      el.addEventListener("dragstart", e => {
        e.stopPropagation(); dragged = { key, group }; e.dataTransfer.effectAllowed = "move";
        e.dataTransfer.setData("text/plain", "Codex++");
      });
      el.addEventListener("dragend", () => { dragged = null; });
      el.addEventListener("dragover", e => { if (dragged) { e.preventDefault(); e.stopPropagation(); } });
      el.addEventListener("drop", e => {
        if (!dragged) return;
        e.preventDefault(); e.stopPropagation();
        const from = dragged; dragged = null;
        if (from.key === key) return;
        if (from.key.startsWith("g:")) {
          if (group === from.key) return;
          const ids = dailyUiMoveEntry(prefs.groups.map(g => g.id), from.key, group);
          save({ ...prefs, groups: ids.map(id => prefs.groups.find(g => g.id === id)) });
        } else {
          const order = [...new Set([...prefs.order, ...items.map(item => item.id)])];
          save({ ...prefs, assignments: { ...prefs.assignments, [from.key]: group }, order: dailyUiMoveEntry(order, from.key, key) });
        }
      });
    };
    const show = (box, node, id, name, group) => {
      const marked = prefs.marked.includes(id);
      node.className = "cpp-index-row";
      node.dataset.marked = String(marked);
      if (id) {
        const star = button(marked ? "★" : "☆", `${marked ? "取消标记" : "标记"} ${name}`, () => toggle("marked", id));
        star.setAttribute("aria-pressed", String(marked)); node.append(star);
      }
      movable(node, id, group); box.append(node);
    };
    const redraw = box => {
      box.replaceChildren();
      if (busy || error) { box.append(dailyUiElement("div", "cpp-index-hint", error || "读取中…")); return; }
      const search = query.trim().toLowerCase();
      const rank = id => { const i = prefs.order.indexOf(id); return i < 0 ? Number.MAX_SAFE_INTEGER : i; };
      const sorted = [...items].sort((a,b) => rank(a.id) - rank(b.id));
      const groups = [...prefs.groups, { id: "", label: "未分组" }];
      for (const group of groups) {
        const members = sorted.filter(item => (prefs.assignments[item.id] || "") === group.id
          && (!search || `${group.label} ${item.label} ${item.path}`.toLowerCase().includes(search)));
        if (search && !members.length) continue;
        const collapsed = !search && prefs.folded.includes(group.id);
        const row = dailyUiElement("div");
        const header = button(`${collapsed ? "›" : "⌄"} ${group.label} (${members.length})`, group.label, () => toggle("folded", group.id));
        header.setAttribute("aria-expanded", String(!collapsed)); row.append(header);
        if (group.id && !items.some(item => prefs.assignments[item.id] === group.id)) {
          row.append(button("×", "移除空分组", () => save({ ...prefs, groups: prefs.groups.filter(g => g !== group),
            assignments: Object.fromEntries(Object.entries(prefs.assignments).filter(([,v]) => v !== group.id)) })));
        }
        show(box, row, group.id, group.label, group.id);
        if (collapsed) continue;
        for (const item of members) {
          const project = dailyUiElement("div");
          const title = button(`${expanded.has(item.id) ? "⌄" : "›"} ${item.label} (${item.threads.length})`, item.path, () => {
            if (expanded.has(item.id)) expanded.delete(item.id); else expanded.add(item.id);
            redraw(box);
          });
          title.setAttribute("aria-expanded", String(expanded.has(item.id))); project.append(title);
          if (prefs.groups.length) project.append(button("⋯", `移动 ${item.label}`, () => {
            if (project.nextElementSibling?.classList.contains("cpp-index-choices")) { project.nextElementSibling.remove(); return; }
            const choices = dailyUiElement("div", "cpp-index-choices");
            for (const g of groups) choices.append(button(g.label, g.label, () => save({ ...prefs, assignments: { ...prefs.assignments, [item.id]: g.id } })));
            project.after(choices);
          }));
          show(box, project, item.id, item.label, group.id);
          if (!expanded.has(item.id)) continue;
          for (const t of item.threads) box.append(button(t.title, t.title, () => {
            if (account() !== owner) return reset();
            const native = sessionRows().find(n => { const ref = sessionRefFromRow(n); return ref?.session_id === t.thread && ref.host_id === "local"; });
            if (native) native.click(); else dailyUiNavigateToMark({ thread: t.thread, host: "local" });
          }));
          if (!item.threads.length) box.append(dailyUiElement("div", "cpp-index-hint", "暂无本地会话"));
        }
      }
      if (!box.childElementCount) box.append(dailyUiElement("div", "cpp-index-hint", "没有匹配的项目"));
      if (partial) box.append(dailyUiElement("div", "cpp-index-hint", "仅显示最近 1,000 个会话"));
    };
    function render() {
      const root = panel(); if (!root) return;
      root.replaceChildren();
      const header = dailyUiElement("div", "cpp-index-row");
      const trigger = button(open ? "⌄ 项目分组" : "› 项目分组", "项目分组", () => {
        open = !open;
        if (open && !loaded && !busy) void load(); else render();
      });
      trigger.setAttribute("aria-expanded", String(open)); header.append(trigger); root.append(header);
      if (!open) return;
      const refresh = button("↻", "刷新本地项目", load); refresh.disabled = busy; header.append(refresh);
      const input = dailyUiElement("input", "cpp-index-search"); input.placeholder = "搜索项目或分组"; input.value = query;
      input.setAttribute("aria-label", input.placeholder);
      const box = dailyUiElement("div", "cpp-index-items");
      input.addEventListener("input", () => { query = input.value; redraw(box); });
      const add = button("+", "新建分组", () => {
        const form = dailyUiElement("form", "cpp-index-row");
        const name = dailyUiElement("input", "cpp-index-search");
        name.placeholder = "输入新分组名"; name.maxLength = 40; name.setAttribute("aria-label", name.placeholder);
        const create = () => {
          const label = name.value.trim();
          if (!label || label === "未分组" || prefs.groups.some(g => g.label === label)) { name.focus(); name.select(); return; }
          query = ""; save({ ...prefs, groups: [...prefs.groups, { id: "g:" + crypto.randomUUID(), label }] });
        };
        form.addEventListener("submit", e => { e.preventDefault(); create(); });
        form.append(name, button("✓", "保存分组", create), button("×", "取消", render));
        input.replaceWith(form); name.focus(); add.disabled = true;
      });
      add.disabled = !loaded || busy; header.append(add);
      if (!busy && !error) root.append(input);
      root.append(box); redraw(box);
    }
    async function load() {
      if (busy || !open) return;
      const stamp = ++generation;
      owner = account(); busy = true; error = ""; render();
      const current = () => stamp === generation && account() === owner;
      try {
        const response = await codexPlusRemoteSession("projects", {});
        if (!Array.isArray(response?.value)) throw Error();
        const threads = [], cursors = new Set();
        let cursor = null;
        do {
          if (!current()) return;
          const page = (await codexPlusRemoteSession("list", { cursor }))?.value;
          if (!Array.isArray(page?.data)) throw Error();
          threads.push(...page.data); cursor = page.nextCursor;
          if (cursor && cursors.has(cursor)) throw Error();
          cursors.add(cursor);
        } while (cursor && cursors.size < 20 && threads.length < 1000);
        const projects = dailyUiIndexProjects(response.value, threads);
        const next = await Promise.all(projects.map(async item => ({ ...item, id: await digest(item.key) })));
        const key = owner ? `projects:${await digest(owner)}` : "";
        if (!current()) return;
        const saved = key ? ctx.storage.get(key, null) : null;
        if (key) prefs = saved && ["groups", "folded", "order", "marked"].every(field => Array.isArray(saved[field])) && saved.assignments ? saved : empty();
        storageKey = key; items = next; partial = !!cursor; loaded = true;
      } catch { if (current()) error = "本地项目暂不可用，请刷新"; }
      finally { if (stamp === generation) { busy = false; if (current()) render(); else reset(); } }
    }
    function reset() {
      generation++; open = loaded = busy = false; dragged = null; items = []; owner = query = storageKey = error = "";
      expanded.clear(); prefs = empty(); panel()?.remove();
    }
    function sync() {
      if (!ctx.storage.get("projectIndex", false)) { if (busy || open || loaded || panel()) reset(); return; }
      if ((busy || loaded) && owner !== account()) reset();
      const section = document.querySelector('[data-app-action-sidebar-section-heading="Projects"], [data-app-action-sidebar-section-heading="项目"], [data-app-action-sidebar-section-heading="專案"]');
      if (!section || !section.offsetWidth || panel()?.parentElement === section.parentElement) return;
      panel()?.remove();
      const node = dailyUiElement("div", "codex-plus-project-index");
      node.dataset.codexPlusProjectIndex = "true";
      section.before(node); render();
    }
    ctx.listen(window, "keydown", e => {
      if (!e.target?.closest?.("[data-codex-plus-project-index] input")) return;
      e.stopPropagation();
      if (e.isComposing) return;
      if (e.key === "Enter" && e.target.form) { e.preventDefault(); e.target.form.requestSubmit(); }
      if (e.key === "Escape") { if (!e.target.form) open = false; render(); }
    }, { capture: true });
    // 从外部 CLI 返回桌面时不一定会收到 thread/started，按焦点补一次只读刷新。
    let focusedAt = 0;
    ctx.listen(window, "focus", () => {
      if (!open || busy || Date.now() - focusedAt < 15000 || panel()?.contains(document.activeElement)) return;
      focusedAt = Date.now(); void load();
    });
    ctx.on?.("codex/thread/started", () => { if (open && !busy) void load(); else loaded = false; });
    return { sync, dispose: reset };
  }

  function codexPlusDailyUiExtension(ctx) {
    const projects = dailyUiProjectIndex(ctx);
    const quota = dailyUiQuotaPanel(ctx);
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
      const quotaOptions = dailyUiElement("div", "codex-plus-quota-options");
      const quotaEnabled = ctx.storage.get("quotaPanel", false) === true;
      dailyUiRow(generalCard, "显示 ChatGPT 剩余额度", "按当前登录显示 5 小时和每周余量，点击可刷新。",
        dailyUiSwitch("显示 ChatGPT 剩余额度", quotaEnabled, enabled => {
          ctx.storage.set("quotaPanel", enabled); quotaOptions.hidden = !enabled; quota.sync();
        }));
      const selectQuota = (key, label, options, fallback) => codexPlusCreateSelectMenu({
        value: ctx.storage.get(key, fallback), ariaLabel: label, options,
        onChange: value => { ctx.storage.set(key, value); quota.sync(); },
      }).element;
      quotaOptions.hidden = !quotaEnabled;
      dailyUiRow(quotaOptions, "额度位置", "顶部工具栏使用精简模式，当前位置不可用时回到侧栏。",
        selectQuota("quotaPosition", "额度位置", [["sidebar", "侧栏底部"], ["composer", "输入框下方"], ["toolbar", "顶部工具栏"]], "sidebar"));
      dailyUiRow(quotaOptions, "额度刷新间隔", "会话完成时也会更新。",
        selectQuota("quotaRefresh", "额度刷新间隔", [["1", "1 分钟"], ["5", "5 分钟"], ["10", "10 分钟"]], "5"));
      for (const [key, label, initial] of [["quotaCompact", "精简额度显示", false], ["quotaWarning", "余量不超过 10% 时提醒", true]]) {
        dailyUiRow(quotaOptions, label, "", dailyUiSwitch(label, ctx.storage.get(key, initial) === true, enabled => {
          ctx.storage.set(key, enabled); quota.sync();
        }));
      }
      generalCard.appendChild(quotaOptions);
      dailyUiRow(generalCard, "本地项目分组", "按工作目录归类本机外部会话。拖动分组或项目可排序，不改动原目录。",
        dailyUiSwitch("本地项目分组", ctx.storage.get("projectIndex", false) === true, enabled => { ctx.storage.set("projectIndex", enabled); projects.sync(); }));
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
    ctx.onScan(() => { plan(); quota.sync(); projects.sync(); }, { phase: "light" });
    ctx.listen(window, "storage", () => { syncSidebar(); syncActions(); plan(); quota.sync(); projects.sync(); });
    ctx.listen(window, "wheel", () => pendingJump?.(), { capture: true, passive: true });
    ctx.listen(window, "touchstart", () => pendingJump?.(), { capture: true, passive: true });
    ctx.listen(window, "keydown", () => pendingJump?.(), { capture: true });
    ctx.effect(() => { syncSidebar(); syncActions(); plan(); quota.sync(); projects.sync(); return () => { quota.dispose(); projects.dispose(); sidebarStyle.remove(); pendingJump?.(); clearAllPendingPlans(); }; });
  }
