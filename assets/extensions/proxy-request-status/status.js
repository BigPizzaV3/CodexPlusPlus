  /**
   * 输入框上方的请求状态条：直接显示当前代理请求走到了哪一步。
   *
   * 状态由代理侧 `/proxy-status` 路由提供（POST），阶段包括：
   *   requesting（正在请求）、waiting（等待上游返回）、
   *   retrying（「请求避震」退避中，正在重试 ×N）、generating（正在生成，可带输出 token 估算）。
   *
   * 节点放进公开插槽 composer.above 给的容器（输入框上方）；没有插槽容器时挂在输入框之前，
   * 空闲时 display:none，不占位；带 data-codex-plus-ext 让扫描调度器排除自喂循环。
   * 本会话的请求结束后先只隐去内容、保留占位几秒，期间又有请求就原地接着显示：一轮里工具调用之间
   * 常有一两秒没有请求，立刻收起会让输入框高度反复变、对话区跟着上下跳（#3236）。
   *
   * 这是官方拓展包「请求状态条」的引擎：只用公开接口，后端调用由 main.js 经 codexPlusProxyStatusHost 传进来（ctx.call）。
   */
  const codexPlusProxyStatusOwner = "proxy-request-status";
  /** main.js 在拓展装上时填好：调清单里声明的 /proxy-status。 */
  const codexPlusProxyStatusHost = {
    call: () => Promise.reject(new Error("请求状态条还没装上")),
  };

  const codexPlusProxyStatusId = "codex-plus-proxy-request-status";
  const codexPlusProxyStatusStyleId = "codex-plus-proxy-request-status-style";
  const codexPlusProxyStatusPollMs = 1200;
  const codexPlusProxyStatusTickMs = 500;
  /** 本会话的请求结束后保留占位多久：盖住工具调用之间的空档（轮询本身就有 1.2 秒的粒度）。 */
  const codexPlusProxyStatusIdleHoldMs = 4000;

  const codexPlusProxyStatusState = {
    /** 拓展装着时为 true：轮询只在这期间跑。 */
    running: false,
    pollTimer: 0,
    pollJob: null,
    tickTimer: 0,
    node: null,
    requests: [],
    nowMs: Date.now(),
    inFlight: false,
    failures: 0,
    /** composer.above 插槽给的容器（每个输入框一个），由 main.js 增删。 */
    slotHosts: new Set(),
    /** 上一次画出的内容摘要：没变就不重建节点。 */
    lastSignature: "",
    /** 状态条上一次显示的是哪个会话的请求、显示在什么时候（nowMs）：只对同一会话保留占位。 */
    shownThreadId: "",
    lastShownAtMs: 0,
  };

  // 开关就是拓展本身（#2824）：停用后不显示、不轮询；重新启用后装上即接上。
  function codexPlusProxyStatusEnabled() {
    return codexPlusProxyStatusState.running;
  }

  function codexPlusProxyStatusVisibleElement(element) {
    if (!element?.isConnected) return false;
    const rect = element.getBoundingClientRect();
    return rect.width > 0 && rect.height > 0;
  }

  function codexPlusProxyStatusComposerCard() {
    const cards = [...document.querySelectorAll("[data-composer-surface-variant]")];
    let fallback = null;
    for (const card of cards) {
      if (!codexPlusProxyStatusVisibleElement(card) || card.closest("[data-codex-plus-ext]")) continue;
      fallback = card;
      if (card.querySelector('.ProseMirror[contenteditable="true"], textarea:not(:disabled):not([readonly]), [role="textbox"][contenteditable="true"]')) {
        return card;
      }
    }
    return fallback;
  }

  /** 当前输入框所属会话 id，用于只显示本会话的请求。 */
  function codexPlusProxyStatusThreadId(card) {
    const composerRoot = card?.closest("[data-codex-composer-root]");
    const placement = composerRoot?.getAttribute("data-composer-placement");
    // 首页/新会话的输入框也是 composer，但没有会话归属；必须返回空让状态条隐藏，
    // 不能退化成“显示所有运行中的请求”，否则别的会话的请求会串到这里。
    if (placement && placement !== "thread") return "";
    const fromComposer = composerRoot
      ?.querySelector("[data-above-composer-conversation-id]")
      ?.getAttribute("data-above-composer-conversation-id");
    const inThread = composerRoot?.getAttribute("data-composer-placement") === "thread";
    const fromSidebar = inThread
      ? document
        .querySelector('[data-app-action-sidebar-thread-selected="true"][data-app-action-sidebar-thread-id]')
        ?.getAttribute("data-app-action-sidebar-thread-id")
      : null;
    return String(fromComposer || fromSidebar || "").replace(/^local:/, "").trim();
  }

  function codexPlusProxyStatusNormalizeThreadId(value) {
    return String(value || "").replace(/^local:/, "").trim();
  }

  function codexPlusProxyStatusMask(value) {
    const mask = (name) => {
      const chars = Array.from(name);
      return chars.length > 4 ? chars.slice(0, 2).join("") + "****" + chars.slice(-2).join("") : chars[0] + "****";
    };
    // 错误提示里也可能引用上一次尝试的账号，保留引号和后面的失败原因。
    return value.replace(/([^\s/@·<>「」,，:：()]+)@[^\s/@·<>「」,，:：()]+/gu, (_, local) => mask(local))
      .replace(/((?:ChatGPT|Copilot|SuperGrok|GitHub Copilot)[^·/「」\n]*·\s*)([^/·「」,，:：\n]+)/gu,
        (_, prefix, name) => prefix + (name.includes("****") ? name : mask(name)));
  }

  function codexPlusProxyStatusRoute(request) {
    const relay = String(request.relayName || "").trim();
    const model = String(request.model || "").trim();
    const bare = relay && model.startsWith(relay + "/") ? model.slice(relay.length + 1) : model;
    const name = relay === "Codex++ 本地服务" ? "" : codexPlusProxyStatusMask(relay);
    const tag = /^[a-f\d]{6}$/i.test(request.accountTag || "") ? "#" + request.accountTag : "";
    return [[name, tag].filter(Boolean).join(" "), codexPlusProxyStatusMask(bare)].filter(Boolean);
  }

  function codexPlusProxyStatusText() {
    const language = (document.documentElement?.lang || navigator.language || "").toLowerCase();
    const zh = language.startsWith("zh");
    return zh
      ? {
          requesting: "正在请求",
          waiting: "等待上游返回",
          retrying: (count) => `正在重试 ×${count}`,
          generating: "正在生成",
          attempt: (count) => `第 ${count} 次`,
          fallback: "请求进行中",
          lastError: "上次",
          aria: "请求状态",
        }
      : {
          requesting: "Requesting",
          waiting: "Waiting for upstream",
          retrying: (count) => `Retrying ×${count}`,
          generating: "Generating",
          attempt: (count) => `attempt ${count}`,
          fallback: "Request in progress",
          lastError: "Last",
          aria: "Request status",
        };
  }

  function codexPlusProxyStatusInstallStyle() {
    if (document.getElementById(codexPlusProxyStatusStyleId)) return;
    const style = document.createElement("style");
    style.id = codexPlusProxyStatusStyleId;
    style.dataset.codexPlusExt = codexPlusProxyStatusOwner;
    style.textContent = `
      #${codexPlusProxyStatusId}{display:flex;align-items:center;justify-content:flex-end;flex-wrap:nowrap;gap:8px;box-sizing:border-box;width:100%;height:17px;margin:0 0 6px;padding:0 12px;overflow:hidden;font-size:12px;line-height:17px;color:var(--color-token-text-secondary,rgba(205,205,215,.95));color:color-mix(in srgb,var(--color-token-text-primary,#dfdfdf) 82%,transparent);user-select:none;cursor:default}
      #${codexPlusProxyStatusId}[data-hidden="true"]{display:none}
      #${codexPlusProxyStatusId}[data-idle="true"]{visibility:hidden}
      #${codexPlusProxyStatusId} .codex-plus-proxy-dot{width:7px;height:7px;border-radius:50%;flex:0 0 auto;background:#f59e0b;box-shadow:0 0 0 0 rgba(245,158,11,.35);animation:codex-plus-proxy-pulse 1.4s ease-out infinite}
      #${codexPlusProxyStatusId}[data-phase="retrying"] .codex-plus-proxy-dot{background:#f97316}
      #${codexPlusProxyStatusId}[data-phase="generating"] .codex-plus-proxy-dot{background:#22c55e}
      #${codexPlusProxyStatusId}[data-phase="waiting"] .codex-plus-proxy-dot{background:#60a5fa}
      #${codexPlusProxyStatusId} .codex-plus-proxy-phase{flex:0 0 auto;font-weight:500;white-space:nowrap}
      #${codexPlusProxyStatusId} .codex-plus-proxy-meta{min-width:0;overflow:hidden;text-overflow:ellipsis;opacity:.65;white-space:nowrap;font-variant-numeric:tabular-nums}
      #${codexPlusProxyStatusId} .codex-plus-proxy-error{flex:0 1 auto;max-width:280px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;color:#f87171;opacity:.85}
      #${codexPlusProxyStatusId} [hidden]{display:none}
      @keyframes codex-plus-proxy-pulse{0%{box-shadow:0 0 0 0 rgba(245,158,11,.35)}70%{box-shadow:0 0 0 5px rgba(245,158,11,0)}100%{box-shadow:0 0 0 0 rgba(245,158,11,0)}}
    `;
    document.head?.appendChild(style);
  }

  function codexPlusProxyStatusEnsureNode(card) {
    // 挂在 composer root 之前，而不是输入卡片之前：切会话时卡片会被 React
    // 放进只包住输入框的 relative 容器里，插在卡片前会跑到输入框内部。
    const anchor = card?.closest("[data-codex-composer-root]") || card;
    if (!anchor?.parentElement) return null;
    // main.js 经公开的 composer.above 插槽登记了容器：放进紧挨着这个输入框的那个。
    const slotHost = [...codexPlusProxyStatusState.slotHosts]
      .find((container) => container.isConnected && container.closest("[data-codex-plus-ui-slot]")?.nextElementSibling === anchor);
    let node = codexPlusProxyStatusState.node;
    if (!node) {
      node = document.createElement("div");
      node.id = codexPlusProxyStatusId;
      node.setAttribute("data-codex-plus-ext", codexPlusProxyStatusOwner);
      node.setAttribute("role", "status");
      codexPlusProxyStatusState.node = node;
    }
    if (slotHost) {
      if (node.parentElement !== slotHost) slotHost.appendChild(node);
    } else if (!node.isConnected || node.nextElementSibling !== anchor) {
      anchor.insertAdjacentElement("beforebegin", node);
    }
    return node;
  }

  function codexPlusProxyStatusHide() {
    const node = codexPlusProxyStatusState.node;
    // 值没变就不写，免得每 500ms 一次的倒计时在空闲时也制造 DOM 变更、唤醒别人的 MutationObserver。
    if (node && node.dataset.hidden !== "true") node.dataset.hidden = "true";
    if (node && node.dataset.idle) delete node.dataset.idle;
    codexPlusProxyStatusState.lastSignature = "";
    codexPlusProxyStatusState.shownThreadId = "";
  }

  /**
   * 这会儿没有要显示的请求：刚才还在显示（同一会话、保留期内）就只隐去内容、留着占位，
   * 下一次请求很快接上时输入框高度不变；过了保留期仍没有请求再收起（#3236）。
   * 判断只用记下的状态，不找输入框、不读布局（#2883 跟进）。
   */
  function codexPlusProxyStatusIdle(threadId) {
    const state = codexPlusProxyStatusState;
    const node = state.node;
    const holding = node?.isConnected
      && node.dataset.hidden === "false"
      && state.shownThreadId
      && (threadId === undefined || threadId === state.shownThreadId)
      && state.nowMs - state.lastShownAtMs < codexPlusProxyStatusIdleHoldMs;
    if (!holding) {
      codexPlusProxyStatusHide();
      return;
    }
    if (node.dataset.idle !== "true") node.dataset.idle = "true";
  }

  function codexPlusProxyStatusFormatDuration(ms) {
    const totalSeconds = Math.max(0, Math.floor(ms / 1000));
    const minutes = Math.floor(totalSeconds / 60);
    const seconds = totalSeconds % 60;
    return minutes > 0 ? `${minutes}m${String(seconds).padStart(2, "0")}s` : `${seconds}s`;
  }

  function codexPlusProxyStatusRender() {
    if (!codexPlusProxyStatusEnabled()) {
      codexPlusProxyStatusHide();
      return;
    }
    // 没有任何进行中的请求（绝大多数时间）：先返回，不去找输入框。找输入框要对每张卡片读一次布局，
    // 原先空闲时也每 500ms 读一轮（#2883 跟进：实测约 2.9 次/秒的强制布局全来自这里）。
    // 这里不知道当前是哪个会话：要不要保留占位只看上一次显示的那个（#3236）。
    if (!codexPlusProxyStatusState.requests.length) {
      codexPlusProxyStatusIdle();
      return;
    }
    const card = codexPlusProxyStatusComposerCard();
    const threadId = card ? codexPlusProxyStatusThreadId(card) : "";
    // 首页/新会话没有当前会话 id：不能把“没有会话”当成“不过滤”，
    // 否则会把别的会话里正在运行的请求显示到首页（串会话）。
    // 保留占位时只隐去内容、不显示任何请求，所以一时找不到输入框或会话 id 也不会串会话。
    if (!card || !threadId) {
      codexPlusProxyStatusIdle();
      return;
    }
    const visibleRequests = codexPlusProxyStatusState.requests.filter(
      (item) => codexPlusProxyStatusNormalizeThreadId(item?.threadId) === threadId,
    );
    const request = visibleRequests[0];
    if (!request) {
      // 切到了别的会话就立刻收起：占位只留给刚才那个会话的下一次请求。
      codexPlusProxyStatusIdle(threadId);
      return;
    }
    const node = codexPlusProxyStatusEnsureNode(card);
    if (!node) return;
    codexPlusProxyStatusState.shownThreadId = threadId;
    codexPlusProxyStatusState.lastShownAtMs = codexPlusProxyStatusState.nowMs;
    const text = codexPlusProxyStatusText();
    const phase = String(request.phase || "");
    // 「请求避震」退避重试的次数（默认关闭，开着才会大于 0）。换了聚合成员、或改写请求后重发
    // （#2777 / #2917）时 attempts 也会大于 1，但不算重试。
    const retries = Number(request.autoRetries) || 0;
    const attempts = Number(request.attempts) || 0;
    let label = text.fallback;
    if (phase === "requesting") label = text.requesting;
    else if (phase === "waiting") label = text.waiting;
    else if (phase === "retrying") label = text.retrying(Math.max(1, retries));
    else if (phase === "generating") label = text.generating;
    else if (retries > 0) label = text.retrying(retries);

    const attemptDetails = Array.isArray(request.attemptDetails) ? request.attemptDetails : [];
    const lastAttempt = attemptDetails.length ? attemptDetails[attemptDetails.length - 1] : null;
    const lastErrorCode = codexPlusProxyStatusMask(String(lastAttempt?.code || "").trim());
    const lastErrorMessage = codexPlusProxyStatusMask(String(lastAttempt?.message || "").trim());
    const lastError = lastErrorCode || lastErrorMessage.slice(0, 80);

    const meta = codexPlusProxyStatusRoute(request);
    const startedAtMs = Number(request.startedAtMs) || 0;
    if (startedAtMs > 0) meta.push(codexPlusProxyStatusFormatDuration(codexPlusProxyStatusState.nowMs - startedAtMs));
    const estimated = Number(request.estimatedOutputTokens) || 0;
    if (phase === "generating" && estimated > 0) meta.push(`~${estimated > 999 ? `${(estimated / 1000).toFixed(1)}k` : estimated} tok`);
    else if (attempts > 1) meta.push(text.attempt(attempts));
    if (visibleRequests.length > 1) meta.push(`+${visibleRequests.length - 1}`);

    // 内容和上一轮一样就不重建（倒计时按秒变，500ms 一跳时有一半是重复的）。
    const signature = JSON.stringify([phase, label, meta, lastError, lastErrorMessage]);
    if (signature === codexPlusProxyStatusState.lastSignature && node.dataset.hidden === "false" && !node.dataset.idle && node.isConnected) return;
    codexPlusProxyStatusState.lastSignature = signature;
    node.dataset.hidden = "false";
    if (node.dataset.idle) delete node.dataset.idle;
    node.dataset.phase = phase || "requesting";
    node.setAttribute("aria-label", text.aria);
    // 原地复用固定子节点、只改文本与显隐，避免流式输出期间每秒 replaceChildren 拆建 DOM 触发重排跳动（#3611）。
    let parts = node._codexPlusParts;
    if (!parts) {
      const dot = document.createElement("span");
      dot.className = "codex-plus-proxy-dot";
      const phaseNode = document.createElement("span");
      phaseNode.className = "codex-plus-proxy-phase";
      const metaNode = document.createElement("span");
      metaNode.className = "codex-plus-proxy-meta";
      const errorNode = document.createElement("span");
      errorNode.className = "codex-plus-proxy-error";
      node.replaceChildren();
      node.append(dot, phaseNode, metaNode, errorNode);
      parts = { dot, phaseNode, metaNode, errorNode };
      node._codexPlusParts = parts;
    }
    if (parts.phaseNode.textContent !== label) parts.phaseNode.textContent = label;
    const metaText = meta.join(" · ");
    parts.metaNode.hidden = !metaText;
    if (parts.metaNode.textContent !== metaText) parts.metaNode.textContent = metaText;
    const errorText = lastError ? `${text.lastError} ${lastError}` : "";
    parts.errorNode.hidden = !errorText;
    if (parts.errorNode.textContent !== errorText) parts.errorNode.textContent = errorText;
    const errorTitle = lastError ? (lastErrorMessage || lastErrorCode) : "";
    if (parts.errorNode.title !== errorTitle) parts.errorNode.title = errorTitle;
  }

  /**
   * 问一次 Codex++：返回最近的代理请求，出错或超时时 reject。
   * 桥接挂死时请求的 Promise 可能永远不 settle；ctx.call 的超时让 inFlight 不会永久为 true（否则状态条从此不再刷新）。
   */
  async function codexPlusProxyStatusFetch() {
    const result = await codexPlusProxyStatusHost.call("/proxy-status", {}, { timeout: 2500 });
    if (result?.status !== "ok" || !Array.isArray(result.requests)) throw new Error(String(result?.message || "proxy-status 返回无效"));
    return result.requests;
  }

  async function codexPlusProxyStatusRefresh() {
    if (!codexPlusProxyStatusState.running || codexPlusProxyStatusState.inFlight) return;
    if (document.hidden) return;
    codexPlusProxyStatusState.inFlight = true;
    try {
      const requests = await codexPlusProxyStatusFetch();
      if (!codexPlusProxyStatusState.running) return;
      codexPlusProxyStatusState.requests = requests;
      codexPlusProxyStatusState.failures = 0;
    } catch {
      // 超时或失败沿用上一次的结果；桥接自己的看门狗负责判定失效与重注入。
      codexPlusProxyStatusState.failures += 1;
    } finally {
      codexPlusProxyStatusState.inFlight = false;
    }
    if (codexPlusProxyStatusState.running) codexPlusProxyStatusRender();
  }

  /** 轮询与倒计时随拓展装卸（main.js 的 ctx.effect）：没装着时不轮询。 */
  function startCodexPlusProxyStatus() {
    if (codexPlusProxyStatusState.running) return;
    codexPlusProxyStatusState.running = true;
    codexPlusProxyStatusInstallStyle();
    codexPlusProxyStatusRender();
    const state = codexPlusProxyStatusState;
    const scheduler = window.__codexPlusReadScheduler;
    if (scheduler) {
      state.pollJob = scheduler.watch(async (active) => {
        state.nowMs = Date.now();
        await codexPlusProxyStatusRefresh();
        if (state.failures) return { retryMs: Math.min(30000, 2500 * 2 ** Math.min(state.failures - 1, 4)) };
        if (active || state.requests.length) return codexPlusProxyStatusPollMs;
        return state.slotHosts.size ? 12000 : 20000;
      }, { onTurn: true });
    } else {
      state.pollTimer = window.setInterval(() => void codexPlusProxyStatusRefresh(), codexPlusProxyStatusPollMs);
      void codexPlusProxyStatusRefresh();
    }
    state.tickTimer = window.setInterval(() => {
      if (document.hidden || (!state.requests.length && !state.shownThreadId)) return;
      state.nowMs = Date.now();
      codexPlusProxyStatusRender();
    }, codexPlusProxyStatusTickMs);
  }

  /** 停用 / 热重载：停掉轮询，摘掉状态条与样式（留一个隐藏节点等于每次重载多挂一个）。 */
  function stopCodexPlusProxyStatus() {
    codexPlusProxyStatusState.running = false;
    codexPlusProxyStatusState.pollJob?.stop();
    codexPlusProxyStatusState.pollJob = null;
    window.clearInterval(codexPlusProxyStatusState.pollTimer);
    window.clearInterval(codexPlusProxyStatusState.tickTimer);
    codexPlusProxyStatusState.pollTimer = 0;
    codexPlusProxyStatusState.tickTimer = 0;
    codexPlusProxyStatusState.requests = [];
    codexPlusProxyStatusState.node?.remove();
    codexPlusProxyStatusState.node = null;
    document.getElementById(codexPlusProxyStatusStyleId)?.remove();
  }
