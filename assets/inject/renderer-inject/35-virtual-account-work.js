  /**
   * 虚拟账号（「解锁更多入口」）下收起「聊天」入口，固定用「工作」（#3904）。
   *
   * 「聊天」要真实 ChatGPT 账号，虚拟账号一发消息就报错。Codex 没有能单独关掉聊天的开关：
   * 关掉聊天能力会连带收起「图像」等入口，「只用工作模式」的权限只认团队套餐。所以这里藏掉首页的
   * 「聊天 / 工作」切换和右上角的「临时聊天」按钮，用快捷键进了聊天时替用户退回「工作」。
   * （Dot 入口由兼容服务的账号信息关掉，不在这里。）
   *
   * 只对身份为 acc-local 的客户端生效；关掉「解锁更多入口」或换成真实账号后原样回来。
   */
  const codexPlusVirtualAccountAttribute = "data-codex-plus-virtual-account";
  const codexPlusTemporaryChatAttribute = "data-codex-plus-temporary-chat";
  // 首页顶部的切换：一条底色 + 滑块 + 两个带 aria-pressed 的按钮。类名是 Codex 的主题变量名，不是每次构建都变的哈希。
  const codexPlusHomeModeToggleSelector = '[role="group"]:has(> .bg-background-mode-toggle-track):has(> button[aria-pressed] + button[aria-pressed])';
  const codexPlusPageActionsSelector = "[data-app-shell-floating-page-actions]";
  const codexPlusChatEntryWatched = new WeakSet();
  const codexPlusVirtualAccountWorkHost = typeof window !== "undefined" ? window : globalThis;
  const codexPlusVirtualAccountWorkObservers = new Set();
  const codexPlusVirtualAccountWorkGeneration = typeof codexPlusRuntimeGeneration === "undefined"
    ? (codexPlusVirtualAccountWorkHost.__codexPlusRuntimeGeneration || 0)
    : codexPlusRuntimeGeneration;

  try {
    codexPlusVirtualAccountWorkHost.__codexPlusVirtualAccountWorkCleanup?.();
  } catch {}
  const codexPlusVirtualAccountWorkCleanup = () => {
    for (const entry of codexPlusVirtualAccountWorkObservers) {
      try {
        entry.observer.disconnect();
      } catch {}
    }
    codexPlusVirtualAccountWorkObservers.clear();
    if (codexPlusVirtualAccountWorkHost.__codexPlusManagedLogoutClickHandler && typeof document !== "undefined") {
      try {
        document.removeEventListener?.("click", codexPlusVirtualAccountWorkHost.__codexPlusManagedLogoutClickHandler, true);
      } catch {}
      codexPlusVirtualAccountWorkHost.__codexPlusManagedLogoutClickHandler = null;
    }
    if (codexPlusVirtualAccountWorkHost.__codexPlusManagedLogoutBridgeHandler) {
      try {
        codexPlusVirtualAccountWorkHost.removeEventListener?.("codex-message-from-view", codexPlusVirtualAccountWorkHost.__codexPlusManagedLogoutBridgeHandler, true);
      } catch {}
      codexPlusVirtualAccountWorkHost.__codexPlusManagedLogoutBridgeHandler = null;
    }
    if (codexPlusVirtualAccountWorkHost.__codexPlusVirtualAccountWorkCleanup === codexPlusVirtualAccountWorkCleanup) {
      codexPlusVirtualAccountWorkHost.__codexPlusVirtualAccountWorkCleanup = null;
    }
  };
  codexPlusVirtualAccountWorkHost.__codexPlusVirtualAccountWorkCleanup = codexPlusVirtualAccountWorkCleanup;

  /**
   * 识别当前 Codex 登录状态是否由 Codex++ 托管：
   * - "virtual"：已开启「解锁更多入口」（acc-local 虚拟账号 / chatgptCompatEnabled）；
   * - "managed"：在 Codex++ 里显式指定了「Codex 登录身份」（ChatGPT 账号或纯 API）；
   * - null：未托管，放行原生退出登录。
   */
  function codexPlusManagedLoginMode() {
    if (typeof codexPlusStatsigVirtualAccountWorkLocalActive === "function"
        && codexPlusStatsigVirtualAccountWorkLocalActive()) {
      return "virtual";
    }
    const settings = typeof codexPlusBackendSettings === "object" && codexPlusBackendSettings
      ? codexPlusBackendSettings : null;
    if (!settings) return null;
    if (settings.chatgptCompatEnabled === true) return "virtual";
    const selection = settings.nativeAuthSelection;
    if (selection && typeof selection === "object"
        && (selection.mode === "account" || selection.mode === "none")) {
      return "managed";
    }
    return null;
  }

  const codexPlusNativeLogoutLabels = new Set(["退出登录", "退出登入", "登出", "log out", "sign out"]);
  const codexPlusNativeLogoutTestIdPattern = /^(?:log[-_]?out|sign[-_]?out)(?:[-_]?button|[-_]?item|[-_]?menu[-_]?item)?$/i;
  const codexPlusNativeLogoutExtensionSelector = '[data-codex-plus-ext], .codex-delete-confirm-overlay, .codex-plus-modal-overlay, .codex-plus-page-overlay, #codex-plus-menu';

  function codexPlusNormalizedControlLabel(value) {
    return String(value || "").replace(/\s+/g, " ").trim().toLowerCase();
  }

  /** 判断点击目标是否为 Codex 原生「退出登录」控件（排除 Codex++ 自身界面和普通正文）。 */
  function codexPlusIsNativeLogoutControl(target) {
    if (!target || typeof target.closest !== "function") return false;
    if (target.closest(codexPlusNativeLogoutExtensionSelector)) return false;
    const control = target.closest('button, [role="menuitem"], [role="button"], a');
    if (!control || control.closest?.(codexPlusNativeLogoutExtensionSelector)) return false;
    const text = codexPlusNormalizedControlLabel(control.innerText || control.textContent);
    if (text && codexPlusNativeLogoutLabels.has(text)) return true;
    const ariaLabel = codexPlusNormalizedControlLabel(control.getAttribute?.("aria-label"));
    if (ariaLabel && codexPlusNativeLogoutLabels.has(ariaLabel)) return true;
    const testId = String(control.getAttribute?.("data-testid") || "").trim();
    if (testId && codexPlusNativeLogoutTestIdPattern.test(testId)) return true;
    const fiberProps = codexPlusReactOwnerProps(control, 6, (props, type) => {
      if (typeof props.onClick !== "function") return false;
      const fnName = String(props.onClick.name || "");
      if (/^(?:bound\s+)?(?:handle|on)?(?:Log|Sign)Out$/i.test(fnName)) return true;
      if (typeof type === "function") {
        const source = Function.prototype.toString.call(type);
        if (source.includes("account/logout") || source.includes("signOut") || source.includes("logOut")) return true;
      }
      return false;
    });
    return Boolean(fiberProps);
  }

  /** 跳转到 Codex++「连接与供应商 → Codex 登录身份」并滚动到登录身份区块。 */
  function codexPlusOpenLoginIdentityPage() {
    if (typeof openCodexPlusProviderPage === "function") {
      openCodexPlusProviderPage();
      let attempts = 0;
      const focusLoginSection = () => {
        const stillCurrent = typeof codexPlusInjectionStillCurrent === "function"
          ? codexPlusInjectionStillCurrent()
          : (codexPlusVirtualAccountWorkHost.__codexPlusRuntimeGeneration || 0) === codexPlusVirtualAccountWorkGeneration;
        if (!stillCurrent) return;
        const section = document.querySelector?.(".codex-plus-provider-login");
        if (section) {
          section.scrollIntoView?.({ behavior: "smooth", block: "center" });
          return;
        }
        if ((attempts += 1) < 8 && typeof setTimeout === "function") {
          setTimeout(focusLoginSection, 120);
        }
      };
      if (typeof setTimeout === "function") setTimeout(focusLoginSection, 80);
      return true;
    }
    if (typeof postJson === "function") {
      void postJson("/manager/open", { page: "relay" }).catch?.(() => {});
      return true;
    }
    return false;
  }

  /** 托管登录态下点击原生「退出登录」时展示原生风格提示框，提供一键跳转切号入口。 */
  function codexPlusShowManagedLogoutGuide(mode) {
    const message = mode === "virtual"
      ? "当前已开启「解锁更多入口」（由 Codex++ 托管登录状态），Codex 原生「退出登录」不会生效。请前往 Codex++「连接与供应商 → Codex 登录身份」切换账号或关闭解锁，修改后重启 Codex 生效。"
      : "当前登录身份由 Codex++「Codex 登录身份」统一管理，直接点击原生「退出登录」可能无法完成切号。请前往 Codex++「连接与供应商 → Codex 登录身份」切换或退出账号，修改后重启 Codex 生效。";
    if (typeof document === "undefined" || !document.body || typeof document.createElement !== "function") {
      if (typeof showToast === "function") {
        showToast(message, {
          type: "info",
          actionLabel: "前往切换账号",
          onAction: () => { codexPlusOpenLoginIdentityPage(); },
          durationMs: 10000,
        });
      }
      return;
    }
    document.querySelectorAll?.('[data-codex-plus-ext="builtin-managed-logout-guide"]').forEach?.((node) => {
      node.__codexManagedLogoutCleanup?.();
      node.remove?.();
    });
    const overlay = document.createElement("div");
    overlay.className = "codex-delete-confirm-overlay";
    overlay.setAttribute("data-codex-plus-ext", "builtin-managed-logout-guide");
    overlay.innerHTML = `
      <div class="codex-delete-confirm-content" role="dialog" aria-modal="true" aria-label="当前账号由 Codex++ 管理">
        <div class="codex-delete-confirm-title">当前账号由 Codex++ 管理</div>
        <div class="codex-delete-confirm-message">${message}</div>
        <div class="codex-delete-confirm-actions">
          <button type="button" data-codex-managed-logout-close="true">知道了</button>
          <button type="button" data-codex-managed-logout-open="true" style="border-color:transparent;background:var(--codex-plus-text);color:var(--codex-plus-bg-primary);">前往切换账号</button>
        </div>
      </div>
    `;
    if (typeof codexPlusTranslateInjectedSubtree === "function"
        && typeof codexPlusUiWantsTranslation === "function" && codexPlusUiWantsTranslation()) {
      codexPlusTranslateInjectedSubtree(overlay);
    }
    let closed = false;
    const onKeyDown = (event) => {
      if (event.key === "Escape") close(event);
    };
    const cleanup = () => {
      codexPlusVirtualAccountWorkHost.removeEventListener?.("keydown", onKeyDown, true);
    };
    overlay.__codexManagedLogoutCleanup = cleanup;
    const close = (event) => {
      if (closed) return;
      closed = true;
      event?.preventDefault?.();
      event?.stopPropagation?.();
      cleanup();
      overlay.remove?.();
    };
    overlay.addEventListener?.("click", (event) => {
      if (event.target === overlay || event.target?.closest?.("[data-codex-managed-logout-close]")) {
        close(event);
        return;
      }
      if (event.target?.closest?.("[data-codex-managed-logout-open]")) {
        close(event);
        codexPlusOpenLoginIdentityPage();
      }
    }, true);
    codexPlusVirtualAccountWorkHost.addEventListener?.("keydown", onKeyDown, true);
    document.body.appendChild(overlay);
    overlay.querySelector?.("[data-codex-managed-logout-open]")?.focus?.();
  }

  /** 拦截托管登录态下的原生登出动作，展示引导提示；未托管时返回 false 放行。 */
  function codexPlusInterceptManagedLogout(source = "click") {
    const mode = codexPlusManagedLoginMode();
    if (!mode) return false;
    if (typeof sendCodexPlusDiagnostic === "function") {
      sendCodexPlusDiagnostic("managed_logout_intercepted", { mode, source });
    }
    codexPlusShowManagedLogoutGuide(mode);
    return true;
  }

  function codexPlusBridgeDetailIsLogout(detail) {
    if (!detail || typeof detail !== "object") return false;
    const type = String(detail.type || "").trim();
    if (type === "logout" || type === "sign-out" || type === "account-logout") return true;
    if (type === "mcp-request" && String(detail.request?.method || "") === "account/logout") return true;
    if (type === "send-cli-request-for-host" && String(detail.method || "") === "account/logout") return true;
    return false;
  }

  function installCodexPlusManagedLogoutGuard() {
    if (typeof document !== "undefined" && typeof document.addEventListener === "function") {
      const onClick = (event) => {
        if (!codexPlusIsNativeLogoutControl(event?.target)) return;
        if (!codexPlusInterceptManagedLogout("click")) return;
        event.preventDefault?.();
        event.stopPropagation?.();
        event.stopImmediatePropagation?.();
      };
      codexPlusVirtualAccountWorkHost.__codexPlusManagedLogoutClickHandler = onClick;
      document.addEventListener("click", onClick, true);
    }
    if (typeof codexPlusVirtualAccountWorkHost.addEventListener === "function") {
      const onBridgeMessage = (event) => {
        if (!codexPlusBridgeDetailIsLogout(event?.detail)) return;
        if (!codexPlusInterceptManagedLogout("bridge")) return;
        event.preventDefault?.();
        event.stopPropagation?.();
        event.stopImmediatePropagation?.();
      };
      codexPlusVirtualAccountWorkHost.__codexPlusManagedLogoutBridgeHandler = onBridgeMessage;
      codexPlusVirtualAccountWorkHost.addEventListener("codex-message-from-view", onBridgeMessage, true);
    }
  }

  installCodexPlusManagedLogoutGuard();

  /** 沿 React 组件往上找第一个满足条件的，返回它的属性；不靠按钮文字（界面语言会变）。认不出来返回 null。 */
  function codexPlusReactOwnerProps(element, maxDepth, matches) {
    const key = Object.keys(element).find((name) => name.startsWith("__reactFiber$"));
    let fiber = key ? element[key] : null;
    for (let depth = 0; fiber && depth < maxDepth; depth += 1, fiber = fiber.return) {
      const props = fiber.memoizedProps;
      if (props && matches(props, fiber.type)) return props;
    }
    return null;
  }

  function codexPlusHomeModeControl(group) {
    return codexPlusReactOwnerProps(group, 6, (props) =>
      (props.value === "chat" || props.value === "work") && typeof props.onValueChange === "function");
  }

  /** 「临时聊天」按钮的组件：只收 active / onClick，源码里引用 turnOffTemporaryChat 这条文案。 */
  function codexPlusTemporaryChatControl(button) {
    return codexPlusReactOwnerProps(button, 12, (props, type) =>
      typeof type === "function" && typeof props.onClick === "function" &&
      Function.prototype.toString.call(type).includes("turnOffTemporaryChat"));
  }

  // 入口藏了，快捷键仍能进「聊天」：盯着按钮的状态，进去就换回来。
  function codexPlusWatchChatEntry(element, attribute) {
    if (codexPlusChatEntryWatched.has(element) || typeof MutationObserver !== "function") return;
    codexPlusChatEntryWatched.add(element);
    for (const existing of [...codexPlusVirtualAccountWorkObservers]) {
      if (existing.ref && !existing.ref.deref()) {
        try { existing.observer.disconnect(); } catch {}
        codexPlusVirtualAccountWorkObservers.delete(existing);
      }
    }
    const entry = {
      observer: null,
      ref: typeof WeakRef === "function" ? new WeakRef(element) : null,
    };
    const observer = new MutationObserver(() => {
      const stillCurrent = typeof codexPlusInjectionStillCurrent === "function"
        ? codexPlusInjectionStillCurrent()
        : (codexPlusVirtualAccountWorkHost.__codexPlusRuntimeGeneration || 0) === codexPlusVirtualAccountWorkGeneration;
      if (!stillCurrent) {
        observer.disconnect();
        codexPlusVirtualAccountWorkObservers.delete(entry);
        return;
      }
      runScanStep(codexPlusKeepVirtualAccountInWork);
    });
    entry.observer = observer;
    codexPlusVirtualAccountWorkObservers.add(entry);
    observer.observe(element, { subtree: true, attributes: true, attributeFilter: [attribute] });
  }

  function codexPlusKeepVirtualAccountInWork() {
    const active = codexPlusStatsigVirtualAccountWorkLocalActive();
    document.documentElement?.toggleAttribute(codexPlusVirtualAccountAttribute, active);
    if (!active) return;
    for (const button of document.querySelectorAll(`${codexPlusPageActionsSelector} button[aria-label]`)) {
      const control = codexPlusTemporaryChatControl(button);
      if (!control) continue;
      button.setAttribute(codexPlusTemporaryChatAttribute, "");
      codexPlusWatchChatEntry(button, "aria-label");
      if (control.active === true) control.onClick();
    }
    for (const group of document.querySelectorAll(codexPlusHomeModeToggleSelector)) {
      codexPlusWatchChatEntry(group, "aria-pressed");
      const control = codexPlusHomeModeControl(group);
      if (control?.value === "chat" && control.disabled !== true) control.onValueChange("work");
    }
  }
