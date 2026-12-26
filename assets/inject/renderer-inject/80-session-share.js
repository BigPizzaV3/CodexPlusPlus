  function normalizeWorkspacePath(path) {
    const normalized = String(path || "").trim().replace(/\\/g, "/").replace(/\/+$/, "");
    return normalized || String(path || "").trim();
  }

  function sameWorkspacePath(left, right) {
    const leftPath = normalizeWorkspacePath(left);
    const rightPath = normalizeWorkspacePath(right);
    return !!leftPath && !!rightPath && leftPath === rightPath;
  }

  function displayProjectName(path) {
    const trimmed = String(path || "").replace(/\/+$/, "");
    return trimmed.split(/[\\/]+/).filter(Boolean).pop() || trimmed || "未命名项目";
  }

  function normalizeProjectLabel(value) {
    return String(value || "").replace(/\s+/g, " ").trim();
  }

  function projectsSection() {
    return document.querySelector('[data-app-action-sidebar-section-heading="Projects"]');
  }

  // 断开本地服务后，旧聊天可能仍绑定已消失的 custom。不开全局同步也能通过
  // 原生分支保留完整历史；不改原会话、不开自动续跑、不替用户发送下一轮。
  function missingLocalProvider(anchor) {
    // 冷恢复时原生卡片比 model/list 的最终错误早几秒出现，不能依赖后续有 DOM 变更。
    const notice = anchor?.closest("aside")?.textContent || "";
    if (/(模型提供商不可用|Model provider unavailable)/i.test(notice) && /\bcustom\b/.test(notice)) return "custom";
    const cache = codexModelQueryClient()?.getQueryCache?.();
    for (const query of cache?.findAll?.({ queryKey: ["models", "list", "local"] }) || []) {
      if (query.state?.status !== "error" || !query.getObserversCount?.()) continue;
      const source = query.queryKey[6]?.modelProvider;
      if (source === "custom" && /model provider [“"']custom[”"'],? which is no longer configured/i.test(query.state.error?.message)) return source;
    }
    return "";
  }

  async function localContinuationPlan(client, threadId, source) {
    if (await client.getHostId() !== "local") return null;
    const { thread } = await client.sendRequest("thread/read", { threadId, includeTurns: false });
    if (thread?.id !== threadId || thread.modelProvider !== source || thread.ephemeral
        || !["idle", "notLoaded"].includes(thread.status?.type)) return null;
    const { config } = await client.sendRequest("config/read", { cwd: thread.cwd ?? null, includeLayers: false });
    const target = config?.model_provider;
    const model = config?.model;
    if (!target || target === source || config.model_providers?.[source] || !model) return null;
    const provider = config.model_providers?.[target];
    if (!provider && target !== "openai") return null;
    return { target, model, name: provider?.name || target, cwd: thread.cwd };
  }

  async function continueLocalChat(button, threadId) {
    const sameSession = () => {
      const ref = currentSessionRef();
      return codexPlusInjectionStillCurrent() && ref.host_id === "local" && ref.session_id === threadId;
    };
    const current = () => button.isConnected && button.offsetWidth > 0 && sameSession();
    const source = missingLocalProvider(button.previousElementSibling);
    if (!source || !current() || button.disabled) return;
    button.disabled = true;
    const changed = codexPlusL("会话或供应商已变化，请重新确认。", "The chat or provider changed. Please check again.");
    try {
      const client = await codexPlusAppServerClient("local");
      const plan = await localContinuationPlan(client, threadId, source);
      if (!current()) return;
      if (!plan) return showToast(changed, { type: "warn" });
      const identity = codexModelSettingsSource(codexPlusBackendSettings);
      const answer = await codexPlusAsk({
        title: codexPlusL("使用当前供应商继续？", "Continue with the current provider?"),
        message: codexPlusL(
          `新建保留历史的分支，原聊天不变。下次发送时，历史内容可能随请求发给 ${plan.name}（${plan.target} · ${plan.model}）。`,
          `Create a branch with the chat history, keeping the original intact. Your next message may send this history to ${plan.name} (${plan.target} · ${plan.model}).`),
        options: [{ value: "fork", label: codexPlusL("新建分支", "Create branch") }],
      });
      if (answer?.value !== "fork" || !current()) return;
      const next = await localContinuationPlan(client, threadId, source);
      if (!current() || missingLocalProvider(button.previousElementSibling) !== source || identity !== codexModelSettingsSource(codexPlusBackendSettings)
          || JSON.stringify(next) !== JSON.stringify(plan)) return showToast(changed, { type: "warn" });
      const result = await client.sendRequest("thread/fork", {
        threadId, modelProvider: plan.target, model: plan.model, deferGoalContinuation: true,
      });
      const id = normalizedCodexThreadUuid(result?.thread?.id);
      if (!id || id === threadId || result.thread.modelProvider !== plan.target) throw new Error();
      // 26.1212 不再响应旧的 navigate-to-route 消息。等原生侧栏登记新 ID，
      // 只点对应的聊天标题；用户切走、侧栏折叠时不抢焦点，也不再次创建分支。
      void refreshRecentConversationsForHost();
      for (const delay of [0, 100, 250, 500, 1000]) {
        if (delay) await new Promise(resolve => setTimeout(resolve, delay));
        if (!sameSession()) return;
        const row = document.querySelector(`[data-app-action-sidebar-thread-id="local:${id}"]`);
        const open = row?.querySelector('button[data-interactive-row-button="true"]');
        if (open?.offsetWidth && sessionRefFromRow(row).host_id === "local") {
          open.click();
          return;
        }
      }
      showToast(codexPlusL("分支已创建，请从最近聊天打开。", "Branch created. Open it from recent chats."));
    } catch {
      showToast(codexPlusL("未能打开分支，请检查最近聊天及当前供应商。", "Could not open the branch. Check recent chats and the current provider."), { type: "warn" });
    } finally {
      button.disabled = false;
    }
  }

  function syncLocalContinuationButton() {
    // 冷打开显示原生错误卡，热切换则只出现输入框的「重试加载模型」。仅匹配
    // 当前可见的原生控件，不能从后台标签的错误推断当前会话的供应商。
    const existing = document.querySelector('[data-codex-plus-ext="builtin-local-continuation"]');
    const anchor = Array.from(document.querySelectorAll('.thread-composer-column aside button, .thread-composer-column button[data-composer-navigation-target="reasoning"]'))
      .find(node => /^(在新聊天中继续|Continue in (?:a )?new chat|重试加载模型|Retry loading models)$/i.test(node.textContent.trim()) && node.offsetWidth);
    const ref = anchor && missingLocalProvider(anchor) ? currentSessionRef() : null;
    const id = ref?.host_id === "local" && normalizedCodexThreadUuid(ref.session_id);
    if (id && existing?.dataset.threadId === id && existing.previousElementSibling === anchor
        && existing.dataset.generation === String(codexPlusBackendGeneration)) return;
    existing?.remove();
    if (!id) return;
    const button = document.createElement("button");
    button.type = "button";
    button.className = anchor.className;
    button.dataset.threadId = id;
    button.dataset.generation = String(codexPlusBackendGeneration);
    markCodexPlusExtensionNode(button, "builtin-local-continuation");
    button.textContent = codexPlusL("保留历史继续", "Continue with history");
    button.addEventListener("click", (event) => {
      event.preventDefault();
      event.stopPropagation();
      void continueLocalChat(button, id);
    });
    anchor.after(button);
  }

  async function refreshRecentConversationsForHost() {
    try {
      // 26.1201+（rspack）：manager 搬进了宿主进程，旧的 refresh-recent-conversations-for-host 消息已没有，
      // 改调宿主 facade 的 refreshRecentConversations（原生删除、导入后刷新列表也是这一个）。
      if (typeof codexRspackRuntime === "function" && await codexRspackRuntime()) {
        const client = await codexPlusAppServerClient("local");
        await client.refreshRecentConversations();
        return true;
      }
      const signals = await loadOptionalCodexAppModule("app-server-manager-signals-");
      const sendRequest = Object.values(signals || {}).find((candidate) => {
        if (typeof candidate !== "function") return false;
        try {
          const source = Function.prototype.toString.call(candidate).replace(/\s+/g, "");
          return /^function[$\w]+\(e,t\)\{return[$\w]+\.sendRequest\(e,t\)\}$/.test(source);
        } catch {
          return false;
        }
      });
      if (typeof sendRequest !== "function") return false;
      await sendRequest("refresh-recent-conversations-for-host", { hostId: "local", sortKey: "updated_at" });
      return true;
    } catch (error) {
      window.__codexRecentConversationRefreshFailures = window.__codexRecentConversationRefreshFailures || [];
      window.__codexRecentConversationRefreshFailures.push(String(error?.stack || error));
      return false;
    }
  }

  /**
   * 同一时间最多显示几条 toast。
   *
   * 原来是「新 toast 顶掉旧 toast」的单例语义。拓展也能弹 toast 之后，单例会让
   * 第三方提示把「删除成功（可撤销）」这类关键反馈挤掉，所以改成有界队列：超出
   * 上限时挤掉最旧的一条，而不是最关键的当前一条。
   */
  const codexPlusToastLimit = 3;
  const codexPlusToastLifetimeMs = 10000;
  // 位置照 Codex 原生提示（sonner，codex-sonner-toaster）：右上角，标题栏下面，距顶 56px，条与条之间空 8px。
  const codexPlusToastTopPx = 56;
  const codexPlusToastGapPx = 8;

  /**
   * 按当前 DOM 顺序重排所有提示的纵向位置：最新的在最上面，旧的往下排（和原生一样），按各自实际高度错开。
   *
   * 必须在每次「新增」和「移除」之后都调用：位置只在插入那一刻算的话，一旦有
   * 人被挤掉或超时消失，剩下几条会停在自己的旧层号上，出现空档和重叠。
   */
  function layoutCodexPlusToasts() {
    let top = codexPlusToastTopPx;
    Array.from(document.querySelectorAll(".codex-delete-toast")).reverse().forEach((node) => {
      node.style.top = `${top}px`;
      top += (node.offsetHeight || 40) + codexPlusToastGapPx;
    });
  }

  /** 提示前面的小图标：成功、警告、失败各一个（Lucide 的 circle-check / triangle-alert / circle-x），info 和不传类型时没有。 */
  const codexPlusToastIcons = {
    success: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><path d="m9 12 2 2 4-4"/></svg>',
    warn: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3"/><path d="M12 9v4"/><path d="M12 17h.01"/></svg>',
    error: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><path d="m15 9-6 6"/><path d="m9 9 6 6"/></svg>',
  };

  /** 移除一条提示并立刻重排剩下的。 */
  function dismissCodexPlusToast(toast) {
    toast.remove();
    layoutCodexPlusToasts();
  }

  /**
   * 显示一条提示。
   *
   * `options.type` 取 info / success / warn / error，对应 styles 里的四条配色；
   * 不传则保持原先的默认外观。`options.undoToken` 会追加「撤销」按钮——这是
   * 内部删除流程用的，拓展一般用不到。`options.durationMs` 改显示时长，给带按钮、
   * 要留时间看完再点的提示用。
   */
  function showToast(message, options = {}) {
    // 兼容旧调用点：老签名是 showToast(message, undoToken)。第二个参数传字符串
    // 时按 undoToken 处理，传对象时按新签名处理。
    const settings = typeof options === "string" ? { undoToken: options } : (options || {});
    const undoToken = settings.undoToken;
    let dismissTimer;
    const type = typeof settings.type === "string" ? settings.type : "";
    const live = document.querySelectorAll(".codex-delete-toast");
    // 队列满时挤掉最旧的（DOM 顺序即插入顺序）。用 dismiss 而不是裸 remove，
    // 它会顺带重排剩下几条的位置。
    if (live.length >= codexPlusToastLimit) {
      for (let index = 0; index <= live.length - codexPlusToastLimit; index += 1) {
        dismissCodexPlusToast(live[index]);
      }
    }
    const toast = document.createElement("div");
    toast.className = "codex-delete-toast";
    toast.setAttribute("data-codex-plus-ext", "builtin-toast");
    toast.setAttribute("role", "status");
    toast.setAttribute("aria-live", "polite");
    if (type) toast.dataset.toastType = type;
    const icon = codexPlusToastIcons[type === "warning" ? "warn" : type];
    if (icon) {
      const mark = document.createElement("span");
      mark.className = "codex-delete-toast-icon";
      mark.setAttribute("aria-hidden", "true");
      mark.innerHTML = icon;
      toast.appendChild(mark);
    }
    const text = document.createElement("span");
    text.className = "codex-delete-toast-text";
    text.textContent = typeof codexPlusT === "function" ? codexPlusT(String(message ?? "")) : message;
    toast.appendChild(text);
    if (undoToken) {
      toast.dataset.toastHasAction = "true";
      const undo = document.createElement("button");
      undo.textContent = typeof codexPlusT === "function" ? codexPlusT("撤销") : "撤销";
      undo.addEventListener("click", async () => {
        if (undo.disabled) return;
        undo.disabled = true;
        clearTimeout(dismissTimer);
        const result = await postJson("/undo", { undo_token: undoToken })
          .catch((error) => ({ status: "failed", message: error?.message }));
        const undone = result?.status === "undone";
        const undoneMessage = result?.message || (undone ? "撤销完成" : "失败");
        text.textContent = typeof codexPlusT === "function" ? codexPlusT(undoneMessage) : undoneMessage;
        if (!undone) {
          undo.disabled = false;
          layoutCodexPlusToasts();
          return;
        }
        undo.remove();
        settings.onUndone?.();
        const refreshed = await refreshRecentConversationsForHost();
        if (!refreshed) window.location.reload();
        setTimeout(() => dismissCodexPlusToast(toast), 5000);
      });
      toast.appendChild(undo);
    } else if (settings.actionLabel && typeof settings.onAction === "function") {
      toast.dataset.toastHasAction = "true";
      const action = document.createElement("button");
      action.textContent = typeof codexPlusT === "function" ? codexPlusT(String(settings.actionLabel)) : settings.actionLabel;
      action.addEventListener("click", async () => {
        action.disabled = true;
        try {
          await settings.onAction();
          dismissCodexPlusToast(toast);
        } catch (error) {
          showToast(String(error?.message || error), { type: "warn" });
          action.disabled = false;
        }
      });
      toast.appendChild(action);
    }
    const close = document.createElement("button");
    close.type = "button";
    close.className = "codex-delete-toast-close";
    close.setAttribute("aria-label", typeof codexPlusT === "function" ? codexPlusT("关闭提示") : "关闭提示");
    close.textContent = "×";
    close.addEventListener("click", () => dismissCodexPlusToast(toast));
    toast.appendChild(close);
    document.body.appendChild(toast);
    // append 之后统一重排：此时这条才进入 DOM，索引才是它真实的层号。
    layoutCodexPlusToasts();
    const lifetime = Number.isFinite(settings.durationMs) && settings.durationMs > 0 ? settings.durationMs : codexPlusToastLifetimeMs;
    dismissTimer = setTimeout(() => dismissCodexPlusToast(toast), lifetime);
    return () => dismissCodexPlusToast(toast);
  }

  function visibleElement(node) {
    if (!(node instanceof Element)) return false;
    const rect = node.getBoundingClientRect?.();
    return !!rect && rect.width > 0 && rect.height > 0;
  }

  function normalizedElementText(node) {
    return (node?.innerText || node?.textContent || "").replace(/\s+/g, " ").trim();
  }

  function escapeHtml(value) {
    return String(value)
      .replaceAll("&", "&amp;")
      .replaceAll("<", "&lt;")
      .replaceAll(">", "&gt;")
      .replaceAll('"', "&quot;")
      .replaceAll("'", "&#39;");
  }

  function confirmDelete(title, hostId = "local", uncreated = false) {
    document.querySelectorAll(".codex-delete-confirm-overlay").forEach((node) => {
      node.__codexDeleteConfirmCleanup?.();
      node.remove();
    });
    return new Promise((resolve) => {
      const overlay = document.createElement("div");
      overlay.className = "codex-delete-confirm-overlay";
      overlay.setAttribute("data-codex-plus-ext", "builtin-delete-confirm");
      overlay.innerHTML = `
        <div class="codex-delete-confirm-content" role="dialog" aria-modal="true" aria-label="删除会话">
          <div class="codex-delete-confirm-title">删除会话</div>
          <div class="codex-delete-confirm-message">删除“${escapeHtml(title)}”？${uncreated ? "这将关闭尚未创建成功的会话，无法撤销。" : hostId !== "local" ? "这将永久删除远端任务及其子任务，无法撤销。" : ""}</div>
          <div class="codex-delete-confirm-actions">
            <button type="button" data-codex-delete-cancel="true">取消</button>
            <button type="button" data-codex-delete-confirm="true">删除</button>
          </div>
        </div>
      `;
      if (typeof codexPlusTranslateInjectedSubtree === "function" && codexPlusUiWantsTranslation()) {
        codexPlusTranslateInjectedSubtree(overlay);
      }
      let done = false;
      const onKeyDown = (event) => {
        if (event.key === "Escape") finish(false, event);
      };
      const cleanup = () => {
        window.removeEventListener("keydown", onKeyDown, true);
      };
      overlay.__codexDeleteConfirmCleanup = cleanup;
      const finish = (value, event) => {
        if (done) return;
        done = true;
        event?.preventDefault();
        event?.stopPropagation();
        event?.target?.blur?.();
        cleanup();
        overlay.remove();
        resolve(value);
      };
      overlay.addEventListener("click", (event) => {
        if (event.target === overlay || event.target.closest("[data-codex-delete-cancel]")) {
          finish(false, event);
          return;
        }
        if (event.target.closest("[data-codex-delete-confirm]")) {
          finish(true, event);
        }
      }, true);
      window.addEventListener("keydown", onKeyDown, true);
      document.body.appendChild(overlay);
      overlay.querySelector("[data-codex-delete-cancel]")?.focus();
    });
  }

  function rowHref(row) {
    return row.getAttribute("href") || row.querySelector("a")?.getAttribute("href") || "";
  }

  function isCurrentSessionRow(row, ref) {
    const currentId = locationThreadId();
    const currentIdentity = normalizedCodexThreadUuid(currentId) || currentId;
    const rowIdentity = normalizedCodexThreadUuid(ref.session_id) || ref.session_id;
    if (currentIdentity && currentIdentity !== rowIdentity) return false;
    // 新版原生 sidebarThreadRow 明确提供 active；false 不能被相同 pathname 覆盖。
    const nativeActive = row.getAttribute("data-app-action-sidebar-thread-active");
    if (nativeActive === "true" || nativeActive === "false") return nativeActive === "true";
    if (row.getAttribute("aria-current") === "page" || row.getAttribute("aria-current") === "true") return true;
    const href = rowHref(row);
    if (href) {
      try {
        const url = new URL(href, window.location.href);
        if (currentIdentity && url.href === window.location.href) return true;
      } catch {}
    }
    return !!currentIdentity && currentIdentity === rowIdentity;
  }

  function releaseDeleteFocus(row, button) {
    button.blur();
    if (row.contains(document.activeElement)) {
      document.activeElement.blur();
    }
  }

  function sameDeletedSessionRef(left, right) {
    return !!left?.session_id && !!left?.host_id && left.session_id === right?.session_id && left.host_id === right?.host_id;
  }

  /**
   * 已删除会话的侧栏行隐藏表（#2614）。
   *
   * 删除后只移除当前 DOM 行不够：通知 Codex 重读列表依赖内部模块，新版 Codex 里
   * 已找不到，Codex 内存中的列表仍含这条会话，进设置页再返回时 React 重建侧栏，
   * 它又会出现，直到重启。这里用一张样式表按原始 thread id 隐藏，React 重建出
   * 的同 id 行也一并隐藏；不走扫描调度，不会产生自喂扫描。撤销时移除对应规则。
   */
  const deletedSessionRowStyleId = "codex-plus-deleted-session-rows";
  const deletedSessionRowIds = window.__codexPlusDeletedSessionRowIds instanceof Set
    ? window.__codexPlusDeletedSessionRowIds
    : (window.__codexPlusDeletedSessionRowIds = new Set());
  // 扫描时由 JS 判定为已删会话的行打这个标记，样式表里统一隐藏（见 filterDeletedSessionRows）。
  const deletedSessionRowMarker = "data-codex-plus-deleted-session-row";

  /** 取 id 末尾的 thread uuid（兼容 `local:<uuid>`、`<host>:<uuid>` 等写法）；没有则返回空串。 */
  function deletedSessionUuid(id) {
    const match = String(id || "").trim().match(/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$/i);
    return match ? match[1].toLowerCase() : "";
  }

  function renderDeletedSessionRowStyle() {
    let style = document.getElementById(deletedSessionRowStyleId);
    if (!deletedSessionRowIds.size) {
      style?.remove();
      return;
    }
    if (!style) {
      style = document.createElement("style");
      style.id = deletedSessionRowStyleId;
      style.setAttribute("data-codex-plus-ext", "deleted-session-rows");
      document.head.appendChild(style);
    }
    // Codex 的行属性是带前缀的编码值（`local:<thread>`），React 重建时同一会话
    // 可能换成另一种写法（裸 id / 带前缀 / 带 host 作用域）。只按删除时读到的原值
    // 精确匹配会漏掉这些变体，行就会重新出现（#2671）。thread uuid 全局唯一，
    // 用后缀匹配覆盖全部写法；拿不到 uuid 时才退回精确匹配原值。
    const rules = new Set();
    for (const id of deletedSessionRowIds) {
      const uuid = normalizedCodexThreadUuid(id);
      // uuid 后缀按不区分大小写匹配，属性里大写写法的重建行也能在首帧隐藏（#2791）。
      if (uuid) rules.add(`[data-app-action-sidebar-thread-id$="${CSS.escape(uuid)}" i]{display:none !important}`);
      else rules.add(`[data-app-action-sidebar-thread-id="${CSS.escape(id)}"]{display:none !important}`);
    }
    // 属性里看不出 uuid 的重建行（临时 client-new-thread id、只在 href / React props
    // 里带 uuid 等）由扫描打标记后隐藏（#2671）。
    rules.add(`[${deletedSessionRowMarker}="true"]{display:none !important}`);
    style.textContent = Array.from(rules).join("\n");
  }

  /** 本次页面生命周期内已成功删除的会话 uuid 集合。 */
  function deletedSessionUuids() {
    const uuids = new Set();
    for (const id of deletedSessionRowIds) {
      const uuid = deletedSessionUuid(id);
      if (uuid) uuids.add(uuid);
    }
    return uuids;
  }

  /**
   * 侧栏重建时过滤已删会话（#2671）。
   *
   * 根因：本地删除走 Codex++ 后端直接删库/删文件，Codex 自己的会话列表缓存并不知道；
   * 以前靠 refresh-recent-conversations-for-host 让 Codex 重读列表，新版 Codex 已没有
   * 这个请求，于是折叠再展开项目分组时，Codex 按缓存把这条会话重新渲染出来。
   * 样式表只能按行属性匹配，这里再用与删除按钮同一套 sessionRefFromRow 解析行身份
   * （属性 / href / React props），凡是解析到已删 uuid 的行都打标记隐藏。
   * 只在标记状态变化时写属性，React 复用节点给别的会话时会把标记摘掉；
   * 标记属性不在扫描 observer 的 attributeFilter 里，不会引发自喂扫描。
   */
  function filterDeletedSessionRows() {
    const uuids = deletedSessionUuids();
    if (!uuids.size && !document.querySelector(`[${deletedSessionRowMarker}]`)) return;
    for (const row of sessionRows()) {
      const hidden = uuids.size > 0 && uuids.has(deletedSessionUuid(sessionRefFromRow(row).session_id));
      if (hidden && row.getAttribute(deletedSessionRowMarker) !== "true") row.setAttribute(deletedSessionRowMarker, "true");
      else if (!hidden && row.getAttribute(deletedSessionRowMarker) !== null) row.removeAttribute(deletedSessionRowMarker);
    }
  }

  /**
   * 在观察器回调里同步给新出现的已删会话行打隐藏标记（#2791）。
   *
   * filterDeletedSessionRows 挂在扫描里，要等 200ms 定时器再加一帧 rAF 才执行：
   * 折叠再展开项目分组时，Codex 按缓存重建出的已删会话行会先画出来、再被藏起，
   * 用户能看到「闪一下再消失」。MutationObserver 回调是微任务，在浏览器绘制下一帧
   * 之前就会执行，这里只检查本批变更里新增、或身份属性（thread id / href）变了的
   * 侧栏行，判定方式与 filterDeletedSessionRows 相同，行在首帧就不可见。
   * 没有已删记录时立即返回，平时不增加开销；标记属性不在扫描 observer 的
   * attributeFilter 里，写标记不会引发自喂扫描。
   */
  function hideDeletedSessionRowsInMutations(mutations) {
    if (!deletedSessionRowIds.size || !mutations?.length) return;
    const uuids = deletedSessionUuids();
    if (!uuids.size) return;
    const rowSelector = selectors.sidebarThread;
    const rows = new Set();
    const collect = (node) => {
      if (node?.nodeType !== 1) return;
      // 节点本身或其祖先是侧栏行（行内的链接 / 标题被替换）；以及新插入子树里的行。
      const owner = node.closest?.(rowSelector);
      if (owner) rows.add(owner);
      node.querySelectorAll?.(rowSelector)?.forEach?.((row) => rows.add(row));
    };
    for (const mutation of mutations) {
      if (mutation.type === "attributes") collect(mutation.target);
      else mutation.addedNodes?.forEach?.(collect);
    }
    for (const row of rows) {
      const hidden = uuids.has(deletedSessionUuid(sessionRefFromRow(row).session_id));
      if (hidden && row.getAttribute(deletedSessionRowMarker) !== "true") row.setAttribute(deletedSessionRowMarker, "true");
      else if (!hidden && row.getAttribute(deletedSessionRowMarker) !== null) row.removeAttribute(deletedSessionRowMarker);
    }
  }

  /**
   * 记录一条已删除会话并刷新隐藏规则，返回实际新增的 id（供撤销时移除）。
   * rawThreadId 是删除时行上的原始属性值（可能为空：行在请求期间被 React 换掉）；
   * sessionId 是后端确认删除的规范 uuid，行不在了也照样记录。
   */
  function hideDeletedSessionRows(rawThreadId, sessionId = "") {
    const added = [];
    for (const id of [rawThreadId, sessionId]) {
      if (!id || isClientNewThreadId(id) || deletedSessionRowIds.has(id)) continue;
      deletedSessionRowIds.add(id);
      added.push(id);
    }
    if (added.length) {
      renderDeletedSessionRowStyle();
      filterDeletedSessionRows();
    }
    return added;
  }

  function unhideDeletedSessionRows(rawThreadIds) {
    let changed = false;
    for (const id of rawThreadIds || []) changed = deletedSessionRowIds.delete(id) || changed;
    if (changed) {
      renderDeletedSessionRowStyle();
      filterDeletedSessionRows();
    }
  }

  // 注入脚本重跑（页面未刷新）时按已记录的 id 恢复样式表；首次加载 Set 为空，不做任何事。
  if (deletedSessionRowIds.size) renderDeletedSessionRowStyle();

  /**
   * 从多个原生「新聊天」按钮里确定地挑一个（#2671）。
   *
   * 新版 Codex 侧栏和导航栏（navigation rail）各有一个新聊天按钮，二者都调用同一个
   * onStartChat，点哪个效果相同；以前候选不唯一就放弃跳转，界面停在已删会话。
   * 优先级：可见优先于不可见；同为可见/不可见时，侧栏列表里的优先于导航栏里的；
   * 再相同则按 DOM 顺序取第一个，保证每次挑中的是同一个。
   */
  function pickNewChatButton(candidates) {
    const rank = (candidate) => (visibleElement(candidate) ? 0 : 2)
      + (candidate.closest("nav[data-app-navigation-rail]") ? 1 : 0);
    let best = null;
    let bestRank = Infinity;
    for (const candidate of candidates) {
      const candidateRank = rank(candidate);
      if (candidateRank < bestRank) {
        best = candidate;
        bestRank = candidateRank;
      }
    }
    return best;
  }

  function removeDeletedRow(row, button, ref, requestContext) {
    // 删除响应期间，React 可能复用或替换 sidebar 行；不能删除其新身份的 DOM。
    if (!row.isConnected || !sameDeletedSessionRef(sessionRefFromRow(row), ref)) return null;
    releaseDeleteFocus(row, button);
    const activeRefs = sessionRows().map((candidate) => ({ row: candidate, ref: sessionRefFromRow(candidate) }))
      .filter((candidate) => isCurrentSessionRow(candidate.row, candidate.ref)).map((candidate) => candidate.ref);
    const shouldLeave = requestContext?.wasCurrent && requestContext.locationHref === window.location.href
      && activeRefs.length > 0 && activeRefs.every((active) => sameDeletedSessionRef(active, ref));
    let navigated = false;
    if (shouldLeave) {
      // 已审 native 的 New chat 按钮以 aria-label/newChatMessage 调用 onStartChat。
      // 只点原生侧栏/导航栏控件；不猜内部路由，也不强制 reload。
      const newChatButtons = Array.from(document.querySelectorAll("aside.app-shell-left-panel button, nav[data-app-navigation-rail] button"))
        .filter((candidate) => !candidate.disabled && !isExtensionUiNode(candidate)
          && candidate.closest("aside.app-shell-left-panel, nav[data-app-navigation-rail]")
          && /^(新聊天|新对话|New chat|New thread)$/i.test((candidate.getAttribute("aria-label") || candidate.textContent || "").trim()));
      // 新版 Codex 侧栏和导航栏各有一个新聊天按钮，候选不唯一时按固定优先级挑一个；
      // 侧栏折叠或被隐藏时按钮不可见，但仍在 DOM 里，React 的 onClick 照样能触发（#2671）。
      const visibleCount = newChatButtons.filter(visibleElement).length;
      const target = pickNewChatButton(newChatButtons);
      if (target) {
        target.click();
        navigated = true;
      }
      // 只记计数和挑选结果，不带会话 id / 标题。
      if (!target) {
        sendCodexPlusDiagnostic("delete_session_new_chat_missing", { candidateCount: 0, visibleCount: 0 });
      } else if (newChatButtons.length > 1) {
        sendCodexPlusDiagnostic("delete_session_new_chat_multiple", {
          candidateCount: newChatButtons.length,
          visibleCount,
          chosenVisible: visibleElement(target),
          chosenInNavigationRail: !!target.closest("nav[data-app-navigation-rail]"),
        });
      } else if (!visibleElement(target)) {
        sendCodexPlusDiagnostic("delete_session_new_chat_fallback", {
          candidateCount: newChatButtons.length,
          visibleCount,
        });
      }
    }
    // 原生导航也可能同步重建行，移除前再确认一次，保护被复用的节点。
    if (row.isConnected && sameDeletedSessionRef(sessionRefFromRow(row), ref)) row.remove();
    return shouldLeave && !navigated ? "会话已删除，请点击新聊天继续" : null;
  }

  function updateDeleteButtonOffsets() {
    const offsets = sessionRows().filter((row) => row.dataset.codexDeleteRow === "true").map((row) => {
      let right;
      const hasArchiveConfirm = Array.from(row.querySelectorAll("button")).some((button) => {
        if (button.hasAttribute("data-codex-plus-row-action")) return false;
        const label = button.getAttribute("aria-label") || "";
        if (/^(?:归档对话|置顶对话|Archive (?:chat|thread)|Pin (?:chat|thread))$/i.test(label)) return false;
        const text = (button.textContent || "").trim();
        if (!text) return false;
        if (/^(?:确认|Confirm)$/i.test(text)) return true;
        const rect = button.getBoundingClientRect();
        return rect.width > 0 && rect.width <= 36 && rect.x > (right ??= row.getBoundingClientRect().right) - 50;
      });
      return [row, hasArchiveConfirm];
    });
    for (const [row, hasArchiveConfirm] of offsets) {
      row.classList.toggle("codex-archive-confirm-visible", hasArchiveConfirm);
    }
  }

  /**
   * 快速删除（#48）：设置「删除会话时不再确认」打开后，本机会话跳过确认弹窗。
   * 本机删除有备份并可在提示里撤销；远端 / SSH 会话是永久删除、无法撤销，始终要确认。
   */
  function sessionDeleteSkipsConfirm(hostId) {
    if (hostId !== "local") return false;
    try {
      return codexPlusSettings().sessionDeleteSkipConfirm === true;
    } catch {
      return false;
    }
  }

  function openDeleteConfirmForRow(row, button, ref, event, archived = false) {
    event.preventDefault();
    event.stopPropagation();
    event.stopImmediatePropagation?.();
    releaseDeleteFocus(row, button);
    if (!ref.session_id) {
      if (isClientNewThreadId(row.getAttribute("data-app-action-sidebar-thread-id"))) {
        return deleteUncreatedSession(row, button);
      }
      return;
    }
    if (!ref.host_id) {
      const evidence = sessionHostEvidenceFromRow(row, ref.session_id);
      sendCodexPlusDiagnostic("delete_session_host_unresolved", {
        reason: evidence.reason, hostCount: evidence.hostCount, matchingMetadata: evidence.matchingMetadata,
        nativeHostAttributePresent: !!row.getAttribute("data-app-action-sidebar-thread-host-id"),
      });
      showToast("无法确定会话主机归属，请使用 Codex 原生会话管理", null);
      return;
    }
    ref = { session_id: ref.session_id, title: ref.title, host_id: ref.host_id };
    const confirmation = sessionDeleteSkipsConfirm(ref.host_id) ? Promise.resolve(true) : confirmDelete(ref.title, ref.host_id);
    return confirmation.then(async (confirmed) => {
      if (!confirmed) return;
      if (!row.isConnected || !sameDeletedSessionRef(archived ? archivedRefFromRow(row) : sessionRefFromRow(row), ref)) {
        showToast("会话已变化，请重新选择后删除", null);
        return;
      }
      releaseDeleteFocus(row, button);
      const requestContext = { wasCurrent: !archived && isCurrentSessionRow(row, ref), locationHref: window.location.href };
      const result = await postJson("/delete", ref) ?? { status: "failed" };
      const matchesRequest = !result.session_id || result.session_id === ref.session_id
        || (ref.host_id === "local" && result.session_id === ref.session_id.replace(/^local:/, ""));
      if (result.status === "server_deleted" || result.status === "local_deleted") {
        if (!matchesRequest) {
          showToast("删除结果与请求会话不一致，未更新界面", null);
          return;
        }
        // 远端由原生同主机 thread/deleted 通知更新，不能移除可能已重用的本地 DOM。
        let navigationNotice = null;
        let hiddenRowIds = [];
        if (ref.host_id === "local") {
          // 在移除前读原始 id：行可能带 host 前缀，与规范化后的 session_id 不同。
          const rawThreadId = row.isConnected && sameDeletedSessionRef(sessionRefFromRow(row), ref)
            ? row.getAttribute("data-app-action-sidebar-thread-id") || ""
            : "";
          navigationNotice = removeDeletedRow(row, button, ref, requestContext);
          // 后端已确认删除 ref.session_id：即便行在请求期间被 React 换掉、读不到原始 id，
          // 也按规范 uuid 记下，侧栏重建出的同一会话照样隐藏（#2671）。
          hiddenRowIds = hideDeletedSessionRows(rawThreadId, ref.session_id);
          const refreshed = await refreshRecentConversationsForHost();
          // 刷新不可用时缓存里仍留着这条会话，只能靠上面的隐藏兜底。
          if (!refreshed) sendCodexPlusDiagnostic("delete_session_list_refresh_unavailable", {});
        } else if (archived) {
          try {
            await codexPlusFindAppScope()?.queryClient?.invalidateQueries({ queryKey: ["archived-threads", ref.host_id] });
          } catch { /* 原生归档页下次打开会重新拉取。 */ }
        }
        showToast(navigationNotice || result.message || "删除成功", {
          undoToken: result.undo_token,
          onUndone: () => unhideDeletedSessionRows(hiddenRowIds),
        });
      } else {
        const undoToken = ref.host_id === "local" && matchesRequest ? result.undo_token : null;
        showToast(result.message || "删除失败", undoToken ? { undoToken, type: "warn" } : null);
      }
    });
  }

  function remoteMarkdownMessage(item) {
    // 只导出用户与助手的正文，不把执行记录、推理、图片数据或远端本地路径写入文件。
    let body = "";
    if (item.type === "agentMessage") body = item.text;
    if (item.type === "userMessage") {
      body = item.content.map((part) => {
        if (part.type === "text") return part.text;
        if (part.type === "localImage") return "> Image attachment";
        if (part.type === "image") {
          const link = /^https?:\/\/[^<>\s]+$/i.test(part.url) ? `\n[Image link](<${part.url}>)` : "";
          return `> Image attachment${link}`;
        }
        return "";
      }).filter(Boolean).join("\n\n");
    }
    if (!body?.trim()) return "";
    return `### ${item.type === "userMessage" ? "User" : "Assistant"}\n\n${body.replace(/\r\n?/g, "\n").trimEnd()}`;
  }

  function remoteMarkdownFilename(title, threadId) {
    const suffix = `-${threadId}.md`;
    const cleaned = title.replace(/[<>:"/\\|?*\x00-\x1f\x7f]+/g, " ").replace(/\s+/g, " ").replace(/^[ .]+/, "");
    // 在常见的 255 字节文件名限制内保留完整会话 ID，不截断多字节字符。
    const prefix = Array.from(cleaned).slice(0, 80).join("");
    const { read } = new TextEncoder().encodeInto(prefix, new Uint8Array(255 - suffix.length));
    return (prefix.slice(0, read).replace(/[ .]+$/, "") || "Untitled session") + suffix;
  }

  async function exportRemoteMarkdown(ref) {
    const failed = { status: "failed", message: "无法读取远端会话，请检查 SSH 连接后重试" };
    if (!isSshSessionRef(ref)) return { status: "failed", message: "无法确定会话主机归属，请使用 Codex 原生会话管理" };
    try {
      const client = await remoteSessionClient(ref);
      if (!client) return failed;
      const threadId = ref.session_id;
      const paginated = typeof client.supportsPaginatedThreadHistory === "function" && await client.supportsPaginatedThreadHistory();
      const { thread } = await client.sendRequest("thread/read", { threadId, includeTurns: !paginated });
      const belongs = value => (value.hostId == null || value.hostId === ref.host_id)
        && (value.threadId == null || value.threadId === threadId);
      if (thread?.id !== threadId || !belongs(thread)) return failed;
      const title = (thread.name || ref.title || "").replace(/\s+/g, " ").trim() || "Untitled session";
      const messages = [];
      const messageIds = new Set();
      const append = (item, turnId) => {
        if (!belongs(item) || typeof item.type !== "string" || !item.type) return false;
        if (turnId != null && item.turnId != null && turnId !== item.turnId) return false;
        if (item.type === "agentMessage" && typeof item.text !== "string") return false;
        if (item.type === "userMessage" && (!Array.isArray(item.content)
          || item.content.some(part => part.type === "text" && typeof part.text !== "string"))) return false;
        const message = remoteMarkdownMessage(item);
        if (!message) return true;
        if (paginated && typeof item.id === "string" && item.id) {
          const key = JSON.stringify([turnId ?? item.turnId, item.id]);
          if (messageIds.has(key)) return true;
          messageIds.add(key);
        }
        messages.push(message);
        return true;
      };
      if (paginated) {
        // 新版整段读取可能只返回部分历史。按时间正序逐页取消息，缺页或游标循环时不保存半份文件。
        const seen = new Set();
        let cursor = null, limit = 100;
        for (;;) {
          let page;
          try {
            page = await client.sendRequest("thread/items/list", { threadId, cursor, limit, sortDirection: "asc" });
          } catch (error) {
            // 含大段工具输出的页面可能超过原生 RPC 上限，只在这种情况下缩页重读当前游标。
            if (limit === 1 || !/decoded message length too large/i.test(error?.message)) throw error;
            limit = Math.max(1, Math.floor(limit / 2));
            continue;
          }
          if (!Array.isArray(page?.data) || !belongs(page)) return failed;
          if (!page.data.length && (cursor !== null || page.nextCursor != null)) return failed;
          for (const entry of page.data) {
            if (!belongs(entry) || !append(entry.item ?? entry, entry.turnId)) return failed;
          }
          cursor = page.nextCursor;
          if (cursor == null) break;
          if (typeof cursor !== "string" || !cursor || seen.has(cursor)) return failed;
          seen.add(cursor);
        }
      } else {
        for (const turn of thread.turns) {
          if (!belongs(turn) || (turn.itemsView && turn.itemsView !== "full")) return failed;
          for (const item of turn.items) if (!append(item, turn.id)) return failed;
        }
      }
      if (!messages.length) return { status: "failed", message: "未找到可导出的用户或助手消息" };
      return { status: "exported", filename: remoteMarkdownFilename(title, threadId), markdown: `# ${title}\n\n${messages.join("\n\n")}\n` };
    } catch {
      return failed;
    }
  }

  async function exportMarkdown(ref) {
    const result = ref.host_id === undefined || ref.host_id === "local"
      ? await postJson("/export-markdown", ref)
      : await exportRemoteMarkdown(ref);
    if (result.status === "exported" && result.filename && typeof result.markdown === "string") {
      const saveResult = await saveMarkdown(result.filename, result.markdown);
      if (saveResult?.status === "cancelled") {
        showToast(saveResult.message || "导出已取消", null);
      } else {
        showToast(result.message || "导出成功", null);
      }
      return;
    }
    showToast(result.message || "导出失败", null);
  }

  function uncreatedSessionActionFromRow(row) {
    const rawId = row.getAttribute("data-app-action-sidebar-thread-id") || "";
    if (!isClientNewThreadId(rawId) || sessionRefFromRow(row).session_id) return null;
    // 行上已带正式会话属性（例如与 fiber 冲突导致 session_id 被拒）时，绝不能走未创建关闭回调。
    if (normalizedCodexThreadUuid(row.getAttribute("data-sidebar-archive-thread-id"))) return null;
    const clientId = rawId.replace(/^local:/i, "");
    const fiberKey = Object.getOwnPropertyNames(row).find((key) => key.startsWith("__reactFiber$"));
    let fiber = fiberKey ? row[fiberKey] : null;
    let onArchive = null;
    for (let depth = 0; fiber && depth < sidebarRowFiberMaxDepth; depth += 1, fiber = fiber.return) {
      const props = fiber.memoizedProps || fiber.pendingProps;
      if (isSidebarListContainerProps(props)) break;
      if (sidebarRowFiberBindingState(props, rawId) === "mismatch") return null;
      if (normalizedCodexThreadUuid(props?.conversationId)
          || normalizedCodexThreadUuid(props?.entry?.conversationId)) return null;
      // 原生 pending 行把清理回调和同一行的 dataAttributes 一起传给行组件。
      if (props?.dataAttributes?.["data-app-action-sidebar-thread-id"] === rawId
          && typeof props.onArchive === "function") onArchive = props.onArchive;
      const pending = props?.pending
        ?? (props?.task && typeof props.task.clientThreadId === "string" ? props.task : null);
      if (!pending) continue;
      const hostId = row.getAttribute("data-app-action-sidebar-thread-host-id");
      if (pending.clientThreadId !== clientId || !pending.hostId
          || (hostId && hostId !== pending.hostId)) return null;
      return onArchive ? { rawId, pending, onArchive } : null;
    }
    return null;
  }

  async function deleteUncreatedSession(row, button) {
    const action = uncreatedSessionActionFromRow(row);
    if (!action) {
      showToast("未找到此待创建会话的原生关闭入口，请使用原生会话菜单", null);
      return;
    }
    const title = sessionRefFromRow(row).title;
    if (!await confirmDelete(title, action.pending.hostId, true)) return;
    const current = row.isConnected ? uncreatedSessionActionFromRow(row) : null;
    if (!current || current.rawId !== action.rawId || current.pending !== action.pending) {
      showToast("会话已变化，请重新选择后删除", null);
      return;
    }
    releaseDeleteFocus(row, button);
    try {
      // 原生 dismiss 会清理 pending、置顶和草稿状态，并处理迟到的创建结果。
      await current.onArchive();
      showToast("已关闭未创建成功的会话", null);
    } catch (error) {
      showToast(`关闭待创建会话失败：${error?.message || error}`, null);
    }
  }

  function installDeleteButtonEventDelegation() {
    document.removeEventListener("click", window.__codexSessionDeleteDocumentDeleteHandler, true);
    const handler = (event) => {
      const button = event.target?.closest?.(`.${buttonClass}`);
      const row = button?.closest?.("[data-app-action-sidebar-thread-id]");
      if (!button || !row || button.hasAttribute?.("data-codex-archive-row-action")) return;
      const ref = sessionRefFromRow(row);
      openDeleteConfirmForRow(row, button, ref, event);
    };
    window.__codexSessionDeleteDocumentDeleteHandler = handler;
    document.addEventListener("click", handler, true);
  }

  function actionGroupFromRow(row) {
    return row.querySelector(`.${actionGroupClass}`);
  }

  function nativeActionButtonsFromRow(row) {
    return [...row.querySelectorAll('button,[role="button"],a')]
      .filter((node) => !node.closest(`.${actionGroupClass}`))
      .filter((node) => {
        const rect = node.getBoundingClientRect();
        if (rect.width < 12 || rect.height < 12) return false;
        const label = [
          node.getAttribute("aria-label"),
          node.getAttribute("title"),
          node.dataset?.state,
          node.textContent,
        ]
          .filter(Boolean)
          .join(" ")
          .toLowerCase();
        if (/(pin|archive|置顶|归档)/i.test(label)) return true;
        const rowRect = row.getBoundingClientRect();
        return rect.left > rowRect.left + rowRect.width * 0.68;
      });
  }

  function syncActionGroupLayout(row, group) {
    syncActionGroupLayouts([{ row, group }]);
  }

  function syncActionGroupLayouts(entries, force = false) {
    // Batch each measurement phase across rows. A per-row write/read cycle
    // repeatedly lays out the app and delays the first resized background frame.
    const layouts = entries.filter(({ row, group }) =>
      row && group && (force || group.dataset.codexActionLayoutStable !== "true"))
      .map(({ row, group }) => {
        const rowRect = row.getBoundingClientRect();
        const nativeButtons = nativeActionButtonsFromRow(row);
        const native = nativeButtons.map(button => ({ button, rect: button.getBoundingClientRect() }))
          .filter(({ rect }) => rect.width > 0 && rect.height > 0)
          .sort((a, b) => a.rect.left - b.rect.left)[0];
        const right = native ? Math.max(28, Math.round(rowRect.right - native.rect.left + 8)) : 28;
        const titleLeft = row.querySelector(selectors.threadTitle)?.getBoundingClientRect().left || rowRect.left + 40;
        const renderScale = row.offsetWidth > 0 ? rowRect.width / row.offsetWidth : 1;
        return { row, group, native, right, effectiveRight: right, titleLeft, renderScale,
          groupWidth: Math.ceil(group.getBoundingClientRect().width || 96) };
      });
    for (const layout of layouts) {
      // 颜色与悬停态不再从原生按钮的计算样式抄：那样拿到的是静止态，悬停时
      // 既不提亮也不变底色。外观改由按钮直接套用原生类名（syncNativeSessionActionStyle）。
      layout.group.style.setProperty("--codex-session-actions-right", `${layout.right}px`);
    }
    for (const layout of layouts) {
      if (!layout.native) continue;
      const groupRight = layout.group.getBoundingClientRect().right;
      const targetRight = layout.native.rect.left - 2;
      if (Number.isFinite(groupRight) && Number.isFinite(targetRight)) {
        layout.effectiveRight = Math.max(0, layout.right +
          (groupRight - targetRight) / Math.max(0.1, layout.renderScale));
      }
    }
    for (const { group, native, effectiveRight } of layouts) {
      if (native) group.style.setProperty("--codex-session-actions-right", `${effectiveRight}px`);
    }
    for (const layout of layouts) {
      const finalGroupLeft = layout.group.getBoundingClientRect().left;
      layout.titleMaxWidth = Math.max(24,
        (finalGroupLeft - layout.titleLeft - 8) / Math.max(0.1, layout.renderScale));
    }
    for (const { row, group, effectiveRight, groupWidth, titleMaxWidth } of layouts) {
      row.style.setProperty("--codex-session-title-mask", `${effectiveRight + groupWidth + 12}px`);
      row.style.setProperty("--codex-session-title-max-width", `${titleMaxWidth}px`);
      group.dataset.codexActionLayoutStable = "true";
    }
  }
